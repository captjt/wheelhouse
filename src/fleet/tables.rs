//! Every table a hub keeps, classed (docs/fleet.md, "Every table,
//! classed"): on the record, derived from it, or node-local by design.
//! Only the record crosses to a peer (`/fleet/v1/changes`, `strands`, and
//! the files its entries name), and a peer can send nothing else: what it
//! sends goes into `entries`, and what's derived is folded here from them.

/// What a table is, for the fleet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    /// The record: signed entries, and the files they name. Replicated.
    Record,
    /// Worked out from the record (or from this Mac's own files), and made
    /// again from them: each node makes its own. Never sent.
    Derived,
    /// This node's own, by design: never sent, never taken from a peer.
    Local,
}

/// Each table by name, its class, and the fleet's rule for it.
pub const TABLES: &[(&str, Class, &str)] = &[
    (
        "entries",
        Class::Record,
        "Each docket's one chain, written by the node holding its pen. Served to a peer under fleet.serve (and what this hub wrote under another's pen, back to its home); a peer's taken in only after admission, and only while the pen is the peer's",
    ),
    ("blobs", Class::Record, "Files an entry names, served only when a served entry names them. A staged image no entry names yet stays here"),
    ("dockets", Class::Derived, "Each docket's state, folded from its entries on each node"),
    ("memory", Class::Derived, "The memory projection, folded from memory entries on each node"),
    ("memory_fts", Class::Derived, "The memory projection's search index"),
    ("memory_alt", Class::Derived, "Other words a model wrote for a memory, on this Mac: made again here for a copied one"),
    ("memory_entry", Class::Derived, "Every memory entry held, from every node: what the memory fold reads"),
    ("memory_vecs", Class::Derived, "Embeddings made on this Mac, by the text embedded: made here for a copied memory"),
    ("memory_log", Class::Local, "What this hub handed its agents"),
    (
        "meta",
        Class::Local,
        "This node's settings in the store: its node id and prefix, docket count, journal id, memory dockets by repo, controllers' switches and when each was turned on",
    ),
    ("keys", Class::Local, "This node's own keys by name. The fleet's keys are on F-0's roster"),
    ("messages", Class::Local, "Message numbers and delivery. The content is on the record; the entry id is the shared name"),
    ("prompt_queue", Class::Local, "Prompts queued for this node's panes: they stay with the pane's node"),
    ("push_subs", Class::Local, "Web Push subscriptions to this hub: only the phone origin's matter (phase 5)"),
    (
        "review_prs",
        Class::Local,
        "Review's working state per PR: with the controller's node; when Review moves, the open PRs' rows go to the other Mac in a signed hand-over, never their history",
    ),
    ("build_tasks", Class::Local, "Build's working state per task: with its docket's node, never moved; when Build's intake moves, only the keys it handled go"),
    ("team_outbox", Class::Local, "Entries signed for a Teams workspace, waiting to be ordered"),
    ("staged_images", Class::Local, "Images put up and not sent yet"),
    ("usage", Class::Local, "Token use per transcript on this Mac: its own part of the recap across Macs"),
    ("entries_journal", Class::Local, "This store's last journal number: its own count, never a peer's"),
    ("fleet_peers", Class::Local, "Each peer and the cursor into its journal: disposable, made again from its inventory"),
    ("fleet_halted", Class::Local, "A peer's strand this hub stopped following (a fork), and why"),
    ("fleet_work", Class::Local, "Each docket's worktree handed over with its pen, given or taken here: kept, never deleted by the hub"),
    ("fleet_writes", Class::Local, "Each time this hub would have written to a peer's docket: the count phase 6 is decided on"),
    ("fleet_servers", Class::Local, "Runtime servers and the node each belongs to: this hub touches only its own"),
    ("fleet_files", Class::Local, "Which docket's entries name each file: made again from the entries, so a file goes only with a served docket"),
    ("fleet_seen", Class::Local, "Peers' and workers' requests that wrote here lately: none is taken twice, even across a restart"),
    ("fleet_nodes", Class::Derived, "The fleet log's nodes as the pen's rule in the database reads them: each one's prefix, and whether it's revoked. Made again from F-0"),
    ("fleet_sent", Class::Local, "Messages this Mac sent another for one of its panes or you, for 30 days: a reply reaches only who sent one"),
    ("fleet_typed", Class::Local, "Messages another Mac typed into a pane in the last 6 hours: a prompt in their words is never written as yours"),
    // Fleet v2's control plane: every table is this
    // node's own, and each is still essential to recovery, since the signed
    // log can't rebuild runs in flight, cursors, pending commands or
    // unconsumed activations.
    ("exec_workers", Class::Local, "Workers this control plane enrolled, and their grants: the control plane's own"),
    ("exec_runtimes", Class::Local, "Which worker drives each runtime installation: one driver each"),
    ("exec_providers", Class::Local, "Providers enrolled here, and their pools"),
    ("exec_invites", Class::Local, "One-use enrollment codes, by hash only"),
    ("exec_runs", Class::Local, "Runs and their state: the record keeps their milestones"),
    ("exec_requests", Class::Local, "Each request ID's run and first response, for replay"),
    ("exec_owner_commands", Class::Local, "Each owner command ID's result, for replay"),
    ("exec_owner_tokens", Class::Local, "Cryptographic owner client token SHA-256 hashes"),
    ("exec_adopted_panes", Class::Local, "Hand-opened remote Rex panes adopted onto dockets"),
    ("exec_attempts", Class::Local, "Each run's attempts, placement and phase"),
    ("exec_bindings", Class::Local, "Each attempt's runtime target and generation"),
    ("exec_activations", Class::Local, "One-time activations issued, and their fate"),
    ("exec_allocations", Class::Local, "Slots and permits held per attempt"),
    ("exec_outbox", Class::Local, "Commands to each worker or provider, until acknowledged"),
    ("exec_events", Class::Local, "Every worker event taken or refused, by stream and sequence"),
    ("exec_cursors", Class::Local, "The committed cursor per worker stream"),
    ("exec_receipts", Class::Local, "Terminal receipts per attempt; their bytes are blobs the record names"),
    ("exec_deliveries", Class::Local, "Input sent to bindings, and how it went"),
    ("exec_tokens", Class::Local, "Run-scoped wh credentials, by hash only"),
    ("exec_audit", Class::Local, "Owner actions on workers, providers and invites"),
    ("exec_canceled_lost", Class::Local, "Attempts marked lost while their run was canceled: their panes still close"),
    ("exec_record_outbox", Class::Local, "Run entries waiting for their docket's pen to come back. Essential for disaster recovery: they're on no record yet"),
    // M3.
    ("exec_worker_keys", Class::Local, "Every key a worker held, by enrollment: the control plane's own"),
    ("exec_pools", Class::Local, "Host pools the owner defined"),
    ("exec_changes", Class::Local, "Change rows for clients' cursors; rebuilt as a new epoch if lost"),
    // M4.
    (
        "exec_effects",
        Class::Local,
        "Outward effects ledger (propose, authorize, send, confirm or unknown). Essential for disaster recovery: the signed log can't rebuild what was sent",
    ),
    ("exec_lineages", Class::Local, "Each Build's writable workspace lineage, its home worker, generation and verified checkpoint. Essential for recovery"),
    ("exec_checkpoints", Class::Local, "Verified and pending workspace checkpoints per lineage, by manifest digest. Essential for recovery"),
    ("exec_results", Class::Local, "Role results handed back by workers (drafts, verdicts, plans, bundles). Essential for recovery"),
];

