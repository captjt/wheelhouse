//! Measurements on a copy of a real store, for the numbers a change claims.
//! Every one is ignored: run them on a copy (never the live database) with
//!
//! ```sh
//! WHEELHOUSE_BENCH_DB=/path/to/copy.db cargo test --release bench_ -- --ignored --nocapture --test-threads 1
//! ```
//!
//! Each opens its own copy of the copy, so none changes what it's given.

#![cfg(test)]

use crate::record::{DocketState, Stored};
use crate::store::Store;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// A scratch folder, removed when dropped.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch(name: &str) -> Scratch {
    let d = std::env::temp_dir().join(format!("wh-bench-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    Scratch(d)
}

/// The database to measure, copied into `dir` (with SQLite's backup, so a
/// WAL file is taken in too).
fn copy_of(dir: &std::path::Path) -> Option<PathBuf> {
    let Ok(src) = std::env::var("WHEELHOUSE_BENCH_DB") else {
        eprintln!("WHEELHOUSE_BENCH_DB isn't set: nothing measured");
        return None;
    };
    let to = dir.join("wheelhouse.db");
    let from = rusqlite::Connection::open_with_flags(&src, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    from.execute("VACUUM INTO ?1", [to.to_string_lossy()]).unwrap();
    Some(to)
}

/// An empty store at `path`, on the same node as `src` (its `fleet_node`),
/// so a replay folds each docket's agents on the node the source has.
fn fresh_like(src: &std::path::Path, path: &std::path::Path) -> Store {
    let node: Option<String> = rusqlite::Connection::open_with_flags(src, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .unwrap()
        .query_row("SELECT v FROM meta WHERE k = 'fleet_node'", [], |r| r.get(0))
        .ok();
    if let Some(n) = node {
        let c = rusqlite::Connection::open(path).unwrap();
        c.execute_batch("CREATE TABLE IF NOT EXISTS meta (k TEXT PRIMARY KEY, v TEXT NOT NULL)").unwrap();
        c.execute("INSERT OR REPLACE INTO meta (k, v) VALUES ('fleet_node', ?1)", [n]).unwrap();
    }
    Store::open(path).unwrap()
}

/// Every entry of the store at `path`, docket by docket, in order, with
/// what the store keeps beside it.
pub(crate) fn all_entries(path: &std::path::Path) -> Vec<(Stored, String, String, String)> {
    let c = rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let mut st = c.prepare("SELECT docket, seq, id, chain, envelope, kind, at, keyid FROM entries ORDER BY docket, seq").unwrap();
    st.query_map([], |r| {
        Ok((Stored { docket: r.get(0)?, node: "mbp".into(), seq: r.get(1)?, id: r.get(2)?, chain: r.get(3)?, envelope: r.get(4)? }, r.get(5)?, r.get(6)?, r.get(7)?))
    })
    .unwrap()
    .collect::<rusqlite::Result<_>>()
    .unwrap()
}

fn states_of(path: &std::path::Path) -> std::collections::BTreeMap<String, String> {
    let c = rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let mut st = c.prepare("SELECT id, state FROM dockets").unwrap();
    st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().collect::<rusqlite::Result<_>>().unwrap()
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

fn median(mut v: Vec<Duration>) -> (f64, f64, f64) {
    v.sort();
    (ms(v[0]), ms(v[v.len() / 2]), ms(v[v.len() - 1]))
}

fn fold_one(s: &Stored, was: Option<DocketState>) -> Option<DocketState> {
    let e = s.entry().expect("an entry that reads");
    let mut st = was.unwrap_or_else(|| DocketState::new(&s.docket));
    st.apply(&s.node, s.seq, &s.chain, &e);
    Some(st)
}

/// What a new hub taking a whole record costs, one entry to a transaction
/// (`insert_ordered`): the path a follower takes today.
#[test]
#[ignore]
fn bench_replay_one_at_a_time() {
    let dir = scratch("replay-one");
    let Some(src) = copy_of(&dir.0) else { return };
    let all = all_entries(&src);
    let mut store = fresh_like(&src, &dir.0.join("new.db"));
    let t = Instant::now();
    for (s, kind, at, keyid) in &all {
        store.insert_ordered(s, kind, at, keyid, fold_one).unwrap();
    }
    let took = t.elapsed();
    println!("replay, one entry per transaction: {} entries in {:.0} ms: {:.0} entries/s", all.len(), ms(took), all.len() as f64 / took.as_secs_f64());
    assert_states_match(&src, &dir.0.join("new.db"));
}

/// The same, a batch at a time (`insert_ordered_batch`), each entry's
/// signature checked against the keys the source knows: what a new hub
/// pulling another's whole record (fleet phase 3) would do.
#[test]
#[ignore]
fn bench_replay_in_batches() {
    use crate::record::{Entry, Envelope};
    let dir = scratch("replay-batch");
    let Some(src) = copy_of(&dir.0) else { return };
    let all = all_entries(&src);
    let known: std::collections::HashSet<String> = {
        let c = rusqlite::Connection::open_with_flags(&src, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let mut st = c.prepare("SELECT keyid FROM keys").unwrap();
        st.query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect()
    };
    let stored: Vec<Stored> = all.iter().map(|(s, ..)| s.clone()).collect();
    let mut store = fresh_like(&src, &dir.0.join("new.db"));
    let t = Instant::now();
    let (mut batches, mut opening) = (Vec::new(), Duration::ZERO);
    let folding = std::cell::Cell::new(Duration::ZERO);
    for page in stored.chunks(crate::store::BATCH_MAX) {
        // Each opened (its signature checked) before the batch, off the
        // hub's lock, as Teams follow does (team::member::open_all).
        let o = Instant::now();
        let mut opened = page
            .iter()
            .map(|s| -> anyhow::Result<(Entry, String)> {
                let env: Envelope = serde_json::from_str(&s.envelope)?;
                let keyid = env.verify(|k| known.contains(k))?;
                let e: Entry = serde_json::from_slice(&env.payload_bytes()?)?;
                anyhow::ensure!(e.docket == s.docket, "an entry for {}", e.docket);
                Ok((e, keyid))
            })
            .collect::<Vec<_>>()
            .into_iter();
        opening += o.elapsed();
        // The batch: what holds the hub's lock.
        let b = Instant::now();
        let got = store
            .insert_ordered_batch(
                None,
                page,
                |_| {
                    let (e, keyid) = opened.next().unwrap()?;
                    Ok(crate::store::Opened { kind: e.kind.clone(), at: e.at.clone(), keyid, with: e })
                },
                |s, e, st| {
                    let _t = Lap(&folding, Instant::now());
                    st.get_or_insert_with(|| DocketState::new(&s.docket)).apply(&s.node, s.seq, &s.chain, e);
                    true
                },
            )
            .unwrap();
        assert!(got.stopped.is_none(), "{:?}", got.stopped);
        batches.push(b.elapsed());
    }
    let took = t.elapsed();
    let n = batches.len();
    let held: Duration = batches.iter().sum();
    let (lo, mid, hi) = median(batches);
    println!(
        "replay, {} per batch, signatures checked: {} entries in {:.0} ms: {:.0} entries/s",
        crate::store::BATCH_MAX,
        all.len(),
        ms(took),
        all.len() as f64 / took.as_secs_f64()
    );
    println!("  signatures and parsing, off the lock: {:.0} ms", ms(opening));
    println!("  {n} batches, each one hold of the hub's lock: {:.0} ms in all; min {lo:.1} / median {mid:.1} / max {hi:.1} ms", ms(held));
    println!(
        "  of the holds: folding in memory {:.0} ms; the rest (reads, inserts, one state write per docket per batch, commit) {:.0} ms",
        ms(folding.get()),
        ms(held) - ms(folding.get())
    );
    assert_states_match(&src, &dir.0.join("new.db"));
}

/// A live append (`Core::append`) on the busiest docket: what an agent's
/// hook waits for.
#[test]
#[ignore]
fn bench_live_append() {
    let dir = scratch("append");
    let Some(src) = copy_of(&dir.0) else { return };
    let mut core = crate::hub::Core::new(Store::open(&src).unwrap(), crate::record::Keyring::in_memory(), "you").unwrap();
    // The busiest of this hub's own dockets (fleet::Identity::owns), not a
    // shared or another Mac's one.
    let busiest: String = {
        let c = rusqlite::Connection::open_with_flags(&src, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let mut st = c.prepare("SELECT docket FROM entries GROUP BY docket ORDER BY COUNT(*) DESC").unwrap();
        let ids: Vec<String> = st.query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect();
        ids.into_iter().find(|d| core.fleet.owns(d)).expect("a docket of this hub's own")
    };
    let _ = core.store.states().unwrap();
    let runs: Vec<Duration> = (0..300)
        .map(|i| {
            let t = Instant::now();
            core.append(&busiest, "note", &crate::hub::Who::Owner, Some(format!("bench {i}")), serde_json::Value::Null).unwrap();
            t.elapsed()
        })
        .collect();
    let (lo, mid, hi) = median(runs);
    println!("live append on {busiest}: min {lo:.2} / median {mid:.2} / max {hi:.2} ms");
}

/// The states a replay folded are the ones the source has, byte for byte.
fn assert_states_match(src: &std::path::Path, new: &std::path::Path) {
    // The source's states as this build folds them: a source from an older
    // fold is folded again when a hub opens it (it's a copy).
    drop(crate::hub::Core::new(Store::open(src).unwrap(), crate::record::Keyring::in_memory(), "you").unwrap());
    let (a, b) = (states_of(src), states_of(new));
    let differ: Vec<&String> = a.keys().filter(|k| a.get(*k) != b.get(*k)).collect();
    println!("  states: {} in the source, {} folded, {} differ", a.len(), b.len(), differ.len());
    if let Some(k) = differ.first() {
        let (x, y): (serde_json::Value, serde_json::Value) = (serde_json::from_str(&a[*k]).unwrap(), serde_json::from_str(b.get(*k).map_or("null", |v| v)).unwrap());
        for (f, v) in x.as_object().into_iter().flatten() {
            if y.get(f) != Some(v) {
                let (v, w) = (v.to_string(), y.get(f).map_or("absent".into(), |w| w.to_string()));
                let at = v.bytes().zip(w.bytes()).take_while(|(a, b)| a == b).count().saturating_sub(40);
                eprintln!(
                    "  {k}.{f}: source …{} / folded …{}",
                    v.get(at..).unwrap_or("").chars().take(120).collect::<String>(),
                    w.get(at..).unwrap_or("").chars().take(120).collect::<String>()
                );
            }
        }
    }
    assert!(differ.is_empty(), "these fold differently: {:?}", &differ[..differ.len().min(10)]);
}

/// Every docket's state, as an app's refresh reads them.
#[test]
#[ignore]
fn bench_states() {
    let dir = scratch("states");
    let Some(src) = copy_of(&dir.0) else { return };
    let store = Store::open(&src).unwrap();
    let t = Instant::now();
    let n = store.states().unwrap().len();
    println!("states, first read (parse): {n} dockets in {:.1} ms", ms(t.elapsed()));
    let runs: Vec<Duration> = (0..50)
        .map(|_| {
            let t = Instant::now();
            std::hint::black_box(store.states().unwrap());
            t.elapsed()
        })
        .collect();
    let bytes: usize = states_of(&src).values().map(String::len).sum();
    let (lo, mid, hi) = median(runs);
    println!("states, kept: {n} dockets ({bytes} bytes of state JSON) in min {lo:.2} / median {mid:.2} / max {hi:.2} ms");
}

/// A prompt hook's recall: what it reads under the hub's lock.
#[test]
#[ignore]
fn bench_recall_gather() {
    let dir = scratch("recall");
    let Some(src) = copy_of(&dir.0) else { return };
    let store = Store::open(&src).unwrap();
    let repo = std::env::var("WHEELHOUSE_BENCH_REPO").unwrap_or_else(|_| "eqtylab/guardian".into());
    let q = "how do I run the governance service locally and why does the integrity check fail on a fresh clone";
    let g = crate::memory_find::gather(store.conn(), &repo, q, crate::memory::HANDED).unwrap();
    let runs: Vec<Duration> = (0..50)
        .map(|_| {
            let t = Instant::now();
            std::hint::black_box(crate::memory_find::gather(store.conn(), &repo, q, crate::memory::HANDED).unwrap());
            t.elapsed()
        })
        .collect();
    let (lo, mid, hi) = median(runs);
    println!("recall gather for {repo}: {} live memories, {} missing vectors: min {lo:.2} / median {mid:.2} / max {hi:.2} ms", g.pool.len(), g.missing);
}

/// The memory projection made again in place, as a hub that starts on a
/// new memory version does: what changed for each version (tier, retired,
/// by what), and that a second rebuild makes the very same table.
#[test]
#[ignore]
fn bench_memory_rebuild() {
    let dir = scratch("memory-rebuild");
    let Some(src) = copy_of(&dir.0) else { return };
    let mut store = Store::open(&src).unwrap();
    let rows = |store: &Store, cols: &str| -> Vec<Vec<String>> {
        let mut st = store.conn().prepare(&format!("SELECT {cols} FROM memory ORDER BY id")).unwrap();
        let n = st.column_count();
        st.query_map([], |r| Ok((0..n).map(|i| format!("{:?}", r.get_ref(i).unwrap())).collect::<Vec<_>>())).unwrap().map(Result::unwrap).collect()
    };
    let decided = "id, tier, expired_at, replaced_by, proposes";
    let before = rows(&store, decided);
    let vecs_before: i64 = store.conn().query_row("SELECT COUNT(*) FROM memory_vec", [], |r| r.get(0)).unwrap_or(0);
    let t = Instant::now();
    let n = crate::memory::rebuild(&mut store).unwrap();
    let took = t.elapsed();
    let after = rows(&store, decided);
    let changed: Vec<_> = before.iter().zip(&after).filter(|(a, b)| a != b).collect();
    let all = format!("{}, docket, seq, repo, subject, summary, body, type, cites, source, source_sha, actor, recorded_at, aka, alt, node, signer, conflict, doc_sha", decided);
    let first = rows(&store, &all);
    crate::memory::rebuild(&mut store).unwrap();
    let second = rows(&store, &all);
    let vecs_after: i64 = store.conn().query_row("SELECT COUNT(*) FROM memory_vecs", [], |r| r.get(0)).unwrap();
    let missing = crate::memory_find::missing_vectors(store.conn(), usize::MAX).unwrap().len();
    let by: Vec<Vec<String>> = {
        let mut st = store
            .conn()
            .prepare("SELECT node, signer, tier, CAST(expired_at IS NULL AS TEXT), CAST(COUNT(*) AS TEXT) FROM memory GROUP BY 1, 2, 3, 4 ORDER BY 1, 2, 3, 4")
            .unwrap();
        st.query_map([], |r| (0..5).map(|i| r.get::<_, String>(i)).collect()).unwrap().map(Result::unwrap).collect()
    };
    println!("memory rebuilt from {n} entries in {:.1} ms: {} versions before, {} after; {} changed", took.as_secs_f64() * 1e3, before.len(), after.len(), changed.len());
    for (a, b) in changed.iter().take(20) {
        println!("  was {a:?}\n  now {b:?}");
    }
    println!("by node, signer, tier, live: {by:?}");
    println!("vectors: {vecs_before} kept by version before, {vecs_after} by text after, {missing} live texts without one");
    println!("a second rebuild: {}", if first == second { "the same table" } else { "A DIFFERENT TABLE" });
    assert_eq!(first, second);
    assert_eq!(before.len(), after.len());
}

/// Adds the time from its start to when it's dropped to a total.
struct Lap<'a>(&'a std::cell::Cell<Duration>, Instant);

impl Drop for Lap<'_> {
    fn drop(&mut self) {
        self.0.set(self.0.get() + self.1.elapsed());
    }
}

/// A store shaped as the one measured, every entry signed again by a
/// stand-in key of the same name: the same dockets, kinds, sizes, files and
/// order, with chains, ids and `replaces` made again to match. For a cold
/// seed between two stand-in hubs, which can't take in entries signed by
/// keys they don't have. Writes `WHEELHOUSE_BENCH_OUT/wheelhouse.db` and its
/// `keys/`. Never point it at the live hub's folder.
#[test]
#[ignore]
fn bench_resigned_copy() {
    use crate::record::{Envelope, Key, chain, hex};
    let Ok(out) = std::env::var("WHEELHOUSE_BENCH_OUT") else {
        eprintln!("WHEELHOUSE_BENCH_OUT isn't set: nothing made");
        return;
    };
    let out = PathBuf::from(out);
    std::fs::create_dir_all(out.join("keys")).unwrap();
    let Some(src) = copy_of(&out) else { return };
    let t = Instant::now();
    let mut store = Store::open(&src).unwrap();
    let names: std::collections::BTreeMap<String, String> = store.keys().unwrap().into_iter().collect();
    let mut keys: std::collections::BTreeMap<String, Key> = Default::default();
    for n in names.values() {
        let seed = crate::record::keys::random32();
        std::fs::write(out.join("keys").join(format!("{n}.seed")), format!("{}\n", hex::encode(&seed))).unwrap();
        keys.insert(n.clone(), Key::from_seed(n, &seed).unwrap());
    }
    let rows: Vec<(String, String, i64, String, String)> = {
        let c = store.conn();
        let mut st = c.prepare("SELECT docket, node, seq, keyid, envelope FROM entries ORDER BY docket, node, seq").unwrap();
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))).unwrap().collect::<rusqlite::Result<_>>().unwrap()
    };
    // Ids first (a memory may replace one on another docket), then chains.
    let mut new_ids: std::collections::HashMap<String, String> = Default::default();
    let mut signed = Vec::with_capacity(rows.len());
    for (docket, node, seq, keyid, env) in &rows {
        let parsed: Envelope = serde_json::from_str(env).unwrap();
        let e: crate::record::Entry = serde_json::from_slice(&parsed.payload_bytes().unwrap()).unwrap();
        let name = names.get(keyid).unwrap_or_else(|| panic!("{docket} #{seq}: no key name"));
        let key = &keys[name];
        let old = chain::id_string(&chain::entry_id(env.as_bytes()));
        signed.push((docket.clone(), node.clone(), *seq, old, key, e));
    }
    // Replaces point at ids made after: sign in an order where each comes
    // after what it replaces (ids are of signed bytes, so two passes).
    let mut done = 0;
    let mut out_rows: Vec<(String, String, i64, String, String, String)> = vec![Default::default(); signed.len()];
    let mut left: Vec<usize> = (0..signed.len()).collect();
    while !left.is_empty() {
        let before = left.len();
        left.retain(|&i| {
            let (docket, node, seq, old, key, e) = &signed[i];
            let mut e = e.clone();
            if let Some(r) = &e.replaces {
                match new_ids.get(r) {
                    Some(n) => e.replaces = Some(n.clone()),
                    None if signed.iter().any(|s| &s.3 == r) => return true,
                    None => {}
                }
            }
            let env = Envelope::sign(&e.to_bytes(), key).to_string_compact();
            let id = chain::id_string(&chain::entry_id(env.as_bytes()));
            new_ids.insert(old.clone(), id.clone());
            out_rows[i] = (docket.clone(), node.clone(), *seq, id, key.keyid(), env);
            done += 1;
            false
        });
        assert!(left.len() < before, "replaces form a loop");
    }
    let tx = store.conn_mut().transaction().unwrap();
    tx.execute("DELETE FROM keys", []).unwrap();
    for (n, k) in &keys {
        tx.execute("INSERT INTO keys (keyid, name, added_at) VALUES (?1, ?2, '2026-01-01T00:00:00Z')", rusqlite::params![k.keyid(), n]).unwrap();
    }
    let mut prev: Option<(String, String, [u8; 32])> = None;
    for (docket, node, seq, id, keyid, env) in &out_rows {
        let p = match &prev {
            Some((d, n, c)) if d == docket && n == node => *c,
            _ => chain::GENESIS,
        };
        let next = chain::next(&p, &chain::parse_id(id).unwrap());
        tx.execute(
            "UPDATE entries SET id = ?4, chain = ?5, keyid = ?6, envelope = ?7 WHERE docket = ?1 AND node = ?2 AND seq = ?3",
            rusqlite::params![docket, node, seq, id, hex::encode(&next), keyid, env],
        )
        .unwrap();
        prev = Some((docket.clone(), node.clone(), next));
    }
    // Folded again, and memory projected again, when a hub opens it.
    tx.execute("UPDATE dockets SET state = json_set(state, '$.fold', 0)", []).unwrap();
    tx.execute("INSERT INTO meta (k, v) VALUES ('memory.version', 'stale') ON CONFLICT (k) DO UPDATE SET v = 'stale'", []).unwrap();
    tx.commit().unwrap();
    eprintln!("signed {done} entries again under {} stand-in keys in {:.1} s: {}", keys.len(), t.elapsed().as_secs_f64(), src.display());
}

/// The one-time catch-up of `fleet_files` on a store from before it: what
/// the hub does once as it starts, before it serves anything.
#[test]
#[ignore]
fn bench_files_catch_up() {
    let dir = scratch("files");
    let Some(src) = copy_of(&dir.0) else { return };
    let mut store = Store::open(&src).unwrap();
    store.conn_for_tests().execute_batch("DELETE FROM fleet_files; DELETE FROM meta WHERE k = 'fleet_files_at'").unwrap();
    let t = Instant::now();
    let read = crate::fleet::store::files_catch_up(store.conn_mut()).unwrap();
    let took = t.elapsed();
    let rows: i64 = store.conn().query_row("SELECT COUNT(*) FROM fleet_files", [], |r| r.get(0)).unwrap();
    println!("fleet_files from nothing: {read} entries read, {rows} files noted, in {:.0} ms", ms(took));
    let t = Instant::now();
    assert_eq!(crate::fleet::store::files_catch_up(store.conn_mut()).unwrap(), 0);
    println!("  again, caught up: {:.2} ms", ms(t.elapsed()));
}

/// Admission on the real record: every entry of a copy of a store, its
/// envelope as it was signed, checked as a peer takes it in from this Mac
/// under `fleet.serve` `*` (`follow::take`: size, position, id, chain,
/// signature, then `Roster::admits_new`). The fleet log names the store's
/// own keys, by the names its `keys` table gives them, as `wh fleet init`
/// would: a key id is its public key, so no seed is read. Only the `key`
/// entries' proofs aren't made (they need the seeds): the roster is built
/// as those entries fold. Says what it refused and why, and which entries
/// pass only through `@local` (`local_is`). The copy is opened read-only.
///
/// `WHEELHOUSE_ADMIT_DB=<copy> cargo test --release admission_on_a_real_copy -- --ignored --nocapture`
#[test]
#[ignore]
fn admission_on_a_real_copy() {
    use crate::fleet::roster::{KeyInfo, Node, Roster};
    use crate::record::{chain, hex};
    use std::collections::BTreeMap;
    let Ok(src) = std::env::var("WHEELHOUSE_ADMIT_DB") else {
        eprintln!("WHEELHOUSE_ADMIT_DB isn't set: nothing checked");
        return;
    };
    let c = rusqlite::Connection::open_with_flags(&src, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let names: BTreeMap<String, String> = {
        let mut st = c.prepare("SELECT keyid, name FROM keys").unwrap();
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().collect::<rusqlite::Result<_>>().unwrap()
    };
    let mut r =
        Roster { id: "0".repeat(32), name: "My Macs".into(), root: format!("ed25519:{}", "0".repeat(64)), local_is: "mbp".into(), orderer: "mbp".into(), ..Default::default() };
    for (i, (node, prefix)) in [("mbp", "D"), ("studio", "S")].into_iter().enumerate() {
        r.nodes
            .insert(node.into(), Node { node: node.into(), prefix: prefix.into(), login: None, added_by: "root".into(), since: i as i64 + 2, revoked_at: None, revoked_seq: None });
    }
    for (keyid, name) in &names {
        let use_ = crate::fleet::link::use_of(name).unwrap_or_else(|| panic!("a key named {name:?}: wh fleet init wouldn't name it"));
        assert!(crate::record::keys::public_from_keyid(keyid).is_some(), "{name}'s key id isn't an Ed25519 public key");
        r.keys.insert(keyid.clone(), KeyInfo { node: "mbp".into(), use_: use_.into(), name: name.clone(), since: 4, revoked_at: None });
    }
    let served = crate::fleet::link::Served::everything("D");
    let rows: Vec<(String, i64, String, String, String, String)> = {
        let mut st = c.prepare("SELECT docket, seq, id, chain, keyid, envelope FROM entries ORDER BY docket, seq").unwrap();
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))).unwrap().collect::<rusqlite::Result<_>>().unwrap()
    };
    let (mut taken, mut unserved) = (0usize, BTreeMap::<String, usize>::new());
    let mut refused: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut pairs: BTreeMap<(String, String, String, &'static str), usize> = BTreeMap::new();
    let mut prev: Option<(String, i64, [u8; 32])> = None;
    for (docket, seq, id, ch, keyid, env) in &rows {
        if !served.has(docket) {
            *unserved.entry(docket.split_once('-').map_or("?", |(p, _)| p).to_string()).or_default() += 1;
            continue;
        }
        let at = format!("{docket} #{seq}");
        let before = match &prev {
            Some((d, s, c)) if d == docket => {
                assert_eq!(*s + 1, *seq, "{at}: a gap in the store itself");
                *c
            }
            _ => chain::GENESIS,
        };
        prev = Some((docket.clone(), *seq, chain::parse_chain(ch).unwrap_or_default()));
        let checked = (|| -> anyhow::Result<(crate::record::Entry, String)> {
            anyhow::ensure!(env.len() <= crate::team::roster::MAX_ENVELOPE, "an entry of {} bytes", env.len());
            anyhow::ensure!(*seq >= 1 && ch.len() == 64 && hex::decode(ch).is_some(), "out of shape");
            let mine = chain::entry_id(env.as_bytes());
            anyhow::ensure!(chain::id_string(&mine) == *id, "its id isn't its envelope's");
            anyhow::ensure!(hex::encode(&chain::next(&before, &mine)) == *ch, "the chain breaks here");
            let (e, signer) = crate::team::roster::open_envelope(env)?;
            anyhow::ensure!(signer == *keyid, "signed by another key than the store says");
            r.admits_new(docket, "mbp", &e, &signer)?;
            Ok((e, signer))
        })();
        match checked {
            Ok((e, signer)) => {
                taken += 1;
                let via = match e.actor.id.rsplit_once('@').map(|(_, s)| s) {
                    Some("local") => "@local",
                    Some(_) => "@mbp",
                    None => "-",
                };
                *pairs.entry((e.kind.clone(), e.actor.typ.clone(), names[&signer].clone(), via)).or_default() += 1;
            }
            Err(err) => refused.entry(format!("{err:#}").replace(&at, "#n")).or_default().push(at),
        }
    }
    println!(
        "admission over {} entries: {taken} taken, {} refused; not served under * (not this Mac's dockets): {unserved:?}",
        rows.len(),
        refused.values().map(Vec::len).sum::<usize>()
    );
    println!("keys: {:?}", names.values().collect::<Vec<_>>());
    for ((kind, typ, key, via), n) in &pairs {
        println!("  {n:>6}  {kind:<10} {typ:<7} {key:<26} {via}");
    }
    let local: usize = pairs.iter().filter(|(k, _)| k.3 == "@local").map(|(_, n)| n).sum();
    println!("only through local_is (@local): {local}");
    for (why, at) in &refused {
        println!("REFUSED {} ({}): {why}", at.len(), at.iter().take(5).cloned().collect::<Vec<_>>().join(", "));
    }
    assert!(refused.is_empty(), "refusals above");
}

