//! SSH connection to the machine, with keys that exist only for this job.

use crate::say;
use anyhow::{Result, anyhow, bail};
use russh::keys::{Algorithm, PrivateKey, PrivateKeyWithHashAlg, PublicKey, ssh_key::LineEnding};
use russh::{ChannelMsg, client};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::io::AsyncReadExt;

/// One-time keys, kept in memory only.
pub struct Keys {
    client: Arc<PrivateKey>,
    host: PrivateKey,
}

impl Keys {
    pub fn generate() -> Result<Self> {
        let new = || PrivateKey::random(&mut rand::rngs::OsRng, Algorithm::Ed25519);
        Ok(Keys { client: Arc::new(new()?), host: new()? })
    }

    pub fn client_public(&self) -> Result<String> {
        Ok(self.client.public_key().to_openssh()?)
    }

    pub fn host_public(&self) -> Result<String> {
        Ok(self.host.public_key().to_openssh()?)
    }

    pub fn host_private(&self) -> Result<String> {
        Ok(self.host.to_openssh(LineEnding::LF)?.to_string())
    }
}

/// The local SSH agent, while the machine may use it.
type Agent = Arc<Mutex<Option<PathBuf>>>;

struct Handler {
    host: PublicKey,
    agent: Agent,
}

impl client::Handler for Handler {
    type Error = russh::Error;

    async fn check_server_key(&mut self, key: &PublicKey) -> Result<bool, Self::Error> {
        Ok(key.key_data() == self.host.key_data())
    }

    async fn server_channel_open_agent_forward(
        &mut self,
        channel: russh::Channel<client::Msg>,
        _session: &mut client::Session,
    ) -> Result<(), Self::Error> {
        let agent = self.agent.lock().unwrap_or_else(|e| e.into_inner()).clone();
        // Without permission the channel is dropped, which closes it.
        if let Some(path) = agent {
            tokio::spawn(async move {
                if let Ok(mut local) = tokio::net::UnixStream::connect(path).await {
                    let mut remote = channel.into_stream();
                    let _ = tokio::io::copy_bidirectional(&mut local, &mut remote).await;
                }
            });
        }
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    Stdout,
    Stderr,
}

/// What a command reads from its standard input.
#[derive(Clone, Copy)]
pub enum Input<'a> {
    Bytes(&'a [u8]),
    File(&'a Path),
}

pub struct Session {
    handle: client::Handle<Handler>,
    agent: Agent,
}

impl Session {
    pub async fn connect(ip: &str, port: u16, keys: &Keys, keepalive: Duration) -> Result<Self> {
        let config = client::Config {
            keepalive_interval: Some(keepalive),
            keepalive_max: 2,
            nodelay: true,
            ..Default::default()
        };
        let agent = Agent::default();
        let verify = Handler { host: keys.host.public_key().clone(), agent: agent.clone() };
        let connect = async {
            let mut handle = client::connect(Arc::new(config), (ip, port), verify).await?;
            let key = PrivateKeyWithHashAlg::new(keys.client.clone(), None);
            if !handle.authenticate_publickey("ec2-user", key).await?.success() {
                bail!("the machine refused the SSH key");
            }
            Ok(Session { handle, agent })
        };
        tokio::time::timeout(Duration::from_secs(10), connect)
            .await
            .map_err(|_| anyhow!("no answer on the SSH port"))?
    }

    pub fn is_closed(&self) -> bool {
        self.handle.is_closed()
    }

    /// Lets the machine use the local SSH agent until the returned guard is dropped.
    pub fn lend_agent(&self, path: PathBuf) -> impl Drop + use<> {
        struct Guard(Agent);
        impl Drop for Guard {
            fn drop(&mut self) {
                *self.0.lock().unwrap_or_else(|e| e.into_inner()) = None;
            }
        }
        *self.agent.lock().unwrap_or_else(|e| e.into_inner()) = Some(path);
        Guard(self.agent.clone())
    }

    /// Runs a command and returns its exit code. Fails if the connection is lost before that.
    /// If the command ends before it has read all of its input, the rest is not sent.
    pub async fn exec(
        &self,
        command: &str,
        stdin: Input<'_>,
        mut output: impl AsyncFnMut(Stream, &[u8]) -> Result<()>,
    ) -> Result<u32> {
        let channel = self.handle.channel_open_session().await?;
        if self.agent.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
            channel.agent_forward(false).await?;
        }
        channel.exec(true, command).await?;
        // Read while sending: unread messages fill the channel's queue, and then russh stops the
        // whole connection. During an upload these are the machine's requests for more data.
        let (mut reader, writer) = channel.split();
        let send = async {
            match stdin {
                Input::Bytes(b"") => {}
                Input::Bytes(bytes) => writer.data(bytes).await?,
                Input::File(path) => {
                    let mut file = tokio::fs::File::open(path).await?;
                    let size = file.metadata().await?.len();
                    let (mut sent, mut reported) = (0, Instant::now());
                    let mut buffer = vec![0; 1 << 18];
                    loop {
                        let n = file.read(&mut buffer).await?;
                        if n == 0 {
                            break;
                        }
                        writer.data(&buffer[..n]).await?;
                        sent += n as u64;
                        if reported.elapsed() > Duration::from_secs(15) {
                            reported = Instant::now();
                            say!("{}% uploaded", sent * 100 / size.max(1));
                        }
                    }
                }
            }
            writer.eof().await?;
            anyhow::Ok(())
        };
        tokio::pin!(send);
        let mut sending = true;
        let mut code = None;
        loop {
            let msg = tokio::select! {
                sent = &mut send, if sending => {
                    sent?;
                    sending = false;
                    continue;
                }
                msg = reader.wait() => msg,
            };
            let Some(msg) = msg else { break };
            match msg {
                ChannelMsg::Data { data } => output(Stream::Stdout, &data).await?,
                ChannelMsg::ExtendedData { data, ext: 1 } => output(Stream::Stderr, &data).await?,
                ChannelMsg::ExitStatus { exit_status } => code = Some(exit_status),
                _ => {}
            }
        }
        code.ok_or_else(|| anyhow!("the SSH connection was lost"))
    }
}
