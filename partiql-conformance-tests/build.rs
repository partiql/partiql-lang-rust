use partiql_conformance_test_generator::Config;

use std::process::Command;

/// The directory of the generated tests, as the generator writes it (each path component escaped,
/// so `-` becomes `_`).
const GENERATED: &str = "tests/partiql_tests";

fn main() -> miette::Result<()> {
    println!("cargo:rerun-if-changed=partiql-tests");
    println!("cargo:rerun-if-changed={GENERATED}");

    Config::new().process_dir("partiql-tests/partiql-tests-data", GENERATED)?;

    // The generated tests are formatted here: `cargo fmt` skips them (`tests/mod.rs`), so that it
    // runs on a checkout where they have not been generated yet. Formatting is for reading only:
    // without `rustfmt`, or when it fails, the build goes on with a warning. As `cargo fmt` does,
    // `RUSTFMT` names the binary. Cargo gives a build script no edition, so this is the
    // workspace's (`edition` in the root `Cargo.toml`).
    let rustfmt = std::env::var_os("RUSTFMT").unwrap_or_else(|| "rustfmt".into());
    println!("cargo:rerun-if-env-changed=RUSTFMT");
    match Command::new(rustfmt)
        .args(["--edition", "2021", &format!("{GENERATED}/mod.rs")])
        .status()
    {
        Ok(status) if status.success() => {}
        Ok(status) => {
            println!("cargo:warning=rustfmt of {GENERATED} exited with {status}")
        }
        Err(e) => println!("cargo:warning=rustfmt of {GENERATED} did not run: {e}"),
    }

    Ok(())
}
