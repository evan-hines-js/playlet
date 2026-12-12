#![cfg(all(unix, feature = "executor"))]
#[path = "fixtures/supervisor.rs"]
mod supervisor;
use playlet::{ExecutionError, Executor, Invocation, RunError};
use serde_json::{Value, json};
use std::{fs, num::NonZeroU32, os::unix::fs::PermissionsExt};

fn fixture() -> (tempfile::TempDir, Executor) {
    fixture_with(|_| {})
}

fn fixture_with(configure: impl FnOnce(&mut Value)) -> (tempfile::TempDir, Executor) {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    supervisor::start(dir.path());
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
    configure(&mut spec);
    let policy = serde_json::from_value::<playlet::policy::Governance>(spec)
        .unwrap()
        .for_worker("demo")
        .unwrap();
    let executor = Executor::new(
        policy,
        "demo".into(),
        NonZeroU32::new(10).unwrap(),
        cli,
        playlet::GatewayTarget::new("https://gateway.local", "default").unwrap(),
    )
    .unwrap();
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
async fn gateway_receives_the_narrowed_policy_and_operator_command() {
    let (dir, executor) = fixture_with(|spec| {
        let profile = &mut spec["workers"]["demo"];
        profile["additional"] = json!({"/providers":[]});
        let sandbox = &mut profile["sandbox"];
        sandbox["providers"] = json!(["registry"]);
        sandbox["policy"]["network_policies"] = json!({"build":{}, "publish":{}});
        sandbox["tasks"]["echo"]["args"] = json!(["--file", "job input"]);
        sandbox["approval_mode"] = json!("manual");
    });
    let executor = executor
        .constrained(playlet::constraints::Constraints {
            policies: vec![(
                "job".into(),
                json!({"version":1, "network_policies":{"build":{}}}),
            )],
            ..Default::default()
        })
        .unwrap();
    let caller = json!({"program":"/other","args":["--override"],"providers":["registry"]});
    executor
        .attempt()
        .execute("echo", "job", Invocation::Service(&caller), |_| {})
        .await
        .unwrap();

    let root = dir.path();
    let policy: Value =
        serde_json::from_slice(&fs::read(root.join("policy.json")).unwrap()).unwrap();
    assert_eq!(policy["network_policies"], json!({"build":{}}));
    let create = fs::read_to_string(root.join("create-argv")).unwrap();
    for flag in [
        "--no-auto-providers",
        "--restart-policy=never",
        "--approval-mode=manual",
    ] {
        assert!(create.lines().any(|arg| arg == flag), "{flag}");
    }
    assert!(!create.lines().any(|arg| arg.starts_with("--provider=")));
    let exec = fs::read_to_string(root.join("argv")).unwrap();
    assert_eq!(exec, "exec '/bin/cat' '--file' 'job input'");
    let body: Value = serde_json::from_slice(&fs::read(root.join("input")).unwrap()).unwrap();
    assert_eq!(body["input"], caller);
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
fn registered_gateway_endpoint_preserves_credential_lookup_and_rejects_ambiguous_scope() {
    use playlet::GatewayTarget;
    let scoped = GatewayTarget::new("https://gateway.local:443/team/", "team-a").unwrap();
    assert_eq!(scoped.endpoint(), "https://gateway.local:443/team");
    for endpoint in [
        "",
        "gateway-alias",
        "https://user:pass@gw",
        "https://gw/?token=secret",
        "https://gw/#fragment",
    ] {
        assert!(GatewayTarget::new(endpoint, "default").is_err());
    }
    for workspace in ["", "a--b", "team/a", "-a", "a-"] {
        assert!(GatewayTarget::new(scoped.endpoint(), workspace).is_err());
    }
}

#[tokio::test]
async fn recovery_address_binds_every_gateway_call_and_refuses_foreign_targets() {
    let (dir, executor) = fixture();
    let attempt = executor.attempt();
    let receipt = serde_json::to_value(attempt.sandbox_id()).unwrap();
    attempt
        .execute("echo", "bound", Invocation::Service(&json!({})), |_| {})
        .await
        .unwrap();
    for (field, value) in [
        ("endpoint", "https://elsewhere.local"),
        ("workspace", "other"),
    ] {
        let mut foreign = receipt.clone();
        foreign["target"][field] = json!(value);
        assert!(
            executor
                .request_deletion(&serde_json::from_value(foreign).unwrap())
                .await
                .is_err()
        );
    }
    for name in ["--all", "another-sandbox", "pl-1234", "pl-zzzzzzzzzzzzzzzz"] {
        let mut bad = receipt.clone();
        bad["name"] = json!(name);
        assert!(serde_json::from_value::<playlet::SandboxId>(bad).is_err());
    }
    executor
        .request_deletion(&serde_json::from_value(receipt).unwrap())
        .await
        .unwrap();
    let targets = fs::read_to_string(dir.path().join("targets")).unwrap();
    let expected = ["create", "get", "ssh-proxy", "delete", "delete"]
        .map(|op| format!("{op} https://gateway.local default"));
    assert_eq!(targets.lines().collect::<Vec<_>>(), expected);
}

#[test]
fn admission_receipt_contains_only_public_evidence() {
    let (_dir, executor) = fixture_with(|spec| {
        spec["workers"]["demo"]["labels"]["team"] = json!("private-marker");
        let sandbox = &mut spec["workers"]["demo"]["sandbox"];
        sandbox["environment"] = json!({"TOKEN":"private-marker"});
        sandbox["tasks"]["echo"]["args"] = json!(["private-marker"]);
        sandbox["driver_config"] = json!({"key":"private-marker"});
        sandbox["policy"]["network_policies"] = json!({"private-marker":{}});
    });
    let preview = executor.policy_preview().unwrap();
    assert_eq!(preview["labels"]["team"], "private-marker");
    assert_eq!(
        preview["policy"]["network_policies"]["private-marker"],
        json!({})
    );
    assert!(preview.get("environment").is_none());
    let receipt = executor.policy_assignments().unwrap();
    assert_eq!(receipt.labels()["team"], "private-marker");
    assert!(
        receipt
            .programs()
            .any(|entry| entry == ("echo", "/bin/cat"))
    );
    assert!(!format!("{receipt:?}").contains("private-marker"));
    assert_eq!(
        serde_json::to_value(receipt).unwrap(),
        json!({"profile":"demo","isolation":"vm","decisions":{},"expires_at":null})
    );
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

async fn wait_for_file(root: &std::path::Path, name: &str) {
    let path = root.join(name);
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !path.exists() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
}

#[derive(Debug, Clone, Copy)]
enum Operation {
    ProvisionFailure,
    TransportFailure,
    InvalidReport,
    FailedTask,
    SuccessfulTask,
}

async fn simulate_lifecycle(operation: Operation, deletion_acknowledged: bool) {
    let (dir, executor) = fixture();
    let root = dir.path();
    let script = match operation {
        Operation::ProvisionFailure => {
            fs::write(root.join("create.sh"), "exit 1").unwrap();
            "exit 99"
        }
        Operation::TransportFailure => {
            fs::write(root.join("no-receipt"), "").unwrap();
            "exit 1"
        }
        Operation::InvalidReport => "echo '{}'",
        Operation::FailedTask => {
            r#"echo '{"status":"failure","message":"declined","outputs":{"attempt":"1"}}'"#
        }
        Operation::SuccessfulTask => r#"echo '{"status":"success","outputs":{"attempt":"1"}}'"#,
    };
    fs::write(root.join("exec.sh"), script).unwrap();
    if !deletion_acknowledged {
        fs::write(root.join("delete.sh"), "exit 1").unwrap();
    }

    let attempt = executor.attempt();
    let id = attempt.sandbox_id().clone();
    let result = attempt
        .execute("report", "job", Invocation::Service(&json!({})), |_| {})
        .await;
    let outcome = match (deletion_acknowledged, result) {
        (true, Ok(output)) => Ok(output),
        (true, Err(ExecutionError::Run(error))) => Err(error),
        (
            false,
            Err(ExecutionError::Cleanup {
                task_id,
                sandbox,
                outcome,
                ..
            }),
        ) => {
            assert_eq!(task_id, "job");
            assert_eq!(sandbox, id);
            fs::write(root.join("delete.sh"), "exit 0").unwrap();
            executor.request_deletion(&id).await.unwrap();
            *outcome
        }
        (_, result) => {
            panic!("{operation:?}, deletion acknowledgement {deletion_acknowledged}: {result:?}")
        }
    };
    match (operation, outcome) {
        (Operation::ProvisionFailure, Err(RunError::Provision(_)))
        | (Operation::TransportFailure, Err(RunError::Unconfirmed(_)))
        | (Operation::InvalidReport, Err(RunError::Output(_))) => {}
        (Operation::FailedTask | Operation::SuccessfulTask, Ok(output)) => {
            assert_eq!(output.report.outputs()["attempt"], "1");
            assert_eq!(
                output.report.failure_message(),
                matches!(operation, Operation::FailedTask).then_some("declined")
            );
        }
        (_, outcome) => panic!("{operation:?}: {outcome:?}"),
    }
    let mut calls = vec!["create"];
    if !matches!(operation, Operation::ProvisionFailure) {
        calls.push("exec");
    }
    calls.push("delete");
    if !deletion_acknowledged {
        calls.push("delete");
    }
    assert_eq!(
        fs::read_to_string(root.join("calls"))
            .unwrap()
            .lines()
            .collect::<Vec<_>>(),
        calls
    );
}

#[tokio::test]
async fn deletion_acknowledgement_preserves_each_execution_outcome() {
    for operation in [
        Operation::ProvisionFailure,
        Operation::TransportFailure,
        Operation::InvalidReport,
        Operation::FailedTask,
        Operation::SuccessfulTask,
    ] {
        for acknowledged in [true, false] {
            simulate_lifecycle(operation, acknowledged).await;
        }
    }
}

#[tokio::test]
async fn deadline_during_execution_returns_an_unknown_outcome_and_deletes_once() {
    use tokio::time::{self, Duration};
    let (dir, executor) = fixture();
    fs::write(dir.path().join("exec.sh"), "exec sleep 30").unwrap();
    let task = tokio::spawn(async move {
        executor
            .attempt()
            .execute("echo", "deadline", Invocation::Service(&json!({})), |_| {})
            .await
    });
    wait_for_call(dir.path(), "exec").await;
    // Advance only after the simulated gateway has accepted dispatch. Use real
    // time for the cleanup subprocess and the independent test watchdog.
    time::pause();
    time::advance(Duration::from_secs(11)).await;
    time::resume();
    let result = time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        result,
        Err(ExecutionError::Run(RunError::Unconfirmed(_)))
    ));
    assert_eq!(
        fs::read_to_string(dir.path().join("calls")).unwrap(),
        "create\nexec\ndelete\n"
    );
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
            expires_at: Some(playlet::UnixSeconds::new(1)),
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

#[tokio::test]
async fn service_session_admits_once_and_reuses_the_workspace_between_commands() {
    let (dir, executor) = fixture();
    fs::write(
        dir.path().join("exec.sh"),
        "if test -f previous; then cat previous; else cat input; fi; cp input previous",
    )
    .unwrap();
    let answer = executor
        .attempt()
        .with_service(
            "echo",
            "session",
            |_| {},
            |session| async move {
                let timeout = NonZeroU32::new(2).unwrap();
                let a = session.execute("first", &json!(1), timeout).await?;
                let b = session.execute("second", &json!(2), timeout).await?;
                Ok((
                    a.report.outputs()["result"].clone(),
                    b.report.outputs()["result"].clone(),
                ))
            },
        )
        .await
        .unwrap();
    assert_eq!(answer.0, answer.1);
    assert_eq!(
        serde_json::from_str::<Value>(&answer.1).unwrap()["task_id"],
        "first"
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("calls")).unwrap(),
        "create\nexec\nexec\ndelete\n"
    );
}

#[tokio::test]
async fn concurrent_commands_join_inside_one_admitted_workspace() {
    let (dir, executor) = fixture();
    fs::write(
        dir.path().join("exec.sh"),
        r#"
        if mkdir started; then
            while ! test -f released; do sleep 0.05; done
            echo joined
        else
            touch released
            echo released
        fi
    "#,
    )
    .unwrap();
    let mut answers = executor
        .attempt()
        .with_service(
            "echo",
            "session",
            |_| {},
            |session| async move {
                let limit = NonZeroU32::new(5).unwrap();
                let (a, b) = tokio::try_join!(
                    session.execute("a", &Value::Null, limit),
                    session.execute("b", &Value::Null, limit),
                )?;
                Ok([
                    a.report.outputs()["result"].trim().to_owned(),
                    b.report.outputs()["result"].trim().to_owned(),
                ])
            },
        )
        .await
        .unwrap();
    answers.sort();
    assert_eq!(answers, ["joined", "released"]);
    assert_eq!(
        fs::read_to_string(dir.path().join("calls")).unwrap(),
        "create\nexec\nexec\ndelete\n"
    );
}

#[tokio::test]
async fn confirmed_cancellation_only_stops_the_requested_command() {
    let (dir, executor) = fixture();
    let workspace = dir.path().to_owned();
    fs::write(
        workspace.join("exec.sh"),
        "if mkdir first; then exec sleep 30; fi; echo next",
    )
    .unwrap();
    let result = executor
        .attempt()
        .with_service(
            "echo",
            "session",
            |_| {},
            move |session| async move {
                let limit = NonZeroU32::new(5).unwrap();
                let result = session
                    .execute_until(
                        "first",
                        &Value::Null,
                        limit,
                        wait_for_file(&workspace, "first"),
                    )
                    .await;
                assert!(matches!(result, Err(RunError::CommandCanceled)));
                let next = session.execute("second", &Value::Null, limit).await?;
                Ok(next.report.outputs()["result"].trim().to_owned())
            },
        )
        .await
        .unwrap();
    assert_eq!(result, "next");
}

#[tokio::test]
async fn a_concurrent_success_cannot_reopen_a_session_after_a_lost_receipt() {
    let (dir, executor) = fixture();
    let workspace = dir.path().to_owned();
    fs::write(
        workspace.join("exec.sh"),
        r#"
        if mkdir first; then exec sleep 30; fi
        touch second
        while ! test -f release; do sleep 0.05; done
        echo done
    "#,
    )
    .unwrap();
    let outcome = executor
        .attempt()
        .with_service(
            "echo",
            "session",
            |_| {},
            move |session| async move {
                let limit = NonZeroU32::new(5).unwrap();
                let mut first = Box::pin(session.execute("first", &Value::Null, limit));
                let mut second = Box::pin(session.execute("second", &Value::Null, limit));
                tokio::select! {
                    result = &mut first => panic!("first finished before release: {result:?}"),
                    () = wait_for_file(&workspace, "first") => {}
                }
                tokio::select! {
                    result = &mut second => panic!("second finished before release: {result:?}"),
                    () = wait_for_file(&workspace, "second") => {}
                }
                drop(first);
                fs::write(workspace.join("release"), "").unwrap();
                second.await?;
                assert!(matches!(
                    session.execute("third", &Value::Null, limit).await,
                    Err(RunError::Unconfirmed(_))
                ));
                Ok(())
            },
        )
        .await;
    assert!(matches!(
        outcome,
        Err(ExecutionError::Run(RunError::Unconfirmed(_)))
    ));
    assert_eq!(
        fs::read_to_string(dir.path().join("calls")).unwrap(),
        "create\nexec\nexec\ndelete\n"
    );
}

async fn try_reusing_interrupted_session(session: playlet::ServiceSession) -> Result<(), RunError> {
    let timeout = NonZeroU32::new(1).unwrap();
    for id in ["first", "second"] {
        assert!(matches!(
            session.execute(id, &json!(id), timeout).await,
            Err(RunError::Unconfirmed(_))
        ));
    }
    // Swallowing the errors cannot turn this into a confirmed success.
    Ok(())
}

#[tokio::test]
async fn interrupted_service_command_cannot_be_followed_by_another_dispatch() {
    use tokio::time::{self, Duration};
    let (dir, executor) = fixture();
    fs::write(dir.path().join("no-receipt"), "").unwrap();
    fs::write(dir.path().join("exec.sh"), "exec sleep 30").unwrap();
    let task = tokio::spawn(async move {
        executor
            .attempt()
            .with_service("echo", "session", |_| {}, try_reusing_interrupted_session)
            .await
    });
    wait_for_call(dir.path(), "exec").await;
    time::pause();
    time::advance(Duration::from_secs(2)).await;
    time::resume();
    assert!(matches!(
        task.await.unwrap(),
        Err(ExecutionError::Run(RunError::Unconfirmed(_)))
    ));
    assert_eq!(
        fs::read_to_string(dir.path().join("calls")).unwrap(),
        "create\nexec\ndelete\n"
    );
}

#[tokio::test]
async fn a_panicking_session_host_still_releases_its_sandbox() {
    let (dir, executor) = fixture();
    let outcome: Result<(), _> = executor
        .attempt()
        .with_service(
            "echo",
            "session",
            |_| {},
            |_| async {
                if true {
                    panic!("host stopped");
                }
                Ok(())
            },
        )
        .await;
    assert!(matches!(
        outcome,
        Err(ExecutionError::Run(RunError::Unconfirmed(_)))
    ));
    assert_eq!(
        fs::read_to_string(dir.path().join("calls")).unwrap(),
        "create\ndelete\n"
    );
}

async fn resume_after_timeout(session: playlet::ServiceSession) -> Result<String, RunError> {
    let timeout = NonZeroU32::new(1).unwrap();
    assert!(matches!(
        session.execute("slow", &Value::Null, timeout).await,
        Err(RunError::CommandTimedOut)
    ));
    let reply = session.execute("follow", &json!(42), timeout).await?;
    Ok(reply.report.outputs()["result"].clone())
}

#[tokio::test]
async fn confirmed_command_timeout_allows_the_next_command_in_the_same_workspace() {
    let (dir, executor) = fixture();
    fs::write(
        dir.path().join("exec.sh"),
        "if test -f ready; then cat input; else touch ready; exec sleep 30; fi",
    )
    .unwrap();
    let task = tokio::spawn(async move {
        executor
            .attempt()
            .with_service("echo", "job", |_| {}, resume_after_timeout)
            .await
    });
    wait_for_file(dir.path(), "ready").await;
    tokio::time::pause();
    tokio::time::advance(std::time::Duration::from_secs(2)).await;
    tokio::time::resume();
    let reply = task.await.unwrap().unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&reply).unwrap(),
        json!({"task_id":"follow", "input":42})
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("calls")).unwrap(),
        "create\nexec\nexec\ndelete\n"
    );
}

