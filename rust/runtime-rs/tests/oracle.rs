//! Replays the answers recorded from the original TypeScript modules.
use openmausbot_runtime::{hub::*, replay::*, send::*};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicI64, Ordering},
};
use std::time::Duration;
use tokio::sync::oneshot;

fn s<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str)
}
fn u(v: &Value, k: &str) -> usize {
    v[k].as_u64().unwrap() as usize
}

fn replay(i: &Value) -> Value {
    let mut b = ReplayBuffer::new(u(i, "maxFrames"), u(i, "maxChars"));
    if let Some(since) = i.get("since") {
        return json!(b.covers(since.as_u64().unwrap(), i["last"].as_u64().unwrap()));
    }
    i["pushes"].as_array().unwrap().iter().map(|p| {
        let text: Arc<str> = s(p, "text").unwrap().into();
        let seq = p["seq"].as_u64().unwrap();
        b.push(ReplayFrame { seq, kind: s(p, "kind").unwrap().into(), client_frame: match s(p, "client").unwrap() {
            "same" => Some(text.clone()), "other" => Some(s(p, "other").unwrap().into()), _ => None }, frame: Some(text), has_payload: true, person: None, form: None });
        json!({ "kept": b.iter().map(|e| json!([e.seq, e.frame.as_deref(), e.client_frame.as_deref()])).collect::<Vec<_>>(),
            "covers": (0..seq + 2).map(|n| b.covers(n, seq)).collect::<Vec<_>>() })
    }).collect()
}

fn delivery(i: &Value) -> Value {
    let mut bp = false;
    i.as_array().unwrap().iter().map(|st| {
        if st.get("drain").is_some() { bp = false; return json!({ "bp": bp }); }
        let r = deliver(&mut bp, u(st, "buffered"), s(st, "kind").unwrap(), || st["write"].as_bool());
        json!({ "r": match r { Delivery::Sent => "sent", Delivery::Dropped => "dropped", Delivery::Disconnected => "disconnected" }, "bp": bp })
    }).collect()
}

/// Every frame a fresh stream has queued.
fn drain(stream: &mut EventStream) -> Vec<String> {
    use futures_util::{FutureExt, StreamExt};
    let mut out = vec![];
    while let Some(Some(f)) = tokio::task::unconstrained(stream.next()).now_or_never() {
        out.push(f.to_string());
    }
    out
}

fn bot_frames(i: &Value) -> Value {
    let hub = EventHub::new("s", Duration::from_secs(60));
    let opts = |t| ClientOptions {
        thread_frames: t,
        ..Default::default()
    };
    i.as_array().unwrap().iter().map(|st| {
        let mut thread = hub.subscribe(None, None, opts(true));
        let mut whole = st["listeners"].as_bool().unwrap().then(|| hub.subscribe(None, None, opts(false)));
        hub.send_bot(&["t1", "t2"], s(st, "thread"), st["extra"].as_object().unwrap(), |only| {
            json!({ "id": "b1", "tasks": only.map_or(vec!["t1", "t2"], |t| vec![t]) }).as_object().unwrap().clone()
        });
        let data = |f: &String| f.split_once("data: ").unwrap().1.trim_end().to_owned();
        let a: Vec<_> = drain(&mut thread).iter().skip(1).map(data).collect();
        let b: Vec<_> = whole.as_mut().map(drain).unwrap_or_default().iter().skip(1).map(data).collect();
        let mut log: Vec<Value> = vec![];
        for d in &a { log.push(json!({ "data": d, "form": if d.contains("tasksPartial") { json!("thread") } else { Value::Null } })); }
        for d in &b { if !a.contains(d) { log.push(json!({ "data": d, "form": "whole" })); } }
        drop((thread, whole));
        let seq = hub.last_seq();
        let resumes = |t| (0..=seq).map(|n| drain(&mut hub.subscribe(Some(&format!("s:{n}")), None, opts(t)))[0].contains("\"resumed\":true")).collect::<Vec<_>>();
        let takes = [None, Some(FrameForm::Thread), Some(FrameForm::Whole)].into_iter().flat_map(|f| [true, false].map(|t| takes_frame(t, f))).collect::<Vec<_>>();
 json!({ "log": log, "seq": seq, "resumableWhole": resumes(false), "resumableThread": resumes(true),
            "takes": takes })
    }).collect()
}

