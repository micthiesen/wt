//! `wt service`: the engine (sources, controller, automations, maintenance)
//! in a process of its own, serving boards over the terminal socket
//! (`wt_host::terminal_server`). Opt-in for now: a board connects to it only
//! when `WT_SERVICE=on`. See docs/architecture.md ("Terminal service").

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;
use wt_config::{Config, LoadOptions};
use wt_platform::lock::FileLock;
use wt_runtime::TaskScope;

#[derive(clap::Args, Debug)]
pub struct ServiceArgs {
    #[command(subcommand)]
    pub command: ServiceCommand,
}

#[derive(clap::Subcommand, Debug)]
pub enum ServiceCommand {
    /// Run this repository's wt service in the foreground until it is
    /// stopped (SIGTERM or Ctrl+C). Boards started with WT_SERVICE=on
    /// connect to it.
    Run,
}

/// Where one repository's service keeps its lock, socket and state file.
pub(crate) struct ServicePaths {
    pub dir: PathBuf,
    pub socket: PathBuf,
    pub state: PathBuf,
}

/// A Unix socket path must fit `sockaddr_un` (104 bytes on macOS, 108 on
/// Linux, terminator included).
const SOCKET_PATH_MAX: usize = 100;

impl ServicePaths {
    pub fn new(home: &Path, repo_id: &str) -> Self {
        let dir = home
            .join(".local/state/wt/service")
            .join(short_digest(repo_id.as_bytes()));
        let socket = dir.join("terminal.sock");
        // A long home (a test fixture's, a deep temporary directory) would
        // put the socket past the limit; a short per-user directory keyed
        // by the state directory names the same service from every process.
        let socket = if socket.as_os_str().len() > SOCKET_PATH_MAX {
            use std::os::unix::ffi::OsStrExt;
            short_socket_dir().join(format!("{}.sock", short_digest(dir.as_os_str().as_bytes())))
        } else {
            socket
        };
        Self {
            state: dir.join("state.json"),
            socket,
            dir,
        }
    }
}

fn short_digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))[..16].to_owned()
}

fn short_socket_dir() -> PathBuf {
    // SAFETY: getuid has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    PathBuf::from("/tmp").join(format!("wt-{uid}"))
}

/// Create `dir` if needed and make sure only this user can reach what is
/// in it: a directory (not a link to one) this user owns, mode 0700.
fn private_dir(dir: &Path) -> Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    let metadata = std::fs::symlink_metadata(dir)?;
    // SAFETY: getuid has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    if !metadata.is_dir() || metadata.uid() != uid {
        bail!(
            "{} is not a directory this user owns; refusing to serve from it",
            dir.display()
        );
    }
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    Ok(())
}

/// What a running service says about itself, for whoever finds its state
/// directory.
#[derive(Serialize)]
struct ServiceState<'a> {
    pid: u32,
    build: &'a str,
    version: &'a str,
    started_at_ms: u64,
    config: &'a str,
}

fn write_state(path: &Path, state: &ServiceState<'_>) -> Result<()> {
    let dir = path.parent().context("service state has no directory")?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer_pretty(&mut file, state)?;
    file.persist(path)?;
    Ok(())
}

/// `wt service run`: lock, bind, compose the engine, serve until a signal,
/// say goodbye to every board, then drain the engine as a board would.
pub(crate) async fn run(
    options: LoadOptions,
    config: Arc<Config>,
    scope: &TaskScope,
    token: CancellationToken,
    scope_drained: &mut bool,
) -> Result<i32> {
    let paths = ServicePaths::new(&options.home, &config.repo_id);
    private_dir(&paths.dir)?;
    if let Some(parent) = paths.socket.parent()
        && parent != paths.dir
    {
        private_dir(parent)?;
    }
    // Held for the life of the process: whoever holds it owns the socket.
    let _lock = FileLock::try_acquire(&paths.dir, "service", "the wt service")
        .await?
        .with_context(|| {
            format!(
                "a wt service is already running for this repository (see {})",
                paths.state.display()
            )
        })?;
    let (listener, _socket) = super::controller_bridge::bind_private_socket(&paths.socket).await?;
    let started_at_ms = u64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(u64::MAX);
    let fingerprint = wt_app_core::terminal_protocol::config_fingerprint(&config);
    let context = crate::open_context(&options, config, token.clone()).await?;
    let engine = crate::start_engine(scope, &context, &options);
    let frames = wt_host::terminal_server::board_frames(scope, engine.board.clone());
    let server = wt_host::terminal_server::TerminalServer::new(
        engine.controller.hub().clone(),
        engine.board.clone(),
        frames,
        fingerprint.clone(),
        started_at_ms,
    );
    let state = ServiceState {
        pid: std::process::id(),
        build: wt_app_core::build_info::build_id(),
        version: wt_app_core::build_info::version(),
        started_at_ms,
        config: &fingerprint,
    };
    if let Err(error) = write_state(&paths.state, &state) {
        tracing::warn!(%error, "wt service state file not written");
    }
    tracing::info!(socket = %paths.socket.display(), "wt service serving boards");
    eprintln!("wt service: serving {}", paths.socket.display());
    let served = server.serve(listener, token).await;
    let _ = std::fs::remove_file(&paths.state);
    let drained = crate::drain_engine(
        engine.controller,
        scope,
        context.database.clone(),
        scope_drained,
    )
    .await;
    drained.into_result()?;
    served?;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_per_repository_and_the_socket_fits_its_address() {
        let home = Path::new("/home/a");
        let one = ServicePaths::new(home, "repo");
        assert_eq!(one.socket, ServicePaths::new(home, "repo").socket);
        assert_ne!(one.dir, ServicePaths::new(home, "other").dir);
        assert!(one.socket.starts_with(&one.dir));
        let deep = Path::new("/var/folders/zh/23fnjgyj09l877hf5vh3bfh40000gn/T/.tmpAbCdEf/home");
        let far = ServicePaths::new(deep, "repo");
        assert!(
            far.socket.as_os_str().len() <= SOCKET_PATH_MAX,
            "{:?}",
            far.socket
        );
        assert!(!far.socket.starts_with(&far.dir));
        assert_ne!(far.socket, ServicePaths::new(deep, "other").socket);
    }
}
