//! Problems found while planning, and the listener that receives them.
//!
//! Planning reports a problem and continues: a failed expression becomes an error node (see
//! [`partiql_ir::RexOp::Error`]) and a plan always comes back. The listener receives the
//! problems once the statement is planned: first those found converting the query (constructs
//! not handled yet, nesting too deep), then those found typing it, each group in the order
//! found. Whether a problem makes planning fail is the listener's choice
//! ([`ProblemListener::report`] returning [`Aborted`], which drops the plan).

use std::fmt::{Display, Formatter};

use partiql_common::syntax::location::{BytePosition, Location};

/// What kind of problem was found. Each code has a fixed [`Severity`].
///
/// EXPERIMENTAL: more codes come with more of the typed planner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ProblemCode {
    /// A variable reference resolves to no single local binding, table or field; also a symbol
    /// step whose row has no field of that name. A variable that names several bindings reports
    /// this code too, as in the reference typing results ([`ProblemCode::VarRefAmbiguous`] is
    /// only for an ORDER BY name). A warning: an unresolved variable is typed as an absent
    /// value (`Undefined`), a symbol step without a field as `DYNAMIC`.
    VarRefNotFound,
    /// An ORDER BY name is the alias of several select items. An error (no reference typing
    /// result records this problem yet); the name is then resolved as a variable.
    VarRefAmbiguous,
    /// A path key step (`x['k']`, `x."k"`) can never produce a value.
    PathKeyNeverSucceeds,
    /// A path symbol step (`x.k`) can never produce a value.
    PathSymbolNeverSucceeds,
    /// A path index step (`x[0]`) can never produce a value.
    PathIndexNeverSucceeds,
    /// A routine's arguments match none of its overloads (or `TUPLEUNION` has a non-struct
    /// argument). A warning, as in the reference typing results; the call is an error node.
    FunctionTypeMismatch,
    /// A call names no scalar routine on the session's routine path, or none with an overload
    /// of the call's number of arguments (or a name that only an operator may use: one starting
    /// with [`partiql_catalog::typed::HIDDEN_ROUTINE_PREFIX`]). Also reported for a call before
    /// `OVER` that names no window function of SQL (`foo(a) OVER (...)`).
    FunctionNotFound,
    /// A call names several routines it cannot choose between: two in one catalog, or a scalar
    /// routine and an aggregation.
    FunctionAmbiguous,
    /// A call's argument always evaluates to `MISSING` (it is `MISSING`, failed to plan, or is
    /// read from such a value: a variable, a row's field, a scalar subquery's column) and the
    /// routine returns `MISSING` for a `MISSING` argument. A warning; the call is planned. Not
    /// yet reported for a value read through `UNION`, `INTERSECT` or `EXCEPT`, a window call or
    /// a collection of rows of several types.
    AlwaysMissing,
    /// No `CAST` from the operand's type to the target type exists. A warning; the cast is an
    /// error node.
    UndefinedCast,
    /// An expression has a type its position does not take: a LIMIT or OFFSET that is not a
    /// number. A warning, as in the reference typing results (`TestProvider/048` and `/050`);
    /// the expression is an error node.
    TypeUnexpected,
    /// A scalar subquery (a SELECT list used as an expression) selects other than exactly one
    /// column. An error, as in the reference typing results (`basics/subquery-01`); the subquery
    /// is typed as its first column (`DYNAMIC` without one).
    DegreeViolationScalarSubquery,
    /// The two sides of a set operation (`UNION`, `INTERSECT`, `EXCEPT`) have a different number
    /// of columns, or columns without a supertype, or a supertype holding `DYNAMIC`. An error,
    /// as in the reference typing results (`unionSchemaCases/009`), which then report an
    /// [`ProblemCode::InternalError`] and plan the whole statement as an error node; the typed
    /// planner does the same. A failed side has no columns, so a set operation over one reports
    /// this code too (`tpc_ds/query33`); typing stops at the enclosing `SELECT`.
    SetOpSchemaIncompatible,
    /// An `EXCLUDE` path names nothing in the type of its variable. A warning, as in the
    /// reference typing results (`excludeCases/024`); the path is kept in the plan. Also
    /// reported, with [`ProblemCode::VarRefNotFound`], for a path whose variable is no binding
    /// or is ambiguous: that path is dropped from the plan, so it excludes nothing. An `EXCLUDE`
    /// in an inlined WITH element is reported once more for each reference to the element, a
    /// valid one too, as the reference typer checks it again there (see the typer's WITH
    /// documentation).
    InvalidExcludePath,
    /// A type written in the query has a parameter out of range (a zero length, a decimal scale
    /// above its precision, ...). Also reported for the precision of a datetime literal out of
    /// range or not an integer (`TIME(10) '..'`), as for a `CAST` target; the reference rejects
    /// that literal as it rejects malformed text, so this code differs from it on purpose.
    /// Also reported for an interval qualifier whose range is out of order or mixes year-month
    /// and day-time fields (no reference typing result records one).
    InvalidType,
    /// A broken invariant: the query holds a node the planner cannot handle (e.g. a parse-error
    /// placeholder), or the session or a catalog fails a lookup (e.g. its current catalog is
    /// missing). Problems the query causes have their own codes, except one class: a typed
    /// literal whose text is not a value of its type is reported with this code, as in the
    /// reference typing results, and the literal is an error node. That is a datetime literal
    /// with such text (`DATE ':2'`, `DATE '2023-02-29'`), and an interval literal whose string
    /// does not match its qualifier (`INTERVAL '1-2' DAY`, as the reference records for
    /// `tpc_h/tpc-h-01`).
    InternalError,
    /// The query uses a construct this planner does not type yet.
    NotImplemented,
    /// The query uses a construct that the reference typing results reject as not supported, and
    /// the planner plans it as they do: an error.
    ///
    /// Reported today for `WITH RECURSIVE` and a `WITH` column list. The `WITH` is then planned as
    /// usual, as recorded for reference release 1.6.1, the release the typing results come from:
    /// `WITH RECURSIVE` as a `WITH` whose elements do not see themselves (`TestProvider/000`), and
    /// a column list ignored (no record has one; release 1.6.1 ignores it). A later reference may
    /// plan both differently; regenerating the records would show it in the ledgers. The
    /// statement is still an error node where a `WITH` without them would be one (a body that is
    /// not a `SELECT`, a size limit).
    ///
    /// Also reported, as the reference typing results do (`TestProvider/066`), for `IGNORE NULLS`
    /// in a `LEAD` or `LAG` window function call, which is then typed as usual. The reference
    /// also reports this code for a window that references another window; this planner
    /// reports [`ProblemCode::NotImplemented`] for a named window.
    FeatureNotSupported,
    /// The query uses a construct that the reference marks as experimental: a warning.
    /// Reported for window functions as the reference typing results record it (`TestProvider/066`,
    /// `tpc_ds/query44`): once per window function call, at its [`Problem::location`], as the
    /// reference parser reports it, and once per window the call is planned as, without a
    /// location, as the reference typer reports it. The reference parser reports every call in
    /// the text; this planner reports a call when it converts it, so a call in a part of the
    /// statement that reports [`ProblemCode::NotImplemented`] first (a query block without
    /// FROM, with GROUP AS, ...) is not reported. The reference also reports it for `MAP`
    /// constructors, which report [`ProblemCode::NotImplemented`] here.
    Experimental,
    /// The query nests deeper than the planner handles ([`crate::MAX_NESTING`]).
    NestingTooDeep,
    /// Planning the query would exceed a size limit ([`crate::MAX_PROBLEMS`],
    /// [`crate::MAX_PLAN_SIZE`]).
    LimitExceeded,
}

