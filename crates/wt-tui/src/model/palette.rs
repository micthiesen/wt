//! Choosing a palette entry. The model opens the entry's prompt itself and
//! sends the commit with what the palette showed; the owning host checks it
//! again. An entry that only lacks a live GitHub read of its branch waits
//! here, in the open palette, where the person sees it and can leave.

use std::time::Duration;

use tokio::time::Instant;

use wt_core::Domain;

use super::{InputResult, Interaction, Model, ToastTone};
use crate::menus::palette::{self, Scope};
use crate::{
    AUTO_MERGE_ACTION_ID, ActionEntry, ActionSeen, ActionState, ActionSurface, Blocker,
    DEV_LOGS_ACTION_ID, OPEN_EDITOR_ACTION_ID, PickerAction, Seen, UiAction,
};

/// How long a chosen entry waits for GitHub to confirm its branch.
const GITHUB_WAIT: Duration = Duration::from_secs(12);

/// What the waiting entry's row reads while it waits.
const WAITING: &str = "waiting for GitHub… Esc cancels";

/// An entry chosen while no live GitHub read covered its row's branch. It
/// runs once the board shows one, for as long as its palette stays open.
#[derive(Debug)]
pub(crate) struct PaletteWait {
    surface: ActionSurface,
    id: String,
    until: Instant,
    /// The input generation of the choice. Any later key that does
    /// something ends the wait, so nothing fires under the person's hands.
    generation: u64,
}

/// What choosing an entry did. `keep_open` leaves the palette up.
pub(super) struct Pick {
    pub result: InputResult,
    pub keep_open: bool,
}

impl Pick {
    fn close(result: InputResult) -> Self {
        Self {
            result,
            keep_open: false,
        }
    }
}

impl Model {
    /// Act on the palette entry `id`: send what needs no prompt, open the
    /// prompt of what does, and say why an unavailable entry cannot run.
    pub(super) fn pick_action(&mut self, surface: &ActionSurface, id: Option<&str>) -> Pick {
        self.palette_wait = None;
        let Some(id) = id else {
            return Pick {
                result: InputResult::Unchanged,
                keep_open: true,
            };
        };
        let board = self.board.clone();
        let Some(scope) = Scope::of(&board, surface) else {
            return Pick::close(self.notify("worktree is no longer on the board"));
        };
        if let (Some(reason), ActionSurface::Slot { target }) =
            (scope.slot_blocked(surface), surface)
        {
            return self.unavailable(
                format!("{} slot unavailable: {reason}", crate::slot_name(*target)),
                Some(None),
            );
        }
        match (surface, id) {
            (ActionSurface::Row { key }, AUTO_MERGE_ACTION_ID) => {
                let pr = scope.row.and_then(|row| row.pr.as_ref());
                if !pr.is_some_and(|pr| pr.number.is_some()) {
                    if scope.display.github_off {
                        return self.github_off("merge when ready");
                    }
                    return self
                        .unavailable("merge when ready: no PR".into(), Some(Some(Domain::Github)));
                }
                // The direction comes from what the palette showed.
                let armed = pr.is_some_and(|pr| pr.auto_merge_armed || pr.merge_queue.is_some());
                return Pick::close(InputResult::Action(UiAction::GithubSetAutoMerge {
                    key: key.clone(),
                    enable: !armed,
                    pin: None,
                }));
            }
            (ActionSurface::Row { key }, DEV_LOGS_ACTION_ID) => {
                return Pick::close(InputResult::Action(UiAction::PrepareDevLogs {
                    key: key.clone(),
                }));
            }
            // `;` lists it beside a row's session ops.
            (ActionSurface::Row { key }, OPEN_EDITOR_ACTION_ID) => {
                return Pick::close(InputResult::Action(UiAction::OpenEditor {
                    key: key.clone(),
                }));
            }
            (ActionSurface::Slot { target }, OPEN_EDITOR_ACTION_ID) => {
                return Pick::close(InputResult::Action(UiAction::OpenSlotEditor {
                    target: *target,
                }));
            }
            _ => {}
        }
        let Some(entry) = scope.display.actions.entry(surface, id) else {
            return self.unavailable("that action is no longer available".into(), Some(None));
        };
        match palette::blocker(entry, surface, scope.facts()) {
            Some(Blocker::PrUnconfirmed) if scope.display.github_off => {
                self.github_off(&entry.name)
            }
            Some(Blocker::PrUnconfirmed) => {
                self.palette_wait = Some(PaletteWait {
                    surface: surface.clone(),
                    id: id.to_owned(),
                    until: Instant::now() + GITHUB_WAIT,
                    generation: self.ui_generation,
                });
                self.reread.domain(Domain::Github, None);
                let branch = scope.row.map_or("its branch", |row| row.branch.as_str());
                self.toast = Some((
                    format!(
                        "{}: waiting for GitHub to confirm {branch}… Esc cancels",
                        entry.name
                    ),
                    ToastTone::Info,
                ));
                Pick {
                    result: InputResult::Draw,
                    keep_open: true,
                }
            }
            Some(blocker) => self.unavailable(
                format!("{}: {}", entry.name, blocker.reason()),
                blocker.lacks(),
            ),
            None => {
                let seen = scope.seen(entry);
                if entry.needs_pr() && scope.row.is_some() && seen.0.pr.is_none() {
                    // Its host would refuse a run for a pull request the
                    // board has not shown.
                    return self.unavailable(
                        format!(
                            "{}: the board does not show its pull request yet",
                            entry.name
                        ),
                        Some(Some(Domain::Github)),
                    );
                }
                Pick::close(self.proceed(surface, entry, None, seen, scope.state))
            }
        }
    }

