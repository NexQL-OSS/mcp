// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! A throwaway PostgreSQL and an SSH server inside the test process that
//! forwards `direct-tcpip` channels to it.

#![allow(dead_code)]

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use russh::keys::ssh_key::LineEnding;
use russh::keys::{Algorithm, HashAlg, PrivateKey, PublicKey};
use russh::server::{self, Auth, ChannelOpenHandle, Msg};
use russh::{Channel, Preferred};
use tempfile::TempDir;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::AbortHandle;

pub const USER: &str = "tester";

pub struct TempPg {
    _data: TempDir,
    child: Child,
    pub port: u16,
}

impl Drop for TempPg {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn which(bin: &str) -> Option<PathBuf> {
    Command::new("sh")
        .arg("-c")
        .arg(format!("command -v {bin}"))
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| PathBuf::from(String::from_utf8_lossy(&o.stdout).trim()))
}

/// `None` when `initdb` / `postgres` are unavailable;
/// `NEXQL_REQUIRE_LIVE_PG=1` turns that skip into a failure.
pub fn start_temp_pg() -> Option<TempPg> {
    start_temp_pg_with(None)
}

/// With `tls`, the server offers TLS with `server.crt` and `server.key` from
/// that folder.
pub fn start_temp_pg_with(tls: Option<&Path>) -> Option<TempPg> {
    let started = start_temp_pg_inner(tls);
    if started.is_none() && std::env::var("NEXQL_REQUIRE_LIVE_PG").ok().as_deref() == Some("1") {
        panic!("NEXQL_REQUIRE_LIVE_PG=1 but initdb/postgres could not start a temporary server");
    }
    started
}

fn start_temp_pg_inner(tls: Option<&Path>) -> Option<TempPg> {
    let initdb = which("initdb")?;
    let postgres = which("postgres")?;
    let data = TempDir::new().ok()?;
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .ok()?
        .local_addr()
        .ok()?
        .port();
    let status = Command::new(&initdb)
        .args(["-D", data.path().to_str()?, "-A", "trust", "-U", "spike"])
        .args(["--locale=C", "--encoding=UTF8"])
        .env("LANG", "C.UTF-8")
        .env("LC_ALL", "C.UTF-8")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .ok()?;
    if !status.success() {
        return None;
    }
    let mut command = Command::new(&postgres);
    command
        .args(["-D", data.path().to_str()?, "-p", &port.to_string()])
        .args(["-c", "listen_addresses=127.0.0.1"])
        .args(["-c", "unix_socket_directories="]);
    if let Some(dir) = tls {
        for name in ["server.crt", "server.key"] {
            std::fs::copy(dir.join(name), data.path().join(name)).ok()?;
        }
        use std::os::unix::fs::PermissionsExt as _;
        let key = data.path().join("server.key");
        std::fs::set_permissions(key, std::fs::Permissions::from_mode(0o600)).ok()?;
        command.args(["-c", "ssl=on"]);
    }
    let child = command
        .env("LANG", "C.UTF-8")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut pg = TempPg {
        _data: data,
        child,
        port,
    };
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        // Postgres writes `ready` as the 8th line of postmaster.pid once it
        // accepts connections.
        let ready = std::fs::read_to_string(pg._data.path().join("postmaster.pid"))
            .is_ok_and(|pid| pid.lines().nth(7).is_some_and(|l| l.trim() == "ready"));
        if ready {
            return Some(pg);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = pg.child.kill();
    None
}

/// What the SSH server saw.
#[derive(Default)]
pub struct Seen {
    /// Every authentication request of any kind.
    pub auth_attempts: AtomicUsize,
    pub logins: AtomicUsize,
    /// Sessions that have not ended yet.
    pub open: AtomicUsize,
    /// Channels forwarded to their target.
    pub channels: AtomicUsize,
}

struct Handler {
    key: PublicKey,
    forward: Arc<HashMap<String, SocketAddr>>,
    seen: Arc<Seen>,
}

impl server::Handler for Handler {
    type Error = russh::Error;

    async fn auth_none(&mut self, _user: &str) -> Result<Auth, Self::Error> {
        self.seen.auth_attempts.fetch_add(1, Ordering::SeqCst);
        Ok(Auth::reject())
    }

    async fn auth_password(&mut self, _user: &str, _password: &str) -> Result<Auth, Self::Error> {
        self.seen.auth_attempts.fetch_add(1, Ordering::SeqCst);
        Ok(Auth::reject())
    }

    async fn auth_publickey_offered(
        &mut self,
        user: &str,
        offer: server::PublicKeyOffer<'_>,
    ) -> Result<Auth, Self::Error> {
        self.seen.auth_attempts.fetch_add(1, Ordering::SeqCst);
        let known = self.key.key_data() == offer.public_key.key_data();
        Ok(if user == USER && known {
            Auth::Accept
        } else {
            Auth::reject()
        })
    }

    async fn auth_publickey(
        &mut self,
        user: &str,
        key: server::VerifiedPublicKey<'_>,
    ) -> Result<Auth, Self::Error> {
        self.seen.auth_attempts.fetch_add(1, Ordering::SeqCst);
        if user != USER || self.key.key_data() != key.public_key.key_data() {
            return Ok(Auth::reject());
        }
        self.seen.logins.fetch_add(1, Ordering::SeqCst);
        Ok(Auth::Accept)
    }

    /// Only names in the table lead anywhere.
    async fn channel_open_direct_tcpip(
        &mut self,
        channel: Channel<Msg>,
        host: &str,
        _port: u32,
        _from: &str,
        _from_port: u32,
        reply: ChannelOpenHandle,
        _session: &mut server::Session,
    ) -> Result<(), Self::Error> {
        let Some(&target) = self.forward.get(host) else {
            return Ok(()); // dropping `reply` refuses the channel
        };
        let Ok(mut target) = TcpStream::connect(target).await else {
            return Ok(());
        };
        reply.accept().await;
        self.seen.channels.fetch_add(1, Ordering::SeqCst);
        tokio::spawn(async move {
            let mut stream = channel.into_stream();
            let _ = tokio::io::copy_bidirectional(&mut stream, &mut target).await;
        });
        Ok(())
    }
}

pub fn ed25519() -> PrivateKey {
    PrivateKey::random(&mut russh::keys::key::safe_rng(), Algorithm::Ed25519).unwrap()
}

pub fn save_key(dir: &Path, name: &str, key: &PrivateKey) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, key.to_openssh(LineEnding::LF).unwrap().as_bytes()).unwrap();
    path
}

