//! What a row waits on the person for, answered from the board with one
//! digit: a prompt open in its agent's session, or the ask of a needs-human
//! status. The details pane shows it, or an overlay of the same where the
//! pane cannot.
//!
//! A digit answers only what is on screen: the renderer reports the decision
//! whose choices it drew whole ([`Decisions::drew`]), and a key counts once
//! that one has been up for [`SETTLE`]. The answer names it, and the owning
//! host compares again before it passes anything on.

use std::time::Duration;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use tokio::time::Instant;
use wt_core::{
    WorkState,
    prompt::{ChoiceDoes, OpenPrompt, PromptAnswer, PromptBody, PromptSeen, QuestionAnswer},
};

use super::interaction::prompt_editor;
use super::{InputResult, Interaction, Model, TextPrompt, VisualItem, overlay_scroll};
use crate::{
    Seen, SessionTarget, StatusClaim, TextAction, UiAction, UiReply,
    render::details::split_note_sections,
};

/// How long a decision is on screen before a digit answers it.
const SETTLE: Duration = super::reply::CONFIRM_SETTLE;
/// How long a digit that came too early holds the next: a held key repeats
/// well within it.
const HOLD: Duration = Duration::from_millis(250);
/// How long the digit that answered holds the next one, unless another key
/// comes between: a held or doubled press must not reach the prompt after
/// the one it answered. A guess above the usual delay before a held key
/// repeats.
const REPEAT: Duration = Duration::from_millis(900);
/// Answers and passed prompts remembered. A prompt is open for one ask, so
/// an old entry matches nothing.
const REMEMBERED: usize = 64;

/// Whose decision it is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Place {
    Row(String),
    /// A special session (the manager), which has no row.
    Slot(SessionTarget),
}

impl Place {
    fn key_and_target(&self) -> (Option<String>, SessionTarget) {
        match self {
            Self::Row(key) => (Some(key.clone()), SessionTarget::Harness),
            Self::Slot(target) => (None, *target),
        }
    }

