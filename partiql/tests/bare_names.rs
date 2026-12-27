//! What a bare name is, on both engines. In a FROM, a name is a table, else a variable, else an attribute
//! of a row of this or an enclosing query. Anywhere else a variable comes before a table (PartiQL specification,
//! section 10).

use partiql_catalog::catalog::PartiqlCatalog;
use partiql_eval::env::basic::MapBindings;
use partiql_eval::plan::EvaluationMode;
use partiql_value::{bag, tuple, Graph, GraphBuilder, Value};

mod common;
mod vm_runner;

/// The result of `query` on each engine, or `None` for an error. The table `g` has the row `{'a': 1}`.
fn run(query: &str, strict: bool) -> [Option<Value>; 2] {
    run_over(&bag![tuple![("a", 1)]].into(), query, strict)
}

/// [`run`], where `g` is another value.
fn run_over(g: &Value, query: &str, strict: bool) -> [Option<Value>; 2] {
    let mode = match strict {
        true => EvaluationMode::Strict,
        false => EvaluationMode::Permissive,
    };
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let parsed = common::parse(query).expect("parse");
    let logical = common::lower(&catalog, &parsed).expect("lower");
    let plan = common::compile(mode, &catalog, logical).expect("compile");
    let mut bindings = MapBindings::default();
    bindings.insert("g", g.clone());
    let eval = common::evaluate(plan, bindings).ok().map(|e| e.result);
    [eval, vm_runner::run_vm(g, strict, 1_000, query).result.ok()]
}

/// `query` gives the value of `expected` on both engines, in both modes.
#[track_caller]
fn is(query: &str, expected: &str) {
    for strict in [false, true] {
        let [value, _] = run(expected, strict);
        assert!(value.is_some(), "{expected}");
        for (engine, result) in ["partiql-eval", "partiql-vm"]
            .iter()
            .zip(run(query, strict))
        {
            let (result, value) = (format!("{result:?}"), format!("{value:?}"));
            assert_eq!(result, value, "{engine}, strict {strict}: {query}");
        }
    }
}

/// `query` gives the value of `expected` on both engines, and is an error in strict mode.
#[track_caller]
fn is_absent(query: &str, expected: &str) {
    let [value, _] = run(expected, false);
    let results = run(query, false);
    assert_eq!(
        format!("{results:?}"),
        format!("{:?}", [&value, &value]),
        "{query}"
    );
    assert_eq!(run(query, true), [None, None], "strict: {query}");
}

#[test]
fn a_from_reads_an_attribute_of_an_earlier_item() {
    let from = "FROM <<{'k': [1, 2]}>> AS m";
    for (query, expected) in [
        ("SELECT VALUE x {}, k AS x", "<<1, 2>>"),
        ("SELECT VALUE x {}, K AS x", "<<1, 2>>"),
        ("SELECT VALUE x {}, @k AS x", "<<1, 2>>"),
        ("SELECT VALUE i {}, k AS x AT i", "<<0, 1>>"),
        ("SELECT VALUE x {}, <<k>> AS x", "<<[1, 2]>>"),
        ("SELECT VALUE x {} LEFT JOIN k AS x ON x = 2", "<<2>>"),
        (
            "SELECT VALUE x {}, (SELECT VALUE y FROM k AS y) AS x",
            "<<1, 2>>",
        ),
    ] {
        is(&query.replace("{}", from), expected);
    }
    is(
        "SELECT VALUE x FROM <<{'k': {'j': [1, 2]}}>> AS m, k.j AS x",
        "<<1, 2>>",
    );
    is_absent(
        "SELECT VALUE x FROM <<{'b': 1}>> AS m, k AS x",
        "<<MISSING>>",
    );
    is_absent(
        "SELECT VALUE x FROM <<{'K': [1, 2]}>> AS m, \"k\" AS x",
        "<<MISSING>>",
    );
}

