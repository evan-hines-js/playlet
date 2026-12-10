//! One authenticated supervisor session per admitted sandbox. A lost command reply
//! never authorizes the next command to enter the same workspace.
use crate::{
    RunError, capture::Capture, deadline::Deadline, policy::Entrypoint, sandbox::OpenShell,
};
use anyhow::{Context, Result, bail, ensure};
use russh::{
    ChannelMsg, Sig, client,
    keys::{HashAlg, PublicKeyOrCertificate, ssh_key::Fingerprint},
};
use std::{process::Stdio, sync::Arc, time::Duration};
use tokio::{process::Child, time::timeout_at};

/// How often to recheck a sandbox that is still starting.
const PHASE_POLL: Duration = Duration::from_millis(200);
/// How long the supervisor has to confirm a requested termination.
const TERMINATION_ACK: Duration = Duration::from_secs(5);
/// The exit status a shell reports for a process killed by SIGKILL.
const KILLED_EXIT: u32 = 128 + 9;

struct PinnedHost(Fingerprint);

impl client::Handler for PinnedHost {
    type Error = russh::Error;
    /// Only the pinned key itself: a certificate is refused even when it
    /// carries the same key, since nothing here validates certificates.
    async fn check_server_key(
        &mut self,
        key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        Ok(match key {
            PublicKeyOrCertificate::PublicKey { key, .. } => {
                key.fingerprint(HashAlg::Sha256) == self.0
            }
            PublicKeyOrCertificate::Certificate(_) => false,
        })
    }
}

pub(crate) struct Supervisor {
    client: client::Handle<PinnedHost>,
    _proxy: Child,
    _directory: tempfile::TempDir,
}

#[derive(serde::Deserialize)]
struct Identity {
    name: String,
    workspace: String,
    phase: Phase,
    host_key_fingerprint: String,
}

/// The OpenShell lifecycle phases a command can wait for or run in.
#[derive(Debug, serde::Deserialize, PartialEq, Eq)]
enum Phase {
    Provisioning,
    Starting,
    Ready,
    #[serde(untagged)]
    Other(String),
}

