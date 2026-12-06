//! Execute one policy-admitted service using JSON read from standard input.
use anyhow::{Context, Result, anyhow};
use playlet::{Executor, Invocation, policy::Governance};
use std::{env, fs::File, io, num::NonZeroU32, path::PathBuf};

#[tokio::main]
async fn main() -> Result<()> {
    let [config, profile, service, task_id]: [String; 4] = env::args()
        .skip(1)
        .collect::<Vec<_>>()
        .try_into()
        .map_err(|_| anyhow!("usage: run GOVERNANCE.json PROFILE SERVICE TASK_ID < input.json"))?;
    let governance: Governance = serde_json::from_reader(File::open(config)?)?;
    let executor = Executor::new(
        governance,
        profile,
        NonZeroU32::new(120).unwrap(),
        PathBuf::from(env::var_os("OPENSHELL_BIN").unwrap_or_else(|| "openshell".into())),
        playlet::GatewayTarget::from_env()?,
    )?;
    let input = serde_json::from_reader(io::stdin().lock()).context("read JSON task input")?;
    let result = executor
        .attempt()
        .execute(&service, &task_id, Invocation::Service(&input), |s| {
            eprintln!("{s}")
        })
        .await?
        .report;
    println!("{}", serde_json::to_string(&result)?);
    if let Some(message) = result.failure_message() {
        anyhow::bail!("{message}");
    }
    Ok(())
}
