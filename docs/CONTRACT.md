# What stays the same in 1.x

Build on what this page calls frozen, and it keeps working in every 1.x release. Two files hold the details, and `cargo test` compares the code with both:

- [`contract-1.0.json`](../crates/nexql-mcp/tests/fixtures/contract-1.0.json) is the surface of 1.0. A release that drops or changes something in it fails the tests. Additions pass.
- [`contract.json`](../crates/nexql-mcp/tests/fixtures/contract.json) is the surface today, additions included.

| Surface | Frozen | Can change in a minor release |
|---|---|---|
| Tools | The names below, their arguments and what those mean, the read-only and destructive hints | Descriptions, titles, order, new optional arguments, new tools |
| Results | The fields in each `outputSchema` | New fields, the wording of text |
| Tool sets | `core`, `query`, `dba`, `meta`, `custom` and `full` exist | Which tools are in them |
| Errors | The codes below | Messages, new codes for new cases |
| Command line | The flags and subcommands below, exit code 0 or not 0 | What is printed for people, new flags |
| Config | The keys below and where the files are | New keys |
| Environment | The names below | New names |
| Schema index | Every 1.x release reads an index of any 1.x release, or builds it again | The files inside |
| MCP | 2026-07-28, 2025-06-18, 2025-03-26 and 2024-11-05 are served | Newer versions are added |

The Rust crates are **not** covered. They follow the version of the binary and may change in a minor release, so pin them exactly.

## Changes

