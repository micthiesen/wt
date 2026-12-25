//! The input owner's presentation state: the prepared board it shows, the
//! cursor, open prompts, and the user's pending requests.

mod board_search;
mod command_line;
mod commands;
mod decision;
mod input;
mod interaction;
mod later;
mod list_keys;
mod local_menu;
mod notes;
mod palette;
mod pending;
mod reply;
mod section_picker;
mod selection;

#[cfg(test)]
mod interaction_tests;
#[cfg(test)]
mod overlay_tests;
#[cfg(test)]
mod palette_tests;
#[cfg(test)]
mod reorder_tests;
#[cfg(test)]
mod request_tests;
#[cfg(test)]
mod tests;

use std::sync::Arc;

use wt_runtime::SourceState;

use crate::UiAction;

pub(crate) use board_search::BoardSearch;
pub use command_line::OutputPanel;
pub(crate) use command_line::{CommandLine, runs_command};
pub(crate) use commands::line_commands;
pub use decision::DecisionPrompt;
pub(crate) use decision::{
    Decision, DecisionId, DecisionKind, Decisions, Draft, Place, picked_words,
};
pub use interaction::{
    ConfirmPrompt, Interaction, LoadingPrompt, NotesPrompt, PickerPrompt, TextPrompt,
    TimelinePrompt, TitlePrompt, WhatsNewView,
};
pub(crate) use interaction::{digit_rows, overlay_scroll, picker_matches};
pub use list_keys::ListSearch;
pub(crate) use list_keys::{OverlaySearch, overlay_search};
pub use section_picker::{PickerFilter, SectionChoice, section_choices, section_cursor};
pub(crate) use selection::{ListAnchor, VisualItem};
pub(crate) use wt_board::board::INBOX_SECTION;
pub use wt_board::board::{
    AttentionLine, AutomationQueueView, AutomationRecordView, AutomationRunView, AutomationsView,
    Board, BoardRow, BoardSection, BusyView, CheckState, DiffStat, DisplayPolicy, GitPresentation,
    GuideView, HostChoice, LANDED_SECTION, LANDED_TITLE, LATER_PREFIX, LATER_TITLE, LandingKind,
    LiveSlotView, LocalStamp, MergeQueueView, NoteView, OWED_BLOCK_PREFIX, OtherPrView, OwedBlock,
    OwedView, PairConflictView, PerfGroupView, PerfProcessView, PerfTone, PerfView, PrCommentView,
    PrPresentation, PreparedDetailGroup, RemovalView, RemovedHistoryRow, RemovedHistorySnapshot,
    ReviewBotView, ReviewState, RoutineLastView, RoutineView, SectionRollup, SessionMenuEntry,
    SessionView, TerminalSlotView, TitleSource, UsageItem, WatchActionKind, WatchConditionView,
    WatchTruth, WatchView, WorkPresentation, WorkRiskCount, WorkStateCount, owed_block_refusal,
};

/// How a footer toast reads: plain feedback, a notice that the key had
/// nothing to act on (yellow), or a failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToastTone {
    Info,
    Notice,
    Failed,
}

/// A read the model asks of the sources: everything, or only the domains
/// (and, for Git, the checkouts) whose data it lacks. A menu that waits for
/// GitHub then reads GitHub, not the status of every checkout.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum Reread {
    #[default]
    Nothing,
    Everything,
    Domains(
        std::collections::BTreeMap<wt_core::Domain, Option<std::collections::BTreeSet<String>>>,
    ),
}

impl Reread {
    pub(crate) fn everything(&mut self) {
        *self = Self::Everything;
    }

    /// Ask for `domain`: the named rows, or all of it when `rows` is `None`.
    pub(crate) fn domain(&mut self, domain: wt_core::Domain, rows: Option<Vec<String>>) {
        let domains = match self {
            Self::Everything => return,
            Self::Nothing => {
                *self = Self::Domains(Default::default());
                let Self::Domains(domains) = self else { return };
                domains
            }
            Self::Domains(domains) => domains,
        };
        let entry = domains
            .entry(domain)
            .or_insert_with(|| Some(Default::default()));
        match (entry, rows) {
            (Some(known), Some(rows)) => known.extend(rows),
            (entry, _) => *entry = None,
        }
    }

    #[cfg(test)]
    pub(crate) fn asked(&self) -> bool {
        *self != Self::Nothing
    }

