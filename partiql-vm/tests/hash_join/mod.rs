//! `EXISTS` and `IN` as hash joins. Each query is compared with a form of it that has no join: a LIMIT that
//! the subquery of an `EXISTS` never reaches, a COALESCE around that of an `IN`, and two NOTs around the ON of
//! a join prevent one.

use super::{parse_ion, read_rows, start_vm, ROWS_READ};
use partiql_value::Value;
use partiql_vm::{EvaluationMode, ExecutionContext, PartiQLVM, DEFAULT_MAX_JOIN_MEMORY};

/// Stands in a query for what makes its subquery a join, or not.
const END: &str = "<end>";
const IN: &str = "<in>";
const NI: &str = "<ni>";
const ON: &str = "<on>";
const NO: &str = "<no>";

/// `query` with subqueries that are joins.
fn joined(query: &str) -> String {
    query
        .replace(END, "")
        .replace(IN, "")
        .replace(NI, "")
        .replace(ON, "")
        .replace(NO, "")
}

/// `query` with subqueries that are not. A LIMIT in `EXISTS` needs parentheses of its own.
fn unjoined(query: &str) -> String {
    query
        .replace("EXISTS (", "EXISTS ((")
        .replace("<end>)", " LIMIT 1000000))")
        .replace(IN, "COALESCE(")
        .replace(NI, ")")
        .replace(ON, "NOT (NOT (")
        .replace(NO, "))")
}

/// The default limit, limits that some or all of the keys pass, and one with room for a single row.
const LIMITS: [usize; 5] = [DEFAULT_MAX_JOIN_MEMORY, 20_000, 4_000, 1_000, 1];
const MODES: [EvaluationMode; 2] = [EvaluationMode::Permissive, EvaluationMode::Strict];

/// What a run gave: its rows in order, with the type and scale of each value, and its error.
#[derive(Debug, PartialEq)]
struct Outcome {
    rows: Vec<String>,
    error: Option<String>,
}

#[derive(Debug)]
struct Settings {
    mode: EvaluationMode,
    join_memory: usize,
    graph_work: usize,
}

impl Settings {
    fn new(mode: EvaluationMode, join_memory: usize) -> Self {
        Settings {
            mode,
            join_memory,
            graph_work: ExecutionContext::new().max_graph_bindings(),
        }
    }
}

fn joins(plan: &str) -> usize {
    plan.matches("JoinProbe").count() + plan.matches("RowJoinStart").count()
}

fn is_join(plan: &str) -> bool {
    joins(plan) > 0
}

fn outcome(query: &str, vm: &mut PartiQLVM) -> Outcome {
    let (rows, error) = read_rows(query, vm, usize::MAX);
    Outcome {
        rows: rows.iter().map(|row| format!("{row:?}")).collect(),
        error: error.map(|e| e.to_string()),
    }
}

fn run(query: &str, tables: &[(&str, &str)], settings: &Settings) -> (Outcome, usize, bool) {
    let context = ExecutionContext::new()
        .with_max_join_memory(settings.join_memory)
        .with_max_graph_bindings(settings.graph_work);
    let (mut vm, plan) = start_vm(query, tables, settings.mode, context);
    let first = outcome(query, &mut vm);
    let work = vm.graph_work_used();
    // Another run of the same VM starts from nothing
    assert_eq!(first, outcome(query, &mut vm), "a second run of `{query}`");
    (first, work, is_join(&plan))
}

/// Check that `query` gives the same with a join and without one. Gives what it gave in each mode.
#[track_caller]
fn assert_same(query: &str, tables: &[(&str, &str)]) -> Vec<Outcome> {
    let (join, plain) = (joined(query), unjoined(query));
    MODES
        .into_iter()
        .map(|mode| {
            let (expected, _, joined) = run(&plain, tables, &Settings::new(mode, 1));
            assert!(!joined, "`{plain}` is a join");
            for limit in LIMITS {
                let (actual, _, joined) = run(&join, tables, &Settings::new(mode, limit));
                assert!(joined, "`{join}` is no join in {mode:?}");
                assert_eq!(actual, expected, "`{join}` in {mode:?}, limit {limit}");
            }
            expected
        })
        .collect()
}

/// A fixed sequence of numbers that look random.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 33) as usize % n
    }
}

/// Keys: equal values of several types, values that equal nothing, and near misses.
const KEYS: &[&str] = &[
    "null",
    "1",
    "1.0",
    "1e0",
    "1.5",
    "1.5e0",
    "0.1",
    "0.1e0",
    "9007199254740993",
    "9007199254740992e0",
    "-0e0",
    "0",
    "nan",
    "+inf",
    "\"a\"",
    "\"b\"",
    "\"1\"",
    "true",
    "2024-01-01",
    "2024-01-01T00:00:00Z",
    "2024-01-01T01:00:00+01:00",
    "2024-01-01T00:00:00.000Z",
    "{{aGk=}}",
    "[]",
    "[1, 2]",
    "[1.0, 2e0]",
    "[null]",
    "[nan]",
    "$bag::[2, 1]",
    "$bag::[1, 2]",
    "{a: 1, b: [2]}",
    "{b: [2.0], a: 1e0}",
];

/// A bag of `n` rows `{id, k, v, arr}`. `keys` are the keys to pick from. Some rows have no key if
/// `missing`.
fn table(rng: &mut Rng, n: usize, keys: &[&str], missing: bool) -> String {
    let rows: Vec<String> = (0..n)
        .map(|id| {
            let key = match missing && rng.below(8) == 0 {
                true => String::new(),
                false => format!("k: {}, ", keys[rng.below(keys.len())]),
            };
            let v = rng.below(4);
            let arr: Vec<String> = (0..rng.below(3))
                .map(|_| format!("{{k: {}}}", keys[rng.below(keys.len())]))
                .collect();
            format!("{{id: {id}, {key}v: {v}, arr: [{}]}}", arr.join(", "))
        })
        .collect();
    format!("$bag::[{}]", rows.join(", "))
}

/// Queries that are joins in both modes, over tables `t`, `r` and `s`.
const QUERIES: &[&str] = &[
    "SELECT VALUE t.id FROM t WHERE EXISTS (SELECT 1 FROM r WHERE r.k = t.k<end>)",
    "SELECT VALUE t FROM t WHERE NOT EXISTS (SELECT 1 FROM r WHERE t.k = r.k<end>)",
    "SELECT t.id AS id, EXISTS (SELECT * FROM r WHERE r.k = t.k<end>) AS found FROM t",
    "SELECT VALUE [t.id, EXISTS (SELECT VALUE r FROM r WHERE r.k = t.k<end>)] FROM t",
    "SELECT VALUE t.id FROM t WHERE t.v = 1 OR NOT EXISTS (SELECT 1 FROM r WHERE r.k = t.k<end>)",
    "SELECT VALUE CASE WHEN t.v < 2 THEN EXISTS (SELECT 1 FROM r WHERE r.k = t.k<end>) ELSE t.id END \
     FROM t",
    // Other conditions, before and after the key
    "SELECT VALUE t.id FROM t WHERE EXISTS (SELECT 1 FROM r WHERE r.v > 1 AND r.k = t.k AND r.id < 30<end>)",
    "SELECT VALUE t.id FROM t WHERE EXISTS (SELECT 1 FROM r WHERE (r.v = 1 OR r.v = 2) AND r.k = t.k<end>)",
    // Keys that are computed
    "SELECT VALUE t.id FROM t WHERE EXISTS (SELECT 1 FROM r WHERE r.v + 1 = t.v * 2<end>)",
    "SELECT VALUE t.id FROM t WHERE EXISTS (SELECT 1 FROM r WHERE [r.k, r.v] = [t.k, t.v]<end>)",
    // What the outer rows come from
    "SELECT VALUE [t.id, a.k] FROM t, t.arr AS a WHERE EXISTS (SELECT 1 FROM r WHERE r.k = a.k<end>)",
    "SELECT VALUE [t.id, s.id] FROM t LEFT JOIN s ON <on>t.v = s.id<no> \
     WHERE NOT EXISTS (SELECT 1 FROM r WHERE r.k = s.k<end>)",
    "SELECT VALUE [a.k, i] FROM t, t.arr AS a AT i WHERE EXISTS (SELECT 1 FROM r WHERE r.v = i<end>)",
    "SELECT t.v AS v, COUNT(*) AS n FROM t WHERE EXISTS (SELECT 1 FROM r WHERE r.k = t.k<end>) GROUP BY t.v",
    "SELECT v AS v FROM t GROUP BY t.v AS v HAVING EXISTS (SELECT 1 FROM r WHERE r.id = v<end>)",
    "SELECT VALUE t.id FROM t WHERE EXISTS (SELECT 1 FROM r WHERE r.k = t.k<end>) ORDER BY t.v, t.id DESC",
    "SELECT VALUE t.id FROM t WHERE EXISTS (SELECT 1 FROM r WHERE r.k = t.k<end>) LIMIT 3 OFFSET 1",
    // What the inner rows come from
    "SELECT VALUE t.id FROM t WHERE EXISTS (SELECT 1 FROM r, s WHERE <on>r.v = s.v AND r.k = t.k<no><end>)",
    "SELECT VALUE t.id FROM t WHERE EXISTS (SELECT 1 FROM r, r.arr AS a WHERE a.k = t.k<end>)",
    "SELECT VALUE t.id FROM t WHERE NOT EXISTS (SELECT 1 FROM r LEFT JOIN s ON <on>r.id = s.id<no> WHERE s.k = t.k<end>)",
    "SELECT VALUE t.id FROM t WHERE EXISTS \
     (SELECT 1 FROM (SELECT r.k AS k, COUNT(*) AS n FROM r GROUP BY r.k) AS x WHERE x.n = t.v<end>)",
    // Two joins over the same rows, and over the rows of each other
    "SELECT VALUE t.id FROM t WHERE EXISTS (SELECT 1 FROM r WHERE r.k = t.k<end>) \
     AND NOT EXISTS (SELECT 1 FROM s WHERE s.k = t.k<end>)",
    "SELECT VALUE [t.id, EXISTS (SELECT 1 FROM s WHERE s.v = t.v<end>)] FROM t \
     WHERE EXISTS (SELECT 1 FROM r WHERE r.k = t.k<end>)",
    "SELECT VALUE t.id FROM t WHERE EXISTS (SELECT 1 FROM r WHERE r.v = t.v \
     AND EXISTS (SELECT 1 FROM s WHERE s.k = r.k<end>)<end>)",
    // The inner join reads a row two queries out
    "SELECT VALUE t.id FROM t WHERE COLL_COUNT(SELECT VALUE r.id FROM r \
     WHERE EXISTS (SELECT 1 FROM s WHERE s.k = r.k AND s.v = t.v<end>)) > 1",
    // A condition after the key fails on one inner row
    "SELECT VALUE t.id FROM t WHERE EXISTS (SELECT 1 FROM r WHERE r.k = t.k AND 1 / (r.id - 5) < 9<end>)",
    "SELECT VALUE t.id FROM t WHERE EXISTS (SELECT 1 / (r.id - 5) FROM r WHERE r.v = t.v<end>)",
];

