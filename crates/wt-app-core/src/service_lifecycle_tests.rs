use super::*;

const MINE: &str = "build-mine";
const OTHER: &str = "build-other";

fn skew(
    board: &str,
    service: &str,
    target: &Target,
    starting: bool,
    same_config: bool,
    manager: ServiceManager,
) -> Skew {
    decide(SkewInput {
        board_build: board,
        service_build: service,
        target,
        starting,
        board_config: "config-a",
        service_config: if same_config { "config-a" } else { "config-b" },
        manager,
    })
}

/// The design's skew list, one row per case.
#[test]
fn the_skew_table() {
    use ServiceManager::{Launchd, None as Unmanaged};
    let dev = Target::Development;
    let installed_mine = Target::Installed(MINE.into());
    let installed_other = Target::Installed(OTHER.into());
    #[rustfmt::skip]
    let rows: &[(&str, &str, &Target, bool, bool, ServiceManager, Skew)] = &[
        // Same build: a starting board restarts only for configuration.
        (MINE, MINE, &dev, true, true, Unmanaged, Skew::Connect),
        (MINE, MINE, &dev, true, false, Unmanaged, Skew::Restart(RestartReason::Configuration)),
        (MINE, MINE, &dev, false, false, Unmanaged, Skew::Connect),
        (MINE, MINE, &installed_other, true, true, Unmanaged, Skew::Connect),
        // Another build, this board is the target: a starting board takes
        // the service over, unless a manager runs it and this is a
        // development binary; a reconnecting one stays away.
        (MINE, OTHER, &dev, true, true, Unmanaged, Skew::Restart(RestartReason::Build)),
        (MINE, OTHER, &installed_mine, true, false, Unmanaged, Skew::Restart(RestartReason::Build)),
        (MINE, OTHER, &installed_mine, true, true, Launchd, Skew::Restart(RestartReason::Build)),
        (MINE, OTHER, &dev, true, true, Launchd, Skew::RefuseManaged { service_build: OTHER.into() }),
        (MINE, OTHER, &dev, false, true, Unmanaged, Skew::OtherBuild),
        (MINE, OTHER, &installed_mine, false, true, Launchd, Skew::OtherBuild),
        // Another build and wt was updated past this board: become the
        // target, starting or not.
        (MINE, OTHER, &installed_other, true, true, Unmanaged, Skew::Reexec { target_build: OTHER.into() }),
        (MINE, OTHER, &installed_other, false, false, Launchd, Skew::Reexec { target_build: OTHER.into() }),
        (MINE, "third", &installed_other, true, true, Unmanaged, Skew::Reexec { target_build: OTHER.into() }),
    ];
    for (board, service, target, starting, same, manager, expected) in rows {
        assert_eq!(
            &skew(board, service, target, *starting, *same, *manager),
            expected,
            "board {board} service {service} target {target:?} starting {starting} same config {same} manager {manager:?}"
        );
    }
}

fn ms(value: u64) -> Duration {
    Duration::from_millis(value)
}

fn retry(next: Next) -> (Duration, bool) {
    match next {
        Next::Retry { after, start } => (after, start),
        other => panic!("expected a retry, got {other:?}"),
    }
}

#[test]
fn backoff_doubles_from_100_ms_to_2_s() {
    let mut reconnect = Reconnect::new(Loss::Stopped, ms(0));
    let waits: Vec<_> = (0..7)
        .map(|n| retry(reconnect.after(Attempt::Absent, ms(n))).0)
        .collect();
    assert_eq!(
        waits,
        [
            ms(100),
            ms(200),
            ms(400),
            ms(800),
            ms(1600),
            ms(2000),
            ms(2000)
        ]
    );
}

/// After a crash the board starts the service at once, and again only
/// after a rest, so a service that cannot start is not spawned in a loop.
#[test]
fn a_crash_starts_the_service_at_once_and_then_rests() {
    let mut reconnect = Reconnect::new(Loss::Crashed, ms(0));
    assert!(retry(reconnect.after(Attempt::Absent, ms(0))).1);
    assert!(!retry(reconnect.after(Attempt::Absent, ms(500))).1);
    assert!(!retry(reconnect.after(Attempt::Busy, ms(10_500))).1);
    assert!(retry(reconnect.after(Attempt::Absent, ms(10_500))).1);
    assert_eq!(
        reconnect.after(Attempt::Answered(Skew::Connect), ms(11_000)),
        Next::Adopt
    );
}

#[test]
fn only_a_board_of_a_managed_service_starts_the_tmux_server() {
    use ServiceManager::{Launchd, None as Unmanaged, Systemd};
    #[rustfmt::skip]
    let rows = [
        (Unmanaged, false, false),
        (Unmanaged, true, false),
        (Launchd, false, true),
        (Launchd, true, false),
        (Systemd, false, true),
        (Systemd, true, false),
    ];
    for (manager, answers, starts) in rows {
        assert_eq!(
            board_starts_tmux(manager, answers),
            starts,
            "{manager:?} {answers}"
        );
    }
    assert!(keeps_running(false, Launchd));
    assert!(!keeps_running(false, Unmanaged));
}

