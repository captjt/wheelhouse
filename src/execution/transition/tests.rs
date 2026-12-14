//! The generated tests: every `(phase, prior, kind) × event × actor` input,
//! walked against the one table, `EDGES`.

use super::*;
use std::collections::{BTreeMap, BTreeSet, HashSet};

/// Every event, with every value of the facts its guards read.
fn events() -> Vec<Event> {
    let mut out = vec![
        Event::Reserved,
        Event::Declined,
        Event::Preparing,
        Event::Prepared,
        Event::PrepareFailed,
        Event::Bound,
        Event::Registered,
        Event::CreateUncertain,
        Event::Started,
        Event::ActivationRefused,
        Event::WrapperGone,
        Event::NotAdmitted,
        Event::Waiting,
        Event::Resumed,
        Event::Suspended,
        Event::Finishing,
        Event::Ended,
        Event::Rebound,
        Event::CapacityReserved,
        Event::CapacityDeclined,
        Event::SandboxSuspended,
        Event::Activate,
        Event::Cancel,
        Event::Release,
        Event::SessionStart,
        Event::Void,
        Event::NewBoot,
        Event::Revoked,
        Event::Conflict,
        Event::Resolve,
        Event::Supersede,
        Event::MarkLost,
        Event::BasicCreated,
        Event::BasicNotCreated,
        Event::BasicUnknown,
        Event::Adopted,
        Event::Stalled,
        Event::Withdraw,
        Event::SourceFailed,
    ];
    out.extend((0..=MAX_SPAWN + 1).map(|spawn| Event::NotCreated { spawn }));
    out.extend([false, true].map(|waiting| Event::Woken { waiting }));
    for never_started in [false, true] {
        for process_gone in [false, true] {
            out.push(Event::Stopped { never_started, process_gone });
        }
    }
    out.extend(Evidence::ALL.map(Event::Reconcile));
    out
}

/// Every attempt: each phase, with no prior or any prior, of each kind.
fn attempts() -> Vec<Attempt> {
    let mut out = Vec::new();
    for phase in AttemptPhase::ALL {
        for prior in std::iter::once(None).chain(AttemptPhase::ALL.map(Some)) {
            for kind in AttemptKind::ALL {
                out.push(Attempt { phase, prior, kind });
            }
        }
    }
    out
}

/// The rows whose key matches and whose guard passes, found without `step()`.
fn passing(a: &Attempt, e: &Event, actor: Actor) -> Vec<&'static Row> {
    EDGES.iter().filter(|r| r.from.contains(&a.phase) && r.on.contains(&(e.on(), actor)) && r.guard.passes(a, e)).collect()
}

fn resolve(r: &Row, a: &Attempt) -> AttemptPhase {
    match r.to {
        Target::Phase(p) => p,
        Target::Same => a.phase,
        Target::Prior => a.prior.expect("a prior target needs a prior phase"),
    }
}

#[test]
fn no_two_guards_pass_for_one_input_and_step_agrees() {
    let (mut accepted, mut refused, mut inputs) = (0, 0, 0);
    for a in attempts() {
        for e in events() {
            for actor in Actor::ALL {
                inputs += 1;
                let rows = passing(&a, &e, actor);
                assert!(rows.len() <= 1, "{a:?} {e:?} {actor:?} passes {:?}", rows.iter().map(|r| r.edge).collect::<Vec<_>>());
                match (rows.first(), step(&a, &e, actor)) {
                    (Some(r), Ok(s)) => {
                        assert_eq!(s, Step { edge: r.edge, to: resolve(r, &a) }, "{a:?} {e:?} {actor:?}");
                        accepted += 1;
                    }
                    (None, Err(x)) => {
                        assert_eq!(x.reason, Refusal::NoEdge, "{a:?} {e:?} {actor:?}");
                        assert!(!x.to_string().is_empty());
                        refused += 1;
                    }
                    (want, got) => panic!("{a:?} {e:?} {actor:?}: the table says {:?}, step says {got:?}", want.map(|r| r.edge)),
                }
            }
        }
    }
    assert_eq!(accepted + refused, inputs);
    assert!(accepted > 0 && refused > 0);
}

#[test]
fn every_key_in_the_table_is_accepted_with_its_target() {
    let all = attempts();
    let evs = events();
    for r in EDGES {
        for &phase in r.from {
            for &(on, actor) in r.on {
                let mut hits = 0;
                for a in all.iter().filter(|a| a.phase == phase) {
                    for e in evs.iter().filter(|e| e.on() == on) {
                        if r.guard.passes(a, e) {
                            hits += 1;
                            assert_eq!(step(a, e, actor), Ok(Step { edge: r.edge, to: resolve(r, a) }), "{} from {phase:?} on {on:?} by {actor:?}: {a:?} {e:?}", r.edge);
                        }
                    }
                }
                assert!(hits > 0, "{} from {phase:?} on {on:?} by {actor:?}: no input passes its guard {}", r.edge, r.guard.name());
            }
        }
    }
}

#[test]
fn every_combination_off_the_table_is_refused_with_no_edge() {
    let keys: HashSet<(AttemptPhase, On, Actor)> = EDGES.iter().flat_map(|r| r.from.iter().flat_map(move |&p| r.on.iter().map(move |&(on, actor)| (p, on, actor)))).collect();
    for a in attempts() {
        for e in events() {
            for actor in Actor::ALL {
                if !keys.contains(&(a.phase, e.on(), actor)) {
                    let x = step(&a, &e, actor).expect_err("off the table");
                    assert_eq!((x.reason, x.edges.as_slice()), (Refusal::NoEdge, &[][..]), "{a:?} {e:?} {actor:?}");
                }
            }
        }
    }
}

/// The counts the report gives: edge ids against §4.2, rows, and keys.
#[test]
fn the_table_has_every_edge_of_section_4() {
    let in_rows: BTreeSet<Edge> = EDGES.iter().map(|r| r.edge).collect();
    let begins: BTreeSet<Edge> = BEGINS.iter().map(|b| b.edge).collect();
    assert!(in_rows.is_disjoint(&begins));
    let used: BTreeSet<Edge> = in_rows.union(&begins).copied().collect();
    assert_eq!(used, Edge::ALL.into_iter().collect(), "every edge id is used, and none twice over");
    // §4.2 lists A1–A32 with A8a, A19t, A20a, A20b, A23a, A31n and A31u, less
    // A13 (removed, N10): 38. Round 4 adds A31a (V1) and A33 (V8), and A17's
    // two targets need two ids (A17, A17w, V7): 41. V10 adds A31s, A31ns and
    // A31us: 44. V11 adds A20u: 45. V13 adds A8s: 46. V14d adds A21u: 47.
    // M3 adds A3w and A6r (§27.1): 49. M4 adds A3b (§27.1): 50.
    assert_eq!(Edge::ALL.len(), 50);
    assert_eq!((begins.len(), in_rows.len()), (3, 47));
    assert_eq!(EDGES.len(), 50, "A12, A20 and A29 take two rows each");
    let keys: usize = EDGES.iter().map(|r| r.from.len() * r.on.len()).sum();
    let distinct: HashSet<(AttemptPhase, On, Actor, Guard)> =
        EDGES.iter().flat_map(|r| r.from.iter().flat_map(move |&p| r.on.iter().map(move |&(on, actor)| (p, on, actor, r.guard)))).collect();
    assert_eq!(keys, distinct.len(), "no (phase, event, actor, guard) key is listed twice");
    assert_eq!(keys, 134, "132 in M3, plus M4's A3b from Offered and Reserved");
}

