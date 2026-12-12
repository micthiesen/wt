//! A system idle-sleep assertion held by a child process, `caffeinate -i`.
//! Only idle sleep is
//! held off, never the display, and nothing here stops a closed lid or a
//! low battery from sleeping the machine.

use std::{
    io,
    os::unix::process::CommandExt as _,
    process::{Child, Command, Stdio},
};

/// A running assertion. Dropping it stops the child and its process group
/// and reaps it, so an in-place exec restart (same pid) never inherits a
/// live one: the engine that owns this is dropped before the exec.
#[derive(Debug)]
pub struct IdleSleepHold {
    child: Child,
}

impl IdleSleepHold {
    /// Start the assertion for as long as `owner_pid` lives. The child also
    /// watches that pid itself, so a crash or SIGKILL of the owner, which
    /// runs no destructor, still ends it. `Ok(None)`: this machine has no
    /// `caffeinate`.
    pub fn start(owner_pid: u32) -> io::Result<Option<Self>> {
        let mut command = Command::new("/usr/bin/caffeinate");
        command.args(["-i", "-w", &owner_pid.to_string()]);
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);
        match command.spawn() {
            Ok(child) => Ok(Some(Self { child })),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Whether the child still holds the assertion.
    pub fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }
}

impl Drop for IdleSleepHold {
    fn drop(&mut self) {
        if let Ok(pid) = i32::try_from(self.child.id()) {
            // SAFETY: signals the process group this hold created.
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
