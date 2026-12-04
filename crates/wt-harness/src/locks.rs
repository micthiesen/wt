//! Names of the per-slot locks harness operations hold, one place for
//! every holder and for the idle close that tries them. Each is the key of
//! `<lock dir>/<key>.lock`, an flock shared with `wt_platform::lock`.

/// Held while a slot is started (Codex, Pi, OpenCode) or checked for an
/// idle close.
pub fn start_lock_key(tmux_name: &str) -> String {
    format!("__start__{tmux_name}")
}

/// Held by Claude Code's start, ensure and stop of a slot.
pub fn claude_session_lock_key(tmux_name: &str) -> String {
    format!("__claude_session__{tmux_name}")
}

/// Held by a sender while it delivers to a Claude Code slot.
pub fn claude_send_lock_key(tmux_name: &str) -> String {
    format!("__claude_send__{tmux_name}")
}

/// Held by a sender across a Codex enqueue, steer or terminal fallback.
pub fn codex_send_lock_key(tmux_name: &str) -> String {
    format!("__codex_send__{tmux_name}")
}

/// Held by an OpenCode send across its cold start and injection.
pub fn opencode_send_lock_key(tmux_name: &str) -> String {
    format!("__inject__{tmux_name}")
}

/// Held by a Pi send from its cold start until Pi accepted the message.
pub fn pi_send_lock_key(tmux_name: &str) -> String {
    format!("__pi_send__{tmux_name}")
}

/// Held exclusively by a restack of the worktree `slug` while it rewrites
/// the checkout, and shared by every wt message delivery into that
/// checkout: any harness, any slot, a cold start included. A delivery that
/// finds it held fails before anything is typed, so no wt message starts a
/// turn in a checkout a restack is rewriting, whichever slot it names.
pub fn checkout_gate_key(slug: &str) -> String {
    format!("__checkout__{slug}")
}

/// Why a delivery was refused while a restack holds the checkout gate.
pub const RESTACK_RUNNING: &str =
    "a restack is running in this worktree. Nothing was sent, so a retry once it ends is safe";

/// A hold of a checkout's gate (see [`checkout_gate_key`]), released on drop.
pub struct CheckoutGate {
    _file: std::fs::File,
}

impl CheckoutGate {
    /// A delivery's shared hold, or `None` while a restack holds the gate.
    pub fn enter(lock_dir: &std::path::Path, slug: &str) -> std::io::Result<Option<Self>> {
        Self::lock(lock_dir, slug, libc::LOCK_SH)
    }

    /// A restack's exclusive hold, after the deliveries in flight finish;
    /// `None` when one is still delivering after `wait`.
    pub async fn close(
        lock_dir: &std::path::Path,
        slug: &str,
        wait: std::time::Duration,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> std::io::Result<Option<Self>> {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            if let Some(gate) = Self::lock(lock_dir, slug, libc::LOCK_EX)? {
                return Ok(Some(gate));
            }
            if tokio::time::Instant::now() >= deadline {
                return Ok(None);
            }
            tokio::select! {
                _ = cancel.cancelled() => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::Interrupted,
                        "cancelled while waiting for the checkout gate",
                    ));
                }
                _ = tokio::time::sleep(std::time::Duration::from_millis(80)) => {}
            }
        }
    }

    fn lock(
        lock_dir: &std::path::Path,
        slug: &str,
        operation: libc::c_int,
    ) -> std::io::Result<Option<Self>> {
        use std::os::fd::AsRawFd;
        std::fs::create_dir_all(lock_dir)?;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(lock_dir.join(format!("{}.lock", checkout_gate_key(slug))))?;
        // SAFETY: the descriptor is open for the duration of the call, and
        // closing it with the guard releases the lock.
        if unsafe { libc::flock(file.as_raw_fd(), operation | libc::LOCK_NB) } == 0 {
            return Ok(Some(Self { _file: file }));
        }
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::WouldBlock {
            return Ok(None);
        }
        Err(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deliveries share the gate; a restack takes it only when none is in
    /// flight, and while it holds it every delivery is refused.
    #[tokio::test]
    async fn a_restack_and_deliveries_exclude_each_other_at_the_checkout_gate() {
        let dir = tempfile::tempdir().unwrap();
        let cancel = tokio_util::sync::CancellationToken::new();
        let wait = std::time::Duration::from_millis(100);
        let one = CheckoutGate::enter(dir.path(), "one").unwrap().unwrap();
        let two = CheckoutGate::enter(dir.path(), "one").unwrap().unwrap();
        assert!(
            CheckoutGate::close(dir.path(), "one", wait, &cancel)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            CheckoutGate::close(dir.path(), "other", wait, &cancel)
                .await
                .unwrap()
                .is_some()
        );
        drop((one, two));
        let restack = CheckoutGate::close(dir.path(), "one", wait, &cancel)
            .await
            .unwrap()
            .unwrap();
        assert!(CheckoutGate::enter(dir.path(), "one").unwrap().is_none());
        drop(restack);
        // Another test's child, between its fork and exec, can carry the
        // released descriptor for a moment.
        let mut entered = false;
        for _ in 0..50 {
            if CheckoutGate::enter(dir.path(), "one").unwrap().is_some() {
                entered = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(entered, "the gate stayed closed after the restack ended");
    }
}
