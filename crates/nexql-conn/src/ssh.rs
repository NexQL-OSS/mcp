// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! PostgreSQL through an SSH server.
//!
//! A connection runs straight over a `direct-tcpip` channel: no local port is
//! opened. The server's host key must already be in `known_hosts`, which is
//! only ever read. One SSH login is shared by everything that uses equal
//! [`SshParams`], and ends when its last user goes.

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::Duration;

use deadpool_postgres::Connect;
use hmac::{Hmac, Mac};
use russh::client::{self, AuthResult, Msg};
use russh::keys::PublicKeyOrCertificate;
use russh::keys::agent::AgentIdentity;
use russh::keys::agent::client::AgentClient;
use russh::keys::key::PrivateKeyWithHashAlg;
use russh::keys::{Algorithm, HashAlg, PrivateKey, PublicKey, decode_secret_key};
use russh::{AlgorithmKind, ChannelStream, Disconnect, Preferred};
use sha1::Sha1;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::task::JoinHandle;
use tokio_postgres::config::{Host, SslMode};
use tokio_postgres::tls::{MakeTlsConnect, TlsConnect, TlsStream};
use tokio_postgres::{Client, Config, Connection, NoTls};
use tokio_postgres_rustls::MakeRustlsConnect;
use zeroize::Zeroizing;

use crate::error::ConnError;
use crate::resolve::ConnectionParams;

/// For connecting and logging in, and again for opening a channel.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);

/// How to reach the SSH server in front of a database.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SshParams {
    pub host: String,
    pub port: u16,
    pub user: String,
    /// Private key file. `None`: the keys `ssh-agent` holds.
    pub key: Option<PathBuf>,
    /// `None`: `~/.ssh/known_hosts`.
    pub known_hosts: Option<PathBuf>,
}

/// Outcome of verifying an SSH host key against `known_hosts`.
#[derive(Debug, Clone, PartialEq, Eq)]
enum HostKeyCheck {
    Trusted,
    Unknown { fingerprint: String },
    Mismatch { expected: String, actual: String },
    Revoked { fingerprint: String },
}

fn hashed_host_matches(field: &str, candidate: &str) -> bool {
    let Some(rest) = field.strip_prefix("|1|") else {
        return false;
    };
    let Some((salt, hash)) = rest.split_once('|') else {
        return false;
    };
    let (Ok(salt), Ok(hash)) = (
        data_encoding::BASE64.decode(salt.as_bytes()),
        data_encoding::BASE64.decode(hash.as_bytes()),
    ) else {
        return false;
    };
    let Ok(mut mac) = <Hmac<Sha1> as Mac>::new_from_slice(&salt) else {
        return false;
    };
    mac.update(candidate.as_bytes());
    mac.verify_slice(&hash).is_ok()
}

/// OpenSSH wildcard match: `*` matches any run of characters (including none),
/// `?` matches exactly one. Comparison is ASCII case-insensitive, like
/// `match_pattern` in OpenSSH's `match.c`.
fn wildcard_match(pattern: &[u8], text: &[u8]) -> bool {
    let (mut p, mut t) = (0usize, 0usize);
    // Position after the last `*` in the pattern and the text index it is
    // currently anchored to, for backtracking.
    let mut star: Option<(usize, usize)> = None;
    while t < text.len() {
        match pattern.get(p) {
            Some(b'*') => {
                star = Some((p + 1, t));
                p += 1;
            }
            Some(&c) if c == b'?' || c.eq_ignore_ascii_case(&text[t]) => {
                p += 1;
                t += 1;
            }
            _ => match star {
                Some((after_star, anchored)) => {
                    p = after_star;
                    t = anchored + 1;
                    star = Some((after_star, anchored + 1));
                }
                None => return false,
            },
        }
    }
    pattern[p..].iter().all(|&c| c == b'*')
}

/// Result of matching a name against a `known_hosts` host field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HostFieldMatch {
    /// No pattern matched.
    None,
    /// A positive pattern matched and no negated one did.
    Matched,
    /// A `!pattern` matched: the line must not be used for this host.
    Negated,
}

/// Matches `name` against a comma-separated `known_hosts` host field, following
/// OpenSSH's `match_hostname`: a pattern prefixed with `!` that matches makes
/// the whole field fail, even when another pattern matched.
///
/// `name` is `host` for port 22 and `[host]:port` otherwise. Hashed entries
/// (`|1|salt|hash`) are compared by HMAC and never act as wildcards.
fn match_host_field(field: &str, name: &str) -> HostFieldMatch {
    let mut result = HostFieldMatch::None;
    for pattern in field.split(',') {
        let (negated, pattern) = match pattern.strip_prefix('!') {
            Some(rest) => (true, rest),
            None => (false, pattern),
        };
        if pattern.is_empty() {
            continue;
        }
        let matched = if pattern.starts_with("|1|") {
            hashed_host_matches(pattern, name)
        } else {
            wildcard_match(pattern.as_bytes(), name.as_bytes())
        };
        if matched {
            if negated {
                return HostFieldMatch::Negated;
            }
            result = HostFieldMatch::Matched;
        }
    }
    result
}

