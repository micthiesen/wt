use std::cell::Cell;
use std::collections::VecDeque;
use std::marker::PhantomData;
use std::sync::Once;

use crate::model::ToastTone;
use std::io::{self, IsTerminal};
use std::time::{Duration, Instant};
use std::{future::Future, pin::Pin};

use crossterm::{
    cursor::{Hide, Show},
    event::{
        DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        Event, EventStream, KeyEventKind, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags,
        PushKeyboardEnhancementFlags,
    },
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use futures_util::StreamExt;
use ratatui::{Terminal, backend::CrosstermBackend};
use tokio_util::sync::CancellationToken;
use wt_runtime::SourceHandle;

use crate::{Board, Model, UiActions, model::InputResult, render::render};

/// Room for a whole frame's escape sequences; a full repaint of a large
/// terminal is a few tens of kilobytes.
const FRAME_BUFFER_BYTES: usize = 64 * 1024;

/// Terminal modes the UI thread has entered. They live in a thread-local,
/// not in the guard, so the panic hook can leave them before the panic
/// message prints: a message written to the alternate screen in raw mode is
/// lost when the screen is restored.
#[derive(Clone, Copy)]
struct Modes {
    active: bool,
    keyboard_supported: bool,
    keyboard_enhanced: bool,
    /// The terminal shows the pointing hand (OSC 22) over a link.
    pointing: bool,
}

thread_local! {
    static MODES: Cell<Modes> = const {
        Cell::new(Modes {
            active: false,
            keyboard_supported: false,
            keyboard_enhanced: false,
            pointing: false,
        })
    };
}

fn update_modes(change: impl FnOnce(&mut Modes)) {
    MODES.with(|cell| {
        let mut modes = cell.get();
        change(&mut modes);
        cell.set(modes);
    });
}

/// Leave every mode this thread entered. A no-op when nothing is active, so
/// the panic hook and the guard's drop never restore twice (a second
/// `LeaveAlternateScreen` would move the cursor back over the panic message).
fn restore_terminal() {
    let modes = MODES.get();
    if !modes.active {
        return;
    }
    let _ = disable_raw_mode();
    if modes.keyboard_enhanced {
        let _ = execute!(io::stdout(), PopKeyboardEnhancementFlags);
    }
    let _ = set_pointer(&mut io::stdout(), false);
    let _ = execute!(
        io::stdout(),
        DisableBracketedPaste,
        DisableMouseCapture,
        Show,
        LeaveAlternateScreen
    );
    update_modes(|modes| {
        modes.active = false;
        modes.keyboard_enhanced = false;
    });
}

/// Restore the terminal before the previous hook prints a panic raised on the
/// UI thread. Other threads' panics leave the live screen alone: Tokio
/// catches worker panics and the TUI keeps running.
fn install_panic_hook() {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore_terminal();
            previous(info);
        }));
    });
}

/// Owns the UI thread's terminal modes. It is `!Send`: the modes it restores
/// belong to the thread that entered them.
struct TerminalGuard {
    _thread: PhantomData<*const ()>,
}

impl TerminalGuard {
    fn enter() -> io::Result<Self> {
        install_panic_hook();
        enable_raw_mode()?;
        if let Err(error) = execute!(
            io::stdout(),
            EnterAlternateScreen,
            EnableBracketedPaste,
            EnableMouseCapture,
            Hide
        ) {
            let _ = disable_raw_mode();
            return Err(error);
        }
        MODES.set(Modes {
            active: true,
            keyboard_supported: false,
            keyboard_enhanced: false,
            pointing: false,
        });
        Ok(Self {
            _thread: PhantomData,
        })
    }

    fn enable_keyboard_enhancements(&mut self, supported: bool) -> io::Result<()> {
        update_modes(|modes| modes.keyboard_supported = supported);
        if supported && !MODES.get().keyboard_enhanced {
            execute!(
                io::stdout(),
                PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
            )?;
            update_modes(|modes| modes.keyboard_enhanced = true);
        }
        Ok(())
    }

    fn suspend(&mut self) -> io::Result<()> {
        if !MODES.get().active {
            return Ok(());
        }
        disable_raw_mode()?;
        if MODES.get().keyboard_enhanced {
            execute!(io::stdout(), PopKeyboardEnhancementFlags)?;
            update_modes(|modes| modes.keyboard_enhanced = false);
        }
        set_pointer(&mut io::stdout(), false)?;
        if let Err(error) = execute!(
            io::stdout(),
            DisableBracketedPaste,
            DisableMouseCapture,
            Show,
            LeaveAlternateScreen
        ) {
            let _ = enable_raw_mode();
            let _ = execute!(
                io::stdout(),
                EnterAlternateScreen,
                EnableBracketedPaste,
                EnableMouseCapture,
                Hide
            );
            let _ = self.enable_keyboard_enhancements(MODES.get().keyboard_supported);
            return Err(error);
        }
        update_modes(|modes| modes.active = false);
        Ok(())
    }

    fn resume(&mut self) -> io::Result<()> {
        if MODES.get().active {
            return Ok(());
        }
        enable_raw_mode()?;
        if let Err(error) = execute!(
            io::stdout(),
            EnterAlternateScreen,
            EnableBracketedPaste,
            EnableMouseCapture,
            Hide
        ) {
            let _ = disable_raw_mode();
            return Err(error);
        }
        update_modes(|modes| modes.active = true);
        if let Err(error) = self.enable_keyboard_enhancements(MODES.get().keyboard_supported) {
            restore_terminal();
            return Err(error);
        }
        Ok(())
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore_terminal();
    }
}

/// Run on the runtime's calling thread. Background sources execute on runtime
/// workers. No timer drives rendering and no source is fetched from this loop.
pub async fn run(
    source: SourceHandle<Board>,
    actions: UiActions,
    cancel: CancellationToken,
    runner: &dyn SessionRunner,
) -> io::Result<()> {
    run_inner(
        source,
        actions,
        cancel,
        runner,
        None,
        BoardOptions::default(),
    )
    .await
}

/// What a board is started with beside its board and actions.
#[derive(Default)]
pub struct BoardOptions {
    /// How this board becomes another build; `None` when it never does (a
    /// development binary, an in-process board).
    pub relaunch: Option<Relaunch>,
    /// The row to select once it is among the visible rows: the row a
    /// board that relaunched itself had selected.
    pub select: Option<String>,
}

/// How a board becomes the build `wt` starts now after `wt update`.
pub struct Relaunch {
    /// Fires once this board should become that build.
    pub wanted: CancellationToken,
    /// Replace this process with that build, which selects `row` once it
    /// is visible. Called with the terminal restored; returns only with
    /// why it could not.
    pub exec: RelaunchExec,
}

/// Execs the new build with the row to select; returns only on failure.
pub type RelaunchExec = Box<dyn Fn(Option<&str>) -> io::Error>;

/// Whether a board that should become another build does so now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RelaunchGate {
    Now,
    /// Once the layer or session holding the terminal is gone: replacing
    /// the process would drop what the person is typing or running.
    Later,
    Not,
}

pub(crate) fn relaunch_gate(wanted: bool, layer_open: bool, session_held: bool) -> RelaunchGate {
    match (wanted, layer_open || session_held) {
        (false, _) => RelaunchGate::Not,
        (true, true) => RelaunchGate::Later,
        (true, false) => RelaunchGate::Now,
    }
}

/// Runs a session's command on this terminal while the board is suspended.
/// The composition supplies it, so this crate starts no process itself.
pub trait SessionRunner {
    /// Run `command` with the terminal's stdin and stdout until it exits.
    /// `Err` says why it could not start. Dropping the future must stop the
    /// command: the terminal drops it only when it is itself stopping.
    fn run(
        &self,
        command: crate::HandoffCommand,
    ) -> Pin<Box<dyn Future<Output = Result<crate::HandoffExit, String>>>>;
}

/// Run the TUI and query OSC 10/11 colors while wt owns the raw terminal.
/// Any ordinary key events received during the bounded query are replayed
/// before the event stream begins consuming new input.
pub async fn run_with_palette_probe<'a, F, Fut>(
    source: SourceHandle<Board>,
    actions: UiActions,
    cancel: CancellationToken,
    runner: &dyn SessionRunner,
    options: BoardOptions,
    on_palette: F,
) -> io::Result<()>
where
    F: FnOnce(Option<(String, String)>) -> Fut + 'a,
    Fut: Future<Output = ()> + 'a,
{
    let callback: PaletteCallback<'a> = Box::new(move |colors| Box::pin(on_palette(colors)));
    run_inner(source, actions, cancel, runner, Some(callback), options).await
}

type PaletteCallback<'a> =
    Box<dyn FnOnce(Option<(String, String)>) -> Pin<Box<dyn Future<Output = ()> + 'a>> + 'a>;

