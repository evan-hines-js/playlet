//! A host application submits a message and reads the sandbox result.
use anyhow::{Context, Result, bail};
use playlet::{Executor, Invocation};
use serde_json::{Value, json};
use std::{env, num::NonZeroU32};

async fn echo_message(executor: &Executor, request_id: &str, message: &str) -> Result<String> {
    let report = executor
        .attempt()
        .execute(
            "echo",
            request_id,
            Invocation::Service(&json!({ "message": message })),
            |event| {
                eprintln!("{event}");
            },
        )
        .await?
        .report;
    if let Some(error) = report.failure_message() {
        bail!("echo service failed: {error}");
    }
    let output = report
        .outputs()
        .get("result")
        .context("missing echo result")?;
    let reply: Value = serde_json::from_str(output)?;
    let message = reply["input"]["message"]
        .as_str()
        .context("missing echoed message")?;
    Ok(message.to_owned())
}

#[tokio::main]
async fn main() -> Result<()> {
    let [request_id, message]: [String; 2] = env::args()
        .skip(1)
        .collect::<Vec<_>>()
        .try_into()
        .ok()
        .context("usage: playlet-example-app REQUEST_ID MESSAGE")?;
    let policy = serde_json::from_str(include_str!("../../echo.json"))?;
    let executor = Executor::new(
        policy,
        "demo".into(),
        NonZeroU32::new(120).unwrap(),
        env::var_os("OPENSHELL_BIN")
            .unwrap_or_else(|| "openshell".into())
            .into(),
        playlet::GatewayTarget::from_env()?,
    )?;
    println!("{}", echo_message(&executor, &request_id, &message).await?);
    Ok(())
}