#[test]
fn an_edge_has_one_target_and_ends_with_its_outcomes() {
    let mut targets: BTreeMap<Edge, Target> = BTreeMap::new();
    for r in EDGES {
        let t = *targets.entry(r.edge).or_insert(r.to);
        assert_eq!(t, r.to, "{} has two targets", r.edge);
    }
    for (edge, to) in targets {
        assert_eq!(to == Target::Phase(Ended), !edge.outcomes().is_empty(), "{edge}: outcomes only for an edge that ends the attempt");
    }
    for b in BEGINS {
        assert!(b.edge.outcomes().is_empty());
    }
}

#[test]
fn every_guard_is_named_and_defined_and_used() {
    let used: HashSet<Guard> = EDGES.iter().map(|r| r.guard).collect();
    let mut names = HashSet::new();
    for g in Guard::ALL {
        assert!(used.contains(&g), "{} is never used", g.name());
        assert!(names.insert(g.name()), "{} named twice", g.name());
        assert_eq!(serde_json::to_value(g).unwrap(), g.name());
        assert!(g.definition().ends_with('.'));
    }
}

// ---- §4.2's prose, checked against the table ------------------------------------

#[test]
fn nothing_leaves_ended() {
    for a in attempts().into_iter().filter(|a| a.phase == Ended) {
        for e in events() {
            for actor in Actor::ALL {
                assert_eq!(step(&a, &e, actor).map_err(|x| x.reason), Err(Refusal::NoEdge), "{e:?} {actor:?}");
            }
        }
    }
}

#[test]
fn offered_never_jumps_to_running() {
    for a in attempts().into_iter().filter(|a| a.phase == Offered) {
        for e in events() {
            for actor in Actor::ALL {
                if let Ok(s) = step(&a, &e, actor) {
                    assert!(matches!(s.to, Reserved | Ended | Stopping | Quarantined), "{e:?} {actor:?} took Offered to {:?}", s.to);
                }
            }
        }
    }
}

fn from_of(edge: Edge) -> BTreeSet<String> {
    EDGES.iter().filter(|r| r.edge == edge).flat_map(|r| r.from.iter().map(|p| format!("{p:?}"))).collect()
}

fn phases(f: impl Fn(AttemptPhase) -> bool) -> BTreeSet<String> {
    AttemptPhase::ALL.into_iter().filter(|&p| f(p)).map(|p| format!("{p:?}")).collect()
}

#[test]
fn cancel_leaves_every_non_terminal_phase_but_stopping_and_quarantined() {
    assert_eq!(from_of(Edge::A20), phases(|p| !p.is_terminal() && p != Stopping && p != Quarantined));
}

#[test]
fn a_conflict_quarantines_any_phase_but_ended_and_quarantined() {
    assert_eq!(from_of(Edge::A26), phases(|p| !p.is_terminal() && p != Quarantined));
    // M1-A r1: a second conflict is refused (and stored so), with no second "run quarantined".
    for kind in AttemptKind::ALL {
        assert_eq!(edge(at(Quarantined, None, kind), Event::Conflict, Actor::Observer), Err(Refusal::NoEdge));
        assert_eq!(edge(at(Running, None, kind), Event::Conflict, Actor::Observer), Ok((Edge::A26, Quarantined)));
    }
}

#[test]
fn a_refusal_is_stored_as_a_reason_code() {
    assert_eq!(ReasonCode::from(Refusal::NoEdge), ReasonCode::NoEdge);
    assert_eq!(ReasonCode::from(Refusal::AmbiguousEdge), ReasonCode::AmbiguousEdge);
    for r in [Refusal::NoEdge, Refusal::AmbiguousEdge] {
        assert_eq!(serde_json::to_value(r).unwrap(), serde_json::to_value(ReasonCode::from(r)).unwrap(), "one name for both");
    }
}

#[test]
fn unknown_is_entered_only_from_the_phases_a23_returns_to() {
    let into_unknown: BTreeSet<String> = EDGES.iter().filter(|r| r.to == Target::Phase(Unknown)).flat_map(|r| r.from.iter().map(|p| format!("{p:?}"))).collect();
    assert_eq!(into_unknown, UNKNOWN_FROM.iter().map(|p| format!("{p:?}")).collect());
}

#[test]
fn begin_gives_each_kind_its_first_phase() {
    let a = |k| {
        let b = begin(k);
        (b.edge, b.actor, b.to)
    };
    assert_eq!(a(AttemptKind::Remote), (Edge::A1, Actor::Scheduler, Offered));
    assert_eq!(a(AttemptKind::Embedded), (Edge::A1, Actor::Scheduler, Offered));
    assert_eq!(a(AttemptKind::Basic), (Edge::A30, Actor::Control, Starting));
    assert_eq!(a(AttemptKind::Attached), (Edge::A32, Actor::Control, Running));
    for k in AttemptKind::ALL {
        assert_eq!(BEGINS.iter().filter(|b| b.kinds.contains(&k)).count(), 1, "{k:?}");
    }
}

// ---- Round 4's decisions ----------------------------------------------------------

fn at(phase: AttemptPhase, prior: Option<AttemptPhase>, kind: AttemptKind) -> Attempt {
    Attempt { phase, prior, kind }
}

fn edge(a: Attempt, e: Event, actor: Actor) -> Result<(Edge, AttemptPhase), Refusal> {
    step(&a, &e, actor).map(|s| (s.edge, s.to)).map_err(|x| x.reason)
}

use AttemptKind::{Attached, Basic, Embedded, Remote};

#[test]
fn v1_the_tracker_adopts_a_basic_unknown_attempt_and_a23_never_applies_to_one() {
    let basic = at(Unknown, Some(Starting), Basic);
    assert_eq!(edge(basic, Event::Adopted, Actor::Tracker), Ok((Edge::A31a, Running)));
    assert_eq!(edge(basic, Event::Reconcile(Evidence::Live), Actor::Tracker), Err(Refusal::NoEdge));
    assert_eq!(edge(basic, Event::Reconcile(Evidence::Live), Actor::Observer), Err(Refusal::NoEdge));
    assert_eq!(edge(basic, Event::Reconcile(Evidence::Unstarted), Actor::Observer), Ok((Edge::A24, Ended)), "proof of absence still ends it");
    assert_eq!(edge(at(Unknown, Some(Starting), Embedded), Event::Adopted, Actor::Tracker), Err(Refusal::NoEdge));
    // A basic start's three M0 outcomes.
    let starting = at(Starting, None, Basic);
    assert_eq!(edge(starting, Event::BasicCreated, Actor::Control), Ok((Edge::A31, Running)));
    assert_eq!(edge(starting, Event::BasicNotCreated, Actor::Control), Ok((Edge::A31n, Ended)));
    assert_eq!(edge(starting, Event::BasicUnknown, Actor::Control), Ok((Edge::A31u, Unknown)));
    assert_eq!(edge(at(Starting, None, Embedded), Event::BasicCreated, Actor::Control), Err(Refusal::NoEdge));
}