    fn board_key(&self) -> String {
        let (key, target) = self.key_and_target();
        wt_board::session_menu_key(key.as_deref(), target)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum DecisionId {
    Prompt { place: Place, seen: PromptSeen },
    Ask { key: String, claim: StatusClaim },
}

#[derive(Clone, Debug)]
pub(crate) struct Decision {
    pub id: DecisionId,
    pub kind: DecisionKind,
}

#[derive(Clone, Debug)]
pub(crate) enum DecisionKind {
    Prompt {
        prompt: OpenPrompt,
        /// How many the session has open, this one included.
        open: usize,
    },
    Ask {
        note: String,
        recommend: Option<String>,
    },
}

/// The open overlay of a decision.
#[derive(Debug, PartialEq, Eq)]
pub struct DecisionPrompt {
    pub(crate) place: Place,
    pub(crate) scroll: usize,
    pub(crate) max_scroll: usize,
    /// The decision and question the scroll position is of.
    pub(crate) scrolled: Option<(DecisionId, usize)>,
    /// The screen is too small to show it.
    pub(crate) no_room: bool,
}

/// The answers picked so far for a prompt that takes more than one key.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Draft {
    /// The questions answered, in order.
    pub done: Vec<QuestionAnswer>,
    /// What is picked for the one being asked.
    pub picked: QuestionAnswer,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Sent {
    id: DecisionId,
    /// The answer in the words of its choice.
    pub said: String,
    pub uncertain: bool,
}

#[derive(Debug, Default)]
pub(crate) struct Decisions {
    /// The decision and question of it the last frame drew whole, and since
    /// when it has been there.
    drawn: Option<(DecisionId, usize, Instant)>,
    /// What the frame being drawn shows.
    drawing: Option<(DecisionId, usize)>,
    draft: Option<(DecisionId, Draft)>,
    sent: Vec<Sent>,
    /// Prompts Space has moved on from.
    passed: Vec<DecisionId>,
    /// Rows back on the board today that Space has stopped at.
    greeted: Vec<String>,
    held_until: Option<Instant>,
    /// The width and height the details pane last had for its text.
    pub(crate) pane: (usize, usize),
    /// The prompt and question the pane's scroll position is of, so that the
    /// next one starts at its first line.
    pub(crate) pane_scrolled: Option<(DecisionId, usize)>,
}

impl Decisions {
    pub(crate) fn begin_frame(&mut self) {
        self.drawing = None;
    }

    pub(crate) fn drew(&mut self, id: DecisionId, question: usize) {
        self.drawing = Some((id, question));
    }

    /// The frame is complete. `covered` says a layer lies over the decision.
    pub(crate) fn end_frame(&mut self, covered: bool, now: Instant) {
        self.drawn = self
            .drawing
            .take()
            .filter(|_| !covered)
            .map(|(id, question)| match self.drawn.take() {
                Some((was, at, since)) if was == id && at == question => (was, at, since),
                _ => (id, question, now),
            });
    }

    /// The person was in a session: what the board shows is new to them.
    pub(crate) fn left_screen(&mut self) {
        self.drawn = None;
    }

    pub(crate) fn sent(&self, id: &DecisionId) -> Option<&Sent> {
        self.sent.iter().find(|sent| sent.id == *id)
    }

    pub(crate) fn draft(&self, id: &DecisionId) -> Draft {
        self.draft
            .as_ref()
            .filter(|(of, _)| of == id)
            .map(|(_, draft)| draft.clone())
            .unwrap_or_default()
    }

    /// A key other than a digit: the next digit is a press of its own.
    pub(super) fn other_key(&mut self) {
        self.held_until = None;
    }

    /// A digit was taken and did nothing: neither will the next right after.
    fn hold(&mut self, now: Instant) {
        let until = now + HOLD;
        self.held_until = Some(self.held_until.map_or(until, |held| held.max(until)));
    }

    /// A digit acted on something else: held down, it must not answer what
    /// that uncovers.
    pub(super) fn digit_acted(&mut self) {
        self.held_until = Some(Instant::now() + REPEAT);
    }

    /// The answer just made never left this board.
    pub(crate) fn never_left(&mut self, action: &UiAction) {
        if let Some(id) = answered(action) {
            self.sent.retain(|sent| sent.id != id);
        }
    }

    fn remember(&mut self, id: DecisionId, said: String) {
        self.draft = None;
        self.digit_acted();
        self.sent.retain(|sent| sent.id != id);
        self.sent.push(Sent {
            id,
            said,
            uncertain: false,
        });
        if self.sent.len() > REMEMBERED {
            self.sent.remove(0);
        }
    }
}

/// The decision an answer was sent for.
fn answered(action: &UiAction) -> Option<DecisionId> {
    match action {
        UiAction::AnswerPrompt {
            key, target, seen, ..
        } => Some(DecisionId::Prompt {
            place: match key {
                Some(key) => Place::Row(key.clone()),
                None => Place::Slot(*target),
            },
            seen: seen.0.clone(),
        }),
        UiAction::AnswerAsk { key, seen, .. } => Some(DecisionId::Ask {
            key: key.clone(),
            claim: seen.0.clone(),
        }),
        _ => None,
    }
}

/// The digit a plain key press is.
fn digit(key: KeyEvent) -> Option<usize> {
    match key.code {
        KeyCode::Char(digit @ '0'..='9')
            if !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER) =>
        {
            Some(digit as usize - '0' as usize)
        }
        _ => None,
    }
}

pub(super) fn is_digit(key: KeyEvent) -> bool {
    digit(key).is_some()
}

impl Model {
    /// What `place` waits on the person for: its oldest open prompt, else
    /// the ask of its needs-human status.
    pub(crate) fn decision_of(&self, place: &Place) -> Option<Decision> {
        if let Some(open) = self.board.prompts.get(&place.board_key())
            && let Some(prompt) = open.iter().min_by_key(|prompt| prompt.asked_at)
        {
            return Some(Decision {
                id: DecisionId::Prompt {
                    place: place.clone(),
                    seen: prompt.seen(),
                },
                kind: DecisionKind::Prompt {
                    prompt: prompt.clone(),
                    open: open.len(),
                },
            });
        }
        let Place::Row(key) = place else {
            return None;
        };
        let row = self.board.rows.iter().find(|row| row.key == *key)?;
        let record = row.work.as_ref()?.record.as_ref()?;
        if record.state != WorkState::NeedsHuman || row.pending_creation || row.removal.is_some() {
            return None;
        }
        let note = record.note.clone().unwrap_or_default();
        let recommend = split_note_sections(&note)
            .into_iter()
            .find(|(label, _)| *label == Some("RECOMMEND"))
            .map(|(_, text)| text.trim().to_owned())
            .filter(|text| !text.is_empty());
        Some(Decision {
            id: DecisionId::Ask {
                key: key.clone(),
                claim: StatusClaim {
                    state: record.state.as_str().to_owned(),
                    note: record.note.clone(),
                    verify_after_merge: record.verify_after_merge.clone(),
                    verify_in: record.verify_in,
                },
            },
            kind: DecisionKind::Ask { note, recommend },
        })
    }

