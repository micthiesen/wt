//! Which Claude Code build a new `claude` would run, read from the native
//! installer's layout: the `claude` found on the launch `PATH` is a link
//! into `.../versions/<version>`, and an update repoints it. A running
//! process records its own build in Claude's registry (`version`).

use std::{cmp::Ordering, path::Path};

/// The version the first `claude` on `path_value` resolves to, when it is
/// a native install's `versions/<version>` entry. `None` for any other
/// install (a package manager's script, a wrapper), whose version a path
/// does not say.
pub fn installed_version(path_value: &str) -> Option<String> {
    let found = std::env::split_paths(path_value)
        .map(|dir| dir.join("claude"))
        .find(|candidate| candidate.is_file())?;
    version_of(&std::fs::canonicalize(found).ok()?)
}

fn version_of(executable: &Path) -> Option<String> {
    let parent = executable.parent()?.file_name()?;
    if parent != "versions" {
        return None;
    }
    let version = executable.file_name()?.to_str()?;
    parse(version).map(|_| version.to_owned())
}

fn parse(version: &str) -> Option<Vec<u64>> {
    version
        .split('.')
        .map(|part| part.parse().ok())
        .collect::<Option<Vec<_>>>()
        .filter(|parts| parts.len() >= 2)
}

/// Whether `installed` is a later build than `running`; `None` when either
/// is not a dotted number.
pub fn is_newer(installed: &str, running: &str) -> Option<bool> {
    Some(parse(installed)?.cmp(&parse(running)?) == Ordering::Greater)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_native_install_names_its_version_and_others_name_none() {
        let tmp = tempfile::tempdir().unwrap();
        let versions = tmp.path().join("share/claude/versions");
        std::fs::create_dir_all(&versions).unwrap();
        std::fs::write(versions.join("2.1.341"), "").unwrap();
        let bin = tmp.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::os::unix::fs::symlink(versions.join("2.1.341"), bin.join("claude")).unwrap();
        let empty = tmp.path().join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        let path = |dirs: &[&Path]| std::env::join_paths(dirs).unwrap().into_string().unwrap();
        assert_eq!(
            installed_version(&path(&[&empty, &bin])).as_deref(),
            Some("2.1.341")
        );
        // The first `claude` on the path is the one a launch runs.
        let script = tmp.path().join("script");
        std::fs::create_dir_all(&script).unwrap();
        std::fs::write(script.join("claude"), "#!/bin/sh\n").unwrap();
        assert_eq!(installed_version(&path(&[&script, &bin])), None);
        assert_eq!(installed_version(&path(&[&empty])), None);
    }

    #[test]
    fn versions_compare_by_number() {
        assert_eq!(is_newer("2.1.342", "2.1.341"), Some(true));
        assert_eq!(is_newer("2.1.1000", "2.1.999"), Some(true));
        assert_eq!(is_newer("2.1.341", "2.1.341"), Some(false));
        assert_eq!(is_newer("2.1.340", "2.1.341"), Some(false));
        assert_eq!(is_newer("2.1.342-beta", "2.1.341"), None);
    }
}
