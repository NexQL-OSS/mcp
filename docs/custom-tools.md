# Your own queries as tools

Offer an assistant a fixed list of queries. You write the SQL, the assistant only fills in the values.

Add them to your own config (`~/.config/nexql/config.toml`, see [install.md](install.md)):

```toml
[[tools]]
name = "orders_of_customer"
description = "Latest orders of one customer."
sql = "SELECT id, total, created_at FROM shop.orders WHERE customer_id = $1 AND created_at >= $2 ORDER BY created_at DESC"
params = [
  { name = "customer_id", type = "integer", description = "Customer number" },
  { name = "since", type = "date" },
]
```

Restart the server. `nexql-mcp doctor` says for each tool whether it works, and what is wrong with one that does not. A tool with a mistake is left out; the others still work.

| Key | Meaning |
|---|---|
| `name` | Lower-case letters, digits and `_`, at most 48 characters. It cannot be the name of one of the server's own tools |
| `description` | Tells the assistant when to use it |
| `sql` | One read-only statement. `$1` is the first of `params`, `$2` the second |
| `connection` | Optional. The profile it always runs on. Without it, the current connection |
| `params` | Optional. Each has a `name`, a `type`, and if you like a `description` and `required = false`. A value left out is `NULL` |

Types: `text`, `integer`, `number`, `boolean`, `date` (`2026-01-31`), `timestamp` (with its zone, `2026-01-31T09:30:00Z`), `uuid`. If PostgreSQL cannot tell the type of a value, write it in the SQL: `$1::date IS NULL OR day >= $1`.

## Only these tools

```bash
nexql-mcp --profile shop --tools custom
```

Other tools are neither listed nor callable, and the schema index, prompts and completions are off. The server does not start if the config has no usable tool.

## What is checked

- Values are checked against their type and always sent to PostgreSQL apart from the SQL, never put into its text.
- Every rule of `run_select` applies: a read-only transaction, `deny_tables`, masked columns, functions that change something, `max_rows` and the statement timeout. This is also so on a `write` or `admin` profile.
- A project's `.nexql/config.toml` cannot define tools.
