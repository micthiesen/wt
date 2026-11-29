use std::{
    env,
    process::ExitCode,
    time::{SystemTime, UNIX_EPOCH},
};

use wt_update::InstallPaths;

fn main() -> ExitCode {
    let args: Vec<_> = env::args_os().skip(1).collect();
    if args
        .first()
        .is_some_and(|arg| arg == wt_launcher::CLAUDE_HOOK_COMMAND)
    {
        // A Claude Code hook runs on an agent's tool calls: one that cannot
        // run misses one event and must not fail or stall the call, so every
        // failure exits 0 at once.
        run_hook(&args);
        return ExitCode::SUCCESS;
    }
    match run(args) {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            eprintln!("wt launcher: {error}");
            ExitCode::FAILURE
        }
    }
}

/// The install paths beside this launcher. macOS may retain the invoked
/// PATH symlink in current_exe(): resolve it before locating state.
fn install_paths() -> Result<InstallPaths, Box<dyn std::error::Error>> {
    let executable = env::current_exe()?.canonicalize()?;
    let root = executable
        .parent()
        .and_then(std::path::Path::parent)
        .ok_or("launcher must live at <install-root>/bin/wt")?;
    Ok(InstallPaths::new(root.to_owned())?)
}

fn run_hook(args: &[std::ffi::OsString]) {
    let Ok(paths) = install_paths() else {
        return;
    };
    if let Some(mut command) = wt_launcher::hook_command(&paths, args) {
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            let _ = command.exec();
        }
        #[cfg(not(unix))]
        {
            let _ = command.status();
        }
    }
}

fn run(args: Vec<std::ffi::OsString>) -> Result<u8, Box<dyn std::error::Error>> {
    let paths = install_paths()?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    #[cfg(unix)]
    {
        Err(wt_launcher::exec(&paths, &args, now).into())
    }
    #[cfg(not(unix))]
    {
        let status = wt_launcher::launch(&paths, &args, now)?;
        Ok(status
            .code()
            .and_then(|code| u8::try_from(code).ok())
            .unwrap_or(1))
    }
}
