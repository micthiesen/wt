//! Frame cost over a board the size of a busy fleet. The ignored test prints
//! what one cursor step costs; run it with
//! `cargo test -p wt-tui --release frame_cost -- --ignored --nocapture`.

#[cfg(test)]
use wt_board::testing::busy_board;

/// A fleet of `rows` worktrees in the inbox, two named sections, the
/// Landed block and a folded named section, with full activity and attention feeds.
#[cfg(test)]
pub(crate) fn busy_model(rows: usize) -> crate::Model {
    let mut model = crate::Model {
        board: std::sync::Arc::new(busy_board(rows)),
        ..crate::Model::default()
    };
    model.rebuild_items();
    model.selected = Some(0);
    model
}

#[cfg(test)]
mod cost {
    use std::time::{Duration, Instant};

    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::{Terminal, TerminalOptions, Viewport, backend::CrosstermBackend, layout::Rect};

    use super::busy_model;

    /// A real backend over a byte sink, so the cost includes the cell diff and
    /// the escape sequences a terminal would receive.
    fn terminal(width: u16, height: u16) -> (Terminal<CrosstermBackend<Sink>>, Sink) {
        let sink = Sink::default();
        let terminal = Terminal::with_options(
            CrosstermBackend::new(sink.clone()),
            TerminalOptions {
                viewport: Viewport::Fixed(Rect::new(0, 0, width, height)),
            },
        )
        .unwrap();
        (terminal, sink)
    }

    #[derive(Clone, Default)]
    struct Sink(std::rc::Rc<std::cell::RefCell<Vec<u8>>>);

    impl std::io::Write for Sink {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.borrow_mut().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn percentile(samples: &mut [Duration], percent: usize) -> Duration {
        samples.sort();
        samples[(samples.len() * percent / 100).min(samples.len() - 1)]
    }

