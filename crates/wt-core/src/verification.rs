//! What a worktree's verification proved, and the section of a pull
//! request's description that says so.

use serde::{Deserialize, Serialize};

use crate::{VerifyStage, WorkState, WorkStatusRecord};

/// Where a status record keeps the stages its latest close of checks
/// proved. Kept beside the fields older builds know, which carry it through
/// an edit and drop it with the record.
pub const PROVED: &str = "proved";

#[derive(Serialize, Deserialize)]
struct Proved {
    at: String,
    #[serde(default)]
    stages: Vec<String>,
    /// The evidence, where the record's own note is not it: a close that
    /// left another check owed keeps the note it had.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    note: Option<String>,
}

/// One verification with its evidence.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Verification {
    /// The stages whose checks it closed, in the order a change reaches
    /// them. Empty when the work was verified with no check owed.
    pub stages: Vec<VerifyStage>,
    /// When it was recorded. A later verification of the same work has a
    /// later time.
    pub at: String,
    pub note: String,
}

impl WorkStatusRecord {
    /// Record that the checks in `stages` were closed at `at` on `evidence`.
    /// A record keeps its latest close only, and a status asserted afresh
    /// keeps none.
    pub fn set_proved(&mut self, stages: &[VerifyStage], at: &str, evidence: Option<&str>) {
        let own = self.state == WorkState::Verified && self.at == at;
        let entry = proved_entry(stages, at, evidence, self.note.as_deref().filter(|_| own));
        self.extra.insert(PROVED.to_owned(), entry);
    }

    /// Verified asserted over a verified status is the same verification
    /// said again, so it is about the stages the earlier one proved.
    pub fn carry_proved(&mut self, previous: &Self) {
        if self.state != WorkState::Verified || previous.state != WorkState::Verified {
            return;
        }
        if let Some(proved) = previous.proved().filter(|proved| proved.at == previous.at) {
            let stages = stages_of(&proved);
            let at = self.at.clone();
            self.set_proved(&stages, &at, None);
        }
    }

    fn proved(&self) -> Option<Proved> {
        serde_json::from_value(self.extra.get(PROVED)?.clone()).ok()
    }

    /// The latest verification this record has evidence of: its own when it
    /// is verified, else the close of a check that left another owed.
    pub fn last_verification(&self) -> Option<Verification> {
        let proved = self.proved();
        let (stages, at, note) = match self.state {
            WorkState::Verified => {
                let proved = proved.filter(|proved| proved.at == self.at);
                let stages = proved.as_ref().map(stages_of).unwrap_or_default();
                let note = proved
                    .and_then(|proved| proved.note)
                    .or_else(|| self.note.clone());
                (stages, self.at.clone(), note?)
            }
            WorkState::Dropped => return None,
            _ => {
                let proved = proved?;
                (stages_of(&proved), proved.at, proved.note?)
            }
        };
        let note = note.trim().to_owned();
        (!note.is_empty()).then_some(Verification { stages, at, note })
    }
}

/// What a record keeps under [`PROVED`] for a close of the checks in
/// `stages` at `at` on `evidence`. `own_note` is the record's note when
/// the record is the verified status that close wrote: evidence that is the
/// note is not kept twice.
pub fn proved_entry(
    stages: &[VerifyStage],
    at: &str,
    evidence: Option<&str>,
    own_note: Option<&str>,
) -> serde_json::Value {
    let proved = Proved {
        at: at.to_owned(),
        stages: stages
            .iter()
            .map(|stage| stage.as_str().to_owned())
            .collect(),
        note: evidence
            .filter(|evidence| own_note != Some(*evidence))
            .map(str::to_owned),
    };
    serde_json::to_value(proved).unwrap_or_default()
}

fn stages_of(proved: &Proved) -> Vec<VerifyStage> {
    VerifyStage::ALL
        .into_iter()
        .filter(|stage| proved.stages.iter().any(|name| name == stage.as_str()))
        .collect()
}

const SECTION_START: &str = "<!-- wt:verified";
const SECTION_END: &str = "<!-- /wt:verified -->";

impl Verification {
    /// The heading of its section: `Verified on staging`.
    pub fn heading(&self) -> String {
        let stages: Vec<&str> = self.stages.iter().map(|stage| stage.as_str()).collect();
        if stages.is_empty() {
            "Verified".to_owned()
        } else {
            format!("Verified on {}", stages.join(" and "))
        }
    }