/// Verifies `actual_fingerprint` against OpenSSH `known_hosts` text content.
///
/// Understands plain, `[host]:port`, wildcard (`*`, `?`), negated (`!`) and
/// hashed (`|1|salt|hash`) host fields and `@revoked` markers.
/// `@cert-authority` lines are ignored. A key is only `Trusted` when a line
/// whose host field matches lists exactly that key.
fn verify_known_host_entry(
    known_hosts_content: &str,
    host: &str,
    port: u16,
    actual_fingerprint: &str,
) -> HostKeyCheck {
    let bracketed = format!("[{host}]:{port}");
    let lookup_name = if port == 22 { host } else { bracketed.as_str() };
    let mut matched_host_expected: Option<String> = None;
    let mut trusted = false;

    for raw_line in known_hosts_content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace().peekable();
        let revoked = parts.next_if_eq(&"@revoked").is_some();
        if parts.peek().is_some_and(|p| p.starts_with('@')) {
            continue;
        }
        let Some(hosts_field) = parts.next() else {
            continue;
        };
        let Some(key_type_or_fp) = parts.next() else {
            continue;
        };
        let key_blob = parts.next();

        let host_matches = match match_host_field(hosts_field, lookup_name) {
            HostFieldMatch::Matched => true,
            HostFieldMatch::Negated => false,
            // A literal `[host]:22` entry is accepted too, as some tools
            // write it. Wildcards are not widened this way.
            HostFieldMatch::None => {
                port == 22
                    && hosts_field
                        .split(',')
                        .any(|h| h.eq_ignore_ascii_case(&bracketed))
            }
        };
        if !host_matches {
            continue;
        }

        let candidate_fp = if key_type_or_fp.starts_with("SHA256:") {
            key_type_or_fp.to_string()
        } else if let Some(b64) = key_blob {
            if let Ok(pk) = PublicKey::from_openssh(&format!("{key_type_or_fp} {b64}")) {
                pk.fingerprint(HashAlg::Sha256).to_string()
            } else {
                continue;
            }
        } else {
            continue;
        };

        if candidate_fp == actual_fingerprint {
            if revoked {
                return HostKeyCheck::Revoked {
                    fingerprint: candidate_fp,
                };
            }
            trusted = true;
        } else if !revoked {
            matched_host_expected.get_or_insert(candidate_fp);
        }
    }

    if trusted {
        return HostKeyCheck::Trusted;
    }
    match matched_host_expected {
        Some(expected) => HostKeyCheck::Mismatch {
            expected,
            actual: actual_fingerprint.to_string(),
        },
        None => HostKeyCheck::Unknown {
            fingerprint: actual_fingerprint.to_string(),
        },
    }
}

/// Host key types `known_hosts` records for this server, so that they are asked
/// for first, as OpenSSH does. Without this, a server with several keys can
/// offer one that was never recorded and look like a changed key. It only
/// orders what is offered: the key is checked the same way.
fn recorded_key_types(content: &str, host: &str, port: u16) -> Vec<Algorithm> {
    let bracketed = format!("[{host}]:{port}");
    let lookup_name = if port == 22 { host } else { bracketed.as_str() };
    content
        .lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let hosts = parts.next().filter(|h| !h.starts_with(['#', '@']))?;
            (match_host_field(hosts, lookup_name) == HostFieldMatch::Matched)
                .then(|| parts.next())
                .flatten()
                .and_then(|kind| Algorithm::new(kind).ok())
        })
        .collect()
}

fn preferred_for(known: &[Algorithm]) -> Preferred {
    let recorded = |offered: &Algorithm| {
        known.iter().any(|k| match (k, offered) {
            (Algorithm::Rsa { .. }, Algorithm::Rsa { .. }) => true,
            _ => k == offered,
        })
    };
    let mut keys = Preferred::DEFAULT.key.into_owned();
    keys.sort_by_key(|k| !recorded(k));
    Preferred {
        key: Cow::Owned(keys),
        ..Preferred::DEFAULT
    }
}

/// Why the handshake refused the server's key.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Refusal {
    Key(HostKeyCheck),
    NoKnownHosts(String),
    Certificate,
}

struct HostKeyHandler {
    host: String,
    port: u16,
    known_hosts: PathBuf,
    refused: Arc<Mutex<Option<Refusal>>>,
}

impl HostKeyHandler {
    fn check(&self, offered: &PublicKeyOrCertificate) -> Result<(), Refusal> {
        // Host certificates are not asked for (`@cert-authority` lines are
        // not supported), so one that comes anyway is refused.
        let PublicKeyOrCertificate::PublicKey { key, .. } = offered else {
            return Err(Refusal::Certificate);
        };
        let fingerprint = key.fingerprint(HashAlg::Sha256).to_string();
        let content =
            std::fs::read(&self.known_hosts).map_err(|e| Refusal::NoKnownHosts(e.to_string()))?;
        match verify_known_host_entry(
            &String::from_utf8_lossy(&content),
            &self.host,
            self.port,
            &fingerprint,
        ) {
            HostKeyCheck::Trusted => Ok(()),
            other => Err(Refusal::Key(other)),
        }
    }
}

impl client::Handler for HostKeyHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        match self.check(server_public_key) {
            Ok(()) => Ok(true),
            Err(refusal) => {
                if let Ok(mut slot) = self.refused.lock() {
                    *slot = Some(refusal);
                }
                Ok(false)
            }
        }
    }
}

fn refusal_message(ssh: &SshParams, known_hosts: &Path, refusal: Refusal) -> String {
    let SshParams {
        host, port, user, ..
    } = ssh;
    let file = known_hosts.display();
    match refusal {
        Refusal::Key(HostKeyCheck::Unknown { fingerprint }) => {
            let mut command = String::from("ssh");
            if *port != 22 {
                command.push_str(&format!(" -p {port}"));
            }
            if ssh.known_hosts.is_some() {
                command.push_str(&format!(" -o UserKnownHostsFile={file}"));
            }
            format!(
                "the host key of {host} port {port} is not known (fingerprint {fingerprint}, \
                 looked up in {file}). To check and record the key, connect once with \
                 `{command} {user}@{host}`"
            )
        }
        Refusal::Key(HostKeyCheck::Mismatch { expected, actual }) => format!(
            "the host key of {host} port {port} does not match {file} (expected {expected}, got \
             {actual}). This can be an interception (man-in-the-middle attack). If the server's \
             key really changed, check the new fingerprint with its administrator before you \
             remove the old line"
        ),
        Refusal::Key(HostKeyCheck::Revoked { fingerprint }) => format!(
            "the host key of {host} port {port} is marked @revoked in {file} ({fingerprint})"
        ),
        Refusal::Key(HostKeyCheck::Trusted) => format!("the host key of {host} was refused"),
        Refusal::NoKnownHosts(e) => format!(
            "cannot read {file} ({e}), so the host key of {host} port {port} cannot be checked. \
             Connect once with `ssh {user}@{host}` to check and record the key, or set \
             ssh_known_hosts"
        ),
        Refusal::Certificate => format!(
            "{host} port {port} offered a host certificate, which nexql-mcp does not check. It \
             needs a plain host key recorded in {file}"
        ),
    }
}

