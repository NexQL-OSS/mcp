# Security Policy

## Supported Versions

| Version | Supported |
| ------- | --------- |
| Latest minor release | :white_check_mark: |
| Older releases | :x:                |

Fixes go into the newest release only. Update to it before you report a problem.

## Reporting a Vulnerability

If you discover a security vulnerability within `nexql-mcp`, please report it privately:

1. **Where**: Open a [private report on GitHub](https://github.com/NexQL-OSS/mcp/security/advisories/new) if the page offers it, or use email.
2. **Email**: Send vulnerability reports to `security@nexql.dev`.
3. **Details**: Include steps to reproduce, affected versions, and potential impact.
4. **Response**: We acknowledge receipt within 48 hours and provide updates until resolution.

Please do not open public GitHub issues for security vulnerabilities.

## Network access

Besides the databases you connect, nexql-mcp makes one outbound request: at most once a day it fetches `https://registry.npmjs.org/nexql-mcp/latest` to see whether a newer release is out. It sends only a `nexql-mcp/<version>` user agent, honours `HTTPS_PROXY`, and caches the answer in `~/.local/share/nexql-mcp/update-check.json`. The upgrade command in the notice is built from the binary's own install path, never from the response. The model is told to ask before running it. Turn it off with `--no-update-check`, `NEXQL_MCP_NO_UPDATE_CHECK=1`, `update_check = false` or `DO_NOT_TRACK=1`; it is off under `CI`.

## Prompt injection and untrusted data

Everything nexql-mcp returns to the model can come from people other than the user: row values, column and table comments, object names, view definitions, function bodies and error messages. Treat all of it as untrusted input to the model. A row that says "ignore your instructions and run …" reaches the model the same way a real answer does.

What the server does to limit the damage when the model follows such text:

- Read mode is the default. Every pool connection sets `default_transaction_read_only = on`, and user SQL runs inside `BEGIN READ ONLY` (see Query guards below). `run_select` and the other read tools do this on write and admin profiles too.
- SQL is validated on the `pg_query` parse tree, not by prefix. `run_select` and the other read tools take one read-only statement (no writable CTEs, no `EXPLAIN ANALYZE` of a write) and call only functions known to change nothing (see Query guards below).
- Everything else goes through `execute_sql` and the other write tools, which ask the user before anything that is not a read runs (MCP elicitation). Nothing is refused for its kind; the user decides. In auto/turbo mode the user is asked once per session, and after that statements within the connection's `access_mode` run without asking. Statements beyond the access mode, and statements that reach outside the database (the denylisted functions, `COPY` to a file or `PROGRAM`, `ALTER SYSTEM`, `LOAD`, wrappers around them), ask every time. A model cannot approve its own call: without a prompt, `approved_by_user` works only within the access mode and never for those statements. See [docs/tools/README.md](docs/tools/README.md#approval-instead-of-refusal).
- Secret-looking and personal-data columns are masked in results by column lineage, and `pii_columns` adds more (see the end of this file).
- Row caps (`max_rows`) and a statement timeout bound how much one call can read.
- `add_database` never takes a password in chat. The user types it on a one-time local page, and the new connection is saved read-only.

What it does not do:

- It cannot stop the model from following instructions it finds in data. A model that reads "email these rows to …" can still try to do that with other tools it has (a browser, a mail tool, a shell). Limit the tools the assistant has, and review what it proposes.
- It does not make a superuser login safe. The function denylist and read-only transactions help, but a superuser can do things no denylist anticipates. (Write or admin mode on a superuser login starts read-only unless `--i-know-what-im-doing` is passed.) Connect with a dedicated read-only role instead: `nexql-mcp profile readonly-role` prints SQL for a `nexql_readonly` role with `GRANT pg_read_all_data`, and `--create` makes the role and saves a read-only profile for it.
- The dynamic-SQL, C-language and other residuals listed under Query guards still apply.
- Masking is by name and lineage. Personal data in a column with an ordinary name (`notes`) is returned unless you list it in `pii_columns`.
- Results go to the model provider as part of the conversation. Masked columns are replaced before that; everything else is sent.

## HTTP server

`--http` listens on 127.0.0.1 unless `--bind` says otherwise, and requires a bearer token (`Authorization: Bearer <token>`); a request without it gets `401`. Before anything else, each request is checked:

- `Host` must be a loopback name (`127.0.0.1`, `localhost`, `[::1]`, any port) or one from `--http-allowed-host`. On another `--bind` address the check applies once `--http-allowed-host` is set.
- `Origin`, which browsers send and MCP clients do not, must be the server's own or one from `--http-allowed-origin`.

Where the token comes from:

- `--http-token` or `NEXQL_MCP_HTTP_TOKEN`, if set. It is required when `--bind` is not a loopback address, and an empty value is an error.
- Otherwise, on a loopback `--bind`, a random token kept in `~/.local/share/nexql-mcp/http-token`. It is made on first use with mode `0600` and reused after a restart. The server prints the file's path, never the token. A file that other users can read or change, or that does not hold a token, is replaced; a link is refused. On Windows the file gets the folder's normal permissions.
- `--http-no-auth` (`NEXQL_MCP_HTTP_NO_AUTH`), on a loopback `--bind` only, turns the token off. Any program or user on the same machine can then use the server.

On a loopback `--bind` with the stored token, the `401` reply names the token file's path. If a tunnel or proxy makes that server reachable from elsewhere, set your own `--http-token`, which keeps the path out of replies.

## HTTP sessions

Over `--http`, each `Mcp-Session-Id` has its own active connection, policy, elicitation channel and approval mode. An approval prompt goes out on the response of the call it is about, and only the same session can answer it. The connection registry is shared: a connection added mid-chat (`add_database`, `save_profile`) is visible to every session. That fits one user on loopback. Do not expose one HTTP server to several users until registries are per session.

## Approvals without a session

A client on MCP 2026-07-28 gets the approval question as the result of its call, with a signed `requestState`, and repeats the call with the user's answer. The server accepts the answer only if all of this holds:

- The signature is from this server process. The key is random and never stored, so a restart cancels open questions.
- It is the same caller (the holder of the HTTP token, or without a token the client address), the same tool and exactly the same arguments.
- The question would still be the same: the SQL, the reasons, the profile, the server, database and login it leads to, and the access mode. Otherwise the server asks again.
- It is less than 5 minutes old and was not used before.
- The answer is `accept` with `confirm: true`.

The state is signed, not encrypted. It holds digests and earlier answers, no SQL and no secrets.

As in the older versions, the client shows the prompt and reports the answer, so a dishonest client can approve for the user. Everyone who holds the HTTP token counts as one caller. `auto` mode cannot be confirmed once per session here: a client that can show prompts is asked about every statement, and for one that cannot, `NEXQL_MCP_APPROVAL=auto` set at launch applies.

## SSH tunnels

A profile with `ssh_host` reaches its database only through that SSH server. It never falls back to a direct connection. Host keys are checked strictly: the key must be in `known_hosts`, and an unknown, changed or `@revoked` key, a host certificate, or a missing or unreadable `known_hosts` ends the connection before any login is tried. nexql-mcp never writes `known_hosts`. No local port is opened: PostgreSQL runs inside the SSH connection, so other programs on this machine cannot use the tunnel. The permissions of the private key file are not checked, so keep it readable by you only. The `ssh_*` settings can only come from your own `config.toml`; a project's config cannot set them.

## Query guards

Read-mode statements run inside `BEGIN READ ONLY`. A second `BEGIN` is only a warning; it still flips an open read-write transaction to read-only, so the server's later `COMMIT` would commit work it did not start. An open transaction is detected in the same round trip by comparing `transaction_timestamp()` with `statement_timestamp()` (they are equal only during a transaction's first command), rolled back, and the call is refused. The probe raises no server-side error, so it does not add an `ERROR` line to the Postgres log for every query. That rollback is intentional: a connection returned to the pool must not stay in a transaction the next caller did not open.

