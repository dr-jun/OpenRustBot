<div align="center">

<img src="docs/assets/hero-banner.png" alt="OpenRustBot — 100% Pure Rust AI Agent OS" width="100%" />

<br />
<br />

# OpenRustBot

**The 100% Pure Rust AI Agent Operating System & Native GPU Desktop App.**  
**Zero Electron. Zero Node.js. Zero WebView. Zero JavaScript.**

[![Pure Rust](https://img.shields.io/badge/100%25%20Pure%20Rust-226k%20LOC%20%C2%B7%2013%20Crates-ea580c?style=for-the-badge&logo=rust&logoColor=white)](#architecture)
[![Zero Electron](https://img.shields.io/badge/Runtime-Zero%20Electron%20%C2%B7%20Zero%20Node.js-0f172a?style=for-the-badge)](#why-pure-rust)
[![GPU Native](https://img.shields.io/badge/Desktop%20UI-Metal%20%2F%20wgpu%20%C2%B7%20iced%200.14-2563eb?style=for-the-badge)](#live-demo)
[![Tests](https://img.shields.io/badge/Tests-614%20Passed%20%C2%B7%200.0%25%20Fallback-10b981?style=for-the-badge)](#verification--benchmarks)
[![License: MIT](https://img.shields.io/badge/License-MIT-64748b?style=for-the-badge)](LICENSE)

<br />

**English** · [한국어](README.ko.md)

[Live Demo](#-live-demo) · [Why Pure Rust](#-why-pure-rust) · [Architecture](#-architecture) · [Quick Start](#-quick-start) · [Verification](#-verification--benchmarks) · [Roadmap](#-v010-alpha-roadmap)

</div>

---

<table>
  <tr>
    <td width="25%" valign="top">
      <strong>🦀 Bare-Metal Server (10.2 MB RAM)</strong><br/><br/>
      A single <code>23 MB</code> static Rust binary (Axum + SQLite/FTS5 + Streamable HTTP MCP) linking only <code>libSystem</code> and <code>libiconv</code> — <strong>0 Node.js subprocesses</strong>.
    </td>
    <td width="25%" valign="top">
      <strong>⚡ Native Metal GPU Desktop (12 MB)</strong><br/><br/>
      Built on <code>iced 0.14</code> + <code>wgpu</code> + HarfBuzz text shaping. 13 curated skins, 9 workspace tabs, live GPU charts, SQL workbench, and a pure-Rust HTML app frame.
    </td>
    <td width="25%" valign="top">
      <strong>🛡️ Memory-Safe Autonomous Runtime</strong><br/><br/>
      <code>226,273</code> lines of Rust 2024 with <code>#![forbid(unsafe_code)]</code> across core server, storage, auth, checkpoints, and UI. Shadow-Git checkpoints, live steering, and approval gates.
    </td>
    <td width="25%" valign="top">
      <strong>✅ Proof Over Hype</strong><br/><br/>
      <code>614 / 614</code> workspace tests green, <code>0.0%</code> fallback across <code>2,541</code> HTTP replay cases, and <code>10,000 / 10,000</code> secret-redaction checks passed.
    </td>
  </tr>
</table>

---

## 🖥️ Live Demo

> Every screenshot below is an **authentic Retina capture** of `openmausbot-desktop` running natively on Apple Silicon Metal (`wgpu`), connected over loopback HTTP + live SSE to the standalone zero-Node `openrustbot` server.

### Multi-Agent Chat · Tool Execution · Embedded GPU Charts · Approval Cards

<p align="center">
  <img src="docs/assets/demo-chat.png" alt="OpenRustBot Native Metal Chat — Tool chips, Markdown, Rust code blocks, embedded GPU bar chart, and interactive approval card" width="100%" />
</p>

### Native Workspace Modules — Zero WebView, Zero Browser Engine

<table>
  <tr>
    <td width="50%" valign="top">
      <a href="docs/assets/demo-apps-html.png"><img src="docs/assets/demo-apps-html.png" alt="Pure-Rust HTML Interactive App Frame without WebView" width="100%" /></a>
      <br/>
      <strong>Pure-Rust Interactive HTML App Frame (Zero WebView)</strong><br/>
      Parses bot-generated HTML into native GPU-rendered <code>iced</code> widgets — progress bars, inputs, tables, and embedded charts with zero WebKit, Chromium, or JS execution.
    </td>
    <td width="50%" valign="top">
      <a href="docs/assets/demo-data-sql.png"><img src="docs/assets/demo-data-sql.png" alt="Native Rust Data Sheet and SQL Workbench" width="100%" /></a>
      <br/>
      <strong>Native Data Sheet & SQL Workbench</strong><br/>
      Multi-line SQL editor, sortable/filterable paginated data grids, and one-click plotting into 7 native GPU chart types (Bar, Line, Area, Scatter, Histogram, Pie, Heatmap).
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <a href="docs/assets/demo-team-map.png"><img src="docs/assets/demo-team-map.png" alt="Multi-Agent Team Map and Directory" width="100%" /></a>
      <br/>
      <strong>Multi-Agent Team Map & Fleet Control</strong><br/>
      Manage specialized agents with isolated workspaces, per-agent <code>SOUL.md</code> personas, tiered tool approval policies (<code>full</code> / <code>ask</code> / <code>safe</code>), and instant emergency stop.
    </td>
    <td width="50%" valign="top">
      <a href="docs/assets/demo-settings.png"><img src="docs/assets/demo-settings.png" alt="13 Curated Native Skins and Settings" width="100%" /></a>
      <br/>
      <strong>13 Curated Native Skins (7 Dark · 6 Light)</strong><br/>
      Instant hardware-accelerated palette switching across Midnight, Atelier, Foundry, Lagoon, Graphite, Linen, Dusk, Daylight, Meadow, Pop, Halloween, Diwali, and Aurora.
    </td>
  </tr>
</table>

---

## 🔥 Why Pure Rust?

Most desktop AI agent platforms ship an entire Chromium browser (Electron) plus a Node.js server plus hundreds of megabytes of `node_modules` just to stream JSON and render chat bubbles. **OpenRustBot replaces the entire stack with native, LTO-compiled Rust.**

| Metric | **OpenRustBot (100% Pure Rust)** | Typical Electron + Node.js Agent App |
| --- | --- | --- |
| **Server Binary Size** | **`23 MB`** single binary | ~180–350 MB (Node + `node_modules`) |
| **Desktop UI Binary Size** | **`12 MB`** native Metal app | ~220–300 MB (Electron + Chromium) |
| **Live Server Idle RAM (RSS)** | **`10.2 MB`** *(measured on Apple Silicon)* | ~120–250 MB |
| **Live Desktop GPU RAM (RSS)** | **`101.7 MB`** *(Metal `wgpu` Retina)* | ~350–650 MB |
| **Node.js / Chromium Subprocesses** | **`0`** (`pgrep -P` verified) | 4–8 processes |
| **Dynamic Runtime Dependencies** | `libSystem.B.dylib`, `libiconv.2.dylib` | Chromium, V8, Node, WebKit, ICU |
| **Memory Safety** | Rust 2024 · `#![forbid(unsafe_code)]` in core | GC pauses + untyped runtime bridges |
| **Process Tree Cleanup** | Native Unix process-group (`rustix`) teardown | Best-effort JS child kill |

### Undeniable Proof: `otool -L target/release/openrustbot`

```text
target/release/openrustbot:
	/usr/lib/libiconv.2.dylib (compatibility version 7.0.0, current version 7.0.0)
	/usr/lib/libSystem.B.dylib (compatibility version 1.0.0, current version 1359.0.0)
```

> Zero Node.js. Zero V8. Zero Electron. Zero WebKit. Every HTTP route, SQLite FTS5 query, SSE event stream, Streamable HTTP MCP tool server, Vault secret store, shadow-Git checkpoint, and GPU frame executes in native Rust.

---

## 🏗️ Architecture

```mermaid
flowchart LR
    UI["openmausbot-desktop (12 MB)<br/>iced 0.14 · Metal wgpu · HarfBuzz<br/>13 Skins · 9 Tabs · GPU Charts · HTML Frame"]
    API["openrustbot Front Door (23 MB)<br/>Axum · Auth Gate · Webhook Ingress"]
    SRV["server-rs Turn Runtime<br/>Live Steering · Queue · Approvals · Vault"]
    MCP["Streamable HTTP MCP<br/>agents (16 tools) · data · state"]
    DB["storage-rs<br/>SQLite + FTS5"]
    GIT["checkpoints-rs<br/>Shadow-Git Diffs"]
    AI["AI Engine CLI<br/>claudeAgent (stream-json)"]

    UI <-->|"Loopback HTTP + SSE (/api/events)"| API
    API --> SRV
    SRV <--> DB
    SRV <--> GIT
    SRV <--> MCP
    SRV <-->|"stdin/stdout + Process Group"| AI
    AI <-->|"JSON-RPC 2.0 Bearer"| MCP
```

### 13-Crate Cargo Workspace (`226,273` Lines of Rust)

| Crate | LOC | `#![forbid(unsafe_code)]` | Responsibility |
| --- | ---: | :---: | --- |
| `rust/server-rs` | 176,763 | ✓ | Full HTTP API, turn runtime, live steering/queueing, Streamable HTTP MCP servers, approvals, hooks, vault, routines, webhooks, secret redaction |
| `rust/app` | 8,362 | — | `openrustbot` standalone binary, Axum router, auth gate, webhook receiver, graceful shutdown |
| `rust/auth-rs` | 7,851 | ✓ | Session registry, loopback/origin/proxy auth enforcement, device pairing |
| `rust/desktop-ui` | 8,325 | ✓ | `openmausbot-desktop` native Metal GPU app, 13 skins, GPU charts, zero-WebView HTML frame, SQL sheet, PNG screen viewer |
| `rust/storage-rs` | 3,477 | ✓ | SQLite + FTS5 message transcripts, thread state, and follow-up persistence |
| `rust/checkpoints-rs` | 3,375 | ✓ | Shadow-Git workspace snapshots, turn diffs, and file digests |
| `rust/doctor-rs` | 2,685 | ✓ | Data-directory integrity doctor and crash-recovery checks |
| `rust/data-dir-lease-rs` | 2,074 | ✓ | Single-writer data directory lease lock |
| `rust/approval-mode-rs` | 1,587 | — | Approval tier policy engine (`full`, `ask`, `safe`) |
| `rust/pairing-link-rs` | 1,586 | — | Pairing link parser & validator |
| `rust/runtime-rs` | 1,270 | ✓ | Engine process management & turn lifecycle primitives |
| `rust/pairing-code-rs` | 1,243 | — | 12-character device pairing code classifier |
| `rust/mention-boundary-rs` | 884 | — | `@mention` boundary parser |

---

## 🚀 Quick Start

### Option 1: macOS Apple Silicon Prebuilt App (Fastest)

Download the latest release from [GitHub Releases](https://github.com/dr-jun/OpenRustBot/releases):

- **`OpenRustBot-0.1.0-alpha-macos-arm64.app.zip`** — Double-click `OpenRustBot.app` (launches the pure-Rust server + native Metal GPU desktop client automatically, persisting state in `~/Library/Application Support/OpenRustBot`).
- **`openrustbot-0.1.0-alpha-macos-arm64.tar.gz`** — Standalone `openrustbot` (`23 MB`) and `openmausbot-desktop` (`12 MB`) binaries.

> **macOS Gatekeeper note (`v0.1.0-alpha`):** Prebuilt alpha binaries are currently unsigned. On first launch, run `xattr -cr OpenRustBot.app` (or Right-click → Open).

### Option 2: Build & Run from Source (Rust `1.97+`)

```bash
git clone https://github.com/dr-jun/OpenRustBot.git
cd OpenRustBot

# Build LTO-optimized server + native desktop GUI and launch both in one command
./scripts/run-demo.sh
```

Or run the binaries manually:

```bash
# 1. Build release binaries
cargo build --release --locked --bin openrustbot --bin openmausbot-desktop

# 2. Start the pure-Rust standalone server (0 Node.js subprocesses)
mkdir -p ~/.openrustbot
printf '{"language":"en","instances":{"claude":{"driver":"claudeAgent","config":{"cli":"claude"}}}}\n' > ~/.openrustbot/config.json
OMB_DATA_DIR=~/.openrustbot OMB_ALLOW_REAL_ENGINE=1 LANG=en_US.UTF-8 PORT=8080 ./target/release/openrustbot

# 3. In another terminal, launch the native Metal GPU desktop app
OPENMAUSBOT_URL=http://127.0.0.1:8080 ./target/release/openmausbot-desktop
```

### Package Your Own macOS `.app` Bundle

```bash
./scripts/package-macos.sh
# Outputs dist/OpenRustBot.app, dist/OpenRustBot-0.1.0-alpha-macos-arm64.app.zip, and tarball
```

---

## 📊 Verification & Benchmarks

Full verification evidence is published in [`docs/RELEASE-STATUS.md`](docs/RELEASE-STATUS.md).

| Verification Gate | Measured Result |
| --- | --- |
| `cargo fmt --all -- --check` | **Pass** (0 diffs) |
| `cargo clippy --workspace --all-targets --locked -- -D warnings` | **Pass** (0 warnings) |
| `cargo test --workspace --locked` | **614 passed · 0 failed** |
| Baseline HTTP Replay (518 cases, standalone zero-Node) | **510 / 518 pass · 0.0% fallback** |
| Feature-Seeded Replay (33 suites) | **2,023 / 2,023 pass · 0.0% fallback** |
| Differential State & SSE Probes (`main`, `hold`, `ask-user`, `bots-visibility`) | **967 / 967 calls · 2,538 / 2,538 SSE frames · 0 diffs** |
| File Routes / Bot Read / Secret Redaction Probes | **2,324 / 2,324 · 2,898 / 2,898 · 10,000 / 10,000** |

---

## 🧭 `v0.1.0-alpha` Roadmap

We ship early and iterate in the open. Here is what is shipping next right after `v0.1.0-alpha`:

- [x] **100% Pure-Rust HTTP API & Storage Engine** (0.0% fallback, SQLite + FTS5, Vault, Auth, Webhooks, Routines)
- [x] **Live Turn Runtime** (Mid-turn stdin steering, per-thread queueing, shadow-Git checkpoints, Streamable HTTP MCP, Unix process-group cleanup)
- [x] **Native Metal GPU Desktop App** (`iced 0.14`, 13 skins, 9 tabs, GPU charts, zero-WebView HTML frame, SQL workbench, PNG screen viewer)
- [ ] **In-Process Server Auto-Spawn & Persistent Default Data Dir** directly inside `openmausbot-desktop` binary (currently handled by `scripts/run-demo.sh` and `OpenRustBot.app`)
- [ ] **Non-English System Locale Auto-Fallback** without needing `"language": "en"` in `config.json`
- [ ] **Multi-Provider Engine Drivers**: Codex CLI, Gemini CLI, and direct Anthropic/OpenAI/xAI API providers alongside `claudeAgent`
- [ ] **Burn Down Remaining Explicit `501` Boundaries**: Multi-bot rooms, simultaneous file attachments, `PATCH /api/bots/{id}/model`, LAN listener (`OMB_LAN=1`), and signed/notarized macOS `.dmg`

---

## 📄 License

Released under the [MIT License](LICENSE). Built with Rust 🦀.
