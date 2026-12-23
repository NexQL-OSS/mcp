# For a security reviewer

What to look at in nexql-mcp, what we claim, and where the code and tests are. **No outside review has been done yet.** [SECURITY.md](../SECURITY.md) has the rules in full, with their known limits.

## Who is trusted

| Party | Trusted with |
|---|---|
| The user, their own config file, flags and environment | Everything the database role can do |
| The assistant (model) | Nothing. It may be misled by text in the data. It chooses tools and arguments |
| The MCP client program | Showing prompts and reporting the answer honestly |
| A project's `.nexql/config.toml` | Making rules stricter, choosing a saved profile |
| Data and names in the database | Nothing |
| Other programs on the machine, web pages in a browser | Nothing over HTTP without the token |

Out of scope: a malicious MCP client or PostgreSQL server operator, another program running as the same user, and what the database role itself is allowed to do.

## The six areas

### 1. The statement checks
Claim: a read tool runs one statement that only reads, calls only functions known to change nothing, and names no denied table. SQL that cannot be checked completely is refused by the read tools and asks in the write tools.

- `crates/nexql-policy/src/walk.rs` (one walk over the whole parse tree), `sql.rs`, `assess.rs`, `functions.rs`
- `crates/nexql-tools/src/catalog_guard.rs`: functions and table names looked up in the live catalog
- `crates/nexql-conn/src/pool.rs`: `begin_read_only`, the last barrier
- Tests: `nexql-policy/tests/injection_corpus.rs`, `node_types.rs`; `nexql-tools/tests/safety_regressions.rs`, `safe_by_default.rs`

Try: statement shapes whose nodes are walked but not judged; functions reached without a call in the text; a name that means one table to the check and another to PostgreSQL.

### 2. Approvals
Claim: a write beyond what the connection allows runs only after `accept` with `confirm: true`, for exactly the SQL, arguments, connection, server and login that were shown, once.

- `crates/nexql-tools/src/approval.rs` (the only gate), `session.rs` (`approval_target`)
- `crates/nexql-proto/src/input.rs`: the signed `requestState` of 2026-07-28: key per process, bound to the caller and the request, single use, 5 minutes
- `crates/nexql-proto/src/http.rs`, `http_modern.rs`: prompts on the event stream of a call, answered in the same session
- Tests: `nexql-mcp/tests/modern_protocol.rs`, `input::tests`, `approval::tests`, `nexql-tools/tests/approval_live.rs`

Try: an answer used for other SQL, twice, late, from another session or process; a connection that changes while the prompt is open; `auto` mode with a statement above the access mode.

### 3. HTTP
Claim: without the token nothing answers. A web page cannot reach the server through the browser, also not by DNS rebinding. One session does not see another's connection or prompts.

- `crates/nexql-proto/src/http_guard.rs`, `http.rs`, `http_modern.rs`; `crates/nexql-mcp/src/http_token.rs`
- `crates/nexql-mcp/src/setup/`, `password_page.rs`: the local setup pages
- Tests: in those files, and `nexql-mcp/tests/legacy_sessions.rs`

Known limit: everyone who holds the token is one user.

### 4. Masking
Claim: a masked column's values do not come back under another name, through a view, a function's result, statistics, a query list or an error message.

- `crates/nexql-policy/src/lineage.rs`, `filter.rs`; `crates/nexql-tools/src/cell_json.rs`, `error.rs`
- Tests: `nexql-tools/tests/cell_json.rs`, `safe_by_default.rs`, `lineage` unit tests

Known limit: masking goes by name and origin. It does not stop someone from testing guesses with `WHERE email = …`.

### 5. The user's own tools
Claim: a caller can change values only, never the SQL, its connection or its rules. With `--tools custom` nothing else can be called.

- `crates/nexql-tools/src/custom.rs`; `run_custom` and `call_inner` in `exec.rs`
- Tests: `nexql-mcp/tests/custom_tools.rs`, `custom::tests`

### 6. SSH
Claim: a profile with `ssh_host` never connects directly, and no login is tried before the host key matched `known_hosts`. No local port is opened.

- `crates/nexql-conn/src/ssh.rs`; the `ssh` branches in `pool.rs`, `resolve.rs`
- Tests: `nexql-conn/tests/ssh_live.rs`, `ssh_agent.rs`

## Set up

```bash
sudo apt install clang libclang-dev libdbus-1-dev postgresql
export PATH="$(ls -d /usr/lib/postgresql/*/bin | tail -1):$PATH"   # not as root
NEXQL_REQUIRE_LIVE_PG=1 cargo test --workspace
cargo build --release -p nexql-mcp
```

A target to attack: a database with a table in `deny_tables`, one with an `email` column, and a role with more rights than the profile allows. `audit_log = "audit.jsonl"` in the config records what ran and why.

## What we ask for

- Findings with steps to reproduce, rated by what an assistant that follows hostile text could reach. Report them as [SECURITY.md](../SECURITY.md#reporting-a-vulnerability) says, not in public issues.
- A statement on each claim above: holds, does not hold, or not checked.
- The commit that was reviewed. Changes to the files above after that need another look before a release.
