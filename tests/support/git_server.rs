//! Git servers for the virtual machines: HTTP is part of the fake AWS, SSH is here.

use russh::{
    Channel, ChannelId,
    keys::{Algorithm, PrivateKey, PublicKey},
    server::{Auth, Config, Handler, Msg, Server as _, Session},
};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::Arc,
};
use tokio::io::AsyncWriteExt;

/// The address of this computer as the virtual machines see it.
pub const HOST: &str = "10.0.2.2";

/// Runs git in a folder, with fixed names and without the user's settings.
pub fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
        .args(["-c", "init.defaultBranch=main", "-c", "commit.gpgSign=false"])
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap()
}

/// A git server that accepts one key, and an SSH agent that has it.
pub struct SshServer {
    pub port: u16,
    pub agent_socket: PathBuf,
    pub known_hosts: PathBuf,
    agent: Child,
    dir: tempfile::TempDir,
}

impl SshServer {
    pub fn start(runtime: &tokio::runtime::Runtime, repo: PathBuf) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let key_file = dir.path().join("key");
        let key = |f: &Path| {
            let s = Command::new("ssh-keygen")
                .args(["-q", "-t", "ed25519", "-N", "", "-f"])
                .arg(f)
                .status();
            assert!(s.unwrap().success());
        };
        key(&key_file);
        let agent_socket = dir.path().join("agent");
        let agent = Command::new("ssh-agent")
            .arg("-D")
            .arg("-a")
            .arg(&agent_socket)
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        while !agent_socket.exists() {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let added = Command::new("ssh-add")
            .arg("-q")
            .arg(&key_file)
            .env("SSH_AUTH_SOCK", &agent_socket)
            .status();
        assert!(added.unwrap().success());
        let public = std::fs::read_to_string(key_file.with_extension("pub")).unwrap();
        let allowed = PublicKey::from_openssh(&public).unwrap();
        std::fs::remove_file(&key_file).unwrap();

        let host = PrivateKey::random(&mut rand::rngs::OsRng, Algorithm::Ed25519).unwrap();
        let host_public = host.public_key().to_openssh().unwrap();
        let listener = runtime.block_on(tokio::net::TcpListener::bind("127.0.0.1:0")).unwrap();
        let port = listener.local_addr().unwrap().port();
        let known_hosts = dir.path().join("known_hosts");
        std::fs::write(&known_hosts, format!("[{HOST}]:{port} {host_public}\n")).unwrap();
        runtime.spawn(async move {
            let config = Arc::new(Config { keys: vec![host], ..Default::default() });
            let mut server = Server { allowed, repo, stdin: HashMap::new() };
            let _ = server.run_on_socket(config, &listener).await;
        });
        SshServer { port, agent_socket, known_hosts, agent, dir }
    }

    /// A folder with an `ssh` that only knows this server, whatever the user has configured.
    pub fn ssh_folder(&self) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let folder = self.dir.path().join("bin");
        std::fs::create_dir_all(&folder).unwrap();
        let known = self.known_hosts.display();
        let script = format!(
            "#!/bin/sh\nexec /usr/bin/ssh -F /dev/null -o UserKnownHostsFile={known} \"$@\"\n"
        );
        std::fs::write(folder.join("ssh"), script).unwrap();
        std::fs::set_permissions(folder.join("ssh"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        folder
    }
}

impl Drop for SshServer {
    fn drop(&mut self) {
        let _ = self.agent.kill();
        let _ = self.agent.wait();
    }
}

struct Server {
    allowed: PublicKey,
    repo: PathBuf,
    stdin: HashMap<ChannelId, tokio::process::ChildStdin>,
}

impl russh::server::Server for Server {
    type Handler = Self;
    fn new_client(&mut self, _: Option<std::net::SocketAddr>) -> Self {
        Server { allowed: self.allowed.clone(), repo: self.repo.clone(), stdin: HashMap::new() }
    }
}

impl Handler for Server {
    type Error = russh::Error;

    async fn auth_publickey(&mut self, _: &str, key: &PublicKey) -> Result<Auth, Self::Error> {
        let ok = key.key_data() == self.allowed.key_data();
        Ok(if ok { Auth::Accept } else { Auth::reject() })
    }

    async fn channel_open_session(
        &mut self,
        _: Channel<Msg>,
        _: &mut Session,
    ) -> Result<bool, Self::Error> {
        Ok(true)
    }

    async fn exec_request(
        &mut self,
        id: ChannelId,
        command: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        assert!(command.starts_with(b"git-upload-pack "), "only cloning is allowed");
        session.channel_success(id)?;
        let mut child = tokio::process::Command::new("git")
            .arg("upload-pack")
            .arg(&self.repo)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        self.stdin.insert(id, child.stdin.take().unwrap());
        let (handle, mut stdout) = (session.handle(), child.stdout.take().unwrap());
        tokio::spawn(async move {
            let mut buffer = vec![0; 16384];
            while let Ok(n @ 1..) = tokio::io::AsyncReadExt::read(&mut stdout, &mut buffer).await {
                let _ = handle.data(id, buffer[..n].to_vec().into()).await;
            }
            let code = child.wait().await.ok().and_then(|s| s.code()).unwrap_or(1);
            let _ = handle.exit_status_request(id, code as u32).await;
            let _ = handle.eof(id).await;
            let _ = handle.close(id).await;
        });
        Ok(())
    }

    async fn data(
        &mut self,
        id: ChannelId,
        data: &[u8],
        _: &mut Session,
    ) -> Result<(), Self::Error> {
        if let Some(stdin) = self.stdin.get_mut(&id) {
            let _ = stdin.write_all(data).await;
        }
        Ok(())
    }

    async fn channel_eof(&mut self, id: ChannelId, _: &mut Session) -> Result<(), Self::Error> {
        self.stdin.remove(&id);
        Ok(())
    }
}
