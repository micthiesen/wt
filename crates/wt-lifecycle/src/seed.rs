//! A new checkout's pnpm `node_modules`, seeded with copy-on-write clones of
//! the main clone's so the install that follows only reconciles differences.
//!
//! Measured on a 33-project pnpm workspace (1,928 packages): a full install
//! into an empty checkout took 54 to 58 s; cloning the main clone's
//! `node_modules` took 13 to 15 s and the install after it 3 s. The install
//! still runs and decides what the checkout gets: it relinks every project,
//! rewrites the bin shims to the checkout's own paths, and adds or removes
//! whatever its lockfile differs by.
//!
//! A clone avoids copying file data, not creating each entry: that workspace
//! grew to 1,000,000 entries and 25 s a seed. The tree is therefore cloned in
//! bounded parts ([`CLONE_ENTRIES`]), never in one call, and nothing is seeded
//! where pnpm's global virtual store is in use ([`packages_in_checkout`],
//! [`asks_for_global_store`]).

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

/// The most entries one directory clone may create. `clonefile` on a
/// directory holds the volume's rename lock until it returns, so every rename
/// on the disk waits for it: each atomic save of every application, each Git
/// index write. One call over a 1,000,000-entry `.pnpm` held them for 25 s
/// per new checkout, which froze the desktop through a wave of creations.
/// Measured on that tree with this bound (`seed_cost` below): the longest
/// wait of a rename beside the seed was 73 ms and the seed took 31 s, against
/// 160 ms and 28.5 s with 2,000.
const CLONE_ENTRIES: usize = 500;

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
        || !packages_in_checkout(main)
        || asks_for_global_store(checkout)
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
                    clone_tree(
                        &source.join(&name),
                        &target.join(&name),
                        CLONE_ENTRIES,
                        &cancelled,
                    )?;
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

/// Whether pnpm keeps the main clone's packages inside its `node_modules`
/// (`virtualStoreDir` in pnpm's record is the `.pnpm` there). With pnpm's
/// global virtual store they live in the store instead: `node_modules` holds
/// links whose targets depend on where the checkout is, and the install into
/// an empty checkout takes about a second, so there is nothing worth copying.
/// A record that does not say, as older pnpm's does not, is the usual layout.
fn packages_in_checkout(main: &Path) -> bool {
    let modules = main.join("node_modules");
    let recorded = std::fs::read_to_string(modules.join(".modules.yaml"))
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .and_then(|record| Some(record.get("virtualStoreDir")?.as_str()?.to_owned()));
    recorded.is_none_or(|dir| modules.join(dir) == modules.join(".pnpm"))
}

/// Whether the checkout's own pnpm settings turn the global virtual store on.
/// Its install then builds links into the store whatever the main clone last
/// installed, and a seed would only be a tree for pnpm to delete first: the
/// state of every checkout between a repository adopting the setting and its
/// main clone being installed again.
fn asks_for_global_store(checkout: &Path) -> bool {
    // The value a top-level `key` is set to, quotes and comment removed.
    let setting = |file: &str, key: &str, separator: char| {
        let text = std::fs::read_to_string(checkout.join(file)).ok()?;
        text.lines().find_map(|line| {
            let (name, value) = line.split_once(separator)?;
            (name.trim_end().trim_matches(['"', '\'']) == key).then(|| {
                let value = value.split('#').next().unwrap_or_default();
                value.trim().trim_matches(['"', '\'']).to_owned()
            })
        })
    };
    // `virtualStoreType` is the newer spelling (`global` or `project`), and
    // pnpm lets it win over the boolean when a project sets both.
    match setting("pnpm-workspace.yaml", "virtualStoreType", ':') {
        Some(kind) => kind == "global",
        None => {
            let on = |value: Option<String>| value.as_deref() == Some("true");
            on(setting(
                "pnpm-workspace.yaml",
                "enableGlobalVirtualStore",
                ':',
            )) || on(setting(".npmrc", "enable-global-virtual-store", '='))
        }
    }
}

/// Clone `source` to `target` copy-on-write: a file, a symlink (as the link),
/// or a directory tree, which is one clone when it holds at most `limit`
/// entries and otherwise a new directory whose entries are cloned the same
/// way. Stops between entries once `cancelled` turns true.
fn clone_tree(
    source: &Path,
    target: &Path,
    limit: usize,
    cancelled: &dyn Fn() -> bool,
) -> io::Result<()> {
    let meta = source.symlink_metadata()?;
    if !meta.is_dir() || within(source, limit)? {
        return clone(source, target);
    }
    std::fs::create_dir(target)?;
    for entry in std::fs::read_dir(source)? {
        if cancelled() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
        let name = entry?.file_name();
        clone_tree(&source.join(&name), &target.join(&name), limit, cancelled)?;
    }
    // Last, so a directory its owner may not write to can still be filled.
    std::fs::set_permissions(target, meta.permissions())
}

