//! What the recorded answers cannot show: races, cancellation, slow streams.
use futures_util::{FutureExt, StreamExt};
use openmausbot_runtime::{hub::*, replay::*, send::*};
use serde_json::json;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::time::Duration;

const LONG: Duration = Duration::from_secs(60);

fn drain(stream: &mut EventStream) -> Vec<String> {
    let mut out = vec![];
    while let Some(Some(f)) = tokio::task::unconstrained(stream.next()).now_or_never() {
        out.push(f.to_string());
    }
    out
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn a_thousand_simultaneous_resends_run_once() {
    let sequencer = SendSequencer::default();
    let runs = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let calls: Vec<_> = (0..1000)
        .map(|_| {
            let (sequencer, runs, gate) = (sequencer.clone(), runs.clone(), gate.clone());
            tokio::spawn(async move {
                let pending = sequencer.run(Some("k"), "f", {
                    let gate = gate.clone();
                    async move {
                        runs.fetch_add(1, Ordering::SeqCst);
                        let _ = gate.acquire_many(1000).await;
                        Ok(7)
                    }
                });
                gate.add_permits(1);
                pending.await
            })
        })
        .collect();
    for call in calls {
        assert_eq!(call.await.unwrap(), Ok(7));
    }
    assert_eq!(runs.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_caller_that_leaves_does_not_cancel_the_send() {
    let sequencer = SendSequencer::default();
    let gate = Arc::new(tokio::sync::Notify::new());
    let g = gate.clone();
    drop(sequencer.run(Some("k"), "f", async move {
        g.notified().await;
        Ok(1)
    }));
    let second = sequencer.run(Some("k"), "f", async { Ok(2) });
    gate.notify_one();
    assert_eq!(second.await, Ok(1));
}

#[tokio::test]
async fn a_panicking_send_frees_its_key() {
    let sequencer = SendSequencer::<u8>::default();
    let error = sequencer
        .run(Some("k"), "f", async { panic!("boom") })
        .await
        .unwrap_err();
    assert_eq!(error, SharedError::new(Some(500), "boom"));
    assert_eq!(sequencer.run(Some("k"), "f", async { Ok(2) }).await, Ok(2));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn a_stream_that_reconnects_during_broadcasts_misses_and_repeats_nothing() {
    let hub = EventHub::new("s", LONG);
    let writer = {
        let hub = hub.clone();
        tokio::spawn(async move {
            for n in 0..400 {
                hub.broadcast(Event::shared(json!({ "kind": "message", "n": n })));
                tokio::task::yield_now().await;
            }
        })
    };
    let (mut seen, mut cursor) = (vec![], 0u64);
    while cursor < 400 {
        let mut stream =
            hub.subscribe(Some(&format!("s:{cursor}")), None, ClientOptions::default());
        let hello = stream.next().await.unwrap();
        assert!(hello.contains("\"resumed\":true"), "{hello}");
        for _ in 0..3 {
            if cursor == 400 {
                break;
            }
            let frame = stream.next().await.unwrap();
            let id = frame.lines().next().unwrap();
            cursor = id.strip_prefix("id: s:").unwrap().parse().unwrap();
            seen.push(cursor);
        }
    }
    writer.await.unwrap();
    assert_eq!(seen, (1..=400).collect::<Vec<u64>>());
}

#[tokio::test]
async fn a_member_never_gets_an_admin_frame_live_or_on_replay() {
    let hub = EventHub::new("s", LONG);
    let member = || ClientOptions {
        admin: false,
        ..Default::default()
    };
    let mut live = hub.subscribe(None, None, member());
    for (n, m) in [
        MemberPayload::Withheld,
        MemberPayload::Other(json!({ "kind": "config", "configured": true })),
    ]
    .into_iter()
    .enumerate()
    {
        hub.broadcast(Event {
            payload: json!({ "kind": "config", "secret": n }),
            member: m,
            person: None,
            form: None,
        });
    }
    let mut replayed = hub.subscribe(Some("s:0"), None, member());
    for stream in [&mut live, &mut replayed] {
        let frames = drain(stream);
        assert_eq!(
            frames[1..],
            ["id: s:2\ndata: {\"kind\":\"config\",\"configured\":true,\"seq\":2}\n\n"]
        );
    }
}

#[tokio::test]
async fn an_audience_change_makes_members_load_a_snapshot() {
    let hub = EventHub::new("s", LONG);
    hub.broadcast(Event::shared(json!({ "kind": "message" })));
    hub.audience_changed();
    hub.broadcast(Event::shared(json!({ "kind": "message" })));
    let resumed = |cursor, member_viewer| {
        let options = ClientOptions {
            member_viewer,
            ..Default::default()
        };
        drain(&mut hub.subscribe(Some(cursor), None, options))[0].contains("\"resumed\":true")
    };
    assert!(!resumed("s:0", true));
    assert!(!resumed("s:1", true));
    assert!(resumed("s:2", true));
    assert!(resumed("s:0", false));
}

#[tokio::test]
async fn one_persons_frames_reach_only_their_streams() {
    let hub = EventHub::new("s", LONG);
    let who = |p: Option<&str>| ClientOptions {
        person: p.map(Into::into),
        ..Default::default()
    };
    let mut a = hub.subscribe(None, None, who(Some("a")));
    let mut b = hub.subscribe(None, None, who(Some("b")));
    let mut none = hub.subscribe(None, None, who(None));
    let mut event = Event::shared(json!({ "kind": "room" }));
    event.person = Some("a".into());
    hub.broadcast(event);
    assert_eq!(
        [&mut a, &mut b, &mut none].map(|s| drain(s).len()),
        [2, 1, 1]
    );
    assert_eq!(
        drain(&mut hub.subscribe(Some("s:0"), None, who(Some("b")))).len(),
        1
    );
}

#[tokio::test]
async fn a_slow_stream_loses_screens_then_is_cut_and_can_resume() {
    let hub = EventHub::new("s", LONG);
    let mut slow = hub.subscribe(None, None, ClientOptions::default());
    let big = "x".repeat(1024 * 1024);
    let send = |kind: &str| hub.broadcast(Event::shared(json!({ "kind": kind, "p": big })));
    send("screen");
    send("screen");
    assert_eq!(drain(&mut slow).len(), 2, "hello and the first screen");
    send("screen");
    assert_eq!(drain(&mut slow).len(), 1, "screens resume once it drained");
    for _ in 0..6 {
        send("message");
    }
    assert_eq!(hub.client_count(), 0);
    let frames = drain(&mut slow);
    assert!(slow.next().await.is_none(), "the stream ends");
    let last = frames.last().unwrap().lines().next().unwrap();
    let mut back = hub.subscribe(last.strip_prefix("id: "), None, ClientOptions::default());
    let replay = drain(&mut back);
    assert!(replay[0].contains("\"resumed\":true"));
    assert_eq!(
        frames.len() + replay.len() - 1,
        6,
        "every message arrived once"
    );
}

#[tokio::test(start_paused = true)]
async fn heartbeats_stop_when_the_session_ends_and_the_stream_leaves() {
    let hub = EventHub::new("s", HEARTBEAT);
    let live = Arc::new(AtomicBool::new(true));
    let check = live.clone();
    let mut stream = hub.subscribe(
        None,
        None,
        ClientOptions {
            live: Arc::new(move || check.load(Ordering::SeqCst)),
            ..Default::default()
        },
    );
    stream.next().await;
    assert_eq!(&*stream.next().await.unwrap(), HEARTBEAT_FRAME);
    live.store(false, Ordering::SeqCst);
    assert!(stream.next().await.is_none());
    assert_eq!(hub.client_count(), 0);
    drop(hub.subscribe(None, None, ClientOptions::default()));
    assert_eq!(hub.client_count(), 0);
}

#[test]
fn bounds_match_the_original() {
    assert_eq!((REPLAY_MAX_FRAMES, REPLAY_MAX_CHARS), (500, 8_000_000));
    assert_eq!(SSE_MAX_BUFFERED_BYTES, 4_194_304);
    assert_eq!(
        (StopReceipts::<u8>::KEEP_MS, StopReceipts::<u8>::MAX),
        (600_000, 1_000)
    );
}

#[tokio::test]
async fn a_filtered_stream_fails_closed_without_a_bot_roster() {
    struct CountingFilter {
        calls: Arc<AtomicUsize>,
    }
    impl FrameFilter for CountingFilter {
        fn filter(
            &mut self,
            lookup: &mut dyn FrameLookup,
            _stream_id: &str,
            _seq: u64,
            _payload: &serde_json::Value,
            default_frame: Option<&Arc<str>>,
        ) -> Option<Arc<str>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if lookup.bots().is_empty() {
                default_frame.cloned()
            } else {
                None
            }
        }
    }
    struct OneBotLookup {
        bots: Vec<serde_json::Map<String, serde_json::Value>>,
    }
    impl FrameLookup for OneBotLookup {
        fn bots(&self) -> &[serde_json::Map<String, serde_json::Value>] {
            &self.bots
        }
        fn fresh_bot(
            &mut self,
            _bot_id: &str,
        ) -> Option<serde_json::Map<String, serde_json::Value>> {
            None
        }
    }

    let hub = EventHub::new("s", LONG);
    let calls = Arc::new(AtomicUsize::new(0));
    let filtered_opts = |calls: &Arc<AtomicUsize>| ClientOptions {
        admin: false,
        member_viewer: true,
        filter: Some(Box::new(CountingFilter {
            calls: Arc::clone(calls),
        })),
        ..Default::default()
    };

    let mut admin = hub.subscribe(None, None, ClientOptions::default());
    let mut member = hub.subscribe(None, None, filtered_opts(&calls));
    let _ = drain(&mut admin);
    let _ = drain(&mut member);

    // Lookup-free `broadcast` and `send_bot` still reach unfiltered admin streams, while
    // filtered streams fail closed without ever invoking their filter against an empty roster.
    hub.broadcast(Event::shared(
        json!({ "kind": "message", "text": "secret" }),
    ));
    let mut bot_obj = serde_json::Map::new();
    bot_obj.insert("id".to_owned(), json!("hidden"));
    hub.send_bot(&["t1"], Some("t1"), &serde_json::Map::new(), |_| {
        bot_obj.clone()
    });
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(drain(&mut admin).len(), 2, "admin gets message + whole bot");
    assert!(
        drain(&mut member).is_empty(),
        "filtered stream receives nothing without a roster"
    );

    // Lookup-free `subscribe` fails closed on cursor resume and replays nothing.
    let mut no_lookup_replay = hub.subscribe(Some("s:0"), None, filtered_opts(&calls));
    let replay_frames = drain(&mut no_lookup_replay);
    assert_eq!(replay_frames.len(), 1);
    assert!(
        replay_frames[0].contains("\"resumed\":false"),
        "{replay_frames:?}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // With an explicit roster, `broadcast_with` and `subscribe_with` invoke the filter normally.
    let mut lookup = OneBotLookup {
        bots: vec![bot_obj],
    };
    hub.broadcast_with(
        Event::shared(json!({ "kind": "message", "text": "with-roster" })),
        &mut lookup,
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "both open filtered streams consulted"
    );
    assert!(
        drain(&mut member).is_empty(),
        "filter dropped frame using real roster"
    );

    let mut with_lookup_replay =
        hub.subscribe_with(Some("s:0"), None, filtered_opts(&calls), &mut lookup);
    let resumed_frames = drain(&mut with_lookup_replay);
    assert_eq!(resumed_frames.len(), 1);
    assert!(
        resumed_frames[0].contains("\"resumed\":true"),
        "{resumed_frames:?}"
    );
    assert!(calls.load(Ordering::SeqCst) > 2);
}