/// What the loop does after one input event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Batch {
    /// Take the next event that has already arrived, if any.
    More,
    /// Draw before any later input is applied.
    Frame,
    Quit,
}

/// Apply `first` and then every input event that has already arrived, so
/// the frame that follows shows where the last of them left the model. A
/// frame per event would let input queue behind drawing whenever a frame
/// costs more than the gap between events (a held key, a wheel flick, a
/// loaded machine), and the cursor would trail the keyboard. Never waits
/// for an event. Returns how the batch ended and how many events it applied.
///
/// So a handler may run several times between frames: a position the last
/// frame computed can be out of date by the time it is read.
async fn apply_waiting_input<S>(
    first: Event,
    replay: &mut VecDeque<Event>,
    events: &mut S,
    mut apply: impl FnMut(Event) -> io::Result<Batch>,
) -> io::Result<(Batch, usize)>
where
    S: futures_util::Stream<Item = io::Result<Event>> + Unpin,
{
    let mut event = first;
    let mut applied = 0;
    loop {
        applied += 1;
        let batch = apply(event)?;
        if batch != Batch::More {
            return Ok((batch, applied));
        }
        let next = match replay.pop_front() {
            Some(event) => Some(Ok(event)),
            // Polled with this task's own waker, never a throwaway one:
            // crossterm keeps the waker of the first poll that found
            // nothing and ignores later ones until an event arrives.
            None => tokio::select! {
                biased;
                next = events.next() => next,
                () = std::future::ready(()) => None,
            },
        };
        match next {
            Some(next) => event = next?,
            None => return Ok((Batch::More, applied)),
        }
    }
}

/// The terminal's events without the late replies to the startup query.
/// `stream` is `None` while something else reads the terminal.
struct TerminalInput {
    stream: Option<EventStream>,
    late: crate::terminal_probe::LateReplies,
    ready: VecDeque<Event>,
}

impl futures_util::Stream for TerminalInput {
    type Item = io::Result<Event>;

    fn poll_next(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        loop {
            let this = &mut *self;
            if let Some(event) = this.ready.pop_front() {
                return std::task::Poll::Ready(Some(Ok(event)));
            }
            let Some(stream) = this.stream.as_mut() else {
                return std::task::Poll::Pending;
            };
            match stream.poll_next_unpin(cx) {
                std::task::Poll::Ready(Some(Ok(event))) => this.late.feed(event, &mut this.ready),
                other => return other,
            }
        }
    }
}

