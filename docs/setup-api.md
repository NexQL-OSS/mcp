# Setup HTTP API

`nexql-mcp setup` serves the setup page and a small JSON API on `127.0.0.1`. This page documents the three endpoints an agent needs to wire nexql-mcp into MCP clients without the page: list what is wired today, preview the config changes, then apply them.

For most agents `nexql-mcp init <client> --apply` is simpler (no server, no token). Use this API when you want the diff first, or want to wire several clients at once.

The shapes below come from `crates/nexql-mcp/src/setup/dto.rs`, `wire.rs` and `entries.rs`. A test (`setup_api_doc_examples_parse`) parses the request examples on this page into those types, so a renamed field fails CI.

## Starting the server and authenticating

```bash
nexql-mcp setup --no-open
# nexql-mcp setup UI listening on http://127.0.0.1:PORT/?token=TOKEN
# Authorization: Bearer TOKEN
```

Both lines go to stderr. Send the token on every request, as `Authorization: Bearer TOKEN` or `X-Setup-Token: TOKEN`. A missing or wrong token gets `401`. The server shuts down after a period with no requests, or on `POST /api/v1/shutdown`.

Errors from the API are `{"error": "message"}`. A body that does not match the request shape is rejected by the framework with `422` and a plain-text reason, before the handler runs.

Profiles must already exist (`nexql-mcp profile add …`, the setup page, or `GET /api/v1/profiles` to list them). These endpoints never take a password.

## `GET /api/v1/clients/entries`

Read-only. For each client nexql-mcp can merge into, shows whether its config file exists and the `nexql-mcp` entry in it, if any.

Response: an array of

| Field | Type | Meaning |
|---|---|---|
| `key` | string | Client key, as used by `init` and `client_keys` (`claude-desktop`, `cursor`, …). |
| `display_name` | string | Human name. |
| `config_path` | string or null | The file nexql-mcp would write. `null` when the client has no path on this OS. |
| `exists` | bool | Whether that file exists. |
| `entry` | object or null | The `nexql-mcp` server entry found in the file, as JSON (TOML files are converted). |
| `profiles` | string[] | Profiles named by `--profile` in that entry's args. |
| `error` | string or null | Set when the file exists but could not be read or parsed. |

```bash
curl -s -H "Authorization: Bearer $TOKEN" http://127.0.0.1:$PORT/api/v1/clients/entries
```

```json
[
  {
    "key": "claude-desktop",
    "display_name": "Claude Desktop",
    "config_path": "/home/me/.config/Claude/claude_desktop_config.json",
    "exists": true,
    "entry": { "command": "/usr/local/bin/nexql-mcp", "args": ["--profile", "shop"] },
    "profiles": ["shop"],
    "error": null
  }
]
```

`GET /api/v1/clients` lists the same clients without reading the files, plus the copy-only ones (`mergeable` and `copy_only` arrays).

## `POST /api/v1/clients/preview`

Computes, without writing anything, the merged config file for each mergeable client and a paste-in snippet for each copy-only client.

Request body (all four fields are required; use `[]` for an empty list):

| Field | Type | Meaning |
|---|---|---|
| `client_keys` | string[] | Mergeable clients to compute a file diff for (keys from `entries` / `GET /api/v1/clients` `mergeable`). |
| `copy_only_keys` | string[] | Clients that only get a snippet (`continue`, `goose`, `opencode`, `jetbrains`, `openai-agents`). |
| `profile_names` | string[] | Saved profiles to pin the entry to (`--profile` each). Empty is the default and means not pinned: the app loads every saved profile, `default_profile` first, and the assistant can switch between them. Pin only when an app should see exactly those profiles. With nothing saved, an empty list is a `400`. |
| `launch` | object | How the client starts nexql-mcp: `{"mode": "path" \| "npx" \| "npx_latest", "npx_version": string or null}`. `path` runs `nexql-mcp` (Claude Desktop, Codex and LM Studio get an absolute path); `npx` pins `npx_version`; `npx_latest` runs `npx -y nexql-mcp@latest`. |

<!-- example: preview-request -->
```json
{
  "client_keys": ["claude-desktop", "cursor"],
  "copy_only_keys": [],
  "profile_names": ["shop"],
  "launch": { "mode": "npx_latest", "npx_version": null }
}
```

```bash
curl -s -X POST http://127.0.0.1:$PORT/api/v1/clients/preview \
  -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"client_keys":["claude-desktop"],"copy_only_keys":[],"profile_names":["shop"],"launch":{"mode":"npx_latest","npx_version":null}}' \
  > preview.json
```

Response:

| Field | Type | Meaning |
|---|---|---|
| `diffs` | array | One per `client_keys` entry: `client_key`, `display_name`, `config_path`, `unified_diff` (what would change), `new_content` (the whole file after the merge), `valid` (false when the existing file could not be merged), `error`. |
| `snippets` | array | One per `copy_only_keys` entry: `client_key`, `display_name`, `content` (text to paste), `error`. |

## `POST /api/v1/clients/apply`

Writes the files from a preview. Each written file gets a timestamped backup next to it.

Request body:

| Field | Type | Meaning |
|---|---|---|
| `preview` | object | The response from `preview`, unchanged. Diffs the server did not issue are skipped. |
| `apply_keys` | string[] | Which of `preview.diffs` to write, by `client_key`. Others are reported as skipped. |

<!-- example: apply-request -->
```json
{
  "preview": {
    "diffs": [
      {
        "client_key": "claude-desktop",
        "display_name": "Claude Desktop",
        "config_path": "/home/me/.config/Claude/claude_desktop_config.json",
        "unified_diff": "--- a\n+++ b\n",
        "new_content": "{\n  \"mcpServers\": {}\n}\n",
        "valid": true,
        "error": null
      }
    ],
    "snippets": []
  },
  "apply_keys": ["claude-desktop"]
}
```

```bash
jq '{preview: ., apply_keys: ["claude-desktop"]}' preview.json |
  curl -s -X POST http://127.0.0.1:$PORT/api/v1/clients/apply \
    -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' -d @-
```

Response: `{"results": [...]}`, one per diff in the preview:

| Field | Type | Meaning |
|---|---|---|
| `client_key`, `display_name` | string | As in the preview. |
| `config_path` | string or null | File written (or that would have been). |
| `backup` | string or null | Backup of the previous file, when one existed. |
| `applied` | bool | The file was written. |
| `skipped` | bool | Not in `apply_keys`, or the diff was not `valid`. |
| `error` | string or null | Why a write failed, or why the diff was invalid. |

Apply writes only diffs that this server returned from `preview`. A diff is skipped, with an `error` that says to preview again, when its `client_key` was never previewed, its `config_path` or `new_content` differs from what the server computed, or the config file changed on disk after the preview. Send the preview back unchanged. A diff that was applied must be previewed again before it can be applied a second time.
