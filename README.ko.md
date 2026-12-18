<div align="center">

<img src="docs/assets/hero-banner.png" alt="OpenRustBot — 100% Rust. Built for speed." width="100%" />

<br />
<br />

<img src="docs/assets/app-icon-preview.png" alt="OpenRustBot macOS 앱 아이콘" width="88" />

# OpenRustBot

**100% 순수 Rust 기반 AI 에이전트 OS & 네이티브 Metal GPU 데스크톱 앱.**  
**Zero Electron. Zero Node.js. Zero WebView. Zero JavaScript.**

[![Pure Rust](https://img.shields.io/badge/100%25%20Pure%20Rust-227k%20LOC%20%C2%B7%2013%20Crates-ea580c?style=for-the-badge&logo=rust&logoColor=white)](README.md#-architecture)
[![Server Speed](https://img.shields.io/badge/Server-145%20ms%20%C2%B7%2012.4%20MiB%20RSS-0f172a?style=for-the-badge)](README.md#-why-pure-rust)
[![GPU Native](https://img.shields.io/badge/Desktop%20UI-Metal%20%2F%20wgpu%20%C2%B7%20iced%200.14-2563eb?style=for-the-badge)](README.md#-live-demo)
[![Verified](https://img.shields.io/badge/Verified-0.0%25%20Fallback%20%C2%B7%200%20Warnings-10b981?style=for-the-badge)](docs/RELEASE-STATUS.md)
[![License: MIT](https://img.shields.io/badge/License-MIT-64748b?style=for-the-badge)](LICENSE)

<br />

[English](README.md) · **한국어**

</div>

---

## 핵심 특장점 (Why Pure Rust?)

대부분의 데스크톱 AI 에이전트 앱은 Electron(Chromium) + Node.js + 수백 MB의 `node_modules`를 함께 묶어 배포합니다. **OpenRustBot은 서버부터 Metal GPU 데스크톱 GUI까지 100% 순수 Rust 단일 워크스페이스(13개 크레이트, 227,638줄)로 구현해 메모리 `22.7배` 절감, 앱 크기 `21.9배` 축소, 기동 `3.8배` 단축을 달성했습니다.**

<p align="center">
  <img src="docs/assets/multiplier-stats.png" alt="숫자로 보는 Pure Rust — 서버 메모리 22.7배 절감, macOS 앱 크기 21.6배 축소, 서버 기동 3.8배 단축" width="100%" />
</p>

<p align="center">
  <img src="docs/assets/zero-electron-stack.png" alt="Zero Electron. Zero Bloat. — 784.2 MiB Electron 스택 vs 36.3 MiB Pure Rust OpenRustBot" width="100%" />
</p>

<p align="center">
  <img src="docs/assets/local-server-comparison.png" alt="로컬 서버 실측 비교 — OpenRustBot 145 ms · 12.5 MiB RSS vs OpenMausBot 549 ms · 282.9 MiB RSS (Apple M4 Max, 6회 웜 스타트 중앙값)" width="100%" />
</p>

<p align="center">
  <img src="docs/assets/macos-app-size.png" alt="macOS 앱 번들 크기 비교 — OpenRustBot 35.8 MiB vs OpenMausBot 784.2 MiB vs OpenBot 651.7 MiB" width="100%" />
</p>

> OpenBot은 측정 당시 실행 중인 세션이라 서버 속도·메모리 비교에서 제외했습니다. 6회 비교(`12.5 MiB`)와 기존 5회 단독(`12.4 MiB`) 및 전체 측정 조건은 [docs/BENCHMARKS.md](docs/BENCHMARKS.md)에 정리되어 있습니다.

| 지표 | **OpenRustBot (100% 순수 Rust)** | **OpenMausBot (`0.1.181`)** | **배수 차이** |
| --- | --- | --- | --- |
| **서버 응답 준비 시간 (6회 비교)** | **`145 ms`** *(M4 Max 웜 스타트 6회 중앙값)* | `549 ms` | **`3.8배 빠름`** (`-73.5%`) |
| **서버 유휴 메모리 RSS (6회 비교)** | **`12.5 MiB`** *(기존 5회 단독 실측 `12.4 MiB`)* | `282.9 MiB` | **`22.7배 적음`** (`-95.6%`) |
| **macOS 앱 번들 크기 (비압축)** | **`35.8 MiB`** *(OpenBot `0.89.0`: `651.7 MiB`)* | `784.2 MiB` | **`21.9배 작음`** *(OpenBot 대비 `18.2배`)* |
| **독립 바이너리 크기** | **`23 MB`** 서버 + **`12 MB`** Metal GPU 앱 | Node + Chromium + `node_modules` | 단일 네이티브 바이너리 |
| **Node.js / Chromium 자식 프로세스** | **`0개`** (`ps` 검증 완료) | 멀티 프로세스 | 브라우저 런타임 없음 |
| **메모리 안전성** | 핵심 크레이트 `#![forbid(unsafe_code)]`, LTO 최적화 | GC 멈춤 및 런타임 브리지 | 컴파일 타임 안전성 |
| **검증 결과** | **Clippy 경고 0 · HTTP 폴백 0.0% · 비밀 가리기 10,000/10,000** | — | 실측 검증 완료 |

---

## 실제 구동 시연 캡처 (Live Retina Captures)

> 아래 화면은 모두 실제 Apple Silicon Mac에서 Zero-Node `openrustbot` 서버와 `openmausbot-desktop` Metal GPU 앱을 띄워 직접 촬영한 **`2760×1764` Retina 원본 캡처**입니다. *(채팅 화면 속 `10 MB` 차트는 예시 데이터이며, 실제 서버 측정치는 위 벤치마크의 `145 ms · 12.4 MiB RSS`입니다.)*

### 1. 멀티 에이전트 채팅 · 도구 실행 · 내장 GPU 차트 · 승인 카드
<p align="center">
  <img src="docs/assets/demo-chat.png" alt="OpenRustBot Chat Demo" width="100%" />
</p>

### 2. Zero-WebView 순수 Rust 워크스페이스 화면
<table>
  <tr>
    <td width="50%" valign="top">
      <img src="docs/assets/demo-apps-html.png" alt="Pure-Rust HTML Frame" width="100%" /><br/>
      <strong>순수 Rust HTML 인터랙티브 앱 프레임 (WebView 없음)</strong><br/>
      WebKit·Chromium·JS 실행 없이 HTML을 네이티브 GPU 위젯·표·차트로 직접 렌더링합니다.
    </td>
    <td width="50%" valign="top">
      <img src="docs/assets/demo-data-sql.png" alt="Native SQL Workbench" width="100%" /><br/>
      <strong>네이티브 데이터 시트 &amp; SQL 워크벤치</strong><br/>
      SQL 에디터, 필터 그리드, 원클릭 7종 GPU 차트 시각화를 기본 내장합니다.
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <img src="docs/assets/demo-team-map.png" alt="Team Map" width="100%" /><br/>
      <strong>멀티 에이전트 팀 맵</strong><br/>
      <code>Anvil</code>, <code>Quarry</code>, <code>Prism</code>, <code>Loom</code>, <code>Vesper</code>, <code>Drift</code> 6종 에이전트의 작업 공간·SOUL 프로필·승인 등급을 한눈에 제어합니다.
    </td>
    <td width="50%" valign="top">
      <img src="docs/assets/demo-settings.png" alt="설정 화면의 테마 미리보기" width="100%" /><br/>
      <strong>13종 네이티브 스킨</strong><br/>
      설정에서 다크 테마 7종과 라이트 테마 6종을 미리 보고 앱을 재시작하지 않고 바로 적용할 수 있습니다.
    </td>
  </tr>
</table>

<br />

<p align="center">
  <img src="docs/assets/feature-bento.png" alt="자율 에이전트 속도를 위한 설계 — 라이브 개입·체크포인트, 로컬 SQL·Metal 차트, 로컬 Vault·승인 카드" width="100%" />
</p>

---

## 베어메탈 아키텍처

<p align="center">
  <img src="docs/assets/bare-metal-stack.png" alt="OpenRustBot Bare-Metal Architecture" width="100%" />
</p>

---

## 빠른 시작 (Quick Start)

### 1) macOS Apple Silicon 릴리스 번들 실행
[GitHub Releases](https://github.com/dr-jun/OpenRustBot/releases)에서 `OpenRustBot-0.2.0-alpha-macos-arm64.app.zip`을 받아 압축을 푼 뒤 실행합니다.
- 초기 알파 서명 전 빌드이므로 첫 실행 시 `xattr -cr OpenRustBot.app` 실행 후 열어 주세요.

### 2) 소스에서 바로 빌드 & 실행 (Rust 1.97+)
```bash
git clone https://github.com/dr-jun/OpenRustBot.git
cd OpenRustBot
./scripts/run-demo.sh
```

상세 아키텍처·검증 내역과 로드맵은 영문 [README.md](README.md) 및 [docs/RELEASE-STATUS.md](docs/RELEASE-STATUS.md)를 참고하세요.
