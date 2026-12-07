#![cfg(unix)]

use playlet::{
    ExecutionError, Executor, ImageCommand, Invocation, SandboxId, WorkloadProgress, Workspace,
    WorkspaceExport,
};
use serde_json::{Value, json};
use std::{fs, num::NonZeroU32, os::unix::fs::PermissionsExt, path::Path, process::Command};

fn executable(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

#[tokio::test]
async fn rejected_image_output_leaves_a_retryable_workspace() {
    if let Some(root) = std::env::var_os("PLAYLET_TEST_GATEWAY") {
        exercise_recovery(Path::new(&root)).await;
        return;
    }
    // An isolated process owns the image tool environment for this scenario.
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    executable(
        &root.join("openshell"),
        include_str!("../../tests/fixtures/openshell"),
    );
    executable(
        &root.join("export"),
        "#!/bin/sh\ntouch \"$PLAYLET_TEST_GATEWAY/exported\"\nprintf fixture",
    );
    executable(&root.join("pack"), "#!/bin/sh\ncat");
    let outcome = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "rejected_image_output_leaves_a_retryable_workspace",
            "--nocapture",
        ])
        .env("PLAYLET_TEST_GATEWAY", root)
        .env("PLAYLET_NATIVE_GUEST", env!("CARGO_BIN_EXE_playlet-task"))
        .env("PLAYLET_CRANE", root.join("export"))
        .env("PLAYLET_ROOTFS_TOOL", root.join("pack"))
        .status()
        .unwrap();
    assert!(outcome.success());
}

