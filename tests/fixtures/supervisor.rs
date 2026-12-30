//! Exercise the real supervisor protocol, including independently lost exit receipts.
use anyhow::{Context, Result};
use russh::{
    Channel, ChannelId, ChannelMsg, Sig,
    keys::{HashAlg, PrivateKey, ssh_key::private::Ed25519Keypair},
    server::{self, Msg, Session},
};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
};
use tokio::{net::UnixListener, process::Command};

pub fn start(root: &Path) {
    let key = PrivateKey::new(Ed25519Keypair::from_seed(&[0x37; 32]).into(), "fixture").unwrap();
    fs::write(
        root.join("pin"),
        key.public_key().fingerprint(HashAlg::Sha256).to_string(),
    )
    .unwrap();
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let socket = UnixListener::bind(root.join("supervisor.sock")).unwrap();
    let mut config = server::Config::default();
    config.keys.push(key);
    let config = Arc::new(config);
    let handler = Stub(root.to_owned());
    runtime.spawn(async move {
        let (socket, _) = socket.accept().await.unwrap();
        if let Ok(connection) = server::run_stream(config, socket, handler).await {
            let _ = connection.await;
        }
    });
}

struct Stub(PathBuf);
impl server::Handler for Stub {
    type Error = anyhow::Error;
    async fn auth_none(&mut self, user: &str) -> Result<server::Auth> {
        anyhow::ensure!(user == "sandbox");
        Ok(server::Auth::Accept)
    }
    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: server::ChannelOpenHandle,
        _: &mut Session,
    ) -> Result<()> {
        reply.accept().await;
        let root = self.0.clone();
        tokio::spawn(async move {
            let _ = serve_command(channel, &root).await;
        });
        Ok(())
    }
    async fn exec_request(
        &mut self,
        channel: ChannelId,
        command: &[u8],
        session: &mut Session,
    ) -> Result<()> {
        fs::write(self.0.join("argv"), command)?;
        session.channel_success(channel)?;
        Ok(())
    }
}

async fn serve_command(mut channel: Channel<Msg>, root: &Path) -> Result<()> {
    let mut input = Vec::new();
    loop {
        match channel.wait().await.context("closed before stdin")? {
            ChannelMsg::Data { data } => input.extend_from_slice(&data),
            ChannelMsg::Eof => break,
            ChannelMsg::Close => return Ok(()),
            _ => {}
        }
    }
    fs::write(root.join("input"), input)?;
    let mut calls = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(root.join("calls"))?;
    writeln!(calls, "exec")?;
    let child = Command::new("/bin/sh")
        .arg("exec.sh")
        .current_dir(root)
        .kill_on_drop(true)
        .stdout(Stdio::piped())
        .spawn()?;
    let completed = child.wait_with_output();
    tokio::pin!(completed);
    let (mut read, write) = channel.split();
    loop {
        tokio::select! {
            result = &mut completed => {
                let result = result?;
                write.data_bytes(result.stdout).await?;
                if !root.join("no-receipt").exists() {
                    write.exit_status(result.status.code().unwrap().try_into()?).await?;
                }
                break
            }
            incoming = read.wait() => match incoming {
                Some(ChannelMsg::Signal { signal: Sig::KILL }) => {
                    if !root.join("no-receipt").exists() { write.exit_status(137).await?; }
                    break
                }
                None | Some(ChannelMsg::Close) => return Ok(()),
                _ => {}
            }
        }
    }
    write.close().await?;
    Ok(())
}
