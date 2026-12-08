//! Native access to the compile-time bundled skills.

use anyhow::{Context, Result, bail};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::IsTerminal,
    path::PathBuf,
    time::Duration,
};
use wt_core::HarnessId;
use wt_platform::process::CommandSpec;

use crate::context::AppContext;

fn target_options(context: &AppContext) -> wt_skills::TargetOptions {
    options_for(&context.config, &context.home)
}

fn options_for(config: &wt_config::Config, home: &std::path::Path) -> wt_skills::TargetOptions {
    wt_skills::TargetOptions {
        home: home.to_owned(),
        codex_home: std::env::var_os("CODEX_HOME").map(PathBuf::from),
        pi_dir: std::env::var_os("PI_CODING_AGENT_DIR").map(PathBuf::from),
        claude_instructions: match config.skills.claude_instructions {
            wt_config::ClaudeInstructions::Auto => wt_skills::ClaudeInstructions::Auto,
            wt_config::ClaudeInstructions::Write => wt_skills::ClaudeInstructions::Write,
            wt_config::ClaudeInstructions::Skip => wt_skills::ClaudeInstructions::Skip,
        },
    }
}

/// Build the native prompt for an already installed start skill. Callers can
/// use this in worker starts without depending on the repository checkout.
pub async fn start_prompt(context: &AppContext, harness: HarnessId) -> Result<String> {
    let options = target_options(context);
    let can_resolve = tokio::task::spawn_blocking(move || {
        wt_skills::harness_can_resolve_skill(harness, "start", &options)
    })
    .await
    .context("join skill lookup")?;
    if !can_resolve {
        bail!(
            "the `{}` harness cannot resolve the bundled `start` skill; run `wt skills sync start --yes` on this host and retry",
            harness.as_str()
        );
    }
    wt_skills::start_skill_invocation(harness).context("select native start-skill invocation")
}

/// Bring installed skills up to date before the TUI takes control of the
/// terminal. An intact copy wt installed updates without a question
/// (`[skills] auto_update`), so a release does not stop a relaunching board
/// at a prompt; a first install asks, and a modified local copy always
/// requires a separate explicit yes. Startup is silent on non-interactive
/// runs and when every managed copy is already fresh.
pub async fn startup_check(context: &AppContext) -> Result<()> {
    startup_check_for(
        &context.config,
        &context.home,
        &context.processes,
        &context.cancellation,
    )
    .await
}