/// Names what an old server is missing, so its administrator can turn it on.
fn no_common_algorithm(host: &str, kind: &AlgorithmKind, theirs: &[String]) -> String {
    let what = match kind {
        AlgorithmKind::Kex => "key exchange",
        AlgorithmKind::Key => "host key type",
        AlgorithmKind::Cipher => "cipher",
        AlgorithmKind::Mac => "MAC (message check)",
        AlgorithmKind::Compression => "compression",
    };
    format!(
        "{host} has no {what} that nexql-mcp supports. It offers only: {}. \
         A newer one has to be turned on in the SSH server's settings",
        theirs.join(", ")
    )
}

type Session = client::Handle<HostKeyHandler>;

/// The hash to sign with: RSA keys need one, and SHA-1 is never used.
async fn signature_hash(
    session: &Session,
    host: &str,
    algorithm: &Algorithm,
) -> Result<Option<HashAlg>, String> {
    if !matches!(algorithm, Algorithm::Rsa { .. }) {
        return Ok(None);
    }
    match session.best_supported_rsa_hash().await {
        Ok(Some(Some(hash))) => Ok(Some(hash)),
        Ok(Some(None)) => Err(format!(
            "{host} accepts RSA keys only with ssh-rsa (SHA-1) signatures, which nexql-mcp does \
             not make. Use an Ed25519 key, or turn on rsa-sha2-512 in the SSH server's settings"
        )),
        // The server did not say; every OpenSSH since 7.2 takes this one.
        Ok(None) => Ok(Some(HashAlg::Sha512)),
        Err(e) => Err(e.to_string()),
    }
}

/// True when the key text is encrypted. OpenSSH keys say so in their header;
/// PEM keys are marked `ENCRYPTED`.
fn key_is_encrypted(content: &str) -> bool {
    if content.contains("-----BEGIN OPENSSH PRIVATE KEY-----") {
        return PrivateKey::from_openssh(content).is_ok_and(|k| k.is_encrypted());
    }
    content.contains("-----BEGIN ENCRYPTED PRIVATE KEY-----")
        || content.contains("Proc-Type: 4,ENCRYPTED")
}

/// Public half of a key file without decrypting it: OpenSSH keys store it in
/// clear, otherwise the `.pub` file next to it is used.
fn public_key_of(content: &str, path: &Path) -> Option<PublicKey> {
    if let Ok(key) = PrivateKey::from_openssh(content) {
        return Some(key.public_key().clone());
    }
    let mut pub_path = path.as_os_str().to_owned();
    pub_path.push(".pub");
    russh::keys::load_public_key(PathBuf::from(pub_path)).ok()
}

/// The key in a file. There is no passphrase setting: an encrypted key is only
/// usable through `ssh-agent`.
fn decode_private_key(content: &str, path: &Path) -> Result<PrivateKey, String> {
    let shown = path.display();
    if key_is_encrypted(content) {
        return Err(format!(
            "the key {shown} is encrypted, and ssh-agent does not offer it. Run \
             `ssh-add {shown}` (the agent is found through SSH_AUTH_SOCK; a PEM key also needs \
             {shown}.pub next to it)"
        ));
    }
    decode_secret_key(content, None).map_err(|e| format!("load private key {shown}: {e}"))
}

/// The running `ssh-agent`: `SSH_AUTH_SOCK` on Unix, the OpenSSH agent's named
/// pipe on Windows (`SSH_AUTH_SOCK` names another pipe when set).
#[cfg(unix)]
async fn connect_agent() -> Result<AgentClient<tokio::net::UnixStream>, russh::keys::Error> {
    AgentClient::connect_env().await
}

#[cfg(windows)]
async fn connect_agent()
-> Result<AgentClient<tokio::net::windows::named_pipe::NamedPipeClient>, russh::keys::Error> {
    let pipe =
        std::env::var_os("SSH_AUTH_SOCK").unwrap_or_else(|| r"\\.\pipe\openssh-ssh-agent".into());
    AgentClient::connect_named_pipe(pipe).await
}

/// Tries the `ssh-agent` identity that matches `public`, if an agent is
/// running and holds it. Agent problems are not errors here: the key file is
/// the fallback.
async fn try_agent_key(session: &mut Session, ssh: &SshParams, public: &PublicKey) -> bool {
    let Ok(mut agent) = connect_agent().await else {
        return false;
    };
    let Ok(identities) = agent.request_identities().await else {
        return false;
    };
    let Some(key) = identities.into_iter().find_map(|identity| match identity {
        AgentIdentity::PublicKey { key, .. } if key.key_data() == public.key_data() => Some(key),
        _ => None,
    }) else {
        return false;
    };
    let Ok(hash) = signature_hash(session, &ssh.host, &key.algorithm()).await else {
        return false;
    };
    session
        .authenticate_publickey_with(&ssh.user, key, hash, &mut agent)
        .await
        .is_ok_and(|result| result.success())
}

async fn authenticate_with_file(
    session: &mut Session,
    ssh: &SshParams,
    path: &Path,
) -> Result<AuthResult, String> {
    let content = Zeroizing::new(
        std::fs::read_to_string(path)
            .map_err(|e| format!("read private key {}: {e}", path.display()))?,
    );
    if let Some(public) = public_key_of(&content, path)
        && try_agent_key(session, ssh, &public).await
    {
        return Ok(AuthResult::Success);
    }
    let key = decode_private_key(&content, path)?;
    let hash = signature_hash(session, &ssh.host, &key.algorithm()).await?;
    session
        .authenticate_publickey(&ssh.user, PrivateKeyWithHashAlg::new(Arc::new(key), hash))
        .await
        .map_err(|e| e.to_string())
}

async fn authenticate_with_agent(
    session: &mut Session,
    ssh: &SshParams,
) -> Result<AuthResult, String> {
    let unreachable =
        |e: russh::keys::Error| format!("ssh-agent: {e}. Start it and run ssh-add, or set ssh_key");
    let mut agent = connect_agent().await.map_err(unreachable)?;
    let identities = agent.request_identities().await.map_err(unreachable)?;
    if identities.is_empty() {
        return Err("ssh-agent holds no keys (run ssh-add, or set ssh_key)".into());
    }
    let mut last = None;
    // An RSA key the server cannot use does not stop the others.
    let mut unusable = None;
    for identity in identities {
        // A certificate also comes as a plain key.
        let AgentIdentity::PublicKey { key, .. } = identity else {
            continue;
        };
        let hash = match signature_hash(session, &ssh.host, &key.algorithm()).await {
            Ok(hash) => hash,
            Err(e) => {
                unusable = Some(e);
                continue;
            }
        };
        let result = session
            .authenticate_publickey_with(&ssh.user, key, hash, &mut agent)
            .await
            .map_err(|e| format!("ssh-agent: {e}"))?;
        let done = result.success();
        last = Some(result);
        if done {
            break;
        }
    }
    match (last, unusable) {
        (Some(result), _) => Ok(result),
        (None, Some(e)) => Err(e),
        (None, None) => Err("ssh-agent holds no plain keys, only certificates".into()),
    }
}

