//! `cargo xtask deps-check`: which crate may depend on which, and where the
//! release version and build identity may be compiled in.
//!
//! Only `wt-app` carries the release version; every other crate stays at
//! `0.0.0`. Cargo hashes a crate's version into its identity, so a version all
//! crates inherited would recompile all of them for every release.
//!
//! The application is split into `wt-app-core`, `wt-ops`, `wt-sources`,
//! `wt-host` and `wt-cli` for the same reason: an edit to a CLI command
//! rebuilds in 3.8 s, against 21 s when they were one crate. The price is a
//! release binary about 27% larger, from per-crate copies of generic code.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, bail};
use serde_json::Value;

const FOUNDATION: &[&str] = &["wt-core", "wt-config", "wt-platform", "wt-store"];

pub fn check(root: &Path) -> Result<()> {
    let output = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
        .args(["metadata", "--format-version", "1", "--no-deps", "--locked"])
        .current_dir(root)
        .output()
        .context("running cargo metadata")?;
    if !output.status.success() {
        bail!(
            "cargo metadata failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let metadata: Value =
        serde_json::from_slice(&output.stdout).context("parsing cargo metadata")?;
    let packages = metadata["packages"]
        .as_array()
        .context("metadata packages missing")?;
    let workspace_members: BTreeSet<&str> = metadata["workspace_members"]
        .as_array()
        .context("metadata workspace members missing")?
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let by_id: BTreeMap<&str, (&str, PathBuf)> = packages
        .iter()
        .filter_map(|package| {
            let id = package["id"].as_str()?;
            let name = package["name"].as_str()?;
            let manifest = package["manifest_path"].as_str()?;
            Some((id, (name, PathBuf::from(manifest))))
        })
        .collect();
    let root_manifest = root.join("Cargo.toml");
    let root_source = std::fs::read_to_string(&root_manifest)
        .with_context(|| format!("reading {}", root_manifest.display()))?;
    let root_toml: toml::Value =
        toml::from_str(&root_source).context("parsing workspace manifest")?;
    let workspace_dependencies = root_toml
        .get("workspace")
        .and_then(|v| v.get("dependencies"))
        .and_then(toml::Value::as_table)
        .context("[workspace.dependencies] missing")?;

    let mut errors = Vec::new();
    for package in packages {
        let id = package["id"].as_str().unwrap_or_default();
        if !workspace_members.contains(id) {
            continue;
        }
        let name = package["name"].as_str().unwrap_or_default();
        let manifest_path = by_id
            .get(id)
            .map(|(_, path)| path.as_path())
            .unwrap_or(root);
        let manifest: toml::Value = match std::fs::read_to_string(manifest_path)
            .with_context(|| format!("reading {}", manifest_path.display()))
            .and_then(|source| toml::from_str(&source).context("parsing crate manifest"))
        {
            Ok(manifest) => manifest,
            Err(error) => {
                errors.push(format!("{name}: {error:#}"));
                continue;
            }
        };
        check_workspace_inheritance(name, &manifest, workspace_dependencies, &mut errors);
        let internal_dependencies: BTreeSet<&str> = package["dependencies"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|dependency| {
                let dependency_name = dependency["name"].as_str()?;
                by_id
                    .values()
                    .any(|(workspace_name, _)| *workspace_name == dependency_name)
                    .then_some(dependency_name)
            })
            .collect();

        // wt-core is pure domain types with no workspace dependencies, so
        // the other foundation crates may share its vocabulary: configuration
        // values, and the events wt-store records in its own transactions.
        let allowed_foundation = if matches!(name, "wt-config" | "wt-store") {
            &["wt-core"][..]
        } else {
            &[][..]
        };
        if FOUNDATION.contains(&name)
            && internal_dependencies
                .iter()
                .any(|dependency| !allowed_foundation.contains(dependency))
        {
            errors.push(format!(
                "{name} is foundation and cannot depend on workspace crates: {}",
                internal_dependencies
                    .iter()
                    .copied()
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if name == "wt-runtime" {
            let allowed: BTreeSet<&str> = FOUNDATION.iter().copied().collect();
            let forbidden: Vec<_> = internal_dependencies
                .difference(&allowed)
                .copied()
                .collect();
            if !forbidden.is_empty() {
                errors.push(format!(
                    "wt-runtime may depend only on foundation crates; found: {}",
                    forbidden.join(", ")
                ));
            }
        }
        let presentation: &[&str] = match name {
            "wt-board" => &["wt-core", "wt-runtime"],
            "wt-tui" => &["wt-core", "wt-runtime", "wt-board"],
            _ => &[],
        };
        if !presentation.is_empty() {
            let forbidden: Vec<_> = internal_dependencies
                .iter()
                .copied()
                .filter(|name| !presentation.contains(name))
                .collect();
            if !forbidden.is_empty() {
                errors.push(format!(
                    "{name} cannot depend on I/O adapters: {}",
                    forbidden.join(", ")
                ));
            }
        }
        // The engine reads the board model from wt-board, so it compiles no
        // renderer.
        if matches!(name, "wt-app-core" | "wt-ops" | "wt-sources")
            && internal_dependencies.contains("wt-tui")
        {
            errors.push(format!(
                "{name} cannot depend on wt-tui; take the board model from wt-board"
            ));
        }
    }
    errors.extend(identity_reads(&root.join("crates"))?);
    if !errors.is_empty() {
        bail!("dependency policy violations:\n- {}", errors.join("\n- "));
    }
    println!(
        "deps-check: workspace inheritance, foundation/runtime direction and build identity ok"
    );
    Ok(())
}

/// What only the `wt-app` shim may read at compile time: a library crate
/// that does rebuilds, with everything above it, for every release or commit,
/// and its own `CARGO_PKG_VERSION` is `0.0.0`.
const IDENTITY: &[&str] = &["CARGO_PKG_VERSION", "WT_BUILD_ID", "WT_TARGET"];

/// Compile-time reads of the build identity outside `wt-app`, one line each.
fn identity_reads(crates: &Path) -> Result<Vec<String>> {
    let mut found = Vec::new();
    let mut pending = vec![crates.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in
            std::fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()))?
        {
            let path = entry?.path();
            let name = path.file_name().and_then(|name| name.to_str());
            if path.is_dir() {
                let shim = dir == crates && matches!(name, Some("wt-app" | "xtask"));
                if !shim && name != Some("target") {
                    pending.push(path);
                }
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                let source = std::fs::read_to_string(&path)
                    .with_context(|| format!("reading {}", path.display()))?;
                found.extend(identity_reads_in(&source).into_iter().map(|(line, name)| {
                    format!(
                        "{}:{line} reads {name} at compile time; read it from wt::build_info",
                        path.display()
                    )
                }));
            }
        }
    }
    found.sort();
    Ok(found)
}

/// The `env!` and `option_env!` reads of an identity variable in one file.
fn identity_reads_in(source: &str) -> Vec<(usize, &'static str)> {
    source
        .lines()
        .enumerate()
        .filter(|(_, line)| !line.trim_start().starts_with("//"))
        .flat_map(|(index, line)| {
            let compact: String = line.split_whitespace().collect();
            IDENTITY.iter().filter_map(move |name| {
                let read = format!("env!(\"{name}\"");
                compact.contains(&read).then_some((index + 1, *name))
            })
        })
        .collect()
}

fn check_workspace_inheritance(
    package_name: &str,
    manifest: &toml::Value,
    workspace_dependencies: &toml::map::Map<String, toml::Value>,
    errors: &mut Vec<String>,
) {
    fn scan_table(
        package_name: &str,
        table: Option<&toml::Value>,
        workspace_dependencies: &toml::map::Map<String, toml::Value>,
        path: &str,
        errors: &mut Vec<String>,
    ) {
        let Some(table) = table.and_then(toml::Value::as_table) else {
            return;
        };
        for (name, declaration) in table {
            if !workspace_dependencies.contains_key(name) {
                errors.push(format!(
                    "{package_name}: {path}.{name} must be declared in workspace.dependencies"
                ));
                continue;
            }
            let inherited = declaration
                .as_table()
                .and_then(|value| value.get("workspace"))
                .and_then(toml::Value::as_bool)
                .unwrap_or(false);
            if !inherited {
                errors.push(format!(
                    "{package_name}: {path}.{name} must use workspace = true"
                ));
            }
        }
    }
    for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
        scan_table(
            package_name,
            manifest.get(section),
            workspace_dependencies,
            section,
            errors,
        );
    }
    if let Some(targets) = manifest.get("target").and_then(toml::Value::as_table) {
        for (target, value) in targets {
            for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
                scan_table(
                    package_name,
                    value.get(section),
                    workspace_dependencies,
                    &format!("target.{target}.{section}"),
                    errors,
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_library_reading_the_build_identity_at_compile_time_is_named() {
        let source = concat!(
            "let dir = env!(\"CARGO_MANIFEST_DIR\");\n",
            "// env!(\"WT_BUILD_ID\") is only talked about here\n",
            "let version = env!( \"CARGO_PKG_VERSION\" );\n",
            "let build = option_env!(\"WT_BUILD_ID\").unwrap_or(\"dev\");\n",
            "let target = std::env::var(\"WT_TARGET\");\n",
        );
        assert_eq!(
            identity_reads_in(source),
            [(3, "CARGO_PKG_VERSION"), (4, "WT_BUILD_ID")]
        );
    }

    #[test]
    fn workspace_dependencies_must_be_inherited_in_target_tables_too() -> Result<()> {
        let manifest: toml::Value =
            toml::from_str("[target.'cfg(unix)'.dependencies]\nserde = \"1\"\n")?;
        let workspace: toml::Value = toml::from_str("[dependencies]\nserde = \"1\"\n")?;
        let workspace_dependencies = workspace["dependencies"]
            .as_table()
            .context("missing test table")?;
        let mut errors = Vec::new();

        check_workspace_inheritance("sample", &manifest, workspace_dependencies, &mut errors);

        assert_eq!(
            errors,
            ["sample: target.cfg(unix).dependencies.serde must use workspace = true"]
        );
        Ok(())
    }
}
