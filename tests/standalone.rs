#![cfg(all(unix, feature = "executor"))]
use playlet::{ExecutionError, Executor, Invocation};
use serde_json::json;
use std::{fs, num::NonZeroU32, os::unix::fs::PermissionsExt};

fn fixture() -> (tempfile::TempDir, Executor) {
    let dir = tempfile::tempdir().unwrap();
    let cli = dir.path().join("openshell");
    fs::write(&cli, include_bytes!("fixtures/openshell")).unwrap();
    fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(dir.path().join("exec.sh"), "cat input").unwrap();
    let mut spec: serde_json::Value =
        serde_json::from_str(include_str!("../examples/echo.json")).unwrap();
    spec["workers"]["demo"]["labels"] = json!({"env":"prod"});
    spec["policies"]["private"] =
        json!({"selector":{"scope":"private"},"requires":{"/providers":[]}});
    spec["workers"]["demo"]["sandbox"]["tasks"]["report"] =
        json!({"program":"/bin/cat","output":"report"});
    let policy = serde_json::from_value::<playlet::policy::Governance>(spec)
        .unwrap()
        .for_worker("demo")
        .unwrap();
    let executor = Executor::new(policy, "demo".into(), NonZeroU32::new(10).unwrap(), cli).unwrap();
    (dir, executor)
}

#[tokio::test]
async fn standalone_host_runs_only_an_admitted_service_and_releases_it() {
    let (dir, executor) = fixture();
    let input = json!({"message":"hello"});
    assert!(matches!(
        executor
            .attempt()
            .execute("missing", "t1", Invocation::Service(&input), |_| {})
            .await,
        Err(ExecutionError::Refused(_))
    ));
    assert!(!dir.path().join("calls").exists());
    let report = executor
        .attempt()
        .execute("echo", "t1", Invocation::Service(&input), |_| {})
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_str(&report.report.outputs()["result"]).unwrap();
    assert_eq!(body, json!({"task_id":"t1","input":input}));
    assert_eq!(
        fs::read_to_string(dir.path().join("calls")).unwrap(),
        "create\nexec\ndelete\n"
    );
}

#[tokio::test]
async fn invocation_labels_cannot_impersonate_an_operator_profile() {
    let (dir, executor) = fixture();
    for (key, value) in [("env", "dev"), ("scope", "private"), ("env=prod", "fake")] {
        let bound = executor
            .clone()
            .constrained(playlet::constraints::Constraints {
                labels: [(key.into(), value.into())].into(),
                ..Default::default()
            })
            .unwrap();
        assert!(matches!(
            bound
                .attempt()
                .execute("echo", "refused", Invocation::Service(&json!({})), |_| {})
                .await,
            Err(ExecutionError::Refused(_))
        ));
    }
    assert!(!dir.path().join("calls").exists());
    let bound = executor
        .constrained(playlet::constraints::Constraints {
            labels: [("env".into(), "prod".into()), ("build".into(), "42".into())].into(),
            ..Default::default()
        })
        .unwrap();
    bound
        .attempt()
        .execute("echo", "ok", Invocation::Service(&json!({})), |_| {})
        .await
        .unwrap();
    let argv = fs::read_to_string(dir.path().join("create-argv")).unwrap();
    assert!(argv.lines().any(|s| s == "--label=env=prod"));
    assert!(argv.lines().any(|s| s == "--label=build=42"));
}

#[tokio::test]
async fn panicking_observer_does_not_lose_the_result_or_cleanup() {
    let (dir, executor) = fixture();
    assert!(
        executor
            .attempt()
            .execute("echo", "t", Invocation::Service(&json!({})), |_| panic!(
                "observer failed"
            ))
            .await
            .is_ok()
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("calls")).unwrap(),
        "create\nexec\ndelete\n"
    );
}

#[test]
fn only_generated_sandbox_name_format_is_accepted_for_cleanup() {
    for value in ["--all", "another-sandbox", "pl-1234", "pl-zzzzzzzzzzzzzzzz"] {
        assert!(serde_json::from_value::<playlet::SandboxId>(json!(value)).is_err());
    }
}