/// Recall at the spec's target size: 10,000 live memories in one repo,
/// each with a vector. What a prompt's recall reads and ranks (gather,
/// closeness, shortlist, its rows, conflicts), the query's embedding and a
/// model's pick aside: p50 / p95 / p99 warm, and the first after a start;
/// beside it, the read the earlier gather made (every row, every vector).
/// `cargo test --release bench_recall_at_scale -- --ignored --nocapture`
#[test]
#[ignore]
fn bench_recall_at_scale() {
    use crate::hub::Who;
    use crate::memory as m;
    use crate::memory_find as f;
    use crate::record::entry::Actor;
    use crate::record::{Entry, Envelope, Key, chain};
    use serde_json::json;
    let n: usize = std::env::var("WHEELHOUSE_BENCH_N").ok().and_then(|n| n.parse().ok()).unwrap_or(10_000);
    // As the hub keeps them: read and decoded once.
    crate::memory_find::VECS_IN_TESTS.store(true, std::sync::atomic::Ordering::Relaxed);
    let mut core = crate::hub::test_core();
    let seed = m::Write { repo: "o/api".into(), body: "Seed memory.".into(), ..Default::default() };
    let docket = m::remember(&mut core, &Who::Owner, seed).unwrap()["docket"].as_str().unwrap().to_string();
    let x = std::cell::Cell::new(0x2545_F491_4F6C_DD1Du64);
    let next = || {
        let mut v = x.get();
        v ^= v << 13;
        v ^= v >> 7;
        v ^= v << 17;
        x.set(v);
        v
    };
    let vocab: Vec<String> = (0..2000)
        .map(|i| {
            ["ba", "ko", "ri", "te", "mu", "sa", "lo", "pe", "di", "an"].iter().cycle().skip(i % 7).step_by(3).take(2 + i % 3).cloned().collect::<String>() + &format!("{}", i / 7)
        })
        .collect();
    let sentence = |k: usize| (0..k).map(|_| vocab[(next() % vocab.len() as u64) as usize].as_str()).collect::<Vec<_>>().join(" ");
    let key = Key::generate("owner");
    let own = core.store.own().to_string();
    let signers = m::Signers::of(&[], &[(&key.keyid(), "owner")], &own);
    let mut items = Vec::with_capacity(n);
    for i in 0..n {
        let mut e = Entry::new(&docket, "memory", &format!("2026-12-{:02}T10:{:02}:{:02}.000Z", 1 + i / 3600 % 28, i / 60 % 60, i % 60), Actor::new("person", "you"));
        e.body = Some(sentence(40));
        e.data = json!({ "repo": "o/api", "subject": sentence(6), "type": "convention", "cites": [] });
        let env = Envelope::sign(&e.to_bytes(), &key).to_string_compact();
        let id = chain::id_string(&chain::entry_id(env.as_bytes()));
        items.push((Stored { docket: docket.clone(), node: own.clone(), seq: i as i64 + 10, id, chain: String::new(), envelope: env }, e));
    }
    let refs: Vec<(&Stored, &Entry)> = items.iter().map(|(s, e)| (s, e)).collect();
    m::project_all(core.store.conn(), &refs, &signers).unwrap();
    let conn = core.store.conn();
    let unit = |d: usize| {
        let v: Vec<f32> = (0..d).map(|_| (next() % 2001) as f32 / 1000.0 - 1.0).collect();
        let l = v.iter().map(|a| a * a).sum::<f32>().sqrt();
        v.into_iter().map(|a| a / l).collect::<Vec<f32>>()
    };
    let todo = f::missing_vectors(conn, usize::MAX).unwrap();
    let made: Vec<(String, String, Vec<f32>)> = todo.into_iter().map(|(id, _, sha)| (id, sha, unit(384))).collect();
    f::store_vectors(conn, &made).unwrap();
    let recall = |q: &str, qv: &[f32]| {
        let g = f::gather(conn, "o/api", q, m::HANDED).unwrap();
        let cos = f::cosines(&g, qv);
        let list = f::fill(conn, &g, f::shortlist(&g, &cos, 12), m::HANDED).unwrap();
        (g.pool.len(), g.missing, m::with_rivals(conn, list, m::HANDED).unwrap().len())
    };
    let queries: Vec<(String, Vec<f32>)> = (0..300).map(|_| (sentence(14), unit(384))).collect();
    let t = Instant::now();
    let (pool, missing, hits) = recall(&queries[0].0, &queries[0].1);
    let first = ms(t.elapsed());
    let mut runs: Vec<f64> = queries
        .iter()
        .map(|(q, qv)| {
            let t = Instant::now();
            std::hint::black_box(recall(q, qv));
            ms(t.elapsed())
        })
        .collect();
    runs.sort_by(f64::total_cmp);
    let p = |q: f64| runs[((runs.len() as f64 * q) as usize).min(runs.len() - 1)];
    // The earlier gather: every live row, and each one's vector read on its own.
    let mut old: Vec<f64> = (0..30)
        .map(|_| {
            let t = Instant::now();
            let pool = m::live(conn, "o/api", m::HANDED, 20_000).unwrap();
            let mut st = conn.prepare("SELECT vec FROM memory_vecs WHERE model = ?1 AND sha = ?2").unwrap();
            let mut n = 0;
            for mm in &pool {
                if let Ok(v) = st.query_row(rusqlite::params![f::MODEL, mm.doc_sha], |r| r.get::<_, Vec<u8>>(0)) {
                    n += f::from_blob(&v).len();
                }
            }
            std::hint::black_box(n);
            ms(t.elapsed())
        })
        .collect();
    old.sort_by(f64::total_cmp);
    println!(
        "recall over {pool} live memories ({missing} without a vector, {hits} handed): first after a start {first:.1} ms; warm p50 {:.1} / p95 {:.1} / p99 {:.1} ms over {} recalls; the earlier gather's read alone: median {:.1} ms",
        p(0.5),
        p(0.95),
        p(0.99),
        runs.len(),
        old[old.len() / 2]
    );
}

