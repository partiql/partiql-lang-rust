use partiql_conformance_test_generator::Config;

use std::process::Command;

fn main() -> miette::Result<()> {
    println!("cargo:rerun-if-changed=partiql-tests");
    println!("cargo:rerun-if-changed=tests/partiql_tests");

    Config::new().process_dir("partiql-tests/partiql-tests-data", "tests/partiql-tests")?;

    // The generated tests are formatted here: `cargo fmt` skips them (`tests/mod.rs`), so that it
    // runs on a checkout where they have not been generated yet.
    Command::new("rustfmt")
        .args(["--edition", "2021", "tests/partiql_tests/mod.rs"])
        .spawn()
        .expect("rustfmt of tests/partiql_tests failed")
        .wait()
        .expect("rustfmt of tests/partiql_tests failed to exit");

    Ok(())
}
