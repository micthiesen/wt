use std::{
    fs,
    io::Write,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use serde_json::{Map, Value};
use thiserror::Error;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Error)]
pub enum TrustError {
    #[error("Claude trust file {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("Claude trust file {path}: invalid JSON: {source}")]
    Json {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
    #[error("{clone} is not trusted in {path}: open claude there once and accept the question")]
    Lost { path: PathBuf, clone: PathBuf },
}

fn lock(path: &Path) -> Result<fs::File, TrustError> {
    let mut lock_path = path.as_os_str().to_os_string();
    lock_path.push(".wt-lock");
    let lock_path = PathBuf::from(lock_path);
    if let Some(parent) = lock_path.parent() {
        fs::create_dir_all(parent).map_err(|source| TrustError::Io {
            path: parent.into(),
            source,
        })?;
    }
    let f = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|source| TrustError::Io {
            path: lock_path.clone(),
            source,
        })?;
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: the descriptor refers to the open lock file and flock stores no pointer.
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(TrustError::Io {
                path: lock_path,
                source: std::io::Error::last_os_error(),
            });
        }
    }
    Ok(f)
}

fn read_projects(path: &Path) -> Result<(Value, Map<String, Value>), TrustError> {
    let raw = fs::read(path).map_err(|source| TrustError::Io {
        path: path.to_owned(),
        source,
    })?;
    let data: Value = serde_json::from_slice(&raw).map_err(|source| TrustError::Json {
        path: path.to_owned(),
        source,
    })?;
    let projects = data
        .get("projects")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    Ok((data, projects))
}

fn write_atomic(path: &Path, value: &Value) -> Result<(), TrustError> {
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("wt-{}-{seq}.tmp", std::process::id()));
    // It holds account details, so the copy is never readable more widely.
    let mode = fs::metadata(path).map_or(0o600, |found| found.permissions().mode() & 0o777);
    let mut f = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(mode)
        .open(&tmp)
        .map_err(|source| TrustError::Io {
            path: tmp.clone(),
            source,
        })?;
    serde_json::to_writer_pretty(&mut f, value).map_err(|source| TrustError::Json {
        path: tmp.clone(),
        source,
    })?;
    f.write_all(b"\n").map_err(|source| TrustError::Io {
        path: tmp.clone(),
        source,
    })?;
    f.sync_all().map_err(|source| TrustError::Io {
        path: tmp.clone(),
        source,
    })?;
    fs::rename(&tmp, path).map_err(|source| TrustError::Io {
        path: path.to_owned(),
        source,
    })
}

const TRUSTED: &str = "hasTrustDialogAccepted";

fn trusted(projects: &Map<String, Value>, key: &str) -> bool {
    projects.get(key).and_then(|project| project.get(TRUSTED)) == Some(&Value::Bool(true))
}

/// Answer Claude's folder trust question for a repository, as accepting it
/// once in any of its checkouts would: Claude (measured with 2.1.357) records
/// the answer under the main clone, for every worktree of it. Without an
/// answer an unattended session waits at the question forever. Nothing is
/// written when it was answered, or when Claude never ran for this user.
///
/// Claude rewrites the whole file from a snapshot it read seconds earlier, so
/// a write of ours can be gone a moment later; it is read back and repeated.
pub async fn trust_repository(settings: &Path, main_clone: &Path) -> Result<(), TrustError> {
    // The file may be a symlink into someone's dotfiles, which stays one.
    let Ok(file) = settings.canonicalize() else {
        return Ok(());
    };
    let clone = main_clone
        .canonicalize()
        .unwrap_or_else(|_| main_clone.to_owned());
    let key = clone.to_string_lossy();
    for delay in [60, 200, 400] {
        {
            let _guard = lock(&file)?;
            let (mut data, mut projects) = read_projects(&file)?;
            if trusted(&projects, &key) {
                return Ok(());
            }
            let project = projects
                .entry(key.as_ref())
                .or_insert_with(|| Value::Object(Map::new()));
            if let (Some(project), true) = (project.as_object_mut(), data.is_object()) {
                project.insert(TRUSTED.into(), Value::Bool(true));
                data["projects"] = Value::Object(projects);
                write_atomic(&file, &data)?;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
    }
    if trusted(&read_projects(&file)?.1, &key) {
        return Ok(());
    }
    Err(TrustError::Lost {
        path: file,
        clone: clone.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[tokio::test]
    async fn trust_is_recorded_once_beside_everything_else_the_file_holds() {
        let tmp = tempdir().unwrap();
        let clone = tmp.path().canonicalize().unwrap().join("repo");
        fs::create_dir(&clone).unwrap();
        let key = clone.to_str().unwrap();
        let real = tmp.path().join("real.json");
        let link = tmp.path().join("claude.json");
        let start = serde_json::json!({"future": 7, "projects": {key: {"other": true}}});
        fs::write(&real, start.to_string()).unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o600)).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();

        trust_repository(&link, &clone).await.unwrap();
        let saved: Value = serde_json::from_slice(&fs::read(&real).unwrap()).unwrap();
        assert_eq!(saved["future"], 7);
        assert_eq!(saved["projects"][key]["other"], true);
        assert_eq!(saved["projects"][key][TRUSTED], true);
        assert!(link.is_symlink());
        let mode = fs::metadata(&real).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);

        // An answer already there is left alone, byte for byte.
        fs::write(&real, saved.to_string()).unwrap();
        trust_repository(&link, &clone).await.unwrap();
        assert_eq!(fs::read_to_string(&real).unwrap(), saved.to_string());

        let absent = tmp.path().join("absent.json");
        trust_repository(&absent, &clone).await.unwrap();
        assert!(!absent.exists());
    }
}
