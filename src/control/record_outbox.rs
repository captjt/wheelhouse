//! Record entries a committed edge names that this hub can't sign now,
//! because the docket's pen is away (docs/fleet-v2.md §5.2, §6.2, V2). The
//! edge's control rows always commit; its entries wait in
//! `exec_record_outbox`, in order, and go on the record when the docket is
//! writable here again: on the pen's return, before `agents::settle`
//! (§5.4 #6), and at boot. Never dropped: `wh doctor` lists what waits.

use anyhow::Result;
use rusqlite::{Connection, params};
use serde_json::Value;

use crate::execution::ids::RunId;
use crate::hub::{Core, Signer, Unwritable, Who};
use crate::record::Stored;
use crate::store::Tx;

/// An entry a run's edge writes as the hub (`Who::Hub`, witnessed).
pub struct RunEntry<'a> {
    pub docket: &'a str,
    pub kind: &'a str,
    pub body: Option<String>,
    pub data: Value,
    pub blobs: Vec<String>,
    pub run: RunId,
    /// The attempt; none for a run's own entry (R2).
    pub n: Option<u32>,
}

/// What became of an entry an edge wrote.
#[derive(Clone, Debug)]
pub enum Written {
    /// On the record now.
    Stored(Stored),
    /// Waiting for the docket's pen, at this place in the queue.
    Queued(i64),
    /// Not kept: its docket was shared after the fact (V11d's backstop, which
    /// V11d's own rule should leave unreached). Why, for the event's row.
    Dropped(String),
}

/// Sign `e` as the hub and store it; or queue it (V2): when its docket's
/// pen is away, and whenever entries already wait for that docket, so it
/// never goes on the record ahead of them. A queued entry is kept, so it
/// isn't counted as a write this Mac skipped. Any other refusal is an
/// error.
pub fn write(tx: &mut Tx<'_>, s: &mut Signer<'_>, e: RunEntry<'_>) -> Result<Written> {
    let writable = s.writable(tx, e.docket);
    // V11d's backstop: an admitted transition never fails because its docket
    // was shared after the fact. It commits; its entry is dropped, and said.
    if let Err(Unwritable::Shared { .. }) = &writable {
        let what = e.data["event"].as_str().map(|ev| format!("{} {ev}", e.kind)).unwrap_or_else(|| e.kind.to_string());
        let note = format!("{}'s {what} for run {} wasn't kept: {} was shared after it", e.docket, e.run.short(), e.docket);
        say!("runs: {note}");
        return Ok(Written::Dropped(note));
    }
    let away = matches!(writable, Err(Unwritable::PenAway { .. }));
    if away || waits(tx.conn(), e.docket)? {
        return Ok(Written::Queued(queue(tx.conn(), &e, &crate::time::now_ms())?));
    }
    let staged = s.sign(tx, e.docket, e.kind, &Who::Hub, e.body.clone(), e.data.clone(), e.blobs.clone())?;
    Ok(Written::Stored(tx.append_staged(&staged)?))
}

/// Whether entries wait for `docket`.
pub fn waits(c: &Connection, docket: &str) -> Result<bool> {
    Ok(c.query_row("SELECT EXISTS (SELECT 1 FROM exec_record_outbox WHERE docket = ?1)", [docket], |r| r.get(0))?)
}

/// Queue `e` for its docket's pen. Its place: the next `seq`.
pub fn queue(c: &Connection, e: &RunEntry<'_>, at: &str) -> Result<i64> {
    let seq: i64 = c.query_row("SELECT COALESCE(MAX(seq), 0) + 1 FROM exec_record_outbox", [], |r| r.get(0))?;
    let blobs = (!e.blobs.is_empty()).then(|| serde_json::to_string(&e.blobs)).transpose()?;
    c.execute(
        "INSERT INTO exec_record_outbox (seq, docket, kind, body, data, blobs, run_id, n, queued_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![seq, e.docket, e.kind, e.body, serde_json::to_string(&e.data)?, blobs, e.run.hex(), e.n, at],
    )?;
    Ok(seq)
}