/// Whether the tree under `dir` holds at most `limit` entries. Reads no more
/// than that many before answering.
fn within(dir: &Path, limit: usize) -> io::Result<bool> {
    let mut left = limit;
    let mut pending = vec![dir.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            if left == 0 {
                return Ok(false);
            }
            left -= 1;
            if entry.file_type()?.is_dir() {
                pending.push(entry.path());
            }
        }
    }
    Ok(true)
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

    /// Every entry under `root`: its path, and a file's bytes or a link's target.
    fn listing(root: &Path) -> Vec<(PathBuf, String)> {
        let mut found = Vec::new();
        let mut pending = vec![root.to_path_buf()];
        while let Some(dir) = pending.pop() {
            for entry in fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                let kind = path.symlink_metadata().unwrap().file_type();
                let what = if kind.is_symlink() {
                    format!("link {}", fs::read_link(&path).unwrap().display())
                } else if kind.is_dir() {
                    pending.push(path.clone());
                    "dir".to_owned()
                } else {
                    format!("file {}", fs::read_to_string(&path).unwrap())
                };
                found.push((path.strip_prefix(root).unwrap().to_path_buf(), what));
            }
        }
        found.sort();
        found
    }

    #[test]
    fn a_tree_over_the_bound_is_cloned_in_parts_and_comes_out_the_same() {
        let scratch = tempfile::tempdir().unwrap();
        let source = scratch.path().join("source");
        for package in ["a@1", "b@2"] {
            let files = source.join(package).join("node_modules").join(package);
            fs::create_dir_all(files.join("dist/deep")).unwrap();
            for name in ["index.js", "dist/one.js", "dist/deep/two.js"] {
                fs::write(files.join(name), format!("{package} {name}")).unwrap();
            }
            symlink("../../missing", files.join("dangling")).unwrap();
        }
        fs::create_dir(source.join("empty")).unwrap();
        symlink("a@1/node_modules/a@1", source.join("link")).unwrap();
        fs::write(source.join("lock.yaml"), LOCKFILE).unwrap();

        assert!(!within(&source, 20).unwrap());
        assert!(within(&source, 21).unwrap());
        for limit in [0, 1, 4, 21] {
            let target = scratch.path().join(format!("target-{limit}"));
            clone_tree(&source, &target, limit, &|| false).unwrap();
            assert_eq!(listing(&target), listing(&source), "limit {limit}");
        }
    }

    #[test]
    fn a_main_clone_on_the_global_virtual_store_seeds_nothing() {
        let scratch = tempfile::tempdir().unwrap();
        let (main, checkout) = (scratch.path().join("main"), scratch.path().join("new"));
        workspace(&main);
        fs::create_dir_all(&checkout).unwrap();
        let record = main.join("node_modules/.modules.yaml");

        fs::write(
            &record,
            r#"{"virtualStoreDir": "../../../Library/pnpm/store/v11/links"}"#,
        )
        .unwrap();
        assert_eq!(seed_pnpm_modules(&main, &checkout, || false).unwrap(), 0);
        assert!(!checkout.join("node_modules").exists());

        fs::write(&record, r#"{"virtualStoreDir": ".pnpm"}"#).unwrap();
        for (file, off) in [
            ("pnpm-workspace.yaml", "enableGlobalVirtualStore: false\n"),
            (
                "pnpm-workspace.yaml",
                "nested:\n  enableGlobalVirtualStore: true\n",
            ),
            (".npmrc", "enable-global-virtual-store=false\n"),
            ("pnpm-workspace.yaml", "virtualStoreType: project\n"),
            (
                "pnpm-workspace.yaml",
                "enableGlobalVirtualStore: true\nvirtualStoreType: project\n",
            ),
        ] {
            fs::write(checkout.join(file), off).unwrap();
            assert!(!asks_for_global_store(&checkout), "{off:?}");
        }
        for (file, on) in [
            (
                "pnpm-workspace.yaml",
                "packages:\n  - packages/*\nenableGlobalVirtualStore: true # shared\n",
            ),
            (".npmrc", "enable-global-virtual-store = true\n"),
            ("pnpm-workspace.yaml", "virtualStoreType: global\n"),
            (
                "pnpm-workspace.yaml",
                "enableGlobalVirtualStore: false\nvirtualStoreType: \"global\" # shared\n",
            ),
        ] {
            fs::write(checkout.join(file), on).unwrap();
            assert_eq!(seed_pnpm_modules(&main, &checkout, || false).unwrap(), 0);
            fs::remove_file(checkout.join(file)).unwrap();
        }
        fs::remove_file(checkout.join("pnpm-workspace.yaml")).ok();
        assert_eq!(seed_pnpm_modules(&main, &checkout, || false).unwrap(), 1);
    }

    /// What a seed of a real main clone costs, and how long it keeps a rename
    /// elsewhere on the volume waiting: the number that froze the desktop when
    /// it was the length of the seed.
    /// `WT_SEED_COST_MAIN=<main clone> cargo test -p wt-lifecycle --release
    /// seed_cost -- --ignored --nocapture`
    #[test]
    #[ignore = "a measurement of a real main clone, named by WT_SEED_COST_MAIN"]
    fn seed_cost() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::{Duration, Instant};
        let main = PathBuf::from(std::env::var_os("WT_SEED_COST_MAIN").expect("a main clone"));
        let scratch = tempfile::tempdir().unwrap();
        let checkout = scratch.path().join("new");
        fs::create_dir(&checkout).unwrap();
        let done = AtomicBool::new(false);
        let (seeded, took, waits) = std::thread::scope(|scope| {
            let renames = scope.spawn(|| {
                let (from, to) = (scratch.path().join("r1"), scratch.path().join("r2"));
                let mut waits = Vec::new();
                while !done.load(Ordering::Relaxed) {
                    fs::write(&from, "").unwrap();
                    let began = Instant::now();
                    fs::rename(&from, &to).unwrap();
                    waits.push(began.elapsed());
                    std::thread::sleep(Duration::from_millis(5));
                }
                waits.sort();
                waits
            });
            let began = Instant::now();
            let seeded = seed_pnpm_modules(&main, &checkout, || false);
            let took = began.elapsed();
            done.store(true, Ordering::Relaxed);
            (seeded, took, renames.join().unwrap())
        });
        println!(
            "seeded {seeded:?} in {took:.2?}; {} renames beside it: median {:.1?}, p99 {:.1?}, longest {:.1?}",
            waits.len(),
            waits[waits.len() / 2],
            waits[waits.len() * 99 / 100],
            waits[waits.len() - 1],
        );
    }
}