#[test]
fn v3_an_unknown_attempt_that_left_starting_starts_or_ends_unstarted() {
    for kind in [Embedded, Remote] {
        let a = at(Unknown, Some(Starting), kind);
        assert_eq!(edge(a, Event::Started, Actor::Worker), Ok((Edge::A23a, Running)));
        assert_eq!(edge(a, Event::NotAdmitted, Actor::Worker), Ok((Edge::A12, Ended)));
        assert_eq!(edge(a, Event::WrapperGone, Actor::Worker), Ok((Edge::A12, Ended)));
        assert_eq!(edge(a, Event::ActivationRefused, Actor::Worker), Err(Refusal::NoEdge), "V3 names NotAdmitted and WrapperGone only");
        let was_running = at(Unknown, Some(Running), kind);
        for e in [Event::Started, Event::NotAdmitted, Event::WrapperGone] {
            assert_eq!(edge(was_running, e, Actor::Worker), Err(Refusal::NoEdge), "{e:?} from Unknown (prior Running)");
        }
    }
}

#[test]
fn v4_a_wrapper_that_never_registered_ends_through_a12() {
    // WrapperGone {reason: wrapper_timeout}: the reason doesn't change the edge.
    assert_eq!(edge(at(Starting, None, Embedded), Event::WrapperGone, Actor::Worker), Ok((Edge::A12, Ended)));
    assert_eq!(Edge::A12.outcomes(), [Outcome::NotStarted]);
    assert_eq!(REGISTER_DEADLINE_MS, 60_000);
}

#[test]
fn v7_guards_choose_between_edges_on_one_key() {
    let s = at(Starting, None, Embedded);
    assert_eq!(edge(s, Event::NotCreated { spawn: 1 }, Actor::Worker), Ok((Edge::A8a, Starting)));
    assert_eq!(edge(s, Event::NotCreated { spawn: 2 }, Actor::Worker), Ok((Edge::A8, Ended)));
    assert_eq!(edge(s, Event::NotCreated { spawn: 3 }, Actor::Worker), Err(Refusal::NoEdge));
    assert_eq!(edge(s, Event::NotCreated { spawn: 0 }, Actor::Worker), Err(Refusal::NoEdge));
    let x = step(&s, &Event::NotCreated { spawn: 3 }, Actor::Worker).unwrap_err();
    assert_eq!(x.edges, [Edge::A8a, Edge::A8], "both matched the key and failed their guards");

    let z = at(Suspended, None, Remote);
    assert_eq!(edge(z, Event::Woken { waiting: false }, Actor::Worker), Ok((Edge::A17, Running)));
    assert_eq!(edge(z, Event::Woken { waiting: true }, Actor::Worker), Ok((Edge::A17w, Waiting)));

    for prior in UNKNOWN_FROM {
        let u = at(Unknown, Some(prior), Remote);
        assert_eq!(edge(u, Event::Reconcile(Evidence::Live), Actor::Observer), Ok((Edge::A23, prior)), "back to {prior:?}");
        assert_eq!(edge(u, Event::Reconcile(Evidence::Unstarted), Actor::Observer), Ok((Edge::A24, Ended)));
        assert_eq!(edge(u, Event::Reconcile(Evidence::Gone), Actor::Observer), Ok((Edge::A25, Ended)));
        assert_eq!(edge(u, Event::Reconcile(Evidence::Doubt), Actor::Observer), Err(Refusal::NoEdge), "already Unknown");
    }
    assert_eq!(edge(at(Unknown, None, Remote), Event::Reconcile(Evidence::Live), Actor::Observer), Err(Refusal::NoEdge), "no prior to return to");
    assert_eq!(edge(at(Unknown, Some(Offered), Remote), Event::Reconcile(Evidence::Live), Actor::Observer), Err(Refusal::NoEdge));
}

#[test]
fn v7_an_ambiguous_table_is_refused_never_guessed() {
    // The real table never is (the generated test above); a row that
    // duplicates a key with a guard that also passes shows the refusal.
    let a = at(Running, None, Remote);
    let dup = [row(Edge::A14, &[Running], &[(On::Waiting, Worker)], G::Always, Phase(Waiting)), row(Edge::A16, &[Running], &[(On::Waiting, Worker)], G::Remote, Phase(Suspended))];
    let passed: Vec<Edge> = dup.iter().filter(|r| r.guard.passes(&a, &Event::Waiting)).map(|r| r.edge).collect();
    assert_eq!(passed.len(), 2);
    let x = Refused { reason: Refusal::AmbiguousEdge, phase: Running, on: On::Waiting, actor: Worker, edges: passed };
    assert_eq!(x.to_string(), "ambiguous_edge: waiting from the worker in running passes A14, A16");
    assert_eq!(serde_json::to_value(Refusal::AmbiguousEdge).unwrap(), "ambiguous_edge");
    assert_eq!(serde_json::to_value(Refusal::NoEdge).unwrap(), "no_edge");
}

#[test]
fn v8_a_stall_quarantines_and_a_quarantine_never_blocks_the_pen() {
    for kind in AttemptKind::ALL {
        // V11: from Stopping too.
        for (phase, prior) in [(Starting, None), (Unknown, Some(Starting)), (Unknown, Some(Running)), (Stopping, None)] {
            assert_eq!(edge(at(phase, prior, kind), Event::Stalled, Actor::Control), Ok((Edge::A33, Quarantined)), "{kind:?} {phase:?}");
        }
        for phase in [Running, Waiting, Offered] {
            assert_eq!(edge(at(phase, None, kind), Event::Stalled, Actor::Control), Err(Refusal::NoEdge));
        }
        assert!(!blocks_pen(Quarantined, kind));
    }
    assert_eq!(STARTING_STALL_MS, 600_000);
    assert_eq!(UNKNOWN_STALL_MS, 1_800_000);
    // Elapsed time alone never ends one: a quarantine ends by the owner only.
    let q = at(Quarantined, None, Embedded);
    assert_eq!(edge(q, Event::Resolve, Actor::Owner), Ok((Edge::A27, Ended)));
    assert_eq!(edge(q, Event::Supersede, Actor::Owner), Ok((Edge::A28, Ended)));
    assert_eq!(edge(q, Event::Release, Actor::Tracker), Err(Refusal::NoEdge), "A19t from Quarantined is refused and stored");
    assert_eq!(edge(q, Event::Stalled, Actor::Control), Err(Refusal::NoEdge));
}

#[test]
fn v8_mark_lost_ends_an_unknown_or_quarantined_attempt_lost() {
    for kind in AttemptKind::ALL {
        for a in [at(Quarantined, None, kind), at(Unknown, Some(Running), kind), at(Unknown, Some(Starting), kind)] {
            let s = step(&a, &Event::MarkLost, Actor::Owner).unwrap();
            assert_eq!((s.edge, s.to), (Edge::A28, Ended), "{a:?}");
            assert!(s.outcomes().contains(&Outcome::Lost) && s.outcomes().contains(&Outcome::Superseded));
            for actor in [Actor::Controller, Actor::Tracker, Actor::Observer] {
                assert_eq!(edge(a, Event::MarkLost, actor), Err(Refusal::NoEdge), "only the owner's word");
            }
        }
        for phase in [Running, Waiting, Starting, Stopping, Ended] {
            assert_eq!(edge(at(phase, None, kind), Event::MarkLost, Actor::Owner), Err(Refusal::NoEdge), "{phase:?}");
        }
    }
}