    pub(crate) fn selected_place(&self) -> Option<Place> {
        self.selected_row().map(|row| Place::Row(row.key.clone()))
    }

    /// The place whose decision the keys answer: the overlay's, else the
    /// selected row's.
    fn asking_place(&self) -> Option<Place> {
        match &self.interaction {
            Interaction::Decision(open) => Some(open.place.clone()),
            _ => self.selected_place(),
        }
    }

    /// Forget answers whose ask the board no longer shows. An ask has no
    /// identity but its text, and an agent may ask the same again.
    pub(crate) fn drop_settled_asks(&mut self) {
        if !self
            .decisions
            .sent
            .iter()
            .any(|sent| matches!(sent.id, DecisionId::Ask { .. }))
        {
            return;
        }
        let mut sent = std::mem::take(&mut self.decisions.sent);
        sent.retain(|sent| match &sent.id {
            DecisionId::Ask { key, claim } => self.board.rows.iter().any(|row| {
                row.key == *key
                    && row
                        .work
                        .as_ref()
                        .and_then(|work| work.record.as_ref())
                        .is_some_and(|record| {
                            record.state.as_str() == claim.state && record.note == claim.note
                        })
            }),
            DecisionId::Prompt { .. } => true,
        });
        self.decisions.sent = sent;
    }

    pub(crate) fn open_decision(&mut self, place: Place) -> InputResult {
        self.interaction = Interaction::Decision(DecisionPrompt {
            place,
            scroll: 0,
            max_scroll: usize::MAX,
            scrolled: None,
            no_room: false,
        });
        InputResult::Draw
    }

    /// Whether the details pane, as last drawn, has room for the decision
    /// of `place`.
    fn pane_shows(&self, place: &Place) -> bool {
        self.selected_place().as_ref() == Some(place)
            && self.decision_of(place).is_none_or(|decision| {
                let (width, height) = self.decisions.pane;
                crate::render::decision_fits(self, &decision, width, height)
            })
    }

    /// The keys of a decision on the board: digits, and `V` and Esc where
    /// they mean something for it.
    pub(super) fn decision_input(&mut self, key: KeyEvent) -> Option<InputResult> {
        if let Some(digit) = digit(key) {
            return Some(self.answer_digit(digit));
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            return None;
        }
        match key.code {
            KeyCode::Char('V') => {
                let place = self.selected_place()?;
                self.decision_of(&place)?;
                Some(self.open_decision(place))
            }
            KeyCode::Esc => self.take_back().then_some(InputResult::Draw),
            _ => None,
        }
    }

    /// Esc on a decision: drop what is picked but not sent, or let one be
    /// answered again whose answer may not have arrived.
    fn take_back(&mut self) -> bool {
        let Some(decision) = self
            .asking_place()
            .and_then(|place| self.decision_of(&place))
        else {
            return false;
        };
        if self.decisions.draft(&decision.id) != Draft::default() {
            self.decisions.draft = None;
            return true;
        }
        let before = self.decisions.sent.len();
        self.decisions
            .sent
            .retain(|sent| sent.id != decision.id || !sent.uncertain);
        self.decisions.sent.len() != before
    }

