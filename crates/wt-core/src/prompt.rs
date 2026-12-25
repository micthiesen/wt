//! A prompt an agent's session has open (a question, a permission, a plan)
//! as the board shows it, and the person's answer to it.
//!
//! wt passes on an answer the person gave and never decides one. So an
//! answer names the prompt it was given for ([`PromptSeen`]), and whoever
//! delivers it refuses one whose prompt is no longer the one on screen.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// The most choices a prompt can offer: they are picked by one digit.
pub const MAX_CHOICES: usize = 9;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenPrompt {
    /// Names one ask of one process and is never used again.
    pub id: String,
    /// The tool that asks (`Bash`, `AskUserQuestion`).
    pub tool: String,
    /// The type of the subagent that asks, or `None` for the session itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// Epoch milliseconds.
    pub asked_at: i64,
    pub body: PromptBody,
    /// Why it can only be answered in the session. Its text is still shown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_only: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum PromptBody {
    Questions {
        questions: Vec<Question>,
    },
    Permission {
        /// What the call says it is for.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        about: Option<String>,
        /// The whole command, file change or arguments.
        detail: Vec<DetailLine>,
        /// Why Claude Code asks and what it asks, as its dialog words it.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        asks: Vec<String>,
        choices: Vec<Choice>,
    },
    Plan {
        plan: String,
        choices: Vec<Choice>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Question {
    pub header: String,
    pub text: String,
    pub options: Vec<QuestionOption>,
    pub multi: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionOption {
    pub label: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// A mockup or snippet that goes with the option.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetailLine {
    pub mark: DetailMark,
    pub text: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DetailMark {
    Plain,
    Added,
    Removed,
    /// A path or an argument's name.
    Heading,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Choice {
    pub label: String,
    pub does: ChoiceDoes,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChoiceDoes {
    /// One press answers.
    Send,
    /// The person's own words go with it.
    Write,
    /// It can only be picked in the session.
    Open,
}

/// The prompt an answer was given for: the ask, and everything shown of it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptSeen {
    pub id: String,
    pub digest: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PromptAnswer {
    /// The choice at `index` (from 0) of a permission or a plan, with the
    /// person's words when it takes them.
    Choice { index: usize, text: Option<String> },
    /// One answer per question, in their order.
    Questions(Vec<QuestionAnswer>),
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionAnswer {
    /// The picked options, by index from 0, ascending.
    pub options: Vec<usize>,
    /// The person's own words, alone or beside picked options.
    pub own: Option<String>,
}

impl OpenPrompt {
    pub fn seen(&self) -> PromptSeen {
        let shown = serde_json::to_vec(&(&self.tool, &self.agent, &self.body, &self.open_only))
            .expect("a prompt serializes");
        PromptSeen {
            id: self.id.clone(),
            digest: Sha256::digest(&shown)
                .iter()
                .take(16)
                .map(|byte| format!("{byte:02x}"))
                .collect(),
        }
    }

    pub fn is_question(&self) -> bool {
        matches!(self.body, PromptBody::Questions { .. })
    }

    /// A permission's or a plan's choices.
    pub fn choices(&self) -> &[Choice] {
        match &self.body {
            PromptBody::Questions { .. } => &[],
            PromptBody::Permission { choices, .. } | PromptBody::Plan { choices, .. } => choices,
        }
    }

    /// Whether `answer` is a whole answer to this prompt that wt can pass
    /// on. Half an answer is refused, never completed.
    pub fn accepts(&self, answer: &PromptAnswer) -> Result<(), String> {
        if let Some(why) = &self.open_only {
            return Err(why.clone());
        }
        let written = |text: &Option<String>| text.as_ref().is_some_and(|t| !t.trim().is_empty());
        match (&self.body, answer) {
            (PromptBody::Questions { questions }, PromptAnswer::Questions(answers)) => {
                if questions.is_empty() || questions.len() != answers.len() {
                    return Err("every question needs an answer".into());
                }
                for (question, answer) in questions.iter().zip(answers) {
                    let own = written(&answer.own);
                    let count = answer.options.len() + usize::from(own);
                    if answer
                        .options
                        .iter()
                        .any(|at| *at >= question.options.len())
                        || !answer.options.is_sorted_by(|a, b| a < b)
                    {
                        return Err("the answer names an option that is not offered".into());
                    }
                    if count == 0 || (!question.multi && count > 1) {
                        return Err("every question needs an answer".into());
                    }
                }
                Ok(())
            }
            (PromptBody::Questions { .. }, _) | (_, PromptAnswer::Questions(_)) => {
                Err("the answer is for another kind of prompt".into())
            }
            (_, PromptAnswer::Choice { index, text }) => match self.choices().get(*index) {
                None => Err("the answer names a choice that is not offered".into()),
                Some(choice) => match choice.does {
                    ChoiceDoes::Send if text.is_none() => Ok(()),
                    ChoiceDoes::Write if written(text) => Ok(()),
                    ChoiceDoes::Open => Err("pick this one in the session".into()),
                    _ => Err("the answer does not fit the choice".into()),
                },
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn choice(label: &str, does: ChoiceDoes) -> Choice {
        Choice {
            label: label.into(),
            does,
        }
    }

    fn permission() -> OpenPrompt {
        OpenPrompt {
            id: "a-1".into(),
            tool: "Bash".into(),
            agent: None,
            asked_at: 1,
            body: PromptBody::Permission {
                about: None,
                detail: vec![DetailLine {
                    mark: DetailMark::Plain,
                    text: "npm view left-pad".into(),
                }],
                asks: vec!["Do you want to proceed?".into()],
                choices: vec![
                    choice("Yes", ChoiceDoes::Send),
                    choice("Yes, always", ChoiceDoes::Open),
                    choice("No, and say why", ChoiceDoes::Write),
                ],
            },
            open_only: None,
        }
    }

    fn questions(multi: [bool; 2]) -> OpenPrompt {
        let option = |label: &str| QuestionOption {
            label: label.into(),
            description: String::new(),
            preview: None,
        };
        OpenPrompt {
            body: PromptBody::Questions {
                questions: multi
                    .map(|multi| Question {
                        header: "Pick".into(),
                        text: "Which?".into(),
                        options: vec![option("A"), option("B")],
                        multi,
                    })
                    .to_vec(),
            },
            ..permission()
        }
    }

    #[test]
    fn the_witness_covers_the_ask_and_all_that_is_shown_of_it() {
        let shown = permission();
        assert_eq!(shown.seen(), shown.clone().seen());
        // When it was asked is not shown as part of what is asked.
        let later = OpenPrompt {
            asked_at: 9,
            ..shown.clone()
        };
        assert_eq!(shown.seen(), later.seen());
        let again = OpenPrompt {
            id: "a-2".into(),
            ..shown.clone()
        };
        assert_ne!(shown.seen(), again.seen());
        let mut other = shown.clone();
        let PromptBody::Permission { detail, .. } = &mut other.body else {
            unreachable!()
        };
        detail[0].text.push_str(" && rm -rf /");
        assert_ne!(shown.seen().digest, other.seen().digest);
        let mut relabelled = shown.clone();
        let PromptBody::Permission { choices, .. } = &mut relabelled.body else {
            unreachable!()
        };
        choices.swap(0, 2);
        assert_ne!(shown.seen().digest, relabelled.seen().digest);
    }

    #[test]
    fn only_a_whole_answer_to_this_prompt_is_accepted() {
        let pick = |index, text: Option<&str>| PromptAnswer::Choice {
            index,
            text: text.map(str::to_owned),
        };
        let prompt = permission();
        assert!(prompt.accepts(&pick(0, None)).is_ok());
        assert!(prompt.accepts(&pick(0, Some("no"))).is_err());
        assert!(prompt.accepts(&pick(1, None)).is_err());
        assert!(prompt.accepts(&pick(2, Some("use B"))).is_ok());
        assert!(prompt.accepts(&pick(2, Some("  "))).is_err());
        assert!(prompt.accepts(&pick(2, None)).is_err());
        assert!(prompt.accepts(&pick(3, None)).is_err());
        assert!(prompt.accepts(&PromptAnswer::Questions(vec![])).is_err());
        let closed = OpenPrompt {
            open_only: Some("not read".into()),
            ..permission()
        };
        assert_eq!(closed.accepts(&pick(0, None)), Err("not read".into()));

        let answer = |options: &[usize], own: Option<&str>| QuestionAnswer {
            options: options.to_vec(),
            own: own.map(str::to_owned),
        };
        let asked = questions([false, true]);
        let sent = |answers: Vec<QuestionAnswer>| asked.accepts(&PromptAnswer::Questions(answers));
        assert!(sent(vec![answer(&[1], None), answer(&[0, 1], None)]).is_ok());
        assert!(sent(vec![answer(&[], Some("C")), answer(&[0], Some("C"))]).is_ok());
        assert!(sent(vec![answer(&[1], None)]).is_err());
        assert!(sent(vec![answer(&[1], None), answer(&[], None)]).is_err());
        assert!(sent(vec![answer(&[0, 1], None), answer(&[0], None)]).is_err());
        assert!(sent(vec![answer(&[2], None), answer(&[0], None)]).is_err());
        assert!(sent(vec![answer(&[0], None), answer(&[1, 0], None)]).is_err());
        assert!(asked.accepts(&pick(0, None)).is_err());
    }
}