/// The fleet's view against one hub's, on a copy of the live store: the
/// same record made into memory on mbp, and on the studio, where every
/// memory is a peer's (signer from the fleet log, no key of its own to
/// fall back on). The same memories handed out, none held that one hub
/// hands out, and each probe's target at the same rank in both.
/// `WHEELHOUSE_BENCH_DB=… WHEELHOUSE_BENCH_PROBES=dir
/// WHEELHOUSE_BENCH_SETS=a.json=owner/name,b.json=owner/other
/// WHEELHOUSE_BENCH_EMBED=1 WH_STATE=<a folder with models/> cargo test
/// --release quality_fleet_and_one_hub_alike -- --ignored --nocapture`.
/// A probe file is a list of `{id, file, question}`: `file` is the target
/// memory's imported source.
#[test]
#[ignore]
fn quality_fleet_and_one_hub_alike() {
    use crate::memory as m;
    use crate::memory_find as f;
    let dir = scratch("quality");
    let Some(src) = copy_of(&dir.0) else { return };
    let Ok(probes) = std::env::var("WHEELHOUSE_BENCH_PROBES") else {
        eprintln!("WHEELHOUSE_BENCH_PROBES isn't set: nothing measured");
        return;
    };
    let studio_path = dir.0.join("studio.db");
    std::fs::copy(&src, &studio_path).unwrap();
    {
        let c = rusqlite::Connection::open(&studio_path).unwrap();
        c.execute_batch("UPDATE meta SET v = 'studio' WHERE k = 'fleet_node'; UPDATE meta SET v = 'S' WHERE k = 'fleet_prefix'; DELETE FROM keys;").unwrap();
    }
    let mut one = Store::open(&src).unwrap();
    let mut fleet = Store::open(&studio_path).unwrap();
    assert_eq!(fleet.own(), "studio");
    m::rebuild(&mut one).unwrap();
    m::rebuild(&mut fleet).unwrap();
    let q = |s: &Store, sql: &str| -> Vec<String> { s.conn().prepare(sql).unwrap().query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect() };
    let handed = "SELECT id FROM memory WHERE expired_at IS NULL AND tier IN ('accepted', 'agent') ORDER BY id";
    let held = "SELECT id FROM memory WHERE expired_at IS NULL AND tier IN ('proposed', 'quarantined') ORDER BY id";
    let signers = "SELECT signer || ' ' || COUNT(*) FROM memory GROUP BY signer ORDER BY signer";
    println!("one hub: {} handed, {} held, signers {:?}", q(&one, handed).len(), q(&one, held).len(), q(&one, signers));
    println!("fleet:   {} handed, {} held, signers {:?}", q(&fleet, handed).len(), q(&fleet, held).len(), q(&fleet, signers));
    let embedding = f::embedding_on();
    println!("by meaning too: {embedding}");
    let mut differ = 0;
    let sets = std::env::var("WHEELHOUSE_BENCH_SETS").unwrap_or_default();
    for (file, slug) in sets.split(',').filter_map(|s| s.split_once('=')) {
        let text = std::fs::read_to_string(std::path::Path::new(&probes).join(file)).unwrap_or_else(|e| panic!("{file}: {e}"));
        let list: Vec<serde_json::Value> = serde_json::from_str(&text).unwrap();
        let mut ranks: [Vec<Option<usize>>; 2] = [Vec::new(), Vec::new()];
        for p in &list {
            let (Some(target_file), Some(question)) = (p["file"].as_str(), p["question"].as_str()) else { continue };
            let qv = if embedding { f::embed_query(question, &f::embed) } else { None };
            let mut got = [None, None];
            for (i, s) in [&one, &fleet].into_iter().enumerate() {
                let conn = s.conn();
                let target: Option<String> = conn.query_row("SELECT id FROM memory WHERE expired_at IS NULL AND repo = ?1 AND source = ?2", [slug, target_file], |r| r.get(0)).ok();
                let Some(target) = target else { continue };
                let g = f::gather(conn, slug, question, m::HANDED).unwrap();
                let cos = qv.as_ref().map(|v| f::cosines(&g, v)).unwrap_or_default();
                let ids = f::shortlist(&g, &cos, 20);
                got[i] = Some(ids.iter().position(|(id, _)| *id == target).map_or(99, |n| n + 1));
            }
            if got[0].is_none() {
                continue;
            }
            if got[0] != got[1] {
                differ += 1;
                println!("  {}: rank {:?} on one hub, {:?} in the fleet", p["id"], got[0], got[1]);
            }
            ranks[0].push(got[0]);
            ranks[1].push(got[1]);
        }
        for (i, name) in ["one hub", "fleet"].iter().enumerate() {
            let r = &ranks[i];
            let at = |k: usize| r.iter().filter(|x| x.is_some_and(|n| n <= k)).count();
            println!("{file} ({slug}), {name}: hit@1 {}/{n} hit@3 {}/{n} hit@5 {}/{n} hit@10 {}/{n}", at(1), at(3), at(5), at(10), n = r.len());
        }
    }
    assert_eq!(q(&one, handed), q(&fleet, handed), "a different set handed out");
    assert!(q(&fleet, held).len() <= q(&one, held).len(), "the fleet holds what one hub hands out");
    assert_eq!(differ, 0, "a probe's target ranks differently");
}