    pub(super) fn decision_overlay_input(
        &mut self,
        key: KeyEvent,
        mut open: DecisionPrompt,
        height: usize,
    ) -> InputResult {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let place = open.place.clone();
        match key.code {
            KeyCode::Char('c') if control => return InputResult::Draw,
            KeyCode::Char('j' | 'k') if control => {
                open.scroll = if key.code == KeyCode::Char('j') {
                    open.scroll.saturating_add(3).min(open.max_scroll)
                } else {
                    open.scroll.saturating_sub(3)
                };
                self.interaction = Interaction::Decision(open);
                return InputResult::Draw;
            }
            KeyCode::Char('q' | 'V') if !control => return InputResult::Draw,
            KeyCode::Char(' ') if !control => return self.next_needing(Some(place)),
            KeyCode::Enter => {
                let (key, target) = place.key_and_target();
                return InputResult::Action(UiAction::Session { key, target });
            }
            _ => {}
        }
        let maximum = open.max_scroll;
        let moved = overlay_scroll(key, &mut open.scroll, maximum, height);
        self.interaction = Interaction::Decision(open);
        if let Some(digit) = digit(key) {
            return self.answer_digit(digit);
        }
        if key.code == KeyCode::Esc && !self.take_back() {
            self.interaction = Interaction::None;
            return InputResult::Draw;
        }
        if moved || key.code == KeyCode::Esc {
            InputResult::Draw
        } else {
            InputResult::Unchanged
        }
    }

    fn answer_digit(&mut self, digit: usize) -> InputResult {
        let now = Instant::now();
        let Some(place) = self.asking_place() else {
            return InputResult::Unchanged;
        };
        let Some(decision) = self.decision_of(&place) else {
            return InputResult::Unchanged;
        };
        if self.decisions.sent(&decision.id).is_some() {
            self.decisions.hold(now);
            return InputResult::Unchanged;
        }
        let question = self.decisions.draft(&decision.id).done.len();
        let since = match &self.decisions.drawn {
            Some((id, at, since)) if *id == decision.id && *at == question => Some(*since),
            _ => None,
        };
        let overlay = matches!(self.interaction, Interaction::Decision(_));
        if since.is_none() && !overlay && !self.pane_shows(&place) {
            return self.open_decision(place);
        }
        if matches!(&self.interaction, Interaction::Decision(open) if open.no_room) {
            return self.notify("no room to show it here: enter opens the session");
        }
        let early = since.is_none_or(|since| now.duration_since(since) < SETTLE)
            || self.decisions.held_until.is_some_and(|until| now < until);
        if early {
            self.decisions.hold(now);
            return self.notify("key ignored: this just appeared; press it again to answer");
        }
        self.pick(&place, decision, digit)
    }

    fn pick(&mut self, place: &Place, decision: Decision, digit: usize) -> InputResult {
        let nothing = || format!("{digit} is not one of the choices");
        match &decision.kind {
            DecisionKind::Ask { recommend, .. } => {
                let DecisionId::Ask { key, claim } = &decision.id else {
                    return InputResult::Unchanged;
                };
                match (digit, recommend) {
                    (1, Some(recommend)) => {
                        let action = UiAction::AnswerAsk {
                            key: key.clone(),
                            seen: Seen(claim.clone()),
                            text: format!("Do what you recommend: {recommend}"),
                        };
                        self.send(action, "do what you recommend".into())
                    }
                    (2, Some(_)) | (1, None) => self.write(
                        TextAction::AnswerAsk {
                            key: key.clone(),
                            seen: Seen(claim.clone()),
                        },
                        "Your answer to the agent",
                        "",
                    ),
                    _ => self.notify(nothing()),
                }
            }
            DecisionKind::Prompt { prompt, .. } => {
                if let Some(why) = &prompt.open_only {
                    return self.notify(format!("{why}: Enter opens the session"));
                }
                let (key, target) = place.key_and_target();
                let seen = Seen(prompt.seen());
                if let PromptBody::Questions { .. } = &prompt.body {
                    return self.pick_option(place, &decision.id, prompt, digit);
                }
                let Some((index, choice)) = digit
                    .checked_sub(1)
                    .and_then(|index| Some((index, prompt.choices().get(index)?)))
                else {
                    return self.notify(nothing());
                };
                match choice.does {
                    ChoiceDoes::Send => self.send(
                        UiAction::AnswerPrompt {
                            key,
                            target,
                            seen,
                            answer: PromptAnswer::Choice { index, text: None },
                        },
                        choice.label.clone(),
                    ),
                    ChoiceDoes::Write => self.write(
                        TextAction::AnswerPrompt {
                            key,
                            target,
                            seen,
                            choice: Some(index),
                        },
                        &choice.label,
                        "",
                    ),
                    ChoiceDoes::Open => {
                        self.notify("that one is picked in the session: Enter opens it")
                    }
                }
            }
        }
    }