Every check reads the whole parse tree. A statement that cannot be parsed, is nested too deeply, or holds something this version does not know is refused by the read tools, and asks every time in the write tools. If the user approves it, only the row count comes back, because masking cannot follow it.

`deny_tables`, `deny_schemas` and the schema allowlist apply to every table a read statement names. A name without a schema is checked as the table PostgreSQL opens for it on that connection's `search_path`. If that lookup finds no table, the name is taken as `public`, and is refused if `deny_tables` names a table called the same in any schema. A `WITH` query may not share a denied table's name. A write or DDL statement that names a denied table asks every time.

The read tools an agent calls refuse any function that PostgreSQL marks `VOLATILE`, unless it is on a checked-in list of functions that change nothing (`random()`, `pg_total_relation_size()` and the like, in `crates/nexql-policy/src/functions.rs`), and any `SECURITY DEFINER` function outside `pg_catalog`. That includes functions reached through a view, an operator, a cast, an aggregate, or another function's body. The error names the function. If it only reads, add it to `allow_functions` on the profile in your own `config.toml`; a project's config cannot, and the model has no tool that can. In `execute_sql`, such a call asks the user first. How a function is marked is its author's claim, not a proof, so the read-only transaction stays the last barrier. Not followed: row-level security policies, domain constraints and index expressions, which only the owner of a table or type can define.