/// What the pen's rule in the database costs (`entries_pen`, fleet phase
/// 6): a cold seed of the whole record a batch at a time, and one batch of
/// 500 onto a store holding everything else, with the trigger and without.
#[test]
#[ignore]
fn bench_pen_trigger() {
    let dir = scratch("pen-trigger");
    let Some(src) = copy_of(&dir.0) else { return };
    let all: Vec<Stored> = all_entries(&src).into_iter().map(|(s, ..)| s).collect();
    let opened = |s: &Stored| -> anyhow::Result<crate::store::Opened<crate::record::Entry>> {
        let e = s.entry()?;
        Ok(crate::store::Opened { kind: e.kind.clone(), at: e.at.clone(), keyid: String::new(), with: e })
    };
    let fold = |s: &Stored, e: &crate::record::Entry, st: &mut Option<DocketState>| {
        st.get_or_insert_with(|| DocketState::new(&s.docket)).apply(&s.node, s.seq, &s.chain, e);
        true
    };
    // The busiest docket's last 500: the batch onto a full store.
    let busiest = {
        let mut n: std::collections::HashMap<&str, usize> = Default::default();
        for s in &all {
            *n.entry(s.docket.as_str()).or_default() += 1;
        }
        n.into_iter().max_by_key(|(_, c)| *c).map(|(d, _)| d.to_string()).unwrap()
    };
    let of: Vec<Stored> = all.iter().filter(|s| s.docket == busiest).cloned().collect();
    let last: Vec<Stored> = of[of.len().saturating_sub(500)..].to_vec();
    let first = last[0].seq;
    let rest: Vec<Stored> = all.iter().filter(|s| !(s.docket == busiest && s.seq >= first)).cloned().collect();
    for trigger in [true, false] {
        let (mut seeds, mut batches) = (Vec::new(), Vec::new());
        for run in 0..5 {
            let path = dir.0.join(format!("new-{trigger}-{run}.db"));
            let mut store = fresh_like(&src, &path);
            if !trigger {
                store.conn().execute_batch("DROP TRIGGER entries_pen").unwrap();
            }
            let t = Instant::now();
            for page in rest.chunks(crate::store::BATCH_MAX) {
                let b = store.insert_ordered_batch(None, page, opened, fold).unwrap();
                assert!(b.stopped.is_none(), "{:?}", b.stopped);
            }
            seeds.push(t.elapsed());
            let t = Instant::now();
            let b = store.insert_ordered_batch(None, &last, opened, fold).unwrap();
            assert!(b.stopped.is_none() && b.taken.len() == last.len(), "{:?}", b.stopped);
            batches.push(t.elapsed());
        }
        let ((slo, smid, shi), (blo, bmid, bhi)) = (median(seeds), median(batches));
        println!(
            "{}: cold seed of {} entries, min {slo:.0} / median {smid:.0} / max {shi:.0} ms; one batch of {} on {busiest}, min {blo:.1} / median {bmid:.1} / max {bhi:.1} ms",
            if trigger { "with the pen trigger" } else { "without it" },
            rest.len(),
            last.len()
        );
    }
}