    fn pick_option(
        &mut self,
        place: &Place,
        id: &DecisionId,
        prompt: &OpenPrompt,
        digit: usize,
    ) -> InputResult {
        let PromptBody::Questions { questions } = &prompt.body else {
            return InputResult::Unchanged;
        };
        let mut draft = self.decisions.draft(id);
        let Some(question) = questions.get(draft.done.len()) else {
            return InputResult::Unchanged;
        };
        let options = question.options.len();
        match digit {
            0 if question.multi => {
                if draft.picked == QuestionAnswer::default() {
                    return self.notify("pick at least one first");
                }
                self.next_question(place, id, prompt, draft)
            }
            _ if digit >= 1 && digit <= options => {
                let index = digit - 1;
                if question.multi {
                    match draft.picked.options.binary_search(&index) {
                        Ok(at) => {
                            draft.picked.options.remove(at);
                        }
                        Err(at) => draft.picked.options.insert(at, index),
                    }
                    self.decisions.draft = Some((id.clone(), draft));
                    return InputResult::Draw;
                }
                draft.picked.options = vec![index];
                self.next_question(place, id, prompt, draft)
            }
            _ if digit == options + 1 => {
                let (key, target) = place.key_and_target();
                let own = draft.picked.own.clone().unwrap_or_default();
                self.write(
                    TextAction::AnswerPrompt {
                        key,
                        target,
                        seen: Seen(prompt.seen()),
                        choice: None,
                    },
                    "Your answer",
                    &own,
                )
            }
            _ => self.notify(format!("{digit} is not one of the choices")),
        }
    }

    /// The question being asked is answered: ask the next, or send them all.
    fn next_question(
        &mut self,
        place: &Place,
        id: &DecisionId,
        prompt: &OpenPrompt,
        mut draft: Draft,
    ) -> InputResult {
        let PromptBody::Questions { questions } = &prompt.body else {
            return InputResult::Unchanged;
        };
        draft.done.push(std::mem::take(&mut draft.picked));
        if draft.done.len() < questions.len() {
            self.decisions.draft = Some((id.clone(), draft));
            return InputResult::Draw;
        }
        let said = questions
            .iter()
            .zip(&draft.done)
            .map(|(question, answer)| picked_words(question, answer))
            .collect::<Vec<_>>()
            .join(" · ");
        let (key, target) = place.key_and_target();
        self.send(
            UiAction::AnswerPrompt {
                key,
                target,
                seen: Seen(prompt.seen()),
                answer: PromptAnswer::Questions(draft.done),
            },
            said,
        )
    }

    /// The one way an answer leaves the board.
    fn send(&mut self, action: UiAction, said: String) -> InputResult {
        if let Some(id) = answered(&action) {
            self.decisions.remember(id, said);
        }
        self.interaction = Interaction::None;
        InputResult::Action(action)
    }

    fn write(&mut self, action: TextAction, label: &str, initial: &str) -> InputResult {
        self.interaction = Interaction::Text(TextPrompt {
            editor: prompt_editor(&action, initial),
            action,
            prompt: label.to_owned(),
            allow_empty: false,
        });
        InputResult::Draw
    }