#[tokio::test]
async fn foreign_host_key_cannot_receive_a_service_invocation() {
    let (dir, executor) = fixture();
    // Well-formed but different from the supervisor's published SHA-256 key.
    fs::write(
        dir.path().join("pin"),
        "SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
    )
    .unwrap();
    let result = executor
        .attempt()
        .execute("echo", "test", Invocation::Service(&json!(42)), |_| {})
        .await;
    assert!(matches!(
        result,
        Err(ExecutionError::Run(RunError::Provision(_)))
    ));
    assert!(!dir.path().join("input").exists());
    assert_eq!(
        fs::read_to_string(dir.path().join("calls")).unwrap(),
        "create\ndelete\n"
    );
}

#[tokio::test]
async fn a_session_kept_past_its_work_cannot_dispatch() {
    let (dir, executor) = fixture();
    let kept = executor
        .attempt()
        .with_service(
            "echo",
            "session",
            |_| {},
            |session| async move {
                session
                    .execute("inside", &json!(1), NonZeroU32::new(2).unwrap())
                    .await?;
                Ok(session)
            },
        )
        .await
        .unwrap_or_else(|_| panic!("the session's work should succeed"));
    // The sandbox is gone. The handle refuses before reaching the gateway.
    assert!(matches!(
        kept.execute("after", &json!(2), NonZeroU32::new(2).unwrap()).await,
        Err(RunError::Dispatch(e)) if e.to_string().contains("closed")
    ));
    assert_eq!(
        fs::read_to_string(dir.path().join("calls")).unwrap(),
        "create\nexec\ndelete\n"
    );
}