#[test]
fn a_basic_unknown_attempt_never_blocks_the_pen() {
    assert!(!blocks_pen(Unknown, Basic));
    assert!(blocks_pen(Starting, Basic), "M0's ticket holds while the create runs");
    for kind in [Remote, Embedded, Attached] {
        assert!(blocks_pen(Unknown, kind), "{kind:?}");
    }
    for kind in AttemptKind::ALL {
        for phase in AttemptPhase::ALL {
            if !(kind == Basic && phase == Unknown) {
                assert_eq!(blocks_pen(phase, kind), phase.blocks_pen());
            }
        }
    }
}

// ---- B1: who ends an attempt --------------------------------------------------------

#[test]
fn the_tracker_ends_its_own_attempts_and_a_remote_worker_its_own() {
    for kind in [Embedded, Basic, Attached] {
        assert_eq!(edge(at(Running, None, kind), Event::Release, Actor::Tracker), Ok((Edge::A19t, Ended)), "{kind:?}");
        assert_eq!(edge(at(Running, None, kind), Event::Ended, Actor::Worker), Err(Refusal::NoEdge), "{kind:?}: no worker receipt ends it");
        assert_eq!(edge(at(Running, None, kind), Event::Finishing, Actor::Worker), Err(Refusal::NoEdge));
        assert_eq!(edge(at(Running, None, kind), Event::SessionStart, Actor::Tracker), Ok((Edge::A29, Running)));
    }
    let r = at(Running, None, Remote);
    assert_eq!(edge(r, Event::Release, Actor::Tracker), Err(Refusal::NoEdge));
    assert_eq!(edge(r, Event::Ended, Actor::Worker), Ok((Edge::A19, Ended)));
    assert_eq!(edge(r, Event::Rebound, Actor::Worker), Ok((Edge::A29, Running)));
    assert_eq!(edge(r, Event::SessionStart, Actor::Tracker), Err(Refusal::NoEdge));
    // A19 from Unknown too, on a verified receipt (N2).
    assert_eq!(edge(at(Unknown, Some(Running), Remote), Event::Ended, Actor::Worker), Ok((Edge::A19, Ended)));
}

#[test]
fn a_stop_needs_proof() {
    let stop = |kind, never_started, process_gone| edge(at(Stopping, None, kind), Event::Stopped { never_started, process_gone }, Actor::Worker);
    assert_eq!(stop(Remote, false, true), Ok((Edge::A21, Ended)));
    assert_eq!(stop(Remote, true, false), Ok((Edge::A21, Ended)));
    assert_eq!(stop(Embedded, true, false), Ok((Edge::A21, Ended)), "an /exec refused because the run was canceled (N1)");
    assert_eq!(stop(Embedded, false, true), Err(Refusal::NoEdge), "an embedded attempt that ran ends through A19t");
    assert_eq!(stop(Remote, false, false), Err(Refusal::NoEdge), "a deadline never proves an exit");
    assert_eq!(Edge::A21.outcomes(), [Outcome::Canceled]);
}

// ---- §4.4: the cancel and result race -------------------------------------------------

#[test]
fn race_the_receipt_commits_first() {
    let a = at(Running, None, Remote);
    assert_eq!(receipt_fate(&a), ReceiptFate::Admitted);
    let ended = step(&a, &Event::Ended, Actor::Worker).unwrap();
    assert_eq!((ended.edge, ended.to), (Edge::A19, Ended));
    // Point 2: a cancel then answers 409 already_ended; nothing relabels it.
    assert_eq!(cancel_answer(ended.to), CancelAnswer::AlreadyEnded);
    let after = at(ended.to, None, Remote);
    for actor in [Actor::Owner, Actor::Controller] {
        assert_eq!(edge(after, Event::Cancel, actor), Err(Refusal::NoEdge));
    }
}

#[test]
fn race_the_cancel_commits_first() {
    let a = at(Running, None, Remote);
    assert_eq!(cancel_answer(a.phase), CancelAnswer::Stops);
    let stopping = step(&a, &Event::Cancel, Actor::Owner).unwrap();
    assert_eq!((stopping.edge, stopping.to), (Edge::A20, Stopping));
    let s = at(stopping.to, None, Remote);
    assert_eq!(cancel_answer(s.phase), CancelAnswer::AlreadyStopping, "a second cancel is a no-op");
    // Point 3: a success receipt that arrives later is kept late and changes nothing.
    assert_eq!(receipt_fate(&s), ReceiptFate::Late);
    assert_eq!(edge(s, Event::Ended, Actor::Worker), Ok((Edge::A20b, Stopping)));
    // Point 4: no Activate after the cancel; one already sent may be
    // consumed, and its Started keeps the attempt stopping.
    assert_eq!(edge(s, Event::Activate, Actor::Control), Err(Refusal::NoEdge));
    assert_eq!(edge(s, Event::Started, Actor::Worker), Ok((Edge::A20a, Stopping)));
    // Only stop proof ends it, and only as canceled.
    let done = step(&s, &Event::Stopped { never_started: false, process_gone: true }, Actor::Worker).unwrap();
    assert_eq!((done.edge, done.to, done.outcomes()), (Edge::A21, Ended, &[Outcome::Canceled][..]));
}

#[test]
fn race_a_cancel_before_activation_never_activates() {
    let s = step(&at(Starting, None, Embedded), &Event::Cancel, Actor::Controller).unwrap();
    assert_eq!(s.to, Stopping);
    assert_eq!(edge(at(Stopping, None, Embedded), Event::Activate, Actor::Control), Err(Refusal::NoEdge));
}

#[test]
fn race_a_late_event_never_advances_the_current_attempt() {
    // Point 5: attempt 2 has won; an event for attempt 1 is late.
    assert!(is_late(1, Some(2)));
    assert!(!is_late(2, Some(2)));
    assert!(is_late(1, None));
}

/// V11a: a cancel from Unknown keeps a basic attempt where it is (A20u),
/// and stops any other (A20). The two rows share their keys, and their
/// guards never both pass.
#[test]
fn v11_a_canceled_basic_unknown_attempt_keeps_its_phase() {
    for actor in [Actor::Owner, Actor::Controller] {
        for prior in [Some(Starting), Some(Stopping), Some(Running)] {
            assert_eq!(edge(at(Unknown, prior, Basic), Event::Cancel, actor), Ok((Edge::A20u, Unknown)), "{prior:?}");
            for kind in [Remote, Embedded, Attached] {
                assert_eq!(edge(at(Unknown, prior, kind), Event::Cancel, actor), Ok((Edge::A20, Stopping)), "{kind:?}");
            }
        }
    }
    for kind in AttemptKind::ALL {
        let a = at(Unknown, Some(Starting), kind);
        let both = passing(&a, &Event::Cancel, Actor::Owner);
        assert_eq!(both.len(), 1, "{kind:?}: one row passes");
    }
}

/// V13b: a create's `NotCreated` after the cancel committed ends the
/// attempt `canceled` (A8s), whatever spawn it names; no spawn follows.
#[test]
fn v13_a_create_refused_after_the_cancel_ends_it_canceled() {
    for kind in [Remote, Embedded] {
        for spawn in [1, 2] {
            assert_eq!(edge(at(Stopping, None, kind), Event::NotCreated { spawn }, Actor::Worker), Ok((Edge::A8s, Ended)), "{kind:?} spawn {spawn}");
        }
    }
    for kind in [Basic, Attached] {
        assert_eq!(edge(at(Stopping, None, kind), Event::NotCreated { spawn: 1 }, Actor::Worker), Err(Refusal::NoEdge));
    }
    assert_eq!(Edge::A8s.outcomes(), &[Outcome::Canceled]);
}

