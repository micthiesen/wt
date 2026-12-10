use crate::{
    InstructionsTarget, MemoryStore, SkillsMemory, SkillsTarget, Targets, Unit, UnitKind,
    content_hash, count_instructions_blocks, extract_instructions_block, normalize_body,
    render_template, split_stamp, strip_rulesync_keys, target_key, unit_key, units,
};
use std::{fs, io::ErrorKind, path::PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnitState {
    Fresh,
    Outdated,
    Modified,
    Missing,
    Blocked,
}
#[derive(Clone, Debug)]
pub struct UnitReport {
    pub unit: &'static Unit,
    pub target: TargetRef,
    pub state: UnitState,
    pub canonical_hash: String,
    pub path: PathBuf,
    pub expected: String,
    pub detail: Option<String>,
    pub declined: bool,
}
#[derive(Clone, Debug)]
pub enum TargetRef {
    Skills(SkillsTarget),
    Instructions(InstructionsTarget),
}
impl TargetRef {
    pub fn key(&self) -> String {
        match self {
            Self::Skills(t) => target_key(t),
            Self::Instructions(t) => target_key(t),
        }
    }
}
pub fn decline_key(unit: &Unit, target: &TargetRef) -> String {
    format!("{}::{}", unit_key(unit), target.key())
}
pub fn report_is_actionable(r: &UnitReport) -> bool {
    !r.declined
        && matches!(
            r.state,
            UnitState::Missing | UnitState::Outdated | UnitState::Modified
        )
}
/// Whether a pending change applies without asking again: an intact copy wt
/// installed, which someone said yes to once, that only trails the bundled
/// version and has nothing left to ask for. A missing copy is a first
/// install and a modified one is the reader's own text; both are asked about.
pub fn report_updates_unasked(r: &UnitReport, memory: &SkillsMemory) -> bool {
    !r.declined
        && r.state == UnitState::Outdated
        && r.unit
            .vars
            .iter()
            .all(|var| memory.answers.contains_key(var.key))
}
fn render(unit: &Unit, memory: &SkillsMemory) -> String {
    normalize_body(&render_template(unit.source, unit.vars, &memory.answers))
}
fn skill_path(unit: &Unit, target: &SkillsTarget) -> PathBuf {
    match target {
        SkillsTarget::Native { dir, .. } => dir,
        SkillsTarget::Rulesync { rulesync, .. } => &rulesync.skills_dir,
    }
    .join(unit.name)
    .join("SKILL.md")
}
fn check_declined(mem: &SkillsMemory, unit: &Unit, key: &str, hash: &str) -> bool {
    mem.declined.get(key).is_some_and(|h| h == hash)
        || mem.declined.get(&unit_key(unit)).is_some_and(|h| h == hash)
}
pub fn build_reports(targets: &Targets, memory: &SkillsMemory) -> Vec<UnitReport> {
    let mut out = vec![];
    for unit in units() {
        let expected = render(unit, memory);
        let hash = content_hash(&expected);
        if unit.kind == UnitKind::Skill {
            for target in &targets.skills {
                let target = TargetRef::Skills(target.clone());
                let path = skill_path(
                    unit,
                    match &target {
                        TargetRef::Skills(t) => t,
                        _ => unreachable!(),
                    },
                );
                let expected = if matches!(target, TargetRef::Skills(SkillsTarget::Native { .. })) {
                    normalize_body(&strip_rulesync_keys(&expected))
                } else {
                    expected.clone()
                };
                let key = decline_key(unit, &target);
                let declined = check_declined(memory, unit, &key, &hash);
                let installed = fs::read_to_string(&path);
                let (state, detail) = match installed {
                    Err(error) if error.kind() == ErrorKind::NotFound => {
                        if fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink()) {
                            (
                                UnitState::Blocked,
                                Some("skill file is a dangling symlink".into()),
                            )
                        } else {
                            (UnitState::Missing, None)
                        }
                    }
                    Err(error) => (
                        UnitState::Blocked,
                        Some(format!("cannot read installed skill: {error}")),
                    ),
                    Ok(s) => {
                        let (body, stamp) = split_stamp(&s);
                        if body == expected {
                            (UnitState::Fresh, None)
                        } else if stamp.as_deref() == Some(content_hash(&body).as_str()) {
                            (UnitState::Outdated, None)
                        } else {
                            (
                                UnitState::Modified,
                                Some(
                                    if stamp.is_none() {
                                        "existing copy was not installed by wt"
                                    } else {
                                        "edited after install"
                                    }
                                    .into(),
                                ),
                            )
                        }
                    }
                };
                out.push(UnitReport {
                    unit,
                    target,
                    state,
                    canonical_hash: hash.clone(),
                    path,
                    expected,
                    detail,
                    declined,
                });
            }
        } else {
            for target in &targets.instructions {
                let target = TargetRef::Instructions(target.clone());
                let (path, blocked) = match &target {
                    TargetRef::Instructions(InstructionsTarget::Native { file, .. }) => {
                        (file.clone(), None)
                    }
                    TargetRef::Instructions(InstructionsTarget::Rulesync { rulesync, .. }) => {
                        match &rulesync.root_rule_file {
                            Some(p) => (p.clone(), None),
                            None => (
                                rulesync.root.join(".rulesync/rules"),
                                Some("no root: true rulesync rule file found".to_owned()),
                            ),
                        }
                    }
                    _ => unreachable!(),
                };
                let expected = expected.trim_end_matches('\n').to_owned();
                let current = fs::read_to_string(&path);
                let (state, detail) = if let Some(d) = blocked {
                    (UnitState::Blocked, Some(d))
                } else {
                    match current {
                        Err(error) if error.kind() == ErrorKind::NotFound => {
                            if fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink())
                            {
                                (
                                    UnitState::Blocked,
                                    Some(
                                        "instructions file is a dangling symlink; fix it first"
                                            .into(),
                                    ),
                                )
                            } else {
                                (UnitState::Missing, None)
                            }
                        }
                        Err(error) => (
                            UnitState::Blocked,
                            Some(format!("cannot read instructions file: {error}")),
                        ),
                        Ok(text) if count_instructions_blocks(&text) > 1 => (
                            UnitState::Blocked,
                            Some("multiple managed blocks found; remove duplicates by hand".into()),
                        ),
                        Ok(text) => match extract_instructions_block(&text) {
                            // A stray or damaged marker: appending would leave
                            // two blocks, so the reader repairs it by hand.
                            None if count_instructions_blocks(&text) > 0 => (
                                UnitState::Blocked,
                                Some(
                                    "managed block markers are damaged; repair or remove them by hand"
                                        .into(),
                                ),
                            ),
                            None => (UnitState::Missing, None),
                            Some(b) if b.body == expected => (UnitState::Fresh, None),
                            Some(b) if b.hash == content_hash(&b.body) => (
                                UnitState::Outdated,
                                Some(format!(
                                    "managed block goes from {} to {} lines",
                                    b.body.lines().count(),
                                    expected.lines().count()
                                )),
                            ),
                            Some(_) => (
                                UnitState::Modified,
                                Some("instructions block edited after install".into()),
                            ),
                        },
                    }
                };
                let key = decline_key(unit, &target);
                let declined = check_declined(memory, unit, &key, &hash);
                out.push(UnitReport {
                    unit,
                    target,
                    state,
                    canonical_hash: hash.clone(),
                    path,
                    expected,
                    detail,
                    declined,
                });
            }
        }
    }
    out
}
pub fn load_reports(
    targets: &Targets,
    store: &MemoryStore,
) -> Result<Vec<UnitReport>, crate::MemoryError> {
    Ok(build_reports(targets, &store.load()?))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn modified_copy_is_never_implicit_update() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("skill");
        fs::create_dir_all(dir.join("start")).unwrap();
        fs::write(dir.join("start/SKILL.md"), "personal text").unwrap();
        let targets = Targets {
            skills: vec![SkillsTarget::Native {
                harnesses: vec![],
                dir: dir.clone(),
            }],
            ..Default::default()
        };
        let reports = build_reports(&targets, &SkillsMemory::default());
        let report = reports.iter().find(|r| r.unit.name == "start").unwrap();
        assert_eq!(report.state, UnitState::Modified);
        assert!(report_is_actionable(report));
    }

    #[test]
    fn dangling_instructions_link_is_blocked_instead_of_replaced() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("AGENTS.md");
        #[cfg(unix)]
        std::os::unix::fs::symlink(tmp.path().join("missing"), &file).unwrap();
        let targets = Targets {
            instructions: vec![InstructionsTarget::Native {
                harnesses: vec![],
                file,
            }],
            ..Default::default()
        };
        let reports = build_reports(&targets, &SkillsMemory::default());
        assert_eq!(reports[0].state, UnitState::Blocked);
        assert!(!report_is_actionable(&reports[0]));
    }

    #[test]
    fn damaged_instructions_block_is_blocked_instead_of_appended() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("AGENTS.md");
        let damaged = crate::splice_instructions_block("user text\n", "OLD")
            .replace("<!-- wt:instructions:end -->", "");
        fs::write(&file, &damaged).unwrap();
        let targets = Targets {
            instructions: vec![InstructionsTarget::Native {
                harnesses: vec![],
                file: file.clone(),
            }],
            ..Default::default()
        };
        let reports = build_reports(&targets, &SkillsMemory::default());
        assert_eq!(reports[0].state, UnitState::Blocked);
        crate::sync(&reports, crate::SyncMode::Force).unwrap();
        assert_eq!(fs::read_to_string(file).unwrap(), damaged);
    }

    /// The block an older wt installed, the whole worker protocol, shrinks
    /// to the current one in place: the reader's text around it is kept,
    /// and the report says how far the block shrinks.
    #[test]
    fn an_older_block_shrinks_in_place_and_says_by_how_much() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("AGENTS.md");
        let older = (0..139)
            .map(|line| format!("rule {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        let installed = crate::splice_instructions_block("# Mine\n\nabove\n", &older) + "\nbelow\n";
        fs::write(&file, &installed).unwrap();
        let targets = Targets {
            instructions: vec![InstructionsTarget::Native {
                harnesses: vec![],
                file: file.clone(),
            }],
            ..Default::default()
        };
        let reports = build_reports(&targets, &SkillsMemory::default());
        assert_eq!(reports[0].state, UnitState::Outdated);
        let bundled = crate::bundled_instructions()
            .unwrap()
            .trim_end()
            .lines()
            .count();
        assert_eq!(
            reports[0].detail.as_deref(),
            Some(format!("managed block goes from 139 to {bundled} lines").as_str())
        );
        crate::sync(&reports, crate::SyncMode::Safe).unwrap();
        let text = fs::read_to_string(&file).unwrap();
        assert!(text.starts_with("# Mine\n\nabove\n"), "{text}");
        assert!(text.ends_with("\nbelow\n"), "{text}");
        assert_eq!(crate::count_instructions_blocks(&text), 1);
        assert_eq!(
            crate::extract_instructions_block(&text).unwrap().body,
            crate::bundled_instructions().unwrap().trim_end()
        );
    }

    #[test]
    fn intact_old_stamp_is_safe_to_update() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("skills");
        let path = dir.join("start/SKILL.md");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, crate::stamp_content("older bundle")).unwrap();
        let targets = Targets {
            skills: vec![SkillsTarget::Native {
                harnesses: vec![],
                dir,
            }],
            ..Default::default()
        };
        let report = build_reports(&targets, &SkillsMemory::default())
            .into_iter()
            .find(|r| r.unit.name == "start")
            .unwrap();
        assert_eq!(report.state, UnitState::Outdated);
        assert!(report_is_actionable(&report));
    }

    /// Only an intact older copy updates unasked: a first install, the
    /// reader's own text, a declined version and an unanswered blank ask.
    #[test]
    fn only_an_intact_older_copy_updates_unasked() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("skills");
        for (name, body) in [
            ("start", crate::stamp_content("older bundle")),
            ("wt", crate::stamp_content("older bundle")),
            ("restack", "personal text".to_owned()),
        ] {
            let path = dir.join(name).join("SKILL.md");
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, body).unwrap();
        }
        let targets = Targets {
            skills: vec![SkillsTarget::Native {
                harnesses: vec![],
                dir,
            }],
            ..Default::default()
        };
        let unasked = |memory: &SkillsMemory, name: &str| {
            let reports = build_reports(&targets, memory);
            let report = reports.iter().find(|r| r.unit.name == name).unwrap();
            report_updates_unasked(report, memory)
        };
        let mut memory = SkillsMemory::default();
        assert!(unasked(&memory, "wt"));
        assert!(!unasked(&memory, "restack"), "a modified copy");
        assert!(!unasked(&memory, "manager"), "a first install");
        let start = crate::find_unit("start").unwrap();
        assert!(!start.vars.is_empty());
        assert!(!unasked(&memory, "start"), "a blank nobody filled in");
        for var in start.vars {
            memory.answers.insert(var.key.into(), "notes".into());
        }
        assert!(unasked(&memory, "start"));

        let reports = build_reports(&targets, &memory);
        let wt = reports.iter().find(|r| r.unit.name == "wt").unwrap();
        memory
            .declined
            .insert(decline_key(wt.unit, &wt.target), wt.canonical_hash.clone());
        assert!(!unasked(&memory, "wt"), "a declined version");
    }
}
