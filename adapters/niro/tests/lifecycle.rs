#![cfg(all(unix, feature = "worker"))]
use niro::engine::{InstanceId, Job, JobOutcome, TaskId, Worker};
use niro::model::{
    text::{Activity, ElementId, JobType},
    value::Variables,
};
use playlet_niro::Binding;
use serde_json::json;
use std::{fs, path::Path, time::Duration};
use tempfile::TempDir;
mod support;
use support::worker;

fn task() -> Job {
    let node = ElementId::new("convert_document").unwrap();
    let binding = Binding::new(&node).unwrap();
    let instance = InstanceId::new("simulation").unwrap();
    Job {
        task: TaskId::opening(&instance, &Activity::first(node), 0),
        instance,
        job: JobType::new("convert").unwrap(),
        attempt: 0,
        variables: binding.input(&json!({"document":"input.txt"})),
    }
}

#[tokio::test]
async fn refusal_precedes_every_gateway_operation() {
    let dir = TempDir::new().unwrap();
    let w = worker(dir.path(), 10);
    let mut wrong_service = task();
    wrong_service.job = JobType::new("unapproved").unwrap();
    let mut wrong_instance = task();
    wrong_instance.instance = InstanceId::new("different").unwrap();
    let mut missing_input = task();
    missing_input.variables = Variables::new();
    for job in [wrong_service, wrong_instance, missing_input] {
        assert_eq!(w.work(&job).await, JobOutcome::Refused);
    }
    assert!(!dir.path().join("calls").exists());
}

#[tokio::test]
async fn deletion_acknowledgment_and_execution_evidence_determine_the_outcome() {
    let full = "create\nexec\ndelete\n";
    let partial = "create\ndelete\n";
    let report = r#"printf '%s' '{"status":"success","outputs":{}}'"#;
    for (create, exec, success, calls) in [
        ("exit 1", "", "playlet_provision", partial),
        ("", "printf junk", "playlet_invalid_output", full),
        (
            "",
            "head -c 1200000 /dev/zero",
            "playlet_invalid_output",
            full,
        ),
        ("", "exit 1", "uncertain", full),
        ("", "kill -TERM $$", "uncertain", full),
        ("", report, "completed", full),
    ] {
        for cleanup in [true, false] {
            let dir = TempDir::new().unwrap();
            let actual = simulate(dir.path(), create, exec, cleanup).await;
            assert_eq!(actual, if cleanup { success } else { "uncertain" });
            assert_eq!(fs::read_to_string(dir.path().join("calls")).unwrap(), calls);
        }
    }
}

async fn simulate(dir: &Path, create: &str, exec: &str, cleanup: bool) -> String {
    let w = worker(dir, 15);
    fs::write(dir.join("create.sh"), create).unwrap();
    fs::write(dir.join("exec.sh"), exec).unwrap();
    if !cleanup {
        fs::write(dir.join("delete.sh"), "exit 1").unwrap();
    }
    match w.work(&task()).await {
        JobOutcome::Completed { .. } => "completed".into(),
        JobOutcome::Failed { code } => code.as_str().to_owned(),
        JobOutcome::Uncertain => "uncertain".into(),
        other => panic!("unexpected outcome {other:?}"),
    }
}

#[tokio::test]
async fn deadline_releases_the_sandbox() {
    let dir = TempDir::new().unwrap();
    let w = worker(dir.path(), 1);
    fs::write(dir.path().join("exec.sh"), "exec sleep 30").unwrap();
    assert_eq!(w.work(&task()).await, JobOutcome::Uncertain);
    assert_eq!(
        fs::read_to_string(dir.path().join("calls")).unwrap(),
        "create\nexec\ndelete\n"
    );
}

#[tokio::test]
async fn abandoning_either_phase_requests_one_deletion() {
    for (phase, calls) in [
        ("create", "create\ndelete\n"),
        ("exec", "create\nexec\ndelete\n"),
    ] {
        let dir = TempDir::new().unwrap();
        let w = worker(dir.path(), 60);
        fs::write(dir.path().join(format!("{phase}.sh")), "exec sleep 30").unwrap();
        let run = tokio::spawn(async move { w.work(&task()).await });
        let path = dir.path().join("calls");
        wait_for(&path, phase).await;
        run.abort();
        assert!(run.await.unwrap_err().is_cancelled());
        wait_for(&path, "delete").await;
        assert_eq!(fs::read_to_string(&path).unwrap(), calls);
    }
}

async fn wait_for(calls: &Path, phase: &str) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !fs::read_to_string(calls)
            .unwrap_or_default()
            .lines()
            .any(|line| line == phase)
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
}
