use crate::Report;
use anyhow::Result;
#[cfg(feature = "worker")]
use niro::engine::JobOutcome;
use niro::model::{
    text::{ElementId, VariableName},
    value::{Value, Variables},
};
use serde_json::Value as Json;
/// Variables belong to the BPMN service node. Only its declared input crosses into the guest.
pub struct Binding {
    input: VariableName,
    result: VariableName,
    ok: VariableName,
}

impl Binding {
    pub fn new(node: &ElementId) -> Result<Self> {
        let name = |suffix| VariableName::new(format!("{}_{suffix}", node.as_str()));
        Ok(Self {
            input: name("input")?,
            result: name("result")?,
            ok: name("ok")?,
        })
    }

    pub fn success_variable(&self) -> &VariableName {
        &self.ok
    }

    pub fn input(&self, value: &Json) -> Variables {
        Variables::new().with(self.input.clone(), Value::Text(value.to_string()))
    }

    pub fn report(&self, variables: &Variables) -> Result<Option<Report>> {
        match variables.find(std::slice::from_ref(&self.result)) {
            None => Ok(None),
            Some(Value::Text(text)) => Ok(Some(serde_json::from_str(text)?)),
            Some(_) => anyhow::bail!("task result must be a JSON report"),
        }
    }

    pub fn arguments(&self, variables: &Variables) -> Result<Option<Json>> {
        match variables.find(std::slice::from_ref(&self.input)) {
            Some(Value::Text(text)) => Ok(Some(serde_json::from_str(text)?)),
            Some(_) => anyhow::bail!("invalid JSON task input"),
            None => Ok(None),
        }
    }

    #[cfg(feature = "worker")]
    pub fn completed(&self, report: Report) -> JobOutcome {
        let variables = Variables::new()
            .with(
                self.ok.clone(),
                Value::Truth(report.failure_message().is_none()),
            )
            .with(
                self.result.clone(),
                Value::Text(serde_json::to_string(&report).expect("string report serializes")),
            );
        JobOutcome::Completed { variables }
    }
}