async fn exercise_recovery(root: &Path) {
    let mut policy: Value = serde_json::from_str(include_str!("../../examples/echo.json")).unwrap();
    let sandbox = &mut policy["workers"]["demo"]["sandbox"];
    sandbox["source"] = json!("registered_image");
    sandbox["tasks"]["echo"]["program"] = json!("/playlet-task");
    let image = format!("test/app@sha256:{}", "a".repeat(64));
    let registration = json!({"handle":"job","image":image,"program":"/bin/cat","workdir":"/"});
    let command: ImageCommand = serde_json::from_value(registration.clone()).unwrap();
    let variables = json!({"task":{"program":"/other"}, "image":"unregistered"});
    let invocation = |workspace| Invocation::Image {
        command: &command,
        variables: Some(&variables),
        workspace,
        progress: WorkloadProgress::Forwarded,
    };
    let executor = Executor::new(
        serde_json::from_value(policy).unwrap(),
        "demo".into(),
        NonZeroU32::new(5).unwrap(),
        root.join("openshell"),
        playlet::GatewayTarget::new("https://gateway.local", "default").unwrap(),
    )
    .unwrap();
    let unbound = executor
        .attempt()
        .execute("echo", "unbound", Invocation::Service(&variables), |_| {})
        .await;
    assert!(matches!(unbound, Err(ExecutionError::Refused(_))));
    check_image_admission(&registration, root);
    let old = b"old".to_vec().try_into().unwrap();
    let workspace = Workspace {
        restore: Some(&old),
        export: WorkspaceExport::Archive,
    };
    const VALID: &str =
        "echo PLAYLET_STATE bmV3; echo 'PLAYLET_RESULT {\"status\":\"success\",\"outputs\":{}}'";
    #[derive(Debug)]
    enum Expected {
        TransportFailure,
        InvalidOutput,
        Checkpoint,
    }
    use Expected::{Checkpoint, InvalidOutput, TransportFailure};
    for (script, expected) in [
        ("exit 1", TransportFailure),
        (
            "echo PLAYLET_STATE bmV3; echo 'PLAYLET_RESULT {}'",
            InvalidOutput,
        ),
        (
            "echo PLAYLET_STATE '!'; echo 'PLAYLET_RESULT {\"status\":\"success\",\"outputs\":{}}'",
            InvalidOutput,
        ),
        (
            "echo 'PLAYLET_RESULT {\"status\":\"success\",\"outputs\":{}}'; echo PLAYLET_STATE bmV3",
            InvalidOutput,
        ),
        (VALID, Checkpoint),
    ] {
        fs::write(root.join("image.sh"), script).unwrap();
        let result = executor
            .attempt()
            .execute("echo", "resume", invocation(workspace), |_| {})
            .await;
        match (expected, result) {
            (Checkpoint, Ok(output)) => assert_eq!(output.checkpoint.unwrap().as_bytes(), b"new"),
            (TransportFailure, Err(ExecutionError::Run(playlet::RunError::Unconfirmed(_))))
            | (InvalidOutput, Err(ExecutionError::Run(playlet::RunError::Output(_)))) => {}
            (expected, actual) => panic!("script {script}: expected {expected:?}, got {actual:?}"),
        }
        let sent: Value = serde_json::from_slice(&fs::read(root.join("input")).unwrap()).unwrap();
        assert_eq!(sent["input"]["variables"], variables);
        assert_eq!(sent["input"]["task"]["program"], "/bin/cat");
        assert_eq!(sent["input"]["progress"], "forwarded");
        assert_eq!(
            sent["input"]["workspace"],
            json!({"restore":"b2xk","export":"archive"})
        );
    }
    // Persist just the address before dispatch. Reconcile a dropped deletion
    // acknowledgement without dispatching the image command a second time.
    let attempt = executor.attempt();
    let address = serde_json::to_string(attempt.sandbox_id()).unwrap();
    fs::write(root.join("delete.sh"), "exit 1").unwrap();
    let error = attempt
        .execute("echo", "lost-ack", invocation(workspace), |_| {})
        .await
        .unwrap_err();
    let ExecutionError::Cleanup {
        task_id,
        sandbox,
        outcome,
        ..
    } = error
    else {
        panic!("{error}")
    };
    assert_eq!(task_id, "lost-ack");
    let saved: SandboxId = serde_json::from_str(&address).unwrap();
    assert_eq!(saved, sandbox);
    assert_eq!(
        outcome
            .unwrap()
            .checkpoint
            .as_ref()
            .map(playlet::CheckpointArchive::as_bytes),
        Some(b"new".as_slice())
    );
    assert_eq!(
        fs::read_to_string(root.join("name")).unwrap().trim(),
        saved.as_str()
    );
    fs::write(root.join("delete.sh"), "exit 0").unwrap();
    executor.request_deletion(&saved).await.unwrap();
    fs::write(
        root.join("image.sh"),
        r#"exec "$PLAYLET_NATIVE_GUEST" "$1" < input"#,
    )
    .unwrap();
    for (variables, expected) in [
        (Some(&variables), variables.to_string()),
        (None, String::new()),
        (Some(&Value::Null), "null".to_owned()),
    ] {
        let invocation = Invocation::Image {
            command: &command,
            variables,
            workspace: Workspace::default(),
            progress: WorkloadProgress::Forwarded,
        };
        let outcome = executor
            .attempt()
            .execute("echo", "fresh", invocation, |_| {})
            .await
            .unwrap();
        assert_eq!(outcome.report.outputs()["stdout"], expected);
        assert_eq!(outcome.report.outputs()["handle"], "job");
        assert_eq!(outcome.report.outputs()["image"], image);
        assert!(outcome.checkpoint.is_none());
    }
    let sent: Value = serde_json::from_slice(&fs::read(root.join("input")).unwrap()).unwrap();
    // A fresh invocation sends no workspace at all.
    assert!(sent["input"].get("workspace").is_none());
    let calls = fs::read_to_string(root.join("calls")).unwrap();
    assert_eq!(calls.lines().filter(|call| *call == "delete").count(), 10);
}

fn check_image_admission(registration: &Value, root: &Path) {
    for (key, invalid) in [
        ("image", json!("another:tag")),
        ("program", json!("")),
        ("args", json!(["bad\0arg"])),
        ("env", json!({"a=b": "private-value"})),
        ("workdir", json!("relative")),
    ] {
        let mut request = registration.clone();
        request[key] = invalid;
        let error = serde_json::from_value::<ImageCommand>(request)
            .err()
            .expect(key);
        assert!(!error.to_string().contains("private-value"));
    }
    assert!(!root.join("exported").exists() && !root.join("name").exists());
}