async fn run_inner<'a>(
    source: SourceHandle<Board>,
    mut actions: UiActions,
    cancel: CancellationToken,
    runner: &dyn SessionRunner,
    on_palette: Option<PaletteCallback<'a>>,
    options: BoardOptions,
) -> io::Result<()> {
    if !io::stdout().is_terminal() || !io::stdin().is_terminal() {
        return Err(io::Error::other(
            "the TUI requires a terminal; use wt --help to list commands",
        ));
    }
    let mut guard = TerminalGuard::enter()?;
    // One write per frame: stdout's own buffer would hand the terminal a
    // frame in 1 KiB pieces, each a chance to block on a busy terminal.
    let mut terminal = Terminal::new(CrosstermBackend::new(io::BufWriter::with_capacity(
        FRAME_BUFFER_BYTES,
        io::stdout(),
    )))?;
    let mut pending_events = VecDeque::new();
    let mut late = crate::terminal_probe::LateReplies::default();
    if let Some(on_palette) = on_palette {
        match crate::terminal_probe::query().await {
            Ok(probe) => {
                guard.enable_keyboard_enhancements(probe.keyboard_supported)?;
                on_palette(probe.palette).await;
                pending_events.extend(probe.events);
                late = probe.late;
            }
            Err(error) => {
                tracing::debug!(%error, "terminal color probe failed");
                on_palette(None).await;
            }
        }
    }
    let mut events = TerminalInput {
        stream: Some(EventStream::new()),
        late,
        ready: VecDeque::new(),
    };
    let mut snapshots = source.subscribe();
    let mut model = Model {
        controller_clock: actions.clock.clone(),
        pending_selection: options.select,
        ..Model::default()
    };
    model.apply(snapshots.borrow_and_update().clone());
    let relaunch = options.relaunch;
    let mut relaunch_wanted = false;
    let mut relaunch_spent = false;
    let mut dirty = true;
    let mut input_at = None;
    let mut latencies = Vec::with_capacity(1024);
    let mut coalesced = 0;
    let mut metric_at = Instant::now();
    let mut controller_open = true;
    let mut toast_until = None;
    let mut log_refresh = LogRefresh::default();
    let outbox = Outbox {
        requests: &actions.requests,
        background: &actions.background,
        views: &actions.views,
        events: &actions.events,
    };
    let mut wave_at: Option<tokio::time::Instant> = None;
    let mut screen: Option<ratatui::buffer::Buffer> = None;
    source.refresh();
    loop {
        // A Log overlay replaced by another interaction leaves nothing to
        // refresh; stop waking for it and forget its close key.
        if !matches!(model.interaction, crate::Interaction::Log { .. }) {
            model.log_refresh = None;
            model.log_close_key = None;
        }
        log_refresh.follow(&model, tokio::time::Instant::now());
        // This loop does not run while a session holds the terminal
        // (`hand_off` awaits it), so none is held here.
        let layer_open = model.layer_open() || model.mouse_selection.is_some();
        if let Some(relaunch) = &relaunch
            && relaunch_gate(relaunch_wanted, layer_open, false) == RelaunchGate::Now
        {
            relaunch_wanted = false;
            relaunch_spent = true;
            let row = model.selected_row().map(|row| row.key.clone());
            tracing::info!(row = ?row, "relaunching the board on the build wt starts now");
            guard.suspend()?;
            events.stream = None;
            let error = (relaunch.exec)(row.as_deref());
            tracing::warn!(%error, "the board could not relaunch on the new build");
            guard.resume()?;
            terminal.resize(terminal.size()?.into())?;
            events.stream = Some(EventStream::new());
            model.toast = Some((
                format!("wt was updated; quit and start wt again to use the new build ({error})"),
                ToastTone::Failed,
            ));
            toast_until = Some(tokio::time::Instant::now() + Duration::from_secs(10));
            dirty = true;
        }
        if dirty {
            let start = Instant::now();
            let mut copied = None;
            let drawn = terminal.draw(|frame| {
                render(frame, &mut model);
                // Drag selection: highlight while the button is held; on
                // release, copy the rendered text and clear the highlight.
                if let Some(selection) = model.mouse_selection {
                    if selection.finished {
                        copied = Some(crate::mouse::extract(frame.buffer_mut(), &selection));
                        model.mouse_selection = None;
                    } else {
                        crate::mouse::highlight(frame.buffer_mut(), &selection);
                    }
                }
            })?;
            screen = Some(drawn.buffer.clone());
            if let Some(buffer) = &screen {
                write_hyperlinks(terminal.backend_mut(), buffer, &model.hyperlinks)?;
            }
            // Links move under a resting pointer when the pane scrolls or a
            // layer opens over them.
            set_pointer(terminal.backend_mut(), crate::mouse::over_link(&model))?;
            if let Some(text) = copied.filter(|text| !text.trim().is_empty()) {
                let chars = text.chars().count();
                let lines = text.lines().count();
                let label = if lines > 1 {
                    format!("{chars} chars ({lines} lines)")
                } else {
                    format!("{chars} chars")
                };
                let action = crate::UiAction::Copy { value: text, label };
                if outbox
                    .requests
                    .try_send(crate::UiRequest {
                        id: 0,
                        cancellation: None,
                        generation: model.ui_generation,
                        action,
                    })
                    .is_err()
                {
                    model.toast = Some((
                        "actions are busy; selection not copied".into(),
                        ToastTone::Failed,
                    ));
                    toast_until = Some(tokio::time::Instant::now() + Duration::from_secs(4));
                    screen = Some(
                        terminal
                            .draw(|frame| render(frame, &mut model))?
                            .buffer
                            .clone(),
                    );
                }
            }
            model.last_frame_micros = start.elapsed().as_micros();
            model.frame_count += 1;
            publish_selected(outbox, &model);
            if let Some(at) = input_at.take() {
                let elapsed: Duration = Instant::now().duration_since(at);
                latencies.push(elapsed.as_secs_f64() * 1000.0);
                if latencies.len() >= 1024 || metric_at.elapsed() >= Duration::from_secs(60) {
                    log_latencies(&mut latencies, &mut coalesced);
                    metric_at = Instant::now();
                }
            }
            dirty = false;
        }
        let wave_count = crate::render::refreshing_count(&model);
        let wave_visible = crate::render::wave_visible(&model)
            && screen
                .as_ref()
                .is_some_and(|screen| screen.area.width >= 20 && screen.area.height >= 5);
        if wave_visible && model.refresh_wave.active(wave_count) {
            wave_at
                .get_or_insert_with(|| tokio::time::Instant::now() + crate::refresh_wave::PERIOD);
        } else {
            wave_at = None;
        }
        let pending_deadline = model.next_deadline();
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            () = async {
                match &relaunch {
                    Some(relaunch) => relaunch.wanted.cancelled().await,
                    None => std::future::pending().await,
                }
            }, if !relaunch_wanted && !relaunch_spent => {
                relaunch_wanted = true;
            }
            event = async {
                if let Some(event) = pending_events.pop_front() {
                    Some(Ok(event))
                } else {
                    events.next().await
                }
            } => {
                let Some(event) = event else { break; };
                let mut apply = |event: Event| -> io::Result<Batch> {
                    match event {
                        Event::Key(key) if key.kind != KeyEventKind::Release => {
                            let received = Instant::now();
                            let toast_before = model.toast.clone();
                            let result = model.input(key, terminal.size()?.height.saturating_sub(4) as usize);
                            send_background(&mut model, outbox);
                            // A palette entry the board cannot offer yet asks
                            // the sources to read again.
                            std::mem::take(&mut model.reread).send(&source);
                            if model.toast.is_some() && model.toast != toast_before {
                                // Input-side feedback ("nothing needs you") expires
                                // like any other toast.
                                toast_until = Some(tokio::time::Instant::now() + Duration::from_secs(2));
                            }
                            match result {
                                InputResult::Quit => return Ok(Batch::Quit),
                                InputResult::Refresh => {
                                    source.refresh();
                                    model.toast = Some(("refreshing…".into(), ToastTone::Info));
                                    toast_until = Some(tokio::time::Instant::now() + Duration::from_secs(2));
                                    dirty = true;
                                    input_at.get_or_insert(received);
                                    return Ok(Batch::Frame);
                                }
                                InputResult::Draw => { dirty = true; input_at.get_or_insert(received); }
                                InputResult::Unchanged => {}
                                // A view opening or closing is state the
                                // controller follows, not a request to wait on.
                                InputResult::Action(action) if publish_view(outbox, &action) => {
                                    model.request_not_sent();
                                    dirty = true;
                                    input_at.get_or_insert(received);
                                    return Ok(Batch::Frame);
                                }
                                InputResult::Action(action) => {
                                    send_action(&mut model, outbox, action);
                                    dirty = true;
                                    toast_until = Some(tokio::time::Instant::now() + Duration::from_secs(4));
                                    input_at.get_or_insert(received);
                                    return Ok(Batch::Frame);
                                }
                            }
                        }
                        Event::Resize(_, _) => dirty = true,
                        Event::Mouse(mouse) => {
                            let area = terminal.size()?.into();
                            dirty |= crate::mouse::select(&mut model, mouse, area);
                            dirty |= crate::mouse::scroll(&mut model, mouse, area);
                            // A click can open a menu that queued a background read.
                            send_background(&mut model, outbox);
                            let opened = crate::mouse::click(&mut model, mouse);
                            set_pointer(terminal.backend_mut(), crate::mouse::over_link(&model))?;
                            if let Some(action) = opened {
                                send_action(&mut model, outbox, action);
                                dirty = true;
                                toast_until = Some(tokio::time::Instant::now() + Duration::from_secs(4));
                                input_at.get_or_insert(Instant::now());
                                return Ok(Batch::Frame);
                            }
                            // A released drag copies what the next frame
                            // draws under it, so nothing later may change it.
                            if model.mouse_selection.is_some_and(|selection| selection.finished) {
                                return Ok(Batch::Frame);
                            }
                        }
                        Event::Paste(text) => dirty |= model.paste(&text),
                        _ => {}
                    }
                    Ok(Batch::More)
                };
                let (batch, applied) =
                    apply_waiting_input(event?, &mut pending_events, &mut events, &mut apply).await?;
                coalesced += applied - 1;
                if batch == Batch::Quit {
                    break;
                }
            }
            reply = actions.replies.recv(), if controller_open => {
                if let Some(reply) = reply {
                    let handoff = apply_reply(&mut model, reply, outbox, &source, &mut log_refresh);
                    toast_until = Some(tokio::time::Instant::now() + Duration::from_secs(4));
                    dirty = true;
                    if let Some(ticket) = handoff {
                        // A session holds the terminal: no row is shown, so
                        // none is reread on its behalf. The next frame after
                        // the return publishes the selection again.
                        outbox.views.send_if_modified(|views| views.selected.take().is_some());
                        events.stream = None;
                        let suspended = hand_off(
                            ticket,
                            &mut guard,
                            &cancel,
                            &mut actions.replies,
                            outbox.events,
                            runner,
                            |reply| apply_reply(&mut model, reply, outbox, &source, &mut log_refresh),
                        )
                        .await?;
                        model.restart_confirm_settle();
                        // The board kept changing while the session held the
                        // terminal. The first frame back shows it as it is
                        // now, not as it was when the session began.
                        if snapshots.has_changed().unwrap_or(false) {
                            model.apply(snapshots.borrow_and_update().clone());
                            send_background(&mut model, outbox);
                            send_follow_up(&mut model, outbox);
                        }
                        match suspended {
                            HandoffResult::Resumed(Ok(())) => {
                                // Fullscreen resize clears both render buffers
                                // without querying the terminal cursor. `clear`
                                // would synchronously read input after handoff.
                                terminal.resize(terminal.size()?.into())?;
                                pending_events.extend(crate::terminal_probe::replies_left_by_a_session().await);
                                events.stream = Some(EventStream::new());
                                dirty = true;
                            }
                            HandoffResult::Resumed(Err(message)) => {
                                terminal.resize(terminal.size()?.into())?;
                                pending_events.extend(crate::terminal_probe::replies_left_by_a_session().await);
                                events.stream = Some(EventStream::new());
                                model.toast = Some((message, ToastTone::Failed));
                                dirty = true;
                            }
                            HandoffResult::Cancelled => {
                                break;
                            }
                        }
                    }
                } else {
                    controller_open = false;
                    // Nothing will fill an overlay that is still loading.
                    model.close_loading();
                    model.pending_request = None;
                    model.toast = Some(("action worker stopped; restart wt".into(), ToastTone::Failed));
                    dirty = true;
                }
            }
            _ = async {
                if let Some(deadline) = toast_until { tokio::time::sleep_until(deadline).await; }
                else { std::future::pending::<()>().await; }
            } => {
                model.expire_toast();
                toast_until = None;
                dirty = true;
            }
            // A live Log overlay (`a l` dev logs) re-requests its lines about
            // once a second while it stays open. Its generation is the
            // current one, so any key pressed meanwhile drops the reply.
            _ = async {
                match log_refresh.due {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending::<()>().await,
                }
            } => log_refresh.send(&mut model, outbox),
            // A pending change reached its deadline: stop showing it, and say
            // so when the confirmed data still disagrees.
            _ = async {
                match pending_deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                let before = model.toast.clone();
                model.tick(tokio::time::Instant::now());
                send_background(&mut model, outbox);
                if model.toast != before {
                    toast_until = Some(tokio::time::Instant::now() + Duration::from_secs(4));
                }
                dirty = true;
            }
            changed = snapshots.changed() => {
                if changed.is_err() { break; }
                let before = model.toast.clone();
                model.apply(snapshots.borrow_and_update().clone());
                send_background(&mut model, outbox);
                send_follow_up(&mut model, outbox);
                if model.toast != before {
                    toast_until = Some(tokio::time::Instant::now() + Duration::from_secs(4));
                }
                dirty = true;
            }
            // No timer at rest. Motion reuses the last complete screen and
            // only rebuilds its one-row header; sources and pane models are
            // untouched. Scheduling from now skips missed frames after a busy
            // input burst or terminal handoff rather than catching up.
            _ = async {
                match wave_at {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                wave_at = None;
                model.refresh_wave.tick(wave_count);
                if let Some(retained) = &screen {
                    let mut resized = false;
                    let drawn = terminal.draw(|frame| {
                        if frame.area() == retained.area {
                            frame.buffer_mut().clone_from(retained);
                            crate::render::refresh_header(frame, &model);
                        } else {
                            // A resize can precede its input event.
                            resized = true;
                            render(frame, &mut model);
                        }
                    })?;
                    if resized {
                        screen = Some(drawn.buffer.clone());
                    }
                    if let Some(buffer) = &screen {
                        write_hyperlinks(terminal.backend_mut(), buffer, &model.hyperlinks)?;
                    }
                    model.frame_count += 1;
                }
            }
        }
    }
    log_latencies(&mut latencies, &mut coalesced);
    tracing::info!(frames = model.frame_count, "terminal stopped");
    Ok(())
}

