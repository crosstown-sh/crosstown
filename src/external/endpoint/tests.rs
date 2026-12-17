use super::*;
use crate::config::Config;
use russh::{
    Channel, ChannelId,
    keys::{PrivateKey, ssh_key::private::Ed25519Keypair},
    server::{self, ChannelOpenHandle, Msg, Session},
};
use serde_json::json;
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

struct Probe(Arc<AtomicUsize>);

// The loopback fixture has exactly one canned answer. It never runs an
// incoming command or accepts a credential.
impl server::Handler for Probe {
    type Error = anyhow::Error;
    async fn auth_none(&mut self, user: &str) -> Result<server::Auth> {
        ensure!(user == "fixture", "wrong user");
        Ok(server::Auth::Accept)
    }
    async fn channel_open_session(&mut self, _: Channel<Msg>, reply: ChannelOpenHandle, _: &mut Session) -> Result<()> {
        reply.accept().await;
        Ok(())
    }
    async fn exec_request(&mut self, id: ChannelId, data: &[u8], s: &mut Session) -> Result<()> {
        ensure!(data == b"uname -sm", "unexpected request");
        self.0.fetch_add(1, Ordering::SeqCst);
        s.channel_success(id)?;
        s.data(id, b"Linux x86_64\n".as_slice())?;
        s.exit_status_request(id, 0)?;
        s.eof(id)?;
        s.close(id)?;
        Ok(())
    }
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires /usr/bin/ssh and a loopback socket"]
async fn openssh_accepts_only_the_provider_key_on_a_dynamic_port() -> Result<()> {
    let cfg = Config::parse(
        r#"
[providers.lab.machine]
protocol=["/usr/bin/false"]
pinned_ssh=true
account="test"
env=["SSH_AUTH_SOCK"]
[targets.box]
kind="external"
provider="lab"
work_dir="/unused"
user="fixture"
ssh=["/usr/bin/ssh"]
identity="none"
max_job_minutes=5
included_minutes=10
"#,
    )?;
    let target = cfg.target("box")?;
    let dir = tempfile::tempdir()?;
    let state = State::at(dir.path().join("state"))?;
    let key = |n| -> PrivateKey { Ed25519Keypair::from_seed(&[n; 32]).into() };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let probes = Arc::new(AtomicUsize::new(0));
    for n in [1, 2] {
        let config = Arc::new(server::Config { keys: vec![key(n)], ..Default::default() });
        let v = json!({"address":"127.0.0.1","port":port,"host_keys":[key(1).public_key().to_openssh()?]});
        let endpoint = Fields::read(&v, target.machine.as_ref().unwrap()).endpoint(target)?;
        let mut remote = endpoint.remote(target, &state, "xt-0123456789abcdef0123456789abcdef")?;
        let destination = target.clone();
        let client = tokio::task::spawn_blocking(move || {
            remote.check_platform(&destination, Some(Instant::now() + Duration::from_secs(10)))
        });
        let (stream, _) = tokio::time::timeout(Duration::from_secs(10), listener.accept()).await??;
        let session = server::run_stream(config, stream, Probe(probes.clone())).await?;
        let result = client.await?;
        if n == 1 {
            ensure!(result?, "expected OpenSSH to trust the provider key");
        } else {
            ensure!(
                result.unwrap_err().to_string().contains("host key verification failed"),
                "changed host key must stop startup"
            );
        }
        assert_eq!(probes.load(Ordering::SeqCst), 1);
        drop(session);
    }
    Ok(())
}
