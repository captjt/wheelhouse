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
    let mut store = Store::open(&dir.0.join("new.db")).unwrap();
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
    let mut store = Store::open(&dir.0.join("new.db")).unwrap();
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
    let (a, b) = (states_of(src), states_of(new));
    let differ: Vec<&String> = a.keys().filter(|k| a.get(*k) != b.get(*k)).collect();
    println!("  states: {} in the source, {} folded, {} differ", a.len(), b.len(), differ.len());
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

/// Adds the time from its start to when it's dropped to a total.
struct Lap<'a>(&'a std::cell::Cell<Duration>, Instant);

impl Drop for Lap<'_> {
    fn drop(&mut self) {
        self.0.set(self.0.get() + self.1.elapsed());
    }
}
