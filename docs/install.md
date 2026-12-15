# Install nexql-mcp: every method

The [README](../README.md#install) shows the two main ways: the Claude Desktop bundle, and `npx` for everything else. This page lists the rest. All of them ship the same binary as the npm package.

| Method | Status | When to use it |
|---|---|---|
| Claude Desktop bundle (`.mcpb`) | available | Claude Desktop, no terminal |
| `npx -y nexql-mcp@latest` | available | every other client, and AI agents |
| `npm install -g nexql-mcp` | available | you want `nexql-mcp` permanently on `PATH` |
| Quick install script | available | no Node.js, Linux, macOS or Windows |
| `cargo install nexql-mcp` | available | build from source |
| Manual download | available | air-gapped machines |
| Docker (GHCR) | available | CI images, glibc older than 2.35 |
| MCP Registry | available | discovery only |
| uv / PyPI | **not published yet** | wheels have not been released |
| Homebrew | **not published yet** | no tap exists; each release only renders the formula |

`npm install -g nexql-mcp` also works if you'd rather have a permanent `nexql-mcp` on `PATH` than repeat
`npx -y nexql-mcp@latest` — same shim, same [`@nexql/mcp-<os>-<arch>`](../npm/bin/nexql-mcp.js) prebuilt
binaries, no Rust toolchain needed either way.

**Linux system requirements:** prebuilt GNU/Linux binaries target **glibc 2.35+** (Ubuntu 22.04, Debian 12, RHEL 9, and newer). If npx/npm fails with `GLIBC_2.39 not found`, use one of the other methods below (`cargo install` builds from source; Docker sidesteps glibc entirely). Musl/static Linux builds are not published yet.

Reach for one of these only if npx isn't an option — an offline/air-gapped environment, a CI image that
wants a pinned binary baked in, no Node.js available, or you simply prefer a permanent install. All ship
the same binary as the npm package.

<details>
<summary><strong>Quick install script (Linux / macOS / Windows)</strong> — installs a permanent binary, no Node.js required</summary>

**Linux & macOS** — downloads the latest release, installs to `/usr/local/bin` (or `~/.local/bin` if sudo is unavailable), then prints setup steps:

```bash
curl -fsSL https://raw.githubusercontent.com/NexQL-OSS/mcp/main/scripts/install.sh | bash
```

Pin a version:

```bash
curl -fsSL https://raw.githubusercontent.com/NexQL-OSS/mcp/main/scripts/install.sh | NEXQL_MCP_VERSION=v0.2.2 bash
```

**Windows** (PowerShell) — installs to `%LOCALAPPDATA%\Programs\nexql-mcp` and adds it to your user `PATH`:

```powershell
irm https://raw.githubusercontent.com/NexQL-OSS/mcp/main/scripts/install.ps1 | iex
```

Pin a version:

```powershell
$env:NEXQL_MCP_VERSION = "v0.2.2"; irm https://raw.githubusercontent.com/NexQL-OSS/mcp/main/scripts/install.ps1 | iex
```

Or download and run the scripts locally: [`scripts/install.sh`](../scripts/install.sh) · [`scripts/install.ps1`](../scripts/install.ps1). Once installed, drop the `npx -y nexql-mcp@latest` prefix and call `nexql-mcp` directly for every command above.

</details>

<details>
<summary><strong>uv (PyPI)</strong> — not available yet</summary>

[uv](https://docs.astral.sh/uv/) installs CLI tools from PyPI into isolated environments — same prebuilt binary, no Rust toolchain.

Install uv itself (if needed):

```bash
curl -LsSf https://astral.sh/uv/install.sh | sh   # macOS / Linux
```

```powershell
irm https://astral.sh/uv/install.ps1 | iex        # Windows
```

Install nexql-mcp:

```bash
uv tool install nexql-mcp
uv tool update-shell    # once, if uv warns the tool bin dir is not on PATH
```

One-off without installing (uv's equivalent of `npx -y`):

```bash
uvx nexql-mcp postgres://dev@localhost:5432/appdb doctor
```

Pin a version:

```bash
uv tool install 'nexql-mcp==0.2.2'
```

Upgrade later:

```bash
uv tool upgrade nexql-mcp
```

> **PyPI status:** wheels are not published yet. Until the first PyPI release lands, use npx or the quick install script above. Maintainer steps: [docs/publish-pypi-uv.md](publish-pypi-uv.md).

</details>

<details>
<summary><strong>cargo (crates.io)</strong> — builds from source</summary>

```bash
cargo install nexql-mcp
```

Needs clang/libclang first (`pg_query`'s bindgen requires it):

```bash
sudo apt install clang libclang-dev   # Debian/Ubuntu
sudo pacman -S clang                  # Arch
```

</details>

<details>
<summary><strong>Manual download</strong> — grab a release archive by hand</summary>

From the [Releases page](https://github.com/NexQL-OSS/mcp/releases/latest):

| Platform | Archive |
|----------|---------|
| Linux x64 | `nexql-mcp-<tag>-x86_64-unknown-linux-gnu.tar.gz` |
| Linux arm64 | `nexql-mcp-<tag>-aarch64-unknown-linux-gnu.tar.gz` |
| macOS Intel | `nexql-mcp-<tag>-x86_64-apple-darwin.tar.gz` |
| macOS Apple Silicon | `nexql-mcp-<tag>-aarch64-apple-darwin.tar.gz` |
| Windows x64 | `nexql-mcp-<tag>-x86_64-pc-windows-msvc.tar.gz` |

Extract and put `nexql-mcp` (or `nexql-mcp.exe`) on your `PATH`.

</details>

<details>
<summary><strong>Docker</strong></summary>

Prebuilt, published on every release to [GHCR](https://github.com/NexQL-OSS/mcp/pkgs/container/mcp):

```bash
docker run --rm -i ghcr.io/nexql-oss/mcp:vX.Y.Z postgres://dev@host.docker.internal:5432/appdb
# or: ghcr.io/nexql-oss/mcp:latest  (X.Y.Z is a release number from the Releases page)
```

Or build locally from the distroless `Dockerfile`:

```bash
docker build -t nexql-mcp:X.Y.Z .
docker run --rm -i nexql-mcp:X.Y.Z postgres://dev@host.docker.internal:5432/appdb
```

</details>

<details>
<summary><strong>Claude Desktop (MCPB one-click bundle)</strong></summary>

Each release attaches a platform `.mcpb` bundle (`nexql-mcp-<vendor>.mcpb`).
[nexql.astrx.dev/mcp/install](https://nexql.astrx.dev/mcp/install) picks the right one for your OS; they
are also on the [Releases page](https://github.com/NexQL-OSS/mcp/releases/latest). Double-click to install
into Claude Desktop. The install form maps to `DATABASE_URL`, `NEXQL_MCP_ALLOW_WRITES` and
`NEXQL_MCP_SCHEMAS`. Built from [`mcpb/manifest.json`](../mcpb/manifest.json) via
[`scripts/package-mcpb.sh`](../scripts/package-mcpb.sh).

</details>

<details>
<summary><strong>Homebrew</strong> — not available yet</summary>

No published tap yet — each release renders a formula (`Formula/nexql-mcp.rb`, via
[`scripts/render-homebrew-formula.sh`](../scripts/render-homebrew-formula.sh)) and attaches it as a release
asset for a future `homebrew-tap` repo to pick up. Until that tap exists, use npx or the quick install script above.

</details>

<details>
<summary><strong>MCP Registry</strong></summary>

Listed in the [official MCP Registry](https://registry.modelcontextprotocol.io) as
`io.github.NexQL-OSS/nexql-mcp` ([`server.json`](../server.json)), published automatically after each
release via GitHub OIDC (no stored credentials) — see
[`.github/workflows/publish-mcp-registry.yml`](../.github/workflows/publish-mcp-registry.yml).

The registry verifies ownership through the `mcp-name` line in the root [README](../README.md), which therefore keeps it.

</details>

<details>
<summary><strong>From source</strong></summary>

```bash
export LIBCLANG_PATH="${LIBCLANG_PATH:-/usr/lib}"   # or your llvm lib dir
cargo build --release -p nexql-mcp
./target/release/nexql-mcp postgres://dev@localhost:5432/appdb
```

</details>
