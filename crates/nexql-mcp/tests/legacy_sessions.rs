// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! Clients on the `initialize`-based protocol versions get the same bytes as
//! from 0.8.0.
//!
//! `fixtures/legacy/<version>.<transport>.jsonl` holds one session per file,
//! one exchange per line: what was sent and the exact replies. To record them
//! again from a released binary (never under CI):
//!
//! ```sh
//! NEXQL_RECORD_LEGACY=/path/to/nexql-mcp \
//!     cargo test -p nexql-mcp --test legacy_sessions
//! ```

#[allow(dead_code)]
#[path = "../../nexql-tools/tests/common/mod.rs"]
mod common;

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant};

use common::{seed_smoke_schema, start_temp_pg};
use nexql_conn::params_from_url;
use serde_json::{Value, json};

const RECORD_ENV: &str = "NEXQL_RECORD_LEGACY";
const VERSIONS: [&str; 3] = ["2024-11-05", "2025-03-26", "2025-06-18"];
/// The only version here that has elicitation.
const ELICITING: &str = "2025-06-18";
const SESSION_HEADER: &str = "mcp-session-id";
const UNKNOWN_SESSION: &str = "00000000-0000-0000-0000-000000000000";
const PATIENCE: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, PartialEq)]
enum Transport {
    Stdio,
    Http,
}

impl Transport {
    fn name(self) -> &'static str {
        match self {
            Self::Stdio => "stdio",
            Self::Http => "http",
        }
    }
}

/// Everything in a reply that differs from run to run, replaced in the text so
/// that key order and spacing are still compared.
#[derive(Clone)]
struct Masks {
    /// Changes with every release.
    server_version: String,
    /// The throwaway Postgres listens on a free port.
    pg_port: String,
    /// Session ids are random; numbered in the order they appear.
    sessions: Vec<String>,
}

impl Masks {
    fn apply(&self, text: &str) -> String {
        let mut text = text.replace(
            &format!("\"version\":\"{}\"", self.server_version),
            "\"version\":\"<server-version>\"",
        );
        // Only where the port is named or follows the host, so that no other
        // number can be taken for it.
        for before in [
            r#"port":"#,
            r#"port\":"#,
            r#"127.0.0.1","#,
            r#"127.0.0.1\","#,
        ] {
            text = text.replace(
                &format!("{before}{}", self.pg_port),
                &format!("{before}<pg-port>"),
            );
        }
        for (i, id) in self.sessions.iter().enumerate() {
            text = text.replace(id, &format!("<session-{}>", i + 1));
        }
        text
    }
}

fn command(binary: &Path, home: &Path) -> Command {
    let mut command = Command::new(binary);
    command
        .env_clear()
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("CI", "1")
        .env("NEXQL_MCP_INDEX_DIR", home.join("index"))
        .current_dir(home);
    // Windows cannot open sockets without it.
    if let Some(root) = std::env::var_os("SystemRoot") {
        command.env("SystemRoot", root);
    }
    command
}

/// Two profiles, so that there is a connection to switch to.
fn write_config(home: &Path, url: &str, database: &str) {
    let url_of = |db: &str| url.replace("/postgres?", &format!("/{db}?"));
    let config = format!(
        "default_profile = \"main\"\n\n\
         [profiles.main]\nurl = \"{}\"\n\n\
         [profiles.other]\nurl = \"{}\"\n",
        url_of(database),
        url_of(&format!("{database}_other")),
    );
    let dir = home.join(".config/nexql");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("config.toml"), config).unwrap();
}

/// Held while a port is picked and while a server is spawned. A child spawned
/// on another thread would otherwise hold the picking socket open until it
/// execs, and a client could connect to that instead of its server.
static SPAWNING: Mutex<()> = Mutex::new(());

fn spawn(command: &mut Command) -> Child {
    let _spawning = SPAWNING.lock().unwrap_or_else(|e| e.into_inner());
    command.spawn().unwrap()
}

