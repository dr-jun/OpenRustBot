//! Glue from the front door to `openmausbot-storage` (Slice 2 reads, `F04` and `F08`, plus A4b
//! unit 3 paired personal-server reads):
//!
//! - `GET /api/search` (`server/routes/threads.ts:513`)
//! - `GET /api/threads/{id}/messages` (`server/routes/threads.ts:149`)
//!
//! Both are answered from the data directory opened read-only (ADR-008). When Rust owns the data
//! directory (`owned::auth().is_some()`), every request passes `auth::gate` (`resolveRequestAuth`)
//! and personal-server visibility checks matching `server/index.ts:12565-12568`,
//! `server/host/visibility-host.ts:93-94`, and `server/routes/threads.ts:148-170, 513-562`,
//! re-issuing `Set-Cookie` on cookie responses (`200`, `400`, `404`). Any unported condition or
//! non-id path for a paired session returns `501` rather than proxying to the unshared fallback
//! original. When the original owns the directory, only owner reads are answered here and anything
//! unported proxies to the original.
//!
//! `RUST_ANYTHING_UNIT_OPENMAUSBOT_STORAGE=original` (the switch `rust-anything app wire` generates) and
//! `RUST_ANYTHING_UNIT_STORAGE=original` (the name the Checkpoint 2 hand-off gives it) both send the
//! unit back to the original.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use axum::body::{Body, Bytes};
use axum::extract::Request;
use axum::http::request::Parts;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use openmausbot_storage::StorageError;
use openmausbot_storage::db::MessageDb;
use openmausbot_storage::history::{DEFAULT_PAGE, History, PageSize, page_size};
use openmausbot_storage::js::js_trim;
use openmausbot_storage::registry::RegistryReader;
use openmausbot_storage::search::{ShownHit, search_for_viewer, search_limit};
use openrustbot_server::visibility::{Viewer, VisibleSet};
use serde_json::json;

use crate::auth::{self, GateOutcome, viewer_for_personal_auth};
use crate::original::{MAX_PROXY_BODY_BYTES, Original, peer_of};
use crate::{owned, owner};

/// What a route decided.
#[derive(Debug)]
enum Answer {
    Json(StatusCode, String),
    /// Not something this unit answers; the reason is for the log.
    Original(String),
}

/// `{ hits } satisfies SearchResponse`.
#[derive(serde::Serialize)]
struct SearchResponse<'a> {
    hits: &'a [ShownHit],
}

fn error(status: StatusCode, message: &str) -> Answer {
    Answer::Json(status, json!({ "error": message }).to_string())
}

impl From<StorageError> for Answer {
    fn from(error: StorageError) -> Self {
        // A row this port does not read exactly, or a file the original holds differently: the
        // original answers, and its answer is the reference either way.
        Answer::Original(error.to_string())
    }
}

/// The data directory as this unit holds it between requests.
struct Reader {
    data_dir: PathBuf,
    registry: RegistryReader,
    db: Option<(FileId, MessageDb)>,
}

#[derive(PartialEq, Eq, Clone, Copy)]
struct FileId {
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    #[cfg(not(unix))]
    len: u64,
}

fn file_id(path: &Path) -> std::io::Result<FileId> {
    let meta = std::fs::metadata(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(FileId {
            device: meta.dev(),
            inode: meta.ino(),
        })
    }
    #[cfg(not(unix))]
    Ok(FileId { len: meta.len() })
}

impl Reader {
    fn new(data_dir: &Path) -> Self {
        Self {
            data_dir: data_dir.to_path_buf(),
            registry: RegistryReader::new(data_dir),
            db: None,
        }
    }

    /// `messages.db`, opened again when the file is another one (a restore replaces it).
    fn open(&mut self) -> Result<(), StorageError> {
        let file = self.data_dir.join("messages.db");
        let id = file_id(&file)?;
        if !matches!(&self.db, Some((held, _)) if *held == id) {
            self.db = None;
            self.db = Some((id, MessageDb::open_read_only(&file)?));
        }
        Ok(())
    }