#[test]
fn a_from_in_a_subquery_reads_an_attribute_of_an_outer_row() {
    let from = "FROM <<{'k': [1, 2], 'b': 1}, {'k': [], 'b': 2}>> AS m";
    for (query, expected) in [
        (
            "SELECT VALUE (SELECT VALUE x FROM k AS x) {}",
            "<<<<1, 2>>, <<>>>>",
        ),
        (
            "SELECT VALUE (SELECT VALUE y FROM <<k>> AS x, x AS y) {}",
            "<<<<1, 2>>, <<>>>>",
        ),
        (
            "SELECT VALUE m.b {} WHERE EXISTS(SELECT 1 FROM k AS x)",
            "<<1>>",
        ),
        (
            "SELECT VALUE m.b {} WHERE 2 IN (SELECT VALUE x FROM k AS x)",
            "<<1>>",
        ),
        (
            "SELECT VALUE m.b {} WHERE (SELECT COUNT(*) FROM k) = 2",
            "<<1>>",
        ),
        (
            "SELECT VALUE m.b {} ORDER BY (SELECT COUNT(*) FROM k)",
            "[2, 1]",
        ),
        ("SELECT VALUE SUM((SELECT COUNT(*) FROM k)) {}", "<<2>>"),
        (
            "SELECT VALUE COUNT(*) {} GROUP BY (SELECT COUNT(*) FROM k) AS c",
            "<<1, 1>>",
        ),
        (
            "SELECT VALUE (SELECT COUNT(*) FROM k) {} GROUP BY k HAVING EXISTS(SELECT 1 FROM k)",
            "<<2>>",
        ),
    ] {
        is(&query.replace("{}", from), expected);
    }
    is(
        "SELECT VALUE (SELECT VALUE x FROM k.j AS x) FROM <<{'k': {'j': [1, 2]}}>> AS m",
        "<<<<1, 2>>>>",
    );
}

#[test]
fn a_from_reads_a_table_or_a_variable_before_an_attribute() {
    let g = "<<{'a': 1}>>";
    is("SELECT VALUE x FROM <<{'g': [1, 2]}>> AS m, g AS x", g);
    is(
        "SELECT VALUE (SELECT VALUE x FROM g AS x) FROM <<{'g': [1, 2]}>> AS m",
        "<<<<{'a': 1}>>>>",
    );
    is(
        "SELECT VALUE (SELECT VALUE x FROM k AS x) FROM <<{'k': [3]}>> AS m, <<[1, 2]>> AS k",
        "<<<<1, 2>>>>",
    );
    is(
        "SELECT VALUE (SELECT VALUE x FROM k AS x) FROM <<{'k': [[1, 2]]}>> AS m, k",
        "<<<<1, 2>>>>",
    );
}

/// After GROUP BY, a row has only the keys.
#[test]
fn a_from_reads_no_attribute_of_a_grouped_row() {
    let from = "FROM <<{'k': [1, 2], 'b': 1}>> AS m GROUP BY m.b AS b";
    is_absent(
        &format!("SELECT VALUE (SELECT VALUE x FROM k AS x) {from}"),
        "<<<<MISSING>>>>",
    );
    is(
        &format!("SELECT VALUE (SELECT COUNT(*) FROM g) {from}"),
        "<<1>>",
    );
}

/// A variable comes before an attribute, also one of an enclosing query before one of the inner row.
#[test]
fn a_variable_comes_before_an_attribute() {
    let inner = "FROM <<{'e': 1}, {'e': 0}>> AS y";
    for (query, expected) in [
        ("SELECT VALUE e {}", "<<2, 2>>"),
        ("SELECT VALUE E {}", "<<2, 2>>"),
        ("SELECT VALUE [e, y.e] {} WHERE e = 2", "<<[2, 1], [2, 0]>>"),
        ("SELECT VALUE y.e {} ORDER BY e", "[1, 0]"),
        ("SELECT VALUE SUM(e) {}", "<<4>>"),
        ("SELECT VALUE COUNT(*) {} GROUP BY e", "<<2>>"),
        (
            "SELECT VALUE COUNT(*) {} GROUP BY y.e AS k HAVING e = 2",
            "<<1, 1>>",
        ),
        ("SELECT VALUE 1 {} JOIN <<1>> AS z ON e = 1", "<<>>"),
        (
            "SELECT VALUE (SELECT VALUE e FROM <<{'e': 5}>> AS z) {}",
            "<<<<2>>, <<2>>>>",
        ),
    ] {
        let query = query.replace("{}", inner);
        is(
            &format!("SELECT VALUE ({query}) FROM <<2>> AS e"),
            &format!("<<{expected}>>"),
        );
    }
    is(
        "SELECT VALUE e FROM <<2>> AS e WHERE EXISTS(SELECT 1 FROM <<{'e': 1}>> AS y WHERE e = 1)",
        "<<>>",
    );
    is("SELECT VALUE E FROM <<{'e': 1}>> AS y, <<2>> AS e", "<<2>>");
    // The key of a GROUP BY hides the variable of the enclosing query
    is(
        "SELECT VALUE (SELECT VALUE e FROM <<{'e': 1}>> AS y GROUP BY y.e AS e) FROM <<2>> AS e",
        "<<<<1>>>>",
    );
}