impl ProblemCode {
    /// The code's name, e.g. `VAR_REF_NOT_FOUND`.
    pub fn name(self) -> &'static str {
        match self {
            ProblemCode::VarRefNotFound => "VAR_REF_NOT_FOUND",
            ProblemCode::VarRefAmbiguous => "VAR_REF_AMBIGUOUS",
            ProblemCode::PathKeyNeverSucceeds => "PATH_KEY_NEVER_SUCCEEDS",
            ProblemCode::PathSymbolNeverSucceeds => "PATH_SYMBOL_NEVER_SUCCEEDS",
            ProblemCode::PathIndexNeverSucceeds => "PATH_INDEX_NEVER_SUCCEEDS",
            ProblemCode::FunctionTypeMismatch => "FUNCTION_TYPE_MISMATCH",
            ProblemCode::FunctionNotFound => "FUNCTION_NOT_FOUND",
            ProblemCode::FunctionAmbiguous => "FUNCTION_AMBIGUOUS",
            ProblemCode::AlwaysMissing => "ALWAYS_MISSING",
            ProblemCode::UndefinedCast => "UNDEFINED_CAST",
            ProblemCode::TypeUnexpected => "TYPE_UNEXPECTED",
            ProblemCode::DegreeViolationScalarSubquery => "DEGREE_VIOLATION_SCALAR_SUBQUERY",
            ProblemCode::SetOpSchemaIncompatible => "SET_OP_SCHEMA_INCOMPATIBLE",
            ProblemCode::InvalidExcludePath => "INVALID_EXCLUDE_PATH",
            ProblemCode::InvalidType => "INVALID_TYPE",
            ProblemCode::InternalError => "INTERNAL_ERROR",
            ProblemCode::NotImplemented => "NOT_IMPLEMENTED",
            ProblemCode::FeatureNotSupported => "FEATURE_NOT_SUPPORTED",
            ProblemCode::Experimental => "EXPERIMENTAL",
            ProblemCode::NestingTooDeep => "NESTING_TOO_DEEP",
            ProblemCode::LimitExceeded => "LIMIT_EXCEEDED",
        }
    }

    /// The severity a problem with this code has.
    pub fn severity(self) -> Severity {
        match self {
            ProblemCode::VarRefNotFound
            | ProblemCode::PathKeyNeverSucceeds
            | ProblemCode::PathSymbolNeverSucceeds
            | ProblemCode::PathIndexNeverSucceeds
            | ProblemCode::FunctionTypeMismatch
            | ProblemCode::AlwaysMissing
            | ProblemCode::UndefinedCast
            | ProblemCode::TypeUnexpected
            | ProblemCode::InvalidExcludePath
            | ProblemCode::Experimental => Severity::Warning,
            ProblemCode::VarRefAmbiguous
            | ProblemCode::DegreeViolationScalarSubquery
            | ProblemCode::SetOpSchemaIncompatible
            | ProblemCode::FunctionNotFound
            | ProblemCode::FunctionAmbiguous
            | ProblemCode::InvalidType
            | ProblemCode::InternalError
            | ProblemCode::NotImplemented
            | ProblemCode::FeatureNotSupported
            | ProblemCode::NestingTooDeep
            | ProblemCode::LimitExceeded => Severity::Error,
        }
    }
}

