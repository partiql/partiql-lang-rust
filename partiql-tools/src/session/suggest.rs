//! What to add to an error so that the user can fix the statement: the closest name to a misspelled
//! one, and how pqlite writes a statement that it does not take as written.

use partiql_ast::ast;
use partiql_ast::visit::{Traverse, Visit, Visitor};
use partiql_common::quote::quoted_name;

use crate::storage::HeedDB;

/// The functions a user is likely to misspell.
const FUNCTIONS: [&str; 31] = [
    "abs",
    "any",
    "avg",
    "bit_length",
    "cardinality",
    "cast",
    "char_length",
    "character_length",
    "coalesce",
    "count",
    "curl",
    "every",
    "exec",
    "exists",
    "extract",
    "json_exists",
    "json_query",
    "json_value",
    "lower",
    "max",
    "mem",
    "min",
    "mod",
    "nullif",
    "octet_length",
    "position",
    "read",
    "stdin",
    "substring",
    "sum",
    "upper",
];

/// ` Did you mean ...?` with the function closest to `name`, or nothing.
pub(super) fn function(name: &str) -> String {
    match closest(name, FUNCTIONS) {
        Some(function) => format!(". Did you mean {function}?"),
        None => String::new(),
    }
}

/// The same for a table or property graph of `db`. A database that cannot be read gives nothing.
pub(super) fn table_or_graph(db: Option<&HeedDB>, name: &str) -> String {
    let names = db.and_then(|db| {
        let txn = db.read_txn().ok()?;
        let mut names = db.list_table_names(&txn).ok()?;
        names.extend(db.list_property_graph_names(&txn).ok()?);
        Some(names)
    });
    match closest(name, names.iter().flatten().map(String::as_str)) {
        // A bare name reads as lowercase
        Some(found) if found.to_lowercase() == found => format!(". Did you mean {found}?"),
        Some(found) => format!(". Did you mean {}?", quoted_name(found)),
        None => String::new(),
    }
}

/// The name in `names` with the fewest typing mistakes from `name`, ignoring case: at most one for
/// every three characters.
pub fn closest<'n>(name: &str, names: impl IntoIterator<Item = &'n str>) -> Option<&'n str> {
    let name = name.to_lowercase();
    let most = (name.chars().count() / 3).max(1);
    names
        .into_iter()
        .map(|n| (strsim::osa_distance(&name, &n.to_lowercase()), n))
        .filter(|(mistakes, n)| *mistakes <= most && *mistakes < n.chars().count())
        .min()
        .map(|(_, n)| n)
}

/// Whether `statement` has a SELECT with no FROM, at any depth.
pub(super) fn select_without_from(statement: &ast::Statement) -> bool {
    struct Find(bool);
    impl<'ast> Visitor<'ast> for Find {
        fn enter_select(&mut self, select: &'ast ast::Select) -> Traverse {
            self.0 |= select.from.is_none();
            Traverse::Continue
        }
    }
    let mut find = Find(false);
    statement.visit(&mut find);
    find.0
}

pub(super) const SELECT_WITHOUT_FROM: &str = "Error: SELECT needs a FROM clause. To compute a \
     value, write the expression alone, as in 1 + 1";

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
        assert_eq!(function("uper"), ". Did you mean upper?");
        assert_eq!(function("frobnicate"), "");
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
