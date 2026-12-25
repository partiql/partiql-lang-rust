//! What to add to an error so that the user can fix the statement: the closest name to a misspelled
//! one, and how pqlite writes a statement that it does not take as written.

use partiql_ast::ast;
use partiql_ast::visit::{Traverse, Visit, Visitor};
use partiql_common::quote::quoted_name;
use partiql_vm::EngineError;

use crate::common::TABLE_FUNCTIONS;
use crate::highlight::{classify, Category, Classified};
use crate::session::engine_error::engine_error;
use crate::storage::HeedDB;

/// The scalar and aggregate functions a user is likely to misspell, among those of the parser and the
/// planner. A misspelled `position('a' IN 'b')` reads as a call too. One of `CAST` or `EXTRACT` does
/// not parse, so they are not here.
const FUNCTIONS: [&str; 24] = [
    "abs",
    "any",
    "avg",
    "bit_length",
    "cardinality",
    "char_length",
    "character_length",
    "coalesce",
    "count",
    "every",
    "exists",
    "json_exists",
    "json_query",
    "json_value",
    "lower",
    "max",
    "min",
    "mod",
    "nullif",
    "octet_length",
    "position",
    "substring",
    "sum",
    "upper",
];

/// ` Did you mean ...?` with the function closest to `name`, or nothing.
pub(super) fn function(name: &str) -> String {
    let table_functions = TABLE_FUNCTIONS.map(|(name, _)| name);
    match closest(name, FUNCTIONS.into_iter().chain(table_functions)) {
        Some(function) => format!(". Did you mean {function}?"),
        None => String::new(),
    }
}

/// The same for a table or property graph of `db`. A database that cannot be read gives nothing.
pub(super) fn table_or_graph(db: Option<&HeedDB>, name: &str) -> String {
    let command = name.to_lowercase();
    if ["exit", "help", "quit"].contains(&command.as_str()) {
        return format!(". The command is .{command}");
    }
    let names = db.and_then(|db| {
        let txn = db.read_txn().ok()?;
        let mut names = db.list_table_names(&txn).ok()?;
        names.extend(db.list_property_graph_names(&txn).ok()?);
        Some(names)
    });
    did_you_mean(name, names)
}

/// The same for a table of `db` only.
pub(super) fn table(db: &HeedDB, name: &str) -> String {
    let names = db.read_txn().and_then(|txn| db.list_table_names(&txn));
    did_you_mean(name, names.ok())
}

fn did_you_mean(name: &str, names: Option<Vec<String>>) -> String {
    match closest(name, names.iter().flatten().map(String::as_str)) {
        Some(found) => format!(". Did you mean {}?", as_written(found)),
        None => String::new(),
    }
}

/// `name` as a query has to write it: in double quotes if it is a keyword, or if a bare name would
/// not read as it.
pub(super) fn as_written(name: &str) -> String {
    let words = classify(name);
    let is_word = |w: &Classified| w.category == Category::Identifier && w.span.len() == name.len();
    let bare = words.len() == 1 && words.iter().all(is_word) && name.to_lowercase() == name;
    match bare {
        true => name.to_string(),
        false => quoted_name(name),
    }
}

/// The name in `names` with the fewest typing mistakes from `name`, ignoring case: at most one for
/// every three characters.
pub fn closest<'n>(name: &str, names: impl IntoIterator<Item = &'n str>) -> Option<&'n str> {
    let name = name.to_lowercase();
    let length = name.chars().count();
    let most = (length / 3).max(1);
    names
        .into_iter()
        // At least this many mistakes, so a very long name costs no search
        .filter(|n| n.chars().count().abs_diff(length) <= most)
        .map(|n| (strsim::osa_distance(&name, &n.to_lowercase()), n))
        .filter(|(mistakes, n)| *mistakes <= most && *mistakes < n.chars().count())
        .min()
        .map(|(_, n)| n)
}

/// What `statement` has, at any depth.
#[derive(Default)]
struct Has {
    select_without_from: bool,
    aggregate_or_group_by: bool,
}

impl<'ast> Visitor<'ast> for Has {
    fn enter_select(&mut self, select: &'ast ast::Select) -> Traverse {
        self.select_without_from |= select.from.is_none();
        self.aggregate_or_group_by |= select.group_by.is_some();
        Traverse::Continue
    }

    fn enter_call_agg(&mut self, _: &'ast ast::CallAgg) -> Traverse {
        self.aggregate_or_group_by = true;
        Traverse::Continue
    }
}

/// The text of `error` from compiling `statement`. A hint needs both the error it explains and the
/// clause that causes it, so another error keeps its text.
pub(super) fn compile_error(error: &EngineError, statement: &ast::Statement) -> String {
    let mut has = Has::default();
    statement.visit(&mut has);
    let text = format!("Compile error: {}", engine_error(error));
    match error {
        // The planner takes a SELECT without FROM, and the compiler finds an operator with no input
        EngineError::InvalidPlan(e) if e.starts_with("no inputs") && has.select_without_from => {
            "Error: SELECT needs a FROM clause. To compute a value, write the expression alone, as \
             in 1 + 1"
                .to_string()
        }
        // The name the planner gives to the value of an aggregate
        EngineError::UnsupportedExpr(e) if e.contains("$__agg_") => {
            "Error: an aggregate can be in SELECT, HAVING and ORDER BY only. To filter by one, use \
             GROUP BY with HAVING"
                .to_string()
        }
        EngineError::UnsupportedExpr(e)
            if e.starts_with("unresolved variable") && has.aggregate_or_group_by =>
        {
            format!(
                "{text}. In a query with an aggregate or GROUP BY, a column outside an aggregate \
                 must be in GROUP BY"
            )
        }
        _ => text,
    }
}