#[test]
fn a_quarantined_attempt_is_resolved_not_canceled() {
    assert_eq!(cancel_answer(Quarantined), CancelAnswer::Quarantined);
    assert_eq!(edge(at(Quarantined, None, Remote), Event::Cancel, Actor::Owner), Err(Refusal::NoEdge));
}

// ---- Events that aren't transitions ---------------------------------------------------

/// One of every wire event body, from JSON.
fn bodies() -> Vec<EventBody> {
    let id = "0123456789abcdef0123456789abcdef";
    let binding = serde_json::json!({"binding": id, "attempt": {"run": id, "n": 1}, "generation": 1, "worker": id, "runtime": "rex", "instance": "i",
        "session": "s", "block": "block:1", "label": "D-1", "state": "pending"});
    let receipt_key = "ed25519:00";
    [
        serde_json::json!({"type": "reserved", "offer": id}),
        serde_json::json!({"type": "declined", "offer": id, "reason": "no_capacity", "permanent": false}),
        serde_json::json!({"type": "preparing", "lease_ms": 1}),
        serde_json::json!({"type": "prepared", "cwd": "/x"}),
        serde_json::json!({"type": "prepare_failed", "reason": "prepare_failed", "permanent": true, "detail": "d"}),
        serde_json::json!({"type": "bound", "binding": binding}),
        serde_json::json!({"type": "not_created", "binding": id, "why": "w"}),
        serde_json::json!({"type": "create_uncertain", "binding": id, "why": "w"}),
        serde_json::json!({"type": "registered", "binding": id, "block": "block:1"}),
        serde_json::json!({"type": "started", "activation": id, "binding": id, "generation": 1}),
        serde_json::json!({"type": "activation_refused", "activation": id, "reason": "activation_expired"}),
        serde_json::json!({"type": "exec_failed", "binding": id, "why": "w"}),
        serde_json::json!({"type": "wrapper_gone", "binding": id, "reason": "wrapper_timeout"}),
        serde_json::json!({"type": "not_admitted", "activation": id, "binding": id, "reason": "pen_away"}),
        serde_json::json!({"type": "rebound", "binding": binding}),
        serde_json::json!({"type": "waiting", "reason": "question"}),
        serde_json::json!({"type": "resumed"}),
        serde_json::json!({"type": "suspended", "wake": "on_demand"}),
        serde_json::json!({"type": "woken"}),
        serde_json::json!({"type": "hook", "event": "Stop", "data": {}}),
        serde_json::json!({"type": "delivered", "delivery": id, "disposition": {"disposition": "stale"}}),
        serde_json::json!({"type": "finishing"}),
        serde_json::json!({"type": "ended", "receipt": "{}"}),
        serde_json::json!({"type": "stopped", "never_started": true, "process_gone": false, "workspace": "released"}),
        serde_json::json!({"type": "drained"}),
        serde_json::json!({"type": "command_rejected", "command": id, "reason": "other", "detail": "d"}),
        serde_json::json!({"type": "capacity_queued", "offer": id}),
        serde_json::json!({"type": "capacity_reserved", "offer": id, "sandbox": "sb", "worker": id, "receipt_key": receipt_key}),
        serde_json::json!({"type": "capacity_declined", "offer": id, "reason": "no_capacity"}),
        serde_json::json!({"type": "sandbox_suspended", "sandbox": "sb"}),
        serde_json::json!({"type": "sandbox_resumed", "sandbox": "sb"}),
        serde_json::json!({"type": "sandbox_gone", "sandbox": "sb", "volume_kept": false}),
        serde_json::json!({"type": "result_ready", "name": "draft", "version": 1, "marker": "READY", "files": []}),
        serde_json::json!({"type": "checkpoint_ready", "checkpoint": "sha256:0000000000000000000000000000000000000000000000000000000000000000"}),
        serde_json::json!({"type": "refreshed", "head": "1111111111111111111111111111111111111111"}),
        serde_json::json!({"type": "checks_reported", "lineage": "build:D-1", "generation": 1, "head": "1111111111111111111111111111111111111111", "dirty": false, "reports": []}),
    ]
    .into_iter()
    .map(|v| serde_json::from_value(v.clone()).unwrap_or_else(|e| panic!("{v}: {e}")))
    .collect()
}

#[test]
fn every_wire_event_is_a_transition_or_handled_beside() {
    let mut transitions = HashSet::new();
    let mut beside = HashSet::new();
    for b in bodies() {
        match classify(&b) {
            Classified::Transition(on) => assert!(transitions.insert(on), "{on:?} twice"),
            Classified::Beside(x) => assert!(beside.insert(x), "{x:?} twice"),
        }
    }
    assert_eq!(transitions.len() + beside.len(), 36, "one of each EventBody variant");
    let listed: HashSet<Beside> = NOT_TRANSITIONS.iter().map(|(b, _, _)| *b).collect();
    assert_eq!(listed.len(), NOT_TRANSITIONS.len());
    assert_eq!(beside, listed, "the table of events that aren't transitions is exactly the ones handled beside");
    // Every worker or provider event the table names arrives on the wire, and
    // every one that arrives is named.
    let named: HashSet<On> = EDGES.iter().flat_map(|r| r.on.iter()).filter(|(_, a)| matches!(a, Actor::Worker | Actor::Provider)).map(|(on, _)| *on).collect();
    assert_eq!(transitions, named);
}

// ---- Runs (§4.3) -------------------------------------------------------------------------

const STATUSES: [RunStatus; 10] = [
    RunStatus::Queued,
    RunStatus::Placing,
    RunStatus::Starting,
    RunStatus::Running,
    RunStatus::Waiting,
    RunStatus::Suspended,
    RunStatus::Finishing,
    RunStatus::Uncertain,
    RunStatus::Stopping,
    RunStatus::Ended,
];

fn runs() -> Vec<Run> {
    let mut out = Vec::new();
    for status in STATUSES {
        for desired in [Desired::Run, Desired::Cancel] {
            for outcome in std::iter::once(None).chain(Outcome::ALL.map(Some)) {
                out.push(Run { status, desired, outcome });
            }
        }
    }
    out
}

fn run_events() -> Vec<RunEvent> {
    let mut out = vec![RunEvent::Cancel, RunEvent::Dispatch, RunEvent::Retry];
    for outcome in Outcome::ALL {
        for retryable in [false, true] {
            for requeues in 0..=MAX_REQUEUES + 1 {
                for counted in [false, true] {
                    out.push(RunEvent::AttemptEnded { outcome, retryable, requeues, counted });
                }
            }
        }
    }
    out
}

#[test]
fn run_edges_no_two_guards_pass_and_every_key_is_reachable() {
    // RunStatus has no Hash (§3.3), so a Vec.
    let mut reached: Vec<(RunEdge, RunStatus, RunOn, Actor)> = Vec::new();
    for r in runs() {
        for e in run_events() {
            for actor in Actor::ALL {
                let rows: Vec<&RunRow> = RUN_EDGES.iter().filter(|row| row.from.contains(&r.status) && row.on.contains(&(e.on(), actor)) && row.guard.passes(&r, &e)).collect();
                assert!(rows.len() <= 1, "{r:?} {e:?} {actor:?}");
                match (rows.first(), run_step(&r, &e, actor)) {
                    (Some(row), Ok(s)) => {
                        assert_eq!(s.edge, row.edge);
                        reached.push((row.edge, r.status, e.on(), actor));
                    }
                    (None, Err(x)) => assert_eq!(x.reason, Refusal::NoEdge),
                    (want, got) => panic!("{r:?} {e:?} {actor:?}: table {:?}, run_step {got:?}", want.map(|r| r.edge)),
                }
            }
        }
    }
    for row in RUN_EDGES {
        for &status in row.from {
            for &(on, actor) in row.on {
                assert!(reached.contains(&(row.edge, status, on, actor)), "{} from {status:?} on {on:?} by {actor:?} is never taken", row.edge);
            }
        }
    }
    let used: BTreeSet<RunEdge> = RUN_EDGES.iter().map(|r| r.edge).chain([RunEdge::R1]).collect();
    assert_eq!(used, RunEdge::ALL.into_iter().collect());
}