/// A variable that is MISSING does not read the table of its name.
#[test]
fn a_missing_variable_is_no_table() {
    is("SELECT VALUE g FROM <<MISSING>> AS g", "<<MISSING>>");
    is(
        "SELECT VALUE (SELECT VALUE g FROM <<1>> AS y) FROM <<MISSING>> AS g",
        "<<<<MISSING>>>>",
    );
}

/// A name that nothing has is MISSING, or an error in strict mode, as `t.a` is.
#[test]
fn an_absent_name_is_an_error_in_strict_mode() {
    let from = "FROM <<{'b': 1}>> AS t";
    is_absent(&format!("SELECT VALUE a {from}"), "<<MISSING>>");
    is_absent(&format!("SELECT VALUE a.c {from}"), "<<MISSING>>");
    is_absent(&format!("SELECT VALUE \"B\" {from}"), "<<MISSING>>");
    is_absent(&format!("SELECT VALUE t.b {from} WHERE a = 1"), "<<>>");
    is_absent(
        "SELECT VALUE t.b FROM <<{'b': 1}, {'b': 2}>> AS t ORDER BY a",
        "[1, 2]",
    );
    is_absent(&format!("SELECT VALUE SUM(a) {from}"), "<<NULL>>");
    is_absent("SELECT VALUE a FROM <<1>> AS v", "<<MISSING>>");
}

#[test]
fn a_name_that_has_no_value_is_no_error() {
    is("SELECT VALUE v FROM <<MISSING>> AS v", "<<MISSING>>");
    is("SELECT VALUE a FROM <<NULL>> AS v", "<<NULL>>");
    is("SELECT VALUE a FROM <<{'a': NULL}>> AS v", "<<NULL>>");
    is(
        "SELECT VALUE [x] FROM <<MISSING>> AS k, <<k>> AS x",
        "<<[MISSING]>>",
    );
}

/// An unquoted name of two variables of one FROM is neither, and no variable of an enclosing query. So
/// it is an attribute or nothing. partiql-vm refuses a name that nothing has in both modes.
#[test]
fn a_name_of_two_variables_is_neither() {
    let from = "FROM <<1>> AS \"E\", <<2>> AS e";
    is(&format!("SELECT VALUE [\"e\", \"E\"] {from}"), "<<[2, 1]>>");
    is(
        &format!("SELECT VALUE (SELECT VALUE [\"e\", \"E\"] FROM <<0>> AS x) {from}"),
        "<<<<[2, 1]>>>>",
    );
    is(&format!("SELECT VALUE 1 {from} WHERE \"e\" = 2"), "<<1>>");
    for (query, expected) in [
        (format!("SELECT VALUE e {from}"), "<<MISSING>>"),
        (format!("SELECT VALUE @E {from}"), "<<MISSING>>"),
        (format!("SELECT VALUE e.k {from}"), "<<MISSING>>"),
        (format!("SELECT VALUE 1 {from} WHERE e = 2"), "<<>>"),
        (format!("SELECT VALUE COUNT(e) {from}"), "<<0>>"),
        (
            "SELECT VALUE 1 FROM <<1>> AS \"E\" JOIN <<2>> AS e ON e = 2".into(),
            "<<>>",
        ),
        (
            format!("SELECT VALUE (SELECT VALUE e {from}) FROM <<9>> AS e"),
            "<<<<MISSING>>>>",
        ),
    ] {
        let [eval, vm] = run(&query, false);
        assert_eq!(eval, run(expected, false)[0], "{query}");
        assert_eq!(vm, None, "{query}");
        assert_eq!(run(&query, true), [None, None], "strict: {query}");
    }
    for query in [
        format!("SELECT VALUE (SELECT VALUE e FROM <<0>> AS x) {from}"),
        format!("SELECT VALUE (SELECT VALUE x FROM e AS x) {from}"),
    ] {
        is_absent(&query, "<<<<MISSING>>>>");
    }
}

#[test]
fn a_name_of_two_variables_can_be_an_attribute() {
    let from = "FROM <<1>> AS \"E\", <<2>> AS e";
    is(
        &format!("SELECT VALUE (SELECT VALUE e FROM <<{{'e': 5}}>> AS x) {from}"),
        "<<<<5>>>>",
    );
    is("SELECT VALUE k FROM [{'k': 5}] AS \"E\" AT e", "<<5>>");
    is(
        "SELECT VALUE e FROM <<{'k': 1}>> AS \"E\", <<{'k': 2}>> AS e GROUP BY \"E\".k AS e",
        "<<1>>",
    );
    // Only partiql-eval reads an attribute that several variables may have
    for (query, expected) in [
        (
            "SELECT VALUE e FROM <<{'e': 7}>> AS a, <<1>> AS \"E\", <<2>> AS e",
            "<<7>>",
        ),
        (
            "SELECT VALUE [k, \"E\"] FROM <<2>> AS \"E\", <<{'k': 1}>> AS e",
            "<<[1, 2]>>",
        ),
    ] {
        assert_eq!(
            run(query, true),
            [run(expected, true)[0].clone(), None],
            "{query}"
        );
    }
}

