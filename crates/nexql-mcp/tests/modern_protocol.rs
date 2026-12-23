// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! The built binary with a real database: MCP 2026-07-28 over stdio and HTTP,
//! next to clients of the older versions.

#[allow(dead_code)]
#[path = "../../nexql-tools/tests/common/mod.rs"]
mod common;

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use common::{TempPg, start_temp_pg};
use nexql_conn::params_from_url;
use serde_json::{Value, json};
use tempfile::TempDir;

const VERSION: &str = "2026-07-28";

/// See `legacy_sessions.rs`: keeps a child from inheriting the socket a port
/// was picked with.
static SPAWNING: Mutex<()> = Mutex::new(());

struct Env {
    pg: TempPg,
    home: TempDir,
}

impl Env {
    /// Profiles `main` and `other`, each with a database of that name that has
    /// one table `t` with one row.
    async fn new() -> Option<Self> {
        let pg = start_temp_pg()?;
        let home = TempDir::new().unwrap();
        let mut config = String::from("default_profile = \"main\"\n");
        for name in ["main", "other"] {
            let admin = connect(&pg.url).await;
            let create = format!("CREATE DATABASE {name}");
            admin.batch_execute(&create).await.unwrap();
            let url = pg.url.replace("/postgres?", &format!("/{name}?"));
            let seed = "CREATE TABLE t (n int); INSERT INTO t VALUES (0)";
            connect(&url).await.batch_execute(seed).await.unwrap();
            config.push_str(&format!("\n[profiles.{name}]\nurl = \"{url}\"\n"));
        }
        let dir = home.path().join(".config/nexql");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("config.toml"), config).unwrap();
        Some(Self { pg, home })
    }

    async fn value(&self, database: &str) -> i32 {
        let url = self.pg.url.replace("/postgres?", &format!("/{database}?"));
        let client = connect(&url).await;
        client
            .query_one("SELECT n FROM t", &[])
            .await
            .unwrap()
            .get(0)
    }

    fn command(&self) -> Command {
        command(self.home.path())
    }
}

async fn connect(url: &str) -> tokio_postgres::Client {
    nexql_conn::connect_once(&params_from_url(url).unwrap())
        .await
        .unwrap()
}

fn command(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_nexql-mcp"));
    command
        .env_clear()
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("CI", "1")
        .env("NEXQL_MCP_INDEX_DIR", home.join("index"))
        .current_dir(home)
        .args(["--profile", "main", "--profile", "other"])
        .stderr(Stdio::null());
    // Windows cannot open sockets without it.
    if let Some(root) = std::env::var_os("SystemRoot") {
        command.env("SystemRoot", root);
    }
    command
}

fn spawn(command: &mut Command) -> Child {
    let _spawning = SPAWNING.lock().unwrap_or_else(|e| e.into_inner());
    command.spawn().unwrap()
}

struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Sends one request and returns its response.
trait Client {
    fn send(&mut self, message: &Value) -> Value;

    fn modern(&mut self, method: &str, params: Value) -> Value {
        self.modern_with(json!({"elicitation": {}}), method, params)
    }

    fn modern_with(&mut self, capabilities: Value, method: &str, mut params: Value) -> Value {
        params["_meta"] = json!({
            "io.modelcontextprotocol/protocolVersion": VERSION,
            "io.modelcontextprotocol/clientCapabilities": capabilities,
        });
        self.send(&json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}))
    }

    fn tool(&mut self, name: &str, arguments: Value) -> Value {
        self.modern("tools/call", json!({"name": name, "arguments": arguments}))
    }

    /// `structuredContent` of a call that has to succeed.
    fn result(&mut self, name: &str, arguments: Value) -> Value {
        let reply = self.tool(name, arguments);
        assert_eq!(reply["result"]["isError"], false, "{reply}");
        reply["result"]["structuredContent"].clone()
    }
}

struct StdioClient {
    _process: Process,
    stdin: ChildStdin,
    stdout: BufReader<std::process::ChildStdout>,
}

impl StdioClient {
    fn start(command: &mut Command) -> Self {
        let mut child = spawn(command.stdin(Stdio::piped()).stdout(Stdio::piped()));
        Self {
            stdin: child.stdin.take().unwrap(),
            stdout: BufReader::new(child.stdout.take().unwrap()),
            _process: Process(child),
        }
    }
}

impl Client for StdioClient {
    fn send(&mut self, message: &Value) -> Value {
        writeln!(self.stdin, "{message}").unwrap();
        let mut line = String::new();
        self.stdout.read_line(&mut line).unwrap();
        let reply: Value = serde_json::from_str(&line).unwrap();
        // A server may not send requests of its own in this version.
        assert!(reply.get("method").is_none(), "{reply}");
        reply
    }
}

