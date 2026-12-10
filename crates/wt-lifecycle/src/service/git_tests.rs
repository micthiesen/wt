use super::*;
use crate::service::test_support::*;

#[tokio::test]
async fn a_failed_git_command_is_an_answer_raw_and_an_error_checked() {
    let (_scratch, service, _runner, main, _root) = setup().await;
    let cancellation = CancellationToken::new();
    let absent = "refs/heads/absent";

    let raw = service
        .run_git_raw(
            &main,
            ["rev-parse", "--verify", "--quiet", absent],
            &cancellation,
            "probe",
        )
        .await
        .unwrap();
    assert_eq!(raw.status.code(), Some(1));

    let checked = service
        .run_git(
            &main,
            vec![
                OsString::from("rev-parse"),
                "--verify".into(),
                "--quiet".into(),
                absent.into(),
            ],
            &cancellation,
            "probe",
        )
        .await
        .unwrap_err();
    assert!(
        matches!(
            &checked,
            LifecycleError::Process {
                operation: "probe",
                path,
                source: ProcessError::Exit { code: Some(1), .. },
            } if path == &main
        ),
        "{checked:?}"
    );

    let head = service
        .checked_text(&main, ["rev-parse", "HEAD"], &cancellation, "probe")
        .await
        .unwrap();
    assert!(valid_object_id(&head), "{head:?}");
}
