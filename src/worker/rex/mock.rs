//! A made-up local Rex on `rex::testing::MockServer`, for the Api
//! backend's tests and its follower's. It
//! answers from a world in `scripts/fake-rex`'s shape, so one world can be
//! read by both followers: `{"host_id", "instance_id", "sessions":
//! [{"session_id", "label", "windows": [{"window_id", "label", "blocks":
//! [{"block_id", "label", "cwd", "process", "pid", "records", "screen"}]}]}]}`.
//! Opening a session or a pane adds one, running an idle agent; closing a
//! pane takes it out. What's pasted goes in "pasted", the key events sent
//! in "keys", what's written in "written". A reply holds at most
//! "reply_cap" bytes (Rex's 1 MiB unless the world says less), as Rex's
//! `format` and `blob_read` do. Reads that fail alone, as fake-rex's:
//! "fail_view" and "fail_status", each true or a list of the session or
//! block ids.
//! A test scripts anything else with `server.on`, which replaces a method.

use ::rex::ErrorCode;
use ::rex::testing::{MockServer, MockStream};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use tokio::sync::mpsc;

use crate::mirror::TERMINAL;

#[derive(Clone)]
pub(crate) struct MockRex {
    pub server: MockServer,
    /// Keeps a strong reference to `server` so the `data.connect` handler can
    /// hold a `Weak<MockServer>` instead of a strong clone (preventing an Arc
    /// cycle that would keep `MockServer`'s Unix socket alive after `drop(m)`).
    server_ref: Arc<MockServer>,
    pub world: Arc<Mutex<Value>>,
    attached: Arc<Mutex<BTreeMap<String, usize>>>,
    streams: Arc<Mutex<Vec<(String, String, MockStream)>>>,
    stream_rx: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<MockStream>>>,
    stream_tx: mpsc::UnboundedSender<MockStream>,
}

fn err(code: ErrorCode, status: u16, message: &str) -> ::rex::ApiError {
    ::rex::ApiError { code, status, message: message.to_string() }
}

/// Whether `key` in the world fails the read of `id`: true, or a list holding it.
fn faulty(w: &Value, key: &str, id: &str) -> bool {
    match &w[key] {
        Value::Bool(b) => *b,
        Value::Array(a) => a.iter().any(|v| v.as_str() == Some(id)),
        _ => false,
    }
}

/// The longest prefix of `s` at most `n` bytes long that ends on a character.
fn floor_char(s: &str, n: usize) -> usize {
    let mut n = n.min(s.len());
    while !s.is_char_boundary(n) {
        n -= 1;
    }
    n
}

/// Append `item` to the array at `v`, making it one first.
fn push(v: &mut Value, item: Value) {
    match v.as_array_mut() {
        Some(a) => a.push(item),
        None => *v = json!([item]),
    }
}

fn blocks_of(s: &Value) -> impl Iterator<Item = &Value> {
    s["windows"].as_array().into_iter().flatten().flat_map(|w| w["blocks"].as_array().into_iter().flatten())
}

fn block_mut<'a>(w: &'a mut Value, session: &str, block: &str) -> Option<&'a mut Value> {
    w["sessions"]
        .as_array_mut()?
        .iter_mut()
        .filter(|s| s["session_id"] == session)
        .flat_map(|s| s["windows"].as_array_mut().into_iter().flatten())
        .flat_map(|w| w["blocks"].as_array_mut().into_iter().flatten())
        .find(|b| b["block_id"] == block)
}

/// A new pane running an idle agent, as fake-rex's `pane_json`.
fn pane(block: &str, label: &str, cwd: &str, argv: &Value) -> Value {
    json!({ "block_id": block, "label": label, "cwd": cwd, "process": "claude", "argv": argv, "records": [{ "state": "idle", "app": "claude-code", "updated_at": "2026-12-13T00:00:00Z" }] })
}

impl MockRex {
    pub async fn start(world: Value) -> MockRex {
        let (stream_tx, stream_rx) = mpsc::unbounded_channel();
        let server = MockServer::start().await;
        let server_ref = Arc::new(server.clone());
        let m = MockRex {
            server,
            server_ref,
            world: Arc::new(Mutex::new(world)),
            attached: Arc::new(Mutex::new(BTreeMap::new())),
            streams: Arc::new(Mutex::new(Vec::new())),
            stream_rx: Arc::new(tokio::sync::Mutex::new(stream_rx)),
            stream_tx,
        };
        m.script();
        m
    }