async fn concurrent(unit: &str, i: &Value) -> Value {
    let now = Arc::new(AtomicI64::new(0));
    let clock = now.clone();
    let seqr = SendSequencer::<Value>::default();
    let rec = StopReceipts::<Value>::new(i["keepMs"].as_i64().unwrap(), u(i, "max"), move || {
        clock.load(Ordering::SeqCst)
    });
    let gates: Arc<Mutex<HashMap<u64, oneshot::Sender<bool>>>> = Arc::default();
    let started: Arc<Mutex<Vec<u64>>> = Arc::default();
    let results: Arc<Mutex<BTreeMap<u64, Value>>> = Arc::default();
    let mut out = vec![];
    for st in i["steps"].as_array().unwrap() {
        match s(st, "op").unwrap() {
            "call" => {
                let call = st["call"].as_u64().unwrap();
                let (g, sd, rs) = (gates.clone(), started.clone(), results.clone());
                let work = async move {
                    let (tx, rx) = oneshot::channel();
                    sd.lock().unwrap().push(call);
                    g.lock().unwrap().insert(call, tx);
                    if rx.await.unwrap() {
                        Ok(json!(call))
                    } else {
                        Err(SharedError::new(None, format!("lost {call}")))
                    }
                };
                use futures_util::FutureExt;
                let f = if unit == "sequencer" {
                    seqr.run(s(st, "key"), s(st, "fp").unwrap(), work).boxed()
                } else {
                    rec.run(s(st, "key"), work).boxed()
                };
                tokio::spawn(async move {
                    let r = match f.await {
                        Ok(v) => json!([call, "ok", v]),
                        Err(e) => json!([call, e.status, e.message]),
                    };
                    rs.lock().unwrap().insert(call, r);
                });
            }
            "settle" => {
                let _ = gates
                    .lock()
                    .unwrap()
                    .remove(&st["call"].as_u64().unwrap())
                    .unwrap()
                    .send(st["ok"].as_bool().unwrap());
            }
            _ => now.store(st["now"].as_i64().unwrap(), Ordering::SeqCst),
        }
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        out.push(json!({ "started": *started.lock().unwrap(), "results": results.lock().unwrap().values().collect::<Vec<_>>() }));
    }
    json!(out)
}

#[test]
fn matches_every_recorded_answer() {
    let text = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/evidence/06_runtime_oracle.jsonl"
    ))
    .unwrap();
    let mut lines = text.lines();
    let header: Value = serde_json::from_str(lines.next().unwrap()).unwrap();
    assert_eq!(header["commit"], "f02fb41cd399932ac4b070b76edc1eff50cdaa04");
    assert_eq!(header["dirty"], false);
    let (mut per, mut failed) = (BTreeMap::<String, u64>::new(), vec![]);
    for line in lines {
        let c: Value = serde_json::from_str(line).unwrap();
        let (i, unit) = (&c["input"], s(&c, "unit").unwrap());
        // A runtime per case: one case's idle streams cannot delay another's tasks.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let got = rt.block_on(async { match unit {
            "parse" => match parse_send_id(i.get("value")) {
                Ok(v) => json!({ "ok": v }),
                Err(e) => json!({ "error": e.message, "status": e.status }),
            },
            "stopId" => match parse_stop_id(i.get("value")) {
                StopId::Missing => json!({ "kind": "missing" }),
                StopId::Malformed => json!({ "kind": "malformed" }),
                StopId::Id(id) => json!({ "kind": "id", "id": id }),
            },
            "fingerprint" => json!(send_fingerprint(
                s(i, "text").unwrap(),
                s(i, "reply"),
                s(i, "mode")
            )),
            "match" => {
                let m = i["messages"].as_array().unwrap();
                match accepted_send_match(
                    m,
                    s(i, "sendId").unwrap(),
                    s(i, "text").unwrap(),
                    s(i, "reply"),
                    s(i, "mode"),
                ) {
                    AcceptedSend::None => json!({ "kind": "none" }),
                    AcceptedSend::Conflict => json!({ "kind": "conflict" }),
                    AcceptedSend::Match(x) => {
                        json!({ "kind": "match", "index": m.iter().position(|y| std::ptr::eq(x, y)) })
                    }
                }
            }
            "cursor" => json!(cursor_seq("abcd1234", s(i, "raw"))),
            "frame" => json!(event_frame(
                "abcd1234",
                i["seq"].as_u64().unwrap(),
                &serde_json::from_str(s(i, "raw").unwrap()).unwrap()
            )),
            "replay" => replay(i),
            "deliver" => delivery(i),
            "botFrames" => bot_frames(i),
            _ => concurrent(unit, i).await,
        } });
        *per.entry(unit.into()).or_default() += 1;
        if got != c["output"] {
            failed.push(format!(
                "{}\n in {i}\n want {}\n got  {got}",
                c["id"], c["output"]
            ));
        }
    }
    println!("{per:?}");
    assert!(
        failed.is_empty(),
        "{} differ:\n{}",
        failed.len(),
        failed
            .iter()
            .take(4)
            .map(|f| f.chars().take(1500).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    );
    assert_eq!(json!(per), header["perUnit"]);
}
