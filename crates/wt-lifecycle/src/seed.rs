//! A new checkout's pnpm `node_modules`, seeded with copy-on-write clones of
//! the main clone's so the install that follows only reconciles differences.
//!
//! Measured on a 33-project pnpm workspace (1,928 packages): a full install
//! into an empty checkout took 54 to 58 s; cloning the main clone's
//! `node_modules` took 13 to 15 s and the install after it 3 s. The install
//! still runs and decides what the checkout gets: it relinks every project,
//! rewrites the bin shims to the checkout's own paths, and adds or removes
//! whatever its lockfile differs by.

use std::{
    io,
    path::{Path, PathBuf},
};

/// What pnpm writes into a `node_modules` and reads back. Every other dot
/// entry is a tool's cache (`.vite`) or something pnpm left behind
/// (`.old_modules-*`, which held 430,000 of 727,000 files in one measured
/// main clone).
const PNPM_OWN: [&str; 4] = [
    ".pnpm",
    ".bin",
    ".modules.yaml",
    ".pnpm-workspace-state-v1.json",
];

/// Where pnpm records the workspace's projects, by absolute path.
const WORKSPACE_STATE: &str = ".pnpm-workspace-state-v1.json";

/// Clone the main clone's `node_modules` into `checkout`, for the root and each
/// workspace project the checkout also has. Returns how many directories it
/// seeded, 0 when there was nothing to seed, including when the main clone
/// is not settled ([`Settled`]) before the copy. On an error, when
/// `cancelled` turns true, or when the main clone is not settled in the same
/// state after the copy, it removes what it created, so the install that
/// follows starts from the empty checkout it would have had.
pub(crate) fn seed_pnpm_modules(
    main: &Path,
    checkout: &Path,
    cancelled: impl Fn() -> bool,
) -> io::Result<usize> {
    if !cfg!(target_os = "macos")
        || checkout.join("node_modules").symlink_metadata().is_ok()
        || !main.join("node_modules").join(".modules.yaml").is_file()
    {
        return Ok(0);
    }
    let Some(before) = Settled::read(main) else {
        return Ok(0);
    };
    let mut created = Vec::new();
    let result = (|| {
        for project in projects(main) {
            if cancelled() {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
            }
            let source = main.join(&project).join("node_modules");
            let target_project = checkout.join(&project);
            let target = target_project.join("node_modules");
            if !source.is_dir() || !target_project.is_dir() || target.symlink_metadata().is_ok() {
                continue;
            }
            std::fs::create_dir(&target)?;
            created.push(target.clone());
            for entry in std::fs::read_dir(&source)? {
                let name = entry?.file_name();
                let keep = name
                    .to_str()
                    .is_some_and(|name| !name.starts_with('.') || PNPM_OWN.contains(&name));
                if keep {
                    clone(&source.join(&name), &target.join(&name))?;
                }
            }
        }
        if Settled::read(main).as_ref() != Some(&before) {
            return Err(io::Error::other(
                "the main clone's packages changed during the copy",
            ));
        }
        Ok(created.len())
    })();
    if result.is_err() {
        for dir in &created {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
    result
}

/// The main clone's packages at rest: pnpm's record of what it installed
/// (`node_modules/.pnpm/lock.yaml`, which pnpm writes last) equals the
/// lockfile byte for byte, so its last install finished against the lockfile
/// it has now. An install run there by hand after a lockfile change fails
/// this until it is done. Compared before and after a copy, with the
/// modification times of pnpm's state files, so one that finished during the
/// copy discards it. One still running at the second read is not seen: wt's
/// own main-clone install is excluded by its lock, leaving only a hand-run
/// install that rewrites packages under an unchanged lockfile.
#[derive(Debug, PartialEq, Eq)]
struct Settled {
    lockfile: Vec<u8>,
    modified: Vec<Option<std::time::SystemTime>>,
}

impl Settled {
    const STATE: [&str; 3] = [
        "pnpm-lock.yaml",
        "node_modules/.modules.yaml",
        "node_modules/.pnpm/lock.yaml",
    ];

    fn read(main: &Path) -> Option<Self> {
        let lockfile = std::fs::read(main.join("pnpm-lock.yaml")).ok()?;
        if std::fs::read(main.join("node_modules/.pnpm/lock.yaml")).ok()? != lockfile {
            return None;
        }
        let modified = Self::STATE
            .iter()
            .map(|file| {
                std::fs::metadata(main.join(file))
                    .and_then(|meta| meta.modified())
                    .ok()
            })
            .collect();
        Some(Self { lockfile, modified })
    }
}

/// The root, then each workspace project pnpm recorded in the main clone, as
/// paths relative to it. An unreadable record seeds the root alone; the
/// install creates the rest.
fn projects(main: &Path) -> Vec<PathBuf> {
    let mut projects = vec![PathBuf::new()];
    let Ok(text) = std::fs::read_to_string(main.join("node_modules").join(WORKSPACE_STATE)) else {
        return projects;
    };
    let Ok(state) = serde_json::from_str::<serde_json::Value>(&text) else {
        return projects;
    };
    let Some(recorded) = state
        .get("projects")
        .and_then(|projects| projects.as_object())
    else {
        return projects;
    };
    for path in recorded.keys() {
        if let Ok(relative) = Path::new(path).strip_prefix(main)
            && !relative.as_os_str().is_empty()
            && relative
                .components()
                .all(|part| matches!(part, std::path::Component::Normal(_)))
        {
            projects.push(relative.to_path_buf());
        }
    }
    projects
}

/// One copy-on-write clone of a file, symlink or whole directory tree.
#[cfg(target_os = "macos")]
fn clone(source: &Path, target: &Path) -> io::Result<()> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};
    let invalid = |_| io::Error::from(io::ErrorKind::InvalidInput);
    let source = CString::new(source.as_os_str().as_bytes()).map_err(invalid)?;
    let target = CString::new(target.as_os_str().as_bytes()).map_err(invalid)?;
    /// `CLONE_NOFOLLOW` from <sys/clonefile.h>, which libc does not export:
    /// a symlink is cloned as the link, not as what it points at.
    const CLONE_NOFOLLOW: u32 = 0x0001;
    // SAFETY: both are NUL-terminated paths that outlive the call.
    if unsafe { libc::clonefile(source.as_ptr(), target.as_ptr(), CLONE_NOFOLLOW) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(target_os = "macos"))]
