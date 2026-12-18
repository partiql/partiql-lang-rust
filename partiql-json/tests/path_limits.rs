//! New tests of the reader's bounds: stack use on small threads in a debug build, linear time on long input, and
//! the rules that PLK's tables don't reach.

use std::time::{Duration, Instant};

use partiql_json::path::{compile, PathError, PathErrorCode, PathLimit};

const MB: usize = 1 << 20;

fn on_small_stack(kb: usize, f: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(kb * 1024)
        .spawn(f)
        .expect("a thread")
        .join()
        .expect("no panic or overflow");
}

fn limit(path: &str) -> Option<PathLimit> {
    compile(path, &[]).err().and_then(|e| e.limit())
}

#[test]
fn a_long_token_of_each_kind_lexes_on_a_256_kb_thread() {
    on_small_stack(256, || {
        compile(&format!("lax \"{}\"", "a".repeat(MB)), &[]).expect("a long string");
        compile(&format!("lax '{}'", "\\'".repeat(MB / 2)), &[]).expect("a long string of escapes");
        compile(&format!("lax $.{}", "a".repeat(MB)), &[]).expect("a long identifier");
        compile(&format!("lax $.{}", "\\u0061".repeat(MB / 6)), &[])
            .expect("a long escaped identifier");
        compile(&format!("lax ${}", "a".repeat(MB)), &[&"a".repeat(MB)]).expect("a long variable");
        compile(&format!("lax {}$", " ".repeat(MB)), &[]).expect("a long ASCII whitespace run");
        compile(&format!("lax {}$", "\u{3000}".repeat(MB / 3)), &[]).expect("a long U+3000 run");
        compile(
            &format!("lax {}$", "\n\u{a0}\u{feff}\u{2028}".repeat(MB / 8)),
            &[],
        )
        .expect("mixed whitespace");
        assert_eq!(
            limit(&format!("lax {}", "1".repeat(MB))),
            Some(PathLimit::NumberLength)
        );
        assert_eq!(
            limit(&format!("lax 0.{}", "1".repeat(MB))),
            Some(PathLimit::NumberLength)
        );
        assert_eq!(
            limit(&format!("lax 0x{}", "f".repeat(MB))),
            Some(PathLimit::NumberLength)
        );
        assert_eq!(
            limit(&format!("lax 1{}", "a".repeat(MB))),
            Some(PathLimit::NumberLength)
        );
    });
}

#[test]
fn a_bad_path_of_1_mb_fails_in_linear_time() {
    let paths = [
        format!("lax \"{}", "a".repeat(MB)),
        format!("lax {}", "\"\\\"".repeat(MB / 3)),
        format!("lax {}", "\"".repeat(MB)),
        format!("lax {}", "'\\'".repeat(MB / 3)),
        format!("lax $ ? (@ == {}", "\"\\\"".repeat(MB / 3)),
        format!("lax {}", "$".repeat(MB)),
        format!("lax {}", "\\".repeat(MB)),
        format!("lax {}", "1e".repeat(MB / 2)),
        format!("lax {}", ".".repeat(MB)),
    ];
    for path in paths {
        let start = Instant::now();
        let e = compile(&path, &[]).expect_err(&path[..20]);
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "{}: {:?}",
            &path[..20],
            start.elapsed()
        );
        assert_ne!(
            e.code(),
            PathErrorCode::FeatureNotSupported,
            "{}",
            &path[..20]
        );
    }
}

#[test]
fn a_path_of_100000_steps_fails_the_depth_check_on_a_256_kb_thread() {
    on_small_stack(256, || {
        for path in [
            format!("lax ${}", ".a".repeat(100_000)),
            format!("lax ${}", "[0]".repeat(100_000)),
            format!("lax ${}", ".size()".repeat(100_000)),
            format!("lax ${}", "?(@ == 1)".repeat(100_000)),
            format!("lax 1{}", " * 2".repeat(100_000)),
            format!("lax $ ? (@ == 1{})", " && @ == 1".repeat(100_000)),
        ] {
            assert_eq!(limit(&path), Some(PathLimit::Depth), "{}", &path[..20]);
        }
    });
}

#[test]
fn a_wide_path_is_not_deep() {
    // A list of 100,000 subscripts is two levels below its accessor.
    compile(&format!("lax $[{}0]", "0, ".repeat(100_000)), &[]).expect("wide");
}

#[test]
fn a_syntax_error_after_the_depth_limit_wins_over_the_depth_error() {
    // PLK checks the depth after the whole AST is built, so a later syntax rule still wins.
    let e = compile(&format!("lax ${} + @", ".a".repeat(300)), &[]).expect_err("an error");
    assert_eq!(e.reason(), Some("'@' is allowed only inside a filter"));
}

#[test]
fn a_lone_surrogate_is_reported_only_after_the_literal_decodes() {
    let e = compile("lax \"\\uD800\\1\"", &[]).expect_err("an error");
    assert_eq!(
        (e.reason(), e.offset()),
        (Some("The escape \\1 isn't allowed"), Some(11))
    );
    // Two escapes split by a line continuation still make one character, as in PLK.
    assert!(compile("lax '\\uD83D\\\n\\uDE00'", &[]).is_ok());
}

#[test]
fn a_precision_is_read_without_wrapping() {
    for (path, offset) in [
        ("lax $.decimal(294)", 14),
        ("lax $.decimal(256)", 14),
        ("lax $.decimal(18446744073709551617)", 14),
        ("lax $.decimal(5, 300)", 17),
        ("lax $.time(265)", 11),
    ] {
        match compile(path, &[]) {
            Err(PathError::InvalidJsonPath {
                offset: Some(o), ..
            }) => assert_eq!(o, offset, "{path}"),
            other => panic!("{path}: {other:?}"),
        }
    }
}

#[test]
fn the_literals_have_plks_types() {
    let printed = |p: &str| compile(p, &[]).expect(p).to_sexp();
    assert_eq!(printed("lax 0.05"), "(lax (decimal(1, 2) 0.05))");
    assert_eq!(printed("lax 0.000"), "(lax (decimal(1, 3) 0.000))");
    assert_eq!(printed("lax 100."), "(lax (decimal(3, 0) 100))");
    assert_eq!(printed("lax 4294967296"), "(lax (bigint 4294967296))");
    assert_eq!(
        printed("lax 0xFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF"),
        "(lax (decimal(39, 0) 340282366920938463463374607431768211455))"
    );
    assert_eq!(printed("lax 1e23"), "(lax (double 1.0E23))");
    assert_eq!(printed("lax 5e-324"), "(lax (double 4.9E-324))");
    assert_eq!(printed("lax 1e-400"), "(lax (double 0.0))");
}
