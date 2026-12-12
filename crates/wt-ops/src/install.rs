//! Config-free native installation and the optional PATH link.

use anyhow::{Context, Result, bail};
use std::{
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio_util::sync::CancellationToken;
use wt_config::LoadOptions;
use wt_update::{InstallOutcome, InstallPaths, ReleaseSource};
const NETWORK_TIMEOUT: Duration = Duration::from_secs(100);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstallResult {
    Installed { release: String, build_id: String },
    AlreadyCurrent { release: String, build_id: String },
}

/// Fetch and install a release without loading repository config or touching a
/// checkout. The exact-tag mode is used by the shell bootstrap and test assets.
pub async fn install_once(
    options: &LoadOptions,
    release_tag: Option<String>,
    expected_build_id: Option<String>,
    create_path_link: bool,
    cancel: &CancellationToken,
) -> Result<InstallResult> {
    let paths = crate::updates::install_paths(options)?;
    let repository = crate::updates::repository(options)?;
    let source = ReleaseSource::new(repository)?;
    let release = tokio::select! {
        biased;
        _ = cancel.cancelled() => bail!("installation cancelled before release selection"),
        result = tokio::time::timeout(NETWORK_TIMEOUT, async {
            match release_tag.as_deref() {
                Some(tag) => source.by_tag(tag).await,
                None => source.latest().await,
            }
        }) => result.context("release metadata request timed out")??,
    };
    let target = wt_app_core::build_info::target();
    let version = release.version_id(target)?;
    if let Some(expected) = expected_build_id
        && version.build_id() != expected
    {
        bail!(
            "bootstrap binary build {} does not match selected release build {}; run install from the exact release artifact",
            expected,
            version.build_id()
        )
    }
    let verified = tokio::select! {
        biased;
        _ = cancel.cancelled() => bail!("installation cancelled before release download"),
        result = tokio::time::timeout(NETWORK_TIMEOUT, source.download_verified(&release, target)) => result.context("release archive download timed out")??,
    };
    let outcome = wt_update::install_verified(
        paths.clone(),
        verified,
        crate::updates::attempt_token(),
        now_unix(),
    )
    .await
    .context("verify and activate native release")?;

    let link_result = tokio::task::spawn_blocking({
        let paths = paths.clone();
        let home = options.home.clone();
        move || link_path(&paths, &home, create_path_link)
    })
    .await
    .context("join PATH link")
    .and_then(|result| result)
    .context("install wt PATH entry");
    if let Err(error) = link_result {
        bail!(
            "native release {} ({}) is installed at {}, but the PATH link failed: {error:#}",
            version.release_version(),
            version.build_id(),
            paths.root().display()
        )
    }

    Ok(match outcome {
        InstallOutcome::Installed => InstallResult::Installed {
            release: version.release_version().to_owned(),
            build_id: version.build_id().to_owned(),
        },
        InstallOutcome::AlreadyCurrent => InstallResult::AlreadyCurrent {
            release: version.release_version().to_owned(),
            build_id: version.build_id().to_owned(),
        },
    })
}

pub fn link_path(paths: &InstallPaths, home: &Path, manage_path_link: bool) -> Result<()> {
    if !manage_path_link {
        return Ok(());
    }
    #[cfg(not(unix))]
    {
        let _ = (paths, home);
        bail!("native PATH link management currently supports macOS and Linux")
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let stable = paths.launcher();
        let link = home.join(".local/bin/wt");
        match fs::symlink_metadata(&link) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let parent = link.parent().expect("PATH entry has parent");
                fs::create_dir_all(parent)
                    .with_context(|| format!("create {}", parent.display()))?;
                let temp = parent.join(format!(".wt-link-{}.tmp", unique_id()));
                symlink(&stable, &temp)
                    .with_context(|| format!("create temporary symlink {}", temp.display()))?;
                if let Err(error) = fs::rename(&temp, &link) {
                    let _ = fs::remove_file(&temp);
                    return Err(error)
                        .with_context(|| format!("activate PATH symlink {}", link.display()));
                }
                sync_directory(parent)?;
                Ok(())
            }
            Err(error) => {
                Err(error).with_context(|| format!("inspect PATH entry {}", link.display()))
            }
            Ok(metadata) if metadata.file_type().is_symlink() => {
                if canonical_target(&link)
                    .ok()
                    .zip(canonical_target(&stable).ok())
                    .is_some_and(|(link, stable)| link == stable)
                {
                    return Ok(());
                }
                bail!(
                    "refusing to replace unrelated PATH entry {}",
                    link.display()
                )
            }
            Ok(_) => {
                bail!("refusing to replace unrelated PATH file {}", link.display())
            }
        }
    }
}

fn canonical_target(path: &Path) -> io::Result<PathBuf> {
    fs::canonicalize(path)
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn unique_id() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    format!(
        "{}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    )
}

fn sync_directory(path: &Path) -> Result<()> {
    #[cfg(unix)]
    File::open(path)
        .and_then(|file| file.sync_all())
        .with_context(|| format!("sync directory {}", path.display()))?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn path_link_creation_never_replaces_unowned_file_or_link() {
        let temp = tempdir().unwrap();
        let home = temp.path().join("home");
        let paths = InstallPaths::new(home.join(".local/share/wt")).unwrap();
        fs::create_dir_all(home.join(".local/bin")).unwrap();
        fs::write(home.join(".local/bin/wt"), "user executable").unwrap();
        assert!(link_path(&paths, &home, true).is_err());
        assert_eq!(
            fs::read(home.join(".local/bin/wt")).unwrap(),
            b"user executable"
        );
    }

    #[test]
    fn unrelated_symlink_is_left_alone_without_explicit_path_link_and_rejected_with_it() {
        let temp = tempdir().unwrap();
        let home = temp.path().join("home");
        fs::create_dir_all(home.join(".local/bin")).unwrap();
        let other = temp.path().join("other-wt");
        fs::write(&other, "other").unwrap();
        std::os::unix::fs::symlink(&other, home.join(".local/bin/wt")).unwrap();
        let paths = InstallPaths::new(home.join(".local/share/wt")).unwrap();
        link_path(&paths, &home, false).unwrap();
        assert!(link_path(&paths, &home, true).is_err());
        assert_eq!(fs::read(&other).unwrap(), b"other");
    }
}
