use std::ffi::OsString;
use std::time::{Duration, Instant};

use tokio::io::BufReader;
use wt_core::Domain;
use wt_runtime::{KeyedStamps, PendingPhase, PendingView, Stamp, Target};

use super::*;

/// A stamp on a clock other than this process's, as a service's are.
fn service_stamp(offset_ms: i64) -> Stamp {
    Stamp::on_clock_for_test(Stamp::process_epoch() ^ 6, offset_ms)
}

fn domains() -> DomainMap {
    let snapshot =
        wt_runtime::SourceSnapshot::test_live(Some(()), SourceState::Ready, Domain::Metadata)
            .test_keyed(
                Domain::Git,
                KeyedStamps::new(
                    service_stamp(10),
                    [("one".to_owned(), service_stamp(30))].into(),
                ),
            );
    snapshot.domains().clone()
}

async fn round_trip<T: Serialize + serde::de::DeserializeOwned>(value: &T) -> T {
    let bytes = encode(value).unwrap();
    assert_eq!(bytes.last(), Some(&b'\n'));
    assert_eq!(bytes.iter().filter(|byte| **byte == b'\n').count(), 1);
    read(&mut BufReader::new(bytes.as_slice()))
        .await
        .unwrap()
        .unwrap()
}

/// Equal as the wire sees them: every field, stamps included (equality of
/// a `DomainMeta` ignores its stamps).
fn same_json<T: Serialize>(left: &T, right: &T) {
    assert_eq!(
        serde_json::to_value(left).unwrap(),
        serde_json::to_value(right).unwrap()
    );
}

fn non_utf8(prefix: &str) -> OsString {
    use std::os::unix::ffi::OsStringExt;
    let mut bytes = prefix.as_bytes().to_vec();
    bytes.extend([0xff, 0xfe, b'x']);
    OsString::from_vec(bytes)
}

fn handoff() -> HandoffStep {
    HandoffStep::Run(wt_tui::HandoffCommand {
        program: non_utf8("/opt/t\u{e9}mux-"),
        args: vec!["-L".into(), "wt".into(), non_utf8("session-")],
        cwd: non_utf8("/work/tree-").into(),
        env: vec![
            ("TMUX_TMPDIR".into(), Some(non_utf8("/tmp/"))),
            ("GONE".into(), None),
        ],
    })
}

#[tokio::test]
async fn every_client_frame_round_trips() {
    let frames = [
        ClientFrame::Hello(ClientHello {
            protocol: TERMINAL_PROTOCOL,
            build: "build-a".into(),
            config: "fingerprint".into(),
            starting: true,
            pid: 42,
        }),
        ClientFrame::Request {
            id: 7,
            generation: 3,
            action: UiAction::SetTitle {
                key: "one".into(),
                title: "quoted \"title\"\nwith a newline".into(),
            },
            channel: Channel::User,
        },
        ClientFrame::Request {
            id: 0,
            generation: 3,
            action: UiAction::ReadPullRequest { key: "one".into() },
            channel: Channel::Background,
        },
        ClientFrame::Cancel { id: 7 },
        ClientFrame::Event(UiEvent {
            operation_id: 9,
            kind: wt_tui::UiEventKind::HandoffExited(wt_tui::HandoffExit {
                code: Some(110),
                status: "exit status: 110".into(),
                stderr: "tail".into(),
                term: Some("xterm-ghostty".into()),
            }),
        }),
        ClientFrame::Event(UiEvent {
            operation_id: 10,
            kind: wt_tui::UiEventKind::CreationBound,
        }),
        ClientFrame::Views(ViewState {
            history: true,
            perf: true,
            perf_continuous: false,
            perf_revision: 4,
            selected: Some(wt_tui::SelectedRow {
                host: Some("box".into()),
                key: "@box/one".into(),
                slug: "one".into(),
                input: 12,
            }),
        }),
        ClientFrame::Demand(Demand {
            whole: Some(wt_runtime::Request::Refresh),
            recheck: true,
            index: Some(wt_runtime::Request::Recheck),
            keys: [("one".to_owned(), wt_runtime::Request::Direct)].into(),
            scoped: [(
                Domain::Github,
                wt_runtime::Scoped {
                    request: wt_runtime::Request::Refresh,
                    rows: Some(["one".to_owned()].into()),
                },
            )]
            .into(),
        }),
        ClientFrame::Control(Control::Restart {
            reason: "configuration changed".into(),
        }),
        ClientFrame::Control(Control::Shutdown),
        ClientFrame::Control(Control::Status),
    ];
    for frame in frames {
        assert_eq!(round_trip(&frame).await, frame);
    }
}

