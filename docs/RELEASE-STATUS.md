# OpenRustBot Release Verification Status (`v0.1.0-alpha`)

> **100% Pure Rust** standalone AI agent server (`openrustbot`) + native GPU desktop app (`openmausbot-desktop`) — zero Electron, zero Node.js, zero WebView, zero JavaScript.

## 1. Architecture & Workspace Footprint

| Crate | Files | Rust LOC | `#![forbid(unsafe_code)]` | Role |
| --- | ---: | ---: | :---: | --- |
| `server-rs` | 212 | 176,763 | ✓ | Core HTTP API, turn runtime, Streamable HTTP MCP servers, approvals, hooks, vault, routines, webhooks, observability |
| `app` | 14 | 8,362 | — | Axum front-door server binary (`openrustbot`), auth gate, webhook ingress, graceful shutdown |
| `auth-rs` | 14 | 7,851 | ✓ | Request authentication, session registry, loopback/origin/proxy enforcement |
| `desktop-ui` | 9 | 8,325 | ✓ | Native GPU desktop GUI (`iced 0.14`, Metal/`wgpu`, 13 skins, 9 workspace tabs, charts, pure-Rust HTML frame, SQL sheet, PNG screen viewer) |
| `storage-rs` | 11 | 3,477 | ✓ | SQLite + FTS5 transcript & follow-up store |
| `checkpoints-rs` | 10 | 3,375 | ✓ | Shadow-Git workspace snapshots, diffs, and per-turn file digests |
| `doctor-rs` | 8 | 2,685 | ✓ | Data-directory integrity doctor and crash-recovery checks |
| `data-dir-lease-rs` | 5 | 2,074 | ✓ | Single-writer data directory lease lock |
| `approval-mode-rs` | 5 | 1,587 | — | Tool approval mode resolution and policy rules |
| `pairing-link-rs` | 5 | 1,586 | — | Pairing URL parsing and validation |
| `runtime-rs` | 5 | 1,270 | ✓ | Engine process management & turn lifecycle primitives |
| `pairing-code-rs` | 4 | 1,243 | — | 12-character device pairing code parser/classifier |
| `mention-boundary-rs` | 3 | 884 | — | `@mention` boundary detection |
| **Total** | **305** | **226,273** | **8 / 13 crates** | Single Cargo workspace (`edition = "2024"`, LTO release profile) |

## 2. Verification Gates

| Gate | Measured Result |
| --- | --- |
| `cargo fmt --all -- --check` | Pass (0 diffs) |
| `cargo clippy --workspace --all-targets --locked --offline -- -D warnings` | Pass (**0 warnings**) |
| `cargo test --workspace --locked --offline` | **614 passed, 0 failed** (1 manual oracle test ignored) |
| Baseline HTTP Replay (518 cases, standalone zero-Node) | **510 / 518 pass**, **0 / 518 fallback (0.0%)** |
| Feature-Seeded Replay (33 suites) | **2,023 / 2,023 pass**, **0 / 2,023 fallback (0.0%)** |
| Differential State & SSE Probes (`main`, `hold`, `ask-user`, `bots-visibility`) | **967 / 967 calls**, **2,538 / 2,538 SSE frames**, 0 disk diffs, 0 fallbacks |
| Security & Path Probes (`auth-front-door`, `file-routes`, `bot-read`, `redact`) | `file-routes` 2,324/2,324, `bot-read` 2,898/2,898, `redact` 10,000/10,000 |

## 3. Known `v0.1.0-alpha` Boundaries (Explicit `501` / Roadmap)

OpenRustBot returns explicit `501` boundaries rather than silently failing or mutating state on unported features:

- **Engine Providers**: `claudeAgent` (`claude` CLI) is wired with Streamable HTTP MCP, shadow-Git checkpoints, live steering, and approval gating. Codex, Gemini, and direct API providers are planned next.
- **Locale & Data Directory Defaults**: Use `scripts/run-demo.sh` or the macOS `.app` bundle (which configure `~/.openrustbot`, `language: "en"`, and `OMB_ALLOW_REAL_ENGINE=1` automatically). Direct invocation of `openrustbot` without `OMB_DATA_DIR` uses an ephemeral temp directory.
- **Deferred Endpoints (`501`)**: Multi-bot rooms, simultaneous file attachment sends, `mode: "goal"`, `PATCH /api/bots/{id}/model`, LAN listener (`OMB_LAN=1`), email allow-list sign-in, remote SSH/VPS, remote GitHub library publishing, and full DuckDB joins/aggregations.