/// A table's class, if it's classed.
pub fn class(table: &str) -> Option<Class> {
    TABLES.iter().find(|(t, _, _)| *t == table).map(|(_, c, _)| *c)
}

/// Tables SQLite makes for one that's classed (an FTS index's shadows).
fn shadow(table: &str) -> bool {
    table.starts_with("sqlite_") || ["memory_fts_data", "memory_fts_idx", "memory_fts_docsize", "memory_fts_config", "memory_fts_content"].contains(&table)
}

/// Every table a store has that isn't classed: none, or the store has a
/// table nobody decided about (a test fails on one).
pub fn unclassed(conn: &rusqlite::Connection) -> anyhow::Result<Vec<String>> {
    let mut st = conn.prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")?;
    let names: Vec<String> = st.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    Ok(names.into_iter().filter(|n| !shadow(n) && class(n).is_none()).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A new table is classed before it ships: on the record, derived, or
    /// this node's own. And every classed table is one a store has.
    #[test]
    fn every_table_is_classed() {
        let s = crate::store::Store::in_memory().unwrap();
        let conn = s.conn_for_tests();
        assert_eq!(unclassed(conn).unwrap(), Vec::<String>::new(), "class these in fleet::tables and docs/fleet.md");
        let mut st = conn.prepare("SELECT name FROM sqlite_master WHERE type = 'table'").unwrap();
        let have: Vec<String> = st.query_map([], |r| r.get(0)).unwrap().collect::<rusqlite::Result<_>>().unwrap();
        for (t, _, _) in TABLES {
            assert!(have.iter().any(|h| h == t), "{t} is classed but no store has it");
        }
        // Only the record is replicated.
        let record: Vec<&str> = TABLES.iter().filter(|(_, c, _)| *c == Class::Record).map(|(t, _, _)| *t).collect();
        assert_eq!(record, ["entries", "blobs"]);
    }

    /// The doc's table says what the code says.
    #[test]
    fn the_doc_classes_every_table_as_the_code_does() {
        let doc = include_str!("../../docs/fleet.md");
        for (t, c, _) in TABLES {
            let word = match c {
                Class::Record => "On the record",
                Class::Derived => "Derived",
                Class::Local => "Node-local",
            };
            let row = doc.lines().find(|l| l.starts_with(&format!("| `{t}` |"))).unwrap_or_else(|| panic!("docs/fleet.md doesn't class {t}"));
            assert!(row.contains(word), "docs/fleet.md classes {t} otherwise: {row}");
        }
    }
}
