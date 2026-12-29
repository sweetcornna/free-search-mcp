# Install and Wire Into Clients

`free-search-mcp` is a single Rust executable. Every install route runs the
same three tools (`search`, `exec`, and `ask`) under server key **`"search"`**.

## Platforms

| Operating system | Architecture | Standalone | Python wheel | Claude Desktop |
|---|---|---|---|---|
| macOS | Apple Silicon, Intel x86_64 | `.tar.gz` | macOS | `.mcpb` |
| Linux | x86_64, aarch64 | `.tar.gz` | manylinux 2.28 | `.mcpb` |
| Windows | x86_64 | `.zip` | win_amd64 | `.mcpb` |

Native Windows support starts with the CI builds on `main`. The release
workflow produces all three formats for the next release. Version 1.0.1
ships only macOS and Linux builds. Until a Windows wheel is published
and the plugin pin advances, register the native executable directly.

### Windows x86_64

1. Sign in to GitHub and open a successful
   [main CI run](https://github.com/sweetcornna/free-search-mcp/actions/workflows/ci.yml?query=branch%3Amain).
   Under **Artifacts**, download `free-search-mcp-windows-x86_64`. This is a
   development build. For a release build, download the versioned
   `*-windows-x86_64.zip` and `SHA256SUMS` from the same release and compare the
   ZIP's `Get-FileHash -Algorithm SHA256` output to its entry before extracting.
2. In PowerShell, extract the ZIP to a directory of your choice. For the CI
   artifact in Downloads, use:

   ```powershell
   $app = Join-Path $env:LOCALAPPDATA 'FreeSearch'
   Expand-Archive "$env:USERPROFILE\Downloads\free-search-mcp-windows-x86_64.zip" $app
   $exe = Join-Path $app 'free-search-mcp.exe'
   & $exe --version
   & $exe config --json
   ```

3. In your MCP client, set the command to the full path printed by
   `$exe`, with arguments `--transport stdio`. For Codex, run:

   ```powershell
   codex mcp add search -- $exe --transport stdio
   ```

The executable needs no WSL, Python, Docker or Rust installation.
Configuration and cache default to `%USERPROFILE%\.config\search-mcp` and
`%USERPROFILE%\.cache\search-mcp`. Use `SEARCH_MCP_CONFIG_DIR` and
`SEARCH_MCP_CACHE_DIR` to relocate them. To read local documents, set
`SEARCH_MCP_DOCUMENT_ROOT` and pass paths relative to that directory.
PDF workers on Windows have time and output limits but no resident memory
monitor. Windows ARM64 builds are not included.

## 1. Tri-Client Plugins (Recommended)

The plugin pins the server version to `1.0.1` and bundles the `search` MCP
server, both on-demand skills (`verified-research` and `scholar-research`),
the `quick-search` agent, and Antigravity standing rules.

### Claude Code

Inside a session:

```text
/plugin marketplace add sweetcornna/free-search-mcp
/plugin install free-search@free-search-mcp
```

From the shell:

```bash
claude plugin marketplace add sweetcornna/free-search-mcp
claude plugin install free-search@free-search-mcp -s user
```

### Codex

```bash
codex plugin marketplace add sweetcornna/free-search-mcp
codex plugin add free-search@free-search-mcp
```

If `~/.codex/config.toml` has an older `[mcp_servers.search]` entry, it
silently shadows the plugin's server — run `codex mcp remove search` first.
See [CODEX_SEARCH.md](CODEX_SEARCH.md) for setting `tool_timeout_sec = 150`
and copying `plugins/free-search/codex/agents/quick_search.toml` into
`~/.codex/agents/`.

### Antigravity (`agy`)

```bash
agy plugin install https://github.com/sweetcornna/free-search-mcp/tree/main/plugins/free-search
# or from a local clone:
agy plugin install ./plugins/free-search
```

Antigravity ingests `plugin.json`, `mcp_config.json`, `rules/AGENTS.md`,
`skills/{verified-research,scholar-research}/SKILL.md`, and
`agents/quick-search.md`. See [ANTIGRAVITY_SEARCH.md](ANTIGRAVITY_SEARCH.md).

### Hermes Agent (Agent Plugins v1)

```bash
hermes plugins install sweetcornna/free-search-mcp/plugins/free-search --enable
```

---

## 2. Claude Desktop: One-Click Binary Bundle (`.mcpb`)

Each [GitHub Release](https://github.com/sweetcornna/free-search-mcp/releases)
attaches platform-specific `.mcpb` bundles (`free-search-mcp-1.0.1-<platform>.mcpb`)
using `"type": "binary"`. Double-click the bundle or install it via **Settings
→ Extensions**. It embeds the native `free-search-mcp` binary directly (no
Python or `uv` needed) and shows three optional settings: proxy, region, and
cache directory. Empty or unfilled placeholders are stripped automatically by
the binary.

---

## 3. MCP Registry

`free-search-mcp` is published to the official MCP Registry as
`io.github.sweetcornna/free-search-mcp`, resolving to the `maturin` binary
wheel on PyPI run via `uvx free-search-mcp` over stdio.

---

## 4. Standalone Binary, `uvx`, Source Checkout & Docker

### Prebuilt wheel via `uvx` (zero build)

`pyproject.toml` packages the Rust binary with `maturin` (`bindings = "bin"`),
so `uvx` downloads and executes the native binary directly:

```bash
claude mcp add search -s user -- uvx free-search-mcp   # Claude Code
codex mcp add search -- uvx free-search-mcp            # Codex
agy mcp add search uvx free-search-mcp                 # Antigravity
uvx free-search-mcp --help                             # Run directly
```

### Build & install `~/.local/bin/free-search-mcp` (+ `search-mcp` alias)

From a source checkout (requires Rust 1.98 per `rust-toolchain.toml`):

```bash
git clone https://github.com/sweetcornna/free-search-mcp.git
cd free-search-mcp
./scripts/install.sh --client none
```

Or one-line remote install:

```bash
curl -LsSf https://raw.githubusercontent.com/sweetcornna/free-search-mcp/main/scripts/install.sh \
  | bash -s -- --client claude-code
```

Supported `--client` flags: `none` (default), `claude-code`, `claude-desktop`,
`codex`, `antigravity`, `generic`, `add-mcp`, `both`, `all`.

`scripts/install.sh` installs `~/.local/bin/free-search-mcp` via atomic rename
(safely replacing any older `uv` symlink instead of overwriting through it) and
creates `~/.local/bin/search-mcp -> free-search-mcp`.

### Distroless Docker (~25 MB)

```bash
docker compose build
docker compose run --rm search-mcp        # attaches stdio for MCP
```

Or directly:

```bash
docker build -t free-search-mcp .
docker run -i --rm free-search-mcp
```

### Streamable HTTP transport

```bash
free-search-mcp --transport streamable-http --host 127.0.0.1 --port 8000
# Serves http://127.0.0.1:8000/mcp and POST/GET http://127.0.0.1:8000/v1/ask
```

> **Security**: Streamable HTTP binds `127.0.0.1` by default, rejects unknown
> `Origin`/`Host` headers (DNS-rebinding guard), and never adds wildcard hosts
> (`0.0.0.0`) to `allowed_hosts`. If you expose it beyond loopback, set
> `SEARCH_MCP_HTTP_TOKEN` (Bearer auth) and `SEARCH_MCP_HTTP_ALLOWED_ORIGINS`
> or place an authenticating reverse proxy in front.

---

## 5. Manual Client Configurations (Server Key `"search"`)

### Claude Code (working inside a source checkout)

This repo ships a project-level `.mcp.json` using
`cargo run --quiet --locked -p fsm-server --bin free-search-mcp`, so running
`claude` inside the checkout tests your local working tree while coexisting
cleanly with the installed plugin (`plugin:free-search:search`).

### Codex (`~/.codex/config.toml`)

```toml
[mcp_servers.search]
command = "/Users/<user>/.local/bin/free-search-mcp"
args = []
tool_timeout_sec = 150
```

### Antigravity (`~/.gemini/config/mcp_config.json`)

```json
{
  "mcpServers": {
    "search": {
      "command": "/Users/<user>/.local/bin/free-search-mcp",
      "args": []
    }
  }
}
```

### Claude Desktop, Cursor, Cline, Continue & Zed

```json
{
  "mcpServers": {
    "search": {
      "command": "uvx",
      "args": ["free-search-mcp"]
    }
  }
}
```

*(Or replace `"command"` with `"/Users/<user>/.local/bin/free-search-mcp"` and
`"args": []` for a locally built binary.)*

---

## 6. Post-Install Checks & Notes

- **Verify**: Run `free-search-mcp doctor` (checks network, Clash/Fake-IP TUN
  detection, SQLite cache) and `free-search-mcp sources` (lists all registered
  sources).
- **Retraction Watch initial sync (~70 MB)**: On the first scholarly call, the
  server lazily downloads Crossref's ~70 MB Retraction Watch CSV (CC0 1.0),
  indexes it into `~/.cache/search-mcp/search-mcp.sqlite` (~8–12 MB), deletes
  the CSV, and refreshes via `ETag` every 7 days. Disable with
  `SEARCH_MCP_OFFLINE_SYNC=false`.
- **Coexistence with v0.18.x**: 1.0 writes to
  `~/.cache/search-mcp/search-mcp.sqlite` and leaves legacy `cache.sqlite`
  untouched.
- **No Chromium needed in 1.0**: Browser rendering is deferred to P1; all 1.0
  engines and fetchers use the native Rust HTTP + TLS impersonation stack.