struct Http {
    url: String,
}

impl Http {
    fn start(command: &mut Command) -> (Process, Self) {
        let port = {
            let _spawning = SPAWNING.lock().unwrap_or_else(|e| e.into_inner());
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        };
        let child = spawn(
            command
                .args(["--http", "--http-port", &port.to_string()])
                .args(["--http-token", "secret"])
                .stdin(Stdio::null())
                .stdout(Stdio::null()),
        );
        let deadline = Instant::now() + Duration::from_secs(20);
        while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
            assert!(Instant::now() < deadline, "the server did not start");
            std::thread::sleep(Duration::from_millis(50));
        }
        let url = format!("http://127.0.0.1:{port}/mcp");
        (Process(child), Self { url })
    }

    fn post(&self, token: &str, message: &Value) -> (u16, Value) {
        let mut request = ureq::post(&self.url)
            .set("Authorization", &format!("Bearer {token}"))
            .set("Content-Type", "application/json")
            .set("Accept", "application/json, text/event-stream")
            .set("MCP-Protocol-Version", VERSION)
            .set("Mcp-Method", message["method"].as_str().unwrap());
        if let Some(name) = message["params"]["name"].as_str() {
            request = request.set("Mcp-Name", name);
        }
        let response = match request.send_string(&message.to_string()) {
            Ok(response) | Err(ureq::Error::Status(_, response)) => response,
            Err(e) => panic!("{e}"),
        };
        assert!(response.header("Mcp-Session-Id").is_none());
        let status = response.status();
        let body = response.into_string().unwrap();
        (status, serde_json::from_str(&body).unwrap())
    }
}

impl Client for Http {
    fn send(&mut self, message: &Value) -> Value {
        self.post("secret", message).1
    }
}

fn write(connection: &str, value: i32) -> Value {
    json!({"connection_id": connection, "sql": format!("UPDATE t SET n = {value}")})
}

/// The parameters that answer the question `asked` with a yes.
fn yes(asked: &Value, tool: &str, arguments: Value) -> Value {
    assert_eq!(asked["result"]["resultType"], "input_required", "{asked}");
    json!({
        "name": tool,
        "arguments": arguments,
        "requestState": asked["result"]["requestState"],
        "inputResponses": {"approval": {"action": "accept", "content": {"confirm": true}}},
    })
}

fn message(reply: &Value) -> &str {
    reply["error"]["message"].as_str().unwrap_or_default()
}