    /// Sessions currently attached via `session.attach` (never `session.attach_all`).
    pub fn attached_sessions(&self) -> BTreeSet<String> {
        self.attached.lock().unwrap().keys().cloned().collect()
    }

    /// Wait for the next `rex.data.terminal.v1` stream created by `data.connect`.
    pub async fn next_terminal_stream(&self) -> MockStream {
        self.stream_rx.lock().await.recv().await.expect("mock terminal stream channel closed")
    }

    /// Every `(session_id, block_id, MockStream)` created by `data.connect` so far.
    #[allow(dead_code)]
    pub fn terminal_streams(&self) -> Vec<(String, String, MockStream)> {
        self.streams.lock().unwrap().clone()
    }

    /// The world now.
    pub fn read(&self) -> Value {
        self.world.lock().unwrap().clone()
    }

    pub fn edit(&self, f: impl FnOnce(&mut Value)) {
        f(&mut self.world.lock().unwrap());
    }

    /// Every pane's id, in order.
    pub fn blocks(&self) -> Vec<String> {
        let w = self.read();
        w["sessions"].as_array().into_iter().flatten().flat_map(blocks_of).filter_map(|b| b["block_id"].as_str().map(str::to_string)).collect()
    }

    /// The calls of `method` received so far, with their arguments.
    pub fn calls(&self, method: &str) -> Vec<Value> {
        self.server.requests().into_iter().filter(|r| r.method == method).map(|r| r.payload).collect()
    }

    /// Answer `method` from the world: `f` gets the world and the request's arguments.
    fn on(&self, method: &str, f: impl Fn(&mut Value, &Value) -> Result<Value, ::rex::ApiError> + Send + Sync + 'static) {
        let world = self.world.clone();
        self.server.on(method, move |p| f(&mut world.lock().unwrap(), &p));
    }

    /// A block method, `com.superlogical.terminal.<short>`, on a block of the world.
    fn on_block(&self, short: &str, f: impl Fn(&mut Value, &str, &Value) -> Result<Value, ::rex::ApiError> + Send + Sync + 'static) {
        self.on(&format!("{TERMINAL}.{short}"), move |w, p| {
            let (s, b) = (p["session_id"].as_str().unwrap_or_default().to_string(), p["block_id"].as_str().unwrap_or_default().to_string());
            let faults = w.clone();
            match block_mut(w, &s, &b) {
                Some(block) => f(block, &b, &faults).map(|v| if v.is_null() { json!({}) } else { v }),
                None => Err(err(ErrorCode::NotFound, 404, "no such block")),
            }
        });
    }