async fn authenticate(session: &mut Session, ssh: &SshParams) -> Result<(), String> {
    let result = match &ssh.key {
        Some(path) => authenticate_with_file(session, ssh, path).await?,
        None => authenticate_with_agent(session, ssh).await?,
    };
    match result {
        AuthResult::Success => Ok(()),
        AuthResult::Failure {
            partial_success: true,
            remaining_methods,
        } => Err(format!(
            "{} accepted the first step for user {} and asks for another one ({}), which \
             nexql-mcp does not support",
            ssh.host,
            ssh.user,
            remaining_methods
                .iter()
                .map(<&str>::from)
                .collect::<Vec<_>>()
                .join(", ")
        )),
        AuthResult::Failure { .. } => Err(format!(
            "{} rejected the login for user {}",
            ssh.host, ssh.user
        )),
    }
}

/// TCP connection, host key check, login.
async fn open_session(ssh: &SshParams) -> Result<Session, String> {
    let known_hosts = match &ssh.known_hosts {
        Some(path) => path.clone(),
        None => std::env::home_dir()
            .filter(|home| !home.as_os_str().is_empty())
            .ok_or("no home folder to find known_hosts in: set ssh_known_hosts")?
            .join(".ssh")
            .join("known_hosts"),
    };
    let address = ssh.host.trim_start_matches('[').trim_end_matches(']');
    let stream = TcpStream::connect((address, ssh.port))
        .await
        .map_err(|e| format!("connect to {} port {}: {e}", ssh.host, ssh.port))?;
    let _ = stream.set_nodelay(true);
    // OpenSSH records names in lower case, which matters for hashed entries.
    let host = address.to_ascii_lowercase();
    let recorded = std::fs::read(&known_hosts)
        .map(|c| recorded_key_types(&String::from_utf8_lossy(&c), &host, ssh.port))
        .unwrap_or_default();
    let refused = Arc::new(Mutex::new(None));
    let handler = HostKeyHandler {
        host,
        port: ssh.port,
        known_hosts: known_hosts.clone(),
        refused: Arc::clone(&refused),
    };
    let config = Arc::new(client::Config {
        keepalive_interval: Some(Duration::from_secs(30)),
        preferred: preferred_for(&recorded),
        ..Default::default()
    });
    let mut session = match client::connect_stream(config, stream, handler).await {
        Ok(session) => session,
        Err(e) => {
            let refusal = refused.lock().ok().and_then(|mut slot| slot.take());
            return Err(match (refusal, e) {
                (Some(refusal), _) => refusal_message(ssh, &known_hosts, refusal),
                (None, russh::Error::NoCommonAlgo { kind, theirs, .. }) => {
                    no_common_algorithm(&ssh.host, &kind, &theirs)
                }
                (None, e) => format!("connect to {} port {}: {e}", ssh.host, ssh.port),
            });
        }
    };
    authenticate(&mut session, ssh).await?;
    Ok(session)
}

/// One logged-in SSH session. Dropping it disconnects.
pub(crate) struct Tunnel {
    session: Option<Session>,
}

impl Tunnel {
    fn session(&self) -> &Session {
        self.session.as_ref().expect("present until drop")
    }
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        let Some(session) = self.session.take() else {
            return;
        };
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let _ = session
                    .disconnect(Disconnect::ByApplication, "", "en")
                    .await;
            });
        }
    }
}

type Slot = Arc<tokio::sync::Mutex<Weak<Tunnel>>>;

/// The live session for each set of settings. Holding only `Weak`, it keeps
/// none of them open.
static TUNNELS: LazyLock<Mutex<HashMap<SshParams, Slot>>> = LazyLock::new(Mutex::default);

fn slot(ssh: &SshParams) -> Slot {
    let mut tunnels = TUNNELS.lock().unwrap_or_else(|e| e.into_inner());
    Arc::clone(tunnels.entry(ssh.clone()).or_default())
}

/// The session for `ssh`, logging in when there is no live one. The lock is
/// held during the login, so parallel callers log in once.
async fn shared(ssh: &SshParams) -> Result<Arc<Tunnel>, String> {
    let slot = slot(ssh);
    let mut current = slot.lock().await;
    if let Some(tunnel) = current.upgrade()
        && !tunnel.session().is_closed()
    {
        return Ok(tunnel);
    }
    let session = tokio::time::timeout(CONNECT_TIMEOUT, open_session(ssh))
        .await
        .map_err(|_| format!("timed out logging in to {} port {}", ssh.host, ssh.port))??;
    let tunnel = Arc::new(Tunnel {
        session: Some(session),
    });
    *current = Arc::downgrade(&tunnel);
    Ok(tunnel)
}

/// Stop handing out `dead`, unless it was replaced already.
async fn forget(ssh: &SshParams, dead: &Arc<Tunnel>) {
    let slot = slot(ssh);
    let mut current = slot.lock().await;
    if std::ptr::eq(current.as_ptr(), Arc::as_ptr(dead)) {
        *current = Weak::new();
    }
}

type SshStream = ChannelStream<Msg>;

