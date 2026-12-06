use crate::Binding;
use anyhow::{Context, Result};
use niro::{
    engine::{Job, JobOutcome, Worker, Working},
    model::text::ErrorCode,
};
use playlet::{ExecutionError, Executor, constraints::Constraints, policy::Governance};
use std::{
    num::NonZeroU32,
    path::PathBuf,
    sync::{Arc, Mutex},
};

/// Register this adapter for the Niro job types admitted by its executor.
#[derive(Clone)]
pub struct Playlet(Executor);
impl From<Executor> for Playlet {
    fn from(executor: Executor) -> Self {
        Self(executor)
    }
}
impl Playlet {
    pub fn new(
        governance: Governance,
        profile: String,
        timeout: NonZeroU32,
        openshell: PathBuf,
    ) -> Result<Self> {
        Executor::new(governance, profile, timeout, openshell).map(Self)
    }
    pub fn with_image(&self, image: &str, paths: &[&str]) -> Result<Self> {
        self.0.with_image(image, paths).map(Self)
    }
    pub fn profile(&self) -> &str {
        self.0.profile()
    }
    pub fn policy_assignments(&self) -> Result<serde_json::Value> {
        self.0.policy_assignments()
    }
    pub fn constrained(self, constraints: Constraints) -> Self {
        Self(self.0.constrained(constraints))
    }
    pub fn with_checkpoint(self, data: Arc<Mutex<String>>, save: bool) -> Self {
        Self(self.0.with_checkpoint(data, save))
    }
    fn input(job: &Job) -> Result<(Binding, serde_json::Value)> {
        let (activity, _) = job
            .task
            .opened(&job.instance)
            .context("task does not belong to this instance")?;
        let binding = Binding::new(activity.node())?;
        let input = binding
            .arguments(&job.variables)?
            .context("missing JSON task input")?;
        Ok((binding, input))
    }
    pub async fn work_with_progress(
        &self,
        job: &Job,
        progress: impl Fn(&str) + Send + Sync + 'static,
    ) -> JobOutcome {
        let (binding, input) = match Self::input(job) {
            Ok(prepared) => prepared,
            Err(e) => {
                eprintln!("task={} admission refused: {e:#}", job.task.as_str());
                return JobOutcome::Refused;
            }
        };
        match self
            .0
            .execute(job.job.as_str(), job.task.as_str(), &input, progress)
            .await
        {
            Ok(report) => binding.completed(report),
            Err(e) => {
                eprintln!("task={} {e}", job.task.as_str());
                let code = match e {
                    ExecutionError::Refused(_) => return JobOutcome::Refused,
                    ExecutionError::Unconfirmed(_) => return JobOutcome::Uncertain,
                    ExecutionError::Provision(_) => "playlet_provision",
                    ExecutionError::Dispatch(_) => "playlet_dispatch",
                    ExecutionError::Output(_) => "playlet_invalid_output",
                };
                JobOutcome::Failed {
                    code: ErrorCode::new(code).expect("fixed BPMN error code"),
                }
            }
        }
    }
}
impl Worker for Playlet {
    fn work<'a>(&'a self, job: &'a Job) -> Working<'a> {
        Box::pin(self.work_with_progress(job, |_| {}))
    }
}