fn free_port() -> u16 {
    let _spawning = SPAWNING.lock().unwrap_or_else(|e| e.into_inner());
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

enum Link {
    Stdio {
        stdin: ChildStdin,
        lines: mpsc::Receiver<String>,
    },
    Http {
        url: String,
        /// The session of the recorded client.
        session: Option<String>,
    },
}

struct Session {
    link: Link,
    masks: Masks,
    exchanges: Vec<Value>,
    _process: Process,
}

struct HttpReply {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

fn http(url: &str, method: &str, session: Option<&str>, body: &str) -> HttpReply {
    let mut request = ureq::request(method, url)
        .timeout(PATIENCE)
        .set("Content-Type", "application/json")
        .set("Accept", "application/json, text/event-stream");
    if let Some(id) = session {
        request = request.set(SESSION_HEADER, id);
    }
    let response = match request.send_string(body) {
        Ok(response) | Err(ureq::Error::Status(_, response)) => response,
        Err(e) => panic!("{method} {body}: {e}"),
    };
    let status = response.status();
    let mut names = response.headers_names();
    names.sort();
    names.dedup();
    let headers = names
        .into_iter()
        // `date` is the clock; `content-length` follows the unmasked body.
        .filter(|name| name != "date" && name != "content-length")
        .map(|name| {
            let value = response.all(&name).join(", ");
            (name, value)
        })
        .collect();
    HttpReply {
        status,
        headers,
        body: response.into_string().unwrap(),
    }
}

fn header<'a>(reply: &'a HttpReply, name: &str) -> Option<&'a str> {
    reply
        .headers
        .iter()
        .find(|(n, _)| n == name)
        .map(|(_, v)| v.as_str())
}

impl Session {
    fn start(
        binary: &Path,
        transport: Transport,
        home: &Path,
        extra_args: &[&str],
        masks: Masks,
    ) -> Self {
        let log = std::fs::File::create(home.join("stderr.log")).unwrap();
        let mut command = command(binary, home);
        command.args(extra_args).stderr(log);
        let (process, link) = match transport {
            Transport::Stdio => {
                command.stdin(Stdio::piped()).stdout(Stdio::piped());
                let mut child = spawn(&mut command);
                let stdin = child.stdin.take().unwrap();
                let stdout = BufReader::new(child.stdout.take().unwrap());
                let (tx, lines) = mpsc::channel();
                std::thread::spawn(move || {
                    for line in stdout.lines().map_while(Result::ok) {
                        let _ = tx.send(line);
                    }
                });
                (Process(child), Link::Stdio { stdin, lines })
            }
            Transport::Http => {
                let port = free_port();
                command
                    .args(["--http", "--http-no-auth", "--http-port"])
                    .arg(port.to_string())
                    .stdin(Stdio::null())
                    .stdout(Stdio::null());
                let mut process = Process(spawn(&mut command));
                let deadline = Instant::now() + PATIENCE;
                while TcpStream::connect(("127.0.0.1", port)).is_err() {
                    assert!(process.0.try_wait().unwrap().is_none(), "server exited");
                    assert!(Instant::now() < deadline, "server did not listen");
                    std::thread::sleep(Duration::from_millis(25));
                }
                let url = format!("http://127.0.0.1:{port}/mcp");
                (process, Link::Http { url, session: None })
            }
        };
        Self {
            link,
            masks,
            exchanges: Vec::new(),
            _process: process,
        }
    }

    /// Send one message and, on stdio, read up to the first line `done`
    /// accepts. Returns the last reply text, unmasked.
    fn exchange(&mut self, send: &str, done: Option<&dyn Fn(&Value) -> bool>) -> String {
        match &mut self.link {
            Link::Stdio { stdin, lines } => {
                writeln!(stdin, "{send}").unwrap();
                stdin.flush().unwrap();
                let mut replies = Vec::new();
                let mut last = String::new();
                if let Some(done) = done {
                    loop {
                        let line = lines
                            .recv_timeout(PATIENCE)
                            .unwrap_or_else(|e| panic!("no reply to {send}: {e}"));
                        replies.push(self.masks.apply(&line));
                        let found = done(&serde_json::from_str(&line).unwrap());
                        last = line;
                        if found {
                            break;
                        }
                    }
                }
                self.exchanges
                    .push(json!({"send": send, "replies": replies}));
                last
            }
            Link::Http { .. } => {
                let session = match &self.link {
                    Link::Http { session, .. } => session.clone(),
                    Link::Stdio { .. } => None,
                };
                self.http_exchange("POST", session.as_deref(), send)
            }
        }
    }