#[test]
fn a_run_is_accepted_queued_and_canceled_in_the_queue() {
    assert_eq!(run_begin(Actor::Control).map(|s| (s.edge, s.to)), Ok((RunEdge::R1, RunStatus::Queued)));
    assert!(run_begin(Actor::Owner).is_err());
    let q = Run { status: RunStatus::Queued, desired: Desired::Run, outcome: None };
    assert_eq!(run_step(&q, &RunEvent::Cancel, Actor::Owner), Ok(RunStep { edge: RunEdge::R2, to: RunStatus::Ended, outcome: Some(Outcome::Canceled) }));
    assert_eq!(run_step(&q, &RunEvent::Dispatch, Actor::Scheduler).map(|s| s.to), Ok(RunStatus::Placing));
    let held = Run { desired: Desired::Cancel, ..q };
    assert!(run_step(&held, &RunEvent::Dispatch, Actor::Scheduler).is_err(), "A1 needs desired = run");
}

#[test]
fn a_not_started_attempt_requeues_three_times_then_the_run_ends() {
    let r = Run { status: RunStatus::Placing, desired: Desired::Run, outcome: None };
    for requeues in 0..MAX_REQUEUES {
        let e = RunEvent::AttemptEnded { outcome: Outcome::NotStarted, retryable: true, requeues, counted: true };
        assert_eq!(run_step(&r, &e, Actor::Control).map(|s| (s.edge, s.to)), Ok((RunEdge::R4, RunStatus::Queued)), "requeue {requeues}");
    }
    let fourth = RunEvent::AttemptEnded { outcome: Outcome::NotStarted, retryable: true, requeues: MAX_REQUEUES, counted: true };
    assert_eq!(run_step(&r, &fourth, Actor::Control), Ok(RunStep { edge: RunEdge::R6, to: RunStatus::Ended, outcome: Some(Outcome::NotStarted) }));
    let permanent = RunEvent::AttemptEnded { outcome: Outcome::NotStarted, retryable: false, requeues: 0, counted: true };
    assert_eq!(run_step(&r, &permanent, Actor::Control).map(|s| s.edge), Ok(RunEdge::R6));
    let canceled = Run { desired: Desired::Cancel, ..r };
    let e = RunEvent::AttemptEnded { outcome: Outcome::NotStarted, retryable: true, requeues: 0, counted: true };
    assert_eq!(run_step(&canceled, &e, Actor::Control).map(|s| s.edge), Ok(RunEdge::R6), "a canceled run never requeues");
    let exited = RunEvent::AttemptEnded { outcome: Outcome::Exited, retryable: true, requeues: 0, counted: true };
    assert_eq!(run_step(&r, &exited, Actor::Control).map(|s| s.outcome), Ok(Some(Outcome::Exited)), "R6 copies the attempt's outcome");
}

/// §27.2: an uncounted requeue passes whatever the count, so a flapping
/// laptop can't use up a run's three automatic requeues; a counted one
/// still ends the run at `MAX_REQUEUES`.
#[test]
fn an_uncounted_requeue_passes_whatever_the_count() {
    let r = Run { status: RunStatus::Placing, desired: Desired::Run, outcome: None };
    for requeues in [0, MAX_REQUEUES - 1, MAX_REQUEUES, MAX_REQUEUES + 5] {
        let uncounted = RunEvent::AttemptEnded { outcome: Outcome::NotStarted, retryable: true, requeues, counted: false };
        assert_eq!(run_step(&r, &uncounted, Actor::Control).map(|s| (s.edge, s.to)), Ok((RunEdge::R4, RunStatus::Queued)), "uncounted at {requeues}");
        let counted = RunEvent::AttemptEnded { outcome: Outcome::NotStarted, retryable: true, requeues, counted: true };
        let want = if requeues < MAX_REQUEUES { RunEdge::R4 } else { RunEdge::R6 };
        assert_eq!(run_step(&r, &counted, Actor::Control).map(|s| s.edge), Ok(want), "counted at {requeues}");
    }
    // Uncounted still needs a retryable not_started end and desired = run.
    let permanent = RunEvent::AttemptEnded { outcome: Outcome::NotStarted, retryable: false, requeues: 0, counted: false };
    assert_eq!(run_step(&r, &permanent, Actor::Control).map(|s| s.edge), Ok(RunEdge::R6));
    let canceled = Run { desired: Desired::Cancel, ..r };
    let e = RunEvent::AttemptEnded { outcome: Outcome::NotStarted, retryable: true, requeues: 0, counted: false };
    assert_eq!(run_step(&canceled, &e, Actor::Control).map(|s| s.edge), Ok(RunEdge::R6));
    let exited = RunEvent::AttemptEnded { outcome: Outcome::Exited, retryable: true, requeues: 0, counted: false };
    assert_eq!(run_step(&r, &exited, Actor::Control).map(|s| s.edge), Ok(RunEdge::R6));
}

/// A3w (§18.8, §27.1): the scheduler withdraws a dispatched attempt that
/// was never bound, from Offered, Reserved, Preparing or Stopping. It never
/// passes from Starting: A5 issued a Bind there.
#[test]
fn a3w_withdraws_only_what_was_never_bound() {
    for kind in AttemptKind::ALL {
        for phase in AttemptPhase::ALL {
            let got = edge(at(phase, None, kind), Event::Withdraw, Actor::Scheduler);
            let withdrawable = matches!(phase, Offered | Reserved | Preparing | Stopping) && kind.dispatched();
            if withdrawable {
                assert_eq!(got, Ok((Edge::A3w, Ended)), "{kind:?} {phase:?}");
            } else {
                assert_eq!(got, Err(Refusal::NoEdge), "{kind:?} {phase:?}");
            }
        }
        // Only the scheduler withdraws.
        for actor in Actor::ALL.into_iter().filter(|a| *a != Actor::Scheduler) {
            assert_eq!(edge(at(Offered, None, kind), Event::Withdraw, actor), Err(Refusal::NoEdge));
        }
    }
    assert_eq!(edge(at(Starting, None, AttemptKind::Remote), Event::Withdraw, Actor::Scheduler), Err(Refusal::NoEdge), "a Bind was issued in Starting");
    assert_eq!(Edge::A3w.outcomes(), [Outcome::NotStarted, Outcome::Canceled]);
}