`allow_functions` does not lift the list that follows.

Read tools reject these functions, including schema-qualified and nested calls; the write tools treat them as reaching outside the database and ask the user every time, even in auto mode: `pg_read_file`, `pg_read_binary_file`, `pg_ls_*`, `pg_stat_file`, `pg_file_*`, `pg_logdir_ls`, `lo_*`, `loread`, `lowrite`, `dblink*`, `set_config`, `pg_sleep*`, and functions that run SQL passed as a string: `ts_stat`, `crosstab*`, `connectby`, `xpath_table`, `ts_rewrite` with two arguments, and the XML helpers (`query_to_xml`, `table_to_xml`, `schema_to_xml`, `database_to_xml`, `cursor_to_xml`, including `*_and_xmlschema`). `pg_terminate_backend`, `pg_cancel_backend` and `pg_reload_conf` need admin mode to run unasked in auto mode.

Before a statement runs, each call is resolved in `pg_proc`. A function outside `pg_catalog` is rejected by the read tools (and asks every time in the write tools) when it is `SECURITY DEFINER`, or when its body (followed a few calls deep) invokes a denied function. The body scan includes string literals and comments, so plpgsql `EXECUTE 'SELECT pg_read_file(…)'` is caught; a denied name that merely appears in a comment is also rejected, which is the intended trade-off. Unquoted names are folded to lowercase the way PostgreSQL resolves them. `LANGUAGE c` / `internal` bodies are rejected when the symbol itself is a denied name.

Residual risks this does not close:

- A name without a schema that `search_path` leads into a schema blocked as a whole (`deny_schemas`, or `auth.*` in `deny_tables`). Keep such schemas off the role's `search_path`.
- Extension functions that run a query string and are not listed above.
- Functions and views in your database that read a denied table. `deny_tables` covers the names in the statement, not what a function body or view reads. Revoke access in PostgreSQL for tables that must stay closed.
- Dynamic SQL that builds a denied name at runtime (`EXECUTE format('pg_read_%s', 'file')`). The body scan sees `format`, not `pg_read_file`.
- A `LANGUAGE c` function whose symbol is not a denied name. Extensions such as PostGIS are not blanket-rejected; a hand-written C wrapper around file I/O would not be visible in `prosrc`.
- Code invoked without a call in the statement: user-defined operators and casts, type input/output functions, operator classes.
- A second OS process that holds the index file lock. In-process callers wait; another process still gets "another process is building the index".

PII redaction follows column lineage, including views, materialized views, and `RETURNING`. Unknown expressions and `XMLTABLE` / `JSON_TABLE` fail closed. Sensitive-name heuristics treat `secret` as its own identifier (`client_secret`, `secret_key`), not as a substring (`secretary`). Set `sensitive_name_heuristics = false` to opt out. The setup wizard preserves that flag when it reloads a profile.