impl Display for ProblemCode {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

/// How serious a problem is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub enum Severity {
    /// The plan is usable; some expression is typed as failing or absent.
    Warning,
    /// The plan does not mean what the query asked for.
    Error,
}

impl Severity {
    /// `WARNING` or `ERROR`.
    pub fn name(self) -> &'static str {
        match self {
            Severity::Warning => "WARNING",
            Severity::Error => "ERROR",
        }
    }
}

/// One problem found while planning.
///
/// A problem may have a source location: the byte range of the query text it is about, as the
/// parser's [`partiql_parser::Parsed::locations`] holds it (convert it to a line and column with
/// [`partiql_parser::Parsed::offsets`]). Only the problems that the reference parser reports with
/// a location have one, and only when the statement is planned with its locations
/// ([`crate::Planner::plan`]); the others have none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    code: ProblemCode,
    message: String,
    location: Option<Location<BytePosition>>,
}

impl Problem {
    /// A problem of `code`, described by `message`, without a location.
    pub fn new(code: ProblemCode, message: impl Into<String>) -> Self {
        Problem {
            code,
            message: message.into(),
            location: None,
        }
    }

    /// The problem at `location`, a byte range of the query text.
    pub fn with_location(mut self, location: Location<BytePosition>) -> Self {
        self.location = Some(location);
        self
    }

    /// The byte range of the query text the problem is about, when it has one.
    pub fn location(&self) -> Option<&Location<BytePosition>> {
        self.location.as_ref()
    }

    /// What kind of problem it is.
    pub fn code(&self) -> ProblemCode {
        self.code
    }

    /// How serious it is: fixed by its code.
    pub fn severity(&self) -> Severity {
        self.code.severity()
    }

    /// A description for people; its wording may change.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl Display for Problem {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} {}: {}",
            self.severity().name(),
            self.code,
            self.message
        )
    }
}

/// Planning was stopped by the listener, at `problem`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Aborted {
    /// The problem the listener stopped at.
    pub problem: Problem,
}

impl Display for Aborted {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "planning aborted: {}", self.problem)
    }
}

impl std::error::Error for Aborted {}

/// Receives the problems of a planning run (see the module documentation for their order).
///
/// The problems are reported once the statement is planned, so returning `Err` decides the
/// outcome but does not stop the work: it is not a way to bound planning time or memory (see
/// [`crate::MAX_NESTING`], [`crate::MAX_PROBLEMS`] and [`crate::MAX_PLAN_SIZE`] for those).
pub trait ProblemListener {
    /// Takes one problem; returning `Err` makes planning fail with that error, and the
    /// listener receives no further problems.
    fn report(&mut self, problem: Problem) -> Result<(), Aborted>;
}

/// A listener that keeps every problem and never aborts.
#[derive(Debug, Clone, Default)]
pub struct Collector {
    /// The problems reported, in the order the listener received them.
    pub problems: Vec<Problem>,
}

