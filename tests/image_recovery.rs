#![cfg(all(unix, feature = "executor"))]

use playlet::{ExecutionError, Executor, SandboxId, Workspace};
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
    executable(&root.join("openshell"), include_str!("fixtures/openshell"));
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
        .env("PLAYLET_CRANE", root.join("export"))
        .env("PLAYLET_ROOTFS_TOOL", root.join("pack"))
        .status()
        .unwrap();
    assert!(outcome.success());
}

async fn exercise_recovery(root: &Path) {
    let mut policy: Value = serde_json::from_str(include_str!("../examples/echo.json")).unwrap();
    let sandbox = &mut policy["workers"]["demo"]["sandbox"];
    sandbox["source"] = json!("registered_image");
    sandbox["tasks"]["echo"]["program"] = json!("/playlet-task");
    let image = format!("test/app@sha256:{}", "a".repeat(64));
    let input =
        json!({"handle":"job", "task":{"image":image,"command":["/app/run"], "workdir":"/app"}});
    let executor = Executor::new(
        serde_json::from_value(policy).unwrap(),
        "demo".into(),
        NonZeroU32::new(5).unwrap(),
        root.join("openshell"),
    )
    .unwrap();
    let unbound = executor.execute("echo", "unbound", &input, |_| {}).await;
    assert!(matches!(unbound, Err(ExecutionError::Refused(_))));
    let executor = executor.with_image(&image, &[]).unwrap();
    check_image_admission(&executor, &input, root).await;
    let workspace = Workspace {
        restore: b"old",
        capture: true,
    };
    const VALID: &str =
        "echo PLAYLET_STATE bmV3; echo 'PLAYLET_RESULT {\"status\":\"success\",\"outputs\":{}}'";
    for (script, cleanup, ok) in [
        ("exit 1", "exit 0", false),
        (
            "echo PLAYLET_STATE bmV3; echo 'PLAYLET_RESULT {}'",
            "exit 0",
            false,
        ),
        (
            "echo PLAYLET_STATE '!'; echo 'PLAYLET_RESULT {\"status\":\"success\",\"outputs\":{}}'",
            "exit 0",
            false,
        ),
        (VALID, "exit 0", true),
    ] {
        fs::write(root.join("image.sh"), script).unwrap();
        fs::write(root.join("delete.sh"), cleanup).unwrap();
        let result = executor
            .execute_with_workspace("echo", "resume", &input, workspace, |_| {})
            .await;
        if ok {
            let output = result.unwrap();
            assert_eq!(output.checkpoint.as_deref(), Some(b"new".as_slice()));
        } else {
            assert!(matches!(
                result,
                Err(ExecutionError::Unconfirmed(_) | ExecutionError::Output(_))
            ));
        }
        let sent: Value = serde_json::from_slice(&fs::read(root.join("input")).unwrap()).unwrap();
        assert_eq!(sent["checkpoint"], json!({"archive":"b2xk","save":true}));
    }
    // Persist just the address before dispatch. Reconcile a dropped deletion
    // acknowledgement without dispatching the image command a second time.
    let attempt = executor.attempt();
    let address = serde_json::to_string(attempt.sandbox_id()).unwrap();
    fs::write(root.join("delete.sh"), "exit 1").unwrap();
    let error = attempt
        .execute("echo", "lost-ack", &input, workspace, |_| {})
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
        outcome.unwrap().checkpoint.as_deref(),
        Some(b"new".as_slice())
    );
    assert_eq!(
        fs::read_to_string(root.join("name")).unwrap().trim(),
        saved.as_str()
    );
    fs::write(root.join("delete.sh"), "exit 0").unwrap();
    executor.request_deletion(&saved).await.unwrap();
    executor
        .execute("echo", "fresh", &input, |_| {})
        .await
        .unwrap();
    let sent: Value = serde_json::from_slice(&fs::read(root.join("input")).unwrap()).unwrap();
    assert!(sent.get("checkpoint").is_none());
    let calls = fs::read_to_string(root.join("calls")).unwrap();
    assert_eq!(calls.lines().filter(|call| *call == "delete").count(), 7);
}

async fn check_image_admission(executor: &Executor, input: &Value, root: &Path) {
    for (key, invalid) in [
        ("image", json!("another:tag")),
        ("command", json!([])),
        ("command", json!(["/app/run", "bad\0arg"])),
        ("env", json!(["malformed-private-value"])),
        ("env", json!(["=value"])),
        ("workdir", json!("")),
    ] {
        let mut request = input.clone();
        request["task"][key] = invalid;
        let result = executor.execute("echo", "rejected", &request, |_| {}).await;
        assert!(matches!(result, Err(ExecutionError::Refused(_))), "{key}");
        assert!(
            !result
                .unwrap_err()
                .to_string()
                .contains("malformed-private-value")
        );
    }
    assert!(!root.join("exported").exists() && !root.join("name").exists());
}