/// Neither of two FROM variables with exactly one name is found by it, as in PartiQL Kotlin 1.9.0. SQL
/// refuses such a FROM. In the PartiQL specification the later one hides the other, which would hide
/// the mistake.
#[test]
fn two_variables_with_one_name() {
    let at = "FROM [5, 6] AS x AT x";
    is_absent(&format!("SELECT VALUE x {at}"), "<<MISSING, MISSING>>");
    is_absent(
        &format!("SELECT VALUE [\"x\"] {at}"),
        "<<[MISSING], [MISSING]>>",
    );
    is_absent(&format!("SELECT x {at} ORDER BY x"), "[{}, {}]");
    is_absent(&format!("SELECT VALUE 1 {at} WHERE x = 0"), "<<>>");
    is_absent(
        &format!("SELECT COUNT(*) AS c {at} GROUP BY x"),
        "<<{'c': 2}>>",
    );
    is_absent("SELECT VALUE x.k FROM [{'k': 7}] AS x AT x", "<<MISSING>>");
    is_absent("SELECT VALUE y FROM [[5]] AS x AT x, x AS y", "<<MISSING>>");
    is_absent(
        "SELECT VALUE y FROM [[5]] AS x AT x, @x AS y",
        "<<MISSING>>",
    );
    is_absent(
        "SELECT VALUE y FROM [[5]] AS e, [[6]] AS e, e AS y",
        "<<MISSING>>",
    );
    for query in [
        "SELECT VALUE (SELECT VALUE y FROM x AS y) FROM [[5]] AS x AT x",
        "SELECT VALUE (SELECT VALUE x FROM [0] AS y) FROM [5] AS x AT x",
        "SELECT VALUE (SELECT VALUE x FROM [5] AS x AT x) FROM [9] AS x",
        "SELECT VALUE (SELECT VALUE e FROM [0] AS y) FROM [5] AS e, [6] AS e",
    ] {
        is_absent(query, "<<<<MISSING>>>>");
    }
    // partiql-vm refuses a name that may be an attribute of several items in both modes
    for query in [
        "SELECT VALUE e FROM <<1>> AS e, <<2>> AS e",
        "SELECT VALUE \"e\" FROM <<1>> AS e, <<2>> AS e",
        "SELECT VALUE e FROM <<1>> AS e JOIN <<2>> AS e ON TRUE",
    ] {
        assert_eq!(
            run(query, false),
            [run("<<MISSING>>", false)[0].clone(), None],
            "{query}"
        );
        assert_eq!(run(query, true), [None, None], "strict: {query}");
    }
}

/// Each of the two is a value of its own all the same.
#[test]
fn two_variables_with_one_name_keep_their_values() {
    for (query, expected) in [
        ("SELECT VALUE x FROM [{'x': 7}] AS x AT x", "<<7>>"),
        ("SELECT VALUE k FROM [{'k': 7}] AS x AT x", "<<7>>"),
        (
            "SELECT VALUE y FROM [{'x': [3]}] AS x AT x, x AS y",
            "<<3>>",
        ),
        (
            "SELECT VALUE g FROM [1] AS g, [2] AS g",
            "<< <<{'a': 1}>> >>",
        ),
        ("SELECT VALUE COUNT(*) FROM [1, 2] AS e, [2] AS e", "<<2>>"),
        (
            "SELECT VALUE (SELECT VALUE x FROM [9] AS x) FROM [5] AS x AT x",
            "<<<<9>>>>",
        ),
        (
            "SELECT VALUE e FROM (SELECT VALUE e FROM [4] AS e) AS e",
            "<<4>>",
        ),
        (
            "SELECT VALUE g FROM [5] AS x AT x GROUP BY 1 AS k GROUP AS g",
            "<<<<{'x': 5, 'x': 0}>>>>",
        ),
    ] {
        is(query, expected);
    }
    // The order of the attributes is open
    for (query, expected) in [
        (
            "SELECT * FROM [1] AS e, [2] AS e",
            ["<<{'_1': 2, '_1': 1}>>", "<<{'_1': 1, '_1': 2}>>"],
        ),
        (
            "SELECT VALUE g FROM [1] AS e, [2] AS e GROUP BY 1 AS k GROUP AS g",
            ["<<<<{'e': 2, 'e': 1}>>>>", "<<<<{'e': 1, 'e': 2}>>>>"],
        ),
    ] {
        for strict in [false, true] {
            let either = expected.map(|e| format!("{:?}", run(e, strict)[0]));
            for result in run(query, strict) {
                let result = format!("{result:?}");
                assert!(
                    either.contains(&result),
                    "{query}, strict {strict}: {result}"
                );
            }
        }
    }
    // Only partiql-eval reads an attribute that several variables may have
    let query = "SELECT VALUE [k, j] FROM [{'k': 1}] AS e, [{'j': 2}] AS e";
    for strict in [false, true] {
        assert_eq!(
            run(query, strict),
            [run("<<[1, 2]>>", strict)[0].clone(), None]
        );
    }
}