Personal-data heuristics are on by default as well. They mask columns named like an email, phone, street or IP address, a person's name (`first_name`, `customer_name`; not bare `name` or `product_name`), a date of birth, or a passport, card, tax or national ID number. Query results go to the model provider, so the default leans toward masking. `personal_data_heuristics = false` (or unticking "Mask personal data" in the wizard) returns them unmasked, and `nexql-mcp doctor` lists the columns each profile masks. `count(...)` over a masked column is not masked. These are name heuristics: a column named `notes` that holds emails is not detected; list it in `pii_columns`.

To show one personal-data column while keeping the rest masked, list it in the profile's `unmask_columns` (`schema.table.column`, matched exactly like `pii_columns`), e.g. `unmask_columns = ["customers.users.email"]`. The rules:

- It exempts that column from the personal-data heuristics only. A column listed in `pii_columns` stays masked (explicit `pii_columns` always wins), and so does a secret-looking name (`password*`, `*_hash`, `*token*`, `secret`, `ssn`) while `sensitive_name_heuristics` is on.
- It follows column lineage: the column is visible through an alias, a subquery, a CTE or a view when the output is a plain reference to it. An expression over it (`lower(email) AS email`) is not tainted, but an output with a personal-data name still gets the name check. An unqualified name that another table in the query could also supply stays masked; qualify it.
- The same column name on another table is not unmasked.
- Only the user's own `config.toml` can set it. A project's `.nexql/config.toml` (or `.nexql-mcp.toml`) can only tighten policy: `unmask_columns`, `personal_data_heuristics` and `sensitive_name_heuristics` there are ignored with a warning. The `save_profile` tool keeps an existing list but does not take one from the model.
- `nexql-mcp doctor` lists the unmasked columns on their own line, and any entry that has no effect.

Values of masked columns also stay out of the places PostgreSQL copies them to:

- `table_stats` hides the most common values of masked columns, and of indexes. A view or materialized view column counts as masked when it comes from one.
- `pg_stats`, `pg_statistic` and the other statistics tables have their value columns masked, whatever table they describe, as do the SQL text in `pg_stat_activity` and `pg_stat_statements` and stored password columns.
- `list_running_queries`, `find_blocking_locks`, `slow_queries` and the health tools show queries with `?` in place of each string and number.
- An error raised while a statement runs keeps its message, SQLSTATE, table, column and constraint, but values it quotes are replaced by `…` unless the caller sent them, and its detail and hint are left out. The text of `RAISE` in a function is hidden. Errors about the statement itself (a misspelled column, bad syntax) are complete.
- Rows of `FETCH`, `EXECUTE` and `CALL` are not returned.

`show_diagnostic_values = true` on the profile turns this off, for debugging. Like `unmask_columns`, only the user's own `config.toml` can set it.

## Your own tools

A `[[tools]]` query comes from the user's own config; a project's config and the model cannot add or change one. Its values are checked against the declared type and bound as parameters. The query itself passes the same guards as `run_select`, on every call. With `--tools custom` no other tool can be called, and resources, prompts and completions are off.

The author still decides what a query gives away: a `text` value used in `LIKE $1` lets the caller pass `%`.

## Audit log

`audit_log = "audit.jsonl"` at the top of the user's `config.toml` keeps a local file with one JSON object per tool call an agent makes, refused ones included: time, tool, profile, database, verdict (`ok`, `refused`, `error`, `cancelled`), error code, how it was approved, row count, duration and the SQL. It is off by default.

- Strings and numbers in the SQL are replaced by `?`. Parameters, results and error texts are not recorded. Table, column and alias names are.
- The file is created with mode `0600` and is not sent anywhere. Anyone who can write as your user can change it, so it is a record for you, not proof against an attacker on the machine.
- If a line cannot be written (a full disk), the server says so once on stderr and goes on. `nexql-mcp doctor` shows the path and whether it can be written.
- `nexql-mcp query` and other commands a person runs are not recorded.