fn clone(_source: &Path, _target: &Path) -> io::Result<()> {
    Err(io::Error::from(io::ErrorKind::Unsupported))
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    const LOCKFILE: &str = "lockfileVersion: '9.0'\n";

    /// A main clone shaped like a pnpm workspace: a root and one project,
    /// pnpm's own entries, a cache and a leftover.
    fn workspace(main: &Path) {
        let root = main.join("node_modules");
        fs::create_dir_all(root.join(".pnpm/dep@1/node_modules/dep")).unwrap();
        fs::write(root.join(".pnpm/dep@1/node_modules/dep/index.js"), "x").unwrap();
        fs::write(root.join(".pnpm/lock.yaml"), LOCKFILE).unwrap();
        fs::write(main.join("pnpm-lock.yaml"), LOCKFILE).unwrap();
        fs::write(root.join(".modules.yaml"), "{}").unwrap();
        symlink(".pnpm/dep@1/node_modules/dep", root.join("dep")).unwrap();
        fs::create_dir_all(root.join(".vite/deps")).unwrap();
        fs::create_dir_all(root.join(".old_modules-1/x")).unwrap();
        let project = main.join("packages/app/node_modules");
        fs::create_dir_all(&project).unwrap();
        symlink(
            "../../../node_modules/.pnpm/dep@1/node_modules/dep",
            project.join("dep"),
        )
        .unwrap();
        fs::write(
            root.join(WORKSPACE_STATE),
            serde_json::json!({"projects": {
                main.to_str().unwrap(): {},
                main.join("packages/app").to_str().unwrap(): {},
                main.join("packages/gone").to_str().unwrap(): {},
                "/elsewhere/project": {},
            }})
            .to_string(),
        )
        .unwrap();
    }

    #[test]
    fn seeds_pnpm_entries_of_each_project_the_checkout_has() {
        let scratch = tempfile::tempdir().unwrap();
        let (main, checkout) = (scratch.path().join("main"), scratch.path().join("new"));
        workspace(&main);
        fs::create_dir_all(checkout.join("packages/app")).unwrap();

        assert_eq!(seed_pnpm_modules(&main, &checkout, || false).unwrap(), 2);
        let root = checkout.join("node_modules");
        assert_eq!(
            fs::read_to_string(root.join("dep/index.js")).unwrap(),
            "x",
            "a relative link resolves inside the checkout"
        );
        assert_eq!(
            fs::read_link(root.join("dep")).unwrap(),
            Path::new(".pnpm/dep@1/node_modules/dep")
        );
        assert!(root.join(".pnpm/lock.yaml").is_file());
        assert!(root.join(".modules.yaml").is_file());
        assert!(!root.join(".vite").exists(), "a tool's cache is not copied");
        assert!(
            !root.join(".old_modules-1").exists(),
            "nor is pnpm's leftover"
        );
        assert!(
            checkout
                .join("packages/app/node_modules/dep/index.js")
                .is_file()
        );
        assert!(!checkout.join("packages/gone").exists());
        assert!(
            fs::read_link(main.join("node_modules/dep")).is_ok(),
            "the main clone is untouched"
        );
    }

    #[test]
    fn leaves_a_checkout_that_has_node_modules_alone() {
        let scratch = tempfile::tempdir().unwrap();
        let (main, checkout) = (scratch.path().join("main"), scratch.path().join("new"));
        workspace(&main);
        fs::create_dir_all(checkout.join("node_modules")).unwrap();

        assert_eq!(seed_pnpm_modules(&main, &checkout, || false).unwrap(), 0);
        assert!(!checkout.join("node_modules/.pnpm").exists());
    }

    #[test]
    fn a_main_clone_without_pnpm_modules_seeds_nothing() {
        let scratch = tempfile::tempdir().unwrap();
        let (main, checkout) = (scratch.path().join("main"), scratch.path().join("new"));
        fs::create_dir_all(main.join("node_modules/dep")).unwrap();
        fs::create_dir_all(&checkout).unwrap();

        assert_eq!(seed_pnpm_modules(&main, &checkout, || false).unwrap(), 0);
        assert!(!checkout.join("node_modules").exists());
    }

    #[test]
    fn a_main_clone_whose_install_has_not_caught_up_with_its_lockfile_seeds_nothing() {
        let scratch = tempfile::tempdir().unwrap();
        let (main, checkout) = (scratch.path().join("main"), scratch.path().join("new"));
        workspace(&main);
        fs::write(
            main.join("pnpm-lock.yaml"),
            "lockfileVersion: '9.0'\nchanged: true\n",
        )
        .unwrap();
        fs::create_dir_all(&checkout).unwrap();

        assert_eq!(seed_pnpm_modules(&main, &checkout, || false).unwrap(), 0);
        assert!(!checkout.join("node_modules").exists());
    }

    #[test]
    fn an_install_that_finishes_in_the_main_clone_during_the_copy_discards_it() {
        let scratch = tempfile::tempdir().unwrap();
        let (main, checkout) = (scratch.path().join("main"), scratch.path().join("new"));
        workspace(&main);
        fs::create_dir_all(checkout.join("packages/app")).unwrap();
        let asked = std::cell::Cell::new(0);

        let seeded = seed_pnpm_modules(&main, &checkout, || {
            asked.set(asked.get() + 1);
            if asked.get() == 2 {
                // An install in the main clone rewrites its state, same lockfile.
                fs::write(main.join("node_modules/.modules.yaml"), "{\"again\": 1}").unwrap();
                let file = fs::File::options()
                    .write(true)
                    .open(main.join("node_modules/.modules.yaml"))
                    .unwrap();
                file.set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(5))
                    .unwrap();
            }
            false
        });
        assert!(seeded.is_err());
        assert!(!checkout.join("node_modules").exists());
        assert!(!checkout.join("packages/app/node_modules").exists());
    }

    #[test]
    fn an_interrupted_seed_removes_what_it_created() {
        let scratch = tempfile::tempdir().unwrap();
        let (main, checkout) = (scratch.path().join("main"), scratch.path().join("new"));
        workspace(&main);
        fs::create_dir_all(checkout.join("packages/app")).unwrap();
        let asked = std::cell::Cell::new(0);

        let seeded = seed_pnpm_modules(&main, &checkout, || {
            asked.set(asked.get() + 1);
            asked.get() > 1
        });
        assert!(seeded.is_err());
        assert!(!checkout.join("node_modules").exists());
        assert!(!checkout.join("packages/app/node_modules").exists());
        assert!(checkout.join("packages/app").is_dir());
    }
}