    fn search(&mut self, query: &str, viewer: &Viewer) -> Result<Answer, StorageError> {
        // `url.searchParams.get(name)`: the first value.
        let param = |name: &str| {
            url::form_urlencoded::parse(query.as_bytes())
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.into_owned())
        };
        let q = param("q").unwrap_or_default();
        let raw_limit = param("limit");
        // `url.searchParams.get("threadId")?.trim() || undefined`
        let thread_id = param("threadId")
            .map(|raw| js_trim(&raw).to_string())
            .filter(|id| !id.is_empty());

        {
            let registry = self.registry.current()?;
            let bots = registry.bots();
            let visible = VisibleSet::new(bots, viewer.clone());
            // `server/routes/threads.ts:518-520`: check scoped conversation existence and
            // visibility before scanning (or rejecting fractional limits).
            if let Some(ref tid) = thread_id
                && (!registry.has_thread(tid) || !visible.thread(tid, bots))
            {
                return Ok(error(StatusCode::NOT_FOUND, "no such conversation"));
            }
        }
        if js_trim(&q).is_empty() {
            return Ok(Answer::Json(StatusCode::OK, r#"{"hits":[]}"#.to_string()));
        }
        let Some(limit) = search_limit(raw_limit.as_deref()) else {
            return Ok(Answer::Original(
                "a search limit that is not a whole number".to_string(),
            ));
        };

        self.open()?;
        let registry = self.registry.current()?;
        let bots = registry.bots();
        let visible = VisibleSet::new(bots, viewer.clone());
        let Some((_, db)) = &self.db else {
            return Ok(Answer::Original("messages.db is not open".to_string()));
        };
        let history = History::new(db, &self.data_dir);
        Ok(
            match search_for_viewer(
                db,
                &history,
                registry,
                &q,
                limit,
                thread_id.as_deref(),
                visible.everything(),
                |tid| visible.thread(tid, bots),
            )? {
                None => error(StatusCode::NOT_FOUND, "no such conversation"),
                // Serialized as it is: a snippet cut through a surrogate pair has no
                // `serde_json::Value` form.
                Some(hits) => match serde_json::to_string(&SearchResponse { hits: &hits }) {
                    Ok(body) => Answer::Json(StatusCode::OK, body),
                    Err(error) => Answer::Original(format!("the hits did not serialize: {error}")),
                },
            },
        )
    }

    fn messages(
        &mut self,
        thread_id: &str,
        query: &str,
        viewer: &Viewer,
    ) -> Result<Answer, StorageError> {
        let param = |name: &str| {
            url::form_urlencoded::parse(query.as_bytes())
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.into_owned())
        };
        let registry = self.registry.current()?;
        let bots = registry.bots();
        let visible = VisibleSet::new(bots, viewer.clone());
        // Gate-to-route visibility check (`server/index.ts:12565-12568`,
        // `server/host/visibility-host.ts:93-94`) followed by route existence check
        // (`server/routes/threads.ts:151-153`): a hidden bot's thread and a nonexistent thread
        // both fail with 404 "no such conversation" before query validation.
        if !visible.thread_subject_visible(thread_id, bots) || !registry.has_thread(thread_id) {
            return Ok(error(StatusCode::NOT_FOUND, "no such conversation"));
        }
        let limit = match page_size(param("limit").as_deref()) {
            PageSize::Invalid => {
                return Ok(error(
                    StatusCode::BAD_REQUEST,
                    "limit must be a non-negative whole number",
                ));
            }
            PageSize::Absent => DEFAULT_PAGE,
            PageSize::Size(size) => size,
        };
        // An empty `before=` or `around=` is falsy in the original: the same as none.
        let before = param("before").filter(|id| !id.is_empty());
        let around = param("around").filter(|id| !id.is_empty());
        if before.is_some() && around.is_some() {
            return Ok(error(
                StatusCode::BAD_REQUEST,
                "before and around cannot be combined",
            ));
        }

        self.open()?;
        let Some((_, db)) = &self.db else {
            return Ok(Answer::Original("messages.db is not open".to_string()));
        };
        let history = History::new(db, &self.data_dir);
        let page = if let Some(around) = around {
            history.around(thread_id, &around, limit)?
        } else if let Some(before) = before {
            // An unknown cursor must not answer with the newest page: the client would paginate in a circle.
            history.before(thread_id, &before, limit)?
        } else {
            Some(history.tail(thread_id, limit)?)
        };
        let Some(page) = page else {
            return Ok(error(StatusCode::NOT_FOUND, "no such message"));
        };
        Ok(match serde_json::to_string(&page.into_wire()?) {
            Ok(body) => Answer::Json(StatusCode::OK, body),
            Err(error) => Answer::Original(format!("the page did not serialize: {error}")),
        })
    }
}

