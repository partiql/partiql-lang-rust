//! The query operators over JSON text, with member reads and without. A path of member steps over text is read in
//! one pass, with no tape, and must give what the parser and the evaluator give: the same result, or the same error
//! with the same fields. The tests and the `fuzz_member_read` target share this file.

use partiql_json::cast::SqlJsonType;
use partiql_json::ops::{
    json_exists, json_query, json_value, JsonExistsOn, JsonOpSite, JsonQueryOn, JsonQueryOptions,
    JsonQuotes, JsonValueOptions, JsonWrapper, OpCx, OpScratch, SqlIn, UNUSED_DATE,
};
use partiql_json::path::PathLimits;

const VALUES: &[(SqlJsonType, bool)] = &[
    (SqlJsonType::String, false),
    (SqlJsonType::String, true),
    (SqlJsonType::Integer, true),
    (SqlJsonType::Varchar(Some(3)), true),
];

/// Every answer of the three operators for one text, as `Debug` prints it, which shows each field of an error.
fn answers(
    site: &JsonOpSite,
    text: &str,
    limits: PathLimits,
    scratch: &mut OpScratch,
) -> Vec<String> {
    use JsonQueryOn::{EmptyArray, EmptyObject, Null};
    use JsonQuotes::{Keep, Omit};
    use JsonWrapper::{Conditional, Unconditional, Without};
    let cx = OpCx::new(limits, UNUSED_DATE);
    let mut out = Vec::new();
    for &(returning, defaults) in VALUES {
        let options = JsonValueOptions::new(returning, defaults, defaults);
        let r = json_value(site, &options, SqlIn::String(text), &[], scratch, &cx);
        out.push(format!("JSON_VALUE {returning:?} {r:?}"));
    }
    for (returning, wrapper, quotes, on_empty, on_error) in [
        (None, Without, Keep, Null, Null),
        (None, Without, Omit, EmptyArray, EmptyObject),
        (None, Conditional, Keep, EmptyArray, EmptyObject),
        (None, Unconditional, Keep, EmptyArray, EmptyObject),
        (
            Some(SqlJsonType::Varchar(Some(3))),
            Without,
            Keep,
            EmptyArray,
            EmptyObject,
        ),
    ] {
        let options = JsonQueryOptions::new(returning, wrapper, quotes, on_empty, on_error);
        let r = json_query(site, &options, SqlIn::String(text), &[], scratch, &cx);
        out.push(format!("JSON_QUERY {options:?} {r:?}"));
    }
    let r = json_exists(
        site,
        JsonExistsOn::Unknown,
        SqlIn::String(text),
        &[],
        scratch,
        &cx,
    );
    out.push(format!("JSON_EXISTS {r:?}"));
    out
}

/// The two ways, each with a scratch it keeps from one text to the next.
pub struct Ways {
    /// Tries a member read on every call.
    reads: OpScratch,
    /// Backs off after a member read gives up, as an engine's scratch does.
    warm: OpScratch,
    without: OpScratch,
}

impl Ways {
    pub fn new() -> Self {
        Ways {
            reads: OpScratch::always_reading_members(),
            warm: OpScratch::new(),
            without: OpScratch::without_member_reads(),
        }
    }

    /// Panics if the ways differ on `text`.
    pub fn check(&mut self, site: &JsonOpSite, text: &str, limits: PathLimits) {
        let want = answers(site, text, limits, &mut self.without);
        let got = answers(site, text, limits, &mut self.reads);
        assert_eq!(got, want, "{:?} over {text:?}, {limits:?}", site.path());
    }

    /// As [`check`](Self::check), for a scratch that backs off too.
    pub fn check_warm(&mut self, site: &JsonOpSite, text: &str, limits: PathLimits) {
        self.check(site, text, limits);
        let want = answers(site, text, limits, &mut self.without);
        let got = answers(site, text, limits, &mut self.warm);
        assert_eq!(got, want, "{:?} over {text:?}, {limits:?}", site.path());
    }
}
