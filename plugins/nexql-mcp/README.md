# NexQL Postgres MCP plugin for Claude Code

Adds the [nexql-mcp](https://github.com/NexQL-OSS/mcp) server to Claude Code. It runs
`npx -y nexql-mcp@latest`, so it needs [Node.js](https://nodejs.org/) and nothing else.

```text
/plugin marketplace add NexQL-OSS/mcp
/plugin install nexql-mcp@nexql
```

Run `/reload-plugins` (or restart Claude Code) afterwards.

## Connections

The plugin does not pin a database profile. nexql-mcp loads every saved profile (the
default first), and the assistant can list and switch between them with `list_connections`
and `switch_connection`.

With no saved profile the server still starts: ask Claude to add a database and it calls
`add_database`, which opens a local page where you type the password, so it never goes
through the chat. On releases before this behaviour, the server exits with
`no connection source resolved` until you add a profile from a terminal:

```bash
npx -y nexql-mcp@latest setup
```

If a connection fails, ask Claude to
help with NexQL. The `nexql-setup` skill reads the agent guide (`npx -y nexql-mcp@latest
agent-guide`), which covers adding, switching and the common errors.

Access is read-only by default. Writes and admin statements wait for your approval.

## Updates

The plugin has no `version`, so Claude Code updates it with each new commit of this
repository. The server itself is `nexql-mcp@latest`, so it follows the newest npm release
regardless of the plugin.

To pin a profile for one project instead, use `npx -y nexql-mcp@latest init claude-code --profile <name> --apply`.