impl Supervisor {
    pub(crate) async fn connect(gateway: &OpenShell, name: &str) -> Result<Self> {
        let workspace = gateway.target.workspace();
        let pin = loop {
            let output = gateway
                .cli()
                .args(["sandbox", "get", name, "-o", "json"])
                .output()
                .await?;
            ensure!(
                output.status.success(),
                "OpenShell could not retrieve the sandbox identity"
            );
            let identity: Identity = serde_json::from_slice(&output.stdout)?;
            ensure!(
                identity.name == name && identity.workspace == workspace,
                "foreign sandbox identity"
            );
            match identity.phase {
                Phase::Ready => {
                    break identity
                        .host_key_fingerprint
                        .parse()
                        .context("missing or invalid sandbox host key")?;
                }
                Phase::Provisioning | Phase::Starting => tokio::time::sleep(PHASE_POLL).await,
                Phase::Other(phase) => bail!("sandbox cannot accept a command in phase {phase}"),
            }
        };
        let dir = tempfile::tempdir()?;
        let mut proxy = gateway
            .cli()
            .args([
                "ssh-proxy",
                "--name",
                name,
                "--workspace",
                workspace,
                "--known-hosts",
            ])
            .arg(dir.path().join("known_hosts"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let stream = tokio::io::join(
            proxy.stdout.take().context("proxy stdout")?,
            proxy.stdin.take().context("proxy stdin")?,
        );
        let mut client = client::connect_stream(Arc::default(), stream, PinnedHost(pin)).await?;
        ensure!(
            client.authenticate_none("sandbox").await?.success(),
            "supervisor authentication refused"
        );
        Ok(Self {
            client,
            _proxy: proxy,
            _directory: dir,
        })
    }

    pub(crate) async fn execute(
        &self,
        entry: &Entrypoint,
        body: Vec<u8>,
        mut output: Capture<'_>,
        deadline: Deadline,
        lifetime: Deadline,
        cancel: impl Future<Output = ()> + Send,
    ) -> Result<Vec<u8>, RunError> {
        let setup = async {
            let mut channel = self.client.channel_open_session().await?;
            channel
                .set_env(false, "OPENSHELL_NO_LOGIN_SHELL", "1")
                .await?;
            channel.exec(true, operator_command(entry)).await?;
            match channel.wait().await {
                Some(ChannelMsg::Success) => Ok(channel.split()),
                _ => bail!("supervisor did not acknowledge the command"),
            }
        };
        let (mut read, write) = timeout_at(deadline.host, setup)
            .await
            .context("command expired before supervisor acknowledgement")
            .and_then(|result| result)
            .map_err(RunError::Unconfirmed)?;
        let mut receive = Box::pin(collect_exit(&mut read, &mut output));
        // The supervisor can write before it consumes all stdin. Drain both directions.
        let send = async {
            write.data_bytes(body).await?;
            write.eof().await
        };
        let wait = async {
            tokio::select! {
                result = &mut receive => result.map(Some),
                sent = send => {
                    sent?;
                    tokio::select! {
                        biased;
                        result = &mut receive => result.map(Some),
                        () = cancel => Ok(None),
                    }
                }
            }
        };
        let exit = match timeout_at(deadline.host, wait).await {
            Ok(Ok(Some(exit))) => exit,
            Ok(Err(error)) => return Err(RunError::Unconfirmed(error)),
            interrupted => {
                let reason = if interrupted.is_ok() {
                    RunError::CommandCanceled
                } else {
                    RunError::CommandTimedOut
                };
                let stop = async {
                    write.signal(Sig::KILL).await?;
                    (&mut receive).await
                };
                let ack = lifetime
                    .host
                    .min(tokio::time::Instant::now() + TERMINATION_ACK);
                let exit = timeout_at(ack, stop)
                    .await
                    .context("supervisor did not confirm command termination")
                    .and_then(|result| result)
                    .map_err(RunError::Unconfirmed)?;
                match exit {
                    Termination::Code(KILLED_EXIT) | Termination::Signal(Sig::KILL) => {
                        return Err(reason);
                    }
                    // A completed command can race a host cancellation request.
                    Termination::Code(_) if matches!(reason, RunError::CommandCanceled) => exit,
                    other => {
                        return Err(RunError::Unconfirmed(anyhow::anyhow!(
                            "ambiguous exit after command termination request: {other:?}"
                        )));
                    }
                }
            }
        };
        drop(receive);
        match exit {
            Termination::Code(0) => output.finish(),
            other => Err(RunError::Output(anyhow::anyhow!(
                "sandbox command exited with {other:?}"
            ))),
        }
    }
}

async fn collect_exit(
    read: &mut russh::ChannelReadHalf,
    output: &mut Capture<'_>,
) -> Result<Termination> {
    let mut terminal = None;
    loop {
        match read
            .wait()
            .await
            .context("supervisor disconnected before command close")?
        {
            ChannelMsg::Data { data } => output.push(&data),
            ChannelMsg::ExitStatus { exit_status } => {
                record(&mut terminal, Termination::Code(exit_status))?
            }
            ChannelMsg::ExitSignal { signal_name, .. } => {
                record(&mut terminal, Termination::Signal(signal_name))?
            }
            ChannelMsg::Close => {
                return terminal
                    .take()
                    .context("supervisor closed command without exit status");
            }
            _ => {}
        }
    }
}

#[derive(Debug)]
enum Termination {
    Code(u32),
    Signal(Sig),
}

fn record(slot: &mut Option<Termination>, value: Termination) -> Result<()> {
    ensure!(
        slot.replace(value).is_none(),
        "duplicate supervisor exit record"
    );
    Ok(())
}

fn operator_command(entry: &Entrypoint) -> String {
    let mut line = String::from("exec");
    for word in std::iter::once(&entry.program).chain(&entry.args) {
        line.push_str(" '");
        line.push_str(&word.replace('\'', "'\\''"));
        line.push('\'');
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phases_parse_known_names_and_keep_unknown_ones() {
        for (name, phase) in [
            ("Provisioning", Phase::Provisioning),
            ("Starting", Phase::Starting),
            ("Ready", Phase::Ready),
            ("Deleting", Phase::Other("Deleting".into())),
        ] {
            assert_eq!(serde_json::from_value::<Phase>(name.into()).unwrap(), phase);
        }
    }

    #[test]
    fn the_operator_command_quotes_every_word() {
        let entry: Entrypoint = serde_json::from_value(
            serde_json::json!({"program": "/bin/echo", "args": ["it's", "a b"]}),
        )
        .unwrap();
        assert_eq!(
            operator_command(&entry),
            r"exec '/bin/echo' 'it'\''s' 'a b'"
        );
    }
}