/// The same with `IN`.
const IN_QUERIES: &[&str] = &[
    "SELECT VALUE t.id FROM t WHERE t.k IN <in>(SELECT VALUE r.k FROM r WHERE r.v = t.v)<ni>",
    "SELECT VALUE t.id FROM t WHERE t.k NOT IN <in>(SELECT VALUE r.k FROM r WHERE r.v = t.v)<ni>",
    "SELECT VALUE [t.id, t.k IN <in>(SELECT VALUE r.k FROM r WHERE r.v = t.v)<ni>] FROM t",
    "SELECT VALUE [t.id, t.v IN <in>(SELECT VALUE r.v FROM r WHERE r.k = t.k)<ni>] FROM t",
    // Other conditions, and values that are computed
    "SELECT VALUE [t.id, t.k IN <in>(SELECT VALUE r.k FROM r WHERE r.id > 2 AND r.v = t.v AND r.id < 30)<ni>] FROM t",
    "SELECT VALUE [t.id, [t.k] IN <in>(SELECT VALUE [r.k] FROM r WHERE r.v + 1 = t.v)<ni>] FROM t",
    "SELECT VALUE [t.id, CAST(t.v AS STRING) || 'x' IN <in>(SELECT VALUE CAST(r.v AS STRING) || 'x' FROM r \
     WHERE CAST(r.id AS STRING) || 'y' = CAST(t.id AS STRING) || 'y')<ni>] FROM t",
    "SELECT VALUE [t.id, CASE WHEN t.v = 1 THEN NULL ELSE t.k END IN <in>(SELECT VALUE r.k FROM r WHERE r.v = t.v)<ni>] \
     FROM t",
    // A subquery that reads nothing of the outer row
    "SELECT VALUE [t.id, t.k IN <in>(SELECT VALUE r.k FROM r)<ni>] FROM t",
    "SELECT VALUE [t.id, t.k NOT IN <in>(SELECT VALUE r.k FROM r WHERE r.v = 1)<ni>] FROM t",
    "SELECT VALUE [t.id, t.k IN <in>(SELECT DISTINCT VALUE r.k FROM r ORDER BY r.k LIMIT 7)<ni>] FROM t",
    "SELECT VALUE [t.id, t.v IN <in>(SELECT VALUE x.n FROM (SELECT COUNT(*) AS n FROM r \
     GROUP BY r.v) AS x)<ni>] FROM t",
    // Joins over the same rows, and inside each other
    "SELECT VALUE t.id FROM t WHERE t.k IN <in>(SELECT VALUE r.k FROM r)<ni> \
     OR t.k IN <in>(SELECT VALUE s.k FROM s WHERE s.v = t.v)<ni>",
    "SELECT VALUE t.id FROM t WHERE t.k IN <in>(SELECT VALUE r.k FROM r WHERE r.v = t.v \
     AND r.v IN <in>(SELECT VALUE s.v FROM s WHERE s.id = r.v)<ni>)<ni>",
    // The inner side reads a row two queries out
    "SELECT VALUE t.id FROM t WHERE COLL_COUNT(SELECT VALUE r.id FROM r \
     WHERE r.k IN <in>(SELECT VALUE s.k FROM s WHERE s.v = t.v)<ni>) > 1",
];

