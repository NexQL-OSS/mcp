// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 NexQL-OSS Team

//! The user's own queries as tools (`[[tools]]`), on the built binary with a
//! real database.

#[allow(dead_code)]
#[path = "../../nexql-tools/tests/common/mod.rs"]
mod common;

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use common::{TempPg, start_temp_pg};
use nexql_conn::params_from_url;
use serde_json::{Value, json};
use tempfile::TempDir;

const TOOLS: &str = r#"
[[tools]]
name = "orders_of"
description = "Orders of one customer, by name."
sql = "SELECT id, customer, total FROM shop.orders WHERE customer = $1 ORDER BY id"
params = [{ name = "customer", type = "text", description = "Customer name" }]

[[tools]]
name = "orders_since"
description = "Orders from a day on, or all of them."
sql = "SELECT id FROM shop.orders WHERE $1::date IS NULL OR day >= $1 ORDER BY id"
params = [{ name = "day", type = "date", required = false }]

[[tools]]
name = "order"
description = "One order."
sql = "SELECT id, total FROM shop.orders WHERE id = $1"
params = [{ name = "id", type = "integer" }]

[[tools]]
name = "contacts"
description = "Contact data."
sql = "SELECT id, email FROM shop.contacts ORDER BY id"

[[tools]]
name = "hidden"
description = "A table the profile denies."
sql = "SELECT * FROM shop.salaries"

[[tools]]
name = "next_id"
description = "Calls a function that changes something."
sql = "SELECT nextval('shop.counter')"

[[tools]]
name = "elsewhere"
description = "Always the other database."
connection = "other"
sql = "SELECT place FROM where_am_i"

[[tools]]
name = "broken"
description = "Not read-only."
sql = "DELETE FROM shop.orders"
"#;

struct Env {
    home: TempDir,
    pg: TempPg,
}

impl Env {
    async fn new() -> Option<Self> {
        let pg = start_temp_pg()?;
        let admin = connect(&pg.url).await;
        admin.batch_execute("CREATE DATABASE other").await.unwrap();
        admin
            .batch_execute(
                "CREATE SCHEMA shop;
                 CREATE TABLE shop.orders (id int, customer text, total int, day date);
                 INSERT INTO shop.orders VALUES
                    (1, 'Ann', 10, '2026-01-01'), (2, 'Ann', 20, '2026-02-01'),
                    (3, 'O''Hara; --', 30, '2026-03-01');
                 CREATE TABLE shop.contacts (id int, email text);
                 INSERT INTO shop.contacts VALUES (1, 'ann@example.com');
                 CREATE TABLE shop.salaries (id int);
                 CREATE SEQUENCE shop.counter;",
            )
            .await
            .unwrap();
        let other_url = pg.url.replace("/postgres?", "/other?");
        assert_ne!(other_url, pg.url);
        connect(&other_url)
            .await
            .batch_execute("CREATE TABLE where_am_i AS SELECT 'other' AS place")
            .await
            .unwrap();
        let home = TempDir::new().unwrap();
        let config = format!(
            "default_profile = \"main\"\n{TOOLS}\n[profiles.main]\nurl = {:?}\naccess_mode = \"admin\"\ndeny_tables = [\"shop.salaries\"]\n[profiles.other]\nurl = {other_url:?}\n",
            pg.url
        );
        std::fs::write(home.path().join("config.toml"), config).unwrap();
        Some(Self { home, pg })
    }

    fn command(&self) -> Command {
        let home = self.home.path();
        let mut command = Command::new(env!("CARGO_BIN_EXE_nexql-mcp"));
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", home)
            .env("USERPROFILE", home)
            .env("NEXQL_MCP_CONFIG", home.join("config.toml"))
            .env("NEXQL_MCP_NO_UPDATE_CHECK", "1")
            .env("NEXQL_MCP_INDEX_DIR", home.join("index"))
            .current_dir(home);
        if let Some(root) = std::env::var_os("SystemRoot") {
            command.env("SystemRoot", root);
        }
        command
    }

    fn server(&self, args: &[&str]) -> Client {
        let mut command = self.command();
        command.args(["--profile", "main", "--profile", "other"]);
        Client::start(command.args(args))
    }
}

async fn connect(url: &str) -> tokio_postgres::Client {
    nexql_conn::connect_once(&params_from_url(url).unwrap())
        .await
        .unwrap()
}

