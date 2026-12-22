Active catalog (56 tools across Schema, Query, Context, Perf, Write, Admin, and Meta):

nexql-mcp is a standalone Postgres MCP server: schema-aware SQL exploration, query
tuning, index/DDL safety, and live database diagnostics for an LLM agent talking to
PostgreSQL over stdio.

## Start here

For a question about specific data, the path is `inspect_or_search` (with the user's
words) → `describe_object` on the tables it found → `run_select`. Add
`get_join_path` when the join isn't obvious from foreign keys. This is the path
models take on their own, and the one the server instructions describe.

For a broad question ("what's in this database?"), call `orient` once. It returns
a compact overview: tables and views with columns, primary key and row estimate,
foreign-key joins, and enum values. Past 40 tables it lists the rest by name only.

When the data may live in another database on the same server, call
`search_all_databases`. It indexes databases it hasn't seen yet, and its hits
carry the `database` to pass to `describe_object` / `run_select`.

## Tool profiles

`--tools` (env `NEXQL_MCP_TOOLS`) limits what `tools/list` advertises, not what a
connection may do:

- `core` (13 tools, for small contexts): `resolve_target`, `orient`,
  `inspect_or_search`, `describe_object`, `get_join_path`, `run_select`,
  `explain_query`, `list_connections`, `switch_connection`, `add_database`,
  `discover_tools`, `execute_sql`, `get_ddl`
- `query` (default, 23 tools): discovery and read-only queries
- `dba`: monitoring and maintenance
- `meta`: discovery plus `discover_tools`
- `full`: every tool

Every tool has a `title`, the four MCP hints, and an `outputSchema` for its
`structuredContent`.

## Replaced names

These names still work and stay listed. Their results carry `deprecated`, a
sentence with the new call.

| Old | New |
|-----|-----|
| `search_schema` | `inspect_or_search` |
| `find_unused_indexes` | `index_usage` with `unused_only: true` (`table` optional) |
| `db_dashboard` | `db_health_check` with `detail: "full"` |
| `deep_plan_analysis` | `explain_query` with `deep: true`, and `analyze: true` to run the query |
| `auto_tune_query` | `suggest_indexes` with `sql` and `analyze: true` |
| `generate_migration` | `schema_diff` with `output: "migration"` |
| `list_extensions` | `server_settings` with `include: ["extensions"]` |
| `rebuild_index` | `refresh_index` with `full: true`, `depth` |
| `create_index_concurrently` | `apply_ddl` |
| `setup_connection` | `add_database` |
| `export_profile` | `nexql-mcp profile export --format full` (or `project`) |
| `import_profile` | `nexql-mcp profile import <file>` |

## Tool categories

- **Schema:** `search_schema`, `inspect_or_search`, `search_all_databases`, `describe_object`, `get_join_path`, `sample_values`, `get_ddl`, `list_schemas`, `list_objects`, `list_databases`, `list_extensions`, `find_missing_fks`, `list_roles`, `schema_diff`, `generate_migration`, `resolve_target`, `orient`
- **Query:** `run_select`, `explain_query`, `export_query`, `deep_plan_analysis`, `auto_tune_query`
- **Context:** `list_connections`, `get_current_context`, `switch_connection`, `set_approval_mode`, `get_index_status`, `server_settings`, `db_dashboard`
- **Perf:** `table_stats`, `index_usage`, `list_running_queries`, `find_blocking_locks`, `slow_queries`, `db_health_check`, `suggest_indexes`, `find_unused_indexes`, `bloat_report`
- **Write (Write+):** `execute_sql`, `edit_row`, `import_data`, `check_ddl_safety`
- **Admin:** `apply_ddl`, `create_index_concurrently`, `run_maintenance`, `terminate_query`
- **Index maintenance:** `rebuild_index`, `refresh_index`
- **Connection setup:** `add_database` (the user types the password on a one-time local page, never in chat), `setup_connection`, `save_profile`, `test_profile`, `export_profile`, `import_profile`
- **Meta:** `discover_tools` (lazy tool activation for the `meta` tool profile), `run_doctor`

## Approval instead of refusal

All tools appear in `tools/list` regardless of `--access-mode`. Nothing the connected role could run in `psql` is refused for its kind. Reads run at once. Anything else waits for the user's approval, which the server asks for through MCP elicitation (a prompt in the client).

The connection's access mode decides what can run without a per-statement prompt once the user has chosen auto mode:

| Mode | Reads | Data changes (DML) | DDL, maintenance, session and server commands |
|------|-------|--------------------|-----------------------------------------------|
| `read` (default) | run | ask every time | ask every time |
| `write` | run | ask, or run unasked in auto mode | ask every time |
| `admin` | run | ask, or run unasked in auto mode | ask, or run unasked in auto mode |

**Approval modes** (per client session, shown by `get_current_context`):

- `prompt` (default): every write or serious command asks.
- `auto` / `turbo`: for an agent running unattended. The agent calls `set_approval_mode`, or the user starts the server with `NEXQL_MCP_APPROVAL=auto` (or `turbo`). The user is asked once per session; after a yes, statements within the access mode run without asking. Four kinds always ask, even in auto mode: SQL that could not be parsed or is nested too deeply to check, statements that name a table denied by policy, statements beyond the connection's access mode, and statements that reach outside the database (`pg_read_file` and other server-file functions, `COPY … TO/FROM` a file or `PROGRAM`, large objects, `dblink`, `ALTER SYSTEM`, `LOAD`, functions that run SQL passed as a string (`crosstab`, `ts_stat`, `query_to_xml`), functions that wrap any of these, and cancelling a superuser's backend). A no turns the session back to `prompt`.