/// The same with joins of FROM clauses.
const FROM_QUERIES: &[&str] = &[
    "SELECT VALUE [t.id, r.id] FROM t LEFT JOIN r ON <on>t.k = r.k<no>",
    "SELECT VALUE [t.id, r.id] FROM t RIGHT JOIN r ON <on>t.k = r.k<no>",
    "SELECT VALUE [t.id, r.id] FROM t INNER JOIN r ON <on>r.k = t.k<no>",
    "SELECT * FROM t LEFT JOIN r ON <on>t.k = r.k<no>",
    "SELECT VALUE [t, r] FROM t LEFT JOIN r ON <on>t.v = r.v<no>",
    "SELECT VALUE [t.id, r.id] FROM t FULL JOIN r ON <on>t.k = r.k<no>",
    "SELECT * FROM t FULL JOIN r ON <on>r.v = t.v<no>",
    "SELECT VALUE [t.id, r.id] FROM t FULL JOIN r ON <on>r.v > 1 AND t.id > 2 AND t.k = r.k AND r.id > t.v<no>",
    "SELECT VALUE [t.id, r.id, s.id] FROM t FULL JOIN r ON <on>t.k = r.k<no> FULL JOIN s ON <on>s.v = r.v<no>",
    "SELECT VALUE [t.id, r.id, s.id] FROM t LEFT JOIN (r FULL JOIN s ON <on>r.v = s.v<no>) ON <on>t.k = r.k<no>",
    "SELECT VALUE [t.id, r.id] FROM t FULL JOIN r ON <on>t.k = r.k AND 1 / (r.id - t.id) < 9<no>",
    "SELECT VALUE [t.id, a.k, r.id] FROM t, t.arr AS a FULL JOIN r ON <on>r.k = a.k<no>",
    "SELECT VALUE [t.id, (SELECT VALUE [r.id, s.id] FROM r FULL JOIN s ON <on>r.v = s.v AND s.id < t.v<no>)] FROM t",
    "SELECT VALUE [t.id, (SELECT VALUE [r.id, s.id] FROM r FULL JOIN s ON <on>r.v = s.v + t.v<no>)] FROM t",
    // Other conditions, before and after the key
    "SELECT VALUE [t.id, r.id] FROM t LEFT JOIN r ON <on>t.k = r.k AND r.id > t.v<no>",
    "SELECT VALUE [t.id, r.id] FROM t JOIN r ON <on>t.k = r.k AND r.id > t.v AND t.id < 9<no>",
    "SELECT VALUE [t.id, r.id] FROM t LEFT JOIN r ON <on>r.v > 1 AND t.id > 2 AND t.k = r.k AND r.id > t.v<no>",
    "SELECT VALUE [t.id, r.id] FROM t RIGHT JOIN r ON <on>r.v > 1 AND t.id > 2 AND t.k = r.k AND r.id > t.v<no>",
    "SELECT VALUE [t.id, r.id] FROM t LEFT JOIN r ON <on>t.k = r.k AND (r.k IS NULL OR t.id = 1)<no>",
    "SELECT VALUE [t.id, r.id] FROM t LEFT JOIN r ON <on>t.v + 1 = r.v * 2 AND EXISTS (SELECT 1 FROM s WHERE s.v = r.v<end>)<no>",
    // More than two sources
    "SELECT VALUE [t.id, r.id, s.id] FROM t LEFT JOIN r ON <on>t.k = r.k<no> LEFT JOIN s ON <on>s.v = r.v<no>",
    "SELECT VALUE [t.id, r.id, s.id] FROM t LEFT JOIN r ON <on>t.k = r.k<no> JOIN s ON <on>s.v = t.v<no> LIMIT 40",
    "SELECT VALUE [t.id, r.id, s.id] FROM t LEFT JOIN (r JOIN s ON <on>r.v = s.v<no>) ON <on>t.k = r.k<no>",
    "SELECT VALUE [t.id, r.id, s.id] FROM t RIGHT JOIN r ON <on>t.k = r.k<no> RIGHT JOIN s ON <on>s.v = r.v AND s.id > t.v<no>",
    "SELECT VALUE [t.id, r.id, s.id] FROM (t LEFT JOIN r ON <on>t.k = r.k<no>) FULL JOIN s ON <on>s.v = r.v<no>",
    "SELECT VALUE [t.id, r.id, a.k] FROM t LEFT JOIN r ON <on>t.k = r.k<no>, r.arr AS a",
    "SELECT VALUE [t.id, a.k, i, r.id] FROM t, t.arr AS a AT i LEFT JOIN r ON <on>r.k = a.k<no>",
    "SELECT VALUE [t.id, x.v, x.n] FROM t LEFT JOIN (SELECT r.v AS v, COUNT(*) AS n FROM r GROUP BY r.v) AS x \
     ON <on>x.v = t.v<no>",
    // Above the join
    "SELECT r.v AS v, COUNT(*) AS n FROM t LEFT JOIN r ON <on>t.k = r.k<no> GROUP BY r.v",
    "SELECT VALUE [t.id, r.id] FROM t LEFT JOIN r ON <on>t.k = r.k<no> ORDER BY t.v, r.v, t.id, r.id",
    "SELECT VALUE [t.id, r.id] FROM t LEFT JOIN r ON <on>t.k = r.k<no> \
     WHERE NOT EXISTS (SELECT 1 FROM s WHERE s.k = r.k<end>)",
    // The equality is in the WHERE (a FROM source `r.arr` reads the table `r`, not the row)
    "SELECT VALUE [t.id, r.id] FROM t, r WHERE <on>t.k = r.k<no>",
    "SELECT * FROM t, r WHERE <on>r.v = t.v AND r.k > 1<no>",
    "SELECT VALUE [t.id, r.id] FROM t CROSS JOIN r WHERE <on>r.v > 1 AND t.id > 2 AND t.k = r.k AND r.id > t.v<no>",
    "SELECT VALUE [t.id, r.id, s.id] FROM t, r, s WHERE <on>t.k = r.k AND r.v = s.v<no>",
    "SELECT VALUE [t.id, r.id, s.id] FROM t, r, s WHERE <on>r.v = s.v AND t.k = r.k<no>",
    "SELECT VALUE [t.id, r.id, s.id] FROM t, r, s WHERE <on>r.k > 1 AND t.k = r.k AND r.v = s.v<no>",
    // The conditions are in another order than the sources, and some give MISSING or NULL
    "SELECT VALUE [t.id, r.id, s.id] FROM t, r, s WHERE <on>r.k = s.k AND t.v = r.v<no>",
    "SELECT VALUE [t.id, r.id, s.id] FROM t, r, s WHERE <on>r.k <> s.k AND t.k = r.k<no>",
    "SELECT VALUE [t.id, r.id, s.id] FROM t, r, s WHERE <on>s.k = 1 AND t.v = r.v AND r.k = s.k<no>",
    "SELECT VALUE [t.id, r.id, s.id] FROM t, r, s WHERE <on>t.k <> r.k AND t.v = r.v AND r.k = s.k<no>",
    "SELECT VALUE [t.id, r.id, s.id, x.id] FROM t, r, s, r AS x WHERE <on>s.v = x.v AND r.k = s.k AND t.k = r.k<no>",
    "SELECT VALUE [t.id, r.id, s.id, x.id] FROM t, r, s, r AS x WHERE <on>r.k = s.k AND s.v = x.v AND t.k = r.k<no>",
    "SELECT VALUE [t.id, r.id] FROM t LEFT JOIN r ON <on>t.id <> r.id AND t.k = r.k<no>",
    "SELECT VALUE [t.id, r.id] FROM t FULL JOIN r ON <on>t.k <> r.id AND t.v = r.v<no>",
    "SELECT VALUE [t.id, r.id, s.id] FROM t, r, s WHERE <on>t.k > 1 AND t.id = r.id AND r.v = s.v<no>",
    "SELECT VALUE [t.id, r.id, s.id] FROM t, r, s WHERE <on>t.k = r.k AND r.v = s.v AND t.id + s.id < 20<no> LIMIT 9",
    "SELECT VALUE [t.id, r.id, a.k] FROM t, r, r.arr AS a WHERE <on>t.k = r.k AND a.k = t.k<no>",
    "SELECT VALUE [o.id, a.k, r.id] FROM t AS o, o.arr AS a, r WHERE <on>r.k = a.k<no>",
    "SELECT VALUE [t.id, r.id, s.id] FROM t, r LEFT JOIN s ON <on>s.v = r.v<no> WHERE <on>t.k = r.k<no>",
    "SELECT r.v AS v, COUNT(*) AS n FROM t, r WHERE <on>t.k = r.k AND t.v = 1<no> GROUP BY r.v",
    "SELECT VALUE [t.id, r.id] FROM t, r WHERE <on>t.k = r.k AND EXISTS (SELECT 1 FROM s WHERE s.v = r.v<end>)<no>",
    // In a subquery, which starts it again
    "SELECT VALUE [t.id, (SELECT VALUE [r.id, s.id] FROM r, s WHERE <on>r.v = s.v AND s.id < t.v<no>)] FROM t",
    "SELECT VALUE [t.id, (SELECT VALUE [r.id, s.id] FROM r LEFT JOIN s ON <on>r.v = s.v AND s.id < t.v<no>)] FROM t",
];

#[test]
fn generated_rows_are_the_same() {
    let mut rng = Rng(7);
    for (outer, inner) in [(0, 5), (1, 5), (4, 6), (8, 0), (18, 18), (30, 6)] {
        for missing in [false, true] {
            let t = table(&mut rng, outer, KEYS, missing);
            let r = table(&mut rng, inner, KEYS, missing);
            let s = table(&mut rng, 6, KEYS, missing);
            for query in QUERIES.iter().chain(IN_QUERIES).chain(FROM_QUERIES) {
                assert_same(query, &[("t", &t), ("r", &r), ("s", &s)]);
            }
        }
    }
}

/// More outer rows than the first batch may have.
#[test]
fn several_batches_are_the_same() {
    let mut rng = Rng(11);
    let keys: Vec<String> = (0..600).map(|key| key.to_string()).collect();
    let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
    let t = table(&mut rng, 1200, &keys, false);
    let r = table(&mut rng, 12, &keys, false);
    let tables = [("t", &*t), ("r", &*r)];
    let queries = [QUERIES[0], QUERIES[1], QUERIES[2], QUERIES[14]];
    for query in queries
        .iter()
        .chain([&IN_QUERIES[2], &IN_QUERIES[8], &FROM_QUERIES[0]])
        .chain([&"SELECT VALUE [t.id, r.id, s.id] FROM t, r, r AS s WHERE <on>t.k = r.k AND r.v = s.v<no>"])
    {
        assert_same(query, &tables[..]);
    }
}