1. Additions come in minor releases. Removing something, or changing what it means, needs 2.0.
2. A name that gets a better one keeps working until 2.0, and says so in its result and in the changelog.
3. A security fix may make a rule stricter in any release, with an advisory.
4. PostgreSQL versions follow [upstream support](https://www.postgresql.org/support/versioning/). Dropping one is a minor release.
5. The newest minor release gets fixes. See [SECURITY.md](../SECURITY.md).

## Tools

- Query: `run_select`, `explain_query`, `export_query`, `sample_values`
- Find: `resolve_target`, `orient`, `inspect_or_search`, `search_all_databases`, `describe_object`, `get_join_path`, `get_ddl`, `list_databases`, `list_schemas`, `list_objects`, `discover_tools`
- Connections: `list_connections`, `get_current_context`, `switch_connection`, `add_database`, `save_profile`, `test_profile`, `run_doctor`, `set_approval_mode`
- Schema index: `refresh_index`, `get_index_status`
- Health: `table_stats`, `index_usage`, `list_running_queries`, `find_blocking_locks`, `slow_queries`, `db_health_check`, `server_settings`, `suggest_indexes`, `bloat_report`, `find_missing_fks`, `list_roles`
- Schema change: `schema_diff`, `check_ddl_safety`
- Write: `execute_sql`, `edit_row`, `import_data`, `apply_ddl`, `run_maintenance`, `terminate_query`

Arguments are in snake_case. These older names are accepted in all of 1.x and are not listed: `connectionId`, `objectHint`, `sourceSchema`, `targetSchema`, `setupId`, and `confirm_destructive` for `approved_by_user`; `ref` for `table`, `object`; `col` for `column`; `a` and `b` for `from` and `to`.

The [twelve names removed in 1.0](tools/README.md#renamed-in-10) return `tool_renamed` in all of 1.x.

## Error codes

A failed tool call has a `code`: `unknown_tool`, `tool_renamed`, `invalid_arguments`, `sql_rejected`, `access_denied`, `approval_required`, `approval_declined`, `connection_failed`, `index_missing`, `postgres_error` (with `sqlstate`), `timeout`, `cancelled`, `execution_failed`.

JSON-RPC errors: `-32700`, `-32600`, `-32601`, `-32602`, `-32603`; `-32002` for an unknown resource up to 2025-06-18; `-32020`, `-32021` and `-32022` in 2026-07-28.

## Command line

Flags: `--profile`, `--dbname`, `--host`, `--port`, `--user`, `--sslmode`, `--env-file`, `--config`, `--workspace-root`, `--stdio`, `--http`, `--http-port`, `--bind`, `--http-token`, `--http-no-auth`, `--http-rate-limit`, `--http-max-sessions`, `--http-session-ttl-secs`, `--http-allowed-host`, `--http-allowed-origin`, `--attach`, `--hub-socket`, `--hub-token`, `--access-mode`, `--allow-writes`, `--i-know-what-im-doing`, `--schemas`, `--max-rows`, `--tools`, `--embeddings`, `--no-update-check`, `--no-agent-note`.

Subcommands, with their flags: `index`, `profile`, `attach`, `doctor`, `init`, `setup`, `query`, `diff`, `agent-guide`, `agent-note`.

Not frozen: `tui`, `onboarding`, `--managed-extension` (for the NexQL extension) and `--protocol-preview` (does nothing since 1.0).

## Config

Your own file, `~/.config/nexql/config.toml` or `NEXQL_MCP_CONFIG`: `default_profile`, `update_check`, `audit_log`, `profiles` and `tools`.

- Each profile: `url`, `host`, `port`, `dbname`, `user`, `password`, `password_command`, `password_file`, `credential_provider`, `sslmode`, `sslcert`, `sslkey`, `sslrootcert`, `ssh_host`, `ssh_port`, `ssh_user`, `ssh_key`, `ssh_known_hosts`, `access_mode`, `schemas`, `deny_schemas`, `deny_tables`, `pii_columns`, `unmask_columns`, `sensitive_name_heuristics`, `personal_data_heuristics`, `show_diagnostic_values`, `allow_functions`, `max_rows`, `statement_timeout_ms`, `folder`, `tags`.
- Each of [your own tools](custom-tools.md): `name`, `description`, `sql`, `connection`, `params`; each param: `name`, `type`, `description`, `required`.

A project's file, `.nexql/config.toml`: `default_profile`, `access_mode`, `schemas`, `deny_schemas`, `deny_tables`, `pii_columns`, `max_rows`, `statement_timeout_ms`, `index_dir`. It can only make rules stricter.

A key this version does not know is ignored in both, so a file written by a later 1.x release still loads. An older release drops keys it does not know when it saves the file.

## Environment

`DATABASE_URL`, `NEXQL_MCP_ACCESS_MODE`, `NEXQL_MCP_ALLOW_WRITES`, `NEXQL_MCP_APPROVAL`, `NEXQL_MCP_ATTACH`, `NEXQL_MCP_CONFIG`, `NEXQL_MCP_DSN`, `NEXQL_MCP_EMBEDDINGS`, `NEXQL_MCP_HTTP_ALLOWED_HOSTS`, `NEXQL_MCP_HTTP_ALLOWED_ORIGINS`, `NEXQL_MCP_HTTP_MAX_SESSIONS`, `NEXQL_MCP_HTTP_NO_AUTH`, `NEXQL_MCP_HTTP_RATE_LIMIT`, `NEXQL_MCP_HTTP_SESSION_TTL_SECS`, `NEXQL_MCP_HTTP_TOKEN`, `NEXQL_MCP_INDEX_DEPTH`, `NEXQL_MCP_INDEX_DIR`, `NEXQL_MCP_LOG`, `NEXQL_MCP_MAX_TIMEOUT_MS`, `NEXQL_MCP_NO_AGENT_NOTE`, `NEXQL_MCP_NO_UPDATE_CHECK`, `NEXQL_MCP_OPEN_BROWSER`, `NEXQL_MCP_SCHEMAS`, `NEXQL_MCP_TOOLS`, `NEXQL_MCP_WORKSPACE_ROOT`, `NEXQL_HUB_SOCKET`, `NEXQL_HUB_TOKEN`.

Not frozen: `NEXQL_MCP_MANAGED` and `NEXQL_SKIP_MODEL_DOWNLOAD`.
