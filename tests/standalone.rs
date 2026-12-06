#![cfg(all(unix, feature = "executor"))]
use playlet::{ExecutionError, Executor};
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
    let policy = serde_json::from_value(spec).unwrap();
    let executor = Executor::new(policy, "demo".into(), NonZeroU32::new(10).unwrap(), cli).unwrap();
    (dir, executor)
}

#[tokio::test]
async fn standalone_host_runs_only_an_admitted_service_and_releases_it() {
    let (dir, executor) = fixture();
    let input = json!({"message":"hello"});
    assert!(matches!(
        executor.execute("missing", "t1", &input, |_| {}).await,
        Err(ExecutionError::Refused(_))
    ));
    assert!(!dir.path().join("calls").exists());
    let report = executor
        .execute("echo", "t1", &input, |_| {})
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_str(&report.outputs()["result"]).unwrap();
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
            });
        assert!(matches!(
            bound.execute("echo", "refused", &json!({}), |_| {}).await,
            Err(ExecutionError::Refused(_))
        ));
    }
    assert!(!dir.path().join("calls").exists());
    let bound = executor.constrained(playlet::constraints::Constraints {
        labels: [("env".into(), "prod".into()), ("build".into(), "42".into())].into(),
        ..Default::default()
    });
    bound
        .execute("echo", "ok", &json!({}), |_| {})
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
            .execute("echo", "t", &json!({}), |_| panic!("observer failed"))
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
            .execute("echo", "dropped", &json!({}), |_| {})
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
    let result = executor.execute("echo", "lost", &json!({}), |_| {}).await;
    let Err(ExecutionError::Cleanup { outcome, .. }) = result else {
        panic!("{result:?}")
    };
    assert!(matches!(*outcome, Err(ExecutionError::Unconfirmed(_))));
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
    let run = executor.execute("echo", "blocked", &input, move |_| {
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