    /// Send the read, through the board's source pipeline.
    pub(crate) fn send(self, source: &wt_runtime::SourceHandle<Board>) {
        match self {
            Self::Nothing => {}
            Self::Everything => {
                source.refresh();
            }
            Self::Domains(domains) => {
                for (domain, rows) in domains {
                    source.request_domain(
                        wt_runtime::Request::Refresh,
                        domain,
                        rows.map(|rows| rows.into_iter().collect()),
                    );
                }
            }
        }
    }
}

/// The request currently owning foreground feedback. This tracks transport
/// completion, not optimistic board data (which belongs exclusively to Pending).
pub(crate) struct PendingRequest {
    pub id: u64,
    pub generation: u64,
    pub action: UiAction,
    /// Dropping the request cancels a read or a session entry on its host.
    pub _cancel_on_drop: Option<tokio_util::sync::DropGuard>,
}
/// Everything the terminal shows and the keys act on: the presented board
/// (source board with pending changes applied), cursor, panes and prompts.
pub struct Model {
    /// Requested changes shown over `source_board` until a fetch confirms
    /// them. The only optimistic state in the TUI.
    pub(crate) pending: wt_runtime::Pending<Board, crate::UiMutation>,
    pub(crate) next_op: u64,
    /// Provenance and fetch-start stamps of the local host's domains.
    pub(crate) local_domains: wt_runtime::DomainMap,
    /// The clock of the controller's accept stamps and of `local_domains`.
    pub(crate) controller_clock: crate::ControllerClock,
    /// The controller clock the board last applied a snapshot on: when it
    /// changes, the wt service was replaced (`Pending::rebase_accepted`).
    pub(crate) applied_clock: Option<u64>,
    pub(crate) source_board: Arc<Board>,
    pub(crate) follow_up: Option<UiAction>,
    /// A `follow_up` that found the request queue full, with the input
    /// generation it was queued at. It is sent when room appears only if no
    /// key has acted since: after one, nobody is waiting for it any more.
    pub(crate) follow_up_kept: Option<(u64, UiAction)>,
    /// Until when keys are ignored, and why. A key that normally opens a
    /// menu or prompt answered with a notice instead, or a confirmation
    /// just closed: the person may still be typing for the layer they
    /// believed was on top, and those keys must not act on the board.
    pub(crate) keys_settle: Option<(tokio::time::Instant, input::Settle)>,
    /// The confirmation whose commit is in flight, as it was answered.
    pub(crate) committed_confirm: Option<crate::ConfirmAction>,
    /// A confirmation reopened after a stale refusal still shows what was
    /// refused: the board has not caught up. Until it shows something
    /// newer, or this deadline passes, it takes no commit.
    pub(crate) stale_hold: Option<(crate::ConfirmAction, tokio::time::Instant)>,
    /// The key being dispatched asked for a menu and got a notice.
    pub(crate) menu_refused: bool,
    /// The requests of loading overlays that something else replaced. Each
    /// was cancelled, but its reply may already be on its way and must not
    /// open the content nobody is waiting for.
    pub(crate) abandoned_overlays: std::collections::VecDeque<u64>,
    /// Sections chosen for rows still being created, by creation request.
    pub(crate) creation_moves: std::collections::BTreeMap<u64, pending::CreationMove>,
    /// The request whose board-built menu is open.
    pub(crate) local_menu: Option<UiAction>,
    /// The open board menu's default choice, while the user has not moved.
    pub(crate) local_menu_default: Option<local_menu::OptionIdentity>,
    /// A rebuild removed the option under the picker's cursor, which now
    /// rests on one the user has not chosen. The next key may move or cancel
    /// but not commit.
    pub(crate) picker_choice_lost: bool,
    /// A board menu whose commit was just produced, until it is sent.
    pub(crate) committed_menu: Option<UiAction>,
    /// The board menu behind the request in flight, reopened if it is stale.
    pub(crate) last_menu: Option<(u64, UiAction)>,
    /// Read-only requests sent without foreground feedback.
    pub(crate) background: Vec<UiAction>,
    /// Answers to the controller about operations a reply handed over,
    /// sent by the terminal after each reply.
    pub(crate) events: Vec<crate::UiEvent>,
    /// A palette entry waiting for GitHub to confirm its row's branch.
    pub(crate) palette_wait: Option<palette::PaletteWait>,
    /// What the sources are asked to read again once this input is handled.
    pub(crate) reread: Reread,
    pub board: Arc<Board>,
    pub source_state: SourceState,
    pub selected: Option<usize>,
    pub offset: usize,
    pub details_scroll: u16,
    /// `V`: the details pane shows its long text in full (a section's row
    /// notes, a row's every notification). Per cursor stop: it closes again
    /// whenever the cursor lands somewhere else.
    pub(crate) details_expanded: bool,
    /// Whether `V` would show more in the details pane as last drawn:
    /// something there is cut or capped. The renderer sets it each frame,
    /// so `V` answers for what is on screen.
    pub(crate) details_more: bool,
    pub(crate) decisions: Decisions,
    pub(crate) output: crate::output::OutputState,
    pub(crate) ui_generation: u64,
    /// What the open cleanup menu draws, built with it when `c` opened it.
    /// Its confirmation's targets say which menu it belongs to.
    pub(crate) cleanup_review: Option<crate::cleanup::CleanupReview>,
    pub(crate) pending_request: Option<PendingRequest>,
    /// Requests begun whose final reply has not arrived, oldest first. Only
    /// their replies may speak over the request in flight; a background
    /// read's never does.
    pub(crate) begun: std::collections::VecDeque<u64>,
    /// The actions of the latest requests begun, as many as `begun` keeps:
    /// what a stale refusal refused, for the read it asks.
    pub(crate) begun_actions: std::collections::VecDeque<(u64, UiAction)>,
    /// The failure of an earlier request, said while another was in flight
    /// and kept beside that request's feedback until the user acts again.
    pub(crate) earlier_failure: Option<String>,
    pub help: bool,
    pub(crate) help_scroll: usize,
    /// Furthest useful help scroll for the last drawn frame, published by
    /// the renderer because wrapping and the glyph legend set the length.
    pub(crate) help_max_scroll: usize,
    pub(crate) help_search: ListSearch,
    /// The help entry under the cursor, an index into `render::help_stops`.
    pub(crate) help_cursor: usize,
    /// The cursor moved since the last draw, so the draw scrolls to it;
    /// otherwise a scroll that hid it brings the cursor into view.
    pub(crate) help_follow: bool,
    pub show_perf: bool,
    pub(crate) perf_continuous: bool,
    pub(crate) perf_scroll: usize,
    /// Furthest useful perf scroll for the last drawn frame, published by
    /// the renderer because the prepared sample's layout sets the length.
    pub(crate) perf_max_scroll: usize,
    pub(crate) history: crate::history::HistoryView,
    pub frame_count: u64,
    /// Keys taken so far; see `SelectedRow::input`.
    pub(crate) inputs: u64,
    pub last_frame_micros: u128,
    pub title_prompt: Option<TitlePrompt>,
    /// The open board search (`/`), a query in the footer.
    pub(crate) board_search: Option<board_search::BoardSearch>,
    /// The open command line (`:`), a wt command in the footer.
    pub(crate) command_line: Option<CommandLine>,
    /// Commands run from this board, oldest first. Kept in memory only.
    pub(crate) command_history: Vec<String>,
    pub interaction: Interaction,
    pub(crate) interaction_host: Option<String>,
    /// When the open confirmation starts taking the keys that commit it.
    /// Set for one a reply opened without the user asking for it.
    pub(crate) confirm_settles_at: Option<tokio::time::Instant>,
    /// Each removal review keeps its own checkout witness and host.
    pub(crate) removal_reviews: std::collections::VecDeque<(ConfirmPrompt, Option<String>)>,
    pub yank: Option<usize>,
    pub toast: Option<(String, ToastTone)>,
    pub pending_selection: Option<String>,
    /// The cursor is where wt put it when rows first arrived, and nothing
    /// has chosen a row since. Rows read one by one land in an interim
    /// order, so such a cursor follows the top rather than the row.
    pub(crate) selection_defaulted: bool,
    pub(crate) last_section_target: Option<Option<String>>,
    pub(crate) items: Vec<VisualItem>,
    /// The list shows the rows set aside (`Board::later`) instead of the
    /// board's sections.
    pub(crate) later_view: bool,
    /// Where the cursor was on the board when the later view opened.
    pub(crate) later_return: Option<selection::ItemId>,
    /// Extra close key and periodic refresh request of the open Log overlay.
    pub(crate) log_close_key: Option<char>,
    /// The open log overlay's `/` search; a refresh of that log keeps it.
    pub(crate) log_search: ListSearch,
    pub(crate) log_refresh: Option<UiAction>,
    /// The list viewport was scrolled independently of the cursor (mouse
    /// wheel, or `j`/`k` pressed at an edge). Any cursor move clears it.
    pub list_free_scroll: bool,
    /// Written by each list draw and dropped by any key or wheel event, so
    /// it is only ever used to redraw a board that changed on its own.
    pub(crate) list_anchor: Option<ListAnchor>,
    /// A refreshed board arrived since the last draw: hold the anchor's line.
    pub(crate) list_reanchor: bool,
    /// The cursor just opened a section: bring its rows into view.
    pub(crate) list_reveal: bool,
    /// Lines the list pane had in the last drawn frame; 0 before the first.
    pub(crate) list_height: usize,
    /// The furthest the last drawn list could scroll, unbounded before the
    /// first draw. Wheel events that share a frame clamp to it, so a
    /// reversal at the end still counts.
    pub(crate) list_max_offset: usize,
    /// Mouse drag selection, in screen cells, while a button is held.
    pub(crate) mouse_selection: Option<crate::mouse::Selection>,
    /// Screen cells the last frame showed as links. Written by the driver
    /// after each draw, because a link escape inside a buffer cell would
    /// count as display width.
    pub(crate) hyperlinks: Vec<crate::render::Hyperlink>,
    /// The link a left button press landed on; a release on the same link
    /// opens it, a drag forgets it.
    pub(crate) link_press: Option<String>,
    /// The cell the mouse pointer was last reported over.
    pub(crate) pointer: Option<(u16, u16)>,
    pub(crate) refresh_wave: crate::refresh_wave::RefreshWave,
}

