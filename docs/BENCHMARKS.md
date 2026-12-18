# Benchmark Conditions & Methodology

Measurements were collected on December 18, 2026 on one Apple M4 Max running macOS 27.0.1. They describe these specific builds under these exact conditions. Feature sets and startup work differ between applications, and these results do not isolate the effect of programming language alone.

## 1. Local Server Comparison (6 Paired Warm Starts)

- **OpenRustBot (`0.2.0-alpha` release binary)**: Pure-Rust standalone server (`openrustbot`), reporting API compatibility version `0.1.177`.
- **OpenMausBot (`0.1.181`)**: Packaged server launched through its desktop entry point under Node.js `24.22.3` with compile cache enabled.
- Each server ran alone with a fresh temporary home, matching empty profiles, loopback ports, and no model inference. After one excluded warm-up per product, launch order alternated across six pairs. Startup ends at the first HTTP `200` health response identifying the launched process; 3 seconds after readiness, macOS `ps` recorded resident set size (RSS). Each sample had `0` direct child processes (`1 MiB = 1,048,576 bytes`).

| Metric (Median of 6 paired warm starts) | **OpenRustBot** | **OpenMausBot** |
| --- | ---: | ---: |
| **Server readiness** | **145.3 ms** (`145 ms`) | 549.1 ms (`549 ms`) |
| **Idle server RSS** | **12.46 MiB** (`12.5 MiB`) | 282.90 MiB (`282.9 MiB`) |

> **Scope note**: No desktop startup, model inference latency, power draw, or sustained throughput was measured in this paired test. **OpenBot** was actively running other tasks during measurement and did not expose an equivalent isolated standalone server, so it is excluded from the server startup/RSS comparison.

## 2. Uncompressed macOS `.app` Bundle Size

Regular file lengths inside each macOS `.app` bundle were summed and cross-checked with `find` and `stat` (excluding symlinks, user data, and separately downloaded runtimes). Features vary across apps.

| macOS Application Bundle | Version | Uncompressed Size | Ratio vs OpenRustBot |
| --- | --- | ---: | ---: |
| **OpenRustBot.app** *(borderless-icon refresh)* | `0.2.0-alpha` | **35.85 MiB** (`37,591,146 B`) | `1.0×` |
| **OpenBot.app** | `0.89.0` | 651.7 MiB | `18.18×` (`18.2×`) |
| **OpenMausBot.app** | `0.1.181` | 784.2 MiB | `21.87×` (`21.9×`) |

> Note: The initial pre-borderless-icon `0.2.0-alpha` build measured `36.3 MiB` (`21.6×` smaller than OpenMausBot, `18.0×` smaller than OpenBot), which appears in the earlier `multiplier-stats.png` and `zero-electron-stack.png` overview graphics; the published `v0.2.0-alpha` release `.app.zip` uses the updated borderless macOS icon (`35.85 MiB`).

## 3. Separate Single-Server & Full-Desktop Observations

- **Standalone 5-start Rust server run** (`docs/assets/server-benchmark.png`): An earlier 5-start run with the same Rust server binary measured medians of **`144.84 ms`** (`145 ms`) readiness and **`12.42 MiB`** (`12.4 MiB`) idle RSS.
- **Full desktop UI + server session**: With six demo agents and the Swift chat open after visiting all five screens, nine 1-second readings reported separate medians of **`128.2 MiB`** for `openmausbot-desktop` (Metal `wgpu` Retina) and **`14.8 MiB`** for `openrustbot` (shared memory may be counted across processes).
- **Sample chat chart note**: The `10 MB` bar inside `docs/assets/demo-chat.png` is illustrative sample data for demonstrating the embedded GPU bar chart widget and is distinct from the measured hardware benchmarks above.