/// A6r (§27.1): a `PrepareFailed` from Reserved, sent from checking the
/// Prepare alone, ends the attempt not started; from Preparing it's A6.
#[test]
fn a6r_ends_a_prepare_refused_before_preparing() {
    for kind in [AttemptKind::Remote, AttemptKind::Embedded] {
        assert_eq!(edge(at(Reserved, None, kind), Event::PrepareFailed, Actor::Worker), Ok((Edge::A6r, Ended)));
        assert_eq!(edge(at(Preparing, None, kind), Event::PrepareFailed, Actor::Worker), Ok((Edge::A6, Ended)));
        assert_eq!(edge(at(Offered, None, kind), Event::PrepareFailed, Actor::Worker), Err(Refusal::NoEdge), "nothing to prepare before a reservation");
        assert_eq!(edge(at(Starting, None, kind), Event::PrepareFailed, Actor::Worker), Err(Refusal::NoEdge), "prepared already");
    }
    for kind in [AttemptKind::Basic, AttemptKind::Attached] {
        assert_eq!(edge(at(Reserved, None, kind), Event::PrepareFailed, Actor::Worker), Err(Refusal::NoEdge));
    }
    assert_eq!(Edge::A6r.outcomes(), [Outcome::NotStarted]);
}

/// A3b (§27.1): when the control plane can't make a bundle before sending
/// Prepare, Control ends the dispatched Offered or Reserved attempt
/// not_started; never from Preparing or Starting, and never for basic or
/// attached attempts.
#[test]
fn a3b_ends_a_dispatched_attempt_whose_bundle_failed_before_prepare() {
    for kind in AttemptKind::ALL {
        for phase in AttemptPhase::ALL {
            let got = edge(at(phase, None, kind), Event::SourceFailed, Actor::Control);
            if kind.dispatched() && matches!(phase, Offered | Reserved) {
                assert_eq!(got, Ok((Edge::A3b, Ended)), "{kind:?} {phase:?}");
            } else {
                assert_eq!(got, Err(Refusal::NoEdge), "{kind:?} {phase:?}");
            }
        }
        for actor in Actor::ALL.into_iter().filter(|a| *a != Actor::Control) {
            assert_eq!(edge(at(Reserved, None, kind), Event::SourceFailed, actor), Err(Refusal::NoEdge));
        }
    }
    assert_eq!(Edge::A3b.outcomes(), [Outcome::NotStarted]);
    assert_eq!(Edge::A19t.outcomes(), [Outcome::Exited, Outcome::Canceled, Outcome::Failed, Outcome::Completed]);
}

#[test]
fn an_owner_retries_only_a_run_that_ended_badly() {
    for outcome in Outcome::ALL {
        let r = Run { status: RunStatus::Ended, desired: Desired::Run, outcome: Some(outcome) };
        let ok = matches!(outcome, Outcome::Failed | Outcome::Lost | Outcome::NotStarted | Outcome::Superseded);
        assert_eq!(run_step(&r, &RunEvent::Retry, Actor::Owner).map(|s| (s.edge, s.to, s.outcome)).ok(), ok.then_some((RunEdge::R5, RunStatus::Queued, None)), "{outcome:?}");
    }
    // A28 then R5 in one transaction: supersede an uncertain attempt, retry the run.
    let u = at(Unknown, Some(Running), Remote);
    let a28 = step(&u, &Event::Supersede, Actor::Owner).unwrap();
    let live = Run { status: status_of(u.phase).unwrap(), desired: Desired::Run, outcome: None };
    let ended = run_step(&live, &RunEvent::AttemptEnded { outcome: a28.outcomes()[0], retryable: false, requeues: 0, counted: true }, Actor::Control).unwrap();
    assert_eq!((ended.edge, ended.outcome), (RunEdge::R6, Some(Outcome::Superseded)));
    let r = Run { status: ended.to, desired: Desired::Run, outcome: ended.outcome };
    assert_eq!(run_step(&r, &RunEvent::Retry, Actor::Owner).map(|s| s.edge), Ok(RunEdge::R5));
}

#[test]
fn run_status_is_derived_as_section_4_3_says() {
    use RunStatus as S;
    let cases = [
        (Offered, S::Placing),
        (Reserved, S::Placing),
        (Preparing, S::Placing),
        (Starting, S::Starting),
        (Running, S::Running),
        (Waiting, S::Waiting),
        (Suspended, S::Suspended),
        (Finishing, S::Finishing),
        (Unknown, S::Uncertain),
        (Quarantined, S::Uncertain),
        (Stopping, S::Stopping),
    ];
    assert_eq!(cases.len() + 1, AttemptPhase::ALL.len());
    for (phase, status) in cases {
        assert_eq!(run_status(Desired::Run, Some(phase), false), status, "{phase:?}");
    }
    assert_eq!(run_status(Desired::Run, None, false), S::Queued);
    assert_eq!(run_status(Desired::Cancel, None, false), S::Ended);
    assert_eq!(run_status(Desired::Run, Some(Ended), false), S::Ended);
    assert_eq!(run_status(Desired::Run, Some(Ended), true), S::Queued, "R4");
}

// ---- The doc, row for row ------------------------------------------------------------
//
// docs/fleet-v2.md §4.2, §4.3 and §4.5 and this file agree row for row and
// in order (the lead, M1-A r1). A doc change to §4 needs the same change here,
// and these tests fail until both say the same.

fn doc() -> String {
    std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/fleet-v2.md")).unwrap()
}

/// The table whose header line starts with `header`, as rows of trimmed cells.
fn table(doc: &str, header: &str) -> Vec<Vec<String>> {
    let start = doc.find(header).unwrap_or_else(|| panic!("no table {header:?} in the doc"));
    doc[start..].lines().skip(2).take_while(|l| l.starts_with('|')).map(|l| l.trim().trim_matches('|').split('|').map(|c| c.trim().to_string()).collect()).collect()
}

/// Backticked words, in order.
fn ticks(s: &str) -> Vec<String> {
    s.split('`').skip(1).step_by(2).map(str::to_string).collect()
}

/// A text with its parenthesized parts removed.
fn bare(s: &str) -> String {
    let (mut out, mut depth) = (String::new(), 0);
    for c in s.chars() {
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            _ if depth == 0 => out.push(c),
            _ => {}
        }
    }
    out
}

fn from_name<T: serde::de::DeserializeOwned>(name: &str) -> T {
    let snake: String =
        name.chars().enumerate().flat_map(|(i, c)| if c.is_uppercase() && i > 0 { vec!['_', c.to_ascii_lowercase()] } else { vec![c.to_ascii_lowercase()] }).collect();
    serde_json::from_value(serde_json::Value::String(snake)).unwrap_or_else(|e| panic!("{name:?}: {e}"))
}

/// "Offered, Reserved or Preparing", "Unknown, prior Starting", "Any phase but Ended and Quarantined".
fn doc_phases<T: serde::de::DeserializeOwned + PartialEq + Copy>(s: &str, all: &[T]) -> Vec<T> {
    let s = bare(s);
    if let Some(but) = s.trim().strip_prefix("Any phase but ") {
        let except: Vec<T> = but.split(" and ").map(|n| from_name(n.trim())).collect();
        return all.iter().copied().filter(|p| !except.contains(p)).collect();
    }
    s.split(", ").flat_map(|x| x.split(" or ")).map(str::trim).filter(|x| !x.is_empty() && !x.starts_with("prior ")).map(from_name).collect()
}

