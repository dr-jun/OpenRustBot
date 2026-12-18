<div align="center">

<img src="docs/assets/hero-banner.png" alt="OpenRustBot — 100% Pure Rust AI Agent OS" width="100%" />

<br />
<br />

# OpenRustBot

**100% 순수 Rust 기반 AI 에이전트 OS & 네이티브 GPU 데스크톱 앱.**  
**Zero Electron. Zero Node.js. Zero WebView. Zero JavaScript.**

[![Pure Rust](https://img.shields.io/badge/100%25%20Pure%20Rust-226k%20LOC%20%C2%B7%2013%20Crates-ea580c?style=for-the-badge&logo=rust&logoColor=white)](README.md#architecture)
[![Zero Electron](https://img.shields.io/badge/Runtime-Zero%20Electron%20%C2%B7%20Zero%20Node.js-0f172a?style=for-the-badge)](README.md#why-pure-rust)
[![GPU Native](https://img.shields.io/badge/Desktop%20UI-Metal%20%2F%20wgpu%20%C2%B7%20iced%200.14-2563eb?style=for-the-badge)](README.md#live-demo)
[![Tests](https://img.shields.io/badge/Tests-614%20Passed%20%C2%B7%200.0%25%20Fallback-10b981?style=for-the-badge)](docs/RELEASE-STATUS.md)
[![License: MIT](https://img.shields.io/badge/License-MIT-64748b?style=for-the-badge)](LICENSE)

<br />

[English](README.md) · **한국어**

</div>

---

## 핵심 특장점 (Why Pure Rust?)

대부분의 데스크톱 AI 에이전트 앱은 Electron(Chromium) + Node.js + 수백 MB의 `node_modules`를 함께 묶어 배포합니다. **OpenRustBot은 서버부터 GPU 데스크톱 GUI까지 100% 순수 Rust 단일 워크스페이스(13개 크레이트, 226,273줄)로 구현했습니다.**

| 지표 | **OpenRustBot (100% 순수 Rust)** | 일반 Electron + Node.js 에이전트 앱 |
| --- | --- | --- |
| **독립 서버 바이너리** | **`23 MB`** (동적 라이브러리 `libSystem`, `libiconv` 2종만 링크) | ~180–350 MB |
| **네이티브 GPU 데스크톱 앱** | **`12 MB`** (`iced 0.14` + macOS Metal `wgpu`) | ~220–300 MB |
| **서버 실측 유휴 메모리 (RSS)** | **`10.2 MB`** *(Apple Silicon 실측)* | ~120–250 MB |
| **데스크톱 앱 실측 메모리 (RSS)** | **`101.7 MB`** *(Metal Retina 실측)* | ~350–650 MB |
| **Node.js / Chromium 자식 프로세스** | **`0개`** (`pgrep -P` 검증 완료) | 4–8개 |
| **메모리 안전성** | 핵심 크레이트 `#![forbid(unsafe_code)]`, LTO 최적화 | GC 멈춤 및 런타임 브리지 |
| **검증 결과** | **614/614 테스트 통과 · HTTP 폴백 0.0% · 비밀 가리기 10,000/10,000** | — |

---

## 실제 구동 시연 캡처 (Live Retina Captures)

> 아래 화면은 모두 실제 Apple Silicon Mac에서 Zero-Node `openrustbot` 서버와 `openmausbot-desktop` Metal GPU 앱을 띄워 직접 캡처한 화면입니다.

### 1. 멀티 에이전트 채팅 · 도구 실행 · 내장 GPU 차트 · 승인 카드
<p align="center">
  <img src="docs/assets/demo-chat.png" alt="OpenRustBot Chat Demo" width="100%" />
</p>

### 2. Zero-WebView 순수 Rust HTML 앱 프레임 & SQL 워크벤치
<table>
  <tr>
    <td width="50%" valign="top">
      <img src="docs/assets/demo-apps-html.png" alt="Pure-Rust HTML Frame" width="100%" /><br/>
      <strong>순수 Rust HTML 인터랙티브 앱 프레임 (WebView 없음)</strong><br/>
      WebKit·Chromium·JS 실행 없이 HTML을 네이티브 GPU 위젯·표·차트로 직접 렌더링합니다.
    </td>
    <td width="50%" valign="top">
      <img src="docs/assets/demo-data-sql.png" alt="Native SQL Workbench" width="100%" /><br/>
      <strong>네이티브 데이터 시트 & SQL 워크벤치</strong><br/>
      SQL 에디터, 정렬·필터 그리드, 원클릭 7종 GPU 차트 시각화를 기본 내장합니다.
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <img src="docs/assets/demo-team-map.png" alt="Team Map" width="100%" /><br/>
      <strong>멀티 에이전트 팀 맵</strong><br/>
      봇별 작업 공간·SOUL 프로필·승인 등급(`full`/`ask`/`safe`)과 긴급 정지를 한눈에 제어합니다.
    </td>
    <td width="50%" valign="top">
      <img src="docs/assets/demo-settings.png" alt="13 Native Skins" width="100%" /><br/>
      <strong>13종 네이티브 스킨 (다크 7종 · 라이트 6종)</strong><br/>
      Midnight, Atelier, Foundry, Aurora 등 13개 테마를 지연 없이 즉시 전환합니다.
    </td>
  </tr>
</table>

---

## 빠른 시작 (Quick Start)

### 1) macOS Apple Silicon 릴리스 번들 실행
[GitHub Releases](https://github.com/dr-jun/OpenRustBot/releases)에서 `OpenRustBot-0.1.0-alpha-macos-arm64.app.zip`을 받아 압축을 푼 뒤 실행합니다.
- 초기 알파 서명 전 빌드이므로 첫 실행 시 `xattr -cr OpenRustBot.app` 실행 후 열어 주세요.

### 2) 소스에서 바로 빌드 & 실행 (Rust 1.97+)
```bash
git clone https://github.com/dr-jun/OpenRustBot.git
cd OpenRustBot
./scripts/run-demo.sh
```

상세 검증 결과와 `v0.1.0-alpha` 로드맵은 영문 [README.md](README.md) 및 [docs/RELEASE-STATUS.md](docs/RELEASE-STATUS.md)를 참고하세요.