/// The policy file and create argv a profile of `isolation` launches on a
/// gateway whose compute driver is `driver`, or `None` when Playlet refuses
/// that gateway before creating anything.
async fn launch_on(isolation: &str, driver: &str) -> Option<(Vec<u8>, String)> {
    let (dir, executor) = fixture_with(|spec| {
        let sandbox = &mut spec["workers"]["demo"]["sandbox"];
        sandbox["isolation"] = json!(isolation);
        sandbox["policy"]["network_policies"] = json!({"model": {
            "endpoints": [{"host": "api.example.com", "port": 443, "protocol": "rest",
                "enforcement": "enforce",
                "rules": [{"allow": {"method": "POST", "path": "/v1/chat"}}]}],
            "binaries": [{"path": "/usr/local/bin/agent"}]}});
    });
    let root = dir.path();
    fs::write(root.join("driver"), driver).unwrap();
    let outcome = executor
        .attempt()
        .execute("echo", "t1", Invocation::Service(&json!({})), |_| {})
        .await;
    let created = fs::read_to_string(root.join("calls"))
        .unwrap_or_default()
        .contains("create");
    assert_eq!(outcome.is_ok(), created, "{isolation} on {driver}");
    if !created {
        return None;
    }
    let name = fs::read_to_string(root.join("name")).unwrap();
    // The sandbox's name and deadline and the policy's staging directory
    // differ in every launch.
    let argv = fs::read_to_string(root.join("create-argv"))
        .unwrap()
        .lines()
        .map(|arg| match arg {
            _ if arg == name.trim() => "NAME",
            _ if arg.bytes().all(|b| b.is_ascii_digit()) => "DEADLINE",
            _ if arg.ends_with("/policy.json") => "POLICY",
            _ => arg,
        })
        .collect::<Vec<_>>()
        .join("\n");
    Some((fs::read(root.join("policy.json")).unwrap(), argv))
}

#[tokio::test]
async fn a_profile_runs_only_on_a_gateway_of_its_isolation_under_one_policy_and_command() {
    let mut launched = Vec::new();
    for isolation in ["vm", "container"] {
        for driver in ["vm", "kubernetes", "docker", "podman", "extension"] {
            let provides = playlet::policy::Isolation::of_driver(driver)
                .is_some_and(|i| i.as_str() == isolation);
            let launch = launch_on(isolation, driver).await;
            assert_eq!(launch.is_some(), provides, "{isolation} on {driver}");
            launched.extend(launch.map(|l| (isolation, l)));
        }
    }
    // The isolation chooses the gateway, never the policy or the command.
    assert_eq!(launched.len(), 4);
    let first = &launched[0].1;
    for (isolation, launch) in &launched {
        assert_eq!(launch, first, "{isolation}");
    }
    let policy: Value = serde_json::from_slice(&first.0).unwrap();
    assert_eq!(
        policy["network_policies"]["model"]["binaries"],
        json!([{"path": "/usr/local/bin/agent"}])
    );
}