/// A channel to `host:port` as the SSH server sees it. A session that turns
/// out to be dead is replaced once.
async fn open_channel(
    ssh: &SshParams,
    host: &str,
    port: u16,
) -> Result<(SshStream, Arc<Tunnel>), String> {
    let mut retried = false;
    loop {
        let tunnel = shared(ssh).await?;
        let open =
            tunnel
                .session()
                .channel_open_direct_tcpip(host, u32::from(port), "127.0.0.1", 0);
        let failed = |why: String| {
            format!(
                "{} could not open a connection to {host} port {port}: {why}",
                ssh.host
            )
        };
        match tokio::time::timeout(CONNECT_TIMEOUT, open).await {
            Ok(Ok(channel)) => return Ok((channel.into_stream(), tunnel)),
            // The session works; the database is what it cannot reach.
            Ok(Err(russh::Error::ChannelOpenFailure(reason))) => {
                return Err(failed(format!("{reason:?}")));
            }
            Ok(Err(e)) => {
                forget(ssh, &tunnel).await;
                if retried {
                    return Err(failed(e.to_string()));
                }
                retried = true;
            }
            Err(_) => {
                // Possibly a dead network: the next connection logs in again.
                forget(ssh, &tunnel).await;
                return Err(failed("timed out".into()));
            }
        }
    }
}

/// Where the database is, as the SSH server sees it.
struct DatabaseAddress {
    /// Name the server's TLS certificate is checked against.
    name: String,
    /// Host the SSH server connects to.
    dial: String,
    port: u16,
}

const UNIX_SOCKET: &str = "ssh_host cannot be used with a Unix socket: set the database host to \
a name or address the SSH server can connect to, such as localhost";

fn database_address(config: &Config) -> Result<DatabaseAddress, String> {
    let hosts = config.get_hosts();
    let hostaddrs = config.get_hostaddrs();
    if hosts.len() > 1 || hostaddrs.len() > 1 {
        return Err("only one database host can be reached through ssh_host".into());
    }
    let name = match hosts.first() {
        Some(Host::Tcp(name)) if name.starts_with('/') => return Err(UNIX_SOCKET.into()),
        Some(Host::Tcp(name)) => name
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_string(),
        #[cfg(unix)]
        Some(Host::Unix(_)) => return Err(UNIX_SOCKET.into()),
        None => String::new(),
    };
    let dial = hostaddrs
        .first()
        .map(ToString::to_string)
        .unwrap_or_else(|| name.clone());
    if dial.is_empty() {
        return Err("ssh_host needs a database host, such as localhost".into());
    }
    Ok(DatabaseAddress {
        name,
        dial,
        port: config.get_ports().first().copied().unwrap_or(5432),
    })
}

/// Refuse settings that cannot go through SSH, before anything connects.
pub(crate) fn check_database_address(params: &ConnectionParams) -> Result<(), String> {
    match params.host.as_deref() {
        None if params.url.is_none() => {
            return Err(
                "ssh_host needs `host` or `url`: the database as the SSH server sees it, \
                        such as host = \"localhost\""
                    .into(),
            );
        }
        Some(host) if host.starts_with('/') || host.to_ascii_lowercase().starts_with("%2f") => {
            return Err(UNIX_SOCKET.into());
        }
        _ => {}
    }
    // A URL that does not parse is reported when it is used.
    match crate::tls::pg_config_from_params(params) {
        Ok(config) => database_address(&config).map(drop),
        Err(_) => Ok(()),
    }
}

fn tls_for<T>(mut make: T, name: &str) -> Result<T::TlsConnect, ConnError>
where
    T: MakeTlsConnect<SshStream>,
    T::Error: std::fmt::Display,
{
    make.make_tls_connect(name)
        .map_err(|e| ConnError::Config(format!("TLS host name {name:?}: {e}")))
}

/// Drive the connection in a task that keeps the SSH session open.
fn drive<S>(connection: Connection<SshStream, S>, tunnel: Arc<Tunnel>) -> JoinHandle<()>
where
    S: TlsStream + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let _tunnel = tunnel;
        if let Err(e) = connection.await {
            tracing::error!(error = %e, "postgres connection error in background worker");
        }
    })
}

async fn handshake<T>(
    config: &Config,
    stream: SshStream,
    tls: T,
    tunnel: Arc<Tunnel>,
) -> Result<(Client, JoinHandle<()>), ConnError>
where
    T: TlsConnect<SshStream>,
    T::Stream: Send + 'static,
{
    let (client, connection) = config.connect_raw(stream, tls).await?;
    Ok((client, drive(connection, tunnel)))
}

/// A PostgreSQL connection through `ssh`. `tls` is `None` for the modes that
/// do not use TLS, exactly as without SSH.
pub(crate) async fn connect(
    ssh: &SshParams,
    config: &Config,
    tls: Option<MakeRustlsConnect>,
) -> Result<(Client, JoinHandle<()>, Arc<Tunnel>), ConnError> {
    let address = database_address(config).map_err(ConnError::Ssh)?;
    let (stream, tunnel) = open_channel(ssh, &address.dial, address.port)
        .await
        .map_err(ConnError::Ssh)?;
    let held = Arc::clone(&tunnel);
    let (client, task) = match tls {
        Some(make) => handshake(config, stream, tls_for(make, &address.name)?, tunnel).await?,
        None => handshake(config, stream, NoTls, tunnel).await?,
    };
    Ok((client, task, held))
}

/// Send a cancel request for `token` through `ssh`.
pub(crate) async fn cancel(
    ssh: &SshParams,
    config: &Config,
    tls: Option<MakeRustlsConnect>,
    token: &tokio_postgres::CancelToken,
) -> Result<(), ConnError> {
    let address = database_address(config).map_err(ConnError::Ssh)?;
    let (stream, _tunnel) = open_channel(ssh, &address.dial, address.port)
        .await
        .map_err(ConnError::Ssh)?;
    match tls {
        Some(make) => {
            token
                .cancel_query_raw(stream, tls_for(make, &address.name)?)
                .await?
        }
        None => token.cancel_query_raw(stream, NoTls).await?,
    }
    Ok(())
}

/// Opens a pool's connections through SSH, and keeps the session between them.
pub(crate) struct SshConnect {
    ssh: SshParams,
    tls: Option<MakeRustlsConnect>,
    tunnel: Mutex<Option<Arc<Tunnel>>>,
}

impl SshConnect {
    pub(crate) fn new(
        ssh: SshParams,
        config: &Config,
        tls: Option<MakeRustlsConnect>,
    ) -> Result<Self, ConnError> {
        database_address(config).map_err(ConnError::Ssh)?;
        Ok(Self {
            ssh,
            tls,
            tunnel: Mutex::new(None),
        })
    }
}