/// OSC 22 pointer shapes: the pointing hand over a link, else the
/// terminal's own. A terminal without OSC 22 ignores both.
const POINTER_LINK: &[u8] = b"\x1b]22;pointer\x1b\\";
const POINTER_DEFAULT: &[u8] = b"\x1b]22;default\x1b\\";

/// Show the pointing hand while the pointer rests on a link, writing only
/// when that changes, so motion over plain text sends nothing.
fn set_pointer(out: &mut impl io::Write, pointing: bool) -> io::Result<()> {
    if MODES.get().pointing == pointing {
        return Ok(());
    }
    out.write_all(if pointing {
        POINTER_LINK
    } else {
        POINTER_DEFAULT
    })?;
    out.flush()?;
    update_modes(|modes| modes.pointing = pointing);
    Ok(())
}

/// Rewrite each linked cell wrapped in an OSC 8 hyperlink, with the cell's
/// own colors and modifiers. ratatui cannot carry the escape in a cell (it
/// would count as display width), so this runs after every draw, inside a
/// saved cursor and attribute state.
fn write_hyperlinks(
    backend: &mut impl io::Write,
    buffer: &ratatui::buffer::Buffer,
    links: &[crate::render::Hyperlink],
) -> io::Result<()> {
    use crossterm::{
        cursor::{MoveTo, RestorePosition, SavePosition},
        queue,
        style::{Attribute, Print, SetAttribute, SetBackgroundColor, SetForegroundColor},
    };
    use ratatui::{backend::IntoCrossterm, style::Modifier};
    if links.is_empty() {
        return Ok(());
    }
    queue!(backend, SavePosition)?;
    for link in links {
        if link.url.chars().any(char::is_control) {
            continue;
        }
        let area = link.area.intersection(buffer.area);
        for x in area.left()..area.right() {
            let cell = &buffer[(x, area.y)];
            queue!(
                backend,
                MoveTo(x, area.y),
                SetAttribute(Attribute::Reset),
                SetForegroundColor(cell.fg.into_crossterm()),
                SetBackgroundColor(cell.bg.into_crossterm()),
            )?;
            if cell.modifier.contains(Modifier::UNDERLINED) {
                queue!(backend, SetAttribute(Attribute::Underlined))?;
            }
            for (modifier, attribute) in [
                (Modifier::BOLD, Attribute::Bold),
                (Modifier::DIM, Attribute::Dim),
                (Modifier::ITALIC, Attribute::Italic),
                // A drag selection over a link stays highlighted.
                (Modifier::REVERSED, Attribute::Reverse),
            ] {
                if cell.modifier.contains(modifier) {
                    queue!(backend, SetAttribute(attribute))?;
                }
            }
            queue!(
                backend,
                Print(format!(
                    "\x1b]8;id={};{}\x1b\\{}\x1b]8;;\x1b\\",
                    link_id(&link.url),
                    link.url,
                    cell.symbol()
                ))
            )?;
        }
    }
    queue!(backend, SetAttribute(Attribute::Reset), RestorePosition)?;
    io::Write::flush(backend)
}

/// One OSC 8 id per address, so a terminal that underlines a link on hover
/// underlines all its cells, on every row it wraps to, as one link.
fn link_id(url: &str) -> String {
    let hash = url.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    });
    format!("wt{hash:016x}")
}

enum HandoffResult {
    Resumed(Result<(), String>),
    Cancelled,
}

/// The terminal's sending side. The loop polls the reply receiver apart
/// from it.
#[derive(Clone, Copy)]
struct Outbox<'a> {
    requests: &'a tokio::sync::mpsc::Sender<crate::UiRequest>,
    background: &'a tokio::sync::mpsc::Sender<crate::UiRequest>,
    views: &'a tokio::sync::watch::Sender<crate::ViewState>,
    events: &'a tokio::sync::mpsc::UnboundedSender<crate::UiEvent>,
}

/// The refresh of an open Log overlay: at most one request in flight, the
/// next timed from that one's reply, so a slow host is asked no faster than
/// it answers and nothing queues up behind a hung one.
#[derive(Default)]
struct LogRefresh {
    /// When the next request is due. Unset while one is in flight.
    due: Option<tokio::time::Instant>,
    /// The request in flight. Dropping its guard cancels it.
    in_flight: Option<(u64, tokio_util::sync::DropGuard)>,
}

impl LogRefresh {
    /// Follow the overlay: schedule while it is open, and when it closes
    /// stop and cancel the request in flight.
    fn follow(&mut self, model: &Model, now: tokio::time::Instant) {
        if model.log_refresh.is_none() {
            *self = Self::default();
        } else if self.due.is_none() && self.in_flight.is_none() {
            self.due = Some(now + Duration::from_secs(1));
        }
    }

    /// Send the due request. A full queue skips this tick.
    fn send(&mut self, model: &mut Model, outbox: Outbox<'_>) {
        self.due = None;
        if self.in_flight.is_some() {
            return;
        }
        let Some(action) = model.log_refresh.clone() else {
            return;
        };
        let id = model.next_op_id();
        let cancellation = CancellationToken::new();
        let request = crate::UiRequest {
            id,
            cancellation: Some(cancellation.clone()),
            generation: model.ui_generation,
            action,
        };
        if outbox.background.try_send(request).is_ok() {
            self.in_flight = Some((id, cancellation.drop_guard()));
        }
    }

    /// Note a reply. The request's own answer lets the next be scheduled;
    /// its progress, or another request's reply, does not.
    fn answered(&mut self, reply: &crate::UiReply) {
        if reply.progress.is_none()
            && self
                .in_flight
                .as_ref()
                .is_some_and(|(id, _)| Some(*id) == reply.operation_id)
            && let Some((_, cancel)) = self.in_flight.take()
        {
            // Nothing is left to cancel.
            drop(cancel.disarm());
        }
    }
}

/// Publish a view change. Returns false for an action that is a request.
/// Tell the controller which row is on screen, when that changed.
fn publish_selected(outbox: Outbox<'_>, model: &Model) {
    let selected = model.selected_row().map(|row| crate::SelectedRow {
        host: row.host.clone(),
        key: row.key.clone(),
        slug: row.slug.clone(),
        input: model.inputs,
    });
    outbox.views.send_if_modified(|views| {
        if views.selected == selected {
            return false;
        }
        views.selected = selected;
        true
    });
}

/// Send an action a key or click asked for to the host, and say so on the
/// board.
fn send_action(model: &mut Model, outbox: Outbox<'_>, action: crate::UiAction) {
    let id = model.next_op_id();
    let action = model.resolve(action);
    let feedback = action.clone();
    let cancellation = action.is_cancellable().then(CancellationToken::new);
    match outbox.requests.try_send(crate::UiRequest {
        id,
        generation: model.ui_generation,
        action,
        cancellation: cancellation.clone(),
    }) {
        Ok(()) => {
            model.begin_action(id, &feedback);
            if let Some(request) = &mut model.pending_request {
                request._cancel_on_drop = cancellation.map(CancellationToken::drop_guard);
            }
            if let Some(text) = model.sent_feedback() {
                model.toast = Some((text.into(), ToastTone::Info));
            }
        }
        Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
            model.request_not_sent();
            model.decisions.never_left(&feedback);
            model.toast = Some((
                "actions are busy; try again when one finishes".into(),
                ToastTone::Failed,
            ));
        }
        Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
            model.request_not_sent();
            model.decisions.never_left(&feedback);
            model.toast = Some((
                "action worker stopped; restart wt".into(),
                ToastTone::Failed,
            ));
        }
    }
}

fn publish_view(outbox: Outbox<'_>, action: &crate::UiAction) -> bool {
    let mut view = false;
    outbox.views.send_if_modified(|state| {
        let before = state.clone();
        view = state.apply(action);
        *state != before
    });
    view
}

/// Apply a host reply and send what it queued. Returns the operation and
/// command the terminal should be handed to, if the reply carries one.
fn apply_reply(
    model: &mut Model,
    reply: crate::UiReply,
    outbox: Outbox<'_>,
    source: &SourceHandle<Board>,
    log_refresh: &mut LogRefresh,
) -> Option<(u64, crate::HandoffCommand)> {
    log_refresh.answered(&reply);
    let history_was_open = model.history.active;
    let perf_was_open = model.show_perf;
    let handoff = model.reply(reply);
    for event in std::mem::take(&mut model.events) {
        // A controller that is gone waits on nothing.
        let _ = outbox.events.send(event);
    }
    send_background(model, outbox);
    std::mem::take(&mut model.reread).send(source);
    send_follow_up(model, outbox);
    if history_was_open && !model.history.active {
        publish_view(outbox, &crate::UiAction::SetHistoryActive { active: false });
    }
    if perf_was_open && !model.show_perf {
        publish_view(
            outbox,
            &crate::UiAction::SetPerf {
                active: false,
                continuous: model.perf_continuous,
                refresh: false,
            },
        );
    }
    handoff
}

