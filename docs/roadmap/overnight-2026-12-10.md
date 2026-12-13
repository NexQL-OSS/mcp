# Overnight 2026-12-10: results

PR: https://github.com/NexQL-OSS/mcp/pull/25 (branch `feat/overnight-2026-12-10`).

| Item | Status |
|---|---|
| 1. `ensure_readonly_sql` / `ensure_write_sql` | done |
| 2. Per-session HTTP state + LRU/TTL session store | done |
| 3. Per-column `unmask_columns` | done (no new `PolicyFilter` field; see question 1) |
| 4. Connection error context; wizard leaks | done (the review-step lines were already gone; hardened the equivalents) |
| 5. SECURITY.md threat model, `docs/setup-api.md` | done |
| Stretch: `run_select` csv/markdown tests | done; found and fixed 3 bugs |

Final gate: `cargo fmt --all -- --check` clean, `cargo clippy --workspace --all-targets -- -D warnings` clean, `cargo test --workspace` with `NEXQL_REQUIRE_LIVE_PG=1` 544 passed / 0 failed / 0 ignored. `cargo check --workspace --features embeddings` clean. Public API of `nexql-policy`, `nexql-conn`, `nexql-index`: no removed or changed `pub` lines (additions only). `nexql-index` and `tests/golden` untouched.

CI on the PR: `check` passes on Linux, macOS and Windows, along with `msrv`, `integration-smoke`, `perf`, `linux-portability` and `version-check`. Two fixes were needed after the first push: clippy 1.100 (newer than the local toolchain) flagged `needless_bool` in pre-existing code in `filter.rs`, and the setup-api doc test assumed LF line endings on Windows. `audit` and `deny` fail on RustSec advisories (zip, chrono unmaintained, serde-related, …) in existing dependencies, exactly as on `main` (`2b142d6`); this PR adds no dependencies, so they are not addressed here.

## Open questions for Richie

1. **`PolicyFilter` and `ProfileConfig` fields.** I kept `PolicyFilter` unchanged and passed `unmask_columns` beside it through new functions, because any new field breaks an exhaustive struct literal in Desktop. `ProfileConfig` did get `unmask_columns` (serde default), which the constraints allowed, but it breaks an exhaustive `ProfileConfig { … }` literal the same way (one in `setup/dto.rs` here). Does Desktop build either struct without `..Default::default()`? If so, `ProfileConfig` needs the same treatment, and both should get `#[non_exhaustive]` or constructors in the next breaking release.
2. **`POST /api/v1/clients/apply` writes whatever path and content the request sends** (`preview.diffs[].config_path` / `new_content`), not just the files `preview` computed. The setup token and loopback bind are the only gate. Should apply recompute the preview server-side, or check the path against the known client config paths?
3. **Should the model be able to set `unmask_columns`?** Today `save_profile` keeps an existing list but does not accept one from the model, and there is no wizard UI for it. That seemed right for a loosening setting, but it means users edit `config.toml` by hand.
4. Over HTTP, connections added mid-chat (`add_database`, `save_profile`) go into the shared registry, so every session can see and switch to them. Fine for single-user loopback; for multi-user remote use you may want them per session.
5. The default `run_select` JSON/columnar output lists columns alphabetically (serde_json `Map`), not in query order. csv/markdown are fixed. Change the default too? Some tests pin the current shape.

### Answers (2026-12-13)

1. Desktop builds `ProfileConfig` only with `..Default::default()` (`nexql-spike`) and never builds `PolicyFilter` literally, so neither breaks it. `#[non_exhaustive]` would forbid that literal syntax too, so it waits for a breaking release with constructors.
2. Fixed: apply writes only diffs the server issued from `preview`, and refuses a diff whose file changed since.
3. No. The model still cannot set `unmask_columns`; the setup page now has a field for it.
4. Kept for single-user loopback. Per-session connection registries are needed before multi-user remote HTTP.
5. Fixed: JSON output keeps query column order.

Also in the same batch: write tools ask for approval instead of refusing (see CHANGELOG).

---

## Running notes

Branch `feat/overnight-2026-12-10` from `origin/main` at `2b142d6`.

## Environment

- Baseline on `main` was green once two machine issues were fixed (neither is a repo problem):
  - `libdbus-sys` needs `libdbus-1-dev` + `pkg-config` (CI installs it; this container did not have it).
  - The container runs as root and `initdb` refuses root. Live-PG tests ran through a local shim that runs `initdb`/`postgres` as the `postgres` user via `setpriv`. Tests ran with `NEXQL_REQUIRE_LIVE_PG=1`.
- `cargo public-api` not installed; the API snapshot is `git grep -n '^\s*pub '` over the three Desktop crates.

## Item 1: ensure_readonly_sql / ensure_write_sql: done

