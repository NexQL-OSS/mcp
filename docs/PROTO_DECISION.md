# Protocol code: our own, not `rmcp`

**Decision:** `nexql-proto` stays hand-written. Checked again for 0.9.0 against `rmcp` 3.17.0, with a throwaway build that served `run_select`, the prompts and one approval over stdio, HTTP and a Unix socket.

`rmcp` had to meet all six criteria. It met four.

| Criterion | Result |
|---|---|
| Serves 2026-07-28 and 2024-11-05, 2025-03-26 and 2025-06-18 from one process | **No.** HTTP works. On stdio the first request fixes the era: after one 2026-07-28 call, `initialize` is answered but every later call without `_meta` fails. Older clients would also see changes: calls before `initialize` are refused, `completions/complete` is unknown, and HTTP replies become event streams |
| Signed approvals without a fork | Yes. `RequestStateCodec` signs, binds and expires a state. Using it only once stays our job |
| Runs over a socket, one handler per client | Yes |
| `nexql-tools` keeps no protocol dependency | Yes |
| Our `Host` and `Origin` rules, unchanged | Yes, as a layer in front, with its own checks off |
| Rust 1.88, allowed licences, binary grows by less than 10% | **No.** The release binary went from 14.5 MB to 18.0 MB, 24% more |

Look again when `rmcp` can serve both eras on one stdio stream. Do not mix the two.

## Why it was hand-written at first

- The VS Code extension's stdio host already exercised initialize, tools, errors and version negotiation through the same protocol surface.
- `nexql-tools` must not depend on a transport. A thin loop in `nexql-proto`, wired up in the binary, keeps that boundary.