async fn hand_off(
    first: (u64, crate::HandoffCommand),
    guard: &mut TerminalGuard,
    cancel: &CancellationToken,
    replies: &mut tokio::sync::mpsc::Receiver<crate::UiReply>,
    events: &tokio::sync::mpsc::UnboundedSender<crate::UiEvent>,
    runner: &dyn SessionRunner,
    on_reply: impl FnMut(crate::UiReply) -> Option<(u64, crate::HandoffCommand)>,
) -> io::Result<HandoffResult> {
    guard.suspend()?;
    let result = run_handoff(first, cancel, replies, events, runner, on_reply).await;
    // Even cancellation restores the screen before the UI loop exits.
    guard.resume()?;
    Ok(result)
}

/// What woke the suspended terminal.
enum HandoffWake {
    Cancelled,
    Exited(Result<crate::HandoffExit, String>),
    Reply(Option<Box<crate::UiReply>>),
}

/// Run the operation's commands until the controller ends the handoff.
/// Between commands (an F10/F11/F12 switch) the board stays suspended. Host
/// replies are still applied, undrawn: a creation does not start its
/// checkout until the model acknowledges it, and the user may stay in the
/// session for hours. Once a command runs, only this terminal stops it: a
/// controller that stops waiting leaves it running, and the board resumes
/// when it exits.
async fn run_handoff(
    (operation_id, command): (u64, crate::HandoffCommand),
    cancel: &CancellationToken,
    replies: &mut tokio::sync::mpsc::Receiver<crate::UiReply>,
    events: &tokio::sync::mpsc::UnboundedSender<crate::UiEvent>,
    runner: &dyn SessionRunner,
    mut on_reply: impl FnMut(crate::UiReply) -> Option<(u64, crate::HandoffCommand)>,
) -> HandoffResult {
    // Nobody would hear how the command ended, or end the handoff.
    if events.is_closed() {
        return HandoffResult::Resumed(Err("session handoff could not start".into()));
    }
    let decline = |operation_id| {
        let _ = events.send(crate::UiEvent {
            operation_id,
            kind: crate::UiEventKind::HandoffDeclined,
        });
    };
    let mut session = Some(runner.run(command));
    let mut ended: Option<Result<(), String>> = None;
    let mut controller_open = true;
    loop {
        if session.is_none() {
            if let Some(ended) = ended.take() {
                return HandoffResult::Resumed(ended);
            }
            if !controller_open {
                return HandoffResult::Resumed(
                    Err("session handoff ended without a result".into()),
                );
            }
        }
        let wake = tokio::select! {
            biased;
            // Dropping the running command stops it: quitting wt ends the
            // session client it started.
            _ = cancel.cancelled() => HandoffWake::Cancelled,
            outcome = async {
                match session.as_mut() {
                    Some(session) => session.await,
                    None => std::future::pending().await,
                }
            }, if session.is_some() => HandoffWake::Exited(outcome),
            reply = replies.recv(), if controller_open => HandoffWake::Reply(reply.map(Box::new)),
        };
        match wake {
            HandoffWake::Cancelled => return HandoffResult::Cancelled,
            HandoffWake::Exited(outcome) => {
                session = None;
                let kind = match outcome {
                    Ok(exit) => crate::UiEventKind::HandoffExited(exit),
                    Err(message) => crate::UiEventKind::HandoffNotStarted { message },
                };
                let _ = events.send(crate::UiEvent { operation_id, kind });
            }
            // The UI loop reports a stopped controller once it resumes.
            HandoffWake::Reply(None) => controller_open = false,
            HandoffWake::Reply(Some(mut reply))
                if reply.operation_id == Some(operation_id) && reply.handoff.is_some() =>
            {
                match reply.handoff.take() {
                    Some(crate::HandoffStep::Run(next)) if session.is_none() && ended.is_none() => {
                        session = Some(runner.run(next));
                    }
                    Some(crate::HandoffStep::Run(_)) => decline(operation_id),
                    Some(crate::HandoffStep::End { error }) => {
                        ended = Some(error.map_or(Ok(()), Err));
                    }
                    None => {}
                }
            }
            HandoffWake::Reply(Some(reply)) => {
                let reply = *reply;
                // The request's own answer: the controller stopped waiting
                // (cancelled, shut down) without ending the handoff.
                let finishes = reply.operation_id == Some(operation_id)
                    && reply.progress.is_none()
                    && reply.creation_prepared.is_none()
                    && reply.creation_placement.is_none();
                // No key can ask for a session while one holds the terminal.
                if let Some((other, _)) = on_reply(reply) {
                    decline(other);
                }
                if finishes {
                    ended.get_or_insert(Ok(()));
                }
            }
        }
    }
}

/// `coalesced` counts input events that shared a frame with an earlier one.
fn log_latencies(samples: &mut Vec<f64>, coalesced: &mut usize) {
    if samples.is_empty() {
        return;
    }
    samples.sort_by(f64::total_cmp);
    tracing::info!(
        n = samples.len(),
        p50_ms = samples[samples.len() / 2],
        p90_ms = samples[(samples.len() * 9 / 10).min(samples.len() - 1)],
        max_ms = samples[samples.len() - 1],
        coalesced = *coalesced,
        "input-latency"
    );
    samples.clear();
    *coalesced = 0;
}

/// Send the action a reply or a new snapshot queued behind it.
fn send_follow_up(model: &mut Model, outbox: Outbox<'_>) {
    // A follow-up that waited for room was meant for the view of the reply
    // that queued it. A key has acted since: sending it now would act under
    // the person's hands, so it is dropped, and said.
    if let Some((kept_at, kept)) = model.follow_up_kept.take()
        && kept_at != model.ui_generation
        && model.follow_up.as_ref() == Some(&kept)
    {
        model.follow_up = None;
        model.toast = Some((
            "a queued action was not sent: actions were busy".into(),
            ToastTone::Notice,
        ));
    }
    // A move chosen for a row still being created is released only into a
    // free slot, so it waits where a key cannot orphan it.
    if model.follow_up.is_none() && outbox.requests.capacity() > 0 {
        model.release_creation_moves();
    }
    let Some(action) = model.follow_up.take() else {
        return;
    };
    if publish_view(outbox, &action) {
        return;
    }
    // Nobody is at hand to press a key again for a request the model
    // queued itself. A full queue keeps it for the next reply or snapshot,
    // each of which is when room appears.
    let Ok(permit) = outbox.requests.try_reserve() else {
        model.follow_up_kept = Some((model.ui_generation, action.clone()));
        model.follow_up = Some(action);
        return;
    };
    let id = model.next_op_id();
    let action = model.resolve(action);
    let feedback = action.clone();
    let cancellation = action.is_cancellable().then(CancellationToken::new);
    permit.send(crate::UiRequest {
        id,
        generation: model.ui_generation,
        action,
        cancellation: cancellation.clone(),
    });
    model.begin_action(id, &feedback);
    if let Some(request) = &mut model.pending_request {
        request._cancel_on_drop = cancellation.map(CancellationToken::drop_guard);
    }
    if let Some(text) = model.sent_feedback() {
        model.toast = Some((text.into(), ToastTone::Info));
    }
}

/// Send read-only warm-up requests a board menu asked for. They carry no
/// foreground feedback and never block input. They travel apart from the
/// user's requests, so neither can fill the other's queue. One that finds
/// the queue full is dropped; the menu asks again the next time it opens.
fn send_background(model: &mut Model, outbox: Outbox<'_>) {
    for action in std::mem::take(&mut model.background) {
        let _ = outbox.background.try_send(crate::UiRequest {
            id: 0,
            cancellation: None,
            generation: model.ui_generation,
            action,
        });
    }
}

#[cfg(test)]
mod input_batch_tests {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use futures_util::{FutureExt, stream};

    use super::*;

    fn key(code: char) -> Event {
        Event::Key(KeyEvent::new(KeyCode::Char(code), KeyModifiers::NONE))
    }

    /// Events that have arrived, followed by a terminal with nothing more
    /// to say.
    fn arrived(codes: &str) -> impl futures_util::Stream<Item = io::Result<Event>> + Unpin + use<> {
        let waiting: Vec<_> = codes.chars().map(|code| Ok(key(code))).collect();
        stream::iter(waiting).chain(stream::pending())
    }