    /// The person's own words for a decision. One that is no longer open
    /// takes none: the text stays for them to keep or drop.
    pub(super) fn own_words(&mut self, prompt: TextPrompt) -> InputResult {
        let text = prompt.editor.text().trim().to_owned();
        let (place, id) = match &prompt.action {
            TextAction::AnswerPrompt {
                key, target, seen, ..
            } => {
                let place = match key {
                    Some(key) => Place::Row(key.clone()),
                    None => Place::Slot(*target),
                };
                let seen = seen.0.clone();
                (place.clone(), DecisionId::Prompt { place, seen })
            }
            TextAction::AnswerAsk { key, seen } => (
                Place::Row(key.clone()),
                DecisionId::Ask {
                    key: key.clone(),
                    claim: seen.0.clone(),
                },
            ),
            _ => return InputResult::Unchanged,
        };
        let Some(decision) = self
            .decision_of(&place)
            .filter(|decision| decision.id == id)
        else {
            self.interaction = Interaction::Text(prompt);
            return self.notify(
                "not sent: that was answered or withdrawn meanwhile; Esc twice drops this",
            );
        };
        match (&prompt.action, &decision.kind) {
            (TextAction::AnswerAsk { key, seen }, _) => self.send(
                UiAction::AnswerAsk {
                    key: key.clone(),
                    seen: seen.clone(),
                    text: text.clone(),
                },
                text,
            ),
            (
                TextAction::AnswerPrompt {
                    key,
                    target,
                    seen,
                    choice: Some(index),
                },
                _,
            ) => self.send(
                UiAction::AnswerPrompt {
                    key: key.clone(),
                    target: *target,
                    seen: seen.clone(),
                    answer: PromptAnswer::Choice {
                        index: *index,
                        text: Some(text.clone()),
                    },
                },
                text,
            ),
            (_, DecisionKind::Prompt { prompt: asked, .. }) => {
                let mut draft = self.decisions.draft(&id);
                draft.picked.own = Some(text);
                let PromptBody::Questions { questions } = &asked.body else {
                    return InputResult::Unchanged;
                };
                if questions
                    .get(draft.done.len())
                    .is_some_and(|question| question.multi)
                {
                    self.decisions.draft = Some((id, draft));
                    return self.show_decision(place);
                }
                draft.picked.options.clear();
                let result = self.next_question(&place, &id, asked, draft);
                match result {
                    InputResult::Draw => self.show_decision(place),
                    result => result,
                }
            }
            _ => InputResult::Unchanged,
        }
    }

    /// Back to a decision whose textarea closed: the pane shows it, or the
    /// overlay does.
    pub(super) fn show_decision(&mut self, place: Place) -> InputResult {
        if !self.pane_shows(&place) {
            return self.open_decision(place);
        }
        InputResult::Draw
    }

    pub(super) fn closed_answer(&mut self, action: &TextAction) {
        let place = match action {
            TextAction::AnswerPrompt { key: Some(key), .. } | TextAction::AnswerAsk { key, .. } => {
                Place::Row(key.clone())
            }
            TextAction::AnswerPrompt { target, .. } => Place::Slot(*target),
            _ => return,
        };
        if self.decision_of(&place).is_some() {
            self.show_decision(place);
        }
    }

    /// What became of an answer. One the host refused can be given again;
    /// one that may have arrived is not offered until the person says so.
    pub(super) fn decision_reply(&mut self, action: &UiAction, reply: &UiReply) {
        let Some(id) = answered(action) else {
            return;
        };
        if matches!(reply.outcome, Some(crate::ReplyOutcome::Uncertain)) {
            if let Some(sent) = self.decisions.sent.iter_mut().find(|sent| sent.id == id) {
                sent.uncertain = true;
            }
            return;
        }
        if !reply.failed && !reply.stale {
            return;
        }
        self.decisions.sent.retain(|sent| sent.id != id);
        // Words written at length are not lost with the refusal.
        if let UiAction::AnswerAsk { key, seen, text } = action
            && !text.starts_with("Do what you recommend: ")
            && !self.layer_open()
            && self
                .decision_of(&Place::Row(key.clone()))
                .is_some_and(|decision| decision.id == id)
        {
            self.write(
                TextAction::AnswerAsk {
                    key: key.clone(),
                    seen: seen.clone(),
                },
                "Your answer to the agent",
                text,
            );
        }
    }

    /// The places with a prompt open that the list shows, top to bottom with
    /// the cursor stop each is under, then the special sessions. Rows set
    /// aside are not on the board, so theirs are not either.
    fn prompt_places(&self) -> Vec<(Option<usize>, Place)> {
        let open = |key: &str| self.board.prompts.contains_key(key);
        let mut places = Vec::new();
        for position in 0..self.item_count() {
            match self.item(position) {
                Some(VisualItem::Row(row)) => {
                    if let Some(row) = self.board.rows.get(row).filter(|row| open(&row.key)) {
                        places.push((Some(position), Place::Row(row.key.clone())));
                    }
                }
                Some(VisualItem::Section(section)) => {
                    let section = &self.sections()[section];
                    places.extend(
                        section
                            .rows
                            .iter()
                            .filter(|_| section.folded)
                            .filter_map(|&row| self.board.rows.get(row))
                            .filter(|row| open(&row.key))
                            .map(|row| (Some(position), Place::Row(row.key.clone()))),
                    );
                }
                None => {}
            }
        }
        if !self.later_view {
            places.extend(
                [
                    SessionTarget::Manager,
                    SessionTarget::WtSource,
                    SessionTarget::Dotfiles,
                ]
                .into_iter()
                .map(Place::Slot)
                .filter(|place| open(&place.board_key()))
                .map(|place| (None, place)),
            );
        }
        places
    }

