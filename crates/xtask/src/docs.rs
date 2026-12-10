//! `cargo xtask docs-check`: the reference docs mirror the code they describe
//! (AGENTS.md). The comparisons are tests in the crates that own each list,
//! because only they can read it: the Clap tree in `wt-cli`, the loader's
//! serde types in `wt-config`, and the help key table in `wt-tui`. Every
//! such test is named `docs_mirror_*`, so this runs exactly those.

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
            "docs-check: docs/cli.md, docs/configuration.md or docs/tui.md no longer mirrors the code ({status}); the failing test names what to add or remove"
        );
    }
    println!("docs-check: cli.md, configuration.md and tui.md mirror the code");
    Ok(())
}
