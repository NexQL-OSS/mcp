---
name: nexql-setup
description: Add, switch or debug Postgres connections for the NexQL MCP server (nexql-mcp), including a server that shows as failed or has no tools. Use when the user mentions NexQL, nexql-mcp, a Postgres connection, "add a database", or the nexql MCP server not connecting.
---

# NexQL connections

Read the full guide first. It matches the installed version and has the error table:

```bash
npx -y nexql-mcp@latest agent-guide
```

If that says `unrecognized subcommand`, the published release is older than the guide. Read
https://github.com/NexQL-OSS/mcp/blob/main/crates/nexql-mcp/assets/agent-guide.md instead
and skip step 4.

The rules that matter most:

- **Never pin a profile.** Leave `--profile` out of every server entry. Unpinned, the server
  loads all saved profiles (default first) and you move between them with `list_connections`
  and `switch_connection`.
- **Never ask for or type a password.** The user enters it on a local page or in their own terminal.
- Read-only is the default. Do not raise `access_mode` to get around a refusal.

## Steps

1. **Check state.** If the `nexql` tools are available, call `list_connections` and
   `get_current_context`. If not, the server did not start: run
   `npx -y nexql-mcp@latest profile list`, then `npx -y nexql-mcp@latest doctor` for the error.
   `could not connect to ...` means the default profile is unreachable, which stops the server.
   `no database is connected yet` means no profile exists: the server runs and `add_database`
   works. On an older release the same case exits with `no connection source resolved`.
2. **Add a database.**
   - Tools available: call `add_database` (host, port, database, user, no password). Tell the
     user to check the details and type the password on the page that opens.
   - Tools not available: ask the user to run `npx -y nexql-mcp@latest setup` (browser page) or
     `npx -y nexql-mcp@latest profile add NAME --host H --dbname D --user U --sslmode require`
     (asks for the password, hidden) in their own terminal. You cannot answer that prompt.
3. **Verify.** `npx -y nexql-mcp@latest profile test NAME`, then have the user reconnect
   the server with `/mcp` (or restart Claude Code) if it was not running.
4. **Leave a note for next time.** Once, after setup works, run
   `npx -y nexql-mcp@latest agent-note claude-code`. It adds one marked line to the user's
   `~/.claude/CLAUDE.md` and never duplicates it. Tell the user what it wrote and that
   `agent-note claude-code --remove` takes it out.
