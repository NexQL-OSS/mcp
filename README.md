# nexql-mcp

Standalone Postgres MCP server — schema-aware, read-only by default, installable everywhere.

Your AI assistant reads the real schema before it writes SQL. nexql-mcp works with Claude Desktop, Claude Code, Cursor, VS Code Copilot, Zed and any other MCP client, and runs on your machine.

## Before and after

An illustration with a made-up schema, where orders live in `sales_order` and cities in `party_address`:

> **You:** How much did customers in Pune spend last month?

**Without a schema index**, the model guesses: `SELECT SUM(total) FROM orders JOIN customers ...`. Neither table exists, the query fails, and it guesses again.

**With nexql-mcp**, the model calls `inspect_or_search` with your words and finds `sales_order` and `party_address`, reads their columns with `describe_object`, gets the join from `get_join_path`, and runs one `run_select` in a read-only transaction. Anything that would change data waits for your approval.

```bash
npx -y nexql-mcp@latest postgres://dev@localhost:5432/appdb doctor
```

Claude Desktop users can skip the terminal: get the one-click bundle from [nexql.astrx.dev/mcp/install](https://nexql.astrx.dev/mcp/install?utm_source=github&utm_medium=readme&utm_campaign=mcp). Full steps are under [Install](#install).

**Part of NexQL.** The same server powers the AI tools in [NexQL for VS Code](https://marketplace.visualstudio.com/items?itemName=ric-v.postgres-explorer) and [NexQL Desktop](https://github.com/NexQL-OSS/desktop), a native Postgres workbench. All three can share one connection config.

## Why this exists

Competing Postgres MCP servers expose `connect → run query → return rows`. Models hallucinate table names against schemas that do not exist. NexQL's moat is the offline schema index (TF-IDF, join graph with inferred FKs, RRF fusion with embeddings that need a build from source with `--features embeddings`; released binaries are built without them) built in `pro/src/features/dbindex/`. This repo ports that index plus query/schema/DBA/meta tools from Pro into a fast, trivially installable binary.

## Status

NexQL Pro ships an in-process MCP server locked to VS Code (`pro/src/mcp/`). This repo extracts that capability into an independent Rust binary any MCP client can spawn: Claude Desktop, Cursor, VS Code Copilot, Zed, etc.

**Status:** Phases 0–6 + **Phase 7 extension cutover (stdio spawn)** + **Phase 8 HTTP (bearer, sessions, rate limit)** + **Phase 9 write/admin tools** landed. 44 tools across Schema, Query, Context, Perf, Write, and Admin. Full OAuth gateway stays pro-only. Each HTTP session has its own active connection; the session store is capped (`--http-max-sessions`, LRU) and idle sessions expire (`--http-session-ttl-secs`). See [docs/CUTOVER.md](docs/CUTOVER.md).

## Architecture

```
crates/
├── nexql-mcp/      CLI, subcommands, wiring (binary)
├── nexql-proto/    MCP JSON-RPC types, transports
├── nexql-tools/    tool registry, schemas, executors
├── nexql-index/    dbindex port (builder, store, lexical, joins, embed)
├── nexql-conn/     connection resolution, pool, credentials
└── nexql-policy/   access modes, allow/deny, PII, caps, SQL checks
npm/                npx shim (per-platform optionalDependencies)
mcpb/               one-click Claude Desktop bundle
docs/               per-client setup, tool reference
```

Layering is one-directional: `policy` + `conn` are leaves → `index` → `tools` → binary. `nexql-tools` never depends on `nexql-proto`.

**Database-level statements:** the read tools refuse `CREATE DATABASE` and `DROP DATABASE`. The write tools run them outside a transaction once you approve, or unasked where the connection's access mode and approval mode already allow it. See [docs/tools/README.md](docs/tools/README.md#approval-instead-of-refusal).

## Install

Two ways. Use the bundle if you use Claude Desktop; use `npx` for everything else.

### Claude Desktop — one download

Get the bundle for your computer from **[nexql.astrx.dev/mcp/install](https://nexql.astrx.dev/mcp/install)**,
double-click it, and paste your database URL. No terminal, Node or PATH setup. The install form also has
an "Allow changes to data" switch (off by default) and an optional schema list. The same `.mcpb` files are
attached to every [release](https://github.com/NexQL-OSS/mcp/releases/latest).

### npx or the CLI — every other client

```bash
npx -y nexql-mcp@latest postgres://dev@localhost:5432/appdb doctor
```

`-y` skips the "ok to proceed?" confirmation prompt; `@latest` always resolves the newest published
release instead of whatever npx happens to have cached — always use both together. This is the desired
way to run nexql-mcp: no separate install step, nothing added to `PATH`, works identically whether a
human is typing it or an AI agent is running it on your behalf. Requires [Node.js](https://nodejs.org/)
(npx ships with it) — nothing else.

```bash
# Verify
npx -y nexql-mcp@latest --version

# Setup
npx -y nexql-mcp@latest setup  # initialize connections and db profiles

# Wire your MCP client (or run the guided wizard)
npx -y nexql-mcp@latest init cursor          # Cursor
npx -y nexql-mcp@latest init claude-desktop  # Claude Desktop
npx -y nexql-mcp@latest init vscode-copilot  # VS Code Copilot
npx -y nexql-mcp@latest tui                  # interactive profile + client wiring
```

Client config (`command`/`args`) uses the same pattern — no install step for the client to rely on either:

```json
{
  "mcpServers": {
    "nexql-mcp": {
      "command": "npx",
      "args": ["-y", "nexql-mcp@latest"]
    }
  }
}
```

With no `--profile`, nexql-mcp loads every saved profile (your `default_profile` first) and the assistant can list and switch between them. Add `"--profile", "mydb"` only to pin an app to specific profiles, which is the advanced option. `init <client> --apply` and the setup page do not pin unless you ask them to.

> **If you are an AI coding agent setting this up on a user's behalf:** run `npx -y nexql-mcp@latest init <client> --apply` — non-interactive, no browser needed, writes the merged client config directly (`.mcp.json` for `claude-code`, `claude_desktop_config.json` for `claude-desktop`, etc. — see [docs/clients/README.md](docs/clients/README.md) for exact paths per client). Or drive `nexql-mcp setup`'s HTTP API directly: `POST /api/v1/clients/preview` → `POST /api/v1/clients/apply` (bearer token printed to stderr on startup; request and response bodies in [docs/setup-api.md](docs/setup-api.md)). Prefer this over hand-writing `claude mcp add`-style shell commands or hand-parsing/merging the client's JSON config yourself.
>
> For adding, switching and debugging connections afterwards (never pinning a profile, never handling a password), run `npx -y nexql-mcp@latest agent-guide`. Setup also adds one marked line to your own `~/.claude/CLAUDE.md`, `~/.codex/AGENTS.md` or `~/.gemini/GEMINI.md` pointing at that command, once; `--no-agent-note` skips it and `agent-note --remove` takes it out.

Per-client config paths and paste blocks: [docs/clients/README.md](docs/clients/README.md).

**Claude Code:** `/plugin marketplace add NexQL-OSS/mcp`, then `/plugin install nexql-mcp@nexql`. It adds the server with no profile pinned; see [plugins/nexql-mcp](plugins/nexql-mcp/README.md).

### Other ways to install

`npm install -g nexql-mcp`, the install script, `cargo install`, a manual download, Docker and a source build are in [docs/install.md](docs/install.md), which also lists the glibc 2.35+ requirement for the prebuilt Linux binaries. Not available yet: PyPI wheels (`uv tool install`) and Homebrew.

Listed in the [official MCP Registry](https://registry.modelcontextprotocol.io) as `io.github.NexQL-OSS/nexql-mcp` (the registry checks the line below in the npm package's README, so it stays here):

- mcp-name: io.github.NexQL-OSS/nexql-mcp

### Updates

Once a day nexql-mcp asks the npm registry (`registry.npmjs.org/nexql-mcp/latest`) for the newest version.
The request sends nothing about you or your database, only a `nexql-mcp/<version>` user agent. When a newer
release is out, the chat gets a short notice with the upgrade command for the way you installed it: npx,
npm, pnpm, bun, Volta, cargo, uv, pipx, pip, Homebrew, Docker, the install script or the Claude Desktop
bundle. The model passes it on and, if it can run commands on your machine, offers to run it for you.
`nexql-mcp doctor` prints the same line.

npx configs need `nexql-mcp@latest`. With no tag, `npx -y nexql-mcp` keeps running the copy npx cached first.

Turn the check off with `--no-update-check`, `NEXQL_MCP_NO_UPDATE_CHECK=1`, `update_check = false` in
`config.toml`, or `DO_NOT_TRACK=1`. It is also off when `CI` is set, and fails quietly offline.

## Set up a connection

> Commands below assume `nexql-mcp` resolves on `PATH`. If you're running via npx instead, prefix each one with `npx -y nexql-mcp@latest` in place of `nexql-mcp` — see [Install](#install).

**One-off**, no config — pass a connection string directly:

```bash
nexql-mcp postgres://dev@localhost:5432/appdb
```

**Saved profiles** — put connections in `~/.config/nexql-mcp/config.toml` (override the path with `NEXQL_MCP_CONFIG`):

```toml
default_profile = "local"

[profiles.local]
url = "postgres://dev@localhost:5432/appdb"
access_mode = "read"

[profiles.prod]
host = "prod.example.com"
dbname = "app"
user = "readonly_agent"
password_command = "op read op://vault/pg/password"   # never store plaintext secrets
sslmode = "verify-full"
access_mode = "read"
schemas = ["public", "billing"]
deny_tables = ["auth.*"]
pii_columns = ["public.users.ssn", "public.users.email"]
max_rows = 200
```

Full field reference: [docs/config.example.toml](docs/config.example.toml). Then run bare (`nexql-mcp`): it loads all saved profiles, starts on `default_profile`, and the assistant can switch between them. `nexql-mcp --profile prod` pins the server to that profile alone.

Write table names with their schema when you use `deny_tables`: a name without one is refused if a denied table has the same name, because the connection's `search_path` could lead to it.

### Through an SSH server

A profile can reach PostgreSQL through an SSH server (a jump host):

```toml
[profiles.behind-bastion]
host = "localhost"             # the database, as the SSH server sees it
dbname = "app"
user = "readonly_agent"
ssh_host = "bastion.example.com"
ssh_user = "ops"               # default: your user name
ssh_key = "~/.ssh/id_ed25519"  # default: the keys in ssh-agent
```

`ssh_port` defaults to 22 and `ssh_known_hosts` to `~/.ssh/known_hosts`. The same settings work with `url`. From a terminal: `nexql-mcp profile add NAME ... --ssh-host bastion.example.com`.

- The server's host key must already be in `known_hosts`. Connect once with `ssh ops@bastion.example.com` to check and record it. An unknown or changed key is refused.
- An encrypted key works only through ssh-agent. Run `ssh-add <key>` first. There is no passphrase setting.
- `~/.ssh/config` is not read, so write the real host name, port and user in the profile.
- TLS works as without SSH: `sslmode=verify-full` checks the database's host name.
- Releases before this one ignore `ssh_*` and connect directly.

**Test a connection** before wiring it into a client:

```bash
nexql-mcp postgres://dev@localhost:5432/appdb doctor
# or, for a saved profile (note: --profile goes before the subcommand):
nexql-mcp --profile prod doctor
```

**Guided setup** — an interactive profile editor plus one-keystroke wiring into whichever clients you use:

- `nexql-mcp tui` — terminal UI (see [Interactive TUI](#interactive-tui) below)
- `nexql-mcp setup` — browser UI on loopback (profiles, client wiring, npx/path launch toggle); also `npx -y nexql-mcp@latest setup`

**Add another database from the chat.** Ask your assistant, e.g. *"also connect billing on db.internal:5432 as billing_reader"*. It calls `add_database` with those details, but never a password. nexql-mcp then opens a one-time page on your computer (127.0.0.1, single-use link, expires in 10 minutes). On that page you check the host, database and user, and type the password yourself. nexql-mcp tests the connection, stores the password in your system keychain (or an encrypted file) and adds the database read-only to the running session, with no restart. Your assistant never sees the password, and it can't ask for more than read access. Don't paste passwords into the chat. This also works on a first launch with no saved profile: the server starts with no database, only the connection tools work, and the first database you add becomes active on the assistant's next call.

If the page can't open (e.g. nexql-mcp runs on another machine), the same thing works from a terminal. When you leave out `--password`, it asks for the password without showing it:

```bash
nexql-mcp profile add billing --host db.internal --dbname billing --user billing_reader --access-mode read
```

Set `NEXQL_MCP_OPEN_BROWSER=0` to stop nexql-mcp opening the page itself; your assistant will show you the link instead.

### Wire a client

```bash
nexql-mcp postgres://dev@localhost:5432/appdb init cursor
```

Supported `init` clients: `claude` | `claude-desktop` | `claude-code` | `cursor` | `vscode` | `vscode-copilot` | `zed` | `windsurf` | `antigravity` | `gemini-cli` | `codex` | `copilot-cli` | `cline` | `lm-studio` | `kiro` | `kimi` | `qwen` | `goose` | `opencode` | `continue` | `jetbrains` | `openai-agents`. ChatGPT chat can only reach remote servers over HTTPS; see [docs/clients/README.md § ChatGPT](docs/clients/README.md#chatgpt-no-init-target).

Per-client paste blocks: [docs/clients/README.md](docs/clients/README.md).

### Tool surface / context budget

`--tools core|query|dba|meta|custom|full` (env: `NEXQL_MCP_TOOLS`) restricts which tools are *advertised* to the client — a context-window budgeting knob, not a security boundary, except for `custom`. It's purely advisory: `nexql-policy`'s `access_mode` (`read`/`write`/`admin`, set via `--access-mode` or a profile's `access_mode`) is what actually gates what a call can do. Pick a narrower profile only to reduce how much tool-schema JSON gets loaded into your agent's context window:

- `core` — 13 tools for small contexts: find, read, change and switch
- `query` (default) — core query/discovery tools (schema search, `run_select`, `explain_query`, …)
- `dba` — monitoring/admin tools (health checks, index suggestions, locks, …)
- `meta` — the smallest initial surface, plus `discover_tools` for lazy on-demand activation of the rest (see [docs/tools/README.md](docs/tools/README.md#start-here))
- `custom` — only the queries you define yourself, and nothing else can be called (see [docs/custom-tools.md](docs/custom-tools.md))
- `full` — every active tool

Queries you define yourself are listed in every set.

Write and admin tools stay listed in the profiles that include them, whatever the access mode: a call beyond the connection's mode asks the user first (see [docs/tools/README.md](docs/tools/README.md#approval-instead-of-refusal)).

Exact membership per profile: `nexql-tools/src/registry.rs`'s `CORE_PROFILE`/`QUERY_PROFILE`/`DBA_PROFILE`/`META_PROFILE`/`ACTIVE` constants.

### Serve over HTTP

Most clients start nexql-mcp themselves over stdio. For one that connects to a running server:

```bash
nexql-mcp --http          # http://127.0.0.1:8899/mcp
```

Every request needs `Authorization: Bearer <token>`. Without `--http-token` (or `NEXQL_MCP_HTTP_TOKEN`), the token is made on first start, kept in `~/.local/share/nexql-mcp/http-token` and reused; the server prints that path and a client entry, never the token. `--http-no-auth` turns the token off, on a loopback `--bind` only. A `--bind` other machines can reach needs `--http-token`. See [SECURITY.md](SECURITY.md#http-server).

### Protocol versions

nexql-mcp speaks MCP 2026-07-28, 2025-06-18, 2025-03-26 and 2024-11-05, on stdio and HTTP. The client picks the version.

In 2026-07-28 the server remembers no current connection. Calls take `connection_id` and `database`, and use the connection the server was started with when they name none.

Approval prompts work in every client that can show them (MCP elicitation), on both transports.

## Use with the NexQL VS Code extension

If you already use [`ric-v.postgres-explorer`](https://marketplace.visualstudio.com/items?itemName=ric-v.postgres-explorer) (+ NexQL Pro), you don't need any of the above — the extension can spawn this binary itself and reuse your existing saved connections instead of a separate `config.toml`.

1. Settings → search **NexQL: Mcp: Enabled** (`postgresExplorer.mcp.enabled`) → check it. Off by default.
2. That's it — it takes effect immediately (no reload needed) and picks up every connection already saved in `postgresExplorer.connections`. It shows up as an MCP server named **NexQL** in Copilot Chat / agent-mode tool pickers.

The extension resolves the binary in this order: `postgresExplorer.mcp.binaryPath` setting → `NEXQL_MCP_BIN` env var → a copy bundled with the extension → whatever `nexql-mcp` is on your `PATH` (i.e. anything installed via npm/cargo/curl above). Set `postgresExplorer.mcp.binaryPath` explicitly if you want the extension to use a specific install.

### Interactive TUI

```bash
nexql-mcp tui
```

Guided profile editor: add/edit/delete a connection profile, test-connect it live before saving, then pick any of 16 clients (Claude Desktop, Claude Code, Cursor, VS Code, Copilot Chat, Zed, Windsurf, Antigravity, Gemini CLI, Codex, Copilot CLI, Cline CLI, LM Studio, Kiro, Kimi Code, Qwen Code) to wire it into at once. Each selected client's real config file is read, merged (existing unrelated servers are preserved), shown as a diff, and only written after you confirm — a timestamped backup is kept alongside it. `continue` / `goose` / `opencode` / `jetbrains` / `openai-agents` have no safe on-disk merge target, so those stay copy-paste snippets in the summary screen, same as `init`.

Keys: `n` new · `e`/Enter edit · `d` delete · `t` test · `w` wire into clients · `q` quit. Bare `nexql-mcp` (no URL, no flags) launches the TUI automatically when nothing else resolves a connection.

### Releases

Pushing a `v*` tag triggers [`.github/workflows/release.yml`](.github/workflows/release.yml): builds
darwin arm64/x64, linux gnu arm64/x64, and windows x64; attaches archives, per-platform `.mcpb` bundles,
a CycloneDX SBOM, and a rendered Homebrew formula to a GitHub release; publishes the npm packages and
GHCR image; and publishes the workspace crates to crates.io in dependency order. A follow-up workflow
([`publish-mcp-registry.yml`](.github/workflows/publish-mcp-registry.yml)) then lists the release on the
MCP Registry via GitHub OIDC. Linux GNU binaries are built on Ubuntu 22.04 (glibc 2.35). Musl targets remain deferred until a clang-enabled musl builder is validated.

## Development

```bash
cargo check          # workspace compile
cargo run -p nexql-mcp -- doctor
cargo test -p nexql-mcp -- init_clients
cargo fmt --all
cargo clippy --workspace --all-targets
```

Read [CLAUDE.md](CLAUDE.md) and [docs/REFERENCE.md](docs/REFERENCE.md) before implementing.

## Privacy and telemetry

`nexql-mcp` itself collects and sends no telemetry. The NexQL apps that can host it (VS Code
extension, Desktop) have optional, anonymous usage telemetry; what it sends, and what it never
sends, is documented at [nexql.astrx.dev/telemetry](https://nexql.astrx.dev/telemetry).

## License

GPL-3.0-only for all crates in this repo, from v0.2.0 onward. If you distribute this
program or a derivative — including bundled inside another application — you must
release your source under the GPL as well.

Releases up to and including **v0.1.6** were published under Apache-2.0. That grant
is irrevocable for those versions and is unaffected by this change.

Copyright is held solely by the NexQL-OSS Team, so commercial licenses that lift the
GPL obligation are available on request. Premium extensions (provider embeddings,
team sync, hosted gateway) live in a separate proprietary crate.

## Roadmap

| Phase | Deliverable |
|-------|-------------|
| 0 | Spike: tokio-postgres + candle MiniLM proof |
| 1 | `nexql-conn` + `nexql-policy` + pg_query validator |
| 2 | MCP stdio transport + ~8 catalog tools |
| 3 | `nexql-index` (byte-compatible with TS format) |
| 4 | Full tool surface, resources, prompts, completions |
| 5 | Local embeddings + RRF fusion |
| 6 | v1.0 ship: cargo-dist, npm, brew, Docker, MCPB |
| 7 | Extension cutover — VS Code spawns binary via stdio MCP definition |
| 8 | Streamable HTTP + bearer token (`--http`; token from `--http-token` / `NEXQL_MCP_HTTP_TOKEN` or a stored file) — OAuth gateway = pro |
| 9 | Write/admin tools + `validate_write_sql` (opt-in `--access-mode write\|admin`) |
| 10 | Agent ergonomics — `orient` one-call bootstrap, `discover_tools` + `--tools` context-budget profiles, `init <client> --apply`, `save_profile` merge semantics, `apply_ddl` destructive-confirm gate, per-call `timeout_ms` ([docs/roadmap/claude-review-2026-08-23.md](docs/roadmap/claude-review-2026-08-23.md)) |

Full plan: internal design doc (federated-greeting-badger). Cutover details: [docs/CUTOVER.md](docs/CUTOVER.md).

## Reference implementation

TypeScript sources in the sibling `nexql-pro` checkout (chat still uses these; MCP HTTP stack removed):

- `pro/src/mcp/McpDefinitionProvider.ts` — stdio spawn of this binary
- `pro/src/mcp/NexqlMcpStdioHost.ts` — ephemeral profile + binary resolve
- `pro/src/providers/chat/tools/ToolSpec.ts`
- `pro/src/providers/chat/tools/ToolExecutor.ts`
- `pro/src/features/dbindex/*`