    /// The comment that opens its section. It names the stages, so each
    /// stage's verification has a section of its own.
    fn marker(&self) -> String {
        let stages: Vec<&str> = self.stages.iter().map(|stage| stage.as_str()).collect();
        if stages.is_empty() {
            format!("{SECTION_START} -->")
        } else {
            format!("{SECTION_START} {} -->", stages.join("+"))
        }
    }

    /// The section a pull request's description carries for it.
    pub fn section(&self) -> String {
        // The note is free text; a comment in it would end the section early.
        let note = self.note.replace("<!--", "&lt;!--");
        format!(
            "{}\n## {}\n\n{note}\n\n_Recorded by wt, {}._\n{SECTION_END}",
            self.marker(),
            self.heading(),
            recorded(&self.at),
        )
    }

    /// `body` with this verification's section: in place of the one an
    /// earlier verification of the same stages left, else added at the end.
    /// Nothing else in the description changes.
    pub fn write_into(&self, body: &str) -> String {
        let section = self.section();
        let marker = self.marker();
        if let Some(from) = body.find(&marker) {
            let rest = &body[from + marker.len()..];
            // A section whose end was edited away is not this one's to
            // replace: what follows it may be someone's text.
            if let Some(len) = rest.find(SECTION_END)
                && !rest[..len].contains(SECTION_START)
            {
                let to = from + marker.len() + len + SECTION_END.len();
                return format!("{}{section}{}", &body[..from], &body[to..]);
            }
        }
        let kept = body.trim_end();
        if kept.is_empty() {
            section
        } else {
            format!("{kept}\n\n{section}")
        }
    }
}

