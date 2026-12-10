use std::{
    fs::{self, OpenOptions, TryLockError},
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result};

const DEFAULT_LIMIT_GIB: u64 = 10;
const GIB: u64 = 1 << 30;
/// Rustc renews a unit's incremental directory each time it compiles the
/// unit, so one left alone this long belongs to a unit hash nothing builds any
/// more: a focused `-p` build or test build unifies dependency features
/// differently from a workspace build, and each combination gets its own copy.
const STALE_INCREMENTAL: Duration = Duration::from_secs(2 * 24 * 60 * 60);

/// Report Cargo target size without deleting artifacts or test evidence.
pub fn report(root: &Path) -> Result<()> {
    let mut roots = vec![root.join("target")];
    if let Some(configured) = std::env::var_os("CARGO_TARGET_DIR") {
        let configured = PathBuf::from(configured);
        let configured = if configured.is_absolute() {
            configured
        } else {
            root.join(configured)
        };
        if !roots.contains(&configured) {
            roots.push(configured);
        }
    }
    let bytes = roots.iter().try_fold(0u64, |sum, root| {
        Ok::<_, anyhow::Error>(sum.saturating_add(tree_bytes(root)?))
    })?;
    let limit = target_limit_bytes();
    if bytes > limit {
        println!(
            "hygiene: Cargo targets use {} GiB (soft limit {} GiB); no files removed",
            bytes / GIB,
            limit / GIB
        );
        let stale = stale_incremental(&profile_dirs(&roots[..1])?, stale_cutoff())?;
        let stale_bytes = stale.iter().map(|(_, bytes)| bytes).sum::<u64>();
        if stale_bytes >= GIB {
            println!(
                "hygiene: {} GiB is incremental state not compiled for two days; \
                 `cargo xtask hygiene --clean-incremental` removes it",
                stale_bytes / GIB
            );
        }
    } else {
        println!(
            "hygiene: Cargo targets use {} GiB (soft limit {} GiB)",
            bytes / GIB,
            limit / GIB
        );
    }
    Ok(())
}

/// Remove incremental compiler state no build has used for two days, only
/// after exclusively locking every target profile the command might touch. No
/// compiled outputs or test results are deleted. This is explicit and never
/// runs as part of `gate`.
pub fn clean_incremental(root: &Path) -> Result<()> {
    let target = root.join("target");
    if let Ok(metadata) = fs::symlink_metadata(&target)
        && metadata.file_type().is_symlink()
    {
        anyhow::bail!(
            "refusing cleanup because workspace target {} is a symlink",
            target.display()
        );
    }
    let roots = vec![target];
    let profiles = profile_dirs(&roots)?;
    let mut locks = Vec::new();
    for profile in &profiles {
        let path = profile.join(".cargo-lock");
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .with_context(|| format!("opening Cargo build lock {}", path.display()))?;
        if let Err(error) = lock.try_lock() {
            match error {
                TryLockError::WouldBlock => anyhow::bail!(
                    "Cargo is using {}; incremental cleanup refused",
                    profile.display()
                ),
                TryLockError::Error(error) => {
                    return Err(error)
                        .with_context(|| format!("locking Cargo profile {}", profile.display()));
                }
            }
        }
        locks.push(lock);
    }

    let before = roots.iter().try_fold(0u64, |sum, root| {
        Ok::<_, anyhow::Error>(sum.saturating_add(tree_bytes(root)?))
    })?;
    let stale = stale_incremental(&profiles, stale_cutoff())?;
    for (path, _) in &stale {
        fs::remove_dir_all(path)
            .with_context(|| format!("removing incremental cache {}", path.display()))?;
    }
    drop(locks);
    let after = roots.iter().try_fold(0u64, |sum, root| {
        Ok::<_, anyhow::Error>(sum.saturating_add(tree_bytes(root)?))
    })?;
    println!(
        "hygiene: removed {} incremental caches not compiled for two days; targets {} -> {} GiB; compiled outputs and test evidence were preserved",
        stale.len(),
        before / GIB,
        after / GIB
    );
    Ok(())
}

fn target_limit_bytes() -> u64 {
    std::env::var("WT_TARGET_LIMIT_GIB")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(DEFAULT_LIMIT_GIB)
        .saturating_mul(GIB)
}

fn stale_cutoff() -> SystemTime {
    SystemTime::now()
        .checked_sub(STALE_INCREMENTAL)
        .unwrap_or(SystemTime::UNIX_EPOCH)
}

/// Per-unit incremental directories last written before `cutoff`, with their
/// sizes.
fn stale_incremental(profiles: &[PathBuf], cutoff: SystemTime) -> Result<Vec<(PathBuf, u64)>> {
    let mut stale = Vec::new();
    for profile in profiles {
        let incremental = profile.join("incremental");
        let Ok(entries) = fs::read_dir(&incremental) else {
            continue;
        };
        for entry in entries {
            let entry = entry.with_context(|| format!("reading {}", incremental.display()))?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let modified = entry
                .metadata()?
                .modified()
                .unwrap_or(SystemTime::UNIX_EPOCH);
            if modified < cutoff {
                stale.push((entry.path(), tree_bytes(&entry.path())?));
            }
        }
    }
    Ok(stale)
}

fn profile_dirs(roots: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut profiles = Vec::new();
    for root in roots {
        if !root.exists() {
            continue;
        }
        let mut pending = vec![(root.clone(), 0usize)];
        while let Some((directory, depth)) = pending.pop() {
            if directory.join(".fingerprint").is_dir() {
                profiles.push(directory);
                continue;
            }
            if depth >= 4 {
                continue;
            }
            for entry in fs::read_dir(&directory)
                .with_context(|| format!("reading {}", directory.display()))?
            {
                let entry = entry.with_context(|| format!("reading {}", directory.display()))?;
                if entry.file_type()?.is_dir() {
                    pending.push((entry.path(), depth + 1));
                }
            }
        }
    }
    profiles.sort();
    profiles.dedup();
    Ok(profiles)
}

fn tree_bytes(root: &Path) -> Result<u64> {
    if !root.exists() {
        return Ok(0);
    }
    let mut total = 0u64;
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in
            fs::read_dir(&directory).with_context(|| format!("reading {}", directory.display()))?
        {
            let entry = entry.with_context(|| format!("reading {}", directory.display()))?;
            let kind = entry
                .file_type()
                .with_context(|| format!("inspecting {}", entry.path().display()))?;
            if kind.is_dir() {
                pending.push(entry.path());
            } else if kind.is_file() {
                total = total.saturating_add(entry.metadata()?.len());
            }
        }
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_incremental_state_older_than_the_cutoff_is_stale() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let profile = temp.path().join("target/debug");
        fs::create_dir_all(profile.join("incremental/old"))?;
        fs::create_dir_all(profile.join("incremental/live"))?;
        fs::write(profile.join("incremental/old/cache"), vec![0; 10])?;
        let cutoff = SystemTime::now() - Duration::from_secs(60);
        fs::File::open(profile.join("incremental/old"))?
            .set_modified(cutoff - Duration::from_secs(60))?;

        let stale = stale_incremental(std::slice::from_ref(&profile), cutoff)?;

        assert_eq!(stale, vec![(profile.join("incremental/old"), 10)]);
        Ok(())
    }

    #[test]
    fn workspace_target_symlink_is_rejected_before_deletion() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let outside = temp.path().join("outside");
        fs::create_dir_all(&outside)?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, temp.path().join("target"))?;

        #[cfg(unix)]
        assert!(clean_incremental(temp.path()).is_err());
        Ok(())
    }
}
