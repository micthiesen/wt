//! `cargo xtask docs-check`: docs/configuration.md mirrors the keys the
//! loader accepts (AGENTS.md). The comparison is a test in `wt-config`,
//! because only it can read the loader's serde types; such tests are named
//! `docs_mirror_*`, so this runs exactly those.

use std::{path::Path, process::Command};

use anyhow::{Context, Result, bail};

/// Over the whole workspace, as the gate's test run builds it, so running
/// this first leaves nothing for that run to rebuild.
pub fn check(root: &Path) -> Result<()> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut command = Command::new(cargo);
    if crate::nextest_installed() {
        command.args([
            "nextest",
            "run",
            "--workspace",
            "--locked",
            "-E",
            "test(/docs_mirror_/)",
        ]);
    } else {
        command.args(["test", "--workspace", "--locked", "--", "docs_mirror_"]);
    }
    let status = command
        .current_dir(root)
        .status()
        .context("starting cargo for docs-check")?;
    if !status.success() {
        bail!(
            "docs-check: docs/configuration.md no longer mirrors wt-config ({status}); the failing test names what to add or remove"
        );
    }
    println!("docs-check: configuration.md mirrors wt-config");
    Ok(())
}
