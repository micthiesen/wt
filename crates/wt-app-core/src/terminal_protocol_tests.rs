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

/// A permission, and beside it a question with a preview and picks.
fn open_prompts() -> Vec<wt_core::prompt::OpenPrompt> {
    use wt_core::prompt::*;
    let permission = OpenPrompt {
        id: "7-1".into(),
        tool: "Bash".into(),
        agent: Some("Explore".into()),
        asked_at: 1_800_000_000_000,
        body: PromptBody::Permission {
            about: Some("Look".into()),
            detail: vec![DetailLine {
                mark: DetailMark::Added,
                text: "ls".into(),
            }],
            asks: vec!["Do you want to proceed?".into()],
            choices: vec![Choice {
                label: "Yes".into(),
                does: ChoiceDoes::Send,
            }],
        },
        open_only: Some("unknown".into()),
    };
    let question = OpenPrompt {
        body: PromptBody::Questions {
            questions: vec![Question {
                header: "Base".into(),
                text: "Which?".into(),
                options: vec![QuestionOption {
                    label: "main".into(),
                    description: "the trunk".into(),
                    preview: Some("a\nb".into()),
                }],
                multi: true,
            }],
        },
        ..permission.clone()
    };
    let plan = OpenPrompt {
        body: PromptBody::Plan {
            plan: "# Plan".into(),
            choices: Vec::new(),
        },
        ..permission.clone()
    };
    vec![permission, question, plan]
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
    HandoffStep::Run(wt_board::HandoffCommand {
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
        ClientFrame::Request {
            id: 8,
            generation: 3,
            action: UiAction::Reorder {
                key: Some("child".into()),
                section: "One".into(),
                down: true,
                step: wt_board::ReorderStep::Cross {
                    unit: "child".into(),
                    rows: vec!["child".into(), "grandchild".into()],
                    units: vec!["first".into(), "child".into()],
                    to: "Two".into(),
                    to_units: vec!["root".into(), "other".into()],
                    meeting: Box::new(wt_board::StackMeeting {
                        rows: vec!["root".into(), "root-child".into()],
                        onto: Some("root".into()),
                    }),
                },
            },
            channel: Channel::User,
        },
        ClientFrame::Request {
            id: 9,
            generation: 3,
            action: UiAction::Reorder {
                key: Some("one".into()),
                section: "One".into(),
                down: false,
                step: wt_board::ReorderStep::Pass {
                    unit: "one".into(),
                    past: "two".into(),
                    units: vec!["two".into(), "one".into()],
                },
            },
            channel: Channel::User,
        },
        ClientFrame::Request {
            id: 10,
            generation: 3,
            action: UiAction::Reorder {
                key: None,
                section: "One".into(),
                down: true,
                step: wt_board::ReorderStep::Section {
                    past: "Two".into(),
                    sections: vec!["One".into(), "Two".into()],
                },
            },
            channel: Channel::User,
        },
        ClientFrame::Request {
            id: 11,
            generation: 3,
            action: UiAction::AnswerPrompt {
                key: Some("one".into()),
                target: wt_board::SessionTarget::Harness,
                seen: wt_board::Seen(open_prompts()[1].seen()),
                answer: wt_core::prompt::PromptAnswer::Questions(vec![
                    wt_core::prompt::QuestionAnswer {
                        options: vec![0],
                        own: Some("dev".into()),
                    },
                ]),
            },
            channel: Channel::User,
        },
        ClientFrame::Cancel { id: 7 },
        ClientFrame::Event(UiEvent {
            operation_id: 9,
            kind: wt_board::UiEventKind::HandoffExited(wt_board::HandoffExit {
                code: Some(110),
                status: "exit status: 110".into(),
                stderr: "tail".into(),
                term: Some("xterm-ghostty".into()),
            }),
        }),
        ClientFrame::Event(UiEvent {
            operation_id: 10,
            kind: wt_board::UiEventKind::CreationBound,
        }),
        ClientFrame::Views(ViewState {
            history: true,
            perf: true,
            perf_continuous: false,
            perf_revision: 4,
            selected: Some(wt_board::SelectedRow {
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
/// still reads.
#[test]
fn frames_from_a_build_with_fewer_fields_read() {
    let refuse: ServerFrame = serde_json::from_str(r#"{"refuse":{"reason":"no"}}"#).unwrap();
    assert!(matches!(refuse, ServerFrame::Refuse { service: None, .. }));
}

#[tokio::test]
async fn every_control_frame_round_trips() {
    let frames = [
        ControlFrame::Hello(ControlHello::new()),
        ControlFrame::Request(Control::Restart {
            reason: "wt was updated".into(),
        }),
        ControlFrame::Request(Control::Shutdown),
        ControlFrame::Request(Control::Replace {
            reason: "wt service restart".into(),
        }),
        ControlFrame::Request(Control::Status),
    ];
    for frame in frames {
        assert_eq!(round_trip(&frame).await, frame);
    }
    let replies = [
        ControlReply::Status(ControlStatus {
            boards: 2,
            in_flight: 1,
            stopping: Some(GoodbyeReason::Restart),
            install_root: Some("/home/a/.local/share/wt".into()),
            ..ControlStatus::of(&hello("build-a"), "0.1.101")
        }),
        ControlReply::Goodbye {
            reason: GoodbyeReason::Restart,
        },
        ControlReply::Refuse {
            reason: "unknown".into(),
        },
    ];
    for reply in replies {
        assert_eq!(round_trip(&reply).await, reply);
    }
}

/// The control surface is read across builds: a hello is recognised by its
/// role whatever else it carries, and a reply or request from another build
/// reads with what it has, ignoring what this build does not know.
#[test]
fn control_frames_from_other_builds_read() {
    let hello: serde_json::Value = serde_json::from_str(
        r#"{"hello":{"role":"control","control_protocol":7,"build":"future","pid":1,"terminal":{"x":1}}}"#,
    )
    .unwrap();
    assert!(is_control_hello(&hello));
    let ControlFrame::Hello(read) = serde_json::from_value(hello).unwrap() else {
        panic!("not a hello");
    };
    assert_eq!((read.control_protocol, read.build.as_str()), (7, "future"));
    // A board's hello names no role.
    let board = serde_json::to_value(ClientFrame::Hello(ClientHello {
        protocol: TERMINAL_PROTOCOL,
        build: "b".into(),
        config: "c".into(),
        starting: true,
        pid: 1,
    }))
    .unwrap();
    assert!(!is_control_hello(&board));
    let restart: ControlFrame =
        serde_json::from_str(r#"{"request":{"restart":{"why":"newer field"}}}"#).unwrap();
    assert_eq!(
        restart,
        ControlFrame::Request(Control::Restart {
            reason: String::new()
        })
    );
    // A newer service: fields this build lacks, a manager and a stopping
    // reason it cannot name, and none of the fields it would add later.
    let status: ControlReply = serde_json::from_str(
        r#"{"status":{"build":"next","pid":9,"started_at_ms":5,"manager":"rc.d","stopping":"upgrade","sessions":3}}"#,
    )
    .unwrap();
    let ControlReply::Status(status) = status else {
        panic!("not a status");
    };
    assert_eq!((status.build.as_str(), status.pid), ("next", 9));
    assert_eq!((status.manager, status.stopping), (None, None));
    assert_eq!(status.install_root, None);
}

/// What two builds exchange before either knows the other's build: a
/// board's hello and the service's hello or refusal, and every control
/// frame. A newer build must still write these as written here, and this
/// build must read them, or a board could not learn that another build
/// serves (and relaunch or restart it) and a control client could not
/// reach a service of another build.
#[test]
fn frames_exchanged_before_the_build_is_known_are_frozen() {
    fn frozen<T: Serialize + serde::de::DeserializeOwned>(value: &T, json: &str) {
        assert_eq!(serde_json::to_string(value).unwrap(), json);
        let read: T = serde_json::from_str(json).unwrap();
        assert_eq!(serde_json::to_string(&read).unwrap(), json);
    }
    frozen(
        &ClientFrame::Hello(ClientHello {
            protocol: 1,
            build: "b".into(),
            config: "c".into(),
            starting: true,
            pid: 1,
        }),
        r#"{"hello":{"protocol":1,"build":"b","config":"c","starting":true,"pid":1}}"#,
    );
    let service = ServiceHello {
        protocol: 1,
        build: "b".into(),
        pid: 7,
        config: "c".into(),
        clock_epoch: 3,
        keep_running: true,
        manager: ServiceManager::Launchd,
        started_at_ms: 5,
    };
    let service_json = r#"{"protocol":1,"build":"b","pid":7,"config":"c","clock_epoch":3,"keep_running":true,"manager":"launchd","started_at_ms":5}"#;
    frozen(
        &ServerFrame::Hello(service.clone()),
        &format!(r#"{{"hello":{service_json}}}"#),
    );
    frozen(
        &ServerFrame::Refuse {
            reason: "r".into(),
            service: Some(service),
        },
        &format!(r#"{{"refuse":{{"reason":"r","service":{service_json}}}}}"#),
    );
    frozen(
        &ServerFrame::Refuse {
            reason: "r".into(),
            service: None,
        },
        r#"{"refuse":{"reason":"r","service":null}}"#,
    );
    frozen(
        &ServerFrame::Goodbye {
            reason: GoodbyeReason::Restart,
        },
        r#"{"goodbye":{"reason":"restart"}}"#,
    );
    frozen(
        &ControlFrame::Hello(ControlHello {
            role: ControlRole::Control,
            control_protocol: 2,
            build: "b".into(),
            pid: 1,
        }),
        r#"{"hello":{"role":"control","control_protocol":2,"build":"b","pid":1}}"#,
    );
    for (request, json) in [
        (Control::Status, r#"{"request":"status"}"#),
        (Control::Shutdown, r#"{"request":"shutdown"}"#),
        (
            Control::Restart { reason: "r".into() },
            r#"{"request":{"restart":{"reason":"r"}}}"#,
        ),
        (
            Control::Replace { reason: "r".into() },
            r#"{"request":{"replace":{"reason":"r"}}}"#,
        ),
    ] {
        frozen(&ControlFrame::Request(request), json);
    }
    frozen(
        &ControlReply::Goodbye {
            reason: GoodbyeReason::Shutdown,
        },
        r#"{"goodbye":{"reason":"shutdown"}}"#,
    );
    frozen(
        &ControlReply::Refuse { reason: "r".into() },
        r#"{"refuse":{"reason":"r"}}"#,
    );
    // A hello this build cannot read (a manager a newer build added) is why
    // a board falls back to the control status, which reads it as absent.
    assert!(
        serde_json::from_str::<ServerFrame>(&format!(
            r#"{{"hello":{}}}"#,
            service_json.replace("launchd", "runit")
        ))
        .is_err()
    );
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
    let mut board = wt_board::testing::busy_board(20);
    board.host_domains.insert("box".into(), domains());
    board.local_times.insert(1_800_000_000_000, "09:00".into());
    board.pending_views.push(PendingView {
        target: Target::row(Some("box".into()), "@box/one"),
        label: "arming merge".into(),
        phase: PendingPhase::Accepted,
    });
    board.host_errors.insert("box".into(), "unreachable".into());
    board.section_order = vec!["Auth".into(), "Importer".into()];
    board.release = wt_board::ReleaseView {
        running: "0.2.38".into(),
        previous: Some("0.2.35".into()),
    };
    board.recent_sections = vec![wt_board::RecentSection {
        name: "Shelf".into(),
        used: "3d ago".into(),
    }];
    board.session_full_permissions.insert("@box/one".into());
    board.rows[0].verification_url = Some("https://relay.example/page/412".into());
    board.rows[0].follows = vec!["QA · t1".into()];
    board.rows[0].owes[0].provided = Some(wt_board::ProvidedView {
        label: "relay #412 deploy-config".into(),
        by: wt_core::provided::ProvidedBy::Person,
        broken: true,
        standing: Some("awaiting fix #436".into()),
        stale: true,
        commands: vec![("fix".into(), "relay fixed-by 412 <fix>".into())],
        note: Some("second attempt never fired".into()),
    });
    board.rows[2].later = Some(wt_core::SetAside::Until("2026-12-28".parse().unwrap()));
    board.rows[1].back_today = true;
    board.today = "2026-12-25".parse().ok();
    board
        .prompts
        .insert(board.rows[1].key.clone(), open_prompts());
    board.rows[0].notes = vec![wt_board::NoteView {
        id: "1765825200000".into(),
        text: "read the other branch first\nthen ask".into(),
        at_ms: 1_765_825_200_000,
    }];
    board.later = vec![wt_board::BoardSection {
        key: format!("{}Auth", wt_board::LATER_PREFIX),
        title: "Auth".into(),
        folded: false,
        rows: vec![2],
    }];
    let id = wt_core::WorktreeId::parse("B4");
    board.rows[0].id = id;
    let hosted = wt_core::HostedWorktreeId::parse("C7@box");
    board.rows[1].host = Some("box".into());
    board.rows[1].hosted_id = hosted.clone();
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
    assert_eq!(decoded.data.as_ref().unwrap().rows[0].id, id);
    assert_eq!(decoded.data.as_ref().unwrap().rows[1].hosted_id, hosted);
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
            placement: wt_board::CreatePlacement {
                section: Some("Auth".into()),
                after: Some("one".into()),
                unfiled: true,
            },
            accepted_at: service_stamp(99),
        }),
        handoff: Some(handoff()),
        outcome: Some(wt_board::ReplyOutcome::Accepted(service_stamp(98))),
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
        Some(wt_board::ReplyOutcome::Accepted(service_stamp(98)))
    );
    assert_eq!(decoded.message, "Saved");
}

/// A command whose program, arguments, directory and environment are not
/// UTF-8 arrives byte for byte; UTF-8 text stays readable JSON.
#[tokio::test]
async fn a_handoff_command_that_is_not_utf8_arrives_byte_for_byte() {
    let step = handoff();
    assert_eq!(round_trip(&step).await, step);
    let text = serde_json::to_string(&HandoffStep::Run(wt_board::HandoffCommand {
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
            data: Some(Arc::new(wt_board::testing::busy_board(rows))),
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

#[tokio::test]
async fn fragmented_frames_are_complete_and_truncation_is_an_error() {
    use tokio::io::AsyncWriteExt;
    let (mut writer, reader) = tokio::io::duplex(16);
    let task = tokio::spawn(async move {
        for byte in encode(&serde_json::json!({"input": "quoted task"})).unwrap() {
            writer.write_all(&[byte]).await.unwrap();
        }
        writer.write_all(b"{\"Hello\":").await.unwrap();
    });
    let mut reader = BufReader::new(reader);
    assert_eq!(
        read::<serde_json::Value, _>(&mut reader).await.unwrap(),
        Some(serde_json::json!({"input": "quoted task"}))
    );
    assert!(read::<serde_json::Value, _>(&mut reader).await.is_err());
    task.await.unwrap();
}