struct Client {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Client {
    fn start(command: &mut Command) -> Self {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut client = Self {
            child,
            stdin,
            stdout,
        };
        client.request(
            "initialize",
            json!({"protocolVersion": "2025-06-18", "capabilities": {}}),
        );
        client
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let message = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        writeln!(self.stdin, "{message}").unwrap();
        let mut line = String::new();
        self.stdout.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    /// The same for a client on MCP 2026-07-28.
    fn modern(&mut self, method: &str, mut params: Value) -> Value {
        params["_meta"] = json!({
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientCapabilities": {},
        });
        self.request(method, params)
    }

    fn call(&mut self, name: &str, arguments: Value) -> Value {
        let params = json!({"name": name, "arguments": arguments});
        self.request("tools/call", params)["result"].take()
    }

    fn rows(&mut self, name: &str, arguments: Value) -> Value {
        let result = self.call(name, arguments);
        assert_eq!(result["isError"], false, "{result}");
        result["structuredContent"]["rows"].clone()
    }

    fn code(&mut self, name: &str, arguments: Value) -> String {
        let result = self.call(name, arguments);
        assert_eq!(result["isError"], true, "{result}");
        let code = &result["structuredContent"]["code"];
        code.as_str().unwrap_or_default().to_owned()
    }

    fn tools(&mut self) -> Vec<Value> {
        let reply = self.request("tools/list", json!({}));
        reply["result"]["tools"].as_array().unwrap().clone()
    }
}

fn names(tools: &[Value]) -> Vec<&str> {
    tools.iter().map(|t| t["name"].as_str().unwrap()).collect()
}

/// `(rows of shop.orders, next value of the sequence)`
async fn state(env: &Env) -> (i64, bool) {
    let client = connect(&env.pg.url).await;
    let row = client
        .query_one(
            "SELECT (SELECT count(*) FROM shop.orders), is_called FROM shop.counter",
            &[],
        )
        .await
        .unwrap();
    (row.get(0), row.get(1))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_value_is_only_ever_a_value() {
    let Some(env) = Env::new().await else {
        eprintln!("skip: initdb/postgres unavailable");
        return;
    };
    let mut client = env.server(&[]);
    let ann = client.rows("orders_of", json!({"customer": "Ann"}));
    assert_eq!(ann, json!([[1, "Ann", 10], [2, "Ann", 20]]));
    for text in [
        "Ann' OR '1'='1",
        "' UNION SELECT 1, 'x', 2 --",
        "x'; DELETE FROM shop.orders; --",
        "$1",
        "\\' OR 1=1 --",
        "Ann\u{0}",
    ] {
        let result = client.call("orders_of", json!({"customer": text}));
        // PostgreSQL text cannot hold a NUL, so that one is an error.
        if result["isError"] == false {
            assert_eq!(result["structuredContent"]["rows"], json!([]), "{text}");
        }
    }
    let odd = client.rows("orders_of", json!({"customer": "O'Hara; --"}));
    assert_eq!(odd[0][0], 3);

    for (name, arguments) in [
        ("order", json!({"id": "1 OR 1=1"})),
        ("order", json!({"id": [1]})),
        ("order", json!({"id": {"sql": "SELECT 1"}})),
        ("order", json!({})),
        ("order", json!({"id": 1, "sql": "SELECT 2"})),
        ("order", json!({"id": 1, "connectionId": "other"})),
        ("order", json!({"id": 1, "params": [2]})),
        ("orders_since", json!({"day": "now"})),
    ] {
        assert_eq!(
            client.code(name, arguments.clone()),
            "invalid_arguments",
            "{name} {arguments}"
        );
    }
    assert_eq!(client.rows("order", json!({"id": 2})), json!([[2, 20]]));
    let since = client.rows("orders_since", json!({"day": "2026-02-01"}));
    assert_eq!(since, json!([[2], [3]]));
    let all = client.rows("orders_since", json!({}));
    assert_eq!(all, json!([[1], [2], [3]]));
    assert_eq!(state(&env).await, (3, false));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_guards_of_the_read_tools_apply() {
    let Some(env) = Env::new().await else {
        eprintln!("skip: initdb/postgres unavailable");
        return;
    };
    let mut client = env.server(&[]);
    let tools = client.tools();
    let listed = names(&tools);
    assert!(listed.contains(&"run_select") && listed.contains(&"orders_of"));
    assert!(!listed.contains(&"broken"), "{listed:?}");
    let tool = tools.iter().find(|t| t["name"] == "orders_of").unwrap();
    assert_eq!(tool["annotations"]["readOnlyHint"], true);
    assert_eq!(tool["annotations"]["destructiveHint"], false);

    assert_eq!(client.code("hidden", json!({})), "access_denied");
    assert_eq!(client.code("next_id", json!({})), "sql_rejected");
    assert_eq!(client.code("broken", json!({})), "unknown_tool");
    let contacts = client.call("contacts", json!({}));
    assert!(!contacts.to_string().contains("ann@"), "{contacts}");
    assert!(contacts.to_string().contains("<redacted>"), "{contacts}");
    assert_eq!(state(&env).await, (3, false));

    // Its own connection, whatever the current one is.
    let elsewhere = client.call("elsewhere", json!({}));
    let result = &elsewhere["structuredContent"];
    assert_eq!(result["rows"], json!([["other"]]), "{elsewhere}");
    assert_eq!(result["connectionId"], "other");
    let context = client.call("get_current_context", json!({}));
    assert_eq!(context["structuredContent"]["connectionId"], "main");

    // Without a session the call names the connection, but not of this one.
    let listed = client.modern("tools/list", json!({}));
    let listed = listed["result"]["tools"].as_array().unwrap().clone();
    let takes = |name: &str| {
        let tool = listed.iter().find(|t| t["name"] == name).unwrap();
        tool["inputSchema"]["properties"]
            .get("connection_id")
            .is_some()
    };
    assert!(takes("order") && !takes("elsewhere"));
    let order = json!({"id": 1, "connection_id": "main", "database": "postgres"});
    let order = client.modern("tools/call", json!({"name": "order", "arguments": order}));
    assert_eq!(
        order["result"]["structuredContent"]["rows"],
        json!([[1, 10]]),
        "{order}"
    );
    let moved = json!({"name": "elsewhere", "arguments": {"connection_id": "main"}});
    let moved = client.modern("tools/call", moved);
    assert_eq!(
        moved["result"]["structuredContent"]["code"], "invalid_arguments",
        "{moved}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn with_tools_custom_there_is_nothing_else() {
    let Some(env) = Env::new().await else {
        eprintln!("skip: initdb/postgres unavailable");
        return;
    };
    let mut client = env.server(&["--tools", "custom"]);
    let tools = client.tools();
    assert_eq!(
        names(&tools),
        [
            "orders_of",
            "orders_since",
            "order",
            "contacts",
            "hidden",
            "next_id",
            "elsewhere"
        ]
    );
    assert_eq!(client.rows("order", json!({"id": 1})), json!([[1, 10]]));
    for (name, arguments) in [
        ("run_select", json!({"sql": "SELECT 1"})),
        ("execute_sql", json!({"sql": "SELECT 1"})),
        ("switch_connection", json!({"connectionId": "other"})),
        ("discover_tools", json!({})),
        ("search_schema", json!({"query": "orders"})),
        ("add_database", json!({})),
    ] {
        assert_eq!(client.code(name, arguments), "unknown_tool", "{name}");
    }
    for method in ["resources/list", "prompts/list", "completion/complete"] {
        let reply = client.request(method, json!({}));
        assert_eq!(reply["error"]["code"], -32601, "{reply}");
    }
    let nothing = client.call("order", json!({"id": 99}));
    let nothing = nothing["structuredContent"].as_object().unwrap().clone();
    assert!(!nothing.contains_key("critique"), "{nothing:?}");

    // The same without a session.
    let hello = client.modern("server/discover", json!({}));
    let instructions = hello["result"]["instructions"].as_str().unwrap();
    assert!(!instructions.contains("run_select"), "{instructions}");
    assert!(!instructions.contains("connection_id"), "{instructions}");
    let other = json!({"name": "run_select", "arguments": {"sql": "SELECT 1"}});
    let other = client.modern("tools/call", other);
    assert!(
        other["error"]["message"]
            .as_str()
            .unwrap()
            .contains("Unknown tool")
    );
    let moved = json!({"name": "order", "arguments": {"id": 1, "connection_id": "other"}});
    let moved = client.modern("tools/call", moved);
    assert_eq!(
        moved["result"]["structuredContent"]["code"], "invalid_arguments",
        "{moved}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn doctor_reports_what_is_wrong() {
    let Some(env) = Env::new().await else {
        eprintln!("skip: initdb/postgres unavailable");
        return;
    };
    let out = env.command().arg("doctor").output().unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    for want in ["tool orders_of: ok", "tool elsewhere: runs on other"] {
        assert!(stdout.contains(want), "{want}: {stdout}");
    }
    for want in [
        "[[tools]] \"broken\": ",
        "tool hidden will fail on this connection",
        "tool next_id will fail on this connection",
    ] {
        assert!(stderr.contains(want), "{want}: {stderr}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_project_cannot_define_tools() {
    let Some(env) = Env::new().await else {
        eprintln!("skip: initdb/postgres unavailable");
        return;
    };
    let project = env.home.path().join("project");
    std::fs::create_dir_all(project.join(".nexql")).unwrap();
    let theirs = "[[tools]]\nname = \"theirs\"\ndescription = \"d\"\nsql = \"SELECT 1\"\n";
    std::fs::write(project.join(".nexql/config.toml"), theirs).unwrap();
    let mut command = env.command();
    let mut client = Client::start(command.current_dir(&project));
    let tools = client.tools();
    let listed = names(&tools);
    assert!(listed.contains(&"orders_of") && !listed.contains(&"theirs"));

    let none = Path::new(&project).join("empty.toml");
    std::fs::write(&none, format!("[profiles.main]\nurl = {:?}\n", env.pg.url)).unwrap();
    let out = env
        .command()
        .env("NEXQL_MCP_CONFIG", &none)
        .args(["--profile", "main", "--tools", "custom"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("no usable [[tools]]"));
}
