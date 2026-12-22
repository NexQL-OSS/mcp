#!/usr/bin/env bash
# Every SQL check shares one tree walk (crates/nexql-policy/src/walk.rs) and
# one parse function (parse.rs), so they all agree on what a statement holds.
# This fails when other code calls the pg_query helpers directly.
set -euo pipefail

cd "$(dirname "$0")/.."

pattern='\.nodes\(\)|\.(select|dml|ddl)_tables\(|\.statement_types\(|\.(ddl_|call_)?functions\(\)|\.tables\(\)|pg_query::parse\(|use pg_query::(\{[^}]*)?\bparse\b'
if found="$(grep -rnE "$pattern" crates --include='*.rs' \
  --exclude=walk.rs --exclude=parse.rs --exclude-dir=tests)"; then
  echo "Use nexql_policy (walk.rs / parse_statement) instead of:" >&2
  echo "$found" >&2
  exit 1
fi
echo "SQL checks use the shared tree walk."