- Added `ensure_readonly_sql` and `ensure_write_sql` in `nexql-policy::sql`, re-exported from `lib.rs`. Old functions untouched apart from doc comments.
- Corpus: `DELETE FROM t` and `DROP TABLE t` were already there; added `EXPLAIN ANALYZE INSERT INTO t VALUES (1)`.
- Tests: `ensure_readonly_sql_matches_corpus`, `ensure_write_sql_matches_write_corpus` (same files as the existing corpus tests) and `desktop_review_cases_are_errors`.

## Item 2: per-session HTTP state + bounded store: done

- Confirmed the sharing first with `http::tests::sessions_have_independent_tool_state` against the old single-handler path (session B saw A's switch). Root cause: `build_mcp_handler` made one `ToolSession` + one `McpHandler` and `HttpServer` used it for every `Mcp-Session-Id`. Client capabilities (elicitation) were shared the same way.
- Design (no change to `nexql-conn`/`nexql-policy`/`nexql-index`):
  - `ToolSession` now keeps connection registry, pools and stale-index marks behind `Arc`s. New `ToolSession::new_client_session()` copies the active context and policy and shares the rest. Elicitation backend is per client; password page is inherited.
  - `ToolRouter::for_session(session)` clones the router config onto another session (`add_database` setups stay process-wide).
  - `nexql-proto`: `HttpServer::with_session_factory` (async factory → one `McpHandler` per `initialize`), `with_max_sessions`, `with_session_ttl`. Without a factory, sessions share the one handler (old library behaviour kept for embedders).
  - Binary: `HandlerTemplate::assemble` builds a handler for a session; stdio uses it once, HTTP via `http_session_factory`.
- Flags: `--http-max-sessions` / `NEXQL_MCP_HTTP_MAX_SESSIONS` (256), `--http-session-ttl-secs` / `NEXQL_MCP_HTTP_SESSION_TTL_SECS` (3600). `0` disables.
- Tests: proto (independent state, shared-without-factory, LRU eviction with refresh, cap 0, TTL 404 + re-initialize, DELETE of expired id) and a live-PG `session_switch::client_sessions_keep_independent_context`. Manual curl smoke against the real binary also passed.
- Things to know:
  - Connections added mid-chat (`add_database`, `save_profile`) go into the shared registry, so other HTTP sessions can see and switch to them. That seemed right (it is config, not per-chat state) but is a judgment call.
  - The update notice (`PendingNotice`) is still process-wide: only the first HTTP session to get a successful tool result sees it.
  - Elicitation over HTTP still can't work (no server→client stream); unchanged.
  - Docs touched: README status line, CHANGELOG, roadmap ticks, `docs/TEST_PARITY.md`, `phases.md`, and `site/src/pages/docs/configuration.md` (this repo's site docs page; not the separate website repo).

## Item 3: per-column unmask: done (one design deviation, see question)

- **Deviation:** the prompt asked for a new field on `PolicyFilter` "with a builder-style method rather than breaking literal construction". In Rust, any new field (pub or private) breaks exhaustive struct literals in other crates, and `PolicyFilter` is built that way in this repo (`filter_from_profile`, a test in `exec.rs`) and possibly in Desktop. So `PolicyFilter` is unchanged. The list travels beside it instead:
  - `nexql-policy`: `is_unmasked_column`, `column_should_redact_with_unmask`, `analyze_output_lineage_with_unmask` returning `UnmaskedLineage { lineage, unmasked_names }`. Old functions call the new ones with an empty list, and a test checks the results are identical.
  - `nexql-conn`: `ProfileConfig.unmask_columns` (`#[serde(default, skip_serializing_if = "Vec::is_empty")]`), inherited in `merge_from` like the other `Vec` fields. This *does* add a field to `ProfileConfig`, which the constraints allow for serde-default config fields, but it would break an exhaustive `ProfileConfig { .. }` literal in Desktop. (It already broke one in `setup/dto.rs`, fixed here.)
  - `nexql-tools`: `ConnectionPolicy.unmask_columns`, `ToolSession::unmask_for`, threaded into `run_select`'s redaction and the `sample_values` guard.
- Lineage: `DerivedCol` gains an `unmasked` flag, only ever set when the unmask list is non-empty. It is true for a plain column reference to an unmasked table column or an unmasked derived column. A derived column with the flag skips the personal-data name heuristic (secret names still apply). Exported top-level names with the flag are returned in `unmasked_names`.
- Tools layer: `run_select` drops personal-data-only hits (output-name heuristic and `RowDescription` metadata "soft" hits) for names in `unmasked_names`. `pii_columns` and secret-name hits ("hard") always stay.
- Project config: `unmask_columns`, `personal_data_heuristics` and `sensitive_name_heuristics` added to `PROJECT_FORBIDDEN_KEYS`, so they warn. They were already silently ignored because `ProjectConfigFile` has no such fields.
- `save_profile` (MCP tool) keeps an existing `unmask_columns` through `merge_from` but does **not** accept the list from the model. Letting the model loosen masking seemed wrong; see question.
- `doctor` prints `unmasked (unmask_columns): …` and `ignored …` for entries that `pii_columns` or a secret name overrides.
- Setup wizard DTO round-trips the list, so a wizard save does not drop it. There is no UI for it.
- Left stricter on purpose: write tools' `RETURNING` redaction (`write.rs`) and `orient` enum values still ignore unmask.
- Tests: policy unit tests (plain/alias/subquery/CTE/view visible; sibling, secret, configured PII, other table, ambiguous unqualified, expression masked; empty list identical to old), conn tests (project config warning, merge, round trip), doctor test, and a live-PG `run_select` test in `safety_regressions.rs`.

## Item 4: connection error context and wizard leaks: done

- Verified on `main` first with a throwaway probe: pool checkout errors were `pool error: Error occurred while creating a new object: error connecting to server` (refused) and `…: db error` (auth), with no target and no reason. `connect_once` kept the reason in its error but logged only the generic text.
- Fix: new additive `nexql_conn` helpers (`connection_target`, `postgres_error_reason`, `pool_error_reason`, `checkout_guarded_with_target`). `ToolSession` checkouts use the targeted variant, so the model sees `could not connect to user@host:port/db: <reason>`. `connect_once`'s log line now carries `target_db` and `reason` fields; its returned error is unchanged. Binary startup, index build and `doctor` wrap `connect_once` errors with the target. `checkout_guarded` is untouched.
- Tests: refused connection (conn + tool layer) and bad password (live PG; the test switches `pg_hba.conf` to scram via `COPY … TO hba_file` + `pg_reload_conf()`), checking error and captured log text for the target and reason and the absence of the test password. `tracing-subscriber` added as a dev-dependency of `nexql-conn` (already a workspace dependency, so nothing new in the graph).
- Wizard review step: the "Target shows the password" and "Auth: none" lines from the readiness doc no longer exist. The 0.6.0 wizard rewrite replaced that step, and saved profiles have URL passwords stripped (`prepare_profile_for_persist`, and the setup server loads with `load_path_migrated`). I hardened the two remaining equivalents: `ProfileListItem.host_or_url` strips a URL password and reports `password_source = "inline"` for one, and the page's `targetOf()` never echoes a raw URL. Test on the DTO.
- Keyring probe: confirmed it still left `__setup_availability_probe__`. It now deletes it after the check, even if the store failed. Test with injected store/delete.

## Item 5: docs and threat model: done

- `SECURITY.md`: new "Prompt injection and untrusted data" section (what the server does, what it does not, recommends `nexql-mcp profile readonly-role`), plus the `unmask_columns` rules from item 3.
- `docs/setup-api.md`: `GET /api/v1/clients/entries`, `POST /api/v1/clients/preview`, `POST /api/v1/clients/apply`, derived from `setup/dto.rs`, `wire.rs`, `entries.rs`, with a curl example each. Linked from the README agent callout. `setup::dto::tests::setup_api_doc_examples_parse` parses the two request examples on the page into `ClientsPreviewRequest` / `ClientsApplyRequest` and checks the client keys exist. Response examples are not checked against a live handler (building `SetupState` in a test was not cheap).
- `docs/tools/README.md` and `docs/REFERENCE.md`: nothing in them described what items 1–4 changed, so they are untouched.
- Noticed while documenting: `POST /api/v1/clients/apply` writes `preview.diffs[].new_content` to `preview.diffs[].config_path` exactly as the request sends them. Nothing checks that the path is one of the known client config paths or that the content came from `preview`. The token and loopback bind are the only gate, so anyone holding the token can write any file the user can. Not changed (API-shaping, security-relevant). See open questions.

## Stretch: run_select csv/markdown tests: done

- Picked this one. The `search_schema` regression option needs the `ecommerce_core` index, and the repo's only fixture (`nexql-index/tests/fixtures/seed_schema.sql`) has just `users` and `orders`, so the Batch 3 queries can't be reproduced.
- New live test file `crates/nexql-tools/tests/output_formats.rs` (pipes, `\n`, `\r\n`, quotes, commas, NULLs, paging and masking metadata) plus unit tests in `format.rs` / `export.rs`. They found real bugs, which are fixed:
  - csv/markdown replaced the whole payload, dropping `has_more`, `limit`, `total_count`, `piiRedactedColumns`, `piiNote`. Now carried over.
  - Columns came out alphabetical (serde_json `Map` is sorted) instead of in query order. csv/markdown now use the `RowDescription` order. **The default JSON/columnar output is still alphabetical.** I left it because existing tests pin that shape; it is worth deciding separately.
  - Markdown kept `\r`; CSV did not quote a cell containing `\r`.
- NULL and empty string both render as an empty markdown/CSV cell (the markdown payload's `rows` keeps `null`). Left as is.