/// One write, asked about and approved, with every way to misuse the answer.
async fn approvals(env: &Env, client: &mut dyn Client, stranger: &mut dyn Client, start: i32) {
    let next = start + 1;
    let asked = client.tool("execute_sql", write("main", next));
    let shown = asked["result"]["inputRequests"]["approval"]["params"]["message"]
        .as_str()
        .unwrap();
    assert!(
        shown.contains(&format!("UPDATE t SET n = {next}")),
        "{shown}"
    );
    assert!(shown.contains("main / main"), "{shown}");
    let answer = yes(&asked, "execute_sql", write("main", next));

    // For other SQL, another connection or tool, or another server process.
    for (tool, arguments) in [
        ("execute_sql", write("main", 99)),
        ("execute_sql", write("other", next)),
        ("apply_ddl", write("main", next)),
    ] {
        let mut stolen = answer.clone();
        stolen["name"] = json!(tool);
        stolen["arguments"] = arguments;
        let refused = client.modern("tools/call", stolen);
        assert_eq!(refused["error"]["code"], -32602, "{refused}");
        assert!(message(&refused).contains("another request"), "{refused}");
    }
    let refused = stranger.modern("tools/call", answer.clone());
    assert!(message(&refused).contains("not valid"), "{refused}");
    // No answer, or anything but a clear yes.
    for given in [
        json!({"action": "decline"}),
        json!({"action": "accept"}),
        json!({"action": "accept", "content": {"confirm": false}}),
        json!({"action": "accept", "content": {"confirm": "true"}}),
    ] {
        let asked = client.tool("execute_sql", write("main", next));
        let mut no = yes(&asked, "execute_sql", write("main", next));
        no["inputResponses"]["approval"] = given;
        let declined = client.modern("tools/call", no);
        let code = &declined["result"]["structuredContent"]["code"];
        assert_eq!(code, "approval_declined", "{declined}");
    }
    let mut silent = answer.clone();
    silent["inputResponses"] = json!({});
    let again = client.modern("tools/call", silent);
    assert_eq!(again["result"]["resultType"], "input_required");
    assert_eq!(env.value("main").await, start);
    assert_eq!(env.value("other").await, 0);

    // The yes runs it, once.
    let done = client.modern("tools/call", answer.clone());
    assert_eq!(
        done["result"]["structuredContent"]["approval"], "prompt",
        "{done}"
    );
    assert_eq!(env.value("main").await, next);
    let replayed = client.modern("tools/call", answer);
    assert!(message(&replayed).contains("already used"), "{replayed}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_approval_is_for_one_run_of_one_statement() {
    let Some(env) = Env::new().await else {
        eprintln!("skip: initdb/postgres unavailable");
        return;
    };
    let mut stdio = StdioClient::start(&mut env.command());
    let (_server, mut http) = Http::start(&mut env.command());
    approvals(&env, &mut stdio, &mut http, 0).await;
    approvals(&env, &mut http, &mut stdio, 1).await;

    // The profile now leads elsewhere: the old yes does not count there.
    let asked = http.tool("execute_sql", write("other", 7));
    let answer = yes(&asked, "execute_sql", write("other", 7));
    let role = "CREATE ROLE someone LOGIN SUPERUSER";
    connect(&env.pg.url)
        .await
        .batch_execute(role)
        .await
        .unwrap();
    let moved = env.pg.url.replace("/postgres?", "/main?");
    let params = params_from_url(&moved).unwrap();
    http.result(
        "save_profile",
        json!({"name": "other", "replace": true, "host": params.host, "port": params.port,
            "dbname": "other", "user": "someone", "sslmode": "disable"}),
    );
    let again = http.modern("tools/call", answer);
    assert_eq!(again["result"]["resultType"], "input_required", "{again}");
    assert_eq!(env.value("other").await, 0);
    let who = json!({"connection_id": "other", "sql": "SELECT current_user::text"});
    assert_eq!(http.result("run_select", who)["rows"], json!([["someone"]]));

    // The token is checked before anything else.
    let list = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}});
    assert_eq!(http.post("wrong", &list).0, 401);
}

#[tokio::test(flavor = "multi_thread")]
async fn each_call_says_which_connection_it_is_for() {
    let Some(env) = Env::new().await else {
        eprintln!("skip: initdb/postgres unavailable");
        return;
    };
    let (_server, mut http) = Http::start(&mut env.command());
    let mut stdio = StdioClient::start(&mut env.command());
    for client in [&mut http as &mut dyn Client, &mut stdio] {
        let where_am_i = json!({"sql": "SELECT current_database() AS db"});
        let mut there = where_am_i.clone();

        // A switch returns what to pass on, and changes nothing for later calls.
        let switched = client.result("switch_connection", json!({"connection_id": "other"}));
        let context = switched["context"].clone();
        assert_eq!(
            context,
            json!({"connection_id": "other", "database": "other"})
        );
        for (key, value) in context.as_object().unwrap() {
            there[key] = value.clone();
        }
        for _ in 0..2 {
            let here = client.result("run_select", where_am_i.clone());
            assert_eq!(here["rows"], json!([["main"]]));
            let other = client.result("run_select", there.clone());
            assert_eq!(other["rows"], json!([["other"]]));
            assert_eq!(other["connectionId"], "other");
        }
        // Tools that had no such arguments take them too.
        let stats = client.result("db_health_check", context.clone());
        assert_eq!(stats["database"], "other");
        let crossed = client.result(
            "run_select",
            json!({"sql": "SELECT current_database()", "connectionId": "main",
                "database": "other"}),
        );
        assert_eq!(crossed["rows"], json!([["other"]]));

        for (tool, arguments, want) in [
            (
                "run_select",
                json!({"sql": "SELECT 1", "connection_id": "nope"}),
                "nope",
            ),
            (
                "run_select",
                json!({"sql": "SELECT 1", "connection_id": 5}),
                "string",
            ),
            (
                "run_select",
                json!({"sql": "SELECT 1", "connection_id": "main", "connectionId": "other"}),
                "different",
            ),
            // Not guessed when something would change.
            (
                "execute_sql",
                json!({"sql": "UPDATE t SET n = 5"}),
                "pass connection_id",
            ),
            ("set_approval_mode", json!({"mode": "auto"}), "no session"),
        ] {
            let reply = client.tool(tool, arguments);
            assert_eq!(reply["result"]["isError"], true, "{reply}");
            let text = reply["result"]["content"][0]["text"].as_str().unwrap();
            assert!(text.contains(want), "{tool}: {text}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_older_client_in_the_same_process_moves_only_itself() {
    let Some(env) = Env::new().await else {
        eprintln!("skip: initdb/postgres unavailable");
        return;
    };
    let mut client = StdioClient::start(&mut env.command());
    let database = |reply: &Value| reply["result"]["structuredContent"]["database"].clone();
    let old = |client: &mut StdioClient, method: &str, params: Value| {
        client.send(&json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}))
    };
    let hello = json!({"protocolVersion": "2025-06-18", "capabilities": {}});
    let hello = old(&mut client, "initialize", hello);
    assert_eq!(hello["result"]["protocolVersion"], "2025-06-18");
    let switch = json!({"name": "switch_connection", "arguments": {"connectionId": "other"}});
    old(&mut client, "tools/call", switch);

    let context = json!({"name": "get_current_context", "arguments": {}});
    let mine = old(&mut client, "tools/call", context);
    assert_eq!(database(&mine), "other");
    assert!(mine["result"]["structuredContent"].get("context").is_none());
    let theirs = client.tool("get_current_context", json!({}));
    assert_eq!(database(&theirs), "main");
}

/// A session of an `initialize`-based version over HTTP.
struct OldSession<'a> {
    http: &'a Http,
    id: Option<String>,
}