/// A week's recap on a copy, step by step: the gather (under the lock a
/// docket at a time), the plan of transcripts, reading them, the kept
/// usage, and the finish.
#[test]
#[ignore]
fn bench_recap() {
    let dir = scratch("recap");
    let Some(src) = copy_of(&dir.0) else { return };
    let core = crate::hub::Core::new_as(Store::open(&src).unwrap(), crate::record::keys::Keyring::in_memory(), "you", crate::fleet::Identity::new("mbp", "D").unwrap()).unwrap();
    let shared = crate::hub::Shared::new(core);
    let now = time::OffsetDateTime::now_utc();
    let midnight = now.replace_time(time::Time::MIDNIGHT);
    let f = |t: time::OffsetDateTime| t.format(&time::format_description::well_known::Rfc3339).unwrap();
    let (since, until) = (f(midnight - time::Duration::days(6)), f(midnight + time::Duration::days(1)));
    for round in 0..3 {
        let t = Instant::now();
        let (out, work, names) = crate::recap::gather_shared(&shared, &since, &until).unwrap();
        let gathered = t.elapsed();
        let (from, read_from, to) = crate::recap::bounds(&shared.lock(), &since, &until, now.unix_timestamp()).unwrap();
        let t = Instant::now();
        let p = crate::recap::plan(&work);
        let planned = t.elapsed();
        drop(p);
        let t = Instant::now();
        let live = crate::recap::read(&work, read_from).rows;
        let read = t.elapsed();
        let t = Instant::now();
        let kept = shared.lock().store.usage_between(from, to).unwrap();
        let kept_t = t.elapsed();
        let t = Instant::now();
        let rows = crate::recap::merge(kept, live);
        let v = crate::recap::finish(out, &names, &rows, &crate::pricing::Prices::built_in(), "this week");
        let fin = t.elapsed();
        println!(
            "recap round {round}: gather {:.0} ms ({} dockets with work), plan {:.0} ms, read {:.0} ms, kept {:.0} ms ({} rows), finish {:.0} ms; {} tokens",
            ms(gathered),
            work.len(),
            ms(planned),
            ms(read),
            ms(kept_t),
            rows.len(),
            ms(fin),
            v["usage"]["tokens"]
        );
    }
}

