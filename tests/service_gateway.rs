//! Invoked by check-kind after the mTLS gateway and pinned image are available.
use anyhow::Result;
use playlet::{Executor, GatewayTarget};
use serde_json::{Value, json};
use std::{env, num::NonZeroU32};

#[tokio::test]
#[ignore = "requires configured OpenShell gateway"]
async fn two_commands_share_one_admitted_sandbox() -> Result<()> {
    let mut policy: Value = serde_json::from_str(include_str!("../examples/echo.json"))?;
    policy["workers"]["demo"]["sandbox"]["tasks"] = json!({
        "previous": {"program":"/bin/sh","args":["-ec",
            "if test -f /sandbox/previous; then cat /sandbox/previous; fi; cat > /sandbox/previous"]}
    });
    let executor = Executor::new(
        serde_json::from_value(policy)?,
        "demo".into(),
        NonZeroU32::new(120).unwrap(),
        env::var_os("OPENSHELL_BIN")
            .unwrap_or_else(|| "openshell".into())
            .into(),
        GatewayTarget::from_env()?,
    )?;
    let (first, second) = executor
        .attempt()
        .with_service(
            "previous",
            "batch",
            |_| {},
            |session| {
                Box::pin(async move {
                    let timeout = NonZeroU32::new(20).unwrap();
                    let first = session.execute("write", &json!("value"), timeout).await?;
                    let second = session
                        .execute("read", &json!("replacement"), timeout)
                        .await?;
                    Ok((first.report, second.report))
                })
            },
        )
        .await?;
    assert!(first.outputs()["result"].is_empty());
    assert_eq!(
        serde_json::from_str::<Value>(&second.outputs()["result"])?,
        json!({"task_id":"write","input":"value"})
    );
    Ok(())
}