/// [`startup_check`] from what it reads: a board connected to the wt
/// service has a configuration and a terminal, and no application context.
pub async fn startup_check_for(
    config: &wt_config::Config,
    home: &std::path::Path,
    processes: &wt_platform::process::ProcessRunner,
    cancellation: &tokio_util::sync::CancellationToken,
) -> Result<()> {
    if std::env::var_os("WT_SKILLS").is_some_and(|value| value == "off")
        || !config.skills.startup_check
        || !std::io::stdin().is_terminal()
        || !std::io::stderr().is_terminal()
    {
        return Ok(());
    }
    let options = options_for(config, home);
    let memory = wt_skills::MemoryStore::new(home.join(".cache/wt/skills.json"));
    let (targets, mut mem, reports) = tokio::task::spawn_blocking({
        let memory = memory.clone();
        move || {
            let targets = wt_skills::detect_targets(&options);
            let mem = memory.load()?;
            let reports = wt_skills::build_reports(&targets, &mem);
            Ok::<_, wt_skills::MemoryError>((targets, mem, reports))
        }
    })
    .await
    .context("join startup skills scan")??;
    if targets.harnesses.is_empty() {
        return Ok(());
    }
    let actionable = reports
        .iter()
        .filter(|r| wt_skills::report_is_actionable(r))
        .collect::<Vec<_>>();
    if actionable.is_empty() {
        return Ok(());
    }
    let mut by_unit: BTreeMap<&str, Vec<&wt_skills::UnitReport>> = BTreeMap::new();
    for report in actionable {
        by_unit.entry(report.unit.name).or_default().push(report)
    }
    let auto = config.skills.auto_update;
    let unasked: BTreeSet<String> = by_unit
        .iter()
        .filter(|(_, items)| {
            auto && items
                .iter()
                .all(|r| wt_skills::report_updates_unasked(r, &mem))
        })
        .map(|(name, _)| (*name).to_owned())
        .collect();
    // Whether anything was put to the person. When nothing was, a failure
    // below must not keep the board from starting.
    let mut asked = unasked.len() < by_unit.len();
    if asked {
        eprintln!(
            "wt: {} agent-skill update(s) available",
            by_unit.len() - unasked.len()
        );
    }
    let mut accepted = unasked.clone();
    for (name, items) in by_unit {
        if unasked.contains(name) {
            continue;
        }
        let modified = items
            .iter()
            .any(|r| r.state == wt_skills::UnitState::Modified);
        let message = if modified {
            format!("~ {name}: local copy differs. Overwrite with the wt-managed version? [y/N] ")
        } else {
            format!("Install/update {name}? [Y/n] ")
        };
        let yes = crate::prompt::confirm(&message, !modified, cancellation).await?;
        if yes {
            accepted.insert(name.to_owned());
        } else {
            memory.update(|state| {
                for r in &items {
                    state.declined.insert(
                        wt_skills::decline_key(r.unit, &r.target),
                        r.canonical_hash.clone(),
                    );
                }
            })?;
        }
    }
    if accepted.is_empty() {
        return Ok(());
    }
    let mut changed = false;
    for report in &reports {
        if accepted.contains(report.unit.name) {
            for var in report.unit.vars {
                if !mem.answers.contains_key(var.key) {
                    let answer =
                        crate::prompt::read_line(&format!("{}: ", var.prompt), cancellation)
                            .await?
                            .unwrap_or_default();
                    mem.answers.insert(var.key.into(), answer.trim().into());
                    changed = true;
                }
            }
        }
    }
    if changed {
        memory.save(&mem)?;
    }
    let mut fresh_reports = tokio::task::spawn_blocking({
        let targets = targets.clone();
        let mem = mem.clone();
        move || wt_skills::build_reports(&targets, &mem)
    })
    .await
    .context("join startup skills refresh")?;
    fresh_reports.retain(|r| {
        accepted.contains(r.unit.name)
            && matches!(
                r.state,
                wt_skills::UnitState::Missing
                    | wt_skills::UnitState::Outdated
                    | wt_skills::UnitState::Modified
            )
    });
    let roots = fresh_reports
        .iter()
        .filter_map(|r| match &r.target {
            wt_skills::TargetRef::Skills(wt_skills::SkillsTarget::Rulesync {
                rulesync, ..
            })
            | wt_skills::TargetRef::Instructions(wt_skills::InstructionsTarget::Rulesync {
                rulesync,
                ..
            }) => Some(rulesync.clone()),
            _ => None,
        })
        .fold(BTreeMap::new(), |mut m, r| {
            m.insert(r.root.clone(), r);
            m
        })
        .into_values()
        .collect::<Vec<_>>();
    let mut approved_roots = BTreeSet::new();
    for root in roots {
        // The same command, approved for this pipeline before, is not a
        // new question.
        if auto && mem.regen_approved(&root.root, &root.regen) {
            approved_roots.insert(root.root);
            continue;
        }
        asked = true;
        if crate::prompt::confirm(
            &format!(
                "Applying will run `{}` in {}. Continue? [Y/n] ",
                root.regen.join(" "),
                root.root.display()
            ),
            true,
            cancellation,
        )
        .await?
        {
            memory.update(|state| state.approve_regen(&root.root, &root.regen))?;
            approved_roots.insert(root.root);
        }
    }
    fresh_reports.retain(|r| match &r.target {
        wt_skills::TargetRef::Skills(wt_skills::SkillsTarget::Rulesync { rulesync, .. })
        | wt_skills::TargetRef::Instructions(wt_skills::InstructionsTarget::Rulesync {
            rulesync,
            ..
        }) => approved_roots.contains(&rulesync.root),
        _ => true,
    });
    let applied = tokio::task::spawn_blocking(move || {
        wt_skills::sync(&fresh_reports, wt_skills::SyncMode::Force)
    })
    .await
    .context("join startup skills apply")?;
    let applied = match applied {
        Ok(applied) => applied,
        Err(error) if !asked => {
            let text =
                wt_core::sanitize_terminal_text(&format!("could not update agent skills: {error}"));
            tracing::warn!(target: "wt::skills", %error, event_source = "skills", event_text = %text, "startup skills update failed");
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    if applied.installed + applied.updated > 0 {
        eprintln!(
            "wt: installed {}, updated {} agent-skill unit(s)",
            applied.installed, applied.updated
        );
    }
    if applied.updated > 0 && !unasked.is_empty() {
        // Nobody was asked, so the feed is where this is seen.
        let text = format!(
            "updated agent skills: {}",
            unasked.iter().cloned().collect::<Vec<_>>().join(", ")
        );
        tracing::info!(target: "wt::skills", event_source = "skills", event_text = %text, "agent skills updated at startup");
    }
    for root in approved_roots {
        if let Some(info) = targets
            .skills
            .iter()
            .find_map(|t| match t {
                wt_skills::SkillsTarget::Rulesync { rulesync, .. } if rulesync.root == root => {
                    Some(rulesync.clone())
                }
                _ => None,
            })
            .or_else(|| {
                targets.instructions.iter().find_map(|t| match t {
                    wt_skills::InstructionsTarget::Rulesync { rulesync, .. }
                        if rulesync.root == root =>
                    {
                        Some(rulesync.clone())
                    }
                    _ => None,
                })
            })
        {
            let Some((program, args)) = info.regen.split_first() else {
                continue;
            };
            let mut spec = CommandSpec::new(program).args(args).cwd(root);
            spec.timeout = Duration::from_secs(180);
            let output = match processes.run(spec, cancellation).await {
                Ok(output) => output,
                Err(error) if !asked => {
                    tracing::warn!(target: "wt::skills", %error, "rulesync generator did not run");
                    continue;
                }
                Err(error) => return Err(error).context("run rulesync generator"),
            };
            if !output.status.success() {
                eprintln!("rulesync generation failed: {}", output.stderr_text());
            }
        }
    }
    Ok(())
}

pub fn target_options_for(context: &AppContext) -> wt_skills::TargetOptions {
    target_options(context)
}