**Clients without approval prompts.** When the client does not support MCP elicitation, the tool returns an error asking the agent to show the user the statement and call again with `approved_by_user: true` if they agree. That argument works only within the connection's access mode, and never for the other kinds that always ask, so a `read` connection stays read-only for such clients. `set_approval_mode` cannot turn on auto mode without a prompt; `NEXQL_MCP_APPROVAL` can, because the user set it.

A superuser connection with `write`/`admin` and without `--i-know-what-im-doing` behaves as `read`, so every change asks.

When masking cannot follow an approved statement, it runs but the answer has the row count instead of the rows, with the reason in `rows_withheld`.

Approved SQL runs in one read-write transaction (`dry_run` rolls back). Statements that cannot run in a transaction (VACUUM, `CONCURRENTLY`, CREATE/DROP DATABASE, ALTER SYSTEM, tablespaces, or SQL with its own BEGIN/COMMIT) run in autocommit, like `psql`, and cannot be dry-run. After a write the pooled connection is reset (`DISCARD ALL`), so `SET`, temp tables and the like do not carry into later calls.

A prompt left unanswered for 5 minutes counts as no: nothing is run, and `approved_by_user` does not override it.

## Errors and size

A failed call has `isError: true` and, in `structuredContent`, `error` (for people; the wording can change) and `code`:

| `code` | Meaning |
|---|---|
| `unknown_tool`, `invalid_arguments` | The call itself is wrong |
| `sql_rejected` | A kind of statement, or a function, this tool does not run |
| `access_denied` | A schema or table the profile denies |
| `approval_required` | Needs a person's approval, and this client could not ask for it |
| `approval_declined` | The person said no, or did not answer |
| `connection_failed`, `index_missing` | No database, or no schema index yet |
| `postgres_error` | PostgreSQL reported it; `sqlstate` has its code |
| `timeout`, `cancelled` | Stopped by the time limit, or by the client |
| `execution_failed` | Anything else |

A `run_select` or `explain_query` result over 20,000 characters has rows left out: `truncated: true`, `rows_shown`, and a `note` on how to get the rest. `export_query` with `format: "json"` returns every row up to `max_rows`.

## Cancel and progress

**Cancel.** `notifications/cancelled` with the request's `requestId` stops the call and its PostgreSQL query, on stdio and HTTP. A client can cancel only its own session's requests, and `initialize` cannot be cancelled. No response follows: over HTTP the request's POST ends as an empty `text/event-stream`. Closing the HTTP connection is not a cancel. A pending approval prompt counts as declined, and the database connection that was sent a cancel is closed rather than reused. A write that had already committed stays committed.

**Progress.** A `tools/call` with `_meta.progressToken` gets `notifications/progress` while the schema index is built (`refresh_index`, and the first use of an index tool). Over HTTP, where a response is plain JSON, none are sent.

## Write tools

| Tool | Notes |
|------|-------|
| `execute_sql` | Any SQL, one or more statements. Reads run; the rest asks (see above). Explicit transaction; `dry_run=true` rolls back; errors roll back. `timeout_ms` may *raise* the statement timeout for this call — see [docs/bulk-operations.md](../bulk-operations.md) |
| `edit_row` | Parameterized insert/update/delete by PK columns; asks |
| `import_data` | Batched INSERT from JSON `rows` array; asks |
| `apply_ddl` | DDL, including CREATE/DROP DATABASE (autocommit). The prompt includes `check_ddl_safety`'s findings. `confirm_destructive` is the older name of `approved_by_user`. `timeout_ms` may raise the statement timeout — see [docs/bulk-operations.md](../bulk-operations.md) |
| `create_index_concurrently` | **No transaction** — `CREATE INDEX CONCURRENTLY` only; asks |
| `run_maintenance` | **No transaction** — `VACUUM` / `ANALYZE` / `REINDEX`; asks |
| `terminate_query` | `pg_cancel_backend` or `pg_terminate_backend` by pid; asks, and a superuser's backend always asks. Refuses only its own session |
| `set_approval_mode` | `prompt`, `auto` or `turbo`. Auto/turbo asks the user once for the session |

## Advisory tools (SQL approach)

| Tool | Approach |
|------|----------|
| `suggest_indexes` | High seq-scan tables (`pg_stat_user_tables`) + unindexed FK columns; optional `pg_stat_statements` slow queries; optional `sql` → EXPLAIN plan heuristics |
| `find_unused_indexes` | `pg_stat_user_indexes` where `idx_scan = 0`, excluding PK / UNIQUE / constraint-backed indexes |
| `bloat_report` | Simplified dead-tuple ratio from `pg_stat_user_tables` (`method: dead_tuple_ratio`) — not physical page bloat |
| `find_missing_fks` | Prefer schema-index join-graph `inferred` edges; catalog fallback: `*_id` columns without FK matching a single-column PK |

Schemas ported from `ToolSpec.ts` (Phase 4) plus the four free advisory tools above.
