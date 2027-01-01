//! SSH connection to the machine, with keys that exist only for this job.

use anyhow::{Result, anyhow, bail};
use russh::keys::{Algorithm, PrivateKey, PrivateKeyWithHashAlg, PublicKey, ssh_key::LineEnding};
use russh::{ChannelMsg, client};
use std::{sync::Arc, time::Duration};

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

struct VerifyHost(PublicKey);

impl client::Handler for VerifyHost {
    type Error = russh::Error;

    async fn check_server_key(&mut self, key: &PublicKey) -> Result<bool, Self::Error> {
        Ok(key.key_data() == self.0.key_data())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    Stdout,
    Stderr,
}

pub struct Session(client::Handle<VerifyHost>);

impl Session {
    pub async fn connect(ip: &str, port: u16, keys: &Keys, keepalive: Duration) -> Result<Self> {
        let config = client::Config {
            keepalive_interval: Some(keepalive),
            keepalive_max: 2,
            nodelay: true,
            ..Default::default()
        };
        let verify = VerifyHost(keys.host.public_key().clone());
        let connect = async {
            let mut handle = client::connect(Arc::new(config), (ip, port), verify).await?;
            let key = PrivateKeyWithHashAlg::new(keys.client.clone(), None);
            if !handle.authenticate_publickey("ec2-user", key).await?.success() {
                bail!("the machine refused the SSH key");
            }
            Ok(Session(handle))
        };
        tokio::time::timeout(Duration::from_secs(10), connect)
            .await
            .map_err(|_| anyhow!("no answer on the SSH port"))?
    }

    pub fn is_closed(&self) -> bool {
        self.0.is_closed()
    }

    /// Runs a command and returns its exit code. Fails if the connection is lost before that.
    pub async fn exec(
        &self,
        command: &str,
        stdin: &[u8],
        mut output: impl AsyncFnMut(Stream, &[u8]) -> Result<()>,
    ) -> Result<u32> {
        let mut channel = self.0.channel_open_session().await?;
        channel.exec(true, command).await?;
        if !stdin.is_empty() {
            channel.data(stdin).await?;
        }
        channel.eof().await?;
        let mut code = None;
        while let Some(msg) = channel.wait().await {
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