fn reader(data_dir: &Path) -> &'static Mutex<Reader> {
    static READER: OnceLock<Mutex<Reader>> = OnceLock::new();
    READER.get_or_init(|| Mutex::new(Reader::new(data_dir)))
}

/// Whether this deployment is one the unit answers for at all: checked once, at the first request.
fn personal_place(data_dir: &Path) -> bool {
    static PERSONAL: OnceLock<bool> = OnceLock::new();
    *PERSONAL.get_or_init(|| {
        owner::personal_place(
            |name| std::env::var(name).ok(),
            std::env::vars_os().filter_map(|(name, _)| name.into_string().ok()),
        ) && !owner::marked_cloud_home(data_dir)
            && !std::env::var_os("HOME")
                .is_some_and(|home| owner::marked_cloud_home(Path::new(&home)))
    })
}

fn sent_to_original() -> bool {
    std::env::var("RUST_ANYTHING_UNIT_STORAGE").is_ok_and(|value| value == "original")
}

/// `^[\w-]+$`: the thread id of the original's route pattern, matched on the path as sent.
fn is_route_id(segment: &str) -> bool {
    !segment.is_empty()
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Storage routes opened for paired personal-server sessions (A4b unit 3); every other route stays
/// on the `501` policy so ownership is never expanded implicitly.
fn paired_session_route_allowed(route: &str) -> bool {
    matches!(route, "GET /api/search" | "GET /api/threads/{id}/messages")
}

/// `json(res, status, body)` of the original: `content-type: application/json`, optional
/// `set-cookie` re-issue for cookie sessions, and a body sent in chunks, so no `Content-Length`.
fn json_response(status: StatusCode, body: String, set_cookie: Option<&str>) -> Response {
    let chunks =
        futures_util::stream::once(
            async move { Ok::<_, std::convert::Infallible>(Bytes::from(body)) },
        );
    let mut builder = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(cookie) = set_cookie
        && let Ok(value) = HeaderValue::from_str(cookie)
    {
        builder = builder.header(header::SET_COOKIE, value);
    }
    builder
        .body(Body::from_stream(chunks))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn to_original(original: &Original, parts: Parts, body: Body) -> Response {
    let Ok(body) = axum::body::to_bytes(body, MAX_PROXY_BODY_BYTES).await else {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            "front door: request body exceeds proxy limit",
        )
            .into_response();
    };
    let target = parts
        .uri
        .path_and_query()
        .map_or("/", |p| p.as_str())
        .to_string();
    let peer = peer_of(&parts);
    original
        .answer(parts.method, &target, &parts.headers, body, peer)
        .await
}

/// `route` is the route as wired (`GET /api/search`); `normalized_path` and `normalized_query`
/// come from `auth_rs::parse_request_url` matching `new URL(req.url, base)` of `server/index.ts`.
pub async fn handle(
    route: &str,
    normalized_path: &str,
    normalized_query: &str,
    req: Request,
) -> Response {
    let Some(original) = Original::current() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "front door: the server is still starting",
        )
            .into_response();
    };
    let (parts, body) = req.into_parts();
    let data_dir = original.data_dir().to_path_buf();
    let (viewer, reissued_cookie, is_paired_session) =
        if let Some(outcome) = auth::gate(&parts, peer_of(&parts)) {
            match outcome {
                GateOutcome::Refused(response) => return response,
                GateOutcome::Allowed {
                    auth: auth @ auth_rs::RequestAuth::Session { .. },
                    reissued_cookie,
                } => {
                    if let Some(refused) = owned::check_move_freeze_response(
                        &auth,
                        parts.method.as_str(),
                        normalized_path,
                        reissued_cookie.as_deref(),
                    ) {
                        return refused;
                    }
                    if !paired_session_route_allowed(route) {
                        return owned::not_ported(&format!("{route} for a paired session (A4b)"));
                    }
                    (viewer_for_personal_auth(&auth), reissued_cookie, true)
                }
                GateOutcome::Allowed {
                    auth: auth @ auth_rs::RequestAuth::Loopback { .. },
                    reissued_cookie,
                } => {
                    if let Some(refused) = owned::check_move_freeze_response(
                        &auth,
                        parts.method.as_str(),
                        normalized_path,
                        reissued_cookie.as_deref(),
                    ) {
                        return refused;
                    }
                    (Viewer::All, reissued_cookie, false)
                }
            }
        } else if sent_to_original()
            || !personal_place(&data_dir)
            || !owner::owner_read(&parts, peer_of(&parts))
        {
            return to_original(original, parts, body).await;
        } else {
            (Viewer::All, None, false)
        };

    let search = route == "GET /api/search";
    let query = normalized_query.to_string();
    // The URL-normalized path before any percent-decoding: matches `server/routes/threads.ts`.
    let thread_id = normalized_path
        .strip_prefix("/api/threads/")
        .and_then(|rest| rest.strip_suffix("/messages"))
        .unwrap_or_default()
        .to_string();
    if !search && !is_route_id(&thread_id) {
        if is_paired_session {
            return owned::not_ported(&format!(
                "{} {} for a paired session (A4b)",
                parts.method, normalized_path
            ));
        }
        return to_original(original, parts, body).await;
    }

    let answered = tokio::task::spawn_blocking(move || {
        let mut reader = match reader(&data_dir).lock() {
            Ok(reader) => reader,
            // A panic while the lock was held leaves nothing half-written: the reader only reads.
            Err(poisoned) => poisoned.into_inner(),
        };
        let answer = if search {
            reader.search(&query, &viewer)
        } else {
            reader.messages(&thread_id, &query, &viewer)
        };
        answer.unwrap_or_else(Answer::from)
    })
    .await;
    match answered {
        Ok(Answer::Json(status, body)) => json_response(status, body, reissued_cookie.as_deref()),
        Ok(Answer::Original(reason)) if is_paired_session => {
            owned::not_ported(&format!("{route} for a paired session: {reason}"))
        }
        Ok(Answer::Original(reason)) => {
            eprintln!("front door: {route} goes to the original: {reason}");
            to_original(original, parts, body).await
        }
        Err(error) if is_paired_session => owned::not_ported(&format!(
            "{route} for a paired session: the reader stopped: {error}"
        )),
        Err(error) => {
            eprintln!("front door: {route} goes to the original: the reader stopped: {error}");
            to_original(original, parts, body).await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openmausbot_storage::message::Message;
    use serde_json::Value;

    fn seed_place() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "orb-storage-unit3-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let bots = json!([
            {
                "id": "b-pub",
                "name": "Public Bot",
                "threadId": "t-pub",
                "visibility": "everyone",
                "tasks": [
                    { "threadId": "t-pub", "title": "Public Main" },
                    { "threadId": "t-pub-side", "title": "Public Side" }
                ]
            },
            {
                "id": "b-adm",
                "name": "Admin Bot",
                "threadId": "t-adm",
                "visibility": "admins",
                "tasks": [
                    { "threadId": "t-adm", "title": "Admin Main" },
                    { "threadId": "t-adm-side", "title": "Admin Side" }
                ]
            },
            {
                "id": "b-marker",
                "name": "Marker Bot",
                "threadId": "t-marker",
                "visibility": { "$undefined": true },
                "tasks": [{ "threadId": "t-marker", "title": "Marker Main" }]
            },
            {
                "id": "b-people",
                "name": "People Bot",
                "threadId": "t-people",
                "visibility": { "people": ["ada@example.test"] },
                "tasks": [{ "threadId": "t-people", "title": "People Main" }]
            }
        ]);
        std::fs::write(dir.join("bots.json"), bots.to_string()).unwrap();

        let db = MessageDb::open(dir.join("messages.db")).unwrap();
        let insert =
            |thread: &str, id: &str, at: i64, role: &str, text: &str, parent: Option<&str>| {
                let raw = json!({
                    "id": id,
                    "at": at,
                    "role": role,
                    "kind": "text",
                    "text": text,
                    "parentId": parent,
                })
                .to_string();
                db.append_message(thread, &Message::from_stored(raw).unwrap())
                    .unwrap();
            };
        insert("t-pub", "p1", 100, "user", "시작 🚇 서울역 안내", None);
        insert("t-pub", "p2", 110, "bot", "서울역 두번째 답", Some("p1"));
        insert("t-pub", "p3", 120, "user", "강남역 세번째 줄", Some("p2"));
        insert("t-pub-side", "ps1", 125, "user", "보조 스레드 서울역", None);
        // Seed newer hidden hits after visible hits so limit=1 search tests over-fetching.
        for i in 0..4_i64 {
            let id = format!("a{i}");
            let parent = if i == 0 {
                None
            } else {
                Some(format!("a{}", i - 1))
            };
            insert(
                "t-adm",
                &id,
                200 + i * 10,
                "user",
                &format!("비밀 🚇 서울역 문서 {i}"),
                parent.as_deref(),
            );
        }
        insert("t-adm-side", "as1", 300, "user", "숨은 보조 서울역", None);
        insert("t-marker", "mk1", 310, "user", "표식 서울역 비밀", None);
        insert("t-people", "hr1", 320, "user", "인사팀 서울역 급여", None);
        dir
    }

    fn parse_json(answer: Answer) -> (StatusCode, Value) {
        match answer {
            Answer::Json(status, body) => (status, serde_json::from_str(&body).unwrap()),
            Answer::Original(reason) => panic!("unexpected Original({reason})"),
        }
    }

    #[test]
    fn a_thread_id_is_what_the_originals_pattern_matches() {
        for id in [
            "31cfb6e1-bfda-4b05-93b8-953a24e8ba58",
            "THREAD_ID",
            "a",
            "slice2-missing",
        ] {
            assert!(is_route_id(id), "{id}");
        }
        for id in ["", "a%20b", "a.b", "a b", "스레드", "a/b"] {
            assert!(!is_route_id(id), "{id}");
        }
    }

    #[test]
    fn paired_session_allowlist_opens_only_search_and_thread_messages() {
        assert!(paired_session_route_allowed("GET /api/search"));
        assert!(paired_session_route_allowed(
            "GET /api/threads/{id}/messages"
        ));
        for blocked in [
            "GET /api/threads/{id}/export",
            "GET /api/notifications",
            "POST /api/bots",
            "GET /api/events",
        ] {
            assert!(!paired_session_route_allowed(blocked), "{blocked}");
        }
    }

    #[test]
    fn json_response_attaches_reissued_cookie_on_200_400_and_404() {
        for status in [
            StatusCode::OK,
            StatusCode::BAD_REQUEST,
            StatusCode::NOT_FOUND,
        ] {
            let res = json_response(status, "{}".to_owned(), Some("omb_session=tok; Path=/"));
            assert_eq!(res.status(), status);
            assert_eq!(
                res.headers().get(header::SET_COOKIE).unwrap(),
                "omb_session=tok; Path=/"
            );
        }
        let plain = json_response(StatusCode::OK, "{}".to_owned(), None);
        assert!(plain.headers().get(header::SET_COOKIE).is_none());
    }

    #[test]
    fn thread_messages_match_visibility_and_error_precedence() {
        let dir = seed_place();
        let before_bots = std::fs::read(dir.join("bots.json")).unwrap();
        let mut reader = Reader::new(&dir);
        let admin = Viewer::All;
        let anon = Viewer::Member { email: None };
        let ada = Viewer::Member {
            email: Some("ada@example.test".to_owned()),
        };

        // Visible thread: exact error order (400 limit -> 400 before+around -> 404 no such message).
        for viewer in [&admin, &anon] {
            let (st, body) = parse_json(
                reader
                    .messages("t-pub", "limit=abc&before=x&around=y", viewer)
                    .unwrap(),
            );
            assert_eq!(st, StatusCode::BAD_REQUEST);
            assert_eq!(
                body,
                json!({ "error": "limit must be a non-negative whole number" })
            );

            let (st, body) = parse_json(
                reader
                    .messages("t-pub", "before=missing&around=missing", viewer)
                    .unwrap(),
            );
            assert_eq!(st, StatusCode::BAD_REQUEST);
            assert_eq!(
                body,
                json!({ "error": "before and around cannot be combined" })
            );

            let (st, body) =
                parse_json(reader.messages("t-pub", "before=missing", viewer).unwrap());
            assert_eq!(st, StatusCode::NOT_FOUND);
            assert_eq!(body, json!({ "error": "no such message" }));

            let (st, body) =
                parse_json(reader.messages("t-pub", "around=missing", viewer).unwrap());
            assert_eq!(st, StatusCode::NOT_FOUND);
            assert_eq!(body, json!({ "error": "no such message" }));

            let (st, body) = parse_json(reader.messages("t-pub", "limit=1", viewer).unwrap());
            assert_eq!(st, StatusCode::OK);
            assert_eq!(body["messages"].as_array().unwrap().len(), 1);
            assert_eq!(body["messages"][0]["id"], json!("p3"));
            assert_eq!(body["hasMore"], json!(true));

            let (st, body) = parse_json(
                reader
                    .messages("t-pub", "before=p3&limit=1", viewer)
                    .unwrap(),
            );
            assert_eq!(st, StatusCode::OK);
            assert_eq!(body["messages"][0]["id"], json!("p2"));
            assert_eq!(body["hasMore"], json!(true));

            let (st, body) = parse_json(
                reader
                    .messages("t-pub", "around=p2&limit=2", viewer)
                    .unwrap(),
            );
            assert_eq!(st, StatusCode::OK);
            assert_eq!(body["messages"].as_array().unwrap().len(), 2);
        }

        // Hidden threads (admins, secondary task, `{"$undefined": true}`, non-matching people) and
        // nonexistent threads answer identically with 404 "no such conversation" BEFORE limit/before+around.
        for hidden in ["t-adm", "t-adm-side", "t-marker", "t-people", "t-missing"] {
            for query in ["", "limit=-1", "before=a&around=b", "before=missing"] {
                let (st, body) = parse_json(reader.messages(hidden, query, &anon).unwrap());
                assert_eq!(st, StatusCode::NOT_FOUND, "{hidden}?{query}");
                assert_eq!(body, json!({ "error": "no such conversation" }));
            }
        }
        // Admin reads all hidden threads; Ada reads `t-people` but still gets 404 on `t-adm` and `t-marker`.
        for tid in ["t-adm", "t-adm-side", "t-marker", "t-people"] {
            let (st, _) = parse_json(reader.messages(tid, "", &admin).unwrap());
            assert_eq!(st, StatusCode::OK, "admin {tid}");
        }
        assert_eq!(
            parse_json(reader.messages("t-people", "", &ada).unwrap()).0,
            StatusCode::OK
        );
        assert_eq!(
            parse_json(reader.messages("t-adm", "limit=-1", &ada).unwrap()).0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            parse_json(reader.messages("t-marker", "limit=-1", &ada).unwrap()).0,
            StatusCode::NOT_FOUND
        );

        assert_eq!(std::fs::read(dir.join("bots.json")).unwrap(), before_bots);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn search_filters_hidden_bots_overfetches_and_preserves_korean_utf16_offsets() {
        let dir = seed_place();
        let before_bots = std::fs::read(dir.join("bots.json")).unwrap();
        let mut reader = Reader::new(&dir);
        let admin = Viewer::All;
        let anon = Viewer::Member { email: None };
        let ada = Viewer::Member {
            email: Some("ada@example.test".to_owned()),
        };

        // Korean substring + UTF-16 offset after 2-unit emoji 🚇:
        // "시작 🚇 서울역 안내": '시'(0) '작'(1) ' '(2) '🚇'(3..5) ' '(5) '서'(6) '울'(7) '역'(8) -> start 7, len 2.
        let (st, body) = parse_json(
            reader
                .search("q=%EC%9A%B8%EC%97%AD&threadId=%20t-pub%20", &anon)
                .unwrap(),
        );
        assert_eq!(st, StatusCode::OK);
        let hits = body["hits"].as_array().unwrap();
        assert_eq!(hits.len(), 2);
        let p1 = hits.iter().find(|h| h["messageId"] == "p1").unwrap();
        assert_eq!(p1["matchStart"], json!(7));
        assert_eq!(p1["matchLength"], json!(2));

        // Over-fetch: 7 hidden hits are newer than visible hits; with limit=1, anon still gets the
        // newest visible hit (`ps1`) instead of `[]`, while admin gets the newest overall (`hr1`).
        let (st, anon_lim1) = parse_json(
            reader
                .search("q=%EC%9A%B8%EC%97%AD&limit=1", &anon)
                .unwrap(),
        );
        assert_eq!(st, StatusCode::OK);
        assert_eq!(anon_lim1["hits"].as_array().unwrap().len(), 1);
        assert_eq!(anon_lim1["hits"][0]["threadId"], json!("t-pub-side"));

        let (st, admin_lim1) = parse_json(
            reader
                .search("q=%EC%9A%B8%EC%97%AD&limit=1", &admin)
                .unwrap(),
        );
        assert_eq!(st, StatusCode::OK);
        assert_eq!(admin_lim1["hits"][0]["threadId"], json!("t-people"));

        // Hidden-only text is excluded from anon, visible to admin, and scoped threadId returns 404
        // (even on empty q or fractional limit=2.5).
        let (st, body) = parse_json(reader.search("q=%EB%B9%84%EB%B0%80", &anon).unwrap());
        assert_eq!(st, StatusCode::OK);
        assert!(body["hits"].as_array().unwrap().is_empty());

        for tid in ["t-adm", "t-adm-side", "t-marker", "t-people", "t-missing"] {
            for query in [
                format!("q=%EC%9A%B8%EC%97%AD&threadId={tid}"),
                format!("q=&threadId={tid}"),
                format!("q=%EC%9A%B8%EC%97%AD&limit=2.5&threadId={tid}"),
            ] {
                let (st, body) = parse_json(reader.search(&query, &anon).unwrap());
                assert_eq!(st, StatusCode::NOT_FOUND, "{query}");
                assert_eq!(body, json!({ "error": "no such conversation" }));
            }
        }

        // Ada sees `t-people` in search and scoped search, never `t-adm` or `t-marker`.
        let (st, ada_hr) = parse_json(reader.search("q=%EA%B8%89%EC%97%AC", &ada).unwrap());
        assert_eq!(st, StatusCode::OK);
        assert_eq!(ada_hr["hits"].as_array().unwrap().len(), 1);
        assert_eq!(ada_hr["hits"][0]["threadId"], json!("t-people"));

        // Fractional limit on non-empty query without hidden/missing threadId falls back / 501.
        assert!(matches!(
            reader
                .search("q=%EC%9A%B8%EC%97%AD&limit=2.5", &anon)
                .unwrap(),
            Answer::Original(_)
        ));

        assert_eq!(std::fs::read(dir.join("bots.json")).unwrap(), before_bots);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