    /// One HTTP request with the session header given here.
    fn http_exchange(&mut self, method: &str, session: Option<&str>, send: &str) -> String {
        let Link::Http { url, session: own } = &mut self.link else {
            panic!("an HTTP request on a stdio session");
        };
        let reply = http(url, method, session, send);
        if let Some(id) = header(&reply, SESSION_HEADER) {
            if !self.masks.sessions.iter().any(|known| known == id) {
                self.masks.sessions.push(id.to_owned());
            }
            own.get_or_insert_with(|| id.to_owned());
        }
        let headers: serde_json::Map<String, Value> = reply
            .headers
            .iter()
            .map(|(n, v)| (n.clone(), json!(self.masks.apply(v))))
            .collect();
        self.exchanges.push(json!({
            "method": method,
            "session": session.map(|s| self.masks.apply(s)),
            "send": send,
            "status": reply.status,
            "headers": headers,
            "body": self.masks.apply(&reply.body),
        }));
        reply.body
    }

    fn request(&mut self, id: u32, method: &str, params: Option<Value>) -> String {
        let mut message = format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"{method}""#);
        if let Some(params) = params {
            message.push_str(&format!(r#","params":{params}"#));
        }
        message.push('}');
        let answers = |reply: &Value| reply.get("method").is_none() && reply["id"] == id;
        self.exchange(&message, Some(&answers))
    }

    fn tool(&mut self, id: u32, name: &str, arguments: Value) -> String {
        let params = json!({"name": name, "arguments": arguments});
        self.request(id, "tools/call", Some(params))
    }

    /// A write on a client that can be asked: the server sends
    /// `elicitation/create`, and the person answers with `action`.
    fn approved_write(&mut self, id: u32, sql: &str, action: &str) {
        let message = json!({"jsonrpc":"2.0","id":id,"method":"tools/call",
            "params":{"name":"execute_sql","arguments":{"sql":sql}}});
        let asks = |reply: &Value| reply["method"] == "elicitation/create";
        let prompt = self.exchange(&message.to_string(), Some(&asks));
        let prompt: Value = serde_json::from_str(&prompt).unwrap();
        let mut result = json!({"action": action});
        if action == "accept" {
            result["content"] = json!({"confirm": true});
        }
        let answer = json!({"jsonrpc":"2.0","id":prompt["id"],"result":result});
        let answers = |reply: &Value| reply.get("method").is_none() && reply["id"] == id;
        self.exchange(&answer.to_string(), Some(&answers));
    }

    /// Wait for the automatic schema index. Nothing here is recorded.
    fn wait_for_index(&mut self) {
        let deadline = Instant::now() + PATIENCE;
        let poll = |n: u32| {
            json!({"jsonrpc":"2.0","id":format!("poll-{n}"),"method":"tools/call",
                "params":{"name":"get_index_status","arguments":{}}})
            .to_string()
        };
        for n in 0.. {
            let reply = match &mut self.link {
                Link::Stdio { stdin, lines } => {
                    writeln!(stdin, "{}", poll(n)).unwrap();
                    lines.recv_timeout(PATIENCE).expect("index status")
                }
                Link::Http { url, session } => http(url, "POST", session.as_deref(), &poll(n)).body,
            };
            let reply: Value = serde_json::from_str(&reply).unwrap();
            if reply["result"]["structuredContent"]["status"] == "ok" {
                return;
            }
            assert!(Instant::now() < deadline, "no schema index: {reply}");
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn initialize(&mut self, id: u32, version: &str, elicitation: bool) {
        let capabilities = if elicitation {
            json!({"elicitation": {}})
        } else {
            json!({})
        };
        let params = json!({
            "protocolVersion": version,
            "capabilities": capabilities,
            "clientInfo": {"name": "legacy-client", "version": "1.0"}
        });
        self.request(id, "initialize", Some(params));
    }
}

/// The session every protocol version runs on both transports.
fn script(s: &mut Session, version: &str, transport: Transport) {
    let eliciting = version == ELICITING;
    s.initialize(1, version, eliciting);
    s.exchange(
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        None,
    );
    s.wait_for_index();
    s.request(2, "ping", None);
    s.request(3, "tools/list", None);
    let select = "SELECT id, email FROM public.users ORDER BY id";
    s.tool(4, "run_select", json!({"sql": select}));
    s.tool(5, "run_select", json!({"sql": "SELEC 1"}));
    s.tool(
        6,
        "run_select",
        json!({"sql": "SELECT nope FROM public.users"}),
    );
    s.tool(7, "no_such_tool", json!({}));
    s.tool(8, "get_current_context", json!({}));
    s.tool(9, "list_connections", json!({}));
    s.request(10, "resources/list", None);
    s.request(11, "resources/templates/list", None);
    let missing = json!({"uri": "nexql://main/no_such_database/manifest"});
    s.request(12, "resources/read", Some(missing));
    s.request(13, "prompts/list", None);
    s.request(14, "prompts/get", Some(json!({"name": "health-check"})));
    let completion = json!({
        "ref": {"type": "ref/prompt", "name": "optimize-table"},
        "argument": {"name": "table", "value": "public."}
    });
    s.request(15, "completion/complete", Some(completion.clone()));
    s.request(16, "completions/complete", Some(completion));
    s.request(17, "no/such_method", None);
    s.request(18, "server/discover", None);
    let with_token = json!({
        "name": "run_select",
        "arguments": {"sql": "SELECT 1 AS one"},
        "_meta": {"progressToken": "progress-1"}
    });
    s.request(19, "tools/call", Some(with_token));

    let insert = |who: &str| format!("INSERT INTO public.users (email) VALUES ('{who}')");
    if eliciting && transport == Transport::Stdio {
        s.approved_write(20, &insert("accepted@example.com"), "accept");
        s.approved_write(21, &insert("declined@example.com"), "decline");
    } else {
        // No way to ask: `approval_required`.
        s.tool(
            20,
            "execute_sql",
            json!({"sql": insert("unasked@example.com")}),
        );
    }
    // What the writes left behind.
    s.tool(22, "run_select", json!({"sql": select}));

    s.tool(23, "switch_connection", json!({"connectionId": "other"}));
    s.tool(24, "get_current_context", json!({}));

    let malformed = r#"{"jsonrpc":"2.0","id":25,"method":"#;
    s.exchange(malformed, Some(&|reply| reply["id"].is_null()));

    if transport == Transport::Http {
        let ping = r#"{"jsonrpc":"2.0","id":26,"method":"ping"}"#;
        let own = match &s.link {
            Link::Http { session, .. } => session.clone().expect("a session id"),
            Link::Stdio { .. } => unreachable!(),
        };
        s.http_exchange("POST", None, ping);
        s.http_exchange("POST", Some(UNKNOWN_SESSION), ping);
        s.http_exchange("GET", Some(&own), "");
        s.http_exchange("DELETE", None, "");
        s.http_exchange("DELETE", Some(UNKNOWN_SESSION), "");
        s.http_exchange("DELETE", Some(&own), "");
        s.http_exchange("POST", Some(&own), ping);
        // The next `initialize` starts a session of its own.
        if let Link::Http { session, .. } = &mut s.link {
            *session = None;
        }
    }
    // Last, since it replaces what the first `initialize` said.
    s.initialize(27, "1999-01-01", false);
}

fn database_name(version: &str, transport: Transport) -> String {
    format!("legacy_{}_{}", version.replace('-', "_"), transport.name())
}

fn run_session(
    binary: &Path,
    version: &str,
    transport: Transport,
    url: &str,
    extra_args: &[&str],
    server_version: &str,
) -> Vec<String> {
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), url, &database_name(version, transport));
    let masks = Masks {
        server_version: server_version.to_owned(),
        pg_port: params_from_url(url).unwrap().port.unwrap().to_string(),
        sessions: Vec::new(),
    };
    let mut session = Session::start(binary, transport, home.path(), extra_args, masks);
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        script(&mut session, version, transport);
    }));
    if let Err(panic) = outcome {
        let log = std::fs::read_to_string(home.path().join("stderr.log")).unwrap_or_default();
        eprintln!("{version} {}: server stderr:\n{log}", transport.name());
        std::panic::resume_unwind(panic);
    }
    session.exchanges.iter().map(Value::to_string).collect()
}