    #[test]
    #[ignore = "prints timings; not an assertion"]
    fn frame_cost_of_holding_a_movement_key() {
        for rows in [60, 150] {
            let mut model = busy_model(rows);
            let (mut terminal, sink) = terminal(200, 60);
            let down = KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE);
            let up = KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE);
            terminal
                .draw(|frame| crate::render::render(frame, &mut model))
                .unwrap();
            let (mut input, mut draw, mut bytes) = (Vec::new(), Vec::new(), Vec::new());
            let stops = model.item_count();
            for step in 0..stops * 4 {
                let key = if (step / stops).is_multiple_of(2) {
                    down
                } else {
                    up
                };
                let start = Instant::now();
                model.input(key, 56);
                input.push(start.elapsed());
                sink.0.borrow_mut().clear();
                let start = Instant::now();
                terminal
                    .draw(|frame| crate::render::render(frame, &mut model))
                    .unwrap();
                draw.push(start.elapsed());
                bytes.push(sink.0.borrow().len());
            }
            let moved = |from: usize| -> Vec<Duration> {
                draw.iter()
                    .zip(&bytes)
                    .filter(|(_, bytes)| (**bytes >= 3000) == (from > 0))
                    .map(|(time, _)| *time)
                    .collect()
            };
            let (mut small, mut large) = (moved(0), moved(1));
            println!(
                "  frames under 3000 bytes: {} p50 {:?} p90 {:?}; larger: {} p50 {:?} p90 {:?}",
                small.len(),
                percentile(&mut small, 50),
                percentile(&mut small, 90),
                large.len(),
                percentile(&mut large, 50),
                percentile(&mut large, 90),
            );
            let total: Duration = draw.iter().sum();
            bytes.sort_unstable();
            println!(
                "{rows} rows: {} keys; input p50 {:?} max {:?}; frame p50 {:?} p90 {:?} max {:?} mean {:?}; bytes p50 {} max {}",
                draw.len(),
                percentile(&mut input, 50),
                percentile(&mut input, 100),
                percentile(&mut draw, 50),
                percentile(&mut draw, 90),
                percentile(&mut draw, 100),
                total / draw.len() as u32,
                bytes[bytes.len() / 2],
                bytes[bytes.len() - 1],
            );
            let mut panes = [
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
            ];
            let mut test = Terminal::new(ratatui::backend::TestBackend::new(200, 60)).unwrap();
            for _ in 0..200 {
                model.input(down, 56);
                test.draw(|frame| {
                    let layout = crate::render::panes(frame.area(), false);
                    let start = Instant::now();
                    crate::render::list::render(frame, &mut model, layout.list);
                    panes[0].push(start.elapsed());
                    let start = Instant::now();
                    crate::render::details::render(frame, &mut model, layout.details);
                    panes[1].push(start.elapsed());
                    let start = Instant::now();
                    let _ = model.output_view(
                        layout.activity.height.saturating_sub(2) as usize,
                        layout.activity.width.saturating_sub(2) as usize,
                    );
                    panes[2].push(start.elapsed());
                    let start = Instant::now();
                    crate::render::header(frame, &model, layout.header);
                    panes[3].push(start.elapsed());
                    let start = Instant::now();
                    crate::render::footer(frame, &model, layout.footer);
                    panes[4].push(start.elapsed());
                    let start = Instant::now();
                    crate::render::overlays::render(frame, &mut model, frame.area());
                    panes[5].push(start.elapsed());
                })
                .unwrap();
                let start = Instant::now();
                test.draw(|frame| crate::render::render(frame, &mut model))
                    .unwrap();
                panes[6].push(start.elapsed());
            }
            println!(
                "  list p50 {:?}; details p50 {:?}; activity p50 {:?}; header {:?}; footer {:?}; overlays {:?}; whole frame on a test backend {:?}",
                percentile(&mut panes[0], 50),
                percentile(&mut panes[1], 50),
                percentile(&mut panes[2], 50),
                percentile(&mut panes[3], 50),
                percentile(&mut panes[4], 50),
                percentile(&mut panes[5], 50),
                percentile(&mut panes[6], 50),
            );
        }
    }

    /// This thread's CPU time: what a frame costs, without the waits a
    /// loaded machine adds to wall time.
    fn cpu() -> Duration {
        let mut spec = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `spec` is a valid, writable timespec for the call.
        unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut spec) };
        Duration::new(spec.tv_sec as u64, spec.tv_nsec as u32)
    }

    /// What each pane costs, the Landed block's pane and both feeds
    /// included, in CPU time.
    #[test]
    #[ignore = "prints timings; not an assertion"]
    fn frame_cost_by_pane() {
        let mut model = busy_model(150);
        let mut test = Terminal::new(ratatui::backend::TestBackend::new(200, 60)).unwrap();
        let mut time = |model: &mut crate::Model, what: &str, pane: u8| {
            let mut samples = Vec::new();
            for _ in 0..300 {
                test.draw(|frame| {
                    let layout = crate::render::panes(frame.area(), false);
                    let start = cpu();
                    match pane {
                        0 => crate::render::list::render(frame, model, layout.list),
                        1 => crate::render::details::render(frame, model, layout.details),
                        2 => {
                            let _ = model.output_view(
                                layout.activity.height.saturating_sub(2) as usize,
                                layout.activity.width.saturating_sub(2) as usize,
                            );
                        }
                        _ => crate::render::render(frame, model),
                    }
                    samples.push(cpu() - start);
                })
                .unwrap();
            }
            let min = *samples.iter().min().unwrap();
            println!("{what}: min {min:?} p50 {:?}", percentile(&mut samples, 50));
        };
        // Folded, so its header is a stop and its pane can be drawn.
        std::sync::Arc::make_mut(&mut model.board).sections[3].folded = true;
        model.rebuild_items();
        model.selected = Some(5);
        time(&mut model, "list", 0);
        time(&mut model, "details of a row", 1);
        time(&mut model, "whole frame on a row", 3);
        for position in 0..model.item_count() {
            if let Some(crate::model::VisualItem::Section(index)) = model.item(position) {
                model.selected = Some(position);
                let name = format!("details of {:?}", model.board.sections[index].title);
                time(&mut model, &name, 1);
            }
        }
        model.selected = Some(5);
        time(&mut model, "attention feed", 2);
        model.output.target = crate::output::OutputTarget::Activity;
        time(&mut model, "activity feed", 2);
        time(&mut model, "whole frame with the activity feed", 3);
    }

    /// Where the bytes of a board frame over the service socket go.
    #[test]
    #[ignore = "prints sizes; not an assertion"]
    fn board_size_by_field() {
        fn largest(value: &serde_json::Value) -> Vec<(String, usize)> {
            let mut fields: Vec<(String, usize)> = value
                .as_object()
                .unwrap()
                .iter()
                .map(|(key, value)| (key.clone(), serde_json::to_vec(value).unwrap().len()))
                .collect();
            fields.sort_by_key(|field| std::cmp::Reverse(field.1));
            fields.truncate(8);
            fields
        }
        for rows in [20, 150] {
            let board = super::busy_board(rows);
            let value = serde_json::to_value(&board).unwrap();
            println!(
                "{rows} rows: {} bytes; {:?}",
                value.to_string().len(),
                largest(&value)
            );
            println!(
                "  one row: {:?}",
                largest(&serde_json::to_value(&board.rows[0]).unwrap())
            );
        }
    }
}