type Connected<'a> = std::pin::Pin<
    Box<dyn Future<Output = Result<(Client, JoinHandle<()>), tokio_postgres::Error>> + Send + 'a>,
>;

impl Connect for SshConnect {
    fn connect(&self, config: &Config) -> Connected<'_> {
        let config = config.clone();
        Box::pin(async move {
            match connect(&self.ssh, &config, self.tls.clone()).await {
                Ok((client, task, tunnel)) => {
                    *self.tunnel.lock().unwrap_or_else(|e| e.into_inner()) = Some(tunnel);
                    Ok((client, task))
                }
                Err(ConnError::Postgres(e)) => Err(e),
                Err(e) => Err(as_postgres_error(e.to_string()).await),
            }
        })
    }
}

/// A stream on which everything fails with one message.
struct Failed(String);

impl Failed {
    fn error(&self) -> std::io::Error {
        std::io::Error::other(self.0.clone())
    }
}

impl AsyncRead for Failed {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
        _buf: &mut ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Err(self.error()))
    }
}

impl AsyncWrite for Failed {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
        _buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::task::Poll::Ready(Err(self.error()))
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Err(self.error()))
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Err(self.error()))
    }
}

/// `tokio_postgres::Error` has no constructor and a pool connector may only
/// return that type, so the message travels as the I/O cause of one.
async fn as_postgres_error(message: String) -> tokio_postgres::Error {
    let mut config = Config::new();
    config.user("ssh").ssl_mode(SslMode::Disable);
    config
        .connect_raw(Failed(message), NoTls)
        .await
        .err()
        .expect("a stream that only fails cannot connect")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_hosts_verification_trusted_unknown_mismatch() {
        let kh = "\
# comment
db.example.com SHA256:abcdef123456
[bastion.example.com]:2222 SHA256:999888777
@revoked old.example.com SHA256:leaked
";
        assert_eq!(
            verify_known_host_entry(kh, "db.example.com", 22, "SHA256:abcdef123456"),
            HostKeyCheck::Trusted
        );
        assert_eq!(
            verify_known_host_entry(kh, "bastion.example.com", 2222, "SHA256:999888777"),
            HostKeyCheck::Trusted
        );
        assert_eq!(
            verify_known_host_entry(kh, "db.example.com", 22, "SHA256:evil_mitm"),
            HostKeyCheck::Mismatch {
                expected: "SHA256:abcdef123456".into(),
                actual: "SHA256:evil_mitm".into(),
            }
        );
        assert_eq!(
            verify_known_host_entry(kh, "new-host.internal", 22, "SHA256:newfp"),
            HostKeyCheck::Unknown {
                fingerprint: "SHA256:newfp".into(),
            }
        );
        assert_eq!(
            verify_known_host_entry(kh, "old.example.com", 22, "SHA256:leaked"),
            HostKeyCheck::Revoked {
                fingerprint: "SHA256:leaked".into(),
            }
        );
    }

    #[test]
    fn hashed_known_hosts_entries_match() {
        let salt = b"0123456789abcdefghij";
        let line = |name: &str| {
            let mut mac = <Hmac<Sha1> as Mac>::new_from_slice(salt).unwrap();
            mac.update(name.as_bytes());
            format!(
                "|1|{}|{} SHA256:hashedfp\n",
                data_encoding::BASE64.encode(salt),
                data_encoding::BASE64.encode(&mac.finalize().into_bytes()),
            )
        };
        assert_eq!(
            verify_known_host_entry(&line("secret.host"), "secret.host", 22, "SHA256:hashedfp"),
            HostKeyCheck::Trusted
        );
        assert_eq!(
            verify_known_host_entry(
                &line("[secret.host]:2200"),
                "secret.host",
                2200,
                "SHA256:hashedfp"
            ),
            HostKeyCheck::Trusted
        );
        assert!(matches!(
            verify_known_host_entry(&line("secret.host"), "other.host", 22, "SHA256:hashedfp"),
            HostKeyCheck::Unknown { .. }
        ));
    }

    #[test]
    fn wildcards_follow_openssh_rules() {
        assert!(wildcard_match(b"*.example.com", b"db.example.com"));
        assert!(wildcard_match(b"*.example.com", b"a.b.example.com"));
        assert!(!wildcard_match(b"*.example.com", b"example.com"));
        assert!(wildcard_match(b"db?.internal", b"db1.internal"));
        assert!(!wildcard_match(b"db?.internal", b"db12.internal"));
        assert!(wildcard_match(b"DB.Example.COM", b"db.example.com"));
        assert!(wildcard_match(b"*", b"anything"));
        assert!(wildcard_match(b"a*b*c", b"aXXbYYbc"));
        assert!(!wildcard_match(b"a*b*c", b"aXXbYYb"));
        assert!(wildcard_match(b"10.0.*.?", b"10.0.12.7"));
        assert!(wildcard_match(
            b"[*.example.com]:2222",
            b"[db.example.com]:2222"
        ));
        assert!(!wildcard_match(
            b"[*.example.com]:2222",
            b"[db.example.com]:22"
        ));
    }

    #[test]
    fn negated_patterns_veto_the_whole_line() {
        assert_eq!(
            match_host_field("*.example.com,!bad.example.com", "bad.example.com"),
            HostFieldMatch::Negated
        );
        // Order does not matter: the negation still wins.
        assert_eq!(
            match_host_field("!bad.example.com,*.example.com", "bad.example.com"),
            HostFieldMatch::Negated
        );
        assert_eq!(
            match_host_field("*.example.com,!bad.example.com", "good.example.com"),
            HostFieldMatch::Matched
        );
        // A lone negation never matches anything positively.
        assert_eq!(
            match_host_field("!bad.example.com", "good.example.com"),
            HostFieldMatch::None
        );
        assert_eq!(match_host_field("a,,b", "c"), HostFieldMatch::None);
    }

    #[test]
    fn wildcard_known_hosts_entries_are_matched() {
        let kh = "\
*.corp.example SHA256:corpkey
[*.corp.example]:2222 SHA256:altport
db?.lab SHA256:labkey
*.corp.example,!rogue.corp.example SHA256:negated
";
        assert_eq!(
            verify_known_host_entry(kh, "pg.corp.example", 22, "SHA256:corpkey"),
            HostKeyCheck::Trusted
        );
        assert_eq!(
            verify_known_host_entry(kh, "pg.corp.example", 2222, "SHA256:altport"),
            HostKeyCheck::Trusted
        );
        // The port-22 wildcard must not vouch for another port.
        assert_eq!(
            verify_known_host_entry(kh, "pg.corp.example", 2222, "SHA256:corpkey"),
            HostKeyCheck::Mismatch {
                expected: "SHA256:altport".into(),
                actual: "SHA256:corpkey".into(),
            }
        );
        assert_eq!(
            verify_known_host_entry(kh, "db7.lab", 22, "SHA256:labkey"),
            HostKeyCheck::Trusted
        );
        // A wildcard entry with another key is a mismatch, not unknown.
        assert!(matches!(
            verify_known_host_entry(kh, "pg.corp.example", 22, "SHA256:mitm"),
            HostKeyCheck::Mismatch { .. }
        ));
        assert!(matches!(
            verify_known_host_entry(kh, "db77.lab", 22, "SHA256:labkey"),
            HostKeyCheck::Unknown { .. }
        ));
    }

    #[test]
    fn a_negated_host_is_never_trusted_by_that_line() {
        let kh = "*.corp.example,!rogue.corp.example SHA256:corpkey\n";
        assert_eq!(
            verify_known_host_entry(kh, "pg.corp.example", 22, "SHA256:corpkey"),
            HostKeyCheck::Trusted
        );
        // The excluded host gets no trust from the line and must be confirmed.
        assert_eq!(
            verify_known_host_entry(kh, "rogue.corp.example", 22, "SHA256:corpkey"),
            HostKeyCheck::Unknown {
                fingerprint: "SHA256:corpkey".into(),
            }
        );
        // Negation also stops the old literal `[host]:22` fallback.
        let kh = "[rogue.corp.example]:22,!rogue.corp.example SHA256:corpkey\n";
        assert!(matches!(
            verify_known_host_entry(kh, "rogue.corp.example", 22, "SHA256:corpkey"),
            HostKeyCheck::Unknown { .. }
        ));
    }

    #[test]
    fn revoked_wildcards_and_comma_lists() {
        let kh = "\
@revoked *.corp.example SHA256:leaked
alpha.corp.example,beta.corp.example SHA256:leaked
gamma.corp.example,delta.corp.example SHA256:good
";
        assert!(matches!(
            verify_known_host_entry(kh, "alpha.corp.example", 22, "SHA256:leaked"),
            HostKeyCheck::Revoked { .. }
        ));
        assert_eq!(
            verify_known_host_entry(kh, "delta.corp.example", 22, "SHA256:good"),
            HostKeyCheck::Trusted
        );
    }

    #[test]
    fn negated_hashed_entries_veto() {
        let salt = b"0123456789abcdefghij";
        let mut mac = <Hmac<Sha1> as Mac>::new_from_slice(salt).unwrap();
        mac.update(b"secret.host");
        let hashed = format!(
            "|1|{}|{}",
            data_encoding::BASE64.encode(salt),
            data_encoding::BASE64.encode(&mac.finalize().into_bytes()),
        );
        let kh = format!("*,!{hashed} SHA256:any\n");
        assert!(matches!(
            verify_known_host_entry(&kh, "secret.host", 22, "SHA256:any"),
            HostKeyCheck::Unknown { .. }
        ));
        assert_eq!(
            verify_known_host_entry(&kh, "other.host", 22, "SHA256:any"),
            HostKeyCheck::Trusted
        );
    }

    fn test_key() -> PrivateKey {
        let pair = russh::keys::ssh_key::private::Ed25519Keypair::from_seed(&[9u8; 32]);
        PrivateKey::from(pair)
    }

    fn openssh_text(key: &PrivateKey) -> String {
        key.to_openssh(russh::keys::ssh_key::LineEnding::LF)
            .unwrap()
            .to_string()
    }

    #[test]
    fn an_encrypted_key_file_points_to_ssh_add() {
        let plain = test_key();
        let encrypted = plain
            .encrypt(&mut russh::keys::key::safe_rng(), "correct horse")
            .unwrap();
        let text = openssh_text(&encrypted);
        let path = Path::new("/nonexistent/id_ed25519");

        assert!(key_is_encrypted(&text));
        let error = decode_private_key(&text, path).unwrap_err();
        assert!(
            error.contains("`ssh-add /nonexistent/id_ed25519`"),
            "{error}"
        );
        // The public half is readable without the passphrase, so a key that
        // ssh-agent already holds is used.
        let public = public_key_of(&text, path).unwrap();
        assert_eq!(public.key_data(), plain.public_key().key_data());

        let text = openssh_text(&plain);
        assert!(!key_is_encrypted(&text));
        assert!(decode_private_key(&text, path).is_ok());
    }

    #[test]
    fn hashed_known_hosts_fields_that_are_malformed_never_match() {
        for field in [
            "|2|c2FsdA==|aGFzaA==",
            "|1|c2FsdA==",
            "|1|!!|aGFzaA==",
            "|1|c2FsdA==|!!",
        ] {
            assert!(!hashed_host_matches(field, "db.example.com"), "{field}");
            let kh = format!("{field} SHA256:any\n");
            assert!(matches!(
                verify_known_host_entry(&kh, "db.example.com", 22, "SHA256:any"),
                HostKeyCheck::Unknown { .. }
            ));
        }
    }

    #[test]
    fn full_key_lines_are_checked_and_junk_lines_are_skipped() {
        let key = test_key();
        let public = key.public_key().clone();
        let fp = public.fingerprint(HashAlg::Sha256).to_string();
        let line = public.to_openssh().unwrap();
        let (kind, blob) = line.split_once(' ').unwrap();
        let kh = format!(
            "\
@cert-authority *.example.com {line}
lonely-host-field
db.example.com {kind}
db.example.com {kind} not-base64!!
db.example.com {line}
@revoked old.example.com {line}
[bracketed.example.com]:22 {line}
"
        );
        // `blob` is the base64 part; the full line is what known_hosts stores.
        assert!(!blob.is_empty());
        assert_eq!(
            verify_known_host_entry(&kh, "db.example.com", 22, &fp),
            HostKeyCheck::Trusted
        );
        assert_eq!(
            verify_known_host_entry(&kh, "bracketed.example.com", 22, &fp),
            HostKeyCheck::Trusted,
            "a literal [host]:22 entry is accepted"
        );
        assert_eq!(
            verify_known_host_entry(&kh, "old.example.com", 22, &fp),
            HostKeyCheck::Revoked {
                fingerprint: fp.clone()
            }
        );
        assert_eq!(
            verify_known_host_entry(&kh, "nobody.example.com", 22, &fp),
            HostKeyCheck::Unknown { fingerprint: fp }
        );
    }

    #[test]
    fn public_halves_come_from_the_key_or_its_pub_file() {
        let dir = tempfile::tempdir().unwrap();
        let key = test_key();
        let pubkey = key.public_key().clone();

        // OpenSSH private keys carry their public half in clear.
        let from_text = public_key_of(&openssh_text(&key), &dir.path().join("id")).unwrap();
        assert_eq!(from_text, pubkey);

        // Other formats use the `.pub` file next to them.
        let id = dir.path().join("id_pem");
        std::fs::write(&id, "-----BEGIN PRIVATE KEY-----\nnot used\n").unwrap();
        assert!(public_key_of(&std::fs::read_to_string(&id).unwrap(), &id).is_none());
        std::fs::write(dir.path().join("id_pem.pub"), pubkey.to_openssh().unwrap()).unwrap();
        assert_eq!(
            public_key_of(&std::fs::read_to_string(&id).unwrap(), &id).unwrap(),
            pubkey
        );

        assert!(key_is_encrypted("-----BEGIN ENCRYPTED PRIVATE KEY-----\nx"));
        assert!(key_is_encrypted("Proc-Type: 4,ENCRYPTED\nDEK-Info: x"));
        assert!(!key_is_encrypted("-----BEGIN PRIVATE KEY-----"));
    }

    #[test]
    fn hosts_match_by_name_port_and_wildcard_in_any_case() {
        assert_eq!(
            match_host_field("DB.Example.COM", "db.example.com"),
            HostFieldMatch::Matched
        );
        assert_eq!(
            match_host_field("!bad.example.com", "bad.example.com"),
            HostFieldMatch::Negated
        );
        assert_eq!(
            match_host_field("other.example.com", "db.example.com"),
            HostFieldMatch::None
        );
    }

    #[test]
    fn recorded_key_types_are_asked_for_first() {
        let kh = "\
# comment
@revoked * ssh-rsa AAAA
db.example.com ecdsa-sha2-nistp256 AAAA
[db.example.com]:2222 ssh-rsa AAAA
other.example.com ssh-ed25519 AAAA
";
        let first =
            |port| preferred_for(&recorded_key_types(kh, "db.example.com", port)).key[0].clone();
        assert_eq!(first(22).as_str(), "ecdsa-sha2-nistp256");
        assert!(matches!(first(2222), Algorithm::Rsa { hash: Some(_) }));
        assert_eq!(first(23), Preferred::DEFAULT.key[0]);
        assert_eq!(preferred_for(&[]).key, Preferred::DEFAULT.key);
    }

    #[test]
    fn a_host_certificate_is_refused_even_for_a_recorded_key() {
        use russh::keys::ssh_key::certificate::Builder;

        let key = test_key();
        let mut builder = Builder::new_with_random_nonce(
            &mut russh::keys::key::safe_rng(),
            key.public_key().key_data().clone(),
            0,
            u64::from(u32::MAX),
        )
        .unwrap();
        builder.all_principals_valid().unwrap();
        let certificate = builder.sign(&key).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let known_hosts = dir.path().join("known_hosts");
        let line = key.public_key().to_openssh().unwrap();
        std::fs::write(&known_hosts, format!("bastion {line}\n")).unwrap();
        let handler = HostKeyHandler {
            host: "bastion".into(),
            port: 22,
            known_hosts,
            refused: Arc::default(),
        };
        assert_eq!(
            handler.check(&PublicKeyOrCertificate::Certificate(certificate)),
            Err(Refusal::Certificate)
        );
    }

    #[test]
    fn an_unknown_host_message_names_the_command() {
        let mut ssh = SshParams {
            host: "bastion".into(),
            port: 22,
            user: "ops".into(),
            key: None,
            known_hosts: None,
        };
        let unknown = || {
            Refusal::Key(HostKeyCheck::Unknown {
                fingerprint: "SHA256:abc".into(),
            })
        };
        let message = refusal_message(&ssh, Path::new("/h/known_hosts"), unknown());
        for part in [
            "bastion port 22",
            "SHA256:abc",
            "/h/known_hosts",
            "`ssh ops@bastion`",
        ] {
            assert!(message.contains(part), "{message}");
        }
        ssh.port = 2200;
        ssh.known_hosts = Some("/h/other".into());
        let message = refusal_message(&ssh, Path::new("/h/other"), unknown());
        assert!(
            message.contains("`ssh -p 2200 -o UserKnownHostsFile=/h/other ops@bastion`"),
            "{message}"
        );
    }

    #[test]
    fn only_tcp_hosts_go_through_ssh() {
        let config = |s: &str| s.parse::<Config>().unwrap();
        let address = database_address(&config("host=db.internal port=6000 user=u")).unwrap();
        assert_eq!(
            (address.name.as_str(), address.dial.as_str(), address.port),
            ("db.internal", "db.internal", 6000)
        );
        let address =
            database_address(&config("host=db.internal hostaddr=10.0.0.5 user=u")).unwrap();
        assert_eq!(
            (address.name.as_str(), address.dial.as_str()),
            ("db.internal", "10.0.0.5")
        );
        assert_eq!(
            database_address(&config("postgres://u@[::1]:5432/d"))
                .unwrap()
                .dial,
            "::1"
        );
        for bad in [
            "host=/var/run/postgresql user=u",
            "postgres://u@%2Fvar%2Frun%2Fpostgresql/d",
            "host=a,b user=u",
            "user=u",
        ] {
            assert!(database_address(&config(bad)).is_err(), "{bad}");
        }
    }

    #[tokio::test]
    async fn a_connector_error_keeps_its_message() {
        let error = as_postgres_error("SSH: no such thing".into()).await;
        let reason = crate::pool::postgres_error_reason(&error);
        assert!(reason.contains("SSH: no such thing"), "{reason}");
    }
}