/// A fresh pair of databases for every session, so that writes and names do
/// not depend on which sessions ran before.
async fn create_databases(url: &str) {
    let admin = nexql_conn::connect_once(&params_from_url(url).unwrap())
        .await
        .unwrap();
    for version in VERSIONS {
        for transport in [Transport::Stdio, Transport::Http] {
            let main = database_name(version, transport);
            for database in [main.clone(), format!("{main}_other")] {
                let drop = format!("DROP DATABASE IF EXISTS {database} WITH (FORCE)");
                admin.batch_execute(&drop).await.unwrap();
                let create = format!("CREATE DATABASE {database}");
                admin.batch_execute(&create).await.unwrap();
                let own = url.replace("/postgres?", &format!("/{database}?"));
                seed_smoke_schema(&own).await;
                let client = nexql_conn::connect_once(&params_from_url(&own).unwrap())
                    .await
                    .unwrap();
                client
                    .batch_execute("INSERT INTO public.users (email) VALUES ('a@example.com')")
                    .await
                    .unwrap();
            }
        }
    }
}

/// Run all six sessions against `binary`, started with `extra_args` as well.
fn sessions(binary: &Path, url: &str, extra_args: &[&str]) -> Vec<(String, Vec<String>)> {
    tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(create_databases(url));
    let output = Command::new(binary).arg("--version").output().unwrap();
    let version_line = String::from_utf8(output.stdout).unwrap();
    let server_version = version_line.split_whitespace().last().unwrap();
    std::thread::scope(|scope| {
        let mut running = Vec::new();
        for version in VERSIONS {
            for transport in [Transport::Stdio, Transport::Http] {
                let name = format!("{version}.{}.jsonl", transport.name());
                let handle = scope.spawn(move || {
                    run_session(binary, version, transport, url, extra_args, server_version)
                });
                running.push((name, handle));
            }
        }
        running
            .into_iter()
            .map(|(name, handle)| (name, handle.join().expect("session")))
            .collect()
    })
}

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/legacy")
}