    /// The value an action asked for was typed or picked.
    pub(super) fn action_arg(
        &mut self,
        surface: &ActionSurface,
        id: &str,
        seen: Option<Seen<ActionSeen>>,
        arg: String,
    ) -> InputResult {
        let board = self.board.clone();
        let Some(scope) = Scope::of(&board, surface) else {
            return self.notify("worktree is no longer on the board");
        };
        let Some(entry) = scope.display.actions.entry(surface, id) else {
            return self.notify("that action is no longer available");
        };
        let seen = seen.unwrap_or_else(|| scope.seen(entry));
        self.proceed(surface, entry, Some(arg), seen, scope.state)
    }

    /// The next step of an available entry: its value prompt, its extra
    /// instructions, or the commit itself.
    fn proceed(
        &mut self,
        surface: &ActionSurface,
        entry: &ActionEntry,
        arg: Option<String>,
        seen: Seen<ActionSeen>,
        state: &ActionState,
    ) -> InputResult {
        if let (Some(label), None) = (&entry.arg_prompt, &arg) {
            let recent = state
                .recent_args
                .get(&entry.id)
                .map_or(&[][..], Vec::as_slice);
            self.show_modal(
                palette::arg_modal(surface, entry, label, recent, seen),
                None,
            );
            return InputResult::Draw;
        }
        if entry.shell || entry.direct {
            return InputResult::Action(UiAction::RunAction {
                surface: surface.clone(),
                id: entry.id.clone(),
                arg,
                extras: String::new(),
                seen: Some(seen),
            });
        }
        self.show_modal(palette::extras_modal(surface, entry, arg, seen), None);
        InputResult::Draw
    }

    /// An entry that needs a pull request was chosen where GitHub reads are
    /// switched off. No read can change that, so none is asked for and
    /// nothing waits.
    fn github_off(&mut self, name: &str) -> Pick {
        self.toast = Some((
            format!("{name}: {}", crate::menus::github::GITHUB_OFF),
            ToastTone::Notice,
        ));
        Pick {
            result: InputResult::Draw,
            keep_open: true,
        }
    }

    /// An entry the palette lists as unavailable was chosen. The sources
    /// are asked again, in case the board is behind what the person knows:
    /// `lacks` is the domain that could lift it (`Some(None)` when that is
    /// not known), `None` when no read can.
    fn unavailable(&mut self, text: String, lacks: Option<Option<Domain>>) -> Pick {
        match lacks {
            Some(Some(domain)) => self.reread.domain(domain, None),
            Some(None) => self.reread.everything(),
            None => {}
        }
        self.toast = Some((text, ToastTone::Notice));
        Pick {
            result: InputResult::Draw,
            keep_open: true,
        }
    }