impl ProblemListener for Collector {
    fn report(&mut self, problem: Problem) -> Result<(), Aborted> {
        self.problems.push(problem);
        Ok(())
    }
}

/// A listener that keeps warnings and aborts at the first error.
#[derive(Debug, Clone, Default)]
pub struct AbortOnError {
    /// The warnings reported before planning finished or the first error stopped it.
    pub warnings: Vec<Problem>,
}

impl ProblemListener for AbortOnError {
    fn report(&mut self, problem: Problem) -> Result<(), Aborted> {
        match problem.severity() {
            Severity::Warning => {
                self.warnings.push(problem);
                Ok(())
            }
            Severity::Error => Err(Aborted { problem }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [ProblemCode; 21] = [
        ProblemCode::VarRefNotFound,
        ProblemCode::VarRefAmbiguous,
        ProblemCode::PathKeyNeverSucceeds,
        ProblemCode::PathSymbolNeverSucceeds,
        ProblemCode::PathIndexNeverSucceeds,
        ProblemCode::FunctionTypeMismatch,
        ProblemCode::FunctionNotFound,
        ProblemCode::FunctionAmbiguous,
        ProblemCode::AlwaysMissing,
        ProblemCode::UndefinedCast,
        ProblemCode::TypeUnexpected,
        ProblemCode::DegreeViolationScalarSubquery,
        ProblemCode::SetOpSchemaIncompatible,
        ProblemCode::InvalidExcludePath,
        ProblemCode::InvalidType,
        ProblemCode::InternalError,
        ProblemCode::NotImplemented,
        ProblemCode::FeatureNotSupported,
        ProblemCode::Experimental,
        ProblemCode::NestingTooDeep,
        ProblemCode::LimitExceeded,
    ];

    #[test]
    fn codes_have_distinct_names_and_fixed_severities() {
        let names: std::collections::BTreeSet<&str> = ALL.iter().map(|c| c.name()).collect();
        assert_eq!(names.len(), ALL.len());
        for c in ALL {
            assert_eq!(c.to_string(), c.name());
            assert!(c
                .name()
                .chars()
                .all(|ch| ch.is_ascii_uppercase() || ch == '_'));
            let errors = [
                ProblemCode::VarRefAmbiguous,
                ProblemCode::DegreeViolationScalarSubquery,
                ProblemCode::SetOpSchemaIncompatible,
                ProblemCode::FunctionNotFound,
                ProblemCode::FunctionAmbiguous,
                ProblemCode::InvalidType,
                ProblemCode::InternalError,
                ProblemCode::NotImplemented,
                ProblemCode::FeatureNotSupported,
                ProblemCode::NestingTooDeep,
                ProblemCode::LimitExceeded,
            ];
            let want = if errors.contains(&c) {
                Severity::Error
            } else {
                Severity::Warning
            };
            assert_eq!(c.severity(), want, "{c}");
        }
        assert_eq!(
            ProblemCode::FeatureNotSupported.name(),
            "FEATURE_NOT_SUPPORTED"
        );
        assert_eq!(ProblemCode::Experimental.name(), "EXPERIMENTAL");
        assert_eq!(Severity::Warning.name(), "WARNING");
        assert_eq!(Severity::Error.name(), "ERROR");
    }

    #[test]
    fn problems_print_their_severity_code_and_message() {
        let p = Problem::new(ProblemCode::VarRefNotFound, "variable x not found");
        assert_eq!(p.message(), "variable x not found");
        assert_eq!(p.severity(), Severity::Warning);
        assert_eq!(
            p.to_string(),
            "WARNING VAR_REF_NOT_FOUND: variable x not found"
        );
        let aborted = Aborted { problem: p };
        assert_eq!(
            aborted.to_string(),
            "planning aborted: WARNING VAR_REF_NOT_FOUND: variable x not found"
        );
    }

    #[test]
    fn collectors_keep_and_strict_listeners_stop_at_errors() {
        let warn = Problem::new(ProblemCode::PathKeyNeverSucceeds, "w");
        let err = Problem::new(ProblemCode::NotImplemented, "e");
        let mut all = Collector::default();
        assert!(all.report(warn.clone()).is_ok());
        assert!(all.report(err.clone()).is_ok());
        assert_eq!(all.problems, [warn.clone(), err.clone()]);
        let mut strict = AbortOnError::default();
        assert!(strict.report(warn.clone()).is_ok());
        assert_eq!(strict.report(err.clone()), Err(Aborted { problem: err }));
        assert_eq!(strict.warnings, [warn]);
    }
}