pub fn known_hosts_line(port: u16, key: &PrivateKey) -> String {
    format!(
        "[127.0.0.1]:{port} {}\n",
        key.public_key().to_openssh().unwrap()
    )
}

pub fn fingerprint(key: &PrivateKey) -> String {
    key.public_key().fingerprint(HashAlg::Sha256).to_string()
}

pub struct SshServer {
    pub port: u16,
    pub host_key: PrivateKey,
    /// The key that may log in, on disk.
    pub user_key: PathBuf,
    /// Holds the right host key.
    pub known_hosts: PathBuf,
    pub seen: Arc<Seen>,
    relays: Arc<Mutex<Vec<AbortHandle>>>,
    pub dir: TempDir,
}

impl SshServer {
    /// Drop the TCP connection under every SSH session.
    pub fn cut(&self) {
        for relay in self.relays.lock().unwrap().drain(..) {
            relay.abort();
        }
    }

    pub fn logins(&self) -> usize {
        self.seen.logins.load(Ordering::SeqCst)
    }

    pub async fn all_sessions_end(&self) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.seen.open.load(Ordering::SeqCst) > 0 {
            assert!(Instant::now() < deadline, "the SSH session stayed open");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

/// An SSH server with one Ed25519 host key.
pub async fn start_ssh(forward: &[(&str, u16)]) -> SshServer {
    let key = ed25519();
    start_ssh_with(forward, vec![key.clone()], key).await
}

/// `recorded` is the host key written to `known_hosts`.
pub async fn start_ssh_with(
    forward: &[(&str, u16)],
    host_keys: Vec<PrivateKey>,
    recorded: PrivateKey,
) -> SshServer {
    let dir = TempDir::new().unwrap();
    let user = ed25519();
    let user_key = save_key(dir.path(), "id_ed25519", &user);
    let forward: Arc<HashMap<String, SocketAddr>> = Arc::new(
        forward
            .iter()
            .map(|(name, port)| (name.to_string(), SocketAddr::from(([127, 0, 0, 1], *port))))
            .collect(),
    );
    let config = Arc::new(server::Config {
        keys: host_keys,
        preferred: Preferred::DEFAULT,
        auth_rejection_time: Duration::from_millis(5),
        ..Default::default()
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let known_hosts = dir.path().join("known_hosts");
    std::fs::write(&known_hosts, known_hosts_line(port, &recorded)).unwrap();
    let seen = Arc::new(Seen::default());
    let relays = Arc::new(Mutex::new(Vec::new()));
    let (seen_by_server, relays_of_server) = (Arc::clone(&seen), Arc::clone(&relays));
    let public = user.public_key().clone();
    tokio::spawn(async move {
        while let Ok((mut tcp, _)) = listener.accept().await {
            // The server talks to a pipe, so that a test can cut the TCP side.
            let (mut near, far) = tokio::io::duplex(64 * 1024);
            let seen = Arc::clone(&seen_by_server);
            seen.open.fetch_add(1, Ordering::SeqCst);
            let relay = tokio::spawn(async move {
                let _ = tokio::io::copy_bidirectional(&mut tcp, &mut near).await;
            });
            relays_of_server.lock().unwrap().push(relay.abort_handle());
            let handler = Handler {
                key: public.clone(),
                forward: Arc::clone(&forward),
                seen: Arc::clone(&seen),
            };
            let config = Arc::clone(&config);
            tokio::spawn(async move {
                if let Ok(session) = server::run_stream(config, far, handler).await {
                    let _ = session.await;
                }
            });
            tokio::spawn(async move {
                let _ = relay.await;
                seen.open.fetch_sub(1, Ordering::SeqCst);
            });
        }
    });
    SshServer {
        port,
        host_key: recorded,
        user_key,
        known_hosts,
        seen,
        relays,
        dir,
    }
}