/// What a key press asks the terminal loop to do.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum InputResult {
    Unchanged,
    Draw,
    Refresh,
    Quit,
    Action(UiAction),
}

impl Default for Model {
    fn default() -> Self {
        Self {
            board: Arc::new(Board::default()),
            source_board: Arc::new(Board::default()),
            pending: Default::default(),
            next_op: 0,
            local_domains: Default::default(),
            controller_clock: Default::default(),
            applied_clock: None,
            follow_up: None,
            follow_up_kept: None,
            abandoned_overlays: Default::default(),
            keys_settle: None,
            committed_confirm: None,
            stale_hold: None,
            menu_refused: false,
            creation_moves: Default::default(),
            local_menu: None,
            local_menu_default: None,
            picker_choice_lost: false,
            committed_menu: None,
            last_menu: None,
            background: Vec::new(),
            events: Vec::new(),
            palette_wait: None,
            reread: Reread::default(),
            source_state: SourceState::Empty,
            selected: None,
            offset: 0,
            details_scroll: 0,
            details_expanded: false,
            details_more: false,
            decisions: Default::default(),
            output: Default::default(),
            ui_generation: 0,
            cleanup_review: None,
            pending_request: None,
            begun: Default::default(),
            begun_actions: Default::default(),
            earlier_failure: None,
            help: false,
            help_scroll: 0,
            help_max_scroll: 0,
            help_search: ListSearch::default(),
            help_cursor: 0,
            help_follow: false,
            show_perf: false,
            perf_continuous: false,
            perf_scroll: 0,
            perf_max_scroll: 0,
            history: Default::default(),
            frame_count: 0,
            inputs: 0,
            last_frame_micros: 0,
            title_prompt: None,
            board_search: None,
            command_line: None,
            command_history: Vec::new(),
            interaction: Interaction::None,
            interaction_host: None,
            confirm_settles_at: None,
            removal_reviews: Default::default(),
            yank: None,
            toast: None,
            pending_selection: None,
            // Nothing has chosen a row yet. A board that arrives in steps
            // (sections from saved state before any checkout is listed) puts
            // the cursor on a header the user never chose; it must still
            // follow the top once rows arrive.
            selection_defaulted: true,
            last_section_target: None,
            items: Vec::new(),
            later_view: false,
            later_return: None,
            log_close_key: None,
            log_search: ListSearch::default(),
            log_refresh: None,
            list_free_scroll: false,
            list_anchor: None,
            list_reanchor: false,
            list_reveal: false,
            list_height: 0,
            list_max_offset: usize::MAX,
            mouse_selection: None,
            hyperlinks: Vec::new(),
            link_press: None,
            pointer: None,
            refresh_wave: Default::default(),
        }
    }
}

impl Model {
    /// The primary harness to display (a just-cycled one is projected by its
    /// pending change); an unset board means the default, Claude.
    pub(crate) fn primary_harness(&self) -> &str {
        match self.board.display.primary_harness.as_str() {
            "" => "Claude",
            primary => primary,
        }
    }
}