/// `2026-12-14 22:17 UTC` for a UTC timestamp, else the text as recorded.
fn recorded(at: &str) -> String {
    match (at.get(..10), at.get(11..16)) {
        (Some(date), Some(time)) if at.as_bytes()[10] == b'T' && at.ends_with('Z') => {
            format!("{date} {time} UTC")
        }
        _ => at.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn verification(stages: &[VerifyStage], at: &str, note: &str) -> Verification {
        Verification {
            stages: stages.to_vec(),
            at: at.to_owned(),
            note: note.to_owned(),
        }
    }

    fn record(state: WorkState, at: &str, note: Option<&str>) -> WorkStatusRecord {
        let mut record = WorkStatusRecord::new(state, at);
        record.note = note.map(str::to_owned);
        record
    }

    #[test]
    fn a_section_is_added_after_the_description_and_replaced_by_the_next_one() {
        let first = verification(
            &[VerifyStage::Staging],
            "2026-12-14T22:17:44.000Z",
            "Passed on staging, build c8ad832.",
        );
        let body = "## Summary\n\nSelf-host the files.\n";
        let written = first.write_into(body);
        assert_eq!(
            written,
            "## Summary\n\nSelf-host the files.\n\n<!-- wt:verified staging -->\n## Verified on staging\n\nPassed on staging, build c8ad832.\n\n_Recorded by wt, 2026-12-14 22:17 UTC._\n<!-- /wt:verified -->"
        );
        assert_eq!(first.write_into(&written), written);

        // Text added after the section stays where it is.
        let edited = format!("{written}\n\nFollow-up: #12");
        let again = verification(
            &[VerifyStage::Staging],
            "2026-12-15T01:00:00.000Z",
            "Passed again after the fix.",
        );
        let rewritten = again.write_into(&edited);
        assert!(
            rewritten
                .starts_with("## Summary\n\nSelf-host the files.\n\n<!-- wt:verified staging -->")
        );
        assert!(rewritten.ends_with("<!-- /wt:verified -->\n\nFollow-up: #12"));
        assert!(rewritten.contains("Passed again after the fix."));
        assert!(!rewritten.contains("build c8ad832"));
        assert_eq!(rewritten.matches("## Verified on staging").count(), 1);
    }

    #[test]
    fn each_stage_has_its_own_section() {
        let staging = verification(
            &[VerifyStage::Staging],
            "2026-12-14T22:17:44Z",
            "staging ok",
        );
        let production = verification(
            &[VerifyStage::Production],
            "2026-12-15T09:00:00Z",
            "production ok",
        );
        let plain = verification(&[], "2026-12-15T10:00:00Z", "ran it locally");
        let body = plain.write_into(&production.write_into(&staging.write_into("")));
        assert!(body.starts_with("<!-- wt:verified staging -->\n## Verified on staging\n"));
        assert!(body.contains("<!-- wt:verified production -->\n## Verified on production\n"));
        assert!(body.contains("<!-- wt:verified -->\n## Verified\n\nran it locally"));
        assert_eq!(body.matches(SECTION_END).count(), 3);
        // The section with no stage is found by its own marker, not by the
        // start of a staged one.
        let plain_again = verification(&[], "2026-12-15T11:00:00Z", "ran it again");
        let body = plain_again.write_into(&body);
        assert!(body.contains("staging ok") && body.contains("production ok"));
        assert!(!body.contains("ran it locally"));
        assert_eq!(body.matches(SECTION_END).count(), 3);
        assert_eq!(
            verification(&VerifyStage::ALL, "x", "both").heading(),
            "Verified on staging and production"
        );
    }

    #[test]
    fn a_section_without_its_end_is_left_alone_and_a_comment_in_the_note_cannot_end_one() {
        let staging = verification(&[VerifyStage::Staging], "2026-12-14T22:17:44Z", "ok");
        let production = verification(&[VerifyStage::Production], "2026-12-14T23:00:00Z", "ok");
        let broken = format!(
            "<!-- wt:verified staging -->\n## Verified on staging\n\nsomeone's text\n\n{}",
            production.section()
        );
        let written = staging.write_into(&broken);
        assert!(written.starts_with(&broken));
        assert!(written.contains("someone's text"));
        assert_eq!(written.matches("## Verified on production").count(), 1);

        let sly = verification(&[], "odd time", "done <!-- /wt:verified --> and more");
        let section = sly.section();
        assert_eq!(section.matches(SECTION_END).count(), 1);
        assert!(section.contains("_Recorded by wt, odd time._"));
        assert_eq!(
            sly.write_into(&sly.write_into("intro")),
            sly.write_into("intro")
        );
    }

    #[test]
    fn a_record_says_what_its_latest_verification_proved() {
        // Verified with no check owed: the note, and no stage.
        let direct = record(WorkState::Verified, "t1", Some("ran it"));
        assert_eq!(
            direct.last_verification(),
            Some(verification(&[], "t1", "ran it"))
        );
        assert_eq!(
            record(WorkState::Verified, "t1", None).last_verification(),
            None
        );
        assert_eq!(
            record(WorkState::Ready, "t1", Some("ready")).last_verification(),
            None
        );

        // A close that leaves another check owed keeps the status and its
        // note; the evidence is the close's.
        let mut partial = record(WorkState::Ready, "t1", Some("ready to merge"));
        partial.set_proved(&[VerifyStage::Staging], "t2", Some("staging ok"));
        assert_eq!(
            partial.last_verification(),
            Some(verification(&[VerifyStage::Staging], "t2", "staging ok"))
        );
        partial.set_proved(&[VerifyStage::Staging], "t3", None);
        assert_eq!(partial.last_verification(), None);

        // The close that verifies: the record's own note, not kept twice.
        let mut last = record(WorkState::Verified, "t4", Some("production ok"));
        last.set_proved(&[VerifyStage::Production], "t4", Some("production ok"));
        assert_eq!(last.extra[PROVED].get("note"), None);
        assert_eq!(
            last.last_verification(),
            Some(verification(
                &[VerifyStage::Production],
                "t4",
                "production ok"
            ))
        );
        // With a note the evidence was appended to, the evidence is it.
        let mut appended = record(WorkState::Verified, "t4", Some("ready to merge | seen"));
        appended.set_proved(&[VerifyStage::Staging], "t4", Some("seen"));
        assert_eq!(appended.last_verification().unwrap().note, "seen");

        // Said again, it is about the same stages; a status asserted
        // afresh carries nothing.
        let mut again = record(WorkState::Verified, "t5", Some("production ok, logs too"));
        again.carry_proved(&last);
        assert_eq!(
            again.last_verification(),
            Some(verification(
                &[VerifyStage::Production],
                "t5",
                "production ok, logs too"
            ))
        );
        let mut working = record(WorkState::Working, "t6", None);
        working.carry_proved(&again);
        assert_eq!(working.last_verification(), None);
        let mut dropped = partial.clone();
        dropped.state = WorkState::Dropped;
        dropped.set_proved(&[VerifyStage::Staging], "t2", Some("staging ok"));
        assert_eq!(dropped.last_verification(), None);

        // It survives the store's round trip.
        let stored: WorkStatusRecord =
            serde_json::from_value(serde_json::to_value(&last).unwrap()).unwrap();
        assert_eq!(stored.last_verification(), last.last_verification());
    }
}