// ---- P01: start overhead, two builds side by side ------------------------------------

/// A scratch hub for P01: its own home, state, socket and port, and a
/// fake-rex world whose new panes really run their argv, with a stand-in
/// `claude` (/bin/sleep run by a link named claude). The same as
/// scripts/runs-lib.sh's, for any `wh` binary.
struct StartHub {
    name: String,
    dir: PathBuf,
    port: u16,
    child: std::process::Child,
    /// On a real Rex (`scripts/p01-real-rex.sh`'s scratch server), not fake-rex.
    real: bool,
}

impl Drop for StartHub {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        // fake-rex's monitors end each pane's program when its world goes.
        let _ = std::fs::remove_file(self.dir.join("rex.json"));
        std::thread::sleep(Duration::from_millis(500));
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl StartHub {
    /// `rex`: the Rex command the hub calls, a scratch server's own
    /// (`scripts/p01-real-rex.sh`), or None for fake-rex.
    fn start(name: &str, wh: &std::path::Path, port: u16, rex: Option<&str>, rex_mode: Option<&str>, rex_server: Option<&str>) -> StartHub {
        let dir = std::env::temp_dir().join(format!("wh-p01-{name}-{}", std::process::id())).canonicalize().unwrap_or_else(|_| {
            let d = std::env::temp_dir().join(format!("wh-p01-{name}-{}", std::process::id()));
            std::fs::create_dir_all(&d).unwrap();
            d.canonicalize().unwrap()
        });
        for sub in ["bin", "real", "home/code/api", "state"] {
            std::fs::create_dir_all(dir.join(sub)).unwrap();
        }
        let link = |from: &std::path::Path, to: &std::path::Path| {
            let _ = std::fs::remove_file(to);
            std::os::unix::fs::symlink(from, to).unwrap();
        };
        link(std::path::Path::new("/bin/sleep"), &dir.join("real/claude"));
        let jq = std::process::Command::new("sh").args(["-c", "command -v jq"]).output().unwrap();
        link(std::path::Path::new(String::from_utf8_lossy(&jq.stdout).trim()), &dir.join("bin/jq"));
        let script = |p: PathBuf, text: String| {
            std::fs::write(&p, text).unwrap();
            std::fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        };
        let bin = dir.join("bin");
        script(bin.join("shell"), format!("#!/bin/sh\nPATH=\"{}:/usr/bin:/bin:/usr/sbin:/sbin\"\nexport PATH\nexec /bin/sh -c \"$2\"\n", bin.display()));
        script(bin.join("claude"), format!("#!/bin/sh\nprintf '\\033]7501;state=idle\\007'\nexec \"{}\" 3600\n", dir.join("real/claude").display()));
        let world = serde_json::json!({ "home": dir.join("home"), "exec_argv": true, "host_id": "host-p01", "instance_id": "rex-boot-1",
            "sessions": [{ "session_id": "session:wheelhouse", "label": "wheelhouse", "windows": [] }] });
        std::fs::write(dir.join("rex.json"), world.to_string()).unwrap();
        let settings_json = match rex_mode {
            Some(mode) => serde_json::json!({ "execution": { "rex": mode } }).to_string(),
            None => "{}".to_string(),
        };
        std::fs::write(dir.join("settings.json"), settings_json).unwrap();
        let scripts = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts");
        let log = std::fs::File::create(dir.join("hub.log")).unwrap();
        let mut cmd = std::process::Command::new(wh);
        cmd.arg("serve")
            .env_clear()
            .env("HOME", dir.join("home"))
            .env("USER", "you")
            .env("TMPDIR", std::env::temp_dir())
            .env("SHELL", bin.join("shell"))
            .env("PATH", format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", bin.display()))
            .env("WH_STATE", dir.join("state"))
            .env("WH_SOCKET", format!("/tmp/wh-p01-{name}-{}.sock", std::process::id()))
            .env("WH_HTTP", format!("127.0.0.1:{port}"))
            .env("WH_SETTINGS", dir.join("settings.json"))
            .env("WH_TAILNET", "off")
            .env("WH_NOTIFY", "off")
            .env("WH_LINEAR_OFF", "1")
            .env("WH_GH", "/usr/bin/false")
            .env("WH_TAILSCALE", "/usr/bin/false")
            .env("WH_RUNTIME", "rex")
            .env("WH_REX", rex.map_or_else(|| scripts.join("fake-rex"), PathBuf::from))
            .env("WH_WORLD", dir.join("rex.json"))
            .env("WH_HC", "/usr/bin/false")
            .env("WH_HERDR_APP", "/usr/bin/true")
            .env("WH_REVIEW_CONFIG", dir.join("none.lua"))
            .env("WH_BUILD_CONFIG", dir.join("none.lua"))
            .env("WH_BUILD_DATA", dir.join("build"))
            .env("WH_REVIEW_DATA", dir.join("review"))
            .stdout(log.try_clone().unwrap())
            .stderr(log);
        if let Some(sock) = rex_server {
            cmd.env("REX_SERVER", sock);
        }
        let child = cmd.spawn().unwrap();
        StartHub { name: name.to_string(), dir, port, child, real: rex.is_some() }
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    /// Until it answers, and (a build with runs) its worker's link registered.
    async fn ready(&self, client: &reqwest::Client) {
        for _ in 0..240 {
            if client.get(self.url("/api/state")).header("x-wheelhouse", "1").send().await.is_ok_and(|r| r.status().is_success()) {
                let w = client.get(self.url("/api/v1/workers")).header("x-wheelhouse", "1").send().await;
                match w {
                    Ok(r) if r.status() == reqwest::StatusCode::NOT_FOUND => return,
                    Ok(r) if r.status().is_success() => {
                        let v: serde_json::Value = r.json().await.unwrap_or_default();
                        if v["workers"].as_array().is_some_and(|w| !w.is_empty() && w.iter().all(|w| !w["last_seen_at"].is_null())) {
                            return;
                        }
                    }
                    _ => {}
                }
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        panic!("{}'s hub didn't get ready: {}", self.name, std::fs::read_to_string(self.dir.join("hub.log")).unwrap_or_default());
    }

    fn panes(&self) -> Vec<serde_json::Value> {
        let v: serde_json::Value = std::fs::read_to_string(self.dir.join("rex.json")).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        v["sessions"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|s| s["windows"].as_array().cloned().unwrap_or_default())
            .flat_map(|w| w["blocks"].as_array().cloned().unwrap_or_default())
            .collect()
    }

    /// One start as `wh start` sends it (POST /api/agents/start, with a
    /// request ID of its own), timed from the request to its answer. Then
    /// its stand-in agent ends and its pane closes, so each start finds the
    /// world as the first did.
    async fn start_once(&self, client: &reqwest::Client) -> Duration {
        let cwd = self.dir.join("home/code/api");
        let body = serde_json::json!({ "app": "claude-code", "cwd": cwd, "prompt": "P01", "title": null, "docket": null, "host": null });
        let id = crate::worker::journal::random_id().hex();
        let t = Instant::now();
        let r = client.post(self.url("/api/agents/start")).header("x-wheelhouse", "1").header("x-wh-request-id", id).json(&body).send().await.unwrap();
        let status = r.status();
        let text = r.text().await.unwrap_or_default();
        let took = t.elapsed();
        assert_eq!(status, reqwest::StatusCode::OK, "{}'s start: {text}", self.name);
        // On a real Rex the panes stay until its scratch server goes. The
        // next start waits until the hub has read this one's pane (its
        // process changes twice: the wrapper, then the agent), as the
        // fake-rex run's wait for the pane to close does; back to back, a
        // start meets the last one's reads (`WHEELHOUSE_BENCH_PAUSE_MS=0`).
        if self.real {
            let pause = std::env::var("WHEELHOUSE_BENCH_PAUSE_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(1000);
            tokio::time::sleep(Duration::from_millis(pause)).await;
            return took;
        }
        let mut pid = None;
        for _ in 0..200 {
            pid = self.panes().iter().find(|b| b["process"] == "claude").and_then(|b| b["pid"].as_u64());
            if pid.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let pid = pid.unwrap_or_else(|| panic!("{}'s stand-in agent never ran: {:?}", self.name, self.panes()));
        crate::control::dispatch::tests::kill_pane_pid(pid, &self.dir);
        for _ in 0..200 {
            if self.panes().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        took
    }
}

/// The nearest-rank percentile `p` (0 to 100) of sorted times, in ms.
fn percentile(sorted: &[Duration], p: f64) -> f64 {
    let rank = ((p / 100.0) * sorted.len() as f64).ceil().max(1.0) as usize;
    ms(sorted[rank.min(sorted.len()) - 1])
}

/// P01 (docs/fleet-v2.md §1, M1's acceptance; §14.2, M1-F): the local p95
/// from `wh start` to its HTTP 200, the same way for two builds, side by
/// side on stand-ins: each a scratch hub with fake-rex running each pane's
/// argv (the M1 head's wrapper registers, is activated and execs; the
/// older build's pane runs the agent at once). Starts alternate between
/// the two, the first of each pair switching every round, so the Mac's
/// load falls on both alike. The bar: B's p95 within 10% of A's.
///
/// ```sh
/// WHEELHOUSE_BENCH_WH_A=<3cea05b's wh> [WHEELHOUSE_BENCH_WH_B=<wh>] [WHEELHOUSE_BENCH_N=50] \
///   [WHEELHOUSE_BENCH_PORT=17950] cargo test --release bench_start_p95 -- --ignored --nocapture
/// ```
///
/// On real Rex, each hub on a scratch Rex server of its own (never your
/// own server, its socket or the Rex app): `scripts/p01-real-rex.sh`,
/// which sets `WHEELHOUSE_BENCH_REX_A` and `_B` to the Rex commands for
/// those servers.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore]
async fn bench_start_p95() {
    let Ok(a) = std::env::var("WHEELHOUSE_BENCH_WH_A") else {
        eprintln!("WHEELHOUSE_BENCH_WH_A isn't set (the build to compare with, such as 3cea05b's wh): nothing measured");
        return;
    };
    let b = std::env::var("WHEELHOUSE_BENCH_WH_B").map(PathBuf::from).unwrap_or_else(|_| std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("target/release/wh"));
    let n: usize = std::env::var("WHEELHOUSE_BENCH_N").ok().and_then(|v| v.parse().ok()).unwrap_or(50);
    let port: u16 = std::env::var("WHEELHOUSE_BENCH_PORT").ok().and_then(|v| v.parse().ok()).unwrap_or(17950);
    let rex_a = std::env::var("WHEELHOUSE_BENCH_REX_A").ok();
    let rex_b = std::env::var("WHEELHOUSE_BENCH_REX_B").ok();
    let mode_a = std::env::var("WHEELHOUSE_BENCH_REX_MODE_A").ok();
    let mode_b = std::env::var("WHEELHOUSE_BENCH_REX_MODE_B").ok();
    let srv_a = std::env::var("WHEELHOUSE_BENCH_REX_SERVER_A").ok();
    let srv_b = std::env::var("WHEELHOUSE_BENCH_REX_SERVER_B").ok();
    assert_eq!(rex_a.is_some(), rex_b.is_some(), "WHEELHOUSE_BENCH_REX_A and _B go together: a scratch Rex server each");
    let hubs = [
        StartHub::start("a", std::path::Path::new(&a), port, rex_a.as_deref(), mode_a.as_deref(), srv_a.as_deref()),
        StartHub::start("b", &b, port + 1, rex_b.as_deref(), mode_b.as_deref(), srv_b.as_deref()),
    ];
    println!("P01 on {}", if rex_a.is_some() { "real Rex (two scratch servers)" } else { "fake-rex" });
    let client = reqwest::Client::builder().timeout(Duration::from_secs(60)).build().unwrap();
    let modes = [mode_a.as_deref(), mode_b.as_deref()];
    for (idx, h) in hubs.iter().enumerate() {
        h.ready(&client).await;
        // Warm: the first starts read Rex and its hosts for the first time.
        for _ in 0..3 {
            h.start_once(&client).await;
        }
        match modes[idx] {
            Some(expected) => {
                let resp = client
                    .get(h.url("/api/v1/worker/status"))
                    .header("x-wheelhouse", "1")
                    .send()
                    .await
                    .unwrap_or_else(|e| panic!("P01 {}: GET /api/v1/worker/status failed: {e}", h.name));
                let status = resp.status();
                let body = resp.text().await.unwrap_or_else(|e| panic!("P01 {}: reading /api/v1/worker/status failed: {e}", h.name));
                assert!(status.is_success(), "P01 {}: /api/v1/worker/status returned {status}: {body}", h.name);
                let v: serde_json::Value = serde_json::from_str(&body).unwrap_or_else(|e| panic!("P01 {}: /api/v1/worker/status invalid JSON ({e}): {body}", h.name));
                let backend = v["rex"]["backend"].as_str().unwrap_or_else(|| panic!("P01 {}: missing rex.backend in {v}", h.name));
                let why = v["rex"]["why"].as_str().unwrap_or("");
                println!("P01 {}: rex backend = {backend} ({why})", h.name);
                if expected == "api" || expected == "cli" {
                    assert_eq!(backend, expected, "P01 {}: expected rex backend {expected}, got {backend} ({why})", h.name);
                }
            }
            None => {
                if let Ok(resp) = client.get(h.url("/api/v1/worker/status")).header("x-wheelhouse", "1").send().await
                    && resp.status().is_success()
                    && let Ok(v) = resp.json::<serde_json::Value>().await
                    && let Some(backend) = v["rex"]["backend"].as_str()
                {
                    let why = v["rex"]["why"].as_str().unwrap_or("");
                    println!("P01 {}: rex backend = {backend} ({why})", h.name);
                }
            }
        }
    }
    let mut times: [Vec<Duration>; 2] = [Vec::new(), Vec::new()];
    for round in 0..n {
        let order = if round % 2 == 0 { [0, 1] } else { [1, 0] };
        for k in order {
            times[k].push(hubs[k].start_once(&client).await);
        }
    }
    let mut p95 = [0.0; 2];
    let label_a = match mode_a.as_deref() {
        Some(m) => format!("A ({m}) {a}"),
        None => format!("A {a}"),
    };
    let label_b = match mode_b.as_deref() {
        Some(m) => format!("B ({m}) {}", b.display()),
        None => format!("B {}", b.display()),
    };
    for (k, label) in [(0, label_a), (1, label_b)] {
        let mut v = times[k].clone();
        v.sort();
        p95[k] = percentile(&v, 95.0);
        let mean = v.iter().map(|d| ms(*d)).sum::<f64>() / v.len() as f64;
        println!(
            "P01 {label}: n {}, min {:.0} ms, p50 {:.0} ms, mean {:.0} ms, p95 {:.0} ms, max {:.0} ms",
            v.len(),
            ms(v[0]),
            percentile(&v, 50.0),
            mean,
            p95[k],
            ms(v[v.len() - 1])
        );
        println!("P01 {label}: every start, in ms: {:?}", times[k].iter().map(|d| ms(*d).round() as u64).collect::<Vec<_>>());
    }
    let ratio = p95[1] / p95[0];
    println!("P01: B's p95 is {:.2}x A's ({}; the bar is within 10%)", ratio, if ratio <= 1.10 { "within the bar" } else { "over the bar" });
}