pub(super) const VALUES: &str = "VALUES is not supported yet. Write each row as a tuple in a bag, \
     as in INSERT INTO t << {'id': 1, 'name': 'Ada'}, {'id': 2, 'name': 'Bob'} >>";

/// How pqlite writes the statement whose text before the unexpected `token` is `before`, if that is
/// one other databases take.
pub(super) fn statement_form(before: &str, token: &str) -> Option<String> {
    // Only the statement the token is in. A `;` in a name or a string gives a wrong start, and then
    // no hint
    let statement = before.rsplit(';').next().unwrap_or_default();
    let words: Vec<&str> = statement.split_whitespace().collect();
    let starts = |keywords: &[&str]| {
        words.len() > keywords.len()
            && keywords
                .iter()
                .zip(&words)
                .all(|(k, w)| w.eq_ignore_ascii_case(k))
    };
    let is = |keyword: &str| token.eq_ignore_ascii_case(keyword);
    if starts(&["CREATE", "TABLE"]) && words.len() == 3 && is("(") {
        let name = words[2];
        return Some(format!(
            "A table has no column list, since its rows can have any fields: CREATE TABLE {name}"
        ));
    }
    if starts(&["CREATE", "TABLE"])
        && words.len() == 4
        && words[3].eq_ignore_ascii_case("AS")
        && (is("SELECT") || is("FROM"))
    {
        let name = words[2];
        return Some(format!(
            "Put the query in parentheses: CREATE TABLE {name} AS (SELECT ...)"
        ));
    }
    if starts(&["INSERT", "INTO"]) && is("VALUES") {
        return Some(VALUES.to_string());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{parse_script, DebugFlags};

    #[test]
    fn closest_name_allows_a_mistake_per_three_characters() {
        let names = ["person", "knows", "_tables", "t"];
        for (typed, found) in [
            ("persn", Some("person")),
            ("PERSONS", Some("person")),
            ("konws", Some("knows")),
            ("city", None),
            ("u", None),
        ] {
            assert_eq!(closest(typed, names), found, "{typed}");
        }
        let mean = |name, found: &str| did_you_mean(name, Some(vec![found.to_string()]));
        assert_eq!(mean("ordr", "order"), ". Did you mean \"order\"?");
        assert_eq!(mean("my table", "my-table"), ". Did you mean \"my-table\"?");
        assert_eq!(mean("orders1", "orders"), ". Did you mean orders?");
        assert_eq!(function("uper"), ". Did you mean upper?");
        assert_eq!(function("frobnicate"), "");
    }

    /// A hint needs both its error and its clause. Another error keeps its text.
    #[test]
    fn compile_errors_get_a_hint_only_for_their_clause() {
        let no_input = EngineError::InvalidPlan("no inputs for OpId(2)".to_string());
        let unresolved = |name| EngineError::UnsupportedExpr(format!("unresolved variable {name}"));
        for (query, error, hint) in [
            ("SELECT 1", &no_input, "SELECT needs a FROM"),
            (
                "SELECT t.a, SUM(t.b) FROM t",
                &unresolved("t"),
                "must be in GROUP BY",
            ),
            (
                "SELECT t.b FROM t GROUP BY t.a",
                &unresolved("t"),
                "must be in GROUP BY",
            ),
            (
                "SELECT * FROM t WHERE SUM(t.a) = 1",
                &unresolved("\"$__agg_1\""),
                "GROUP BY with HAVING",
            ),
            ("SELECT * FROM t", &no_input, ""),
            (
                "SELECT * FROM t WHERE EXISTS (SELECT 1)",
                &unresolved("t"),
                "",
            ),
        ] {
            let script = parse_script(query, &DebugFlags::default()).unwrap();
            let text = compile_error(error, &script.statements()[0].node);
            match hint {
                "" => assert_eq!(text, format!("Compile error: {error}"), "{query}"),
                _ => assert!(text.contains(hint), "{query}: {text}"),
            }
        }
    }

    #[test]
    fn statement_forms_of_other_databases_get_a_hint() {
        for (before, token, hint) in [
            ("CREATE TABLE p ", "(", "CREATE TABLE p"),
            (
                "SELECT 1; create table p as ",
                "select",
                "p AS (SELECT ...)",
            ),
            ("INSERT INTO p (id, name) ", "VALUES", "<< {'id': 1"),
        ] {
            let form = statement_form(before, token).expect(before);
            assert!(form.contains(hint), "{form}");
        }
        for (before, token) in [
            ("CREATE TABLE ", "("),
            ("CREATE TABLE p AS (", "SELECT"),
            ("SELECT * FROM t ", "VALUES"),
        ] {
            assert_eq!(statement_form(before, token), None, "{before}");
        }
    }
}