fn hello(build: &str) -> ServiceHello {
    ServiceHello {
        protocol: TERMINAL_PROTOCOL,
        build: build.into(),
        pid: 7,
        config: "fingerprint".into(),
        clock_epoch: service_stamp(0).epoch(),
        keep_running: false,
        manager: ServiceManager::None,
        started_at_ms: 1_800_000_000_000,
    }
}

/// A refusal from a build that knows nothing of the service it describes
/// still reads, and so does a status without a drain in progress.
#[test]
fn frames_from_a_build_with_fewer_fields_read() {
    let refuse: ServerFrame = serde_json::from_str(r#"{"refuse":{"reason":"no"}}"#).unwrap();
    assert!(matches!(refuse, ServerFrame::Refuse { service: None, .. }));
    let mut status = serde_json::to_value(ServiceStatus {
        hello: hello("b"),
        version: "v".into(),
        boards: 0,
        in_flight: 0,
        stopping: None,
    })
    .unwrap();
    status.as_object_mut().unwrap().remove("stopping");
    let status: ServiceStatus = serde_json::from_value(status).unwrap();
    assert_eq!(status.stopping, None);
}

/// Whether boards use the service does not change its fingerprint; what the
/// engine runs with does.
#[tokio::test]
async fn the_fingerprint_ignores_only_whether_boards_use_the_service() {
    let fixture = crate::test_support::CommandFixture::new().await.unwrap();
    let config = (*fixture.ctx.config).clone();
    let mut enabled = config.clone();
    enabled.service.enabled = !config.service.enabled;
    assert_eq!(config_fingerprint(&config), config_fingerprint(&enabled));
    let mut lingering = config.clone();
    lingering.service.keep_running = !config.service.keep_running;
    assert_ne!(config_fingerprint(&config), config_fingerprint(&lingering));
    fixture.close().await.unwrap();
}

#[tokio::test]
async fn every_server_frame_round_trips() {
    let frames = [
        ServerFrame::Hello(ServiceHello {
            protocol: TERMINAL_PROTOCOL,
            build: "build-a".into(),
            pid: 7,
            config: "fingerprint".into(),
            clock_epoch: service_stamp(0).epoch(),
            keep_running: true,
            manager: ServiceManager::Launchd,
            started_at_ms: 1_800_000_000_000,
        }),
        ServerFrame::Refuse {
            reason: "this terminal is build a; the wt service runs build b".into(),
            service: Some(hello("build-b")),
        },
        ServerFrame::Refuse {
            reason: "the wt service is restarting".into(),
            service: None,
        },
        ServerFrame::Status(ServiceStatus {
            hello: hello("build-a"),
            version: "0.1.100".into(),
            boards: 2,
            in_flight: 1,
            stopping: Some(GoodbyeReason::Restart),
        }),
        ServerFrame::Board(BoardFrame {
            data: None,
            state: SourceState::Failed("Git: offline".into()),
            domains: domains(),
        }),
        ServerFrame::Reply(UiReply::stale("changed since you looked").into()),
        ServerFrame::Goodbye {
            reason: GoodbyeReason::Shutdown,
        },
        ServerFrame::Goodbye {
            reason: GoodbyeReason::Restart,
        },
    ];
    for frame in frames {
        same_json(&round_trip(&frame).await, &frame);
    }
}

/// Every field Model reads survives, the stamps of the service's clock
/// included (a populated board, its own domains and a remote host's).
#[tokio::test]
async fn a_populated_board_round_trips() {
    let mut board = wt_tui::testing::busy_board(20);
    board.host_domains.insert("box".into(), domains());
    board.local_times.insert(1_800_000_000_000, "09:00".into());
    board.pending_views.push(PendingView {
        target: Target::row(Some("box".into()), "@box/one"),
        label: "arming merge".into(),
        phase: PendingPhase::Accepted,
    });
    board.host_errors.insert("box".into(), "unreachable".into());
    board.section_order = vec!["Auth".into(), "Importer".into()];
    let frame = BoardFrame {
        data: Some(Arc::new(board.clone())),
        state: SourceState::Refreshing,
        domains: domains(),
    };
    let ServerFrame::Board(decoded) = round_trip(&ServerFrame::Board(frame.clone())).await else {
        panic!("not a board frame");
    };
    assert_eq!(decoded, frame);
    assert_eq!(decoded.data.as_deref(), Some(&board));
    same_json(&decoded, &frame);
    assert_eq!(
        decoded.domains[&Domain::Git].observed_for("one"),
        service_stamp(30)
    );
    assert_eq!(
        decoded.data.unwrap().host_domains["box"][&Domain::Git].observed_for("one"),
        service_stamp(30)
    );
}

/// The fields `UiReply` keeps off the worker protocol cross this one.
#[tokio::test]
async fn a_reply_carries_every_controller_only_field() {
    let reply = UiReply {
        progress: Some("Connecting…".into()),
        operation_id: Some(11),
        ui_generation: Some(4),
        creation_prepared: Some(CreationPrepared {
            key: "created".into(),
            already_exists: true,
        }),
        creation_placement: Some(CreationPlacementAccepted {
            key: "created".into(),
            placement: wt_tui::CreatePlacement {
                section: Some("Auth".into()),
                after: Some("one".into()),
            },
            accepted_at: service_stamp(99),
        }),
        handoff: Some(handoff()),
        outcome: Some(wt_tui::ReplyOutcome::Accepted(service_stamp(98))),
        ..UiReply::message("Saved")
    };
    let expected = serde_json::to_value(TerminalReply::from(reply.clone())).unwrap();
    let ServerFrame::Reply(decoded) = round_trip(&ServerFrame::Reply(reply.into())).await else {
        panic!("not a reply");
    };
    assert_eq!(serde_json::to_value(&decoded).unwrap(), expected);
    let decoded = UiReply::from(decoded);
    assert_eq!(decoded.progress.as_deref(), Some("Connecting…"));
    assert_eq!(decoded.operation_id, Some(11));
    assert_eq!(decoded.ui_generation, Some(4));
    assert_eq!(decoded.creation_prepared.unwrap().key, "created");
    assert_eq!(
        decoded.creation_placement.unwrap().accepted_at,
        service_stamp(99)
    );
    assert_eq!(decoded.handoff, Some(handoff()));
    assert_eq!(
        decoded.outcome,
        Some(wt_tui::ReplyOutcome::Accepted(service_stamp(98)))
    );
    assert_eq!(decoded.message, "Saved");
}

/// A command whose program, arguments, directory and environment are not
/// UTF-8 arrives byte for byte; UTF-8 text stays readable JSON.
#[tokio::test]
async fn a_handoff_command_that_is_not_utf8_arrives_byte_for_byte() {
    let step = handoff();
    assert_eq!(round_trip(&step).await, step);
    let text = serde_json::to_string(&HandoffStep::Run(wt_tui::HandoffCommand {
        program: "tmux".into(),
        args: vec!["attach".into()],
        cwd: "/work".into(),
        env: Vec::new(),
    }))
    .unwrap();
    assert!(text.contains("\"program\":\"tmux\""), "{text}");
    // A peer that sends no environment pins nothing.
    let bare: HandoffStep =
        serde_json::from_str(r#"{"run":{"program":"tmux","args":[],"cwd":"/work"}}"#).unwrap();
    let HandoffStep::Run(bare) = bare else {
        panic!("not a run step");
    };
    assert!(bare.env.is_empty());
}

#[test]
fn the_config_fingerprint_follows_the_configuration() {
    let dir = tempfile::tempdir().unwrap();
    let raw = toml::from_str(
        "[paths]\nmain_clone='/repo'\nworktree_root='/worktrees'\n[branch]\nprefix='test'\n",
    )
    .unwrap();
    let options = wt_config::LoadOptions::new(dir.path(), dir.path(), Default::default());
    let config = wt_config::Config::from_raw(raw, &options).unwrap();
    let mut changed = config.clone();
    changed.paths.main_clone = "/other".into();
    assert_eq!(
        config_fingerprint(&config),
        config_fingerprint(&config.clone())
    );
    assert_ne!(config_fingerprint(&config), config_fingerprint(&changed));
}

/// Size and cost of the board frame for the 20-row fixture board; run with
/// `cargo test -p wt-app-core --release board_frame_cost -- --ignored --nocapture`.
#[test]
#[ignore = "prints timings; not an assertion"]
fn board_frame_cost() {
    for rows in [20, 60] {
        let frame = ServerFrame::Board(BoardFrame {
            data: Some(Arc::new(wt_tui::testing::busy_board(rows))),
            state: SourceState::Ready,
            domains: domains(),
        });
        let bytes = encode(&frame).unwrap();
        let rounds = 200;
        let start = Instant::now();
        for _ in 0..rounds {
            std::hint::black_box(encode(&frame).unwrap());
        }
        let encoded = start.elapsed() / rounds;
        let start = Instant::now();
        for _ in 0..rounds {
            let line = &bytes[..bytes.len() - 1];
            std::hint::black_box(serde_json::from_slice::<ServerFrame>(line).unwrap());
        }
        let decoded = start.elapsed() / rounds;
        println!(
            "board frame, {rows} rows: {} bytes, encode {:?}, decode {:?}",
            bytes.len(),
            round(encoded),
            round(decoded)
        );
    }
}

fn round(duration: Duration) -> Duration {
    Duration::from_micros(duration.as_micros() as u64)
}