/// One queued entry.
#[derive(Clone, Debug, PartialEq)]
pub struct Queued {
    pub seq: i64,
    pub docket: String,
    pub kind: String,
    pub body: Option<String>,
    pub data: Value,
    pub blobs: Vec<String>,
    pub queued_at: String,
}

/// What waits for `docket`'s pen, in order.
pub fn queued(c: &Connection, docket: &str) -> Result<Vec<Queued>> {
    let mut st = c.prepare("SELECT seq, docket, kind, body, data, blobs, queued_at FROM exec_record_outbox WHERE docket = ?1 ORDER BY seq")?;
    let rows = st
        .query_map([docket], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, Option<String>>(5)?,
                r.get::<_, String>(6)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    rows.into_iter()
        .map(|(seq, docket, kind, body, data, blobs, queued_at)| {
            Ok(Queued { seq, docket, kind, body, data: serde_json::from_str(&data)?, blobs: blobs.map(|b| serde_json::from_str(&b)).transpose()?.unwrap_or_default(), queued_at })
        })
        .collect()
}

/// Each docket with entries waiting: how many, and since when (the oldest).
/// What `wh doctor` lists: "D-62: 2 run entries wait for its pen, queued …".
pub fn waiting(c: &Connection) -> Result<Vec<(String, i64, String)>> {
    let mut st = c.prepare("SELECT docket, COUNT(*), MIN(queued_at) FROM exec_record_outbox GROUP BY docket ORDER BY MIN(seq)")?;
    let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// §5.4 #6: `docket` is writable here again. In one commit, each entry
/// queued for it is signed as the hub in order, its `data` gaining
/// `queued_at`, appended, and taken off the queue. A docket whose pen is
/// still away keeps them all. The count drained.
pub fn drain(core: &mut Core, docket: &str) -> Result<usize> {
    if !waits(core.store.conn(), docket)? {
        return Ok(0);
    }
    let (n, _) = core.commit(&[Who::Hub], |tx, s| drain_in(tx, s, docket))?;
    Ok(n)
}

/// `drain`, in the caller's transaction: what waits for `docket` goes on
/// the record first, when the docket is writable here. For an entry that
/// must go straight on the record (an agent starting, A11), so it never
/// overtakes what waits. None, while the pen is away.
pub fn drain_in(tx: &mut Tx<'_>, s: &mut Signer<'_>, docket: &str) -> Result<usize> {
    if s.writable(tx, docket).is_err() {
        return Ok(0);
    }
    let rows = queued(tx.conn(), docket)?;
    for q in &rows {
        let mut data = q.data.clone();
        if let Some(m) = data.as_object_mut() {
            m.insert("queued_at".into(), Value::String(q.queued_at.clone()));
        }
        let staged = s.sign(tx, &q.docket, &q.kind, &Who::Hub, q.body.clone(), data, q.blobs.clone())?;
        tx.append_staged(&staged)?;
        tx.conn().execute("DELETE FROM exec_record_outbox WHERE seq = ?1", [q.seq])?;
    }
    Ok(rows.len())
}

/// At boot: drain every docket with entries waiting that's writable here.
/// One that isn't keeps them. The count drained, all dockets together.
pub fn drain_at_boot(core: &mut Core) -> usize {
    let dockets = match waiting(core.store.conn()) {
        Ok(w) => w,
        Err(e) => {
            say!("runs: couldn't read the entries waiting for a pen: {e:#}");
            return 0;
        }
    };
    let mut total = 0;
    for (docket, _, _) in dockets {
        if !core.writable(&docket) {
            continue;
        }
        match drain(core, &docket) {
            Ok(n) => total += n,
            Err(e) => say!("runs: {docket}: its waiting entries didn't go on the record: {e:#}"),
        }
    }
    total
}

#[cfg(test)]
mod tests;
