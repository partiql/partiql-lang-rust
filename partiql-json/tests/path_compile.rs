//! A port of PLK 1.9.0's `JsonPathsTest` (`partiql-spi/src/test/kotlin/org/partiql/spi/internal/value/json/path/JsonPathsTest.kt`),
//! and tests of `bind` and serialization. PLK's fourth test, `json_path_check returns true or raises the compile
//! error`, is not ported: PLK's planner calls that hidden function to check a path, and lowering here calls `compile`.

use partiql_json::path::{compile, PathError, PathErrorCode};

fn error(path: &str, names: &[&str]) -> PathError {
    compile(path, names).expect_err(path)
}

#[test]
fn a_bad_path_is_invalid_json_path_with_its_reason_and_offset() {
    let e = error("lax $.", &[]);
    assert_eq!(e.code(), PathErrorCode::InvalidJsonPath);
    assert_eq!(e.code().name(), "INVALID_JSON_PATH");
    assert_eq!(e.offset(), Some(6));
    assert_eq!(e.reason(), Some("The path ends unexpectedly"));
}

#[test]
fn a_passing_name_binds_the_variable_with_the_same_text() {
    compile("lax $foo", &["foo"]).expect("binds");
    compile("lax $FOO", &["FOO"]).expect("binds");
    // SQL:2023 SR 4: every named variable needs a PASSING argument.
    let e = error("lax $FOO", &["foo"]);
    assert_eq!(e.code(), PathErrorCode::InvalidJsonPath);
    assert_eq!(e.reason(), Some("no PASSING argument is named FOO"));
    assert_eq!(e.offset(), None);
    assert_eq!(error("lax $x", &[]).code(), PathErrorCode::InvalidJsonPath);
}

#[test]
fn two_passing_arguments_with_the_same_name_are_not_supported_yet() {
    assert_eq!(
        error("lax $", &["a", "a"]).code(),
        PathErrorCode::FeatureNotSupported
    );
    // Before the reader's errors.
    assert_eq!(
        error("lax $.", &["a", "a"]).code(),
        PathErrorCode::FeatureNotSupported
    );
    // PLK names the first name, in the order of first occurrence, that occurs twice.
    let e = error("lax $", &["a", "b", "b", "a"]);
    assert_eq!(
        e.to_string(),
        "Feature not supported: two PASSING arguments named a."
    );
    let e = error("lax $", &["c", "b", "a", "b", "a"]);
    assert_eq!(
        e.to_string(),
        "Feature not supported: two PASSING arguments named b."
    );
}

#[test]
fn a_reader_error_comes_before_an_unbound_variable() {
    assert_eq!(error("lax $x.", &[]).offset(), Some(7));
}

#[test]
fn the_first_unbound_variable_in_source_order_is_named() {
    let e = error("lax $b + $a ? (@ starts with $c)", &["a"]);
    assert_eq!(e.reason(), Some("no PASSING argument is named b"));
}

#[test]
fn bind_maps_each_slot_to_its_passing_argument() {
    use partiql_json::path::ir::PathExpr;
    let names = ["unused", "y", "x"];
    let p = compile("lax $x[$y] ? (@ == $x)", &names).expect("compiles");
    let vars: Vec<&str> = p.variables().iter().map(|v| &**v).collect();
    assert_eq!(vars, ["x", "y"]);
    let PathExpr::Filter { base, .. } = p.root() else {
        panic!("{p:?}")
    };
    let PathExpr::Elements { base, subscripts } = &**base else {
        panic!("{p:?}")
    };
    let (PathExpr::Variable(x), Some(PathExpr::Variable(y))) =
        (&**base, subscripts.first().map(|s| s.from()))
    else {
        panic!("{p:?}")
    };
    let b = p.bind(&names).expect("binds");
    assert_eq!(b.slot_count(), 2);
    assert_eq!(
        (b.passing_index(*x), b.passing_index(*y)),
        (Some(2), Some(1))
    );
    assert_eq!(p.variable(*x), Some("x"));
    assert!(p.bind(&["x"]).is_err());
    // As in `compile`, two arguments with one name are not supported.
    let e = p.bind(&["x", "y", "x"]).expect_err("a repeated name");
    assert_eq!(e.code(), PathErrorCode::FeatureNotSupported);
}

#[test]
fn equal_paths_have_equal_source_and_variables() {
    let a = compile("lax $.a", &[]).expect("compiles");
    let b = compile("lax $.a", &["v"]).expect("compiles");
    let c = compile("lax $ . a", &[]).expect("compiles");
    assert_eq!(a, b);
    assert_ne!(a, c);
    assert_eq!(format!("{c:?}"), "(lax (member $ \"a\"))");
}

#[test]
fn a_literal_reads_back_from_the_path() {
    use partiql_json::path::ir::PathExpr;
    use partiql_json_item::{JsonKind, JsonScalar};
    let p = compile("lax 'a' + 1.5e0", &[]).expect("compiles");
    let PathExpr::Binary { left, right, .. } = p.root() else {
        panic!("{p:?}");
    };
    let (PathExpr::Literal(l), PathExpr::Literal(r)) = (&**left, &**right) else {
        panic!("{p:?}");
    };
    assert!(matches!(
        p.literal(*l).and_then(|v| v.scalar()),
        Some(JsonScalar::String("a"))
    ));
    assert!(
        matches!(p.literal(*r).and_then(|v| v.scalar()), Some(JsonScalar::Double(d)) if d == 1.5)
    );
    let null = compile("lax null", &[]).expect("compiles");
    let PathExpr::Literal(n) = null.root() else {
        panic!()
    };
    assert_eq!(null.literal(*n).map(|v| v.kind()), Some(JsonKind::Null));
}

#[cfg(feature = "serde")]
mod serde_round_trip {
    use partiql_json::path::{compile, JsonPath, MAX_DEPTH};

    #[test]
    fn a_path_serializes_as_its_source_and_variables() {
        let p = compile("strict $x.a ? (@ > $y)", &["y", "x"]).expect("compiles");
        let json = serde_json::to_string(&p).expect("serializes");
        assert_eq!(
            json,
            r#"{"source":"strict $x.a ? (@ > $y)","variables":["x","y"]}"#
        );
        let back: JsonPath = serde_json::from_str(&json).expect("deserializes");
        assert_eq!(back, p);
        assert_eq!(back.to_sexp(), p.to_sexp());
    }

    #[test]
    fn a_deserialized_path_passes_the_same_checks_as_a_compile() {
        let deep = format!("lax ${}", ".a".repeat(MAX_DEPTH));
        let json = serde_json::json!({ "source": deep, "variables": [] }).to_string();
        let e = serde_json::from_str::<JsonPath>(&json).expect_err("too deep");
        assert!(e.to_string().contains("path depth"), "{e}");
        for json in [
            r#"{"source":"lax $x","variables":[]}"#,
            r#"{"source":"lax $x","variables":["x","y"]}"#,
            r#"{"source":"lax $x + $y","variables":["y","x"]}"#,
        ] {
            assert!(serde_json::from_str::<JsonPath>(json).is_err(), "{json}");
        }
    }
}