#[tokio::test]
async fn dropping_a_caller_during_dispatch_still_releases_the_sandbox() {
    let (dir, executor) = fixture();
    fs::write(dir.path().join("exec.sh"), "exec sleep 30").unwrap();
    let attempt = tokio::spawn(async move {
        executor
            .attempt()
            .execute("echo", "dropped", Invocation::Service(&json!({})), |_| {})
            .await
    });
    wait_for_call(dir.path(), "exec").await;
    attempt.abort();
    assert!(attempt.await.unwrap_err().is_cancelled());
    wait_for_call(dir.path(), "delete").await;
}

async fn wait_for_call(root: &std::path::Path, operation: &str) {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !fs::read_to_string(root.join("calls"))
            .unwrap_or_default()
            .lines()
            .any(|line| line == operation)
        {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn cleanup_failure_preserves_an_unknown_execution_outcome() {
    let (dir, executor) = fixture();
    fs::write(dir.path().join("exec.sh"), "exit 1").unwrap();
    fs::write(dir.path().join("delete.sh"), "exit 1").unwrap();
    let result = executor
        .attempt()
        .execute("echo", "lost", Invocation::Service(&json!({})), |_| {})
        .await;
    let Err(ExecutionError::Cleanup { outcome, .. }) = result else {
        panic!("{result:?}")
    };
    assert!(matches!(*outcome, Err(playlet::RunError::Unconfirmed(_))));
}

#[tokio::test]
async fn blocked_progress_observer_cannot_hold_the_deletion_request() {
    use std::{sync::mpsc, time::Duration};
    let (dir, executor) = fixture();
    let (resume, waiting) = mpsc::sync_channel::<()>(1);
    let waiting = std::sync::Mutex::new(waiting);
    fs::write(
        dir.path().join("delete.sh"),
        "while [ ! -f observer ]; do sleep 0.01; done",
    )
    .unwrap();
    let marker = dir.path().join("observer");
    let input = json!({});
    let run =
        executor
            .attempt()
            .execute("echo", "blocked", Invocation::Service(&input), move |_| {
                fs::write(&marker, b"ready").unwrap();
                let _ = waiting
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(10));
            });
    let result = tokio::time::timeout(Duration::from_secs(5), run).await;
    let _ = resume.send(());
    assert!(result.unwrap().is_ok());
    assert_eq!(
        fs::read_to_string(dir.path().join("calls")).unwrap(),
        "create\nexec\ndelete\n"
    );
}

#[tokio::test]
async fn progress_frames_and_terminal_report_survive_the_same_stream() {
    let (dir, executor) = fixture();
    let frames = r#"echo 'PLAYLET_PROGRESS building'
echo '{"status":"success","outputs":{},"data":{"exit":0}}'"#;
    fs::write(dir.path().join("exec.sh"), frames).unwrap();
    let (events, mut received) = tokio::sync::mpsc::unbounded_channel();
    let result = executor
        .attempt()
        .execute(
            "report",
            "job",
            Invocation::Service(&json!({"request":42})),
            move |event| {
                if event.starts_with("Workload progress ") {
                    let _ = events.send(event.to_owned());
                }
            },
        )
        .await
        .unwrap();
    assert_eq!(result.report.data(), Some(&json!({"exit":0})));
    let event = tokio::time::timeout(std::time::Duration::from_secs(2), received.recv())
        .await
        .unwrap();
    assert_eq!(event.as_deref(), Some("Workload progress building"));
    assert_eq!(
        fs::read_to_string(dir.path().join("calls")).unwrap(),
        "create\nexec\ndelete\n"
    );
}

#[tokio::test]
async fn adding_an_empty_restriction_keeps_the_earliest_deadline() {
    use playlet::constraints::Constraints;
    let (dir, executor) = fixture();
    let expired = executor
        .constrained(Constraints {
            expires_at: Some(1),
            ..Default::default()
        })
        .unwrap();
    let run = expired
        .constrained(Constraints::default())
        .unwrap()
        .attempt()
        .execute("echo", "expired", Invocation::Service(&json!({})), |_| {})
        .await;
    assert!(matches!(run, Err(ExecutionError::Refused(_))));
    assert!(!dir.path().join("calls").exists());
}
