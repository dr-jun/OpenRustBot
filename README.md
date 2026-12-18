<div align="center">

<img src="docs/assets/hero-banner.png" alt="OpenRustBot — 100% Rust. Built for speed." width="100%" />

<br />
<br />

<img src="docs/assets/app-icon-preview.png" alt="OpenRustBot macOS App Icon" width="88" />

# OpenRustBot

**The 100% Pure Rust AI Agent Operating System & Native Metal GPU Desktop App.**  
**Zero Electron. Zero Node.js. Zero WebView. Zero JavaScript.**

[![Pure Rust](https://img.shields.io/badge/100%25%20Pure%20Rust-227k%20LOC%20%C2%B7%2013%20Crates-ea580c?style=for-the-badge&logo=rust&logoColor=white)](#-architecture)
[![Server Speed](https://img.shields.io/badge/Server-145%20ms%20%C2%B7%2012.4%20MiB%20RSS-0f172a?style=for-the-badge)](#-why-pure-rust)
[![GPU Native](https://img.shields.io/badge/Desktop%20UI-Metal%20%2F%20wgpu%20%C2%B7%20iced%200.14-2563eb?style=for-the-badge)](#-live-demo)
[![Verified](https://img.shields.io/badge/Verified-0.0%25%20Fallback%20%C2%B7%200%20Warnings-10b981?style=for-the-badge)](#-verification--benchmarks)
[![License: MIT](https://img.shields.io/badge/License-MIT-64748b?style=for-the-badge)](LICENSE)

<br />

**English** · [한국어](README.ko.md)

[Live Demo](#-live-demo) · [Why Pure Rust](#-why-pure-rust) · [Architecture](#-architecture) · [Quick Start](#-quick-start) · [Verification](#-verification--benchmarks) · [Roadmap](#-v020-alpha-whats-new--roadmap)

</div>

<!-- gitreels:start -->
<p align="center">
  <a href="https://gitreels.com/dr-jun/OpenRustBot"><img src="https://gitreels.com/dr-jun/OpenRustBot.webp" alt="dr-jun/OpenRustBot in 15 seconds" width="100%"></a>
  <br>
  <a href="https://gitreels.com"><img src="https://gitreels.com/badge.svg" alt="Made with GitReels" height="24"></a>
</p>
<!-- gitreels:end -->

---

<table>
  <tr>
    <td width="25%" valign="top">
      <strong>🦀 22.7× Less Server RAM</strong><br/><br/>
      A single <code>23 MB</code> static Rust binary (Axum + SQLite/FTS5 + Streamable HTTP MCP) using just <strong>12.5 MiB</strong> idle RSS (vs <code>282.9 MiB</code>) and <strong>0 Node.js subprocesses</strong>.
    </td>
    <td width="25%" valign="top">
      <strong>⚡ 21.9× Smaller macOS App</strong><br/><br/>
      <code>35.8 MiB</code> native <code>iced 0.14</code> + Metal <code>wgpu</code> app (vs <code>784.2 MiB</code> OpenMausBot · <code>651.7 MiB</code> OpenBot) — 13 native skins, GPU charts, SQL workbench, and zero-WebView HTML frame.
    </td>
    <td width="25%" valign="top">
      <strong>🚀 3.8× Faster Server Startup</strong><br/><br/>
      Ready to respond in <strong>145 ms</strong> (vs <code>549 ms</code>) on Apple M4 Max. <code>227,638</code> lines of Rust 2024 with <code>#![forbid(unsafe_code)]</code> across core server, storage, auth, checkpoints, and UI.
    </td>
    <td width="25%" valign="top">
      <strong>✅ Proof Over Hype</strong><br/><br/>
      <code>0</code> Clippy warnings, <code>0.0%</code> fallback across <code>2,541</code> HTTP replay cases, <code>10,000 / 10,000</code> secret-redaction checks, and reproducible Apple Silicon measurements.
    </td>
  </tr>
</table>

<br />

<p align="center">
  <img src="docs/assets/multiplier-stats.png" alt="Pure Rust by the numbers — 22.7× Less server RAM, 21.6× Smaller macOS app, 3.8× Faster startup on Apple M4 Max" width="100%" />
</p>

---

## 🖥 Live Demo

> Every screenshot below is an **authentic `2760×1764` Retina capture** of `openmausbot-desktop` running natively on Apple Silicon Metal (`wgpu`), connected over loopback HTTP + live SSE to the standalone zero-Node `openrustbot` server. *(The `10 MB` memory chart shown inside the sample chat bubble is illustrative sample data; see [Why Pure Rust](#-why-pure-rust) for measured hardware benchmarks.)*

### Multi-Agent Chat · Tool Traces · Embedded GPU Charts · Approval Cards

<p align="center">
  <img src="docs/assets/demo-chat.png" alt="OpenRustBot Native Metal Chat — GPU bot roster, tool audit pill, embedded bar chart, and interactive release approval card" width="100%" />
</p>

### Native Workspace Modules — Zero WebView, Zero Browser Engine

<table>
  <tr>
    <td width="50%" valign="top">
      <a href="docs/assets/demo-apps-html.png"><img src="docs/assets/demo-apps-html.png" alt="Pure-Rust HTML Interactive App Frame without WebView" width="100%" /></a>
      <br/>
      <strong>Pure-Rust Interactive HTML App Frame (Zero WebView)</strong><br/>
      Parses bot-generated HTML into native GPU-rendered <code>iced</code> widgets — KPI progress bars, inputs, tables, checkboxes, and dual-series charts with zero WebKit, Chromium, or JS execution.
    </td>
    <td width="50%" valign="top">
      <a href="docs/assets/demo-data-sql.png"><img src="docs/assets/demo-data-sql.png" alt="Native Rust Data Sheet and SQL Workbench" width="100%" /></a>
      <br/>
      <strong>Native Data Sheet &amp; SQL Workbench</strong><br/>
      Multi-line SQL editor, sortable/filterable paginated data grids, and one-click plotting into 7 native Metal GPU chart types (Bar, Line, Area, Scatter, Histogram, Pie, Heatmap).
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <a href="docs/assets/demo-team-map.png"><img src="docs/assets/demo-team-map.png" alt="Multi-Agent Team Map and Directory" width="100%" /></a>
      <br/>
      <strong>Multi-Agent Team Map &amp; Fleet Control</strong><br/>
      Orchestrate specialized agents (<code>Anvil</code>, <code>Quarry</code>, <code>Prism</code>, <code>Loom</code>, <code>Vesper</code>, <code>Drift</code>) with isolated workspaces, per-agent <code>SOUL.md</code> personas, and tiered approval policies.
    </td>
    <td width="50%" valign="top">
      <a href="docs/assets/demo-settings.png"><img src="docs/assets/demo-settings.png" alt="Settings with native theme previews" width="100%" /></a>
      <br/>
      <strong>13 Native Skins</strong><br/>
      Preview 7 dark and 6 light themes in Settings and apply a new palette without restarting the app.
    </td>
  </tr>
</table>

<br />

<p align="center">
  <img src="docs/assets/feature-bento.png" alt="Built for Autonomous Speed — Live Steering & Checkpoints, Local SQL & Metal Charts, Local Vault & Approvals" width="100%" />
</p>

---

## 🔥 Why Pure Rust?

Most desktop AI agent platforms bundle an entire Chromium browser (Electron) plus a Node.js server plus hundreds of megabytes of `node_modules` just to stream JSON and render messages. **OpenRustBot replaces the entire stack with native, LTO-compiled Rust.**

<p align="center">
  <img src="docs/assets/zero-electron-stack.png" alt="Zero Electron. Zero Bloat. — 784.2 MiB Electron + Node.js stack vs 36.3 MiB Pure Rust OpenRustBot (21.6× smaller)" width="100%" />
</p>

<table>
  <tr>
    <td width="50%" valign="top">
      <a href="docs/assets/local-server-comparison.png"><img src="docs/assets/local-server-comparison.png" alt="Local Server Test — OpenRustBot 145 ms & 12.5 MiB RSS vs OpenMausBot 549 ms & 282.9 MiB RSS (Median of 6 warm starts on Apple M4 Max)" width="100%" /></a>
      <br/>
      <strong>Paired Local Server Benchmark (6 Warm Starts, M4 Max)</strong><br/>
      <strong>3.8× faster</strong> readiness (<code>145 ms</code> vs <code>549 ms</code>) · <strong>22.7× less</strong> idle RAM (<code>12.5 MiB</code> vs <code>282.9 MiB</code>). No desktop UI or AI inference; OpenBot excluded because it was active on the test machine.
    </td>
    <td width="50%" valign="top">
      <a href="docs/assets/macos-app-size.png"><img src="docs/assets/macos-app-size.png" alt="macOS App Bundle Size — OpenRustBot 35.8 MiB vs OpenMausBot 784.2 MiB vs OpenBot 651.7 MiB" width="100%" /></a>
      <br/>
      <strong>Uncompressed macOS <code>.app</code> Bundle Size</strong><br/>
      <strong>21.9× smaller</strong> than OpenMausBot <code>0.1.181</code> (<code>35.8 MiB</code> vs <code>784.2 MiB</code>) and <strong>18.2× smaller</strong> than OpenBot <code>0.89.0</code> (<code>651.7 MiB</code>). Excludes user data; features vary.
    </td>
  </tr>
</table>

> Full test conditions, methodology, and separate 5-start single-server (`145 ms` / `12.4 MiB`) and full-desktop (`128.2 MiB` UI + `14.8 MiB` server) readings are documented in [`docs/BENCHMARKS.md`](docs/BENCHMARKS.md).

| Metric | **OpenRustBot (100% Pure Rust)** | **OpenMausBot (`0.1.181`)** | **Advantage** |
| --- | --- | --- | --- |
| **Paired Server Readiness** | **`145 ms`** *(M4 Max, median of 6 warm starts)* | `549 ms` | **`3.8× faster`** (`-73.5%`) |
| **Paired Server Idle RSS** | **`12.5 MiB`** *(6-run paired; `12.4 MiB` solo)* | `282.9 MiB` | **`22.7× less RAM`** (`-95.6%`) |
| **Uncompressed macOS `.app` Size** | **`35.8 MiB`** *(OpenBot `0.89.0`: `651.7 MiB`)* | `784.2 MiB` | **`21.9× smaller`** (`18.2×` vs OpenBot) |
| **Standalone Binaries** | **`23 MB`** server + **`12 MB`** Metal GPU UI | Node + Chromium + `node_modules` | Single native executables |
| **Node.js / Chromium Subprocesses** | **`0`** (`ps` / `pgrep -P` verified) | Multi-process runtime | Zero browser runtime |
| **Dynamic Server Dependencies** | `libSystem.B.dylib`, `libiconv.2.dylib` | Node.js, V8, ICU, Electron | OS system libs only |
| **Memory Safety** | Rust 2024 · `#![forbid(unsafe_code)]` in core | GC pauses + untyped bridges | Compile-time safety |
| **Process Tree Cleanup** | Native Unix process-group (`rustix`) teardown | Best-effort JS child kill | Zero orphan processes |

### Undeniable Proof: `otool -L target/release/openrustbot`

```text
target/release/openrustbot:
	/usr/lib/libiconv.2.dylib (compatibility version 7.0.0, current version 7.0.0)
	/usr/lib/libSystem.B.dylib (compatibility version 1.0.0, current version 1359.0.0)
```

> Zero Node.js. Zero V8. Zero Electron. Zero WebKit. Every HTTP route, SQLite FTS5 query, SSE event stream, Streamable HTTP MCP tool server, Vault secret store, shadow-Git checkpoint, and GPU frame executes in native Rust.

---

## 🏗 Architecture

<p align="center">
  <img src="docs/assets/bare-metal-stack.png" alt="OpenRustBot Bare-Metal Architecture — Metal GPU UI, Agent Runtime, Local Memory, Single Binary" width="100%" />
</p>

```mermaid
flowchart LR
    UI["openmausbot-desktop (12 MB)<br/>iced 0.14 · Metal wgpu · HarfBuzz<br/>13 Skins · GPU Charts · HTML Frame"]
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

### 13-Crate Cargo Workspace (`227,638` Lines of Rust)

| Crate | LOC | `#![forbid(unsafe_code)]` | Responsibility |
| --- | ---: | :---: | --- |
| `rust/server-rs` | 176,763 | ✓ | Full HTTP API, turn runtime, live steering/queueing, Streamable HTTP MCP servers, approvals, hooks, vault, routines, webhooks, secret redaction |
| `rust/auth-rs` | 10,428 | ✓ | Session registry, loopback/origin/proxy auth enforcement, device pairing |
| `rust/desktop-ui` | 9,690 | ✓ | `openmausbot-desktop` native Metal GPU app, 13 skins, GPU charts, zero-WebView HTML frame, SQL sheet, PNG screen viewer |
| `rust/app` | 8,362 | — | `openrustbot` standalone binary, Axum router, auth gate, webhook receiver, graceful shutdown |
| `rust/checkpoints-rs` | 4,483 | ✓ | Shadow-Git workspace snapshots, turn diffs, and file digests |
| `rust/storage-rs` | 4,212 | ✓ | SQLite + FTS5 message transcripts, thread state, and follow-up persistence |
| `rust/data-dir-lease-rs` | 3,402 | ✓ | Single-writer data directory lease lock |
| `rust/doctor-rs` | 3,099 | ✓ | Data-directory integrity doctor and crash-recovery checks |
| `rust/runtime-rs` | 1,887 | ✓ | Engine process management & turn lifecycle primitives |
| `rust/approval-mode-rs` | 1,590 | — | Approval tier policy engine (`full`, `ask`, `safe`) |
| `rust/pairing-link-rs` | 1,589 | — | Pairing link parser & validator |
| `rust/pairing-code-rs` | 1,246 | — | 12-character device pairing code classifier |
| `rust/mention-boundary-rs` | 887 | — | `@mention` boundary parser |

---

## 🚀 Quick Start

### Option 1: macOS Apple Silicon Prebuilt App (Fastest)

Download the latest release from [GitHub Releases](https://github.com/dr-jun/OpenRustBot/releases):

- **`OpenRustBot-0.2.0-alpha-macos-arm64.app.zip`** — Double-click `OpenRustBot.app` (launches the pure-Rust server + native Metal GPU desktop client automatically, persisting state in `~/Library/Application Support/OpenRustBot`).
- **`openrustbot-0.2.0-alpha-macos-arm64.tar.gz`** — Standalone `openrustbot` (`23 MB`) and `openmausbot-desktop` (`12 MB`) binaries.

> **macOS Gatekeeper note (`v0.2.0-alpha`):** Prebuilt alpha binaries are currently unsigned. On first launch, run `xattr -cr OpenRustBot.app` (or Right-click → Open).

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
VERSION=0.2.0-alpha ./scripts/package-macos.sh
# Outputs dist/OpenRustBot.app, dist/OpenRustBot-0.2.0-alpha-macos-arm64.app.zip, and tarball
```

---

## 📊 Verification & Benchmarks

Full verification evidence is published in [`docs/RELEASE-STATUS.md`](docs/RELEASE-STATUS.md).

| Verification Gate | Measured Result |
| --- | --- |
| `cargo fmt --all -- --check` | **Pass** (0 diffs) |
| `cargo clippy --workspace --all-targets --locked -- -D warnings` | **Pass** (0 warnings) |
| `openmausbot-desktop` Unit Suite (`v0.2.0-alpha`) | **18 passed · 0 failed** (1 fixture test ignored) |
| Full Workspace Server + Core Suite | **614+ passed · 0 failed** |
| Server Paired Comparison (M4 Max, 6 warm runs) | **145 ms · 12.5 MiB RSS** vs OpenMausBot 549 ms · 282.9 MiB ([`BENCHMARKS.md`](docs/BENCHMARKS.md)) |
| Server Standalone Run (M4 Max, 5 warm runs) | **145 ms · 12.4 MiB RSS** (server only) |
| Uncompressed macOS `.app` Bundle Size | **35.8 MiB** (`37,591,146 B`) vs OpenBot `651.7 MiB` vs OpenMausBot `784.2 MiB` |
| Baseline HTTP Replay (518 cases, standalone zero-Node) | **510 / 518 pass · 0.0% fallback** |
| Feature-Seeded Replay (33 suites) | **2,023 / 2,023 pass · 0.0% fallback** |
| Differential State & SSE Probes (`main`, `hold`, `ask-user`, `bots-visibility`) | **967 / 967 calls · 2,538 / 2,538 SSE frames · 0 diffs** |
| File Routes / Bot Read / Secret Redaction Probes | **2,324 / 2,324 · 2,898 / 2,898 · 10,000 / 10,000** |

---

## 🧭 `v0.2.0-alpha` What's New & Roadmap

### Shipped in `v0.2.0-alpha`
- **Original Pure-Rust Desktop UI Overhaul**: New slim vector navigation rail, clean agent roster (`Anvil`, `Quarry`, `Prism`, `Loom`, `Vesper`, `Drift`), warm matte dark palette, refined typography, and single-line floating pill composer.
- **Upgraded Native GPU Charts & Workspace Polish**: Clean integer Y-axis ticks, direct bar value callouts, highlight-series contrast, zero-clipping approval cards, and unified polish across Chat, Apps & HTML, Data & SQL, Team Map, and Settings.
- **Original Brand Identity & App Icon**: New agile Rust-orange companion icon (`AppIcon.icns`) and reproducible M4 Max server benchmark evidence (`145 ms · 12.4 MiB RSS`).

### Coming Next
- [ ] **In-Process Server Auto-Spawn & Persistent Default Data Dir** directly inside `openmausbot-desktop` binary (currently handled by `scripts/run-demo.sh` and `OpenRustBot.app`)
- [ ] **Non-English System Locale Auto-Fallback** without needing `"language": "en"` in `config.json`
- [ ] **Multi-Provider Engine Drivers**: Codex CLI, Gemini CLI, and direct Anthropic/OpenAI/xAI API providers alongside `claudeAgent`
- [ ] **Burn Down Remaining Explicit `501` Boundaries**: Multi-bot rooms, simultaneous file attachments, `PATCH /api/bots/{id}/model`, LAN listener (`OMB_LAN=1`), and signed/notarized macOS `.dmg`

---

## 📄 License

Released under the [MIT License](LICENSE). Built with Rust 🦀.
