# nexql-proto

Model Context Protocol (MCP) JSON-RPC types, stdio and HTTP handlers, elicitation, and roots capabilities for `nexql-mcp`.

## Features

- **JSON-RPC 2.0**: Hand-written transport types for protocol versions `2024-11-05`, `2025-03-26` and `2025-06-18`, and `2026-07-28` through `McpHandler::with_modern`.
- **Transports**: Stdio transport (framing with JSON lines) and HTTP transport (bearer token authentication).
- **Outbound Requests**: Protocol elicitation (`elicitation/create`) for secure credential prompting and roots listing (`roots/list`).
