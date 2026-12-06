#![cfg(all(unix, feature = "executor"))]
use playlet::{ExecutionError, Executor};
use serde_json::json;
use std::{fs, num::NonZeroU32, os::unix::fs::PermissionsExt};

#[tokio::test]
async fn standalone_host_runs_only_an_admitted_service_and_releases_it() {
    let dir = tempfile::tempdir().unwrap();
    let cli = dir.path().join("openshell");
    fs::write(&cli, include_bytes!("fixtures/openshell")).unwrap();
    fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(dir.path().join("exec.sh"), "cat input").unwrap();
    let policy = serde_json::from_str(include_str!("../examples/echo.json")).unwrap();
    let executor = Executor::new(policy, "demo".into(), NonZeroU32::new(10).unwrap(), cli).unwrap();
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
