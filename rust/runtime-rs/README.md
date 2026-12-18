# openmausbot-runtime v0.1.0 — Slice 3 기초 (F07·F11·F13)

기준: OpenMausBot v0.1.177 `f02fb41`, 소스 실행 기준입니다. 패키지 앱(DMG)은 대조하지 않았습니다.

| 원본 | Rust | 기능 |
| --- | --- | --- |
| `server/send-idempotency.ts` | `src/send.rs` | F07 전송 중복 방지, F13 중지 중복 방지 |
| `server/host/sse-replay.ts`, `server/sse-fanout.ts#deliverSseFrame`, `server/index.ts#cursorSeq` | `src/replay.rs` | F11 재생 버퍼·커서·느린 연결 |
| `server/index.ts#broadcast`, `GET /api/events`, `server/host/bot-frames.ts`, `server/sse-fanout.ts#openSseHeartbeat` | `src/hub.rs` | F11 이벤트 버스 |
| JSON.stringify·Number·String.length | `src/js.rs` | 공통 |

## 실행
    cargo test
    node --experimental-strip-types oracle/record.mjs <원본 repo> evidence/06_runtime_oracle.jsonl
    cargo build --example events
    node oracle/http_parity.mjs <원본 repo> target/debug/examples/events evidence/07_http_parity.json
`http_parity.mjs`는 원본 repo의 `rust/launch-isolated-server.sh`를 임시 데이터·임의 포트로 띄웁니다.

## 연결 방법
`openmausbot-runtime = { path = "..." }` 뒤 `EventHub` 하나를 axum State로 공유하고 `hub::response(hub.subscribe(...))`를 반환합니다.
인증·세션 확인은 호출자가 하고 `ClientOptions { admin, person, member_viewer, live }`로 넘깁니다. 기본값은 관리자이므로 공개 경로에서 `Default`를 그대로 쓰지 마십시오.
상태를 바꾸는 경로가 Rust로 옮겨지기 전에는 프런트 도어의 `/api/events`를 이 구현으로 바꾸지 마십시오. 원본 이벤트가 화면에 오지 않습니다.

## 알려진 차이와 미구현
- `Connection: close`를 보낸 HTTP/1.1 클라이언트에게 원본은 `keep-alive`, Rust(hyper)는 `keep-alive, close`를 답합니다. keep-alive 클라이언트는 같습니다.
- Team Cloud의 사람별 프레임 재작성(`teamConfigFrame`·`memberFrame`·`teamOwners.reaches`)과 휴대폰 푸시는 없습니다.
- 대기 바이트는 hyper로 넘긴 뒤 세지 않습니다. 한계(4 MiB) 값은 같지만 실제 소켓에서 끊기는 시점은 다를 수 있습니다.
- 고립 서로게이트 문자열은 Rust 문자열이 담지 못해 제외했습니다.
- 턴 실행기, generation fence, AI 드라이버, 저장은 이 크레이트에 없습니다.