impl<'a> OldSession<'a> {
    fn start(http: &'a Http, capabilities: Value) -> Self {
        let mut session = Self { http, id: None };
        let hello = json!({"protocolVersion": "2025-06-18", "capabilities": capabilities});
        let hello = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": hello});
        session.id = session
            .post(&hello)
            .header("Mcp-Session-Id")
            .map(str::to_owned);
        assert!(session.id.is_some());
        session
    }

    fn post(&self, message: &Value) -> ureq::Response {
        let mut request = ureq::post(&self.http.url)
            .set("Authorization", "Bearer secret")
            .set("Content-Type", "application/json")
            .set("Accept", "application/json, text/event-stream");
        if let Some(id) = &self.id {
            request = request.set("Mcp-Session-Id", id);
        }
        request.send_string(&message.to_string()).unwrap()
    }

    fn update(&self, value: i32) -> ureq::Response {
        let sql = format!("UPDATE t SET n = {value}");
        let params = json!({"name": "execute_sql", "arguments": {"sql": sql}});
        self.post(&json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": params}))
    }
}

/// The next message of an event stream.
fn next_event(stream: &mut impl BufRead) -> Value {
    let mut line = String::new();
    loop {
        line.clear();
        assert!(stream.read_line(&mut line).unwrap() > 0, "the stream ended");
        if let Some(data) = line.strip_prefix("data:") {
            return serde_json::from_str(data.trim()).unwrap();
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_older_client_over_http_is_asked_on_its_own_request() {
    let Some(env) = Env::new().await else {
        eprintln!("skip: initdb/postgres unavailable");
        return;
    };
    let (_server, http) = Http::start(&mut env.command());
    let session = OldSession::start(&http, json!({"elicitation": {}}));
    let stranger = OldSession::start(&http, json!({"elicitation": {}}));

    for (answer, runs) in [
        (json!({"action": "decline"}), false),
        (json!({"action": "accept"}), false),
        (
            json!({"action": "accept", "content": {"confirm": true}}),
            true,
        ),
    ] {
        let response = session.update(5);
        assert_eq!(response.content_type(), "text/event-stream");
        let mut stream = BufReader::new(response.into_reader());
        let asked = next_event(&mut stream);
        assert_eq!(asked["method"], "elicitation/create", "{asked}");
        let text = asked["params"]["message"].as_str().unwrap();
        assert!(text.contains("UPDATE t SET n = 5"), "{text}");

        // A yes from another session is not an answer.
        let yes = json!({"action": "accept", "content": {"confirm": true}});
        let reply = |result: &Value| json!({"jsonrpc": "2.0", "id": asked["id"], "result": result});
        assert_eq!(stranger.post(&reply(&yes)).status(), 202);
        assert_eq!(session.post(&reply(&answer)).status(), 202);

        let done = next_event(&mut stream);
        assert_eq!(done["id"], 7, "{done}");
        assert_eq!(done["result"]["isError"], !runs, "{done}");
        assert_eq!(env.value("main").await, if runs { 5 } else { 0 });
        if answer == json!({"action": "accept"}) {
            let text = done["result"]["content"][0]["text"].as_str().unwrap();
            assert!(text.contains("confirm: true"), "{text}");
        }
    }

    // Nothing to ask: plain JSON, as before.
    let read = json!({"name": "run_select", "arguments": {"sql": "SELECT n FROM t"}});
    let read = json!({"jsonrpc": "2.0", "id": 8, "method": "tools/call", "params": read});
    assert_eq!(session.post(&read).content_type(), "application/json");

    // A client that shows no prompts is told what to do instead.
    let silent = OldSession::start(&http, json!({}));
    let refused = silent.update(6);
    assert_eq!(refused.content_type(), "application/json");
    assert!(refused.into_string().unwrap().contains("approval_required"));
    assert_eq!(env.value("main").await, 5);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_without_prompts_and_auto_mode_follow_the_same_rules() {
    let Some(env) = Env::new().await else {
        eprintln!("skip: initdb/postgres unavailable");
        return;
    };
    let call = |arguments: Value| json!({"name": "execute_sql", "arguments": arguments});
    let none = || json!({});
    // The test's login is a superuser, which is kept to reading by default.
    let write_mode = ["--access-mode", "write", "--i-know-what-im-doing"];

    // Beyond the access mode only a prompt helps.
    let mut read = StdioClient::start(&mut env.command());
    let mut claimed = write("main", 1);
    claimed["approved_by_user"] = json!(true);
    let refused = read.modern_with(none(), "tools/call", call(claimed.clone()));
    assert_eq!(refused["error"]["code"], -32021, "{refused}");
    assert_eq!(env.value("main").await, 0);

    // Within it, the agent may ask in chat.
    let mut writer = StdioClient::start(env.command().args(write_mode));
    let refused = writer.modern_with(none(), "tools/call", call(write("main", 1)));
    let code = &refused["result"]["structuredContent"]["code"];
    assert_eq!(code, "approval_required", "{refused}");
    writer.modern_with(none(), "tools/call", call(claimed));
    assert_eq!(env.value("main").await, 1);

    // `auto` has no session to be confirmed for, so who can ask is asked.
    let mut auto = env.command();
    auto.args(write_mode).env("NEXQL_MCP_APPROVAL", "auto");
    let mut auto = StdioClient::start(&mut auto);
    let asked = auto.tool("execute_sql", write("main", 2));
    assert_eq!(asked["result"]["resultType"], "input_required");
    let ran = auto.modern_with(none(), "tools/call", call(write("main", 3)));
    assert_eq!(
        ran["result"]["structuredContent"]["approval"], "auto_mode",
        "{ran}"
    );
    assert_eq!(env.value("main").await, 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_tool_list_asks_for_the_connection() {
    let Some(env) = Env::new().await else {
        eprintln!("skip: initdb/postgres unavailable");
        return;
    };
    let mut client = StdioClient::start(env.command().args(["--tools", "full"]));
    let listed = client.modern("tools/list", json!({}));
    let tools = listed["result"]["tools"].as_array().unwrap();
    let find = |name: &str| tools.iter().find(|t| t["name"] == name);
    assert_eq!(tools.len(), 43);
    assert!(find("set_approval_mode").is_none());
    for tool in tools {
        let properties = &tool["inputSchema"]["properties"];
        assert!(properties.get("connectionId").is_none(), "{tool}");
    }
    for name in [
        "run_select",
        "execute_sql",
        "slow_queries",
        "switch_connection",
    ] {
        let properties = &find(name).unwrap()["inputSchema"]["properties"];
        assert_eq!(properties["connection_id"]["type"], "string", "{name}");
        assert_eq!(properties["database"]["type"], "string", "{name}");
    }
    let everywhere = &find("search_all_databases").unwrap()["inputSchema"]["properties"];
    assert!(everywhere.get("connection_id").is_none());
}

/// A removed name is answered with its replacement, not as an unknown tool.
#[tokio::test(flavor = "multi_thread")]
async fn a_removed_tool_name_says_what_to_call() {
    let Some(env) = Env::new().await else {
        eprintln!("skip: initdb/postgres unavailable");
        return;
    };
    let (_server, mut http) = Http::start(&mut env.command());
    let mut stdio = StdioClient::start(&mut env.command());
    for client in [&mut http as &mut dyn Client, &mut stdio] {
        for arguments in [json!({}), json!({"connection_id": "nowhere"})] {
            let reply = client.tool("rebuild_index", arguments);
            assert_eq!(reply["result"]["isError"], true, "{reply}");
            let result = &reply["result"]["structuredContent"];
            assert_eq!(result["code"], "tool_renamed", "{reply}");
            assert_eq!(
                result["replacement"],
                json!({"tool": "refresh_index", "arguments": {"full": true}})
            );
        }
    }
}