    /// The palette closed without a choice: nothing waits behind it.
    pub(super) fn palette_closed(&mut self) {
        self.palette_wait = None;
    }

    /// The cursor moved in the open palette. The person is choosing again,
    /// so the earlier choice stops waiting and stops saying that it waits.
    pub(super) fn palette_moved(&mut self) {
        if self.palette_wait.take().is_some() {
            self.rebuild_local_menu();
        }
    }

    pub(super) fn palette_wait_deadline(&self) -> Option<Instant> {
        self.palette_wait.as_ref().map(|wait| wait.until)
    }

    /// Show which entry is waiting. The palette is rebuilt from each board,
    /// so this is applied again after every rebuild.
    pub(super) fn mark_palette_wait(&mut self) {
        let (Some(wait), Interaction::Picker(picker)) = (&self.palette_wait, &mut self.interaction)
        else {
            return;
        };
        if !matches!(&picker.action, PickerAction::Actions { surface, .. } if *surface == wait.surface)
        {
            return;
        }
        if let Some(option) = picker
            .options
            .iter_mut()
            .find(|option| option.value.as_deref() == Some(wait.id.as_str()))
        {
            option.detail = Some(WAITING.into());
        }
    }

    /// Look at a newly presented board for the waiting entry: run it once
    /// GitHub has confirmed its branch, say why it cannot run, or give up
    /// when the wait is over.
    pub(super) fn settle_palette_wait(&mut self, now: Instant) {
        let Some(wait) = &self.palette_wait else {
            return;
        };
        let open = matches!(
            &self.interaction,
            Interaction::Picker(picker)
                if matches!(&picker.action, PickerAction::Actions { surface, .. } if *surface == wait.surface)
        );
        // The rebuild that precedes this already dropped the waiting mark.
        if !open || wait.generation != self.ui_generation {
            self.palette_wait = None;
            return;
        }
        let board = self.board.clone();
        let (surface, id, until) = (wait.surface.clone(), wait.id.clone(), wait.until);
        let found = Scope::of(&board, &surface).and_then(|scope| {
            let entry = scope.display.actions.entry(&surface, &id)?;
            Some((scope, entry))
        });
        let Some((scope, entry)) = found else {
            self.palette_wait = None;
            self.toast = Some((
                "that action is no longer available".into(),
                ToastTone::Notice,
            ));
            return;
        };
        match palette::blocker(entry, &surface, scope.facts()) {
            Some(Blocker::PrUnconfirmed) if now < until => self.mark_palette_wait(),
            Some(blocker) => {
                self.palette_wait = None;
                self.toast = Some((
                    format!("{}: {}", entry.name, blocker.reason()),
                    ToastTone::Notice,
                ));
            }
            // A request already queued behind a reply goes first.
            None if self.follow_up.is_some() => self.mark_palette_wait(),
            None => {
                self.palette_wait = None;
                let seen = scope.seen(entry);
                if entry.needs_pr() && scope.row.is_some() && seen.0.pr.is_none() {
                    self.toast = Some((
                        format!(
                            "{}: the board does not show its pull request yet",
                            entry.name
                        ),
                        ToastTone::Notice,
                    ));
                    return;
                }
                if entry.arg_prompt.is_some() || !(entry.shell || entry.direct) {
                    // Its next step is a prompt. Nothing was typed since the
                    // choice, but a prompt that opened by itself would take
                    // the next key as its text or its commit: the palette
                    // stays, on that entry, and Enter is the person's own.
                    if let Interaction::Picker(picker) = &mut self.interaction
                        && let Some(index) = picker
                            .options
                            .iter()
                            .position(|option| option.value.as_deref() == Some(id.as_str()))
                    {
                        picker.selected = index;
                    }
                    self.toast = Some((
                        format!("{}: GitHub confirmed; Enter continues", entry.name),
                        ToastTone::Info,
                    ));
                    return;
                }
                self.interaction = Interaction::None;
                let menu = self.local_menu.take();
                if let InputResult::Action(action) =
                    self.proceed(&surface, entry, None, seen, scope.state)
                {
                    // A stale answer reopens the palette it came from.
                    self.committed_menu = menu;
                    self.follow_up = Some(action);
                }
            }
        }
    }
}