    #[tokio::test]
    async fn held_keys_that_have_arrived_all_move_the_cursor_before_one_frame() {
        let mut model = crate::render::frame_cost::busy_model(60);
        let before = model.selected.unwrap();
        let mut events = arrived(&"j".repeat(24));
        let (batch, applied) =
            apply_waiting_input(key('j'), &mut VecDeque::new(), &mut events, |event| {
                let Event::Key(key) = event else {
                    unreachable!()
                };
                assert!(matches!(model.input(key, 40), InputResult::Draw));
                Ok(Batch::More)
            })
            .await
            .unwrap();
        assert_eq!((batch, applied), (Batch::More, 25));
        assert_eq!(model.selected, Some(before + 25));
        // The one frame the loop now draws shows the row the last key chose.
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(160, 40)).unwrap();
        terminal.draw(|frame| render(frame, &mut model)).unwrap();
        let slug = model.selected_row().unwrap().slug.clone();
        let screen: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(screen.contains(&slug), "details pane names {slug}");
    }

    #[tokio::test]
    async fn a_batch_never_waits_and_stops_where_a_frame_is_owed() {
        let mut seen = String::new();
        let mut note = |event: Event, stop: char| {
            let Event::Key(KeyEvent {
                code: KeyCode::Char(code),
                ..
            }) = event
            else {
                unreachable!()
            };
            seen.push(code);
            Ok(if code == stop {
                Batch::Frame
            } else {
                Batch::More
            })
        };
        // Replayed probe input goes first, then what the terminal holds.
        let mut replay = VecDeque::from([key('b')]);
        let mut events = arrived("cXde");
        let (batch, applied) =
            apply_waiting_input(key('a'), &mut replay, &mut events, |event| note(event, 'X'))
                .await
                .unwrap();
        assert_eq!((batch, applied), (Batch::Frame, 4));
        // What followed the stop is still the terminal's, in order.
        let (batch, applied) = apply_waiting_input(
            events.next().now_or_never().unwrap().unwrap().unwrap(),
            &mut replay,
            &mut events,
            |event| note(event, 'q'),
        )
        .await
        .unwrap();
        assert_eq!((batch, applied), (Batch::More, 2));
        assert_eq!(seen, "abcXde");
        assert!(events.next().now_or_never().is_none());
    }

    #[test]
    fn output_scrolls_that_share_a_frame_each_count() {
        let mut model = crate::render::frame_cost::busy_model(8);
        let view = |model: &mut Model| model.output_view(10, 80).1;
        let newest = view(&mut model);
        for _ in 0..3 {
            model.output.scroll(true);
        }
        let batched = view(&mut model);
        model.output.mark_seen();
        view(&mut model);
        for _ in 0..3 {
            model.output.scroll(true);
            view(&mut model);
        }
        assert_eq!(batched, view(&mut model));
        assert_ne!(batched, newest);
        // Back down past the end follows the newest lines again.
        for _ in 0..4 {
            model.output.scroll(false);
        }
        assert_eq!(view(&mut model), newest);
    }
}

#[cfg(test)]
mod relaunch_tests {
    use super::*;

    /// A board relaunches only when nothing but the board holds the
    /// terminal; a layer or a session puts it off until it is gone.
    #[test]
    fn a_board_relaunches_only_with_nothing_open() {
        assert_eq!(relaunch_gate(false, false, false), RelaunchGate::Not);
        assert_eq!(relaunch_gate(false, true, true), RelaunchGate::Not);
        assert_eq!(relaunch_gate(true, false, false), RelaunchGate::Now);
        assert_eq!(relaunch_gate(true, true, false), RelaunchGate::Later);
        assert_eq!(relaunch_gate(true, false, true), RelaunchGate::Later);
    }

    /// Every layer the person can type into counts: an overlay, help and
    /// the yank menu among them.
    #[test]
    fn every_layer_puts_a_relaunch_off() {
        let mut model = Model::default();
        assert!(!model.layer_open());
        model.help = true;
        assert!(model.layer_open());
        model.help = false;
        model.yank = Some(0);
        assert!(model.layer_open());
        model.yank = None;
        model.interaction = crate::Interaction::Automations { scroll: 0 };
        assert!(model.layer_open());
    }
}