    /// Prompts open on the list and in the special sessions.
    pub(crate) fn open_prompt_count(&self) -> usize {
        self.prompt_places()
            .iter()
            .filter_map(|(_, place)| self.board.prompts.get(&place.board_key()))
            .map(Vec::len)
            .sum()
    }

    /// Space: the next prompt not yet answered or passed, then the next row
    /// that needs the person for anything else. `from` is the decision the
    /// overlay showed.
    pub(super) fn next_needing(&mut self, from: Option<Place>) -> InputResult {
        let from = from.or_else(|| self.selected_place());
        if let Some(DecisionId::Prompt { place, seen }) = from
            .as_ref()
            .and_then(|place| self.decision_of(place))
            .map(|decision| decision.id)
        {
            let id = DecisionId::Prompt { place, seen };
            if !self.decisions.passed.contains(&id) {
                self.decisions.passed.push(id);
            }
            if self.decisions.passed.len() > REMEMBERED {
                self.decisions.passed.remove(0);
            }
        }
        let places = self.prompt_places();
        let cursor = self.selected.unwrap_or(0);
        let start = places
            .iter()
            .position(|(_, place)| Some(place) == from.as_ref())
            .map(|at| at + 1)
            .or_else(|| {
                places
                    .iter()
                    .position(|(position, _)| position.is_none_or(|position| position > cursor))
            })
            .unwrap_or(0);
        let next = (0..places.len())
            .map(|step| &places[(start + step) % places.len()])
            .find(|(_, place)| {
                self.decision_of(place).is_some_and(|decision| {
                    self.decisions.sent(&decision.id).is_none()
                        && !self.decisions.passed.contains(&decision.id)
                })
            })
            .cloned();
        if let Some((position, place)) = next {
            if let Some(position) = position {
                self.select(position);
            }
            self.show_decision(place);
            return InputResult::Draw;
        }
        self.greet(cursor);
        let length = self.item_count();
        let next = (1..=length)
            .map(|delta| (cursor + delta) % length)
            .find(|&index| {
                self.rows_under(index).iter().any(|row| {
                    row.needs_attention
                        || (row.back_today && !self.decisions.greeted.contains(&row.key))
                })
            });
        match next {
            Some(index) => {
                self.greet(index);
                self.select(index)
            }
            None => self.notify("nothing needs you"),
        }
    }

    /// The rows a cursor stop stands for: its own, or a folded section's.
    fn rows_under(&self, position: usize) -> Vec<&crate::BoardRow> {
        match self.item(position) {
            Some(VisualItem::Row(row)) => self.board.rows.get(row).into_iter().collect(),
            Some(VisualItem::Section(section)) => {
                let section = &self.sections()[section];
                section
                    .rows
                    .iter()
                    .filter(|_| section.folded)
                    .filter_map(|&row| self.board.rows.get(row))
                    .collect()
            }
            None => Vec::new(),
        }
    }

    /// A row that came back asks for nothing, so Space stops at it once.
    fn greet(&mut self, position: usize) {
        let back: Vec<String> = self
            .rows_under(position)
            .into_iter()
            .filter(|row| row.back_today)
            .map(|row| row.key.clone())
            .collect();
        self.decisions.greeted.retain(|key| {
            self.board
                .rows
                .iter()
                .any(|row| row.back_today && row.key == *key)
        });
        for key in back {
            if !self.decisions.greeted.contains(&key) {
                self.decisions.greeted.push(key);
            }
        }
    }
}

/// An answer in the words of its options.
pub(crate) fn picked_words(
    question: &wt_core::prompt::Question,
    answer: &QuestionAnswer,
) -> String {
    answer
        .options
        .iter()
        .filter_map(|&index| question.options.get(index))
        .map(|option| option.label.as_str())
        .chain(answer.own.as_deref())
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
#[path = "decision_tests.rs"]
mod tests;