/// The value that decides, not the form: these are the same with a join because the join stands aside.
#[test]
fn errors_are_the_same() {
    let t = "$bag::[{id: 1, k: 2}, {id: 2, k: 1}, {id: 3, k: \"a\"}, {id: 4}, {id: 5, k: 3}]";
    let r = "$bag::[{k: 1, v: 1}, {k: 2, v: 1}, {k: 3, v: 0}]";
    let u = "$bag::[{id: 1}, {id: 2}, {id: 3}, {id: 4}, {id: 5}, {id: 6}, {id: 7}, {id: 8}]";
    let tables = [("t", t), ("r", r), ("u", u), ("none", "$bag::[]")];
    let mut failed = 0;
    for query in [
        // The inner key, another condition or the SELECT list fails on some inner row
        "SELECT VALUE t.id FROM t WHERE EXISTS (SELECT 1 FROM r WHERE 6 / r.v = t.k<end>)",
        "SELECT VALUE t.id FROM t WHERE EXISTS (SELECT 1 FROM r WHERE r.k = t.k AND 1 / r.v = 1<end>)",
        "SELECT VALUE t.id FROM t WHERE EXISTS (SELECT 1 FROM r WHERE 1 / r.v = 1 AND r.k = t.k<end>)",
        "SELECT VALUE t.id FROM t WHERE EXISTS (SELECT 1 / r.v FROM r WHERE r.k = t.k<end>)",
        "SELECT VALUE t.id FROM t WHERE EXISTS (SELECT 1 FROM r WHERE r.absent = t.id<end>)",
        // A key that is MISSING, which is no error in strict mode
        "SELECT VALUE t.id FROM t WHERE NOT EXISTS (SELECT 1 FROM r WHERE CASE WHEN r.k = 1 THEN MISSING \
         ELSE r.k END = t.id<end>)",
        "SELECT VALUE t.id FROM t WHERE NOT EXISTS (SELECT 1 FROM r WHERE r.k = CASE WHEN t.id = 1 \
         THEN MISSING ELSE t.id END AND r.v = 1<end>)",
        // The outer key fails on some outer row
        "SELECT VALUE t.id FROM t WHERE EXISTS (SELECT 1 FROM r WHERE r.k = 4 / (t.id - 3)<end>)",
        "SELECT VALUE t.id FROM t WHERE EXISTS (SELECT 1 FROM r WHERE r.k = t.k + 1<end>)",
        "SELECT VALUE t.id FROM t WHERE EXISTS (SELECT 1 FROM none WHERE none.k = t.k + 1<end>)",
        // The outer rows fail after some were given
        "SELECT VALUE x.id FROM (SELECT VALUE {'id': t.id, 'k': t.k + 1} FROM t) AS x \
         WHERE EXISTS (SELECT 1 FROM r WHERE r.k = x.k<end>)",
        "SELECT VALUE t.id FROM t WHERE 4 / (t.id - 3) < 100 AND EXISTS (SELECT 1 FROM r WHERE r.k = t.k<end>)",
        // JSON does not compare, in either mode
        "SELECT VALUE t.id FROM t WHERE EXISTS (SELECT 1 FROM r WHERE r.k = CASE WHEN t.id = 3 \
         THEN JSON('1') ELSE t.id END<end>)",
        "SELECT VALUE t.id FROM t WHERE EXISTS (SELECT 1 FROM r WHERE CASE WHEN r.v = 0 \
         THEN JSON('1') ELSE r.k END = t.k<end>)",
        // The same in a FROM clause
        "SELECT VALUE [t.id, r.k] FROM t LEFT JOIN r ON <on>r.k = t.id AND 1 / r.v = 1<no>",
        "SELECT VALUE [t.id, r.k] FROM t LEFT JOIN r ON <on>1 / r.v = 1 AND r.k = t.id<no>",
        "SELECT VALUE [t.id, r.k] FROM t LEFT JOIN r ON <on>4 / (t.id - 3) < 100 AND r.k = t.id<no>",
        "SELECT VALUE [t.id, r.k] FROM t JOIN r ON <on>6 / r.v = t.id<no>",
        "SELECT VALUE [t.id, r.k] FROM t LEFT JOIN r ON <on>r.k = 4 / (t.id - 3)<no>",
        "SELECT VALUE [t.id, r.k] FROM t LEFT JOIN none AS r ON <on>r.k = 4 / (t.id - 3)<no>",
        "SELECT VALUE [t.id, r.k] FROM t LEFT JOIN r ON <on>CASE WHEN t.id = 2 THEN NULL ELSE t.id END = r.k \
         AND 1 / r.v = 1<no>",
        "SELECT VALUE [t.id, r.k] FROM t LEFT JOIN r ON <on>CASE WHEN r.v = 0 THEN NULL ELSE r.k END = t.id \
         AND 1 / r.v = 1<no>",
        "SELECT VALUE [t.id, r.k] FROM t LEFT JOIN r ON <on>CASE WHEN r.v = 0 THEN JSON('1') ELSE r.k END = t.id<no>",
        "SELECT VALUE [t.id, 1 / r.v] FROM t LEFT JOIN r ON <on>r.k = t.id<no>",
        // A FULL JOIN reads each side again for the right rows
        "SELECT VALUE [t.id, r.k] FROM none AS t FULL JOIN r ON <on>1 / r.v = 1 AND r.k = t.id<no>",
        "SELECT VALUE [t.id, r.k] FROM none AS t FULL JOIN r ON <on>1 / r.v = t.id<no>",
        "SELECT VALUE [t.id, r.k] FROM t FULL JOIN none AS r ON <on>4 / (t.id - 3) < 100 AND r.k = t.id<no>",
        "SELECT VALUE [t.id, r.k] FROM t FULL JOIN r ON <on>1 / r.v = 1 AND r.k = t.id<no>",
        "SELECT VALUE [t.id, r.k] FROM t FULL JOIN r ON <on>4 / (t.id - 3) < 100 AND r.k = t.id<no>",
        "SELECT VALUE [t.id, r.k] FROM t FULL JOIN r ON <on>r.k = t.id AND 1 / r.v = 1<no>",
        // The equality is in the WHERE
        "SELECT VALUE [t.id, r.k] FROM t, r WHERE <on>r.k = t.id AND 1 / r.v = 1<no>",
        "SELECT VALUE [t.id, r.k] FROM t, r WHERE <on>1 / r.v = 1 AND r.k = t.id<no>",
        "SELECT VALUE [t.id, r.k] FROM t, r WHERE <on>r.k = 4 / (t.id - 3)<no>",
        "SELECT VALUE [t.id, r.k, s.k] FROM t, r, r AS s WHERE <on>r.k = t.id AND 1 / s.v = 1<no>",
        "SELECT VALUE [t.id, r.k, s.k] FROM t, r, r AS s WHERE <on>r.k = t.id AND s.k = 6 / r.v<no>",
        // A later join leaves out the row for which a condition fails, which an earlier join evaluates
        "SELECT VALUE t.id FROM t, r, r AS s WHERE <on>4 / (t.id - 3) < 100 AND r.k = t.id AND s.k = r.k + 100<no>",
        "SELECT VALUE t.id FROM t, r, r AS s WHERE <on>1 / r.v = 1 AND r.k = t.id AND s.k = r.k + 100<no>",
        "SELECT VALUE t.id FROM t, r, r AS s, r AS x WHERE <on>6 / (s.k + 1) > 0 AND r.v = s.v \
         AND 4 / (t.id - 3) < 100 AND r.k = t.id AND x.k = s.k + 100<no>",
        // The equality in front fails for a row of the last source, but not for the rows of `u` before the table
        "SELECT VALUE u.id FROM u, r, r AS s WHERE <on>u.id > 2 AND r.k = CASE WHEN s.k = 3 THEN JSON('1') \
         ELSE s.k END AND r.k = u.id + 100<no>",
        // Only the second row of `u`, which fills the table, raises an error: for an own condition, and one of a later source
        "SELECT VALUE u.id FROM u, r WHERE <on>1 / (u.id - 2) < 5 AND CASE WHEN r.k > 0 THEN NULL ELSE r.k END = u.id<no>",
        "SELECT VALUE u.id FROM u, r, r AS s WHERE <on>u.id = 2 AND 1 / s.v = 1 AND r.k = u.id + 100<no>",
        // No row of the last source, so nothing evaluates the WHERE
        "SELECT VALUE [t.id, r.k] FROM t, r, none AS s WHERE <on>t.k + 1 = r.k<no>",
        "SELECT VALUE [t.id, r.k] FROM t, r, none AS s WHERE <on>1 / r.v = 1 AND r.k = t.id<no>",
        "SELECT VALUE [t.id, r.k] FROM t, r, none AS s WHERE <on>4 / (t.id - 3) < 100 AND r.k = t.id<no>",
        // No pair of the first two sources is left, and strict mode refuses what reads the last one
        "SELECT VALUE [t.id, i] FROM t, r, t AS s AT i WHERE <on>r.k = t.id + 100<no>",
        "SELECT VALUE [t.id, s.absent] FROM t, r, r AS s WHERE <on>r.k = t.id + 100<no>",
        "SELECT VALUE [t.id, s.k] FROM t, r, r AS s WHERE <on>r.k = t.id + 100 AND s.absent = 1<no>",
        "SELECT VALUE [t.absent, s.k] FROM t, r, r AS s WHERE <on>r.k = t.id + 100<no>",
        "SELECT VALUE [r.absent, s.k] FROM t, r, r AS s WHERE <on>r.k = t.id + 100<no>",
        "SELECT VALUE [t.absent, r.k] FROM t, r WHERE <on>r.k = t.id + 100<no>",
        "SELECT VALUE [t.id, r.absent] FROM t, r WHERE <on>r.k = t.id + 100<no>",
        // The same with an `IN`, whose sides fail too
        "SELECT VALUE t.id FROM t WHERE t.k IN <in>(SELECT VALUE 1 / r.v FROM r WHERE r.k = t.id)<ni>",
        "SELECT VALUE t.id FROM t WHERE t.k IN <in>(SELECT VALUE r.k FROM r WHERE 1 / r.v = t.id)<ni>",
        "SELECT VALUE t.id FROM t WHERE t.k + 1 IN <in>(SELECT VALUE r.k FROM r WHERE r.k = t.id)<ni>",
        "SELECT VALUE t.id FROM t WHERE t.k + 1 IN <in>(SELECT VALUE r.k FROM r)<ni>",
        "SELECT VALUE t.id FROM t WHERE t.k IN <in>(SELECT VALUE 1 / r.v FROM r)<ni>",
        "SELECT VALUE t.id FROM t WHERE t.k IN <in>(SELECT VALUE CASE WHEN r.v = 0 THEN JSON('1') \
         ELSE r.k END FROM r)<ni>",
        "SELECT VALUE t.id FROM t WHERE t.id < 4 AND t.k IN <in>(SELECT VALUE CASE WHEN r.v = 0 THEN JSON('1') \
         ELSE r.k END FROM r WHERE r.k = t.id)<ni>",
        "SELECT VALUE t.id FROM t WHERE CASE WHEN t.id = 3 THEN JSON('1') ELSE t.id END \
         IN <in>(SELECT VALUE r.k FROM r)<ni>",
        "SELECT VALUE t.id FROM t WHERE CASE WHEN t.id > 1 THEN JSON('1') ELSE t.id END \
         IN <in>(SELECT VALUE CASE WHEN r.k = 1 THEN 0e0 ELSE NULL END FROM r WHERE r.k = t.id)<ni>",
        "SELECT VALUE t.id FROM t WHERE CASE WHEN t.id > 1 THEN JSON('1') ELSE t.id END \
         IN <in>(SELECT VALUE NULL FROM r)<ni>",
    ] {
        let outcomes = assert_same(query, &tables);
        failed += outcomes.iter().filter(|o| o.error.is_some()).count();
    }
    assert!(
        failed >= 10,
        "only {failed} runs failed, so little was tested"
    );
}

