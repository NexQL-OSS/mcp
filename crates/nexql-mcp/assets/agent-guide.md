# nexql-mcp: guide for AI agents

You are reading this because a user set up NexQL (`nexql-mcp`, a Postgres MCP server) and
wants help adding, switching or debugging database connections. Print it again any time
with `npx -y nexql-mcp@latest agent-guide`.

## Rules

1. **Never pin a profile.** Do not add `--profile <name>` to the server entry in any client
   config. Unpinned, the server loads every saved profile (the default first) and you switch
   between them with `list_connections` / `switch_connection`. Pin only when the user asks
   for it by name (`init <client> --apply --profile <name>`).
2. **Never ask for, accept or type a database password.** Do not put one in a command, a
   URL or the chat. The user types it themselves, on the local page that `add_database`
   opens or in their own terminal. Passwords end up in the OS keyring (or an encrypted
   file), never in client config.
3. **Read-only is the default.** Do not raise a profile's `access_mode` unless the user asks.
   Prefer a least-privilege role (`npx -y nexql-mcp@latest profile readonly-role` prints the SQL).
4. Run every CLI command as `npx -y nexql-mcp@latest <command>` unless `nexql-mcp` is on PATH.

## 1. See where things stand

```bash
npx -y nexql-mcp@latest profile list        # saved profiles, "(default)" marks the default
npx -y nexql-mcp@latest --version
```

Profiles live in `~/.config/nexql-mcp/config.toml` (override with `NEXQL_MCP_CONFIG`).
If the server is already connected in this session, call `get_current_context` and
`list_connections` instead.

## 2. Add a connection

**Server is running (you can call its tools):** call `add_database` with host, port,
database and user, and no password. It opens a one-time page on the user's machine
(127.0.0.1, single-use, expires in 10 minutes). Tell the user to check the details and
type the password there. The database is tested, saved read-only and added to the running
session with no restart. This also works on a first install: with no saved profile the
server still starts, every database tool answers `no database is connected yet`, and the
first database added becomes the active one on your next call.

**Server is not running** (releases before this behaviour exist, or it fails to start, see
section 5): you cannot answer a hidden password prompt, so have the **user** run one of
these in their own terminal:

```bash
npx -y nexql-mcp@latest setup        # browser page: connect, safety, apps
npx -y nexql-mcp@latest profile add NAME --host HOST --dbname DB --user USER \
    --sslmode require --access-mode read     # asks for the password, hidden
```

Without typing a password at all: `--password-command 'op read op://vault/pg/password'`,
`--password-file PATH`, a `~/.pgpass` entry, or `trust` auth for local databases.
Hosted databases (RDS, Neon, Supabase, Azure) usually need `--sslmode require`.
The first profile saved becomes the default. `--set-default` changes it later.

Check it before relying on it:

```bash
npx -y nexql-mcp@latest profile test NAME
npx -y nexql-mcp@latest --profile NAME doctor   # --profile goes before the subcommand
```

`doctor` prints the Postgres version, whether the role is a superuser (a superuser is
treated as read-only unless the user passes `--i-know-what-im-doing`), the session
guards and which columns are masked as PII.

After adding a profile to a server that was not running, the client must reconnect
(Claude Code: `/mcp` then reconnect, or restart it).

## 3. Wire an app (no pin)

```bash
npx -y nexql-mcp@latest init claude-code --apply     # or cursor, vscode, codex, gemini-cli, ...
```

This merges the server entry into the client's config and leaves `--profile` out. In
Claude Code the plugin does the same: `/plugin marketplace add NexQL-OSS/mcp`, then
`/plugin install nexql-mcp@nexql`. Setup also adds one short note about nexql-mcp to the
user's own CLAUDE.md / AGENTS.md / GEMINI.md, only once (skip with `--no-agent-note`;
see `agent-note` below).

## 4. Switch and inspect

- `list_connections`: every loaded profile and its access mode.
- `switch_connection`: make another one active. Other tools take a `database` argument too.
- `get_current_context`: active connection, access mode, approval mode.
- `orient`: one-call overview of the active database. Start here for an unfamiliar one.
- `run_doctor`: the doctor report from inside the session.

Reads run at once. Writes and DDL ask the user for approval (see docs/tools/README.md).

## 5. Debugging

Run the server by hand to see its real error: `npx -y nexql-mcp@latest doctor`. In Claude
Code, `/mcp` shows the server's state and `claude --debug` shows its stderr.

| You see | Cause | Fix |
|---|---|---|
| `no database is connected yet` (a tool result) | No saved profile and no `DATABASE_URL`. The server runs, but only connection tools work. | `add_database` (section 2). The new connection is active on your next call. |
| `server error: no connection source resolved` | Same cause on an older release, where the server exits at startup and has no tools. Also what `doctor` prints. | Add a profile from a terminal (section 2), then reconnect. |
| `server error: could not connect to user@host:port/db: ...` | The first profile (the default, or `DATABASE_URL` if set) is connected at startup and its failure stops the server, even if other profiles are fine. | `profile test <default>`. Fix its host, port, user, password or `--sslmode`, or point `default_profile` in config.toml at a working profile. |
| `warning: profile "x" could not be resolved: ...` | That profile is skipped (bad `password_command`, missing file, ...). Others still load. | Fix or remove it: `profile list`, `profile test x`. |
| `profile not found: x` | The client entry is pinned to a name that does not exist. | Remove `--profile x` from the entry (`init <client> --apply` rewrites it), or save that profile. |
| `No matching entry found in secure storage` | Password missing from the keyring (older builds lost it on Windows/macOS). | `profile set-password NAME`. |
| `password authentication failed`, `no pg_hba.conf entry` | Wrong credentials, or the server wants TLS or another source address. | Retest with `--sslmode require`; check the user and host. |
| `GLIBC_2.39 not found`, `npx: command not found` | Old Linux or no Node. | See the README's install fallbacks. |
| Tools missing in the client | The default `query` tool profile lists 21 tools and leaves out the write and admin ones (`core` lists 13). | `NEXQL_MCP_TOOLS=full` (or `dba`, `core`) in the entry's `env`. |
| A change is refused or waits | Read-only default or approval prompt. | Show the user the statement and let them approve. Do not edit `access_mode` to get around it. |

Environment: `DATABASE_URL` / `POSTGRES_URL` in the client entry's `env` becomes the active
connection and saved profiles stay available beside it. Every CLI flag has a
`NEXQL_MCP_<UPPER_SNAKE>` equivalent.

## 6. The agent note

`nexql-mcp agent-note` adds one short block to the user's own instruction file, so
future sessions know where to find this guide. Files: `~/.claude/CLAUDE.md`
(`$CLAUDE_CONFIG_DIR`), `~/.codex/AGENTS.md` (`$CODEX_HOME`), `~/.gemini/GEMINI.md`.
The block sits between `<!-- nexql-mcp:start -->` and `<!-- nexql-mcp:end -->`. Running it
again changes nothing, and it never adds a second copy.

```bash
npx -y nexql-mcp@latest agent-note claude-code    # add or refresh
npx -y nexql-mcp@latest agent-note claude-code --remove
```