#[cfg(test)]
mod handoff_tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;
    use tokio::sync::{mpsc, oneshot};

    type Ending = oneshot::Sender<Result<crate::HandoffExit, String>>;

    /// A runner whose commands end when the test says so. Each run records
    /// its program and hands the test the sender that ends it.
    #[derive(Clone, Default)]
    struct FakeRunner {
        started: Rc<RefCell<Vec<(String, Ending)>>>,
        /// Set when a running command's future is dropped before it ended.
        stopped: Rc<RefCell<usize>>,
    }

    impl FakeRunner {
        fn finish(&self, index: usize, outcome: Result<crate::HandoffExit, String>) {
            let (_, end) = self.started.borrow_mut().remove(index);
            end.send(outcome).unwrap();
        }

        fn programs(&self) -> Vec<String> {
            self.started
                .borrow()
                .iter()
                .map(|(program, _)| program.clone())
                .collect()
        }
    }

    struct StopOnDrop {
        stopped: Rc<RefCell<usize>>,
        armed: bool,
    }

    impl Drop for StopOnDrop {
        fn drop(&mut self) {
            if self.armed {
                *self.stopped.borrow_mut() += 1;
            }
        }
    }

    impl SessionRunner for FakeRunner {
        fn run(
            &self,
            command: crate::HandoffCommand,
        ) -> Pin<Box<dyn Future<Output = Result<crate::HandoffExit, String>>>> {
            let (end, ended) = oneshot::channel();
            self.started
                .borrow_mut()
                .push((command.program.to_string_lossy().into_owned(), end));
            let stop = StopOnDrop {
                stopped: self.stopped.clone(),
                armed: true,
            };
            Box::pin(async move {
                let mut stop = stop;
                let outcome = ended.await.unwrap_or_else(|_| Err("dropped".into()));
                stop.armed = false;
                outcome
            })
        }
    }

    fn command(program: &str) -> crate::HandoffCommand {
        crate::HandoffCommand {
            program: program.into(),
            args: Vec::new(),
            cwd: std::env::temp_dir(),
            env: Vec::new(),
        }
    }

    fn exit(code: i32) -> crate::HandoffExit {
        crate::HandoffExit {
            code: Some(code),
            status: format!("exit status: {code}"),
            stderr: String::new(),
            term: Some("xterm-256color".into()),
        }
    }

    fn step(id: u64, step: crate::HandoffStep) -> crate::UiReply {
        crate::UiReply {
            operation_id: Some(id),
            handoff: Some(step),
            ..Default::default()
        }
    }

    /// Let the handoff loop take everything already sent.
    async fn settle() {
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn a_creation_is_acknowledged_while_a_session_holds_the_terminal() {
        let (host, mut replies) = mpsc::channel(16);
        let (events, mut heard) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let runner = FakeRunner::default();
        let mut model = Model::default();
        model.begin_action(
            7,
            &crate::UiAction::Create {
                placement: None,
                input: "new".into(),
            },
        );
        let handoff = run_handoff(
            (3, command("tmux")),
            &cancel,
            &mut replies,
            &events,
            &runner,
            |reply| {
                let handoff = model.reply(reply);
                for event in std::mem::take(&mut model.events) {
                    events.send(event).unwrap();
                }
                handoff
            },
        );
        let session = async {
            // The host resolved the name after the user entered another
            // session and now waits for the model before it creates the
            // checkout.
            host.send(crate::UiReply {
                operation_id: Some(7),
                creation_prepared: Some(crate::CreationPrepared {
                    key: "new".into(),
                    already_exists: false,
                }),
                ..Default::default()
            })
            .await
            .unwrap();
            let event = tokio::time::timeout(Duration::from_secs(2), heard.recv())
                .await
                .expect("the creation waited for the session to end")
                .unwrap();
            assert_eq!(
                event,
                crate::UiEvent {
                    operation_id: 7,
                    kind: crate::UiEventKind::CreationBound,
                }
            );
            runner.finish(0, Ok(exit(0)));
            settle().await;
            assert_eq!(
                heard.try_recv().unwrap(),
                crate::UiEvent {
                    operation_id: 3,
                    kind: crate::UiEventKind::HandoffExited(exit(0)),
                }
            );
            host.send(step(3, crate::HandoffStep::End { error: None }))
                .await
                .unwrap();
        };
        let (result, ()) = tokio::join!(handoff, session);
        assert!(matches!(result, HandoffResult::Resumed(Ok(()))));
    }

    /// F10/F11/F12 inside a session: the controller answers the private
    /// exit code with the next command, and the board stays suspended
    /// until it ends the handoff.
    #[tokio::test]
    async fn navigation_runs_the_next_command_without_resuming_the_board() {
        let (host, mut replies) = mpsc::channel(16);
        let (events, mut heard) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let runner = FakeRunner::default();
        let handoff = run_handoff(
            (5, command("agent")),
            &cancel,
            &mut replies,
            &events,
            &runner,
            |_| None,
        );
        tokio::pin!(handoff);
        assert!(futures_util::FutureExt::now_or_never(handoff.as_mut()).is_none());
        runner.finish(0, Ok(exit(110)));
        assert!(futures_util::FutureExt::now_or_never(handoff.as_mut()).is_none());
        assert!(matches!(
            heard.try_recv().unwrap().kind,
            crate::UiEventKind::HandoffExited(crate::HandoffExit {
                code: Some(110),
                ..
            })
        ));
        host.try_send(step(5, crate::HandoffStep::Run(command("shell"))))
            .unwrap();
        assert!(
            futures_util::FutureExt::now_or_never(handoff.as_mut()).is_none(),
            "the board resumed between sessions"
        );
        assert_eq!(runner.programs(), ["shell"]);
        runner.finish(0, Ok(exit(0)));
        assert!(
            futures_util::FutureExt::now_or_never(handoff.as_mut()).is_none(),
            "only the controller ends the handoff"
        );
        host.try_send(step(
            5,
            crate::HandoffStep::End {
                error: Some("why".into()),
            },
        ))
        .unwrap();
        assert!(matches!(
            futures_util::FutureExt::now_or_never(handoff.as_mut()),
            Some(HandoffResult::Resumed(Err(message))) if message == "why"
        ));
        assert_eq!(*runner.stopped.borrow(), 0);
    }

    #[tokio::test]
    async fn a_command_that_cannot_start_is_reported_and_waits_for_the_end() {
        let (host, mut replies) = mpsc::channel(16);
        let (events, mut heard) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let runner = FakeRunner::default();
        let handoff = run_handoff(
            (5, command("missing")),
            &cancel,
            &mut replies,
            &events,
            &runner,
            |_| None,
        );
        tokio::pin!(handoff);
        assert!(futures_util::FutureExt::now_or_never(handoff.as_mut()).is_none());
        runner.finish(0, Err("No such file or directory".into()));
        assert!(futures_util::FutureExt::now_or_never(handoff.as_mut()).is_none());
        assert_eq!(
            heard.try_recv().unwrap().kind,
            crate::UiEventKind::HandoffNotStarted {
                message: "No such file or directory".into()
            }
        );
        host.try_send(step(
            5,
            crate::HandoffStep::End {
                error: Some("attach failed".into()),
            },
        ))
        .unwrap();
        assert!(matches!(
            handoff.await,
            HandoffResult::Resumed(Err(message)) if message == "attach failed"
        ));
    }

    /// A controller that stops waiting (a cancelled request, a shutdown, a
    /// service restart) leaves the session to the person in it.
    #[tokio::test]
    async fn a_controller_that_stops_waiting_does_not_end_the_running_session() {
        for gone in [false, true] {
            let (host, mut replies) = mpsc::channel(16);
            let (events, _heard) = mpsc::unbounded_channel();
            let cancel = CancellationToken::new();
            let runner = FakeRunner::default();
            let handoff = run_handoff(
                (5, command("agent")),
                &cancel,
                &mut replies,
                &events,
                &runner,
                |_| None,
            );
            tokio::pin!(handoff);
            if gone {
                drop(host);
            } else {
                // The request's own final answer, with no End before it.
                host.try_send(crate::UiReply {
                    operation_id: Some(5),
                    ..crate::UiReply::no_change("Request cancelled during shutdown")
                })
                .unwrap();
            }
            assert!(futures_util::FutureExt::now_or_never(handoff.as_mut()).is_none());
            assert_eq!(*runner.stopped.borrow(), 0, "the session was ended");
            runner.finish(0, Ok(exit(0)));
            let result = handoff.await;
            if gone {
                assert!(matches!(result, HandoffResult::Resumed(Err(_))));
            } else {
                assert!(matches!(result, HandoffResult::Resumed(Ok(()))));
            }
        }
    }

    #[tokio::test]
    async fn quitting_stops_the_running_command() {
        let (_host, mut replies) = mpsc::channel(16);
        let (events, _heard) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let runner = FakeRunner::default();
        cancel.cancel();
        let result = run_handoff(
            (5, command("agent")),
            &cancel,
            &mut replies,
            &events,
            &runner,
            |_| None,
        )
        .await;
        assert!(matches!(result, HandoffResult::Cancelled));
        assert_eq!(*runner.stopped.borrow(), 1);
    }

    /// Another operation's session cannot take a terminal one holds.
    #[tokio::test]
    async fn another_operations_session_is_declined_while_one_runs() {
        let (host, mut replies) = mpsc::channel(16);
        let (events, mut heard) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let runner = FakeRunner::default();
        let handoff = run_handoff(
            (5, command("agent")),
            &cancel,
            &mut replies,
            &events,
            &runner,
            |reply| {
                reply.operation_id.zip(match reply.handoff {
                    Some(crate::HandoffStep::Run(command)) => Some(command),
                    _ => None,
                })
            },
        );
        tokio::pin!(handoff);
        host.try_send(step(9, crate::HandoffStep::Run(command("other"))))
            .unwrap();
        assert!(futures_util::FutureExt::now_or_never(handoff.as_mut()).is_none());
        assert_eq!(
            heard.try_recv().unwrap(),
            crate::UiEvent {
                operation_id: 9,
                kind: crate::UiEventKind::HandoffDeclined,
            }
        );
        assert_eq!(runner.programs(), ["agent"]);
    }

    #[tokio::test]
    async fn no_command_runs_when_the_controller_cannot_hear_it() {
        let (_host, mut replies) = mpsc::channel(16);
        let (events, heard) = mpsc::unbounded_channel();
        drop(heard);
        let cancel = CancellationToken::new();
        let runner = FakeRunner::default();
        let result = run_handoff(
            (5, command("agent")),
            &cancel,
            &mut replies,
            &events,
            &runner,
            |_| None,
        )
        .await;
        assert!(matches!(result, HandoffResult::Resumed(Err(_))));
        assert!(runner.programs().is_empty());
    }
}

#[cfg(test)]
mod request_channel_tests {
    use super::*;
    use crate::UiAction;

    #[tokio::test]
    async fn view_changes_are_published_as_state_and_never_queued() {
        let (actions, mut controller) = crate::action_channel();
        let outbox = Outbox {
            requests: &actions.requests,
            background: &actions.background,
            views: &actions.views,
            events: &actions.events,
        };
        assert!(publish_view(
            outbox,
            &UiAction::SetHistoryActive { active: true }
        ));
        let perf = |refresh| UiAction::SetPerf {
            active: true,
            continuous: true,
            refresh,
        };
        assert!(publish_view(outbox, &perf(false)));
        assert!(publish_view(outbox, &perf(true)));
        assert!(controller.views.has_changed().unwrap());
        assert_eq!(
            *controller.views.borrow_and_update(),
            crate::ViewState {
                history: true,
                perf: true,
                perf_continuous: true,
                perf_revision: 1,
                selected: None,
            }
        );
        // Repeating the state wakes nobody; a request is not a view.
        assert!(publish_view(outbox, &perf(false)));
        assert!(!controller.views.has_changed().unwrap());
        assert!(!publish_view(outbox, &UiAction::HardRefresh));
        assert!(controller.requests.try_recv().is_err());
        assert!(controller.background.try_recv().is_err());
    }

    /// A request the model queued behind a reply has nobody to press its
    /// key again. One that finds the queue full waits for room.
    #[tokio::test]
    async fn a_follow_up_that_finds_the_queue_full_is_kept_until_there_is_room() {
        let (actions, mut controller) = crate::action_channel();
        let outbox = Outbox {
            requests: &actions.requests,
            background: &actions.background,
            views: &actions.views,
            events: &actions.events,
        };
        while actions
            .requests
            .try_send(crate::UiRequest {
                id: 0,
                generation: 0,
                action: UiAction::HardRefresh,
                cancellation: None,
            })
            .is_ok()
        {}
        let mut model = Model::default();
        let queued = UiAction::FoldSection {
            key: "Batch".into(),
            folded: true,
        };
        model.follow_up = Some(queued.clone());
        send_follow_up(&mut model, outbox);
        assert_eq!(
            model.follow_up,
            Some(queued.clone()),
            "the request was dropped"
        );
        assert!(model.pending_request.is_none());
        assert!(model.toast.is_none());
        // Still no room, and no key since: it keeps waiting.
        send_follow_up(&mut model, outbox);
        assert_eq!(model.follow_up, Some(queued.clone()));
        // The next reply or snapshot finds room and sends it.
        controller.requests.try_recv().unwrap();
        send_follow_up(&mut model, outbox);
        assert!(model.follow_up.is_none());
        assert!(model.pending_request.is_some());
        let mut sent = None;
        while let Ok(request) = controller.requests.try_recv() {
            sent = Some(request.action);
        }
        assert_eq!(sent, Some(queued));
    }