/// A join reads rows ahead, of which only some raised an error in an earlier join.
#[test]
fn a_row_read_ahead_keeps_its_error() {
    let ids = |n: i64| {
        (1..=n)
            .map(|id| format!("{{id: {id}}}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let (t, r) = (format!("[{}]", ids(12)), format!("[{}]", ids(1)));
    for id in 1..=12 {
        let query = format!(
            "SELECT VALUE t.id FROM t, r, r AS s WHERE <on>4 / (t.id - {id}) < 100 AND r.id = t.id - t.id + 1 \
             AND s.id = r.id + 100<no>"
        );
        for outcome in assert_same(&query, &[("t", &t), ("r", &r)]) {
            assert!(outcome.error.is_some(), "{outcome:?}");
        }
    }
}

/// The conditions of a WHERE in any order, of which some raise an error, or give NULL or MISSING, for some rows.
#[test]
fn conditions_in_any_order_are_the_same() {
    const SOURCES: usize = 4;
    const ROUNDS: usize = 400;
    let mut rng = Rng(23);
    let (mut joined, mut failed, mut gave_rows) = ([0; SOURCES], 0, 0);
    for round in 0..ROUNDS {
        // One odd value in a few of the tables: JSON does not compare, and strict mode refuses an absent field
        let tables: Vec<String> = (0..SOURCES)
            .map(|_| {
                let size = 5 + rng.below(4);
                let odd = rng.below(3 * size);
                let row = |id: usize, rng: &mut Rng| {
                    let key = match (id == odd, rng.below(4)) {
                        (true, 0) => "JSON('1')",
                        (true, 1) => "NULL",
                        (true, 2) => "MISSING",
                        (true, _) => "'a'",
                        (_, i) => ["1", "2", "3", "2.0"][i],
                    };
                    let d = if id + 1 == odd { 0 } else { 1 + rng.below(3) };
                    format!("{{'id': {id}, 'k': {key}, 'd': {d}}}")
                };
                let rows: Vec<_> = (0..size).map(|id| row(id, &mut rng)).collect();
                format!("<<{}>>", rows.join(", "))
            })
            .collect();
        let count = 2 + rng.below(SOURCES - 1);
        let mut conditions: Vec<String> = (1..count)
            .map(|i| format!("s{}.k = s{i}.k", rng.below(i)))
            .collect();
        for _ in 0..rng.below(4) {
            let (i, j) = (rng.below(count), rng.below(count));
            let condition = match rng.below(6) {
                0 => format!("6 / s{i}.d > 1"),
                1 => format!("s{i}.k <> s{j}.id"),
                2 => format!("s{i}.d <= s{j}.k"),
                3 => format!("s{i}.d = 6 / s{j}.d"),
                4 => format!("s{i}.k < 3"),
                _ => format!("s{i}.d + s{j}.d < 6"),
            };
            conditions.insert(rng.below(conditions.len() + 1), condition);
        }
        for i in (1..conditions.len()).rev() {
            conditions.swap(i, rng.below(i + 1));
        }
        let from: Vec<_> = (0..count)
            .map(|i| format!("{} AS s{i}", tables[i]))
            .collect();
        let ids: Vec<_> = (0..count).map(|i| format!("s{i}.id")).collect();
        let query = format!(
            "SELECT VALUE [{}] FROM {} WHERE <on>{}<no>",
            ids.join(", "),
            from.join(", "),
            conditions.join(" AND "),
        );
        for mode in MODES {
            let (expected, _, is_join) = run(&unjoined(&query), &[], &Settings::new(mode, 1));
            assert!(!is_join);
            // The same with a LIMIT that ends it at some row, or before its error
            let limited = format!("{query} LIMIT {}", 1 + rng.below(expected.rows.len() + 1));
            let plain = run(&unjoined(&limited), &[], &Settings::new(mode, 1)).0;
            for limit in [DEFAULT_MAX_JOIN_MEMORY, 1_000, 1] {
                let (actual, ..) = run(&self::joined(&limited), &[], &Settings::new(mode, limit));
                assert_eq!(actual, plain, "round {round}, {mode:?}, {limit}: {limited}");
            }
            failed += usize::from(expected.error.is_some());
            gave_rows += usize::from(expected.rows.len() > 1);
            let (_, plan) = start_vm(&self::joined(&query), &[], mode, ExecutionContext::new());
            joined[joins(&plan)] += 1;
            for limit in [DEFAULT_MAX_JOIN_MEMORY, 1_000, 1] {
                let (actual, ..) = run(&self::joined(&query), &[], &Settings::new(mode, limit));
                assert_eq!(
                    actual, expected,
                    "round {round}, {mode:?}, {limit}: {query}"
                );
            }
        }
    }
    assert!(joined.iter().all(|&n| n > ROUNDS / 10), "{joined:?}");
    assert!(
        failed > ROUNDS / 5 && gave_rows > ROUNDS / 5,
        "{failed} failed, {gave_rows} gave rows"
    );
}

/// A join that stops early, at any of its rows, gives the same, and reads no row twice before a nested loop would.
#[test]
fn a_join_that_stops_early_is_the_same() {
    /// The rows of the kept side that a join reads ahead, of each of the two sides that a FULL JOIN keeps.
    const AHEAD: usize = 2 * 5;
    let rows = |n: usize, key: fn(usize) -> &'static str| {
        let rows: Vec<_> = (0..n)
            .map(|id| format!("{{id: {id}, k: {}}}", key(id)))
            .collect();
        format!("[{}]", rows.join(", "))
    };
    /// About how many LIMITs each query gets.
    const LIMITED: usize = 30;
    const KEPT: usize = 8;
    const OTHER: usize = 9;
    let t = rows(KEPT, |id| ["1", "1", "2", "null", "5"][id % 5]);
    let r = rows(OTHER, |id| ["1", "2", "1", "3"][id % 4]);
    let o = rows(KEPT * OTHER, |_| "1");
    let tables = [("t", &*t), ("r", &*r), ("o", &*o)];
    for from in [
        "FROM t, r WHERE <on>t.k = r.k<no>",
        "FROM t, r WHERE <on>t.k = r.k AND r.id >= 0<no>",
        "FROM t, r, r AS s WHERE <on>r.id <> s.k AND t.k = r.k<no>",
        "FROM t, r, r AS s WHERE <on>r.k = s.k AND t.k = r.k<no>",
        "FROM t JOIN r ON <on>t.k = r.k<no>",
        "FROM t LEFT JOIN r ON <on>t.k = r.k<no>",
        "FROM r RIGHT JOIN t ON <on>t.k = r.k<no>",
        "FROM t FULL JOIN r ON <on>t.k = r.k<no>",
        "FROM t LEFT JOIN (r JOIN r AS s ON <on>r.k = s.k<no>) ON <on>t.k = r.k<no>",
    ] {
        let query = format!("SELECT VALUE [t.id, r.id] {from}");
        let read = |query: &str| {
            let before = ROWS_READ.get();
            run(
                query,
                &tables,
                &Settings::new(MODES[0], DEFAULT_MAX_JOIN_MEMORY),
            );
            // `run` runs it twice
            (ROWS_READ.get() - before) / 2
        };
        let all = assert_same(&query, &tables)[0].rows.len();
        assert!(all > 2 * OTHER, "{all}");
        assert!(read(&joined(&query)) < read(&unjoined(&query)), "{query}");
        for limit in (1..=all).step_by(1 + all / LIMITED) {
            let query = format!("{query} LIMIT {limit}");
            assert_same(&query, &tables);
            let (now, nested) = (read(&joined(&query)), read(&unjoined(&query)));
            // The second half of a FULL JOIN reads `t` at most once more
            let more = if from.contains("FULL") { KEPT } else { 0 };
            assert!(
                now <= nested + AHEAD + more,
                "{now} rows, a nested loop {nested}: {query}"
            );
        }
        // One that starts again after it stopped early
        let (from, and) = match from.contains("WHERE") {
            true => (
                from.replace(NO, ""),
                format!(" AND t.id * {OTHER} + r.id > o.id<no>"),
            ),
            false => (
                from.to_string(),
                format!(" WHERE t.id * {OTHER} + r.id > o.id"),
            ),
        };
        for query in [
            format!("SELECT VALUE o.id FROM o WHERE EXISTS (SELECT 1 {from}{and}<end>)"),
            format!("SELECT VALUE (SELECT VALUE [t.id, r.id] {from}{and} LIMIT {OTHER}) FROM o"),
        ] {
            assert_same(&query, &tables);
        }
    }
}

/// The rows that a join keeps count towards its memory limit, and so do their keys. Past it, the join reads the
/// other side again, for a batch of rows.
#[test]
fn a_join_past_its_memory_reads_again() {
    let rows = |n: usize| {
        let rows: Vec<_> = (0..n).map(|id| format!("{{id: {id}, k: {id}}}")).collect();
        format!("[{}]", rows.join(", "))
    };
    let (t, r) = (rows(8), rows(50));
    let tables = [("t", &*t), ("r", &*r)];
    let query = joined("SELECT VALUE [t.id, r.id] FROM t JOIN r ON <on>t.k = r.k<no>");
    let read = |limit| {
        let before = ROWS_READ.get();
        run(&query, &tables, &Settings::new(MODES[0], limit));
        ROWS_READ.get() - before
    };
    // Two nested loops, and then nothing, or two batches
    let runs = 2;
    let (table, batches) = (runs * (8 + 2 * 50), runs * (8 + 4 * 50));
    let (mut too_small, mut enough) = (4_000, DEFAULT_MAX_JOIN_MEMORY);
    assert_eq!((read(too_small), read(enough)), (batches, table));
    // Up to the last byte: how many the table takes depends on the size of a pointer
    while enough - too_small > 1 {
        let limit = too_small + (enough - too_small) / 2;
        match read(limit) {
            rows if rows == table => enough = limit,
            rows => {
                assert_eq!(rows, batches, "{limit}");
                too_small = limit;
            }
        }
    }
}

/// The conditions after the keys fail on an inner row that a run for a batch of outer rows need not read to
/// find the matches: one with no outer row's key, next to an outer key that is NULL or MISSING, and one whose
/// key has a match already.
#[test]
fn an_error_after_the_keys_is_the_same() {
    let query =
        "SELECT VALUE t.id FROM t WHERE EXISTS (SELECT 1 FROM r WHERE r.k = t.k AND 1 / r.v = 1<end>)";
    let inner = "[{k: 1, v: 1}, {k: 2, v: 1}, {k: 3, v: 0}]";
    for (t, r) in [
        ("[{id: 1, k: 2}, {id: 2, k: 1}, {id: 4, k: null}]", inner),
        ("[{id: 1, k: 2}, {id: 2, k: 1}, {id: 4}]", inner),
        (
            "[{id: 1, k: 5}, {id: 2, k: 5}, {id: 3, k: 1}]",
            "[{k: 1, v: 1}, {k: 2, v: 1}, {k: 1, v: 0}]",
        ),
    ] {
        let outcomes = assert_same(query, &[("t", t), ("r", r)]);
        assert!(outcomes.iter().any(|o| o.error.is_some()), "{outcomes:?}");
    }
}

/// When a run for a batch of outer rows fails, each row after it runs the subquery, also the row that was read
/// but had no room in the batch.
#[test]
fn no_row_is_lost_when_a_run_for_a_batch_fails() {
    let query =
        "SELECT VALUE t.id FROM t WHERE EXISTS (SELECT 1 / r.v FROM r WHERE r.k = t.k<end>)";
    let t = "[{id: 1, k: 2}, {id: 2, k: 1}, {id: 3, k: null}, {id: 4, k: 2}, {id: 5, k: 1}, {id: 6, k: 2}]";
    let r = "[{k: 1, v: 1}, {k: 2, v: 1}, {k: 3, v: 0}]";
    for outcome in assert_same(query, &[("t", t), ("r", r)]) {
        assert_eq!((outcome.rows.len(), outcome.error), (5, None));
    }
}

/// A LIMIT that ends before the row that fails gives no error, though a batch reads past it.
#[test]
fn a_limit_ends_before_an_error_read_ahead() {
    let t = "[{id: 1, d: 1}, {id: 2, d: 1}, {id: 3, d: 0}]";
    let tables = [("t", t), ("r", "[{k: 1}, {k: 2}, {k: 3}]")];
    let query = "SELECT VALUE x.id FROM (SELECT VALUE t FROM t) AS x, <<1 / x.d>> AS y \
                 WHERE EXISTS (SELECT 1 FROM r WHERE r.k = x.id<end>)";
    let outcomes = assert_same(query, &tables);
    assert!(outcomes[1].error.is_some(), "{outcomes:?}");
    for outcome in assert_same(&format!("{query} LIMIT 2"), &tables) {
        assert_eq!((outcome.rows.len(), outcome.error), (2, None));
    }
}

#[test]
fn the_plan_has_a_join_only_where_it_can_be_one() {
    let tables = [
        ("t", "$bag::[{k: 1, v: 1}]"),
        ("r", "$bag::[{k: 1, v: true}]"),
    ];
    let has_join = |query: &str, mode| run(query, &tables, &Settings::new(mode, 1)).2;
    for query in [
        // No equality, or none between the two rows
        "SELECT 1 FROM t WHERE EXISTS (SELECT 1 FROM r)",
        "SELECT 1 FROM t WHERE EXISTS (SELECT 1 FROM r WHERE r.k < t.k)",
        "SELECT 1 FROM t WHERE EXISTS (SELECT 1 FROM r WHERE r.k = 1)",
        "SELECT 1 FROM t WHERE EXISTS (SELECT 1 FROM r WHERE t.k = 1 AND r.k = 1)",
        "SELECT 1 FROM t WHERE EXISTS (SELECT 1 FROM r WHERE r.k = t.k OR r.k = 2)",
        "SELECT 1 FROM t WHERE EXISTS (SELECT 1 FROM r WHERE r.k + t.v = t.k)",
        // The outer row is read somewhere else too
        "SELECT 1 FROM t WHERE EXISTS (SELECT 1 FROM r WHERE r.k = t.k AND r.v = t.v)",
        "SELECT 1 FROM t WHERE EXISTS (SELECT t.v FROM r WHERE r.k = t.k)",
        // (in a FROM clause, `t` is the table)
        "SELECT 1 FROM t AS o WHERE EXISTS (SELECT 1 FROM r, <<o.v>> AS x WHERE r.k = o.k)",
        // The subquery does more than filter
        "SELECT 1 FROM t WHERE EXISTS (SELECT DISTINCT r.v FROM r WHERE r.k = t.k)",
        "SELECT 1 FROM t WHERE EXISTS (SELECT r.v FROM r WHERE r.k = t.k GROUP BY r.v)",
        // A subquery would run for more rows than now
        "SELECT 1 FROM t WHERE EXISTS (SELECT 1 FROM r WHERE r.k = t.k AND \
         EXISTS (SELECT 1 FROM t AS u WHERE u.k < r.k))",
        // The rows of a subquery are read, not only whether there is one
        "SELECT 1 FROM t WHERE COLL_COUNT(SELECT VALUE 1 FROM r WHERE r.k = t.k) > 0",
        "SELECT 1 FROM t WHERE t.k IN COALESCE(SELECT VALUE r.k FROM r)",
        "SELECT 1 FROM t WHERE t.k IN (SELECT VALUE r.k FROM r WHERE r.k < t.k)",
        "SELECT 1 FROM t WHERE t.k IN (SELECT VALUE r.k + t.v FROM r WHERE r.k = t.k)",
        "SELECT 1 FROM t WHERE COLL_COUNT(SELECT VALUE 1 FROM r) IN (SELECT VALUE r.k FROM r)",
        // In a FROM clause: no equality of the two sides, and one side that reads the other
        "SELECT 1 FROM t LEFT JOIN r ON r.k < t.k",
        "SELECT 1 FROM t LEFT JOIN r ON r.k = 1",
        "SELECT 1 FROM t LEFT JOIN r ON r.k + t.k = t.v AND r.k = t.k",
        "SELECT 1 FROM t LEFT JOIN r ON r.v AND r.k = t.k",
        "SELECT 1 FROM t LEFT JOIN r ON r.k = t.k OR r.k = 2",
        "SELECT 1 FROM t AS o LEFT JOIN (SELECT r.k AS k FROM r WHERE r.v = o.v) AS x ON x.k = o.k",
        "SELECT 1 FROM t AS o INNER JOIN o.arr AS x ON x.k = o.k",
        // In a WHERE: the row of a later source is read first, or not at all if no pair is left
        "SELECT 1 FROM t, r WHERE r.k < t.k",
        "SELECT 1 FROM t, r WHERE r.k = 1 AND t.k = 1",
        // What a condition computes from two sources can fail for a pair that a key behind it would leave out
        "SELECT 1 FROM t, r, t AS x WHERE x.k + r.k = 2 AND r.k = t.k AND x.k = r.k",
        "SELECT 1 FROM t, r, <<1 / 0>> AS x WHERE r.k = t.k",
        "SELECT 1 FROM t AS o, r AS i, o.arr AS x WHERE i.k = o.k",
        "SELECT 1 FROM t AS o, o.arr AS x WHERE x.k = o.k",
        "SELECT 1 FROM t FULL JOIN r ON r.k < t.k WHERE r.k = t.k",
        // An ON has no rows to keep for its subqueries
        "SELECT 1 FROM t LEFT JOIN r ON EXISTS (SELECT 1 FROM r AS x WHERE x.k = t.k)",
    ] {
        assert!(!has_join(query, EvaluationMode::Permissive), "`{query}`");
    }
    for (query, expected) in [
        ("SELECT 1 FROM t, r WHERE r.k = t.k", 1),
        (
            "SELECT 1 FROM t, r, t AS x WHERE r.k = t.k AND x.k < t.k",
            1,
        ),
        (
            "SELECT 1 FROM t, r, t AS x WHERE r.k = t.k AND x.k = r.k",
            2,
        ),
        (
            "SELECT 1 FROM t, r, <<1, 2>> AS x WHERE r.k = t.k AND x = r.k",
            2,
        ),
        ("SELECT 1 FROM t, r, <<1 / 0>> AS x WHERE x = t.k", 1),
        // The conditions may be in another order than the sources
        (
            "SELECT 1 FROM t, r, t AS x WHERE x.k = r.k AND r.k = t.k",
            2,
        ),
        (
            "SELECT 1 FROM t, r, t AS x WHERE x.k < 5 AND x.k < r.k AND r.k = t.k",
            1,
        ),
        // Each pass over a FULL JOIN is one
        ("SELECT 1 FROM t FULL JOIN r ON r.k = t.k", 2),
    ] {
        let context = ExecutionContext::new();
        let (_, plan) = start_vm(query, &tables, EvaluationMode::Permissive, context);
        assert_eq!(joins(&plan), expected, "`{query}`");
    }
    // A condition that may be no boolean is an error in an AND, in strict mode
    let query = "SELECT 1 FROM t WHERE EXISTS (SELECT 1 FROM r WHERE r.k = t.k AND r.v)";
    assert!(has_join(query, EvaluationMode::Permissive));
    assert!(!has_join(query, EvaluationMode::Strict));
}

/// A chain of `n` nodes, each with a number as its key and its name.
fn chain(n: usize) -> String {
    let nodes: Vec<String> = (0..n)
        .map(|i| format!("{{id: n{i}, labels: [\"N\"], payload: {{k: {i}}}}}"))
        .collect();
    let edges: Vec<String> = (1..n)
        .map(|i| format!("{{id: e{i}, labels: [\"E\"], ends: (n{} -> n{i})}}", i - 1))
        .collect();
    format!(
        "$graph::{{nodes: [{}], edges: [{}]}}",
        nodes.join(", "),
        edges.join(", ")
    )
}

/// The nodes that no edge ends at.
const NO_EDGE_IN: &str =
    "SELECT VALUE a.k FROM GRAPH_TABLE (g MATCH (x:N) COLUMNS (x.k AS k)) AS a \
    WHERE NOT EXISTS (SELECT 1 FROM GRAPH_TABLE (g MATCH (x)-[e:E]->(y) COLUMNS (y.k AS k)) AS b \
    WHERE b.k = a.k<end>)";

#[test]
fn a_graph_match_inside_runs_a_few_times() {
    let g = chain(1500);
    let tables = [("g", &*g)];
    let work = |query: &str, join_memory| {
        let settings = Settings {
            graph_work: usize::MAX,
            ..Settings::new(EvaluationMode::Permissive, join_memory)
        };
        let (outcome, work, _) = run(query, &tables, &settings);
        assert_eq!((outcome.rows.len(), outcome.error), (1, None));
        work
    };
    let count = |pattern: &str| {
        let query = format!(
            "SELECT VALUE COLL_COUNT(b) FROM <<(SELECT VALUE y FROM GRAPH_TABLE \
             (g MATCH {pattern} COLUMNS (y.k AS k)) AS y)>> AS b"
        );
        let settings = Settings::new(EvaluationMode::Permissive, 1);
        run(&query, &tables, &settings).1
    };
    let (outer, inner) = (count("(y:N)"), count("(x)-[e:E]->(y)"));
    let join = joined(NO_EDGE_IN);
    // The run that fills the table for the first row is the only one
    assert_eq!(work(&join, DEFAULT_MAX_JOIN_MEMORY), outer + inner);
    // One per batch. A run that does not fit is not charged
    let runs = (work(&join, 300_000) - outer) / inner;
    assert!((2..=6).contains(&runs), "{runs} runs");
    // An IN with an equality does the same
    let query = joined(
        "SELECT VALUE a.k FROM GRAPH_TABLE (g MATCH (x:N) COLUMNS (x.k AS k)) AS a WHERE a.k NOT IN \
         <in>(SELECT VALUE b.k FROM GRAPH_TABLE (g MATCH (x)-[e:E]->(y) COLUMNS (y.k AS k)) AS b \
         WHERE b.k = a.k)<ni>",
    );
    let settings = Settings {
        graph_work: usize::MAX,
        ..Settings::new(EvaluationMode::Permissive, DEFAULT_MAX_JOIN_MEMORY)
    };
    let (outcome, work, is_join) = run(&query, &tables, &settings);
    assert_eq!(
        (outcome.rows.len(), outcome.error, is_join),
        (1, None, true)
    );
    assert_eq!(work, outer + inner);
}

/// The match gives a row per element, as the plan shows, unless the subquery also reads the other node.
#[test]
fn an_exists_plans_a_row_per_element() {
    for (select, per_element) in [("b.k", true), ("b.j", false)] {
        let query = format!(
            "SELECT VALUE t.k FROM t WHERE EXISTS (SELECT {select} FROM GRAPH_TABLE \
             (g MATCH (x)-[e:E]->(y) COLUMNS (y.k AS k, x.k AS j)) AS b WHERE b.k = t.k)"
        );
        let g = chain(3);
        let tables = [("g", &*g), ("t", "[{k: 1}]")];
        let context = ExecutionContext::new();
        let (_, plan) = start_vm(&query, &tables, EvaluationMode::Permissive, context);
        assert_eq!(plan.contains("a row per element"), per_element, "{plan}");
    }
}

#[test]
fn a_graph_match_inside_gives_the_same() {
    let g = chain(30);
    let outcomes = assert_same(NO_EDGE_IN, &[("g", &g)]);
    assert_eq!(outcomes[0].rows.len(), 1);
}

/// A graph of 9 nodes and 30 edges, some parallel, some from a node to itself and some undirected. Of
/// its elements one in `odd` has no `k`, one that is NULL, or a string.
fn random_graph(rng: &mut Rng, odd: usize) -> String {
    let payload = |rng: &mut Rng| match rng.below(odd) {
        0 => ["", ", payload: {k: null}", ", payload: {k: \"a\"}"][rng.below(3)].to_string(),
        _ => format!(", payload: {{k: {}, j: {}}}", rng.below(6), rng.below(3)),
    };
    let nodes: Vec<String> = (0..9)
        .map(|i| {
            let label = ["N", "M"][rng.below(2)];
            format!("{{id: n{i}, labels: [\"{label}\"]{}}}", payload(rng))
        })
        .collect();
    let edges: Vec<String> = (0..30)
        .map(|i| {
            let ends = (rng.below(9), ["->", "--"][rng.below(4) / 3], rng.below(9));
            let ends = format!("(n{} {} n{})", ends.0, ends.1, ends.2);
            format!(
                "{{id: e{i}, labels: [\"E\"], ends: {ends}{}}}",
                payload(rng)
            )
        })
        .collect();
    let (nodes, edges) = (nodes.join(", "), edges.join(", "));
    format!("$graph::{{nodes: [{nodes}], edges: [{edges}]}}")
}

/// An `EXISTS` over a graph match that reads one element of each match, for which the match gives one
/// row per element, or more than one.
#[test]
fn a_row_per_element_gives_the_same() {
    let mut rng = Rng(7);
    let tables =
        [1, 6, 1000].map(|odd| (random_graph(&mut rng, odd), "[{k: 0}, {k: 1}, {k: 5}, {}]"));
    for (g, t) in &tables {
        for (pattern, columns, rest) in [
            ("(x)-[e:E]->(y)", "y.k AS k", ""),
            ("(x)-[e:E]->(y)", "y.k AS k, y.j AS j", " AND b.j < 2"),
            ("(x)-[e:E]->(y)", "y.k AS k, x.j AS j", " AND b.j < 2"),
            ("(x)-[e:E]->(y)", "y.k AS k, x.j AS j", ""),
            ("(x)-[e:E]-(y:N)<-[f]-(z)", "y.k AS k", ""),
            ("(x)-[e:E]-(y:N), (y)-[f]->(z)", "e.k AS k", ""),
            (
                "(x:N)-[e]->(y WHERE y.k > 2)",
                "x.k AS k, ELEMENT_ID(x) AS j",
                " AND b.j <> 'n1'",
            ),
            ("(x)-[e:E]->(y)", "y.k + 1 AS k", ""),
            ("(x)-[e:E]->(y)", "y.k AS k, y.j AS j", " AND b.j + 1 > t.k"),
        ] {
            for exists in ["EXISTS", "NOT EXISTS"] {
                for select in ["1", "b.k", "VALUE b.k + b.k"] {
                    let query = format!(
                        "SELECT VALUE t.k FROM t WHERE {exists} (SELECT {select} FROM GRAPH_TABLE \
                         (g MATCH {pattern} COLUMNS ({columns})) AS b WHERE b.k = t.k{rest}<end>)"
                    );
                    let tables = [("g", &**g), ("t", *t)];
                    if rest.contains("t.k") {
                        // It reads the outer row twice, so it is no join
                        for mode in MODES {
                            let settings = Settings::new(mode, 1);
                            let [with, without] = [joined(&query), unjoined(&query)]
                                .map(|query| run(&query, &tables, &settings));
                            assert_eq!(with.0, without.0, "{query} {mode:?}");
                            assert!(with.1 <= without.1, "{query} {mode:?}");
                        }
                        continue;
                    }
                    assert_same(&query, &tables);
                }
            }
        }
    }
}

/// The rows of a graph match on either side of a comma join and of a `FULL JOIN`.
#[test]
fn a_graph_match_in_from_gives_the_same() {
    let mut rng = Rng(7);
    for odd in [1, 6, 1000] {
        let g = random_graph(&mut rng, odd);
        let t = table(&mut rng, 20, &["0", "1", "1.0", "5", "null", "\"a\""], true);
        for (pattern, columns) in [
            ("(x)-[e:E]->(y)", "x.k AS k, y.j AS j"),
            ("(x)-[e:E]->(y WHERE y.k > x.k)", "x.k AS k, y.k AS j"),
            ("(x:N)-[e]->{0,2}(y)", "y.k AS k, x.j AS j"),
        ] {
            let m = format!("GRAPH_TABLE (g MATCH {pattern} COLUMNS ({columns})) AS m");
            for from in [
                format!("t, {m} WHERE <on>t.k = m.k<no>"),
                format!("{m}, t WHERE <on>m.j < 2 AND t.k = m.k<no>"),
                format!("t, {m}, t AS s WHERE <on>t.k = m.k AND s.v = m.j<no>"),
                format!("t FULL JOIN {m} ON <on>t.k = m.k<no>"),
                format!("{m} FULL JOIN t ON <on>t.k = m.k AND m.j < t.v<no>"),
            ] {
                let query = format!("SELECT VALUE [t.id, m.k, m.j] FROM {from}");
                assert_same(&query, &[("g", &g), ("t", &t)]);
            }
        }
    }
}

/// Where the work limit stops a query without a join, a join stops there too or goes further.
#[test]
fn the_graph_work_limit_stops_no_earlier() {
    let g = chain(20);
    let tables = [("g", &*g)];
    // The second one starts the join again for each `o`, which its inner side reads
    let once = NO_EDGE_IN.replace("NOT EXISTS", "EXISTS");
    let again = once.replace("<end>", " AND b.k < o<end>");
    let again = format!("SELECT VALUE COLL_COUNT({again}) FROM [5, 10, 15] AS o");
    for query in [once, again] {
        let (join, plain) = (joined(&query), unjoined(&query));
        let (mut further, mut stopped) = (0, 0);
        for join_memory in LIMITS {
            for graph_work in (0..6000).step_by(83) {
                let settings = Settings {
                    graph_work,
                    ..Settings::new(EvaluationMode::Permissive, join_memory)
                };
                let (with, _, is_join) = run(&join, &tables, &settings);
                let (without, ..) = run(&plain, &tables, &settings);
                assert!(
                    is_join && with.rows.starts_with(&without.rows),
                    "{settings:?}"
                );
                match (&with.error, &without.error) {
                    (None, Some(_)) => further += 1,
                    (with, without) => assert_eq!(with, without),
                }
                stopped += usize::from(with.error.is_some());
            }
        }
        assert!(further > 0 && stopped > 0, "{further} {stopped}");
    }
}

/// Joins nest as deep as subqueries may, on the stack of a spawned thread.
#[test]
fn joins_nest_as_deep_as_subqueries() {
    let query = (1..32).rev().fold(String::new(), |inside, depth| {
        let and = match inside.is_empty() {
            true => String::new(),
            false => format!(" AND {inside}"),
        };
        let outer = depth - 1;
        format!("EXISTS (SELECT 1 FROM t AS t{depth} WHERE t{depth}.k = t{outer}.k{and})")
    });
    let query = format!("SELECT VALUE t0.k FROM t AS t0 WHERE {query}");
    for limit in [DEFAULT_MAX_JOIN_MEMORY, 1] {
        let settings = Settings::new(EvaluationMode::Permissive, limit);
        let (outcome, _, joined) = run(&query, &[("t", "[{k: 1}, {k: 2}]")], &settings);
        assert!(joined);
        assert_eq!((outcome.rows.len(), outcome.error), (2, None));
    }
}

#[test]
fn a_null_or_missing_key_matches_nothing() {
    let tables = [
        (
            "t",
            "[{id: 1, k: 1}, {id: 2, k: null}, {id: 3}, {id: 4, k: 2}]",
        ),
        ("r", "[{k: null}, {}, {k: 1e0}]"),
    ];
    let ids = |ion: &str| match parse_ion(ion) {
        Value::List(ids) => ids.iter().cloned().collect::<Vec<_>>(),
        other => panic!("{other:?}"),
    };
    let missing =
        "SELECT VALUE t.id FROM t WHERE NOT EXISTS (SELECT 1 FROM r WHERE r.k = t.k<end>)";
    for (query, expected) in [(QUERIES[0], "[1]"), (missing, "[2, 3, 4]")] {
        let query = joined(query);
        for limit in LIMITS {
            let context = ExecutionContext::new().with_max_join_memory(limit);
            let (mut vm, plan) = start_vm(&query, &tables, EvaluationMode::Permissive, context);
            assert!(is_join(&plan), "`{query}`");
            let (rows, _) = read_rows(&query, &mut vm, usize::MAX);
            assert_eq!(rows, ids(expected), "`{query}`, limit {limit}");
        }
    }
}
