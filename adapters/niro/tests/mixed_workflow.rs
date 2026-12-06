//! Exercise the BPMN reducer, worker registry and both worker implementations.
//! The OpenShell process is simulated at its CLI boundary.
#![cfg(all(unix, feature = "worker"))]
mod support;
use niro::{
    Definition, Xml,
    engine::{Input, InstanceId, InstanceState, Job, JobOutcome, TaskId, Worker, Workers, Working},
    instance::{Change, Rounds, Tokens, decide},
    model::{
        text::{Activity, ElementId, JobType, VariableName},
        time::Instant,
        value::{Value, Variables},
    },
};
use playlet_niro::Binding;
use serde_json::json;
use std::fs;
use tempfile::TempDir;

struct PrepareDocument;

impl Worker for PrepareDocument {
    fn work<'a>(&'a self, job: &'a Job) -> Working<'a> {
        Box::pin(async move {
            let document = VariableName::new("document").unwrap();
            let Some(Value::Text(name)) = job.variables.find(&[document]) else {
                return JobOutcome::Refused;
            };
            let convert = Binding::new(&ElementId::new("convert_document").unwrap()).unwrap();
            JobOutcome::Completed {
                variables: convert.input(&json!({"document":name})),
            }
        })
    }
}

fn advance(def: &Definition, history: &mut Vec<Change>, input: Input) -> Tokens {
    let changes = decide(
        def,
        &Tokens::replayed(history.iter()),
        &input,
        Instant::from_unix_millis(0).unwrap(),
        Rounds::default(),
    )
    .unwrap();
    history.extend(changes);
    Tokens::replayed(history.iter())
}

async fn run_open_service(def: &Definition, tokens: &Tokens, workers: &Workers) -> Input {
    let open = tokens.tasks().collect::<Vec<_>>();
    let [activity] = open.as_slice() else {
        panic!("expected exactly one open task")
    };
    let kind = def.job(activity.node()).unwrap().job();
    let instance = InstanceId::new("document-review").unwrap();
    let job = Job {
        task: TaskId::opening(&instance, activity, 0),
        instance,
        attempt: 0,
        job: kind.clone(),
        variables: tokens.variables().clone(),
    };
    let JobOutcome::Completed { variables } = workers.worker(kind).unwrap().work(&job).await else {
        panic!("service {} did not complete", kind.as_str());
    };
    Input::Complete {
        task: (*activity).clone(),
        variables,
    }
}

#[tokio::test]
async fn only_conversion_uses_a_sandbox_and_only_success_reaches_human_review() {
    let def = niro::compile(Xml::new(include_str!(
        "../../../examples/document-review.bpmn"
    )))
    .unwrap();
    let review = Activity::first(ElementId::new("review").unwrap());
    assert!(
        def.waits()
            .iter()
            .any(|w| w.node == review.node() && matches!(w.kind, niro::WaitKind::UserTask(_)))
    );
    for success in [true, false] {
        let dir = TempDir::new().unwrap();
        let report = if success {
            json!({"status":"success","outputs":{"artifact":"plan.pdf"}})
        } else {
            json!({"status":"failure","message":"unsupported format","outputs":{"draft":"page 1"}})
        };
        fs::write(dir.path().join("report"), report.to_string()).unwrap();
        fs::write(dir.path().join("exec.sh"), "cat report").unwrap();
        let workers = Workers::new()
            .with(JobType::new("prepare-document").unwrap(), PrepareDocument)
            .unwrap()
            .with(
                JobType::new("convert").unwrap(),
                support::worker(dir.path(), 15),
            )
            .unwrap();
        let mut history = Vec::new();
        let vars = Variables::new().with(
            VariableName::new("document").unwrap(),
            Value::Text("plan.txt".into()),
        );
        let started = advance(&def, &mut history, Input::Start { variables: vars });
        let prepared = run_open_service(&def, &started, &workers).await;
        assert!(!dir.path().join("calls").exists());
        let converting = advance(&def, &mut history, prepared);
        let converted = run_open_service(&def, &converting, &workers).await;
        let after = advance(&def, &mut history, converted);
        let guest_input: serde_json::Value =
            serde_json::from_slice(&fs::read(dir.path().join("input")).unwrap()).unwrap();
        assert_eq!(guest_input["input"], json!({"document":"plan.txt"}));
        let binding = Binding::new(&ElementId::new("convert_document").unwrap()).unwrap();
        let saved = binding.report(after.variables()).unwrap().unwrap();
        assert_eq!(serde_json::to_value(saved).unwrap(), report);
        assert_eq!(after.task_open(&review), success);
        if success {
            assert_eq!(after.state(), InstanceState::Active);
            let done = advance(
                &def,
                &mut history,
                Input::Complete {
                    task: review.clone(),
                    variables: Variables::new(),
                },
            );
            assert!(matches!(done.state(), InstanceState::Completed { .. }));
        } else {
            assert!(
                matches!(after.state(), InstanceState::Failed { code, .. } if code.as_str() == "conversion_failed")
            );
        }
        assert_eq!(
            fs::read_to_string(dir.path().join("calls")).unwrap(),
            "create\nexec\ndelete\n"
        );
    }
}
