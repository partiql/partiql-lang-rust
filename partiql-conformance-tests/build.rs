use partiql_conformance_test_generator::Config;

use std::process::Command;

fn main() -> miette::Result<()> {
    println!("cargo:rerun-if-changed=partiql-tests");
    println!("cargo:rerun-if-changed=tests/partiql_tests");

    Config::new().process_dir("partiql-tests/partiql-tests-data", "tests/partiql-tests")?;

    // The generated tests are formatted here: `cargo fmt` skips them (`tests/mod.rs`), so that it
    // runs on a checkout where they have not been generated yet. Formatting is for reading only:
    // without `rustfmt`, or when it fails, the build goes on with a warning. As `cargo fmt` does,
    // `RUSTFMT` names the binary. Cargo gives a build script no edition, so this is the
    // workspace's (`edition` in the root `Cargo.toml`).
    let rustfmt = std::env::var_os("RUSTFMT").unwrap_or_else(|| "rustfmt".into());
    println!("cargo:rerun-if-env-changed=RUSTFMT");
    match Command::new(rustfmt)
        .args(["--edition", "2021", "tests/partiql_tests/mod.rs"])
        .status()
    {
        Ok(status) if status.success() => {}
        Ok(status) => {
            println!("cargo:warning=rustfmt of tests/partiql_tests exited with {status}")
        }
        Err(e) => println!("cargo:warning=rustfmt of tests/partiql_tests did not run: {e}"),
    }

    Ok(())
}