/// Where two texts first differ, with a little of each around it.
fn short_diff(want: &str, got: &str) -> String {
    let same = want
        .char_indices()
        .zip(got.chars())
        .find(|((_, a), b)| a != b)
        .map_or(want.len().min(got.len()), |((at, _), _)| at);
    let around = |text: &str| {
        let start = text[..same].char_indices().rev().nth(80);
        let start = start.map_or(0, |(at, _)| at);
        text[start..].chars().take(200).collect::<String>()
    };
    format!(
        "first difference at byte {same}\n recorded: {}\n      got: {}",
        around(want),
        around(got)
    )
}

/// Compare the current binary, started with `extra_args`, to the recordings.
/// `except`: exchanges that name this method are not compared.
fn replay(url: &str, extra_args: &[&str], except: Option<&str>) {
    let binary = Path::new(env!("CARGO_BIN_EXE_nexql-mcp"));
    let mut failures = Vec::new();
    for (name, got) in sessions(binary, url, extra_args) {
        let text = std::fs::read_to_string(fixtures().join(&name))
            .unwrap_or_else(|e| panic!("{name}: {e}"))
            .replace("\r\n", "\n");
        let want: Vec<&str> = text.lines().collect();
        let differs = (0..want.len().max(got.len()))
            .filter(|&i| !except.is_some_and(|e| want.get(i).is_some_and(|w| w.contains(e))))
            .find(|&i| want.get(i).copied() != got.get(i).map(String::as_str));
        if let Some(i) = differs {
            let want = want.get(i).copied().unwrap_or("<no exchange>");
            let got = got.get(i).map_or("<no exchange>", String::as_str);
            failures.push(format!(
                "{name}, exchange {} (same line of the file): {}",
                i + 1,
                short_diff(want, got)
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "with extra arguments {extra_args:?}, replies differ from the recordings:\n{}",
        failures.join("\n")
    );
}

#[test]
fn older_protocol_clients_see_no_change() {
    let record = std::env::var_os(RECORD_ENV).map(PathBuf::from);
    assert!(
        record.is_none() || std::env::var_os("CI").is_none(),
        "{RECORD_ENV} is refused when CI is set"
    );
    let Some(pg) = start_temp_pg() else {
        eprintln!("skip: initdb/postgres unavailable");
        return;
    };
    match record {
        Some(binary) => {
            let recorded = sessions(&binary, &pg.url, &[]);
            std::fs::create_dir_all(fixtures()).unwrap();
            for (name, lines) in recorded {
                std::fs::write(fixtures().join(name), lines.join("\n") + "\n").unwrap();
            }
        }
        None => {
            replay(&pg.url, &[], None);
            // Older clients do not send this method; with the preview it is
            // answered.
            replay(&pg.url, &["--protocol-preview"], Some("server/discover"));
        }
    }
}
