use partiql_conformance_test_generator::Config;

use std::process::Command;

/// The directory of the generated tests, as the generator writes it (each path component escaped,
/// so `-` becomes `_`).
const GENERATED: &str = "tests/partiql_tests";

/// The directory of the tests generated from `partiql-tests-data-extended`.
const GENERATED_EXTENDED: &str = "tests/partiql_tests_extended";

fn main() -> miette::Result<()> {
    println!("cargo:rerun-if-changed=partiql-tests");
    println!("cargo:rerun-if-changed={GENERATED}");
    println!("cargo:rerun-if-changed={GENERATED_EXTENDED}");

    Config::new().process_dir("partiql-tests/partiql-tests-data", GENERATED)?;

    // Of `partiql-tests-data-extended`, only the operator cases are generated: the
    // `IS [NOT] DATE | TIME | TIMESTAMP` cases (`eval/primitives/operators/is-datetime-type.ion`).
    // The rest of the extended suite is not generated yet. Six of these cases fail, in the
    // conformance report as any failing case does: `{'a': 1}.b IS [NOT] <type>` in strict mode
    // expects an error, and both evaluators give MISSING for strict navigation to an absent
    // attribute (as in `strict_tuple_navigation_missing_attribute_*`; see issue #736).
    Config::new().process_dir(
        "partiql-tests/partiql-tests-data-extended/eval/primitives/operators",
        GENERATED_EXTENDED,
    )?;

    // The generated tests are formatted here: `cargo fmt` skips them (`tests/mod.rs`), so that it
    // runs on a checkout where they have not been generated yet. Formatting is for reading only:
    // without `rustfmt`, or when it fails, the build goes on with a warning. As `cargo fmt` does,
    // `RUSTFMT` names the binary. Cargo gives a build script no edition, so this is the
    // workspace's (`edition` in the root `Cargo.toml`).
    let rustfmt = std::env::var_os("RUSTFMT").unwrap_or_else(|| "rustfmt".into());
    println!("cargo:rerun-if-env-changed=RUSTFMT");
    for generated in [GENERATED, GENERATED_EXTENDED] {
        match Command::new(&rustfmt)
            .args(["--edition", "2021", &format!("{generated}/mod.rs")])
            .status()
        {
            Ok(status) if status.success() => {}
            Ok(status) => {
                println!("cargo:warning=rustfmt of {generated} exited with {status}")
            }
            Err(e) => println!("cargo:warning=rustfmt of {generated} did not run: {e}"),
        }
    }

    Ok(())
}