    /// A follow-up was queued for the view its reply found. Once a key has
    /// acted, room appearing must not send it under the person's hands.
    #[tokio::test]
    async fn a_kept_follow_up_is_dropped_once_a_key_has_acted() {
        let (actions, mut controller) = crate::action_channel();
        let outbox = Outbox {
            requests: &actions.requests,
            background: &actions.background,
            views: &actions.views,
            events: &actions.events,
        };
        while actions
            .requests
            .try_send(crate::UiRequest {
                id: 0,
                generation: 0,
                action: UiAction::HardRefresh,
                cancellation: None,
            })
            .is_ok()
        {}
        let mut model = Model {
            follow_up: Some(UiAction::CyclePrimary),
            ..Model::default()
        };
        send_follow_up(&mut model, outbox);
        assert!(model.follow_up.is_some());
        // A key that does something: here, opening help.
        model.input(
            crossterm::event::KeyEvent::from(crossterm::event::KeyCode::Char('?')),
            20,
        );
        while controller.requests.try_recv().is_ok() {}
        send_follow_up(&mut model, outbox);
        assert!(model.follow_up.is_none());
        assert!(model.pending_request.is_none());
        assert!(
            controller.requests.try_recv().is_err(),
            "the stale follow-up was sent"
        );
        assert_eq!(model.toast.as_ref().unwrap().1, ToastTone::Notice);
        // The next follow-up is its own: it is not judged by the old mark.
        model.follow_up = Some(UiAction::CyclePrimary);
        send_follow_up(&mut model, outbox);
        assert_eq!(
            controller.requests.try_recv().map(|request| request.action),
            Ok(UiAction::CyclePrimary)
        );
    }

    #[tokio::test]
    async fn background_reads_and_user_requests_cannot_fill_each_others_queue() {
        let (actions, mut controller) = crate::action_channel();
        let outbox = Outbox {
            requests: &actions.requests,
            background: &actions.background,
            views: &actions.views,
            events: &actions.events,
        };
        let request = |action| crate::UiRequest {
            id: 0,
            generation: 0,
            action,
            cancellation: None,
        };
        // A backlog of prefetches leaves every slot for the user's keys.
        while actions
            .background
            .try_send(request(UiAction::DiscoverSessions {
                key: None,
                target: crate::SessionTarget::Manager,
            }))
            .is_ok()
        {}
        let free = actions.requests.capacity();
        assert_eq!(free, actions.requests.max_capacity());
        // And a backlog of the user's requests does not drop a prefetch.
        while actions
            .requests
            .try_send(request(UiAction::HardRefresh))
            .is_ok()
        {}
        while controller.background.try_recv().is_ok() {}
        let mut model = Model::default();
        let warm = UiAction::DiscoverSessions {
            key: Some("row".into()),
            target: crate::SessionTarget::Harness,
        };
        model.background.push(warm.clone());
        send_background(&mut model, outbox);
        assert!(model.background.is_empty());
        assert_eq!(controller.background.try_recv().unwrap().action, warm);
    }

    #[tokio::test]
    async fn an_overlay_refresh_is_single_and_is_cancelled_with_its_overlay() {
        let (actions, mut controller) = crate::action_channel();
        let outbox = Outbox {
            requests: &actions.requests,
            background: &actions.background,
            views: &actions.views,
            events: &actions.events,
        };
        let source = SourceHandle::constant(wt_runtime::SourceSnapshot::default());
        let mut model = Model::default();
        let refresh_action = UiAction::DiscoverSessions {
            key: None,
            target: crate::SessionTarget::Manager,
        };
        let open = |model: &mut Model| {
            model.interaction = crate::Interaction::Log {
                title: "dev".into(),
                lines: Vec::new(),
                scroll: 0,
            };
            model.log_refresh = Some(refresh_action.clone());
        };
        let reply = |id, progress: Option<&str>| crate::UiReply {
            operation_id: Some(id),
            progress: progress.map(str::to_owned),
            ..Default::default()
        };
        let now = tokio::time::Instant::now();
        let mut refresh = LogRefresh::default();
        // Closed: nothing is scheduled.
        refresh.follow(&model, now);
        assert!(refresh.due.is_none());
        open(&mut model);
        refresh.follow(&model, now);
        assert_eq!(refresh.due, Some(now + Duration::from_secs(1)));
        refresh.send(&mut model, outbox);
        let first = controller.background.try_recv().expect("one request");
        assert_eq!(first.action, refresh_action);
        let first_cancel = first.cancellation.clone().expect("cancellable");
        // While it is unanswered, a slow host is not asked again, however
        // often the loop turns or a stray timer fires.
        for _ in 0..3 {
            refresh.follow(&model, now + Duration::from_secs(5));
            assert!(refresh.due.is_none());
            refresh.send(&mut model, outbox);
        }
        assert!(controller.background.try_recv().is_err());
        // Another request's reply, and progress for this one, are not its answer.
        drop(apply_reply(
            &mut model,
            reply(first.id + 100, None),
            outbox,
            &source,
            &mut refresh,
        ));
        drop(apply_reply(
            &mut model,
            reply(first.id, Some("still loading")),
            outbox,
            &source,
            &mut refresh,
        ));
        assert!(refresh.in_flight.is_some());
        drop(apply_reply(
            &mut model,
            reply(first.id, None),
            outbox,
            &source,
            &mut refresh,
        ));
        assert!(refresh.in_flight.is_none());
        assert!(
            !first_cancel.is_cancelled(),
            "an answered request is not cancelled"
        );
        // Answered: the next one is timed from now, and sent.
        open(&mut model);
        refresh.follow(&model, now);
        assert!(refresh.due.is_some());
        refresh.send(&mut model, outbox);
        let second = controller.background.try_recv().expect("the next request");
        let second_cancel = second.cancellation.clone().expect("cancellable");
        // The overlay closes with that request in flight: it is cancelled
        // and nothing more is scheduled.
        model.log_refresh = None;
        refresh.follow(&model, now);
        assert!(second_cancel.is_cancelled());
        assert!(refresh.due.is_none() && refresh.in_flight.is_none());
        // A full queue skips a tick instead of pretending one is in flight.
        open(&mut model);
        while actions
            .background
            .try_send(crate::UiRequest {
                id: 0,
                generation: 0,
                action: refresh_action.clone(),
                cancellation: None,
            })
            .is_ok()
        {}
        refresh.follow(&model, now);
        refresh.send(&mut model, outbox);
        assert!(refresh.in_flight.is_none());
        refresh.follow(&model, now);
        assert!(refresh.due.is_some());
    }

    #[test]
    fn an_earlier_requests_refusal_is_said_while_a_later_request_is_pending() {
        let earlier = UiAction::FoldSection {
            key: "other".into(),
            folded: true,
        };
        let fold = UiAction::FoldSection {
            key: "inbox".into(),
            folded: true,
        };
        let mut model = Model::default();
        model.begin_action(1, &earlier);
        model.begin_action(2, &fold);
        drop(model.reply(crate::UiReply {
            operation_id: Some(1),
            ..crate::UiReply::stale("section is already folded")
        }));
        assert_eq!(
            model.toast,
            Some(("section is already folded".into(), ToastTone::Failed))
        );
        // Its success would not interrupt the request the user now waits on.
        let mut model = Model::default();
        model.begin_action(1, &earlier);
        model.begin_action(2, &fold);
        model.toast = Some(("working…".into(), ToastTone::Info));
        drop(model.reply(crate::UiReply {
            operation_id: Some(1),
            ..crate::UiReply::message("Folded")
        }));
        assert_eq!(model.toast, Some(("working…".into(), ToastTone::Info)));
    }
}

#[cfg(test)]
mod hyperlink_tests {
    #[test]
    fn the_pointer_shape_is_written_only_when_it_changes() {
        let mut out = Vec::new();
        super::set_pointer(&mut out, true).unwrap();
        super::set_pointer(&mut out, true).unwrap();
        assert_eq!(out, b"\x1b]22;pointer\x1b\\");
        out.clear();
        super::set_pointer(&mut out, false).unwrap();
        super::set_pointer(&mut out, false).unwrap();
        assert_eq!(out, b"\x1b]22;default\x1b\\");
    }

    use super::*;

    #[test]
    fn links_are_written_cell_by_cell_and_restore_the_cursor() {
        let mut buffer = ratatui::buffer::Buffer::empty(ratatui::layout::Rect::new(0, 0, 10, 2));
        buffer.set_string(2, 1, "guide", ratatui::style::Style::new());
        let mut backend = Vec::new();
        write_hyperlinks(
            &mut backend,
            &buffer,
            &[crate::render::Hyperlink {
                area: ratatui::layout::Rect::new(2, 1, 5, 1),
                url: "https://guides.example/g".into(),
            }],
        )
        .unwrap();
        let out = String::from_utf8(backend).unwrap();
        assert!(out.starts_with("\x1b7"));
        assert!(out.ends_with("\x1b8"));
        let open = format!(
            "\x1b]8;id={};https://guides.example/g\x1b\\",
            link_id("https://guides.example/g")
        );
        let linked = out
            .split(&open)
            .skip(1)
            .map(|part| part.chars().next().unwrap())
            .collect::<String>();
        assert_eq!(linked, "guide");
    }
}