/// After a restart goodbye the board waits for whoever asked, and starts
/// the service itself only once nothing answered for 20 s: longer than the
/// launcher's 15 s boot probe of a freshly installed successor.
#[test]
fn a_restart_waits_for_its_owner_then_starts_the_service() {
    let mut reconnect = Reconnect::new(Loss::Restarting, ms(1_000));
    assert!(!retry(reconnect.after(Attempt::Absent, ms(1_000))).1);
    assert!(!retry(reconnect.after(Attempt::Busy, ms(5_000))).1);
    assert!(!retry(reconnect.after(Attempt::Absent, ms(16_000))).1);
    assert!(!retry(reconnect.after(Attempt::Absent, ms(20_999))).1);
    assert!(retry(reconnect.after(Attempt::Absent, ms(21_000))).1);
    assert!(!retry(reconnect.after(Attempt::Absent, ms(22_000))).1);
    assert_eq!(
        reconnect.after(Attempt::Answered(Skew::Connect), ms(22_500)),
        Next::Adopt
    );
}

/// A stopped service is never started by a board; a later start brings
/// the board back.
#[test]
fn a_stopped_service_is_never_started_but_is_adopted_when_back() {
    let mut reconnect = Reconnect::new(Loss::Stopped, ms(0));
    assert_eq!(
        reconnect.notice(),
        "the wt service was stopped (wt service start)"
    );
    for at in [0, 10_000, 60_000, 600_000] {
        assert!(!retry(reconnect.after(Attempt::Absent, ms(at))).1);
    }
    assert_eq!(
        reconnect.after(Attempt::Answered(Skew::Connect), ms(600_100)),
        Next::Adopt
    );
}

/// A reconnecting board that is no longer the build `wt` starts becomes
/// it; one that is stays away from another build.
#[test]
fn another_build_leaves_the_board_disconnected_or_relaunches_it() {
    for loss in [Loss::Crashed, Loss::Restarting, Loss::Stopped] {
        let mut reconnect = Reconnect::new(loss, ms(0));
        assert_eq!(
            reconnect.after(Attempt::Answered(Skew::OtherBuild), ms(10)),
            Next::Stay("the wt service runs another build; restart wt")
        );
        assert!(matches!(
            reconnect.after(
                Attempt::Answered(Skew::Reexec {
                    target_build: OTHER.into()
                }),
                ms(20)
            ),
            Next::Relaunch(text) if text.contains("updated")
        ));
    }
}

#[test]
fn reconcile_restarts_only_a_service_of_this_install_on_another_build() {
    let root = "/home/a/.local/share/wt";
    assert_eq!(
        reconcile("new", Some(root), false, "new", root),
        Reconcile::Current
    );
    assert_eq!(
        reconcile("old", Some(root), false, "new", root),
        Reconcile::Restart {
            from: "old".into(),
            to: "new".into()
        }
    );
    // Restarting a development binary or another install's service would
    // run that again, not the installed build.
    assert_eq!(
        reconcile("dev", None, false, "new", root),
        Reconcile::NotThisInstall
    );
    assert_eq!(
        reconcile("old", Some("/elsewhere"), false, "new", root),
        Reconcile::NotThisInstall
    );
    // One already on its way out is started on the new build by whoever
    // starts it next.
    assert_eq!(
        reconcile("old", Some(root), true, "new", root),
        Reconcile::Stopping
    );
}

#[test]
fn an_idle_service_leaves_after_the_linger_unless_kept() {
    let linger = Duration::from_secs(30);
    let mut idle = Idle::default();
    assert!(!idle.observe(true, 0, 0, ms(0), linger));
    assert!(!idle.observe(true, 0, 0, ms(120_000), linger));
    let mut idle = Idle::default();
    assert!(!idle.observe(false, 1, 0, ms(0), linger));
    assert!(!idle.observe(false, 0, 0, ms(1_000), linger));
    assert!(!idle.observe(false, 0, 0, ms(30_999), linger));
    // Work in flight holds it, and the linger starts again after.
    assert!(!idle.observe(false, 0, 2, ms(31_000), linger));
    assert!(!idle.observe(false, 0, 0, ms(32_000), linger));
    assert!(!idle.observe(false, 0, 0, ms(61_999), linger));
    assert!(idle.observe(false, 0, 0, ms(62_000), linger));
    // A board that comes and goes restarts it too.
    let mut idle = Idle::default();
    assert!(!idle.observe(false, 0, 0, ms(0), linger));
    assert!(!idle.observe(false, 1, 0, ms(29_000), linger));
    assert!(!idle.observe(false, 0, 0, ms(30_000), linger));
    assert!(idle.observe(false, 0, 0, ms(60_000), linger));
}

#[test]
fn a_service_leaves_when_its_files_are_no_longer_its_own() {
    let bound = (1, 42);
    let footing = |socket, state_dir| Footing { socket, state_dir };
    assert_eq!(lost_footing(footing(Some(bound), true), bound), None);
    assert_eq!(
        lost_footing(footing(Some(bound), false), bound),
        Some("its state directory is gone")
    );
    assert_eq!(
        lost_footing(footing(None, true), bound),
        Some("its socket was removed")
    );
    assert_eq!(
        lost_footing(footing(Some((1, 43)), true), bound),
        Some("its socket path now names another socket")
    );
}