    fn script(&self) {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let n = || NEXT.fetch_add(1, Ordering::Relaxed);
        self.on("server.status", |w, _| Ok(json!({ "host_id": w["host_id"].as_str().unwrap_or("mock-host"), "instance_id": w["instance_id"].as_str().unwrap_or("mock-boot-1") })));
        let list = |w: &mut Value, _: &Value| {
            Ok(json!({ "sessions": w["sessions"].as_array().into_iter().flatten().map(|s| json!({ "session_id": s["session_id"], "label": s["label"] })).collect::<Vec<_>>() }))
        };
        self.on("session.list", list);
        self.on("session.attach_all", list);
        {
            let attached = self.attached.clone();
            self.on("session.attach", move |w, p| {
                let sid = p["session_id"].as_str().unwrap_or_default().to_string();
                let s = w["sessions"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|s| s["session_id"] == sid.as_str())
                    .ok_or_else(|| err(ErrorCode::SessionNotFound, 404, "no such session"))?;
                let windows: Vec<Value> = s["windows"].as_array().into_iter().flatten().map(|w| json!({ "window_id": w["window_id"], "label": w["label"] })).collect();
                *attached.lock().unwrap().entry(sid).or_insert(0) += 1;
                Ok(json!({
                    "client_id": "client:mock",
                    "view": {
                        "label": s["label"],
                        "active_window_id": windows.first().map(|w| w["window_id"].clone()),
                        "windows": windows,
                    }
                }))
            });
        }
        {
            let attached = self.attached.clone();
            self.on("session.detach", move |_w, p| {
                let sid = p["session_id"].as_str().unwrap_or_default();
                let mut map = attached.lock().unwrap();
                if let Some(n) = map.get_mut(sid) {
                    *n = n.saturating_sub(1);
                    if *n == 0 {
                        map.remove(sid);
                    }
                }
                Ok(json!({}))
            });
        }
        {
            let attached = self.attached.clone();
            self.on("session.list_clients", move |w, p| {
                let sid = p["session_id"].as_str().unwrap_or_default();
                if !w["sessions"].as_array().into_iter().flatten().any(|s| s["session_id"] == sid) {
                    return Err(err(ErrorCode::SessionNotFound, 404, "no such session"));
                }
                let count = attached.lock().unwrap().get(sid).copied().unwrap_or(0);
                let clients: Vec<Value> =
                    (0..count).map(|i| json!({ "client_id": format!("client:mock-{i}"), "info": { "name": "wheelhouse-worker", "kind": "wheelhouse" } })).collect();
                Ok(json!({ "clients": clients }))
            });
        }
        {
            let attached = self.attached.clone();
            let server_weak: Weak<MockServer> = Arc::downgrade(&self.server_ref);
            let streams = self.streams.clone();
            let stream_tx = self.stream_tx.clone();
            self.on("data.connect", move |w, p| {
                let sid = p["session_id"].as_str().unwrap_or_default().to_string();
                let bid = p["block_id"].as_str().unwrap_or_default().to_string();
                if !attached.lock().unwrap().contains_key(&sid) {
                    return Err(err(ErrorCode::Conflict, 409, "client must attach to session before data.connect"));
                }
                let block = block_mut(w, &sid, &bid).ok_or_else(|| err(ErrorCode::NotFound, 404, "no such block"))?;
                let init_output = block.get("stream_init").and_then(Value::as_str).map(str::to_string);
                let sub = p["subprotocol"].as_str().unwrap_or(::rex::data::TERMINAL_SUBPROTOCOL);
                let server = server_weak.upgrade().ok_or_else(|| err(ErrorCode::Internal, 500, "mock server shut down"))?;
                let (ticket, stream) = server.data_stream(sub);
                if let Some(init) = init_output {
                    stream.push(init.as_bytes());
                }
                streams.lock().unwrap().push((sid, bid, stream.clone()));
                let _ = stream_tx.send(stream);
                Ok(json!({ "ticket": ticket, "expires_in_ms": 60000 }))
            });
        }
        self.on("session.view", |w, p| {
            let sid = p["session_id"].as_str().unwrap_or_default();
            if faulty(w, "fail_view", sid) {
                return Err(err(ErrorCode::Internal, 500, "the session's view is unavailable"));
            }
            let s = w["sessions"].as_array().into_iter().flatten().find(|s| s["session_id"] == sid).ok_or_else(|| err(ErrorCode::SessionNotFound, 404, "no such session"))?;
            let windows: Vec<Value> = s["windows"].as_array().into_iter().flatten().map(|w| json!({ "window_id": w["window_id"], "label": w["label"] })).collect();
            Ok(json!({ "label": s["label"], "active_window_id": windows.first().map(|w| w["window_id"].clone()), "windows": windows }))
        });
        self.on("session.list_blocks", |w, p| {
            let sid = p["session_id"].as_str().unwrap_or_default();
            if faulty(w, "fail_list", sid) {
                return Err(err(ErrorCode::Internal, 500, "the session's blocks are unavailable"));
            }
            let s = w["sessions"].as_array().into_iter().flatten().find(|s| s["session_id"] == sid).ok_or_else(|| err(ErrorCode::SessionNotFound, 404, "no such session"))?;
            let blocks: Vec<Value> = s["windows"]
                .as_array()
                .into_iter()
                .flatten()
                .flat_map(|win| {
                    win["blocks"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(move |b| json!({ "block_id": b["block_id"], "label": b["label"], "creator_name": TERMINAL, "window_id": win["window_id"], "placement": "window" }))
                })
                .collect();
            Ok(json!({ "blocks": blocks }))
        });
        self.on_block("program_status", |b, id, w| {
            if faulty(w, "fail_status", id) {
                return Err(err(ErrorCode::Internal, 500, "the pane's status is unavailable"));
            }
            Ok(json!({ "records": b["records"] }))
        });
        self.on_block("process", |b, _, w| {
            let mut fg = json!({ "name": b["process"], "cwd": b["cwd"] });
            if b["pid"].is_u64() {
                fg["pid"] = b["pid"].clone();
            }
            Ok(json!({ "foreground": fg, "home": w["home"] }))
        });
        self.on_block("pwd", |b, _, _| Ok(json!({ "pwd": format!("file://localhost{}", b["cwd"].as_str().unwrap_or_default()) })));
        // As Rex: a reply holds at most "reply_cap" bytes (1 MiB, as Rex's
        // control messages); `max_bytes` asks for a part, and `blob_read`
        // reads the rest. Asked whole, a screen past the cap is `too_large`.
        self.on(&format!("{TERMINAL}.format"), |w, p| {
            let (sid, bid) = (p["session_id"].as_str().unwrap_or_default(), p["block_id"].as_str().unwrap_or_default());
            let cap = w["reply_cap"].as_u64().unwrap_or(1 << 20) as usize;
            let blk = block_mut(w, sid, bid).ok_or_else(|| err(ErrorCode::NotFound, 404, "no such block"))?;
            let is_vt = p["args"]["format"].as_str() == Some("vt");
            let content = if is_vt { blk["screen_vt"].as_str().or_else(|| blk["screen"].as_str()) } else { blk["screen"].as_str() }.unwrap_or("(a made-up pane)").to_string();
            match p["args"]["max_bytes"].as_u64().filter(|n| *n > 0) {
                None if content.len() > cap => Err(err(ErrorCode::TooLarge, 413, "the reply is larger than a control message")),
                None => Ok(json!({ "content": content })),
                Some(max) => {
                    let n = floor_char(&content, (max as usize).min(cap));
                    if n >= content.len() {
                        return Ok(json!({ "content": content, "total": content.len(), "eof": true }));
                    }
                    let id = w["blobs"].as_array().map_or(0, Vec::len) as u64 + 1;
                    push(&mut w["blobs"], json!(content));
                    Ok(json!({ "content": content[..n], "id": id, "total": content.len(), "eof": false }))
                }
            }
        });
        self.on(&format!("{TERMINAL}.blob_read"), |w, p| {
            let cap = w["reply_cap"].as_u64().unwrap_or(1 << 20) as usize;
            let id = p["args"]["id"].as_u64().unwrap_or(0);
            let blob = w["blobs"].get((id as usize).wrapping_sub(1)).and_then(Value::as_str).ok_or_else(|| err(ErrorCode::NotFound, 404, "no such result"))?.to_string();
            let off = (p["args"]["offset"].as_u64().unwrap_or(0) as usize).min(blob.len());
            let max = p["args"]["max_bytes"].as_u64().map_or(cap, |m| (m as usize).min(cap));
            let end = off + floor_char(&blob[off..], max);
            Ok(json!({ "id": id, "data": blob[off..end], "total": blob.len(), "eof": end >= blob.len() }))
        });
        // `write` and `block.event` are kept, by block, in the world.
        self.on(&format!("{TERMINAL}.write"), |w, p| {
            let (sid, bid) = (p["session_id"].as_str().unwrap_or_default(), p["block_id"].as_str().unwrap_or_default());
            block_mut(w, sid, bid).ok_or_else(|| err(ErrorCode::NotFound, 404, "no such block"))?;
            let data = p["args"]["data"].as_str().unwrap_or_default();
            let bytes = data.len() as i64;
            push(&mut w["written"], json!({ "block": p["block_id"], "data": data }));
            Ok(json!({ "bytes_written": bytes }))
        });
        self.on("block.event", |w, p| {
            match p["event"]["type"].as_str() {
                Some("paste") => push(&mut w["pasted"], json!({ "block": p["block_id"], "text": p["event"]["payload"]["text"] })),
                Some("key") => push(&mut w["keys"], json!({ "block": p["block_id"], "key": p["event"]["payload"] })),
                _ => return Err(err(ErrorCode::BadRequest, 400, "an event a client may not send")),
            }
            Ok(json!({}))
        });
        self.on("session.own_block", |w, p| {
            let sid = p["session_id"].as_str().unwrap_or_default().to_string();
            let blocks: Vec<Value> = p["block_ids"].as_array().cloned().unwrap_or_default();
            push(&mut w["owned_blocks"], json!({ "session": sid, "block_ids": blocks, "mode": p["mode"] }));
            let listed: Vec<Value> = blocks.into_iter().filter_map(|b| b.as_str().map(|id| json!({ "block_id": id, "owner": "client:mock" }))).collect();
            Ok(json!({ "blocks": listed }))
        });
        self.on("session.disown_block", |w, p| {
            let sid = p["session_id"].as_str().unwrap_or_default().to_string();
            let blocks: Vec<Value> = p["block_ids"].as_array().cloned().unwrap_or_default();
            push(&mut w["disowned_blocks"], json!({ "session": sid, "block_ids": blocks }));
            Ok(json!({}))
        });
        {
            let streams = self.streams.clone();
            self.on(&format!("{TERMINAL}.resize"), move |w, p| {
                let (sid, bid) = (p["session_id"].as_str().unwrap_or_default().to_string(), p["block_id"].as_str().unwrap_or_default().to_string());
                let blk = block_mut(w, &sid, &bid).ok_or_else(|| err(ErrorCode::NotFound, 404, "no such block"))?;
                let cols = p["args"]["columns"].as_u64().unwrap_or(80);
                let rows = p["args"]["rows"].as_u64().unwrap_or(24);
                blk["cols"] = json!(cols);
                blk["rows"] = json!(rows);
                push(&mut w["resized"], json!({ "session": sid, "block": bid, "columns": cols, "rows": rows }));
                for (s, b, stream) in streams.lock().unwrap().iter() {
                    if *s == sid && *b == bid {
                        stream.push_rex_message(json!({ "type": "resize", "cols": cols, "rows": rows }));
                    }
                }
                Ok(json!({}))
            });
        }
        self.on_block("size", |b, _, _| {
            let cols = b["cols"].as_u64().unwrap_or(120);
            let rows = b["rows"].as_u64().unwrap_or(40);
            Ok(json!({
                "columns": cols,
                "rows": rows,
                "cell_width_px": 8,
                "cell_height_px": 16,
                "owner": null,
                "desired": [],
            }))
        });
        self.on("session.set_block_label", |w, p| {
            let b = block_mut(w, p["session_id"].as_str().unwrap_or_default(), p["block_id"].as_str().unwrap_or_default())
                .ok_or_else(|| err(ErrorCode::NotFound, 404, "no such block"))?;
            b["label"] = p["label"].clone();
            Ok(json!({ "revision": 1 }))
        });
        self.on("session.focus_block", |w, p| {
            let (sid, bid) = (p["session_id"].as_str().unwrap_or_default(), p["block_id"].as_str().unwrap_or_default());
            block_mut(w, sid, bid).ok_or_else(|| err(ErrorCode::NotFound, 404, "no such block"))?;
            push(&mut w["focused"], json!({ "session": sid, "block": bid }));
            Ok(json!({}))
        });
        self.on("client.perform", |_w, _p| Ok(json!({})));
        self.on("block.close", |w, p| {
            let (sid, bid) = (p["session_id"].as_str().unwrap_or_default(), p["block_id"].as_str().unwrap_or_default());
            block_mut(w, sid, bid).ok_or_else(|| err(ErrorCode::NotFound, 404, "no such block"))?;
            for s in w["sessions"].as_array_mut().into_iter().flatten().filter(|s| s["session_id"] == sid) {
                for win in s["windows"].as_array_mut().into_iter().flatten() {
                    if let Some(bs) = win["blocks"].as_array_mut() {
                        bs.retain(|b| b["block_id"] != bid);
                    }
                }
                if let Some(ws) = s["windows"].as_array_mut() {
                    ws.retain(|w| w["blocks"].as_array().is_some_and(|b| !b.is_empty()));
                }
            }
            Ok(json!({}))
        });
        // Deduplicate create calls by `(instance_id, method, idempotency_key)`
        // as Rex does for the lifetime of a server boot.
        fn dedupe(w: &mut Value, method: &str, p: &Value, make: impl FnOnce(&mut Value) -> Result<Value, ::rex::ApiError>) -> Result<Value, ::rex::ApiError> {
            let key = p["idempotency_key"].as_str().filter(|k| !k.is_empty()).map(|k| {
                let boot = w["instance_id"].as_str().unwrap_or("mock-boot-1");
                format!("{boot}:{method}:{k}")
            });
            if let Some(ref k) = key
                && let Some(prev) = w.get("_idempotency").and_then(|m| m.get(k))
            {
                return Ok(prev.clone());
            }
            let reply = make(w)?;
            if let Some(k) = key {
                if !w["_idempotency"].is_object() {
                    w["_idempotency"] = json!({});
                }
                w["_idempotency"][k] = reply.clone();
            }
            Ok(reply)
        }
        self.on("session.create", move |w, p| {
            dedupe(w, "session.create", p, |w| {
                let i = n();
                let win = &p["initial_windows"][0];
                let label = win["window_label"].as_str().unwrap_or("pane");
                let node = &win["layout"]["block"];
                let (sid, wid, bid) = (format!("session:mock-{i}"), format!("window:mock-{i}"), format!("block:mock-{i}"));
                let b = pane(&bid, node["label"].as_str().unwrap_or(label), node["options"]["cwd"].as_str().unwrap_or("/"), &node["options"]["command"]);
                let s = json!({ "session_id": sid, "label": p["label"], "windows": [{ "window_id": wid, "label": label, "blocks": [b] }] });
                push(&mut w["sessions"], s);
                Ok(json!({ "session_id": sid, "initial_windows": [{ "window_id": wid, "block_ids": [bid], "revision": 1 }] }))
            })
        });
        self.on("session.new_window", move |w, p| {
            dedupe(w, "session.new_window", p, |w| {
                let i = n();
                let sid = p["session_id"].as_str().unwrap_or_default();
                let node = &p["layout"]["block"];
                let (wid, bid) = (format!("window:mock-{i}"), format!("block:mock-{i}"));
                let label = p["window_label"].as_str().unwrap_or("pane");
                let b = pane(&bid, node["label"].as_str().unwrap_or(label), node["options"]["cwd"].as_str().unwrap_or("/"), &node["options"]["command"]);
                let s = w["sessions"]
                    .as_array_mut()
                    .and_then(|a| a.iter_mut().find(|s| s["session_id"] == sid))
                    .ok_or_else(|| err(ErrorCode::SessionNotFound, 404, "no such session"))?;
                push(&mut s["windows"], json!({ "window_id": wid, "label": label, "blocks": [b] }));
                Ok(json!({ "window_id": wid, "block_ids": [bid], "revision": 1 }))
            })
        });
        self.on("session.new_split", move |w, p| {
            dedupe(w, "session.new_split", p, |w| {
                let i = n();
                let (sid, anchor) = (p["session_id"].as_str().unwrap_or_default(), p["anchor_id"].as_str().unwrap_or_default());
                let node = &p["layout"]["block"];
                let bid = format!("block:mock-{i}");
                let b = pane(&bid, node["label"].as_str().unwrap_or("pane"), node["options"]["cwd"].as_str().unwrap_or("/"), &node["options"]["command"]);
                let s = w["sessions"]
                    .as_array_mut()
                    .and_then(|a| a.iter_mut().find(|s| s["session_id"] == sid))
                    .ok_or_else(|| err(ErrorCode::SessionNotFound, 404, "no such session"))?;
                let win = s["windows"]
                    .as_array_mut()
                    .and_then(|ws| ws.iter_mut().find(|win| win["blocks"].as_array().is_some_and(|bs| bs.iter().any(|b| b["block_id"] == anchor))))
                    .ok_or_else(|| err(ErrorCode::NotFound, 404, "no such anchor"))?;
                push(&mut win["blocks"], b);
                Ok(json!({ "anchor_id": anchor, "block_ids": [bid], "split_ids": [], "revision": 1 }))
            })
        });
    }

    /// Send a terminal block's event (`program_status_changed`, …) to every connection, as Rex does.
    pub fn emit_block(&self, session: &str, block: &str, name: &str, payload: Value) {
        self.emit(json!({ "type": "session_event", "payload": { "session_id": session, "event": { "type": "block_event", "payload": { "block_id": block, "creator_name": TERMINAL, "name": name, "payload": payload } } } }));
    }

    /// Send an event, `{type, payload}`, to every connection.
    pub fn emit(&self, ev: Value) {
        self.server.emit(serde_json::from_value(ev).expect("an event"));
    }
}
