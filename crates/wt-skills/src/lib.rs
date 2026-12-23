//! Compile-time bundled agent skills and managed instruction distribution.
//!
//! No runtime read depends on the wt source checkout. All mutable paths,
//! environment values, and process services are explicit inputs.
//!
//! Everything installed carries a hash of its own body. It tells an older copy
//! nobody touched, which wt may replace unasked, from text a person wrote or
//! edited, which wt replaces only after an explicit yes or `--force`.

mod apply;
mod bundle;
mod memory;
mod report;
mod targets;
mod template;

pub use apply::{
    RetiredInstructions, SyncMode, SyncSummary, inspect_retired, retire_instructions, sync,
};
pub use bundle::{TemplateVar, Unit, UnitKind, find_unit, unit_key, unit_source, units};
pub use memory::{MemoryError, MemoryStore, SkillsMemory};
pub use report::{
    TargetRef, UnitReport, UnitState, build_reports, decline_key, load_reports,
    report_is_actionable, report_updates_unasked,
};
pub use targets::{
    AgentToolId, ClaudeInstructions, ClaudeInstructionsMode, InstructionsTarget, RulesyncInfo,
    SkillsTarget, TargetOptions, Targets, detect_targets, harness_can_resolve_skill,
    harness_skill_dirs, no_tools_hint, target_key,
};
pub use template::{
    content_hash, count_instructions_blocks, extract_instructions_block, normalize_body,
    remove_instructions_block, render_template, splice_instructions_block, split_stamp,
    stamp_content, strip_rulesync_keys,
};

use anyhow::{Result, bail};
use wt_core::HarnessId;

/// Return a harness-native invocation for the already-provisioned start skill.
/// The daemon/controller uses this instead of resolving source files at runtime.
pub fn start_skill_invocation(harness: HarnessId) -> Result<String> {
    match harness {
        HarnessId::Claude => Ok("/start".into()),
        HarnessId::Opencode => Ok("@start".into()),
    }
}

/// Fail clearly when the embedded bundle omitted an expected instruction.
pub fn bundled_instructions() -> Result<&'static str> {
    let unit = find_unit("instructions")
        .ok_or_else(|| anyhow::anyhow!("bundled instructions are missing"))?;
    if unit.kind != UnitKind::Instructions {
        bail!("invalid instructions bundle")
    }
    Ok(unit.source)
}
