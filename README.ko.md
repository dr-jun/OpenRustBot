<div align="center">

<img src="docs/assets/hero-banner.png" alt="OpenRustBot — 100% Rust. Built for speed." width="100%" />

<br />
<br />

<img src="docs/assets/app-icon.png" alt="OpenRustBot macOS 앱 아이콘" width="84" />

# OpenRustBot

**100% 순수 Rust 기반 AI 에이전트 OS & 네이티브 Metal GPU 데스크톱 앱.**  
**Zero Electron. Zero Node.js. Zero WebView. Zero JavaScript.**

[![Pure Rust](https://img.shields.io/badge/100%25%20Pure%20Rust-227k%20LOC%20%C2%B7%2013%20Crates-ea580c?style=for-the-badge&logo=rust&logoColor=white)](README.md#architecture)
[![Server Speed](https://img.shields.io/badge/Server-145%20ms%20%C2%B7%2012.4%20MiB%20RSS-0f172a?style=for-the-badge)](README.md#why-pure-rust)
[![GPU Native](https://img.shields.io/badge/Desktop%20UI-Metal%20%2F%20wgpu%20%C2%B7%20iced%200.14-2563eb?style=for-the-badge)](README.md#live-demo)
[![Verified](https://img.shields.io/badge/Verified-0.0%25%20Fallback%20%C2%B7%200%20Warnings-10b981?style=for-the-badge)](docs/RELEASE-STATUS.md)
[![License: MIT](https://img.shields.io/badge/License-MIT-64748b?style=for-the-badge)](LICENSE)

<br />

[English](README.md) · **한국어**

</div>

---

## 핵심 특장점 (Why Pure Rust?)

대부분의 데스크톱 AI 에이전트 앱은 Electron(Chromium) + Node.js + 수백 MB의 `node_modules`를 함께 묶어 배포합니다. **OpenRustBot은 서버부터 Metal GPU 데스크톱 GUI까지 100% 순수 Rust 단일 워크스페이스(13개 크레이트, 227,638줄)로 구현했습니다.**

<p align="center">
  <img src="docs/assets/server-benchmark.png" alt="OpenRustBot 서버 실측 벤치마크 — Apple M4 Max 145 ms 기동 · 12.4 MiB 유휴 RSS" width="100%" />
</p>

| 지표 | **OpenRustBot (100% 순수 Rust)** | 일반 Electron + Node.js 에이전트 앱 |
| --- | --- | --- |
| **서버 응답 준비 시간** | **`145 ms`** *(Apple M4 Max, 웜 스타트 5회 중앙값)* | ~1,500–4,000 ms |
| **서버 유휴 메모리 (RSS)** | **`12.4 MiB`** *(Apple M4 Max, 5회 중앙값, 서버 단독)* | ~120–250 MB |
| **독립 서버 바이너리** | **`23 MB`** (동적 라이브러리 `libSystem`, `libiconv` 2종만 링크) | ~180–350 MB |
| **네이티브 GPU 데스크톱 앱** | **`12 MB`** (`iced 0.14` + macOS Metal `wgpu`) | ~220–300 MB |
| **Node.js / Chromium 자식 프로세스** | **`0개`** (`pgrep -P` 검증 완료) | 4–8개 |
| **메모리 안전성** | 핵심 크레이트 `#![forbid(unsafe_code)]`, LTO 최적화 | GC 멈춤 및 런타임 브리지 |
| **검증 결과** | **Clippy 경고 0 · HTTP 폴백 0.0% · 비밀 가리기 10,000/10,000** | — |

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
      <img src="docs/assets/demo-settings.png" alt="13 Native Skins and Bot Styles" width="100%" /><br/>
      <strong>13종 네이티브 스킨 + Soft / Swift 봇 스타일 전환</strong><br/>
      다크 7종·라이트 6종 테마와 GPU 캐릭터 스타일(<code>Soft</code> / <code>Swift</code>)을 지연 없이 즉시 전환합니다.
    </td>
  </tr>
</table>

---

## 내장 GPU 봇 스타일 (Soft / Swift)

모든 캐릭터와 좌측 벡터 아이콘은 외부 PNG/SVG 없이 순수 Rust(`characters.rs`, `#![forbid(unsafe_code)]`)로 Metal GPU에 직접 그립니다.

<table>
  <tr>
    <td width="50%" valign="top">
      <img src="docs/assets/team-soft.png" alt="Soft Mode Characters" width="100%" /><br/>
      <strong>Soft 모드 (기본)</strong> — 부드러운 조형과 역할별 개성 있는 눈빛
    </td>
    <td width="50%" valign="top">
      <img src="docs/assets/team-swift.png" alt="Swift Mode Characters" width="100%" /><br/>
      <strong>Swift 모드</strong> — Rust 특유의 빠르고 날렵한 속도감을 강조한 실루엣
    </td>
  </tr>
</table>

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