/// "`declined` (Worker: …), `capacity_declined` (Provider), `void`, `new_boot` (Observer)":
/// each event before a parenthesis, with each actor the parenthesis names before a colon.
fn doc_on<E: serde::de::DeserializeOwned + Copy>(cell: &str) -> Vec<(E, Actor)> {
    let (mut out, mut pending) = (vec![], vec![]);
    let mut rest = cell;
    while let Some(i) = rest.find(['`', '(']) {
        if rest[i..].starts_with('`') {
            let end = rest[i + 1..].find('`').unwrap() + i + 1;
            pending.push(from_name::<E>(&rest[i + 1..end]));
            rest = &rest[end + 1..];
        } else {
            let mut depth = 0;
            let end = rest[i..]
                .char_indices()
                .find(|&(_, c)| {
                    depth += match c {
                        '(' => 1,
                        ')' => -1,
                        _ => 0,
                    };
                    depth == 0
                })
                .unwrap()
                .0
                + i;
            let who = rest[i + 1..end].split(':').next().unwrap();
            let actors: Vec<Actor> = who.split(", ").map(|a| from_name(a.trim())).collect();
            for e in pending.drain(..) {
                out.extend(actors.iter().map(|&a| (e, a)));
            }
            rest = &rest[end + 1..];
        }
    }
    assert!(pending.is_empty(), "{cell}: an event with no actor");
    out
}

#[test]
fn edges_match_section_4_2_row_for_row() {
    let doc = doc();
    let rows = table(&doc, "| # | From → To | On (event, actor) | Guard | Persisted |");
    let mut begins = vec![];
    let mut steps = vec![];
    for r in &rows {
        if r[0] == "A13" {
            continue; // removed in round 3 (N10)
        }
        let (from, to) = r[1].split_once(" → ").unwrap_or_else(|| panic!("{}: {}", r[0], r[1]));
        if from.starts_with("none") {
            begins.push((r[0].clone(), r[2].clone(), to.to_string()));
        } else {
            steps.push(r);
        }
    }
    // A1, A30, A32.
    assert_eq!(begins.len(), BEGINS.len());
    for ((id, on, to), b) in begins.iter().zip(BEGINS) {
        assert_eq!(id, &b.edge.to_string());
        let actor: Actor = from_name(on.rsplit_once('(').unwrap().1.trim_end_matches(')').split(':').next().unwrap());
        assert_eq!(actor, b.actor, "{id}'s actor");
        assert_eq!(from_name::<AttemptPhase>(to.split_whitespace().next().unwrap()), b.to, "{id}'s first phase");
    }
    // Every step row, in order.
    assert_eq!(steps.len(), EDGES.len(), "the doc has {} step rows, EDGES {}", steps.len(), EDGES.len());
    for (r, row) in steps.iter().zip(EDGES) {
        let id = &r[0];
        assert_eq!(id, &row.edge.to_string(), "rows out of order");
        let (from, to) = r[1].split_once(" → ").unwrap();
        assert_eq!(doc_phases(from, &AttemptPhase::ALL), row.from, "{id}'s From");
        let first = to.split(|c: char| c.is_whitespace() || c == '(').find(|w| !w.is_empty()).unwrap().trim_matches('`');
        let target = match first {
            "Same" => Target::Same,
            "Prior" => Target::Prior,
            p => Target::Phase(from_name(p)),
        };
        assert_eq!(target, row.to, "{id}'s To");
        if target == Target::Phase(Ended) {
            let outcomes: BTreeSet<String> = ticks(to).into_iter().filter(|w| serde_json::from_value::<Outcome>(serde_json::Value::String(w.clone())).is_ok()).collect();
            let ours: BTreeSet<String> = row.edge.outcomes().iter().map(|o| serde_json::to_value(o).unwrap().as_str().unwrap().to_string()).collect();
            assert_eq!(outcomes, ours, "{id}'s outcomes");
        }
        assert_eq!(doc_on::<On>(&r[2]), row.on, "{id}'s On");
        let guard: Guard = from_name(&ticks(&r[3])[0]);
        assert_eq!(guard, row.guard, "{id}'s guard");
    }
}

#[test]
fn run_edges_match_section_4_3_row_for_row() {
    let doc = doc();
    let rows = table(&doc, "| # | From → To | On (event, actor) | Guard | Persisted |");
    // The first such table is §4.2's; §4.3's follows "### 4.3".
    let s43 = &doc[doc.find("### 4.3 ").unwrap()..];
    let rows43 = table(s43, "| # | From → To | On (event, actor) | Guard | Persisted |");
    assert_ne!(rows.len(), rows43.len());
    let (r1, rest) = rows43.split_first().unwrap();
    assert_eq!(r1[0], "R1");
    assert!(r1[1].starts_with("none → Queued") && r1[2].contains("(Control"), "R1 is run_begin, for Control");
    assert_eq!(run_begin(Actor::Control).map(|s| (s.edge, s.to)), Ok((RunEdge::R1, RunStatus::Queued)));
    assert_eq!(rest.len(), RUN_EDGES.len());
    for (r, row) in rest.iter().zip(RUN_EDGES) {
        let id = &r[0];
        assert_eq!(id, &row.edge.to_string(), "rows out of order");
        let (from, to) = r[1].split_once(" → ").unwrap();
        let statuses = [
            RunStatus::Queued,
            RunStatus::Placing,
            RunStatus::Starting,
            RunStatus::Running,
            RunStatus::Waiting,
            RunStatus::Suspended,
            RunStatus::Finishing,
            RunStatus::Uncertain,
            RunStatus::Stopping,
            RunStatus::Ended,
        ];
        assert_eq!(doc_phases(from, &statuses), row.from, "{id}'s From");
        let first = to.split_whitespace().next().unwrap();
        let target = match (first, ticks(to).first()) {
            ("Ended", Some(o)) => RunTarget::EndedAs(from_name(o)),
            ("Ended", None) => RunTarget::EndedAsAttempt,
            (s, _) => RunTarget::Status(from_name(s)),
        };
        assert_eq!(target, row.to, "{id}'s To");
        assert_eq!(doc_on::<RunOn>(&r[2]), row.on, "{id}'s On");
        assert_eq!(from_name::<RunGuard>(&ticks(&r[3])[0]), row.guard, "{id}'s guard");
    }
    for r in table(&doc, "| Run guard | Passes when |") {
        let g: RunGuard = from_name(r[0].trim_matches('`'));
        assert_eq!(g.definition(), r[1], "{}'s definition", r[0]);
    }
}

#[test]
fn guards_match_section_4_5() {
    let doc = doc();
    let rows = table(&doc, "| Guard | Passes when | Rows |");
    assert_eq!(rows.len(), Guard::ALL.len());
    for (r, g) in rows.iter().zip(Guard::ALL) {
        assert_eq!(r[0].trim_matches('`'), g.name(), "guards out of order");
        assert_eq!(g.definition(), r[1], "{}'s definition", g.name());
        let mut listed = BTreeSet::new();
        for item in bare(&r[2]).split(", ").map(str::trim) {
            match item.split_once('–') {
                Some((a, b)) => {
                    let pos = |id: &str| Edge::ALL.iter().position(|e| e.to_string() == id).unwrap_or_else(|| panic!("{id}"));
                    listed.extend(Edge::ALL[pos(a)..=pos(b)].iter().copied());
                }
                None => {
                    listed.insert(*Edge::ALL.iter().find(|e| e.to_string() == item).unwrap_or_else(|| panic!("{item:?}")));
                }
            }
        }
        let used: BTreeSet<Edge> = EDGES.iter().filter(|row| row.guard == g).map(|row| row.edge).collect();
        assert_eq!(listed, used, "the rows {} guards", g.name());
    }
}