/// The row has the second of them by a generated name, which a subquery reads too. A subquery over rows
/// that may have the attribute reads it only from them, whatever the names outside are.
#[test]
fn a_subquery_reads_an_attribute_of_two_variables_with_one_name() {
    for (from, attribute) in [
        ("[{'k': 1}] AS e, [{'j': [2]}] AS e", "j"),
        ("[{'k': 1}] AS a, [{'j': [2]}] AS b", "j"),
        ("[5] AS a AT x, [{'j': [2]}] AS b AT x", "j"),
    ] {
        let query = format!("SELECT VALUE (SELECT VALUE x FROM {attribute} AS x) FROM {from}");
        for strict in [false, true] {
            let [eval, vm] = run(&query, strict);
            assert_eq!(eval, run("<<<<2>>>>", strict)[0], "{query}");
            // partiql-vm reads no attribute that several items may have, so this is a table
            let absent = (!strict).then(|| run("<<<<MISSING>>>>", false)[0].clone());
            assert_eq!(vm, absent.flatten(), "{query}");
        }
        is_absent(
            &format!("SELECT VALUE (SELECT VALUE {attribute} FROM [0] AS y) FROM {from}"),
            "<<<<MISSING>>>>",
        );
    }
    // Both engines know which columns a GRAPH_TABLE has, so the one that has `j` is read
    let graph = GraphBuilder::new().node("n", ["N"], Some(tuple![("id", 7)].into()));
    let graph = Value::from(Graph::from(graph.build().expect("graph")));
    let table = |column| format!("GRAPH_TABLE (g MATCH (a) COLUMNS (a.id AS {column}))");
    let from = format!("{} AS e, {} AS e", table("k"), table("j"));
    let inner = table("z");
    for (query, expected) in [
        (format!("SELECT VALUE [k, j] FROM {from}"), "<<[7, 7]>>"),
        (
            format!("SELECT VALUE (SELECT VALUE [k, j] FROM {inner} AS y) FROM {from}"),
            "<<<<[7, 7]>>>>",
        ),
        (
            format!("SELECT VALUE (SELECT VALUE (SELECT VALUE j FROM {inner} AS w) FROM {inner} AS y) FROM {from}"),
            "<<<<<<7>>>>>>",
        ),
    ] {
        for strict in [false, true] {
            let expected = run(expected, strict)[0].clone();
            let results = run_over(&graph, &query, strict);
            assert_eq!(results, [expected.clone(), expected], "{query}, strict {strict}");
        }
    }
}

#[test]
fn the_error_for_a_name_of_two_variables_has_both() {
    for (query, name, candidates) in [
        (
            "SELECT VALUE e FROM <<1>> AS e, <<2>> AS e",
            "e",
            ["AS e", "AS e"],
        ),
        (
            "SELECT VALUE e FROM <<1>> AS \"E\", <<2>> AS b AT e",
            "e",
            ["AS \"E\"", "AT e"],
        ),
    ] {
        assert_eq!(
            vm_runner::run_vm(&Value::Missing, false, 1_000, query).result,
            Err(format!(
                "Ambiguous reference `{name}`: it could be any of the FROM variables {candidates:?}"
            ))
        );
    }
}

/// The innermost query that has the name decides.
#[test]
fn a_name_of_two_variables_of_two_queries_is_the_inner_one() {
    is(
        "SELECT VALUE (SELECT VALUE (SELECT VALUE [e, \"E\"] FROM <<0>> AS x) FROM <<3>> AS e) \
         FROM <<1>> AS \"E\"",
        "<<<<<<[3, 1]>>>>>>",
    );
}
