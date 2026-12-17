# Fleet v2 contracts: M1 to M4

**Status:** frozen for M1 and M2 once the lead accepts it (S-30, WH-FLEET W01). Changing a type, table, wire message or error code after that needs a revision here first, with new fixtures.

| Input | Pinned |
| --- | --- |
| Code baseline | `3cea05b` (`main`). Line numbers below are at that commit. M0's fixes land first and don't change these contracts. |
| S-30 intent | `spec/S-30-intent.md`, sha256 `ab0b62ed…f253` (with D7 Yard and D8 Rex only) |
| WH-FLEET r1 | `spec/fleet-implementation.md`, sha256 `eb0cbe10…66c7` |
| Yard alignment | `spec/yard-alignment.md`, sha256 `9726cc52…cc06` (Yard `a06e50e`, rex-rs `42f24b8`) |
| Architecture review | `spec/architecture.md`, sha256 `97dac883…f452` |
| Runtime scope | S-30 D8, 2026-12-12: **Fleet v2 is Rex only.** No Herdr worker, binding or parity. This overrides WH-FLEET D04's "preserve Herdr". The legacy hub's Herdr support stays as it is, untouched, until its removal is decided (§1, "Rex only"). |

How to read it:

- WH-FLEET governs anything this document doesn't settle. References like "WH-FLEET §6" point there and aren't repeated.
- **[decided here]** marks a choice WH-FLEET leaves open or gets wrong. The lead reviews each one.
- **[Yard n]** marks where one of the nine Yard constraints shapes a contract.
- Fixtures for the shapes below are in `tests/fixtures/execution/v1/`. Nothing reads them yet. W01's first package decodes every one of them in a test.

Contents: [1 Scope](#1-scope-and-decisions) · [2 Vocabulary](#2-vocabulary-and-identifiers) · [3 Types](#3-rust-types-srcexecution) · [4 State machine](#4-state-machine) · [5 Storage](#5-storage) · [6 Record](#6-record-integration) · [7 Dispatcher](#7-dispatcher-and-surfaces) · [8 Embedded worker](#8-the-embedded-worker-fleet-of-one) · [9 Owner API](#9-owner-api-v1-for-m1m2) · [10 Worker protocol](#10-worker-protocol-for-m2) · [11 Q1](#11-q1-one-driver-on-the-macbook-pro) · [12 k8s check](#12-k8s-readiness-check-d4) · [13 Yard](#13-yard-wheelhouse-steps-24-on-these-contracts) · [14 Fixtures and tests](#14-fixtures-and-tests) · [15 Work breakdown](#15-work-breakdown) · [16 Decisions](#16-decisions) · [17 M3 and M4](#17-m3-and-m4-scope-and-decisions) · [18 Scheduler](#18-the-scheduler-m3) · [19 Pools and grants](#19-pools-and-grants-m3) · [20 Admission](#20-admission-limits-m3) · [21 Change feed](#21-the-change-feed-and-snapshot-m3) · [22 rex-rs](#22-the-runtime-adapter-on-rex-rs-m3) · [23 Operations](#23-operations-and-diagnostics-m3) · [24 Placement UI](#24-placement-in-the-web-phone-and-mac-app-m3) · [25 Publisher](#25-m4-controllers-and-the-publisher) · [26 Review and Build](#26-m4-review-and-build-through-the-dispatcher) · [27 State machine](#27-the-state-machines-additions) · [28 Additions](#28-additions-to-types-wire-and-the-owner-api) · [29 Fixtures and tests](#29-fixtures-and-tests-for-m3-and-m4) · [30 M5 outline](#30-m5-an-outline-of-its-design) · [31 Decisions](#31-m3-and-m4-decisions)

## 1. Scope and decisions

### What M1 and M2 deliver

| Milestone | Delivers | Acceptance |
| --- | --- | --- |
| M1 · Run model, fleet of one | This document and its fixtures. `src/execution/` types. Durable requests, runs, attempts and bindings in the hub store, with request-ID idempotency. One dispatcher for every creation surface. An embedded worker with its own journal database, an inert wrapper and a one-time activation. `Store::append_folded` made transaction-aware, so admission is one commit. Owner API v1 for runs, and `wh run`. **No workflow change; the timeline gains run milestones** (S7; the S-30 intent is amended to say so). | T04, T05, T12 on one Mac. P01: local p95 start overhead within 10% of `3cea05b`. |
| M2 · Two Macs, one control plane | The Studio's hub is the control plane plus its embedded worker. The MacBook Pro enrolls with a one-use invite and connects out over the tailnet. Inventory and reconciliation on reconnect. A run-scoped local endpoint and run tokens for `wh` in a managed pane. Live prompts answered by binding. `wh workers`. | J1 steps 1–4 in both directions. A lid close leaves the laptop's attempt uncertain, then reconciles with no second start. One driver per Rex. T09, T10, T11 on the real Macs. |

### Deferred

| Item | Where it lands |
| --- | --- |
| Scheduler ranking, pools, fairness, provider permits, drain and revoke UI | M3 (W05, W10–W12). M1 and M2 place by pin or the one eligible worker. |
| Change feed and snapshot (`/api/v1/changes`, `/api/v1/snapshot`) | M3 (W10). M1–M2 clients keep `/api/state` and `/api/events`. |
| Runtime adapter on rex-rs everywhere | M3. M2 uses rex-rs only where §8.8 says. |
| Effect ledger, publisher, checkpoints, Build and Review on remote workers | M4 (W13–W15). M1 routes their launches through the dispatcher on the embedded worker only. |
| Provider pools (Yard), sandbox workers, headless enrollment | Contract here (§10.9, §13). Built after M5's decision. |
| Detached offline work, history conversion, Teams changes, failover | Cut by D2, D3, the intent's Teams line and D1. |
| Herdr in Fleet v2 | Cut (Rex only, below). The legacy hub keeps its Herdr paths unchanged. |

### S-30 decisions as constraints

| ID | Constraint on these contracts |
| --- | --- |
| D1 Home | One control plane per fleet. The Studio's hub runs it. There's one `authority_generation`, raised only by a deliberate restore (§3.1). No contract has a second authority or a failover path. |
| D2 Laptop | A worker that stops reporting leaves its attempts in phase with observation `unreachable` (then `unknown` after reconciliation fails), never failed. New work waits. A worker spools events and replays them on reconnect (§10.5). Nothing here lets a worker act as an authority. |
| D3 History | Dockets keep their `D-n` and `S-n` names and v1 chains. Runs, attempts and the rest get opaque IDs; dockets don't. New managed dockets are opened on the Studio by its `Store::next_docket`. |
| D4 Platform | Every contract passes the Linux pod walk in §12. The worker build has no macOS-only dependency in `src/execution/` or the worker protocol. Kubernetes workers aren't built. |
| D5 Plan shape | Packages in §15 are cut by milestone. W-, T- and P-IDs stay as tags. |
| D6 P0 bugs | M0 lands before M1. M1's dispatcher keeps M0's guarantees as part of its contract: refusal before any runtime call (T01), retained coverage (T02), and create outcomes `not_created`, `created`, `unknown` (T03). |
| D7 Yard | Yard is a provider pool that the contracts admit without change: the nine constraints below, tagged **[Yard n]**, and §13. |
| D8 Rex only | The section below. Herdr-only e2e suites (`build-herdr`, `review-herdr`) are off on `feat/fleet-v2`; a Herdr-only step that breaks in the mixed suites is removed, not fixed. |

### Rex only

| Rule | Where |
| --- | --- |
| The worker's only runtime is Rex: rex-rs, with the Rex CLI as the fallback. The adapter boundary stays (one type the worker calls, §8.7), so another runtime could be added later without touching the protocol. | §8.7, §8.8 |
| `RuntimeKind` has one value, `rex`. No Herdr worker, binding, capability, inventory or parity test. | §3.6, §3.7, §5.2 |
| Herdr starts (`--host herdr:<m>`, or a Mac whose spawn runtime is Herdr) and Review or Build on a Herdr Mac stay on the legacy path, untouched: no run, no attempt, no binding. | §7.2 |
| The legacy hub's Herdr follower (`runtime::herdr::follow`), its adoption of Herdr terminals, hooks and answers stay as they are until Herdr's removal is decided. The worker never reads or acts on a Herdr terminal. | §7.3, §8.1, §11 |
| WH-FLEET W04's "test Rex and Herdr capabilities" and T21's "both supported runtime adapters" become Rex only. The mixed suites keep running; a Herdr-only step in them that breaks is removed, not fixed (D8). | §14.2 |

### Yard constraints as constraints

| Yard | Where it's met |
| --- | --- |
| 1 Two kinds of capacity | `WorkerKind` and `Capacity` (§3.6), offers to providers (§10.9), the scheduler filter (§7.6). |
| 2 Suspended is first-class | `AttemptPhase::Suspended`, `Observation::Suspended` (§3.4), edges A16, A17 and A17w (§4.2). |
| 3 No long-lived connections into workers | The worker transport is one worker-initiated `exchange` request (§10.1). The control plane never follows a worker's or sandbox's Rex. |
| 4 deckhand can implement it | `src/execution/` imports only `serde`, `serde_json` and `sha2` (§3.0). Auth is a signed request or a bearer token (§10.2). |
| 5 Provider enrollment | `Invite` for hosts and providers; providers mint sandbox credentials (§10.3). |
| 6 Run-scoped `wh` by token | `RunScope`, run tokens and `/agent/v1` (§3.12, §9.6). |
| 7 Code as git bundles | `CodeSource::Bundle` and `ReturnBundle` (§3.8, §10.6). Workers never hold provider credentials. |
| 8 deckhand's safe input | `InputReadiness`, `Delivery`, delivery rules (§3.9, §8.5). |
| 9 Rex idempotency key | `CreateIdempotency` capability and the launch key (§8.4). WH-FLEET §6 step 4 corrected there. |

## 2. Vocabulary and identifiers

| Term | Meaning here |
| --- | --- |
| Run | One role assigned within a docket: what was asked, by whom, with which spec. A run has one or more attempts. A deliberate new assignment is a new run. |
| Attempt | One try of a run on one worker. Keyed `(run, n)`, `n` from 1. Terminal attempts never change. A retry is attempt `n+1`. |
| Binding | Ties an attempt to a runtime target: worker, runtime instance, session, window, pane, agent session. It has a generation that grows when the input target changes (a new agent session in the same pane counts). |
| Worker | Execution capacity that takes attempts and drives its own local Rex. Kinds: `embedded` (inside the control plane's `wh serve`), `host` (an enrolled Mac or Linux box), `sandbox` (a provider's sandbox, deckhand). A basic placement on a legacy Rex host (`rex:<label>`) has no worker of its own: its attempt names the hub's embedded worker, and the hub drives the host directly as today (N7). |
| Provider | An enrolled principal that makes or claims sandboxes on demand (Yard). It isn't a worker; its sandboxes are. |
| Request ID | The caller's key for one deliberate submission. Idempotency scope is `(principal, request_id)`. |
| Role instance | The exclusion key for "one live run per role": `review:captjt/wheelhouse#61/r2/claude`, `build:D-40/builder`. An interactive agent has none, so every start is its own instance. |
| Enrollment generation | Grows when a worker's identity is reissued (rotation or re-enrollment). Old sessions and credentials die with it. |
| Boot ID | New random value each time the worker process (or sandbox pod) starts. A new boot invalidates unused offers and preparation leases. |
| Connection generation | Grows each time a worker opens a new session with `Register`. Messages from an older session are refused. |
| Binding generation | Grows when an attempt's input target changes. Input naming an older generation is refused. |
| Authority generation | The control plane's own generation. Starts at 1. Only a deliberate restore raises it (WH-FLEET §13). Workers refuse commands from an older one. |
| Correlation ID | The non-secret value a launched wrapper carries in its argv, so it can find its launch. |
| Activation | The one-time grant that lets a wrapper fetch its task and exec the agent. |
| Delivery | One piece of input typed into a bound pane: an initial prompt, a message, an answer. Delivered at most once per delivery ID. |

### 2.1 Identifier formats [decided here]

| ID | Format on the wire | Made by | Display alias |
| --- | --- | --- | --- |
| `RunId`, `BindingId`, `RequestId`, `WorkerId`, `ProviderId`, `OfferId`, `CommandId`, `EventId`, `ActivationId`, `CorrelationId`, `SessionId`, `BootId`, `ControlId`, `InviteId`, `TokenId`, `DeliveryId` | 32 lowercase hex digits: 128 random bits. Parsing refuses any other length or case. | Control plane, except `RequestId` (caller), `CommandId` and `DeliveryId` from an owner client (caller; the control plane makes its own for worker commands), `BootId`, `EventId`, `CorrelationId` (worker) | See below |
| Attempt | `(RunId, n)`, `n: u32` from 1 | Control plane | |
| Docket | Unchanged: `D-12`, `S-3`, `ACME-12` (D3) | `Store::next_docket` | |
| Generations | `u32` (enrollment, binding) or `u64` (connection, authority, revisions), from 1 | Their owners | |
| Digest | `sha256:<64 lowercase hex>` | Anyone, over exact bytes | |

Display aliases are for people only. Nothing authorizes or resolves by them except the CLI's lookup, which asks the control plane.

| Alias | Example | Rule |
| --- | --- | --- |
| Run | `D-12/r2` | The docket, then the run's ordinal on it, given by the control plane in the accept transaction (`exec_runs.ordinal`, unique per docket). |
| Attempt | `D-12/r2.1` | Run alias, then `n`. |
| Binding | `D-12/r2.1 g3` | Attempt alias, then the generation. |
| Worker | `studio`, `mbp`, `yard/sb-d12` | The label given at enrollment, unique among live workers. A sandbox is `<provider label>/<sandbox name>`. |
| Request | first 8 hex | Shown after a timeout so a script can replay it. |

No ID is derived from a label, a `rex:<host>` tag, a path, a time or a pane number (WH-FLEET §3). The one derived ID is a sandbox worker's (§10.3), and it hashes the provider's ID with its own sandbox ID, never a name.

## 3. Rust types (`src/execution/`)

### 3.0 Module rules

- `src/execution/` holds types, the digest, and the pure transition table. It imports `std`, `serde`, `serde_json` and `sha2` only. It never imports `crate::hub`, `crate::store`, `crate::record`, `crate::runtime`, `tokio` or `rusqlite`. A test greps the module's `use` lines and fails on anything else. **[Yard 4]** This is what lets it become a crate shared with `yard-types` later. Don't make the crate now.
- Files: `ids.rs`, `spec.rs`, `state.rs`, `codes.rs`, `worker.rs`, `binding.rs`, `workspace.rs`, `input.rs`, `receipt.rs`, `journal.rs`, `wire.rs`, `transition.rs`, `digest.rs`, `mod.rs`.
- Code that does I/O, or reads the filesystem or other crate modules, lives elsewhere: `src/control/` (the control plane: normalization, accept, dispatch, admit, storage, owner API), `src/scheduler/` (pure placement), `src/worker/` (journal, launch, wrapper, local endpoint, link). §15 assigns them.
- Times on the wire are RFC 3339 UTC to the millisecond (`crate::time::now_ms`'s format), for display only. Nothing orders or expires by a wall clock from another machine. Deadlines are monotonic and local to one boot (WH-FLEET §5).

**Forward compatibility.** A field with no `#[serde(default)]` is required. Readers ignore fields they don't know (no `deny_unknown_fields`), like the record (`docs/record.md`). Two exceptions:

1. A request that needs new mandatory semantics names them in `requires` (a feature list). A server that doesn't know one refuses with `unsupported_feature`. Unknown fields outside `requires` are ignored and never digested.
2. Decision enums (`AttemptPhase`, `Outcome`, `Desired`, `RunStatus`, wire `Command` and `Event` types) are strict: an unknown value fails to decode. A peer only sends them after version negotiation (§10.4). `ReasonCode` alone has `#[serde(other)] Other`, since it's only shown.

serde's derive refuses a duplicate field in a struct, which covers WH-FLEET's "reject duplicate keys" for every typed body.

### 3.1 Identifiers (`ids.rs`)

```rust
use serde::{Deserialize, Serialize};

/// 128 random bits. On the wire: exactly 32 lowercase hex digits.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Id128([u8; 16]);

impl Id128 {
    pub fn from_bytes(b: [u8; 16]) -> Self;
    /// Exactly 32 of `[0-9a-f]`; anything else is an error.
    pub fn parse(s: &str) -> Result<Self, IdError>;
    pub fn hex(&self) -> String;
    /// The first 8 hex digits, for display.
    pub fn short(&self) -> String;
}
// Serialize as `hex()`, Deserialize with `parse`.

macro_rules! ids { ($($n:ident),*) => { $(
    #[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug, Serialize, Deserialize)]
    #[serde(transparent)]
    pub struct $n(pub Id128);
)* } }
ids!(RunId, BindingId, RequestId, WorkerId, ProviderId, OfferId, CommandId, EventId,
     ActivationId, CorrelationId, SessionId, BootId, ControlId, InviteId, TokenId, DeliveryId, EffectId);

/// One attempt of one run.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug, Serialize, Deserialize)]
pub struct AttemptRef {
    pub run: RunId,
    pub n: u32, // from 1
}

pub type Revision = u64;      // run and attempt state, from 1, +1 per committed change
pub type AuthorityGen = u64;  // from 1
pub type EnrollmentGen = u32; // from 1
pub type ConnectionGen = u64; // from 1, per worker
pub type BindingGen = u32;    // from 1, per attempt

/// `sha256:<64 lowercase hex>` of exact bytes. Validated on deserialize.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Debug, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Digest(String);

impl Digest {
    pub fn of(bytes: &[u8]) -> Self;
}

/// A full git object id: 40 (SHA-1) or 64 (SHA-256) lowercase hex.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Debug, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct GitOid(String);
```

### 3.2 The run spec and request (`spec.rs`, `digest.rs`; normalization in `src/control/normalize.rs`)

The spec is the user's intent: what the digest covers. Policy (argv, resource ceilings, how the prompt is delivered, where code comes from) is computed by the control plane and stored apart from it (`exec_runs.policy`), as WH-FLEET §4 asks.

```rust
use std::collections::BTreeSet;

pub const SPEC_VERSION: u32 = 1;

/// POST /api/v1/runs, and the dispatcher's input from every surface.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RunRequest {
    pub v: u32,                         // required: 1
    pub request_id: RequestId,          // required: the caller's, once per deliberate action
    pub spec: RawRunSpec,               // required: normalized into a RunSpec before digesting
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub requires: BTreeSet<String>,     // optional: mandatory features beyond v1
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supersede: Option<RunId>,       // optional: end this live run of the same role instance first
}

/// What a caller sends: loose, so normalization (not decoding) decides what
/// it means. Strings where RunSpec has enums; optional where RunSpec has defaults.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RawRunSpec {
    pub v: u32,
    pub target: RawTarget,
    pub role: RoleSpec,
    pub agent: RawAgent,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<PromptSpec>,
    pub workspace: WorkspaceSpec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placement: Option<RawPlacement>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resources: Option<Resources>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<Priority>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RawTarget { Docket { docket: String }, NewDocket }

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RawAgent {
    #[serde(default)]
    pub app: String,                    // `""`, `claude`, `antigravity`, … mapped by normalization
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum RawPlacement {
    Auto { #[serde(default, skip_serializing_if = "Vec::is_empty")] requires: Vec<String> },
    Pin { worker: WorkerId, #[serde(default, skip_serializing_if = "Vec::is_empty")] requires: Vec<String> },
    Pool { pool: String, #[serde(default, skip_serializing_if = "Vec::is_empty")] requires: Vec<String> },
    Basic { host: String },
    ThisDevice { #[serde(default, skip_serializing_if = "Vec::is_empty")] requires: Vec<String> }, // resolved to Pin with Ctx.worker
}

/// The normalized spec: what's digested and stored.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RunSpec {
    pub v: u32,                         // required: SPEC_VERSION
    pub target: Target,                 // required
    pub role: RoleSpec,                 // required
    pub agent: AgentProfile,            // required
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<PromptSpec>,     // optional: none starts the agent with no task
    pub workspace: WorkspaceSpec,       // required
    pub placement: Placement,           // required ("auto" when the caller says nothing)
    pub resources: Resources,           // required after normalization
    pub priority: Priority,             // required after normalization
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,          // optional: a new docket's title, as you gave it
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Target {
    Docket { docket: String },          // an open docket this control plane writes
    NewDocket,                          // opened in the accept transaction
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RoleSpec {
    pub kind: RoleKind,
    /// The exclusion key. None for `agent`: each run is its own instance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance: Option<String>,
    /// What the record's `claim.role` says: `Build builder`, `claude reviewer`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub round: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoleKind { Agent, Reviewer, Checker, Builder, Helper }

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentProfile {
    pub app: AgentApp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AgentApp { ClaudeCode, Codex, Agy, Pi } // the app names `start::program` returns

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PromptSpec {
    pub text: String,
    /// Staged images by digest, in the order the prompt names them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<Digest>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WorkspaceSpec {
    /// A registered folder on one worker (today's `wh start -C`). Pinned to
    /// that worker, shared, never exclusive. Absolute path, as that worker sees it.
    Folder { path: String },
    /// A repo at an exact revision.
    Git {
        repo: String,                   // `owner/name`
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base: Option<GitOid>,
        head: GitOid,
        mode: IsolationMode,
        /// Writable only: the lineage a Build keeps across attempts.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lineage: Option<String>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IsolationMode { Isolated, Writable, Blind }

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum Placement {
    Auto {
        #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
        requires: BTreeSet<String>,
    },
    /// A hard pin. "This Mac" is resolved to this before digesting.
    Pin {
        worker: WorkerId,
        #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
        requires: BTreeSet<String>,
    },
    /// A named pool: an enrolled host pool, or a provider's (`yard:rex-claude`).
    Pool {
        pool: String,
        #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
        requires: BTreeSet<String>,
    },
    /// A legacy basic Rex host (`rex:<label>`): no worker, no activation,
    /// the brief goes in the prompt (`start::prompt_elsewhere`). Herdr hosts
    /// aren't a placement: they stay on the legacy path (§7.2).
    Basic { host: String },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Resources {
    pub slots: u32,                     // default 1
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Priority { Interactive, Normal, Background }
```

**Normalization** (`control::normalize::spec(raw: RawRunSpec, &Ctx) -> Result<RunSpec, ErrorCode>`), in this order. It lives in `src/control/`, not `src/execution/`, because it reads the filesystem and other modules' rules. `Ctx` carries the submitting endpoint's worker ID and home folder; it's never read from the request. Decoding a `RawRunSpec` fails only on JSON that isn't one (`malformed`); every rule below answers `invalid_spec` or `unsupported_version`.

| Field | Rule |
| --- | --- |
| `v` | Must be 1, else `unsupported_version`. |
| `target.docket` | Trimmed, upper-cased (as `main.rs` `normalize` does), must parse as a docket ID (`crate::fleet::is_fleet`, or a workspace's). |
| `agent.app` | `""`, `claude`, `claude-code` → `claude-code`; `agy`, `antigravity` → `agy`; `codex`; `pi`. Anything else: `invalid_spec` (the list `start::program` accepts). |
| `agent.model`, `agent.effort` | Trimmed; empty → none. |
| `prompt.text` | Trimmed. Empty with no images → `prompt` is none. No length limit beyond what `wh start` takes today (S7). |
| `title` | Trimmed; empty → none; only with `new_docket`, else `invalid_spec`. |
| `workspace.path` | `~` and `~/…` expanded with `Ctx.home` when the placement is this endpoint's worker, then `std::fs::canonicalize`d there (as `main.rs` `Cmd::Start` does), before the accept transaction, outside the hub lock (S6). For another worker it must already be absolute; that worker validates it. Relative paths: `invalid_spec`. |
| `workspace.repo` | `owner/name`, as `crate::memory` validates repo names. |
| `placement` | Absent → `auto`. `this_device` (a `RawPlacement` only) → `pin` with `Ctx.worker`; a phone has no worker and gets `invalid_spec`. Legacy `host`: `local` → `pin` to the endpoint's worker; `rex:x` → `basic`. A `herdr:y` host, or a local start on a Mac whose spawn runtime is Herdr, never reaches normalization: the legacy path takes it (§7.2). |
| `requires` sets | Trimmed, lower-cased, deduplicated, empty strings dropped. |
| `resources.slots` | Absent → 1. 0 → `invalid_spec`. |
| `priority` | Absent → `interactive` for `agent` roles, `normal` for the rest. |
| `role.instance` | `agent` must have none. Other kinds must have one (controllers make it). |

**Digest rule.**

```text
spec_digest = "sha256:" + lowerhex(SHA-256("wh-run-spec/v1\n" || canonical(spec)))

canonical(spec) is the normalized RunSpec as JSON with:
  - object keys sorted by their UTF-8 bytes, at every level;
  - no whitespace (separators "," and ":");
  - strings escaped as serde_json escapes them: \" \\ \b \f \n \r \t, other
    control characters as \u00xx (lowercase hex), everything else as raw UTF-8;
  - integers only (the spec has no floats);
  - none and empty collections omitted (the skip_serializing_if above),
    every other field present.
```

This crate builds `serde_json` with `preserve_order` (`Cargo.toml`), so `to_vec(&spec)` emits declaration order. `digest::canonical` must serialize to a `Value` and write it with sorted keys. The vectors catch a mistake. A request carries only intent: transport time, retry count, the caller's identity and `requires` are outside the digest.

**Test vectors** (`tests/fixtures/execution/v1/digest-vectors.json` holds them with their raw inputs):

```text
A  legacy `wh start "Fix the flaky retry test"` in ~/git/api on this Mac
canonical: {"agent":{"app":"claude-code"},"placement":{"mode":"pin","worker":"5f0c2a9be1d84f7aa0c3e6d1b2f49a77"},"priority":"interactive","prompt":{"text":"Fix the flaky retry test"},"resources":{"slots":1},"role":{"kind":"agent"},"target":{"kind":"new_docket"},"v":1,"workspace":{"kind":"folder","path":"/Users/you/git/api"}}
digest:    sha256:a4b08cf76bb7ac6416ee804bd00fe495fb8f5f01e58cab76627b818a7361949d

B  a reviewer for captjt/wheelhouse#61 on D-42
canonical: {"agent":{"app":"claude-code","effort":"high"},"placement":{"mode":"auto","requires":["git","rust"]},"priority":"normal","prompt":{"text":"Review PR 61 at its head."},"resources":{"slots":1},"role":{"instance":"review:captjt/wheelhouse#61/r1/claude","kind":"reviewer"},"target":{"docket":"D-42","kind":"docket"},"v":1,"workspace":{"base":"1111111111111111111111111111111111111111","head":"2222222222222222222222222222222222222222","kind":"git","mode":"isolated","repo":"captjt/wheelhouse"}}
digest:    sha256:0ceb28fbb60f97cd921f8ee147bf30f34656270564dd2ce469374577cdc94269
```

Vector A's raw input is the legacy body `{"app":"claude","cwd":"~/git/api","prompt":"  Fix the flaky retry test\n","title":"","host":"local"}` with `Ctx { home: "/Users/you", worker: 5f0c… }`. A client that sends B's fields in another order, or spells out `"resources":{"slots":1}`, gets the same digest.

### 3.3 Run desired and observed state (`state.rs`)

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Desired { Run, Cancel }

/// Derived from `desired` and the current attempt (§4.3). Stored for queries.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus { Queued, Placing, Starting, Running, Waiting, Suspended, Finishing, Uncertain, Stopping, Ended }

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RunState {
    pub run: RunId,
    pub alias: String,                       // D-12/r2
    pub docket: String,
    pub role: RoleSpec,
    pub spec_digest: Digest,
    pub desired: Desired,
    pub status: RunStatus,
    pub revision: Revision,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue: Option<QueueReason>,          // while Queued: why it waits
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<u32>,                // the attempt that counts now
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<Outcome>,            // once Ended
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,             // (M3) `exec_runs.project` (§18.2): who it competes with for its turn
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<Priority>,          // (M3) `exec_runs.priority`
    pub created_at: String,
    pub updated_at: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attempts: Vec<AttemptState>,         // oldest first, all of them
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub results: Vec<ResultView>,            // (M4) admitted results (§26.6, §28.2)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finish_requested_at: Option<String>, // (M4) a controller's finish (§26.2, §28.2)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResultView {
    pub attempt: AttemptRef,
    pub name: String,
    pub version: u32,
    pub marker: String,
    pub files: Vec<FileRef>,
    pub at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct QueueReason {
    pub code: ReasonCode,
    pub text: String,                        // display-safe: no other project's names
    pub since: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage: Option<Stage>,                // (M3) the stored reason's stage (§18.10), `exec_runs.queue_stage`
}
```

### 3.4 Attempt phase and observation (`state.rs`)

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttemptPhase {
    Offered,     // a durable offer, provisional allocation
    Reserved,    // the worker owns the slot and workspace lock
    Preparing,   // materializing the workspace
    Starting,    // launch intent journaled; create, bind, activate
    Running,     // activation consumed and the agent exec'd
    Waiting,     // on a person: a blocked prompt (reason says which)
    Suspended,   // [Yard 2] the sandbox is paused with its state kept; wakeable
    Finishing,   // the process ended; outputs being collected
    Stopping,    // cancel committed; waiting for stop proof
    Unknown,     // may be running; prior phase and locks kept until resolved
    Quarantined, // contradictory evidence, or stalled (V8); an owner decides
    Ended,       // terminal: see AttemptEnd
}

impl AttemptPhase {
    pub fn is_terminal(self) -> bool { matches!(self, AttemptPhase::Ended) }
    /// Holds its workspace lock and allocation (Quarantined too: I07, V8).
    pub fn holds(self) -> bool { !self.is_terminal() }
    /// Counts against slots (Suspended keeps the workspace, frees the slot).
    pub fn charges_slot(self) -> bool { !matches!(self, AttemptPhase::Ended | AttemptPhase::Suspended | AttemptPhase::Offered) }
    /// A pen move on its docket must wait (replaces M0's in-memory pending set).
    /// `control::store::blocking_pen` also skips basic attempts (N6): a basic
    /// attempt in Unknown never blocks the pen, as M0's ticket ends at `settle`.
    /// Quarantined never blocks it: the move notes it on the record (V8, §7.4).
    pub fn blocks_pen(self) -> bool {
        matches!(self, AttemptPhase::Offered | AttemptPhase::Reserved | AttemptPhase::Preparing | AttemptPhase::Starting | AttemptPhase::Unknown)
    }
}

/// How fresh the live view of an attempt is. Never authoritative history:
/// it changes nothing in AttemptPhase by itself (WH-FLEET §6).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "quality", rename_all = "snake_case")]
pub enum Observation {
    /// The worker reported within the stale window, with complete coverage.
    Current { age_ms: u64 },
    /// The worker reports, but coverage of this binding is partial (M0's coverage).
    Stale { age_ms: u64, reason: ReasonCode },
    /// [Yard 2] Paused on purpose by its provider: state kept, wakeable.
    Suspended { since: String, wake: WakePolicy },
    /// The worker missed 3 exchange intervals (a sleeping laptop).
    Unreachable { since: String },
    /// Nothing trustworthy: a new boot not yet reconciled, or a gap.
    Unknown { reason: ReasonCode },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WakePolicy { OnDemand, OnAction, Never }

/// N7: `required` for a dispatched attempt (offer, workspace, wrapper and
/// activation); `not_required` for an attached or basic one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivationMode { Required, NotRequired }

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AttemptState {
    pub attempt: AttemptRef,
    pub alias: String,                       // D-12/r2.1
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker: Option<WorkerId>,            // none while a pool's offer is with its provider
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<ProviderId>,
    pub worker_label: String,                // or the pool's, until a sandbox is reserved
    pub activation: ActivationMode,          // N7
    pub phase: AttemptPhase,
    /// V7: while Unknown, the phase it left (`exec_attempts.prior_phase`);
    /// A23's `Prior` target returns to it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prior_phase: Option<AttemptPhase>,
    pub observation: Observation,
    pub revision: Revision,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<ReasonCode>,          // why it's Waiting, Unknown or Quarantined
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placement: Option<PlacementNote>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding: Option<Binding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end: Option<AttemptEnd>,
    pub created_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PlacementNote {
    pub codes: Vec<ReasonCode>,              // why this worker, in order
    pub text: String,                        // "This Mac · pinned · folder here"
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AttemptEnd {
    pub outcome: Outcome,
    pub reason: ReasonCode,
    pub at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt: Option<Digest>,             // the signed receipt's blob
    /// Evidence that arrived after the outcome was fixed (a late success after a cancel).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub late: Vec<Digest>,
}
```

### 3.5 Outcome, reason and error codes (`codes.rs`)

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Completed,   // the role's required result was admitted (Review, Build roles: M4)
    Exited,      // the agent ended and the role requires no result (interactive)
    Failed,      // ended with a failure the worker proved (exit code, failed prepare after create)
    Canceled,    // stopped on request, with stop proof
    NotStarted,  // provably never activated: declined, expired, prepare failed, not created
    Lost,        // positively gone with no terminal evidence (complete coverage, no process)
    Superseded,  // replaced by an operator or policy while unknown or quarantined
}

/// Why. Shown to people and kept on the record; never decides anything alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasonCode {
    // admission
    DocketMissing, DocketClosed, DocketHeld, DocketNotWritable, SharedDocket, RoleBusy,
    // placement and queueing
    Pinned, PinnedWorkerOffline, PinnedWorkerDraining, NoEligibleWorker, NoCapacity,
    ProviderQueued, MissingTool, MissingAgent, UnsupportedMode, FolderHere, OnlyWorker,
    // offer and preparation
    OfferExpired, Declined, NewBoot, PrepareFailed, RevisionUnavailable, WorkspaceLocked, DiskLow,
    // start
    NotCreated, CreateUnknown, DuplicateWrapper, ActivationRefused, ActivationExpired,
    WrapperTimeout, ExecFailed,
    // running and waiting
    PermissionPrompt, Question, SignIn, Paused, Woken,
    // ending
    AgentExited, PaneClosed, ResultAdmitted, CanceledByOwner, CanceledByController,
    SupersededByRun, WorkerRevoked, Lost,
    // observation
    CoveragePartial, CoverageFailed, Unreachable, GapInStream, StreamConflict, IdentityConflict,
    LateResult, Unreconciled,
    // round 2: B1, B3, B4, B5, S8
    ObservedExit, NewSession, Left, JoinedElsewhere, WrapperGone, PenAway, RuntimeRestarted,
    // round 3: N1, S9 note
    NotAdmitted, Contended,
    // round 4: V7 (what `step()` refuses with, M1-A r1), V8
    NoEdge, AmbiguousEdge, Stalled,
    // M3: eligibility and placement (§18.3, §18.10)
    WorkerDraining, WorkerQuarantined, WorkerUnreachable, NotInPool, GrantRole, GrantProject,
    MissingFeature, OsMismatch, RuntimeUnavailable, NoSource, InteractiveReserve, PreparingFull,
    PermitExhausted, FairShare, ProjectCap, Withdrawn, DeclinedHere,
    // M3: why a candidate won (§18.4's placement note)
    RepoCached, Origin, MostFree, HoldsLineage,
    // M3: the event store (§21.6); `BelowFloor`, not "stale epoch" (M3r1 notes)
    BelowFloor,
    // M4: results, workspaces and effects (§25, §26)
    ResultMissing, ResultConflict, CheckpointIncomplete, CheckpointMismatch, LineageBusy, BundleFailed,
    InvalidInput, HeadMoved, DraftChanged, NewerVersion, StoodDown, BranchMoved, PrClosed, BundleBad,
    ParentFailed, ProviderRefused, LookupNeeded, PublisherRestarted, Restored, Resolved, Finished,
    Retried,
    // M5: provider sandboxes (§10.9, §18.8)
    SandboxStartTimeout,
    #[serde(other)]
    Other,
}

/// API and wire errors: a stable code, its HTTP status and retry disposition.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    Malformed,            // 400 never        bad JSON, duplicate field, bad ID
    UnsupportedVersion,   // 400 never
    UnsupportedFeature,   // 422 never        a `requires` entry this server doesn't know
    InvalidSpec,          // 422 never        normalization refused a field
    Unauthenticated,      // 401 never
    Forbidden,            // 403 never        or 404 not_found where existence is private
    NotFound,             // 404 never
    RequestConflict,      // 409 never        same request_id, different digest
    DocketClosed,         // 409 after_change
    DocketHeld,           // 409 after_change
    DocketNotWritable,    // 409 after_change pen away, read-only copy
    RoleBusy,             // 409 after_change a live run holds the role instance
    StaleRevision,        // 409 after_change expected_revision or attempt doesn't match
    AlreadyEnded,         // 409 never
    BindingManaged,       // 409 never        wh join from a pane another run holds
    DuplicateWrapper,     // 409 never        a second wrapper for one launch gets nothing
    DuplicateWorker,      // 409 never        two machines register as one worker (M2-A r1, the lead's review)
    LabelTaken,           // 409 after_change a live worker or provider has that label
    Gone,                 // 410 never        a void launch, a token already claimed
    CursorExpired,        // 410 never        take a fresh snapshot
    AdmissionPressure,    // 429 later        retry_after_ms set
    Unavailable,          // 503 later
    OutcomeUnknown,       // 502 same_request the runtime may have acted: replay the request id
    RuntimeEnrolled,      // 409 never        a basic `rex:` start on an enrolled worker's Rex (S10)
    InvalidState,         // 409 after_change the run's state doesn't take that command (M1-E r2)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Retry { Never, AfterChange, Later, SameRequest }

/// Every /api/v1 and /worker/v1 error body: {"error": ApiError}.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ApiError {
    pub code: ErrorCode,
    pub message: String,                     // display-safe, one or two sentences
    pub retry: Retry,
    pub correlation: String,                 // 8 hex: grep the hub log for it
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<Revision>,          // the current revision, on stale_revision
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<RunId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub docket: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<DeliveryId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding: Option<BindingId>,
}
```

### 3.6 Worker identity, capabilities and capacity (`worker.rs`)

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerKind {
    Embedded, // inside the control plane's `wh serve`: direct typed calls, same contracts
    Host,     // an enrolled machine running `wh` in worker mode, driving its local Rex
    Sandbox,  // [Yard 1] a provider's sandbox; its supervisor (deckhand) speaks this protocol
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkerIdentity {
    pub worker: WorkerId,
    pub kind: WorkerKind,
    pub label: String,                        // `mbp`, `yard/sb-d12`
    pub enrollment: EnrollmentGen,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,                  // `ed25519:<hex>`: Host, Embedded
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<ProviderId>,         // Sandbox
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<String>,              // Sandbox: the provider's stable sandbox id
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProviderIdentity {
    pub provider: ProviderId,
    pub kind: ProviderKind,
    pub label: String,                        // `yard`
    pub enrollment: EnrollmentGen,
    pub key: String,                          // `ed25519:<hex>`: signs sandbox credentials
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind { Yard }

/// [Yard 1] The scheduler's two kinds of capacity.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Capacity {
    /// An enrolled host: fixed slots, decided atomically by the worker.
    Fixed { slots: u32 },
    /// A provider pool: made or claimed on demand from a template; the provider may queue.
    Elastic {
        provider: ProviderId,
        pool: String,                         // `yard:rex-claude`
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max: Option<u32>,
        affinity: Affinity,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Affinity { Docket, Lineage, None }

/// What a worker says it can do, at Register and when it changes.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Capabilities {
    pub protocol: ProtocolRange,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub features: BTreeSet<String>,
    pub os: String,                           // `macos`, `linux`
    pub arch: String,                         // `aarch64`, `x86_64`
    pub runtimes: Vec<RuntimeCap>,
    pub agents: Vec<AgentCap>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub tools: BTreeSet<String>,              // `git`, `rust`, `node`, `xcode`
    pub workspace: WorkspaceCaps,
    pub limits: Limits,
    pub ephemeral: bool,                      // a pod: its disk may vanish with it
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtocolRange { pub major: u16, pub minor_min: u16, pub minor_max: u16 }

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RuntimeCap {
    pub kind: RuntimeKind,
    pub version: String,
    /// The runtime installation's own id: Rex's `server.status.host_id`, stable
    /// across restarts (B5). Unique among live workers: a duplicate is
    /// quarantined (one driver per Rex). A Rex with no `host_id` (no state
    /// directory) isn't offered as a worker runtime **[decided here]**.
    pub instance: String,
    /// The runtime's boot: Rex's `server.status.instance_id`. A change means a
    /// Rex restart or restore, and re-runs §8.6's reconciliation (B4, B5).
    pub boot: String,
    pub create_idempotency: CreateIdempotency,
    pub coverage: bool,                       // can report a complete inventory
    pub input: InputCaps,
}

/// Rex only in Fleet v2. The enum keeps the boundary; a new value needs a
/// protocol minor and a revision of this document.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeKind { Rex }

/// [Yard 9] Rex's `session.create`, `new_window`, `new_split`, `new_block` and
/// `new_layer` take an `idempotency_key` through its API (rex-rs), not the CLI. The key
/// holds for the same method and principal, a short time, and dies with the server.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CreateIdempotency { None, ServerLifetime }

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct InputCaps {
    pub readiness: bool,                      // can classify InputReadiness (§3.9)
    pub paste: bool,
    pub keys: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub answers: Vec<AgentApp>,               // whose permission prompts it can answer (approve.rs)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentCap {
    pub app: AgentApp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub hooks: bool,                          // `wh hooks` installed for it
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkspaceCaps {
    pub folder: bool,                         // registered folders (owner trust only)
    pub modes: BTreeSet<IsolationMode>,
    pub local_clone: bool,                    // has configured roots with clones of its own
    pub bundles: bool,                        // takes code in, and returns it, as git bundles
    /// (M3) Each `owner/name` whose clone is configured on this Mac (§18.11).
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub repos: BTreeSet<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Limits {
    pub slots: u32,
    pub disk_free_mb: u64,
    pub max_bundle_mb: u32,
}

/// What an owner allowed, at enrollment or later. Capabilities are what the
/// worker can do; the scheduler uses the intersection.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Grant {
    pub revision: u64,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub projects: BTreeSet<String>,           // repo patterns (`captjt/*`); empty: none but folders
    pub roles: BTreeSet<RoleKind>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub pools: BTreeSet<String>,
    pub max_slots: u32,                       // 0 or u32::MAX: unlimited (M3r1-S6)
    pub trust: TrustClass,
    /// (M3) Owner-set labels a run's `requires: ["label:<x>"]` matches (§19.3).
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub labels: BTreeSet<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrustClass {
    Owner,   // the owner's own machine: registered folders, local clones
    Sandbox, // no credentials, no registered folders, code only as bundles
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerState { Active, Draining, Revoked, Quarantined }
```

### 3.7 The binding (`binding.rs`)

```rust
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Binding {
    pub binding: BindingId,
    pub attempt: AttemptRef,
    pub generation: BindingGen,
    pub worker: WorkerId,
    pub runtime: RuntimeKind,
    pub instance: String,                     // RuntimeCap::instance
    pub session: String,                      // runtime session id
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<String>,
    pub block: String,                        // Rex's block id, as the record's `block` (`block:…`)
    pub label: String,                        // the pane's name (`D-12`, `D-12-2`)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_session: Option<String>,        // from the agent's hooks
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub correlation: Option<CorrelationId>,   // none for an attached or basic attempt (N7)
    pub state: BindingState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BindingState {
    Pending,  // created, wrapper registered or expected, not activated
    Live,     // activated; the worker owns its input
    Stale,    // coverage partial; kept, frozen timers (M0)
    Released, // pane closed, agent exited, or replaced by a newer generation
}
```

The record's `AgentRef` (`src/record/fold.rs:210`) is derived from a binding: `{app, host: runtime::host_id(block), block, rex_session: <session label>, pane: label, cwd}`. Bindings never replace `AgentRef` in the fold.

### 3.8 Workspaces and code (`workspace.rs`)

```rust
/// Identifies a workspace for exclusion: project, isolation class, lineage.
/// String form, unique in `exec_workspaces`:
///   folder:<worker>:<path>            shared, never exclusive
///   git:<repo>:isolated:<run>.<n>     one attempt
///   git:<repo>:blind:<run>.<n>        one attempt, its own paths
///   git:<repo>:writable:<lineage>     one writer at a time across attempts
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct WorkspaceKey(pub String);

/// [Yard 7] How code reaches a worker. Chosen by policy, never by the caller.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CodeSource {
    /// A host with `local_clone`: resolve `repo` against its configured roots,
    /// fetch with its own access, verify `head`. Owner trust only.
    LocalClone { repo: String },
    /// A verified bundle from the control plane's blob store. The only source
    /// for `TrustClass::Sandbox`. Fetched with GET /worker/v1/blobs/{digest}.
    Bundle { digest: Digest, bytes: u64, refs: BTreeMap<String, GitOid>, #[serde(default, skip_serializing_if = "Option::is_none")] base: Option<GitOid> },
}

/// [Yard 7] Commits a worker hands back. The control plane's publisher pushes them;
/// no worker holds provider (GitHub) credentials.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReturnBundle {
    pub digest: Digest,
    pub bytes: u64,
    pub base: GitOid,                         // what the bundle builds on
    pub refs: BTreeMap<String, GitOid>,       // `refs/heads/wh/D-40` → tip
}
```

### 3.9 Input readiness and delivery (`input.rs`)

**[Yard 8]** These are deckhand's proven rules (`yard/poc/deckhand/src/main.rs`, `Input` and `classify`), adopted as the contract. The serde form is deckhand's own (`tag = "input"`, snake case), so its 409 body already matches.

```rust
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "input", rename_all = "snake_case")]
pub enum InputReadiness {
    Ready,                                    // the prompt is empty and waiting
    Busy,                                     // in a turn
    Dialog { title: String, dismissable: bool }, // a permission prompt, picker or notice
    SignIn,                                   // wants a person to sign in
    Draft,                                    // someone typed and didn't send
    Unknown,                                  // starting, or an unrecognized screen
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Delivery {
    pub delivery: DeliveryId,                 // at most once per id, ever
    pub binding: BindingId,
    pub generation: BindingGen,               // refused unless it's the binding's current one
    pub kind: DeliveryKind,
    pub text: String,                         // exact text; never a key sequence
    /// How long the worker may wait for Ready (a turn ending, startup).
    pub wait_ms: u64,
    pub dismiss_safe_dialogs: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryKind { InitialPrompt, Message, Instruction }

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "disposition", rename_all = "snake_case")]
pub enum DeliveryDisposition {
    Delivered { started: bool },              // pasted and submitted; `started`: a turn began
    Refused { readiness: InputReadiness, screen: Vec<String> }, // nothing typed; last 12 lines
    Uncertain { why: String },                // may be in the pane (runtime::MaybeTyped): never retyped
    Stale,                                    // the binding or generation moved on
    Duplicate { first: Box<DeliveryDisposition> }, // the id was seen: its first disposition
}

/// §9.2's answer to a permission prompt, by binding (M2-D). The worker reads
/// the prompt again and presses its key only if it's the one the person
/// saw. Its disposition comes back as `Delivered` under `nonce`:
/// `Delivered` is confirmed, `Stale` and `Refused` press nothing.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Answer {
    pub nonce: DeliveryId,                    // the tap's: at most once per nonce, ever; a delivery ID
    pub binding: BindingId,
    pub generation: BindingGen,               // refused unless it's the binding's current one
    pub prompt: Digest,                       // the prompt the person saw: `approve::prompt_digest`
    pub choice: AnswerChoice,
    pub issued_at_ms: u64,                    // the control plane's clock
    pub ttl_ms: u32,                          // refused once this long has passed, by the worker's clock
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnswerChoice { Approve, Deny }
```

### 3.10 Receipts (`receipt.rs`)

A receipt is a worker's signed statement of how an attempt ended. It's a DSSE envelope like a record entry (`src/record/envelope.rs`), with its own payload type. `Envelope::sign` hard-codes the entry type and `verify` refuses any other (`envelope.rs:35–48`), so M1-B adds `Envelope::sign_as(payload_type, payload, key)` and `verify_as(payload_type, known)`, with `sign` and `verify` calling them with `PAYLOAD_TYPE`: record behavior unchanged. The control plane keeps the envelope's exact bytes as a blob and names it in the terminal record entry (§6).

```rust
pub const RECEIPT_PAYLOAD_TYPE: &str = "application/vnd.wheelhouse.receipt+json";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Receipt {
    pub v: u32,                               // 1
    pub class: ReceiptClass,                  // who saw the end (note: separate from the reason)
    pub control: ControlId,
    pub worker: WorkerId,
    pub enrollment: EnrollmentGen,
    pub boot: BootId,
    pub attempt: AttemptRef,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding: Option<(BindingId, BindingGen)>,
    pub outcome: Outcome,
    pub reason: ReasonCode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit: Option<i32>,
    pub events_through: u64,                  // the attempt stream's last seq it covers
    pub workspace: WorkspaceDisposition,      // what became of its workspace (§3.13)
    // `reason` above is the attempt's end reason (`pane_closed`, `canceled_by_owner`, …),
    // never the class.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outputs: Vec<Digest>,                 // artifacts, return bundles
    pub at: String,                           // the worker's clock: display only
}
```

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReceiptClass {
    Worker,          // a remote worker's own report of the end (A19)
    ObservedExit,    // the tracker saw it end; the embedded worker's key signs on request (A19t)
    ControlObserved, // a basic attempt's end, seen by the hub; signed by `exec-control` (N7)
}
```

An embedded attempt's receipt is always `observed_exit`: the worker reports no end of its own for a pane the tracker owns (B1). It's signed with the worker key in the worker's own state (§8.2), never a hub key. An attached attempt gets no receipt. A worker signature makes a receipt the worker's word. It never makes a check witnessed (WH-FLEET §8).

### 3.11 The worker journal record (`journal.rs`)

These are the rows of the worker's device-local database (§5.3), as types, so `wh worker status --json` and tests share them.

```rust
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JournalReservation {
    pub offer: OfferId,
    pub attempt: AttemptRef,
    pub slots: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<WorkspaceKey>,
    pub boot: BootId,                         // a reservation from another boot is void
    pub lease_until_mono_ms: u64,             // monotonic, this boot only
    pub state: ReservationState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReservationState { Held, Preparing, Launched, Released, Void }

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JournalLaunch {
    pub attempt: AttemptRef,
    pub binding: BindingId,
    pub generation: BindingGen,
    pub correlation: CorrelationId,
    pub spawn: u32,                           // 1, 2, …: a new spawn gets a new correlation
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,      // `wh-<binding>-<spawn>` when the runtime has one
    pub intent_at: String,                    // journaled before the runtime call
    pub create: CreateOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registered: Option<WrapperRegistration>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activation: Option<ActivationUse>,
    /// V6: the launch's fence (`wj_launches.void`, `void_reason`, `voided_at`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub void: Option<LaunchVoid>,
}

/// V6: why and when a launch was fenced (§5.3).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LaunchVoid {
    pub reason: ReasonCode,                   // `not_created`, `runtime_restarted`, `wrapper_gone`, `activation_expired`, `wrapper_timeout`
    pub at: String,
}

/// T03: three outcomes for every create path.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "create", rename_all = "snake_case")]
pub enum CreateOutcome {
    Pending,                                  // intent journaled, call not answered yet
    NotCreated { why: String },               // definite: nothing launched
    Created { session: String, #[serde(default, skip_serializing_if = "Option::is_none")] window: Option<String>, block: String },
    Unknown { why: String },                  // the call may have run
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WrapperRegistration {
    pub block: String,                        // the wrapper's REX_BLOCK, never HC_TERMINAL_ID
    pub pid: u32,
    pub at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ActivationUse {
    pub activation: ActivationId,
    pub consumed_at: String,                  // journaled before the task goes to the wrapper
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exec: Option<ExecReport>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "exec", rename_all = "snake_case")]
pub enum ExecReport { Admitting, Started, Failed { why: String }, Refused { why: String } } // N1: `started` only after A11 commits

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JournalDelivery {
    pub delivery: DeliveryId,
    pub binding: BindingId,
    pub generation: BindingGen,
    pub intent_at: String,                    // journaled before typing
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disposition: Option<DeliveryDisposition>, // none after a crash mid-type: Uncertain
}
```

### 3.12 Run tokens (`spec.rs`)

**[Yard 6]** WH-FLEET §4's managed-agent principal, and Yard's docket-scoped token. Issued from M2.

```rust
/// What a run token lets a managed agent's `wh` do. Never: approve or deny a
/// prompt, change Settings, pass a pen, start, cancel or publish.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RunScope {
    pub run: RunId,
    pub attempt: u32,
    pub docket: String,
    pub role: RoleKind,
    pub binding: BindingId,
    pub generation: BindingGen,               // a newer generation revokes it
    pub grants: BTreeSet<AgentGrant>,
    pub expires_at: String,                   // display; the control plane checks its own record
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentGrant { Brief, Recall, Remember, Note, Send, Reply, Wait, Attach, Images, Hook, Share, Checks }
```

The secret is `whrun1_` followed by 43 characters of unpadded base64url (32 bytes). The control plane keeps only its SHA-256 (`exec_tokens.hash`). It reaches the agent as a file, never in argv or the runtime's `--env` (Rex saves those with the terminal and its resume records; Yard plan §9).

**V15 (M2-C r1).** The worker mints the secret, never the control plane: the SHA-256 of its key's Ed25519 signature (deterministic, RFC 8032) over `wh-run-token/v1\n<control>\n<binding>\n<generation>` (`control::agent_api::mint`). So it can make it again at any time, keeps it nowhere, and never reads it back from the agent's file. `RunScope.expires_at` follows each renewal.

### 3.13 Wire messages and their envelope (`wire.rs`)

Semantics are in §10. Every message is JSON over HTTPS. One endpoint carries steady state (`exchange`), so a worker needs nothing but an HTTP client **[Yard 3, 4]**.

```rust
pub const PROTOCOL_MAJOR: u16 = 1;
pub const PROTOCOL_MINOR: u16 = 1;

/// Who sends a message to the control plane.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Principal {
    Worker { worker: WorkerId, enrollment: EnrollmentGen },
    Provider { provider: ProviderId, enrollment: EnrollmentGen },
}

/// On every message after Welcome, both ways (WH-FLEET §5 "Message contract").
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Header {
    pub v: u16,                               // PROTOCOL_MAJOR
    pub minor: u16,                           // negotiated
    pub control: ControlId,
    pub authority: AuthorityGen,
    pub principal: Principal,
    pub session: SessionId,                   // from Welcome
    pub connection: ConnectionGen,            // from Welcome
    pub boot: BootId,
}

// ---- POST /worker/v1/register ---------------------------------------------

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Register {
    pub v: u16,
    pub minor_min: u16,
    pub minor_max: u16,
    pub control: ControlId,                   // pinned at enrollment: refuse another
    pub principal: Principal,
    pub boot: BootId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<Capabilities>,   // workers; a provider sends `pools`
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pools: Vec<PoolOffer>,
    pub inventory: Inventory,                 // always a full snapshot here
    pub cursors: Cursors,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Cursors {
    pub commands_acked: u64,                  // highest contiguous cmd_seq journaled
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub written: Vec<StreamCursor>,           // per stream: the highest seq the worker has
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Stream {
    Attempt { attempt: AttemptRef },
    Principal,                                // worker- or provider-scoped events
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StreamCursor { pub stream: Stream, pub seq: u64 }

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Welcome {
    pub header: Header,                       // the new session and connection generation
    pub features: BTreeSet<String>,           // the negotiated intersection
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant: Option<Grant>,
    pub tuning: Tuning,
    pub acks: Vec<StreamCursor>,              // committed cursors, per stream it reported
    pub resume: Vec<ResumeVerdict>,           // one per attempt in its inventory
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,            // the control key over the `wh-welcome/v1` lines (§10.2)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Tuning {
    pub max_wait_ms: u32,                     // 10_000: also the heartbeat
    pub stale_after_ms: u32,                  // 30_000: three missed exchanges
    pub offer_ttl_ms: u32,                    // 30_000
    pub prepare_lease_ms: u32,                // 120_000, renewed by Preparing
    pub activation_ttl_ms: u32,               // 60_000
    pub max_events: u32,                      // 256 per exchange
    pub max_event_bytes: u32,                 // 65_536
    pub max_body_bytes: u32,                  // 1_048_576
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ResumeVerdict {
    pub attempt: AttemptRef,
    pub verdict: Verdict,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Continue,  // verified: keep driving it
    Inspect,   // an Inspect command follows; touch nothing meanwhile
    Stop,      // canceled or superseded while away: stop it and prove it
    Void,      // an offer or reservation this control plane no longer holds: release locally
}

// ---- POST /worker/v1/exchange ----------------------------------------------

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExchangeRequest {
    pub header: Header,
    pub ack_commands: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub events: Vec<WireEvent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inventory: Option<Inventory>,         // a delta (base set) or a snapshot
    pub wait_ms: u32,                         // ≤ tuning.max_wait_ms; 0 answers at once
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExchangeResponse {
    pub header: Header,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub acks: Vec<StreamCursor>,              // committed and contiguous
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commands: Vec<WireCommand>,           // every unacked cmd_seq, lane order, bounded
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub need: Vec<Need>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub snapshot_wanted: bool,                // inventory gap: send a full snapshot next
    /// (M3) The worker's grant, from the first reply after it changed until its next Register (§19.2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant: Option<Grant>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Lane { Control, Input, Run, Telemetry } // served in this order

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WireCommand {
    pub cmd_seq: u64,                         // per principal, from 1, never reused
    pub command: CommandId,
    pub lane: Lane,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<AttemptRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_revision: Option<Revision>,  // the attempt's, when it was issued
    pub body: Command,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WireEvent {
    pub stream: Stream,
    pub seq: u64,                             // per stream, from 1, no gaps
    pub event: EventId,
    pub lane: Lane,
    pub digest: Digest,                       // over `bytes`, exactly
    /// The EventBody's JSON exactly as the worker journaled it, as a string
    /// (as `wh export` carries an envelope). Never re-serialized.
    pub bytes: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Need { pub stream: Stream, pub from_seq: u64 }

// ---- Commands: control plane → worker or provider --------------------------

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", content = "body", rename_all = "snake_case")]
pub enum Command {
    Offer(Offer),
    Prepare(Prepare),
    Bind(Bind),
    Activate(Activate),
    Deliver(Delivery),                        // §3.9
    Answer(Answer),                           // §3.9 (M2-D)
    Inspect(Inspect),
    Cancel(Cancel),
    ReleaseOffer(ReleaseOffer),
    Drain(Drain),
    Undrain,
    Revoke(Revoke),
    // provider only (§10.9)
    ReserveCapacity(ReserveCapacity),
    Wake(Wake),
    ReleaseSandbox(ReleaseSandbox),
    // round 2 (B1)
    Settle(Settle),
    // M4, protocol minor 1 (§28.1)
    Refresh(Refresh),
    RunChecks(RunChecks),
    ReleaseLineage(ReleaseLineage),
    Finish(Finish),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Offer {
    pub offer: OfferId,
    pub attempt: AttemptRef,
    pub spec_digest: Digest,
    pub docket: String,
    pub role: RoleSpec,
    pub agent: AgentProfile,
    pub workspace: WorkspaceSpec,
    pub workspace_key: WorkspaceKey,
    pub resources: Resources,
    pub ttl_ms: u32,                          // from receipt, on the worker's monotonic clock
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Prepare {
    pub offer: OfferId,
    pub attempt: AttemptRef,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<CodeSource>,           // none for a Folder
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inputs: Vec<InputRef>,                // images and files to materialize
    pub lease_ms: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<Digest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lineage_generation: Option<u32>,      // M4 r1 (§28.1)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct InputRef {
    pub digest: Digest,
    pub bytes: u64,
    pub name: String,                         // a file name, never a path
    pub purpose: String,                      // `image`, `brief`, `file`
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Bind {
    pub attempt: AttemptRef,
    pub binding: BindingId,
    pub generation: BindingGen,
    pub spawn: u32,                           // 1, or 2 after a definite NotCreated (A8a)
    pub correlation: CorrelationId,           // new for each spawn
    pub session_label: String,                // `wheelhouse`, `wheelhouse-review`
    pub label: String,                        // the base name (`D-12`); the worker picks the free one (`D-12-2`) in its own Rex (N)
    pub place: Place,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Place {
    Tab,
    Beside { anchor: BindingId, dir: String }, // `right`, `left`, `up`, `down`
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Activate {
    pub attempt: AttemptRef,
    pub activation: ActivationId,
    pub binding: BindingId,
    pub generation: BindingGen,
    pub intent_revision: Revision,            // the run's revision it was checked at
    pub ttl_ms: u32,
    pub launch: Launch,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub results: Vec<ResultSpec>,             // M4 r1 (§28.1, `results.v1`)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub docket: Option<String>,               // M4 r1 (§28.1, `results.v1` / `checkpoints.v1`)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lineage_generation: Option<u32>,      // M4 r1 (§28.1, `lineages.v1`)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Launch {
    /// The agent's argv after the wrapper. From the control plane's policy:
    /// `start::program` and `start::prompt_args` for `wh start`, `wall::argv`
    /// or `agentcli::reviewer` for Build and Review. Never from a caller.
    pub argv: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,        // non-secret: WH_RUN, WH_BINDING, WH_SOCKET; never PATH: the worker adds its own (S6)
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unset: Vec<String>,                   // the other runtime's pane variables (start.rs:116)
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub then_deliver: Option<Delivery>,       // a prompt pasted once Ready (M2 onward; Review and Build from M4)
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub token: bool,                          // claim a run token (§10.7) before exec
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Inspect {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<AttemptRef>,          // none: the whole inventory
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Cancel {
    pub attempt: AttemptRef,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<BindingGen>,
    pub reason: ReasonCode,
    pub close_pane: bool,                     // interactive: false keeps your terminal
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReleaseOffer { pub offer: OfferId, pub attempt: AttemptRef }

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Drain { pub reason: String }

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Revoke { pub reason: String }      // stop new work, close the session, keep the journal

// ---- Events: worker or provider → control plane ----------------------------

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EventBody {
    // attempt stream
    Reserved { offer: OfferId, #[serde(default, skip_serializing_if = "Option::is_none")] workspace: Option<WorkspaceKey> },
    Declined { offer: OfferId, reason: ReasonCode, permanent: bool },
    Preparing { lease_ms: u32 },
    Prepared { cwd: String, #[serde(default, skip_serializing_if = "Option::is_none")] head: Option<GitOid>, #[serde(default, skip_serializing_if = "Option::is_none")] tree: Option<Digest> },
    PrepareFailed { reason: ReasonCode, permanent: bool, detail: String },
    Bound { binding: Binding },               // created, identity known (CreateOutcome::Created)
    NotCreated { binding: BindingId, why: String },
    CreateUncertain { binding: BindingId, why: String },
    Registered { binding: BindingId, block: String }, // the wrapper proved its pane
    Started { activation: ActivationId, binding: BindingId, generation: BindingGen },
    ActivationRefused { activation: ActivationId, reason: ReasonCode },
    ExecFailed { binding: BindingId, why: String },
    WrapperGone { binding: BindingId, reason: ReasonCode }, // B4, N5, V6: the launch fenced first (unconsumed), then closed with proof; `wrapper_timeout` past the register deadline (V4)
    NotAdmitted { activation: ActivationId, binding: BindingId, reason: ReasonCode }, // N1: consumed, but `/exec` refused it or it was never admitted; closed with proof; from Unknown too (V3)
    Rebound { binding: Binding },             // a newer generation (new agent session)
    Waiting { reason: ReasonCode, #[serde(default, skip_serializing_if = "Option::is_none")] prompt: Option<Digest> },
    Resumed,
    Suspended { wake: WakePolicy },
    Woken,
    Hook { event: String, #[serde(default, skip_serializing_if = "Option::is_none")] session: Option<String>, data: serde_json::Value }, // M2: the agent's hooks, from the local endpoint
    Delivered { delivery: DeliveryId, disposition: DeliveryDisposition },
    Finishing,
    Ended { receipt: String },                // the receipt's DSSE envelope, exact bytes
    Stopped { never_started: bool, process_gone: bool, workspace: WorkspaceDisposition },
    // principal stream
    Drained { #[serde(default, skip_serializing_if = "Vec::is_empty")] active: Vec<AttemptRef> },
    CommandRejected { command: CommandId, reason: ReasonCode, detail: String },
    // provider principal stream (§10.9)
    CapacityQueued { offer: OfferId, #[serde(default, skip_serializing_if = "Option::is_none")] position: Option<u32> },
    CapacityReserved { offer: OfferId, sandbox: String, worker: WorkerId, receipt_key: String }, // receipt_key: `ed25519:<hex>`, the sandbox's own (S5)
    CapacityDeclined { offer: OfferId, reason: ReasonCode },
    SandboxSuspended { sandbox: String },
    SandboxResumed { sandbox: String },
    SandboxGone { sandbox: String, volume_kept: bool },
    // M4, protocol minor 1 (§28.1)
    ResultReady { name: String, version: u32, marker: String, files: Vec<FileRef>, #[serde(default, skip_serializing_if = "Option::is_none")] bundle: Option<ReturnBundle> },
    CheckpointReady { checkpoint: Digest },
    Refreshed { head: GitOid },
    ChecksReported { lineage: String, generation: u32, head: GitOid, dirty: bool, reports: Vec<CheckReport>, #[serde(default, skip_serializing_if = "Option::is_none")] refused: Option<ReasonCode> },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceDisposition { Kept, Released, Retained } // Retained: failed work kept for inspection

// ---- Inventory --------------------------------------------------------------

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Inventory {
    pub revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<u64>,                    // none: a snapshot; else a delta on `base`
    pub runtimes: Vec<RuntimeInventory>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reservations: Vec<JournalReservation>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub launches: Vec<JournalLaunch>,
    pub capacity: CapacityNow,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RuntimeInventory {
    pub instance: String,
    pub boot: String,                         // Rex's instance_id when read (B5)
    pub coverage: Coverage,
    /// Managed panes and wrapper candidates only. Unmanaged panes stay the
    /// owner's local business: counted, never listed.
    pub panes: Vec<PaneSeen>,
    pub unmanaged: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "coverage", rename_all = "snake_case")]
pub enum Coverage { Complete, Partial { missing: Vec<String> }, Failed { why: String } }

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptSeen {
    pub record: String,
    pub updated_at: String,
    pub kind: String,
    #[serde(default)]
    pub words: Option<String>,
    pub digest: Digest,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PaneSeen {
    pub block: String,
    pub session: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding: Option<(BindingId, BindingGen)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub correlation: Option<CorrelationId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,                // program status: idle, working, blocked, …
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<InputReadiness>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<PromptSeen>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CapacityNow {
    pub slots_free: u32,
    pub slots_total: u32,
    pub unmanaged_agents: u32,                // observed load that isn't ours (WH-FLEET §7 step 5)
    pub disk_free_mb: u64,
    pub draining: bool,
}

// ---- Provider messages (§10.9) ----------------------------------------------

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PoolOffer {
    pub pool: String,                         // `yard:rex-claude`
    pub template: String,
    pub capabilities: Capabilities,           // what a sandbox from it can do
    pub affinity: Affinity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<u32>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReserveCapacity {
    pub offer: OfferId,
    pub attempt: AttemptRef,
    pub pool: String,
    pub affinity_key: String,                 // the docket, or the workspace lineage
    pub resources: Resources,
    pub ttl_ms: u32,                          // renewed while the provider reports CapacityQueued
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Wake { pub sandbox: String }

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReleaseSandbox {
    pub sandbox: String,
    pub keep_volume: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// B1: the control plane ended this attempt itself (the tracker's release of
/// an embedded attempt). Free its reservation and lock; send nothing more for it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Settle {
    pub attempt: AttemptRef,
    pub outcome: Outcome,
    pub reason: ReasonCode,
    /// (M3) What becomes of its workspace (§18.11, M3r1-S15); none: `released`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<WorkspaceDisposition>,
}
```

## 4. State machine

**The edge model (V7).** `transition.rs` holds §4.2's table as data, `pub const EDGES: &[Row]`, one `Row` per table row, in the table's order. An edge's key is `(phase, event, actor, guard)`: a row stands for every phase in its From column with every `(event, actor)` pair in its On column, under its one guard. Each edge has its own `Edge` id, its `#`. A12, A20 and A29 take two rows each, one per guard. A1, A30 and A32 create an attempt (`BEGINS`, `begin`), so they're not rows: 50 ids in all, 3 begins and 47 step edges, in 50 rows (V10 added A31s, A31ns and A31us; V11 split A20 and added A20u; V13 added A8s; V14d added A21u; M3 added A3w and A6r; M4 added A3b, §27.1, r1). The guard is a named, pure predicate over the attempt (`Attempt`) and the event (`Event`, which carries the few facts a guard reads); §4.5 lists every guard with its definition. A row's target is a phase, `Same` (a loop: the phase doesn't change), or `Prior` (the phase before Unknown, kept on the attempt as `exec_attempts.prior_phase`).

`step()` takes the rows whose From holds the attempt's phase and whose On holds the event's kind and the actor, and evaluates their guards in the table's order. Exactly one must pass. None passing is refused `no_edge`; two passing is refused `ambiguous_edge`. A refused worker event is stored with `exec_events.disposition = 'refused'` and that reason, and logged; it never changes state. A refused action of the control plane's own (a reconcile, a stall, an owner's command) changes nothing; a command's caller gets its error (§9). The generated test walks every `(phase, event, actor)` with every value of the facts the guards read: each row's keys succeed with its target exactly when its guard holds, everything else is refused `no_edge`, and no two rows' guards ever pass for one input, so `ambiguous_edge` is unreachable. `begin` has its own test.

Before `step()`, the caller checks what the guards don't: identities (the offer, binding, activation and generation the event names), a receipt's signature, TTLs, the docket's writability, `desired`, and the evidence an event needs. A failed check is refused with that check's own reason, never `no_edge`. The Guard column of §4.2 names the guard first; the rest of the cell is what the caller checks first.

`prior_phase` is the caller's to keep: an edge into Unknown from another phase stores the phase it left; an edge out of Unknown clears it.

```rust
// src/execution/transition.rs (V7). Uses `AttemptPhase`, `ReasonCode` and `Outcome` from §3.
pub const MAX_SPAWN: u32 = 2;                    // spawn 1, then one more after a definite NotCreated (A8a)
pub const MAX_REQUEUES: u32 = 3;                 // R4's automatic requeues
pub const REGISTER_DEADLINE_MS: u64 = 60_000;    // V4: the default of the worker's `execution.register_deadline`
pub const STARTING_STALL_MS: u64 = 10 * 60_000;  // V8: the default of `execution.starting_stall`
pub const UNKNOWN_STALL_MS: u64 = 30 * 60_000;   // V8: the default of `execution.unknown_stall`

/// Who advances an edge (§4.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Actor { Control, Tracker, Scheduler, Worker, Provider, Owner, Controller, Observer }

/// How an attempt is driven: stored in `exec_attempts.kind`, set by `begin()`,
/// never changed (M1-A r1). Which edges exist for it (N7), and who reports its end (B1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttemptKind {
    Remote,   // dispatched to an enrolled host or a sandbox: its worker's events drive it to the end
    Embedded, // dispatched to the control plane's own worker: the tracker owns its end
    Basic,    // `Placement::Basic` (A30): the hub drives a legacy Rex host; no offer, wrapper or activation
    Attached, // a pane that's already there: `wh join`, Review, Build (A32)
}

impl AttemptKind {
    /// An offer, a workspace, a wrapper and an activation (N7).
    pub fn dispatched(self) -> bool { matches!(self, AttemptKind::Remote | AttemptKind::Embedded) }
    /// M0's tracker ends it (B1).
    pub fn tracker_owned(self) -> bool { !matches!(self, AttemptKind::Remote) }
}

/// What `step()` knows about an attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Attempt {
    pub phase: AttemptPhase,
    pub prior: Option<AttemptPhase>,  // `exec_attempts.prior_phase`: the phase it left for Unknown
    pub kind: AttemptKind,
}

/// A pen move on the attempt's docket must wait: `AttemptPhase::blocks_pen`,
/// except that a basic attempt in Unknown never blocks it (N6).
/// `control::store::blocking_pen` asks this (§7.4).
pub fn blocks_pen(phase: AttemptPhase, kind: AttemptKind) -> bool {
    phase.blocks_pen() && !(kind == AttemptKind::Basic && phase == AttemptPhase::Unknown)
}

/// What a reconciliation found for one attempt (§4.5), for the Observer's edges.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Evidence { Doubt, Live, Unstarted, Gone }

/// What happened to an attempt: a worker's or provider's event (its
/// `EventBody` type, §3.13), or one of the control plane's own. It carries
/// only the facts a guard reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Event {
    // a worker's
    Reserved, Declined, Preparing, Prepared, PrepareFailed, Bound, Registered,
    NotCreated { spawn: u32 },                       // the spawn of the binding it names
    CreateUncertain, Started, ActivationRefused,
    WrapperGone,                                     // B4, N5, and V4's `wrapper_timeout`
    NotAdmitted, Waiting, Resumed, Suspended,
    Woken { waiting: bool },                         // whether the woken agent waits on a person, from the inventory (A17, A17w)
    Finishing, Ended,
    Stopped { never_started: bool, process_gone: bool },
    Rebound,
    // a provider's
    CapacityReserved, CapacityDeclined, SandboxSuspended,
    // the control plane's
    Activate, Cancel, Release, SessionStart, Void, NewBoot, Revoked,
    Reconcile(Evidence),
    Conflict, Resolve, Supersede, MarkLost,
    BasicCreated, BasicNotCreated, BasicUnknown,     // M0's three create outcomes for a basic attempt
    Adopted,                                         // V1: the tracker adopted a basic attempt's pane by its label
    Stalled,                                         // V8: a stall the reconciliation couldn't settle
    Withdraw,                                        // M3, A3w: the scheduler takes back an offer no Bind was issued for (§18.8)
    SourceFailed,                                    // M4, A3b: the control plane couldn't make the attempt's bundle before Prepare (§26.4)
}

/// An event's kind, without its facts: what a row matches on. Serialized in
/// snake case, as §4.2's On column names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum On {
    Reserved, Declined, Preparing, Prepared, PrepareFailed, Bound, Registered, NotCreated,
    CreateUncertain, Started, ActivationRefused, WrapperGone, NotAdmitted, Waiting, Resumed,
    Suspended, Woken, Finishing, Ended, Stopped, Rebound,
    CapacityReserved, CapacityDeclined, SandboxSuspended,
    Activate, Cancel, Release, SessionStart, Void, NewBoot, Revoked, Reconcile, Conflict,
    Resolve, Supersede, MarkLost, BasicCreated, BasicNotCreated, BasicUnknown, Adopted, Stalled,
    Withdraw, SourceFailed, // M3, M4 (§27.1)
}

/// The phases an attempt can leave for Unknown (A9, A22, A31u): the only
/// prior phases A23 returns to.
pub const UNKNOWN_FROM: [AttemptPhase; 6] = [
    AttemptPhase::Starting, AttemptPhase::Running, AttemptPhase::Waiting,
    AttemptPhase::Suspended, AttemptPhase::Finishing, AttemptPhase::Stopping,
];

/// Every guard, by name (§4.5).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Guard {
    Always, Dispatched, Remote, TrackerOwned, Basic, NotBasic, SpawnLtMax, SpawnEqMax, PriorStarting, // V11: NotBasic
    AgentRunning, AgentWaiting, StopProven, Doubt, Restorable, ProvedUnstarted, ProvedLost,
}

impl Guard {
    pub fn passes(self, a: &Attempt, e: &Event) -> bool {
        match self {
            Guard::Always => true,
            Guard::Dispatched => a.kind.dispatched(),
            Guard::Remote => a.kind == AttemptKind::Remote,
            Guard::TrackerOwned => a.kind.tracker_owned(),
            Guard::Basic => a.kind == AttemptKind::Basic,
            Guard::SpawnLtMax => a.kind.dispatched() && matches!(*e, Event::NotCreated { spawn } if (1..MAX_SPAWN).contains(&spawn)),
            Guard::SpawnEqMax => a.kind.dispatched() && matches!(*e, Event::NotCreated { spawn } if spawn == MAX_SPAWN),
            Guard::PriorStarting => a.kind.dispatched() && a.prior == Some(AttemptPhase::Starting),
            Guard::AgentRunning => matches!(*e, Event::Woken { waiting: false }),
            Guard::AgentWaiting => matches!(*e, Event::Woken { waiting: true }),
            Guard::StopProven => match *e {
                Event::Stopped { never_started, process_gone } => (never_started && a.kind.dispatched()) || (process_gone && a.kind == AttemptKind::Remote),
                _ => false,
            },
            Guard::Doubt => *e == Event::Reconcile(Evidence::Doubt),
            Guard::Restorable => *e == Event::Reconcile(Evidence::Live) && a.kind != AttemptKind::Basic && a.prior.is_some_and(|p| UNKNOWN_FROM.contains(&p)),
            Guard::ProvedUnstarted => *e == Event::Reconcile(Evidence::Unstarted),
            Guard::ProvedLost => *e == Event::Reconcile(Evidence::Gone),
        }
    }
}

/// One edge of §4.2, by its `#`. A13 was removed in round 3 (N10).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Edge {
    A1, A2, A3, A4, A5, A6, A7, A8a, A8, A8s, A9, A10, A11, A12, A14, A15, A16, A17, A17w, A18, A19,
    A19t, A20, A20u, A20a, A20b, A21, A21u, A22, A23, A23a, A24, A25, A26, A27, A28, A29, A30, A31, A31n,
    A31u, A31a, A31s, A31ns, A31us, A32, A33, // V10: A31s, A31ns, A31us; V11: A20u; V13: A8s; V14d: A21u
    A3w, A6r,                                 // M3 (§27.1)
    A3b,                                      // M4 (§27.1)
}

/// Where a row goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target { Phase(AttemptPhase), Same, Prior }

/// One row of §4.2: the keys it matches, its guard and its target.
#[derive(Clone, Copy, Debug)]
pub struct Row {
    pub edge: Edge,
    pub from: &'static [AttemptPhase],
    pub on: &'static [(On, Actor)],
    pub guard: Guard,
    pub to: Target,
}

/// A1, A30 and A32: how an attempt of each kind begins (none of them is a row).
#[derive(Clone, Copy, Debug)]
pub struct Begin {
    pub edge: Edge,
    pub actor: Actor,                  // the one actor that may make it
    pub kinds: &'static [AttemptKind],
    pub to: AttemptPhase,              // its first phase; "none" is never an AttemptPhase (N6)
}

pub const BEGINS: &[Begin] = &[
    Begin { edge: Edge::A1, actor: Actor::Scheduler, kinds: &[AttemptKind::Remote, AttemptKind::Embedded], to: AttemptPhase::Offered },
    Begin { edge: Edge::A30, actor: Actor::Control, kinds: &[AttemptKind::Basic], to: AttemptPhase::Starting },
    Begin { edge: Edge::A32, actor: Actor::Control, kinds: &[AttemptKind::Attached], to: AttemptPhase::Running },
];

pub fn begin(kind: AttemptKind) -> &'static Begin {
    BEGINS.iter().find(|b| b.kinds.contains(&kind)).expect("every kind has a begin edge")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Step { pub edge: Edge, pub to: AttemptPhase }

/// Why `step()` refused (V7). Its `ReasonCode` is what `exec_events.reason`
/// stores, one reason type for every refusal (M1-A r1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Refusal { NoEdge, AmbiguousEdge }

impl From<Refusal> for ReasonCode {
    fn from(r: Refusal) -> ReasonCode {
        match r {
            Refusal::NoEdge => ReasonCode::NoEdge,
            Refusal::AmbiguousEdge => ReasonCode::AmbiguousEdge,
        }
    }
}

/// A refused event: nothing changes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refused {
    pub reason: Refusal,
    pub phase: AttemptPhase,
    pub on: On,
    pub actor: Actor,
    pub edges: Vec<Edge>,  // no_edge: the rows whose key matched and whose guard failed; ambiguous_edge: the rows that passed
}
```

```rust
// `EDGES`: §4.2's rows, in its order. `event.on()` is the event's kind.
pub fn step(a: &Attempt, event: &Event, actor: Actor) -> Result<Step, Refused> {
    let on = event.on();
    let rows = EDGES.iter().filter(|r| r.from.contains(&a.phase) && r.on.contains(&(on, actor)));
    let (passed, failed): (Vec<&Row>, Vec<&Row>) = rows.partition(|r| r.guard.passes(a, event));
    let refuse = |reason, rows: &[&Row]| Refused { reason, phase: a.phase, on, actor, edges: rows.iter().map(|r| r.edge).collect() };
    match passed.as_slice() {
        [] => Err(refuse(Refusal::NoEdge, &failed)),
        [r] => {
            let to = match r.to {
                Target::Phase(p) => p,
                Target::Same => a.phase,
                Target::Prior => a.prior.ok_or_else(|| refuse(Refusal::NoEdge, &[*r]))?,
            };
            Ok(Step { edge: r.edge, to })
        }
        many => Err(refuse(Refusal::AmbiguousEdge, many)),
    }
}
```

`AttemptKind` is stored, not derived: `exec_attempts.kind`, set by `begin()` and never changed (M1-A r1). Basic and attached attempts can't be told apart by `activation` alone. The outcome of an edge to Ended is in its row (A19 takes the receipt's; A19t, A27 and A28 say how theirs is chosen); `step()` gives only the edge and the phase.

### 4.1 Actors

| Actor | Who | May advance |
| --- | --- | --- |
| `Control` | The control plane's accept and admit code, under the hub lock | Accept, requeue, ending a run with no attempt, attached and basic attempts (A30–A32, A31n, A31u; S3, N6), and moving a stalled attempt where a person sees it (A33, V8) |
| `Tracker` | M0's agent tracker on the control plane's hub (`agents::tick`, `hook`, `leave`, `join`), for embedded, basic and attached attempts only | Ending them (A19t, B1); adopting an Unknown basic attempt's pane by its label (A31a, V1) |
| `Scheduler` | `src/scheduler/` choosing, `control::dispatch` committing | New attempts (offers) |
| `Worker` | The attempt's worker, current enrollment, connection and boot | Its own attempt's progress, by events |
| `Provider` | The provider that owns the sandbox the attempt is bound to | Suspend and resume |
| `Owner` | An authenticated owner client | Cancel, retry, resolve quarantine, mark lost (A28, V8) |
| `Controller` | Review or Build, for runs it submitted | Cancel and supersede its own roles |
| `Observer` | Control's reconciliation, on inventory and Inspect replies | Unknown and back, Lost, NotStarted by proof |

### 4.2 Attempt transitions

"Control tx" is what commits in the hub store, in one transaction. "Journal" is what the worker commits in its own database first. "Record" is what goes on the docket in the same control transaction (§6). "If claimed" means the attempt's `claim` is on the record (A11, or A20a's `Started`).

| # | From → To | On (event, actor) | Guard | Persisted |
| --- | --- | --- | --- | --- |
| A1 | none → Offered (`begin`, host or pool) | dispatch (Scheduler) | Not a `step()` row: `transition::begin` (N6). Checked first: run `desired = run`, status `queued`, revision matches. No active attempt on the run. The run holds its role instance. `Signer::writable` passes: a docket whose pen left holds the run with reason `pen_away` instead (S8). A host: worker `active`, eligible, the allocation fits. A pool: provider `active`, the pool eligible. Authority generation current. | Control tx: `exec_attempts` row (`n = max + 1`; `worker_id` for a host, `provider_id` for a pool), `exec_allocations` provisional, `exec_outbox` Offer (host) or ReserveCapacity (pool), run `placing`, rev +1. Record: none (R5 writes `run retried`). |
| A2 | Offered → Reserved | `reserved` (Worker), `capacity_reserved` (Provider) | `dispatched`. Checked first: Worker: offer TTL not passed on its monotonic clock, same boot; slots free counting unmanaged load; workspace lock free. Provider: names a sandbox it owns. Control: offer ID and attempt match. | Journal first (host): reservation and lock. Control tx: phase, allocation claimed. Pool: the sandbox's `exec_workers` row is upserted under its derived ID (§10.3) and becomes the attempt's `worker_id`. |
| A3 | Offered, Reserved or Preparing → Ended (`not_started`) | `declined` (Worker: a decline, or its `Declined {offer_expired}` answer to `ReleaseOffer`), `capacity_declined` (Provider), `void`, `new_boot`, `revoked` (Observer: a `Void` verdict, a new boot, a revoked worker) | `dispatched`. Checked first: no Bind was issued, so nothing was created. Positive only: elapsed time alone never ends it, except for a revoked worker. | Journal: reservation `void` and lock released. Control tx: allocation released, run requeued (R4). |
| A4 | Reserved → Preparing | `preparing` (Worker) | `dispatched`. Checked first: reservation `held`. | Journal: lease. Control tx: phase. |
| A5 | Reserved or Preparing → Starting | `prepared` (Worker) | `dispatched`. Checked first: Git: prepared head equals the spec's. A Folder's Prepare is a path check: it answers `Prepared` with no `Preparing`. | Control tx: phase; outbox Bind (spawn 1). |
| A6 | Preparing → Ended (`not_started`) | `prepare_failed` (Worker) | `dispatched`. Checked first: nothing was created. | Journal: lock and reservation released together. Control tx: allocation released; requeue if `permanent = false` (R4). |
| A7 | Starting or Unknown → `Same` | `bound`, `registered` (Worker) | `dispatched`. Checked first: binding ID, spawn and generation match the Bind. A `Bound` after the attempt runs only fills in its binding's pane (no edge); after it ended or was quarantined, it's refused `no_edge`. | Control tx: `exec_bindings` row `pending`, or its identity filled in. |
| A8a | Starting → `Same` | `not_created` (Worker) | `spawn_lt_max`: the `NotCreated` names spawn 1 (V7). Checked first: definite non-creation (T03). | Control tx: outbox Bind with spawn 2 and a new correlation; spawn 1's launch is void **[decided here]**. |
| A8 | Starting → Ended (`not_started`) | `not_created` (Worker) | `spawn_eq_max`: the `NotCreated` names spawn 2 (V7). Checked first: as A8a. | Control tx: allocation released. Record: `run ended`; a docket made by this run also gets a note and `set dropped` (as `start.rs:146–154` does now). |
| A8s | Stopping → Ended (`canceled`) (V13) | `not_created` (Worker) | `dispatched` (V13). The cancel committed first, and Rex refused the create after it, whether or not the Cancel had reached the worker: whatever spawn it names, no new spawn follows. | Control tx: allocation released; binding `released` if any. Record: `run ended`. A fenced launch's `Stopped`, when it comes after, is a duplicate the control plane already refuses. |
| A9 | Starting → Unknown | `create_uncertain` (Worker) | `dispatched`. A crash that finds a journaled intent with no create reply under partial coverage reaches Unknown through A22 (reason `create_unknown`): A9's former Observer half, moved there so that no key matches two rows (V7). | Control tx: phase, reason `create_unknown`, `prior_phase` Starting. Record: `run uncertain`. |
| A10 | Starting → `Same` | `activate` (Control: it issues the Activate) | `dispatched`. Checked first, under the hub lock and in the tx: `desired = run`; the binding pending with a registered wrapper and no activation issued for it; docket open, unheld, writable (`Core::writable`, the pen trigger); attempt current, generation current, worker `active`. Withheld while the docket is held or closed, it's issued on the dispatcher's next pass once that lifts (review m1-d1 r2, R2-7); N1's "starts anyway with a note" is for an Activate already issued. | Control tx: `exec_activations` issued; outbox Activate. |
| A11 | Starting → Running | `started` (Worker) | `dispatched`. Checked first: Control: the activation was issued for this binding and isn't fenced. Worker: activation ID journaled, not consumed before, not expired, its launch not void (V6), the registered wrapper's pane matches the binding; consumes it durably, then releases the task. The embedded `/exec` handler's `started_embedded` takes this edge from Starting, or A23a from Unknown with prior Starting (V3). | Journal: consumption. Control tx (embedded: committed by the `/exec` handler, with `agents::adopt`, before the wrapper execs, B2): phase, binding `live`, run `running`. Record: `claim` with run fields; `set in_progress` if `todo`; the prompt's `note` (as `start.rs:160–165`). |
| A12 | Starting → Ended (`not_started`) | `activation_refused`, `wrapper_gone`, `not_admitted` (Worker) | `dispatched`. Checked first: the agent never ran (the journal has no `exec: started`), and the pane is closed with proof. `wrapper_gone`: an unconsumed activation's launch fenced first (V6), then its wrapper found gone (B4, N5), or the wrapper missed its register deadline (`wrapper_timeout`, V4). `not_admitted`: the activation was consumed but `/exec` refused it, the pen being gone, or it was never admitted and its wrapper is gone (N1). | Control tx: binding `released`, `prior_phase` cleared. For `activation_expired`: the run is requeued (R4), counted (§27.2); no record entry unless R6; a made docket is kept. Otherwise: record `run ended`, and as A8 for a docket made by this run. |
| A12 | Unknown, prior Starting → Ended (`not_started`) (V3) | `wrapper_gone`, `not_admitted` (Worker) | `prior_starting` (V3). Checked first: as the row above. | As the row above. |
| A13 | (removed in round 3, N10) | | An exec failure always comes after admission now (§8.3 step 5): it ends the attempt through A19t (`failed`, `exec_failed`) for an embedded attempt, and through A19 for a remote one. | |
| A14 | Running → Waiting | `waiting` (Worker) | `always`. Checked first: positive status `blocked` held for `review::panes::BLOCKED_HOLD`, or a hook's question. | Control tx: phase, reason. Record: the `observed blocked` entry `agents::status` already writes. |
| A15 | Waiting → Running | `resumed` (Worker) | `always`. Checked first: positive status after the answer. A typed reply alone isn't proof (WH-FLEET §6). | Control tx: phase. |
| A16 | Running or Waiting → Suspended | `suspended` (Worker), `sandbox_suspended` (Provider) | `always`. Checked first: volume kept. **[Yard 2]** | Control tx: phase; slot released, workspace lock kept. Record: `run suspended`. |
| A17 | Suspended → Running | `woken` (Worker) | `agent_running`: the woken binding's agent isn't waiting on a person, by the inventory's program status (V7). Checked first: inventory showing the binding live, same block and correlation. Reconciled on the sandbox worker's new boot (Yard's block IDs survive a restore). The provider's `SandboxResumed` alone only updates the observation. | Control tx: phase; slot charged again. Record: `run resumed`. |
| A17w | Suspended → Waiting | `woken` (Worker) | `agent_waiting`: the woken binding's agent waits on a person, by the inventory's program status (V7). Checked first: as A17: inventory showing the binding live, same block and correlation. | Control tx: phase; slot charged again. Record: `run resumed`. |
| A18 | Running, Waiting or Suspended → Finishing | `finishing` (Worker) | `remote` (B1). Checked first: the process ended. | Control tx: phase. |
| A19 | Running, Waiting, Finishing or Unknown → Ended (`exited`, `completed`, `failed`: the receipt's) | `ended` (Worker) | `remote` (B1). From Unknown too, on a verified receipt (N2). Checked first: the receipt verifies under the worker's key, names this attempt and generation, and `events_through` is contiguous. An `ExecFailed` comes with a receipt saying `failed`, `exec_failed` (N10). `completed` needs the role's required outputs (M4). | Control tx: binding `released`; allocations released by the receipt's `workspace`; `exec_receipts` `admitted`; run `ended` (R6). Record: `release`, then `run ended` (receipt as a blob), then today's status rule (`agents::release_as`: the last agent on an ordinary docket sets it done). |
| A19t | Running, Waiting, Suspended, Stopping or Unknown → Ended (`exited`; `canceled` when `desired = cancel`; `failed` on an exec failure; `completed` when every required result is admitted, §27.3) | `release` (Tracker) | `tracker_owned`: an embedded, basic or attached attempt (B1). Checked first: the tracker's `Grace` is over (the mirror showed the pane `Seen::Gone` for the whole grace, M0), or a hook, `wh leave`, `wh join` or `agents::settle` released the pane (§7.3), or a cancel with `keep_pane` (N3), or the wrapper's `{ok: false}` exec report (`failed`, `exec_failed`, N10). From Quarantined there's no row: it's refused `no_edge` and stored; the tracker logs it, and its `release` stays on the record (note). | One `Core::commit`, as the release: binding `released`; allocations released; `exec_receipts` `admitted` with an `observed_exit` receipt: the worker key signs it through `worker::ReceiptSigner` for an embedded attempt, the control plane's `exec-control` key for a basic one (`control_observed`, N7), and an attached one has none (note: an embedded attempt has no worker receipt); run `ended` (R6); outbox `Settle` for a dispatched attempt (attached and basic ones hold nothing at a worker). Record: `release`, then `run ended`, then `agents::release_as`'s status rule. |
| A20 | Offered, Reserved, Preparing, Starting, Running, Waiting, Suspended or Finishing → Stopping | `cancel` (Owner, Controller) | `always`. The cancel commits first (§4.4). A cancel of a run already at `desired = cancel` is a no-op (200) in every phase (V11); one with `close_pane` of a basic or attached attempt in Stopping whose binding is `live` with a block issues its close again (V11). Quarantined is resolved by A27 or A28. A tracker-owned attempt cancelled with `keep_pane` doesn't take this row: the cancel's commit runs `release_only` and A19t (`canceled`) at once, then queues `Settle`; the interrupt runs after the commit (N3). An attached or basic run with `close_pane` goes to Stopping and the control plane closes the pane after the commit; the tracker then ends it (A19t, N3). | Control tx: run `desired = cancel`, rev +1; no Activate issued after this; outbox Cancel on the control lane; `prior_phase` cleared. Record: `run cancel-requested`. |
| A20 | Unknown → Stopping (V11) | `cancel` (Owner, Controller) | `not_basic` (V11). Checked first: as the row above. | As the row above. |
| A20u | Unknown → `Same` (V11) | `cancel` (Owner, Controller) | `basic` (V11). A basic attempt whose create's outcome is unknown has no worker to stop and no pane known: it keeps its phase. If its pane turns up, A31a adopts it and the control plane closes it after the commit (V10), and the tracker ends it `canceled`; if it never does, A33 quarantines it after `unknown_stall`. | Control tx: run `desired = cancel`, rev +1; no outbox command (a basic attempt has no worker). Record: `run cancel-requested`. |
| A20a | Stopping → `Same` | `bound`, `registered`, `started`, `waiting`, `resumed`, `suspended`, `woken`, `finishing` (Worker) | `always`: progress that was already under way when the cancel committed. | Control tx: kept as evidence; binding facts recorded (a `Started` makes it `live`, so the stop can be proven). No Activate. Record: a `Started` writes the `claim` (an agent did start), so A21's `release` closes it. |
| A20b | Stopping → `Same` | `ended` (Worker) | `remote`. The cancel committed first (§4.4). | Control tx: `exec_receipts` `late`, its blob kept. Record: none. |
| A21 | Stopping → Ended (`canceled`) | `stopped` (Worker) | `stop_proven`: the `Stopped` says `never_started` for a dispatched attempt (embedded or remote; an `/exec` refused because the run was canceled meanwhile, N1), or `process_gone` for a remote one, with a workspace disposition (an embedded one that ran ends through A19t, B1). A deadline never proves an exit. | Control tx: binding `released`, allocations released, late receipts in `AttemptEnd.late`. Record: `release` if claimed, then `run ended`. |
| A21u | Unknown → Ended (`canceled`) | `stopped` (Worker) | `stop_proven` (V14d). Checked first: the run's `desired` is `cancel`. A Stopping attempt a revoke or a doubt (A22) moved to Unknown: the next enrollment's Welcome says `Stop`, and the worker proves the stop. | As A21. |
| A22 | Starting, Running, Waiting, Suspended, Finishing or Stopping → Unknown | `reconcile` (Observer) | `doubt`: the reconciliation found positive grounds for doubt: the worker reports uncertainty; a new boot's inventory can't confirm the binding (partial coverage); a journaled launch intent with no create reply under partial coverage (reason `create_unknown`: A9's former Observer case, V7); a stream gap that can't be filled; the worker is revoked with live work; `SandboxGone` without its volume. A sleeping laptop stays in phase with observation `unreachable` **[decided here]**. | Control tx: phase, reason; the phase it left kept in `exec_attempts.prior_phase`. Record: `run uncertain`. |
| A23 | Unknown → `Prior` | `reconcile` (Observer, Tracker) | `restorable`: the reconciliation found the binding live (complete coverage shows it with its correlation and generation; from a prior phase of Starting, a pending binding whose registered wrapper is alive by its process, name and pid, N5, not just its pane present, with no activation issued), the attempt isn't basic (V1: its way back is A31a), and its prior phase is one Unknown is entered from. | Control tx: `prior_phase` cleared. Record: `run reconciled`. |
| A23a | Unknown (prior Starting) → Running | `started` (Worker) | `prior_starting`: positive evidence (N2), a `Started` for the activation issued for this binding. The embedded `/exec` handler's `started_embedded` takes it as it takes A11 (V3). | As A11: binding `live`, run `running`, `prior_phase` cleared. Record: the `claim`, as A11. |
| A24 | Unknown → Ended (`not_started`) | `reconcile` (Observer) | `proved_unstarted`: the journal proves the activation unconsumed (or never issued), or a basic attempt never left Starting, and the pane is absent under complete coverage or closed by the worker. | Control tx. Record: `run ended`. |
| A25 | Unknown → Ended (`lost`) | `reconcile` (Observer) | `proved_lost`: the activation was consumed, complete coverage shows no pane and no process, and there's no receipt. Only a remote attempt is ever found so: an embedded attempt's end is the tracker's (A19t, B1; §8.6). | Control tx. Record: `release` if claimed, `run ended`. |
| A26 | Any phase but Ended and Quarantined → Quarantined | `conflict` (Observer) | `always`. Checked first: contradictory evidence: two panes with one correlation, a stream conflict, a duplicate runtime instance, a cloned worker key, a `Started` for an activation the control plane never issued. | Control tx; the worker stops new launches on that runtime; `prior_phase` cleared. Record: `run quarantined`. An attempt already Ended or Quarantined has no row (M1-A r1): the conflict is kept in `exec_events` (`conflict`; a second one on a Quarantined attempt is stored `refused`), its stream stops, and no second `run quarantined` is written. |
| A27 | Quarantined → Ended (`lost` or `canceled`: the owner's `as`) | `resolve` (Owner) | `always`. Checked first: stop or isolation proof: pane closed, or worker revoked and its runtime instance fenced. | Control tx with the owner's reason. Record: `release` if claimed, `run ended` with `by`. |
| A28 | Unknown or Quarantined → Ended (`superseded` on `supersede`; `lost` on `mark_lost`, V8) | `supersede`, `mark_lost` (Owner) | `always`. Checked first: not for a `writable` workspace until its lock is released with proof. `mark_lost` is the owner's word, with a reason: it makes no new attempt and infers nothing about success (I07). It changes only the attempt's outcome and the run's status: the attempt's slot and any mutable workspace lock stay charged (`exec_attempts.held`) until stop or absence proof arrives (A27's evidence, or the tracker or the worker showing the pane gone), so no second writer gets onto a workspace an old process might still use (I06, I07; the lead, reply #3). | Control tx, `prior_phase` cleared; for `supersede`, the new attempt is A1 in the same transaction; for `mark_lost`, `held = 1` and its allocations stay `claimed` (V8). Record: `release` if claimed, `run ended` with `by`, then, for `supersede`, R5's `run retried`. |
| A29 | Running or Waiting → `Same` | `rebound` (Worker: a remote `Rebound`) | `remote`. Checked first: only a resume of the binding's **own** session (B3). `clear`, a fork, or a resume of another session ends the attempt instead (A19t, `new_session`). | Control tx: binding generation +1; older run tokens revoked. Record: the `claim` `agents::hook` already writes. |
| A29 | Running or Waiting → `Same` | `session_start` (Tracker: `agents::hook`'s `SessionStart`) | `tracker_owned`. Checked first: as the row above. | As the row above. |
| A30 | none → Starting (`begin`, basic) | dispatch to a basic host (Control) | Not a `step()` row (N6). Checked first: `Placement::Basic`, not an enrolled runtime (S10); the docket checks of A1. No offer: there's no worker to reserve (S3). | Control tx: attempt with `activation: not_required`, naming the embedded worker (N7); run `starting`. |
| A31 | Starting → Running | `basic_created` (Control: M0's `Created`) | `basic`: a basic attempt's create returned its identity (S3). M0's other outcomes take A31n and A31u. | Control tx: binding `live`. Record: the `claim` `start.rs` writes, with run fields. |
| A31n | Starting → Ended (`not_started`) | `basic_not_created` (Control: M0's `NotCreated`) | `basic`: a basic attempt's create definitely made nothing (N6). | Control tx. Record: `run ended`; a docket made by this run also gets a note and `set dropped`, as A8. |
| A31u | Starting → Unknown | `basic_unknown` (Control: M0's `Unknown`) | `basic`: a basic attempt's create may have run (N6). It doesn't block the pen (`blocking_pen` skips basic attempts), as M0's ticket ends at `settle`. It's resolved by the tracker when its pane turns up (m0-integrate adopts an unknown start's pane by its label: A31a, V1), by proof of absence (A24), or by the owner (A28). | Control tx: phase, reason `create_unknown`, `prior_phase` Starting. Record: `run uncertain`. |
| A31a | Unknown → Running | `adopted` (Tracker) | `basic` (V1). Checked first: the tracker adopted the attempt's pane by its label (m0-integrate), with the agent shown. A23's return to the prior phase never applies to a basic attempt. When the run's `desired` is `cancel` (it went Unknown from Stopping, A31us, or was canceled there, A20u), the control plane closes the pane after the commit, and the tracker ends it `canceled` (V10). Then the pen isn't needed (V11e): the pane is adopted to close it even while the pen is away, its claim and its end waiting for the pen (V2). A pane is found by its name only when the name is unambiguous and its own (V13c): a name a live basic run's binding holds, pending or Unknown included, counts as taken when a new run is named, and two panes carrying the name find doubt and move nothing. | As A31: binding `live`, plus the claim; `prior_phase` cleared. Record: the `claim`, with run fields, as A31. |
| A31s | Stopping → `Same` | `basic_created` (Control) | `basic` (V10). Checked first: M0's `Created` for a basic attempt whose cancel committed while its create was in flight. | Control tx: binding `live`, as A20a's `Started` (an agent did start). Record: the `claim`, with run fields. After the commit: the control plane closes the pane, as `close_pane` does; the tracker then ends it (A19t, `canceled`). |
| A31ns | Stopping → Ended (`canceled`) | `basic_not_created` (Control) | `basic` (V10). Checked first: M0's `NotCreated`, after the cancel; or the cancel committed before the create was asked for (between A30 and the create), or a check before it refused (S10's recheck). | Control tx. Record: `run ended`; a docket made by this run also gets A31n's note and `set dropped`. |
| A31us | Stopping → Unknown (prior Stopping) | `basic_unknown` (Control) | `basic` (V10). Checked first: M0's `Unknown`, after the cancel. | Control tx: phase, reason `create_unknown`, `prior_phase` Stopping. No M0 `start: unknown` note. Record: `run uncertain`. The pane, if it turns up, is adopted by its label (A31a) and closed after that commit, as `desired = cancel`; the tracker then ends it `canceled`. V8's `unknown_stall` bounds it if it never turns up. |
| A32 | none → Running (`begin`, attached) | attach (Control) | Not a `step()` row (N6). Checked first: `wh join` from a Rex pane, or Review or Build recording the pane it opened (S2, S3). Not a Herdr terminal, and not a shared docket: those stay on the legacy path (N7, N9). No create, no activation. | In the same commit as the claim: run, attempt (`activation: not_required`, naming the embedded worker, N7), binding (`live`, no correlation). Record: the one `claim`, with run fields. |
| A33 | Starting, Unknown or Stopping → Quarantined | `stalled` (Control) | `always` (V8, V11). Checked first: the attempt made no admitted progress in Starting or Stopping for `starting_stall`, or stayed Unknown for `unknown_stall`, and the §8.6 pass for this one attempt didn't settle it (§4.6). | Control tx: phase, reason `stalled`, `prior_phase` cleared; its slot and workspace stay charged (I07). Record: `run quarantined` with reason `stalled`, and `was: "stopping"` from Stopping (V11). After the commit: the owner's attention item (§4.6). |
| A3w | Offered, Reserved, Preparing or Stopping → Ended (`not_started`; `canceled` from Stopping) (M3; Stopping: M3r1-S8; unacked Offer: V18) | `withdraw` (Scheduler) | `dispatched`. Checked first (§18.8): no `Bind` was ever issued for the attempt (no `exec_bindings` row, no `bind` in `exec_outbox`), so nothing was created; its worker's time since its last exchange (or since this control plane's boot, if none since) is at least `stale_after + withdraw_after` (the control plane's monotonic clock, M3r1-S9), or it's `draining`, `quarantined` or `revoked`, or (V18) the attempt is still `Offered`, its `offer` row in `exec_outbox` is still `pending`, and no new Register or Exchange request has arrived from the worker since that row was queued (or since this boot) for at least `execution.offer_unacked_after`; from Offered, Reserved or Preparing, the run's placement isn't a `pin` to it. | Control tx: allocations released; the attempt's pending `offer` and `prepare` rows in `exec_outbox` rewritten in place as its `ReleaseOffer {offer, attempt}`, still pending (M3r1-S9d, V16), or, with none pending, an outbox `ReleaseOffer` to its worker for when it's back. Not started: the run requeued (R4) with reason `withdrawn`, uncounted, keeping `queue_seq` and `queued_at` (§27.2). Canceled: R6 ends the run `canceled`; record `run ended`. |
| A6r | Reserved → Ended (`not_started`) (M3) | `prepare_failed` (Worker) | `dispatched`. Checked first: nothing was created. A `PrepareFailed` the worker sends before any `Preparing`, from checking the `Prepare` alone: a folder's missing path, M3's `no_source` or `unsupported_mode`, M4's `invalid_input` (§26.3). Anything that fails once preparing has begun (a bundle that won't fetch, a restore that doesn't match) is A6 from Preparing (r2 notes). It closes contracts round 4's gap: A6 left only Preparing. | As A6: journal lock and reservation released; allocations released; requeue by §27.2. |
| A3b | Offered or Reserved → Ended (`not_started`) (M4, M4r1 notes) | `source_failed` (Control) | `dispatched`. Checked first: the control plane couldn't make the attempt's bundle (`control::bundles::make` failed); no `Prepare` was sent. | Control tx: allocations released; outbox `ReleaseOffer`; run requeued (R4), counted, reason `bundle_failed`. Record: none. |

Creating an attempt isn't a step: `transition::begin(kind) -> &Begin` gives its edge, the one actor that may make it, and its first phase (Offered for a host or pool, Starting for a basic placement, Running for an attached one), and "none" is never an `AttemptPhase` (N6, M1-A r1). The generated `step()` test walks every row here, A17w, A19t, A23a, A31a, A31n, A31u, A33, A3w and A6r included, with their actors and guards (V7); `begin` has its own test (S3, N6).

Every key not in this table is refused `no_edge` (V7). In particular: nothing leaves `Ended`; `Offered` can't jump to `Running`; a `Started` for an activation the control plane didn't issue is a conflict (A26), never a start.

**Events that aren't transitions.** `step()` runs only on the events named in the On column. The rest are handled beside it, never refused for being edgeless:

| Event | Stream | Handled by |
| --- | --- | --- |
| `Hook` | attempt | Remote attempts only: `control::live::hook`, keyed by binding (B6, §10.7), writing the `claim`, `turn` and prompt `note` `agents::hook` would. An embedded pane's hooks reach `agents::hook` directly, as today, and never travel as events. A hook from a pane that isn't the binding's is refused. |
| `Delivered` | attempt | `exec_deliveries` state; the composer and Inbox see the disposition. |
| `Drained` | principal | `exec_workers.state`, `exec_audit`. |
| `CommandRejected` | principal | The command's row in `exec_outbox` becomes `void`; an attempt it named goes to Inspect. |
| `CapacityQueued` | provider | The offer's TTL renews; the run's `queue` says `provider_queued` (§10.9). |
| `SandboxResumed` | provider | The observation (A17 and A17w wait for the sandbox worker's own `Woken`). |
| `SandboxGone` | provider | A22 for the attempts bound to it when the volume is gone; with `volume_kept`, the observation only. |
| any event for an attempt that isn't its run's current one | attempt | Stored `late`; never advances anything (§10.5). |
| `ExecFailed` | attempt | Remote only: informational; the worker's `Ended` with a `failed` receipt ends the attempt (A19, N10). |
| `ResultReady` | attempt | `control::results::admit`: checks blobs and admits the result version into `exec_results` (§26.6, M4). |
| `CheckpointReady` | attempt | `control::checkpoints::take`: records `exec_checkpoints` pending and schedules verification (§26.5, M4). |
| `Refreshed` | attempt | Review's refresh handler: delivers the delta to the reviewer's binding (§26.8, M4). |
| `ChecksReported` | principal | `control::checks::take`: writes `observed` `check-report` entries and triggers the repeat (§26.7, M4). |

A transition event that the table refuses is stored with disposition `refused` and its reason (`no_edge`, `ambiguous_edge`, or the failed check's, V7), logged, and the stream's cursor moves past it: the worker never resends it forever, and nothing changes. Only a database error stops a batch. When an attempt is Unknown and new evidence for it arrives (an event, an inventory, a tracker observation), its reconciliation runs again (N2).

### 4.3 Run transitions and derived status

Run edges are a table too, with the same model as §4.2 (M1-A r1): `RUN_EDGES` holds R2–R6 as rows `{edge, from: &[RunStatus], on: &[(RunOn, Actor)], guard, to}`, R1 is `run_begin`, and `run_step()` refuses `no_edge` or `ambiguous_edge` as `step()` does. R4 and R6 are told apart by one fact the `attempt_ended` event carries, so exactly one passes.

| # | From → To | On (event, actor) | Guard | Persisted |
| --- | --- | --- | --- | --- |
| R1 | none → Queued | `run_begin` (Control: accept) | Not a `run_step()` row. Checked first: §5.4 step 1. | `exec_requests`, `exec_runs` rev 1, the `open` for a new docket, `run requested` |
| R2 | Queued → Ended (`canceled`) | `cancel` (Owner, Controller) | `always`. Checked first: no active attempt. | `desired = cancel`, outcome. Record: `run cancel-requested`, then `run ended`. |
| R3 | Queued → Placing | `dispatch` (Scheduler) | `desired_run`, with A1. | |
| R4 | Placing, Starting, Running, Waiting, Suspended, Finishing, Uncertain or Stopping → Queued | `attempt_ended` (Control) | `requeue`: the attempt ended `not_started` for a retryable reason, `desired = run`, and the requeue is uncounted (M3, §27.2) or fewer than `MAX_REQUEUES` (3) automatic requeues came before it **[decided here]**. A loser of a contention between two control planes for one workspace (`contended`, S9 note) is held instead, retried when the workspace frees, and never counted toward the 3. | Run `queued` with the reason. No record entry. |
| R5 | Ended (`failed`, `lost`, `not_started`, `superseded`) → Queued | `retry` (Owner) | `retryable_outcome`. Checked first: the last attempt is terminal, or A28 ends it in the same transaction; a `writable` workspace's lock is released. | Run `desired = run`, rev +1. Record: `run retried` with the new `n`. |
| R6 | Placing, Starting, Running, Waiting, Suspended, Finishing, Uncertain or Stopping → Ended (the attempt's outcome) | `attempt_ended` (Control) | `no_requeue`: anything R4 doesn't take. | Outcome copied from the attempt. |

| Run guard | Passes when |
| --- | --- |
| `always` | Always: nothing beyond the caller's checks. |
| `desired_run` | `desired = run`. |
| `requeue` | The `attempt_ended` says `not_started`, retryable, and uncounted or with fewer than `MAX_REQUEUES` requeues so far, and `desired = run`. |
| `no_requeue` | An `attempt_ended` that `requeue` doesn't take. |
| `retryable_outcome` | The run ended `failed`, `lost`, `not_started` or `superseded`. |

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum RunEdge { R1, R2, R3, R4, R5, R6 }

/// What `run_step()` knows about a run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Run { pub status: RunStatus, pub desired: Desired, pub outcome: Option<Outcome> }

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RunEvent {
    Cancel,                                                          // R2
    Dispatch,                                                        // R3, with A1
    AttemptEnded { outcome: Outcome, retryable: bool, requeues: u32, counted: bool }, // R4 or R6; a contended hold never counts (S9); `counted` (M3, §27.2)
    Retry,                                                           // R5
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunOn { Cancel, Dispatch, AttemptEnded, Retry }

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunGuard { Always, DesiredRun, Requeue, NoRequeue, RetryableOutcome }

impl RunGuard {
    pub fn passes(self, r: &Run, e: &RunEvent) -> bool {
        let requeue = matches!(*e, RunEvent::AttemptEnded { outcome: Outcome::NotStarted, retryable: true, requeues, counted }
                                if !counted || requeues < MAX_REQUEUES)
            && r.desired == Desired::Run;
        match self {
            RunGuard::Always => true,
            RunGuard::DesiredRun => r.desired == Desired::Run,
            RunGuard::Requeue => requeue,
            RunGuard::NoRequeue => matches!(e, RunEvent::AttemptEnded { .. }) && !requeue,
            RunGuard::RetryableOutcome => matches!(r.outcome, Some(Outcome::Failed | Outcome::Lost | Outcome::NotStarted | Outcome::Superseded)),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunTarget {
    Status(RunStatus),  // the outcome is cleared
    EndedAs(Outcome),   // R2
    EndedAsAttempt,     // R6: the attempt's outcome
}

#[derive(Clone, Copy, Debug)]
pub struct RunRow {
    pub edge: RunEdge,
    pub from: &'static [RunStatus],
    pub on: &'static [(RunOn, Actor)],
    pub guard: RunGuard,
    pub to: RunTarget,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RunStep { pub edge: RunEdge, pub to: RunStatus, pub outcome: Option<Outcome> }

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunRefused { pub reason: Refusal, pub status: RunStatus, pub on: RunOn, pub actor: Actor, pub edges: Vec<RunEdge> }

// `RUN_EDGES`: the table above, R2–R6. `run_begin(actor)` takes R1 for Control
// only. `run_step(&Run, &RunEvent, Actor) -> Result<RunStep, RunRefused>`
// matches and refuses as `step()` does.

/// The run status a live attempt's phase shows; none for Ended.
pub fn status_of(phase: AttemptPhase) -> Option<RunStatus> {
    use AttemptPhase as P;
    Some(match phase {
        P::Offered | P::Reserved | P::Preparing => RunStatus::Placing,
        P::Starting => RunStatus::Starting,
        P::Running => RunStatus::Running,
        P::Waiting => RunStatus::Waiting,
        P::Suspended => RunStatus::Suspended,
        P::Finishing => RunStatus::Finishing,
        P::Unknown | P::Quarantined => RunStatus::Uncertain,
        P::Stopping => RunStatus::Stopping,
        P::Ended => return None,
    })
}

/// A run's derived status, from `desired`, its current attempt's phase, and
/// whether R4 requeued it after that attempt ended.
pub fn run_status(desired: Desired, current: Option<AttemptPhase>, requeued: bool) -> RunStatus {
    match current {
        None if desired == Desired::Run => RunStatus::Queued,
        None => RunStatus::Ended,
        Some(AttemptPhase::Ended) if requeued => RunStatus::Queued,
        Some(p) => status_of(p).unwrap_or(RunStatus::Ended),
    }
}
```

`status` is derived and stored (`run_status`): no attempt and `desired = run` → `queued`; Offered, Reserved, Preparing → `placing`; Starting → `starting`; Running, Waiting, Suspended, Finishing → the same word; Unknown, Quarantined → `uncertain`; Stopping → `stopping`; terminal with no requeue → `ended`.

### 4.4 The cancel and result race

1. Whichever commits first in the control store wins: an admitted terminal receipt (A19) or a cancel (A20).
2. If the receipt committed first, the attempt is `ended`. A cancel then answers 409 `already_ended`. A completed attempt is never relabeled canceled.
3. If the cancel committed first, the only outcome the attempt can still get is `canceled`, and only with stop proof (A21). A success receipt that arrives later is stored (`exec_receipts.disposition = 'late'`, its blob kept, A20b) and listed in `AttemptEnd.late`. It never advances the attempt, never notifies, and never unblocks a checker.
4. After the cancel commits, the control plane issues no Activate for that attempt. An Activate already sent may still be consumed. The worker reports `Started`, the attempt stays `stopping` (A20a), and the worker stops it. Only a journal showing the activation unconsumed proves "never launched" (WH-FLEET §6 step 5).
5. A late event for an attempt that isn't the run's current one is classified `late` and never advances the newer attempt (WH-FLEET §6, the lost-ack example's fourth branch).

### 4.5 Guards (V7)

Each guard reads only the `Attempt` and the `Event` (`Guard::passes`, §4). Rows that share a key are told apart by guards that can't both pass: A8a and A8 by the spawn the `NotCreated` names, A17 and A17w by the `Woken`'s `waiting`, and A23, A24 and A25 by the one `Evidence` a reconciliation gives. A12 and A29 each take two rows whose keys don't overlap. From Unknown, A20 and A20u share their keys, told apart by `not_basic` and `basic` (V11).

| Guard | Passes when | Rows |
| --- | --- | --- |
| `always` | Always: nothing beyond the caller's checks of identity, generation and state. | A14, A15, A16, A20, A20a, A26, A27, A28, A33 |
| `dispatched` | The attempt was dispatched (embedded or remote): it has an offer, a workspace, a wrapper and an activation (N7). | A2–A7, A8s, A9, A10, A11, A12 (from Starting), A3w, A6r, A3b |
| `remote` | The attempt is on a remote worker, whose own events end it (B1). | A18, A19, A20b, A29 (`rebound`) |
| `tracker_owned` | The attempt is embedded, basic or attached: M0's tracker owns its end (B1). | A19t, A29 (`session_start`) |
| `basic` | The attempt is basic (A30): the hub drives a legacy Rex host itself. | A20u, A31, A31n, A31u, A31a, A31s, A31ns, A31us |
| `not_basic` | The attempt isn't basic: it's embedded, remote or attached (V11). | A20 (from Unknown) |
| `spawn_lt_max` | Dispatched, and the `NotCreated` names a spawn from 1 to `MAX_SPAWN - 1` (2 − 1): another spawn follows. | A8a |
| `spawn_eq_max` | Dispatched, and the `NotCreated` names spawn `MAX_SPAWN`: none is left. | A8 |
| `prior_starting` | Dispatched, and the attempt left Starting for Unknown (`prior_phase` is `starting`, V3). | A12 (from Unknown), A23a |
| `agent_running` | The woken binding's agent isn't waiting on a person (`Woken {waiting: false}`, from the inventory's program status). | A17 |
| `agent_waiting` | The woken binding's agent waits on a person (`Woken {waiting: true}`). | A17w |
| `stop_proven` | The `Stopped` proves the stop: `never_started` for a dispatched attempt, or `process_gone` for a remote one. | A21, A21u |
| `doubt` | The reconciliation found `doubt`. | A22 |
| `restorable` | The reconciliation found `live`, the attempt isn't basic (V1), and its prior phase is one Unknown is entered from (`UNKNOWN_FROM`). | A23 |
| `proved_unstarted` | The reconciliation found `unstarted`. | A24 |
| `proved_lost` | The reconciliation found `gone`. | A25 |

A reconciliation (§8.6 on the worker, §10.4 at `register`, an `Inspect` reply, the tracker's own pass, or V8's stall pass) gives one `Evidence` per attempt, from the worker's journal and its runtime's coverage:

| Evidence | Means |
| --- | --- |
| `doubt` | Positive grounds for doubt (A22's list): the worker reports uncertainty; a new boot's inventory can't confirm the binding (partial coverage); a stream gap that can't be filled; a revoked worker with live work; `SandboxGone` without its volume; a crash with a journaled launch intent, no create reply and partial coverage (A9's Observer half). |
| `live` | Complete coverage shows the binding live with its correlation and generation. From a prior phase of Starting: a pending binding whose registered wrapper is alive by its process (name and pid, N5), with no activation issued. |
| `unstarted` | The journal proves the activation unconsumed or never issued (a basic attempt: it never left Starting), and the pane is absent under complete coverage or closed by the worker. |
| `gone` | The activation was consumed, complete coverage shows no pane and no process, and there's no receipt. A reconciliation finds it only for a remote attempt: an embedded attempt's end is the tracker's (A19t, B1, §8.6), and a basic or attached one has no activation. |

### 4.6 The liveness safety net (V8)

It bounds every stuck state the rows above leave. Elapsed time alone never ends an attempt or proves success: it only moves the attempt where a person sees it.

1. **Stall.** `control::liveness::sweep` runs every 60 s on the control plane, beside the dispatcher. An attempt is stalled when it has stayed in **Starting** or **Stopping** (V11) with no admitted progress (no committed change to it) for `starting_stall`, or in **Unknown** for `unknown_stall`. Both are measured on the control plane's monotonic clock, from the later of the attempt's last committed change and this control plane's boot. They're control-plane settings: `execution.starting_stall` (default 10 min) and `execution.unknown_stall` (default 30 min).
2. **Reconcile.** A stalled attempt gets the §8.6 pass for that one attempt: in process on the embedded worker (`worker::reconcile_one`), an `Inspect {attempt}` command to a remote one. Whatever it proves moves the attempt by its own row.
3. **Quarantine.** Once the pass has run (the embedded worker's call returned, or the remote worker answered the `Inspect`) and the attempt is still in the same phase at the same revision, the pass couldn't settle it: A33 moves it to **Quarantined**, reason `stalled`. A remote worker that can't be reached hasn't run the pass: its attempts keep their phase with observation `unreachable` (D2), and the sweep asks again once it reconnects.
4. **What Quarantined means here:**
   - It keeps its slot and workspace charged (I07): `holds()` and `charges_slot()` stay true.
   - It doesn't block ordinary pen moves: `blocks_pen()` is false for Quarantined. A pen move writes a `note` on the record naming the quarantined attempt, as a forced give does for a start (§7.4).
   - The owner sees an attention item: in `wh attention`, and in the Inbox's "needs attention", from the same list (`evidence::attention`, `src/evidence.rs:108`): `{docket, kind: "quarantined", run, text: "D-12/r2.1 stalled starting: inspect it, retry it, or mark it lost"}`. Its actions:
     - **Inspect:** the run with the stall's evidence (`wh run show`).
     - **Retry:** a new attempt (`wh run retry --supersede`: A28 `superseded`, then R5).
     - **Mark lost:** `wh run mark-lost` (A28 on `mark_lost`: `lost`, no new attempt). It changes only the attempt's outcome and the run's status. The attempt's slot and any mutable workspace lock stay charged (`exec_attempts.held`) until stop or absence proof arrives: A27's evidence, or the tracker or the worker showing the pane gone. A person marking an attempt lost never lets a second writer onto a workspace an old process might still use (I06, I07). A28's own guard still refuses it on a `writable` workspace whose lock isn't released with proof.
   - A27 (`wh run resolve`) stays for an owner who has stop or isolation proof.
5. **Stopping (V11).** Every attempt has a way to end:
   - **A cancel is a standing order (V13a, replacing V11's "Stopping only").** While a run's `desired` is `cancel`, its live attempt's pane is closed again until the attempt ends, in every live phase and for every kind. For a basic or attached attempt, the control plane's sweep (at boot, then each pass) closes the pane of any attempt that isn't Ended and whose binding has a block, Running included (A31a after the cancel); it stops when the tracker ends the attempt. For an embedded one, the worker's recovery closes again, each pass, the pane of a fenced launch that ran whose cancel asked to close it (`wj_fences.close_pane`), as it re-drives a fenced launch that never ran; the tracker then ends the attempt through A19t. A second cancel (`close_pane`, or `keep_pane` after a first that closed) issues the close again in any live phase (for an embedded one, a Cancel to its worker); the state doesn't change, and the answer is the no-op 200. A restart, or a Rex close that failed, never leaves a canceled agent running. Nor does a mark-lost: a canceled basic run marked lost (A28, by its owner or by a share, V13d) before its pane was seen keeps its name taken while A28 keeps the attempt charged, and its pane, turning up by that name on its host (its own, V13c), closes, with nothing on the record; the mark-lost looks once over the panes shown already, too, and the sweep closes such a pane again each pass until it's gone (V13, the cancel family's table). That's decided per attempt: A28 notes the attempt in `exec_canceled_lost` when its run was at `desired = cancel`, so a retry since (a new attempt, `desired = run`) doesn't withdraw it. As the pane closes, the attempt's binding gains its block, and the tracker lets go of the attempt's slot once the mirror shows that pane gone for the grace, whether or not a docket follows it (V8's absence proof) **(R5-1, M1-F)**.
   - **The worker's names (V13c).** A fenced launch with no pane known is found by the name its Bind gave it (`wj_launches.label`) only when that name is its own: an open launch's name, fenced and blockless ones included, counts as taken when the worker names a new pane, a name a create in flight is using isn't looked up, and two panes carrying it find doubt and move nothing.
   - At boot (V11c), a basic attempt the last boot left in **Starting** (its create lived only in that boot's memory, and may have run) goes Unknown through A31u, with A31u's note, so the label adoption finds its pane: the name it was opened under is on its pending binding, written before Rex is asked. One left in **Stopping** with no live binding goes Unknown through A31us. Both are then V11a's and V10's paths, bounded by A33. One with no binding at all, released or not, was never handed to Rex: the name goes on the record first, and a create whose name can't be written isn't asked for. It ends not created (A31n), or canceled after a cancel (A31ns), with no owner needed (V13, the cancel family's table).
   - A Stopping attempt stalled for `starting_stall` gets the pass (for a basic or attached one, that close), then A33. Its `run quarantined` says `was: "stopping"`, and its attention item reads `D-12/r2.1 stalled while stopping: close its pane and resolve it, or mark it lost`, with Inspect, Resolve (A27, with stop proof) and Mark lost (A28) as its actions: a retry would start a canceled run again.
6. **Releasing what Mark lost kept.** When that proof arrives for a `held` attempt, the control plane releases its allocations and its workspace lock and clears `held`, in one transaction. That's not an edge: the attempt is already Ended, and nothing goes on the record.

## 5. Storage

### 5.1 Where things live

| Store | File | Opened by | Holds |
| --- | --- | --- | --- |
| Hub store | `<WH_STATE>/wheelhouse.db` (`paths::db`) | `Store::open` | The record, as today, plus the control plane's `exec_*` tables (§5.2). |
| Worker journal | `<WH_STATE>/worker/journal.db`, mode 0600, WAL | `worker::Journal::open` | One worker's reservations, launches, activations, deliveries and event outbox (§5.3). **Its own file even for the embedded worker** (WH-FLEET §3). A worker-only install has no hub store. |
| Worker key | `<WH_STATE>/worker/worker.seed`, mode 0600 | `worker::Journal::open` | The worker's Ed25519 seed. Never in the hub's `keys/` (`paths::keys`), never on the fleet log. |
| Control key | the hub keyring, name `exec-control` | `Keyring::get_or_create` | Signs Welcome and enrollment replies. Its fingerprint is pinned by workers. |

Meta keys in the hub store's `meta`: `exec.control_id` (made once, 32 hex), `exec.authority` (`1`), `exec.embedded_worker` (the embedded worker's ID), `exec.cmd_seq.<principal>` is not kept (it's `MAX(cmd_seq)` per principal).

### 5.2 Control-plane tables (hub store)

`crate::control::store::SCHEMA`, run by `store::migrate` (`src/store.rs:614`) right after `crate::fleet::store::SCHEMA`, inside `BEGIN; … COMMIT;` as `ENTRIES_PLACE` is, so a crash never leaves half of it. Every statement is `IF NOT EXISTS`. Older builds ignore these tables. A rollback to `3cea05b` keeps working; going forward again reconciles whatever ran meanwhile as unmanaged panes.

```sql
BEGIN;
CREATE TABLE IF NOT EXISTS exec_workers (  -- every worker: embedded, enrolled hosts, sandboxes, basic hosts
  worker_id TEXT PRIMARY KEY,
  kind TEXT NOT NULL,                      -- embedded | host | sandbox (a basic placement names the embedded worker, N7)
  label TEXT NOT NULL,
  key TEXT,                                -- ed25519:<hex>: embedded, host
  provider_id TEXT,                        -- sandbox
  sandbox TEXT,                            -- sandbox: the provider's stable id
  enrollment INTEGER NOT NULL,
  state TEXT NOT NULL,                     -- active | draining | revoked | quarantined
  grant_json TEXT NOT NULL,
  capabilities TEXT,                       -- last Capabilities, JSON
  boot_id TEXT,
  connection INTEGER NOT NULL DEFAULT 0,
  session_id TEXT,
  inventory_rev INTEGER NOT NULL DEFAULT 0,
  commands_acked INTEGER NOT NULL DEFAULT 0,
  last_seen_at TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS exec_workers_label ON exec_workers(label) WHERE state <> 'revoked';
-- A cloned or reinstalled key is never two workers (T07).
CREATE UNIQUE INDEX IF NOT EXISTS exec_workers_key ON exec_workers(key) WHERE key IS NOT NULL AND state <> 'revoked';
-- A replaced pod is the same sandbox worker, never new capacity (D4).
CREATE UNIQUE INDEX IF NOT EXISTS exec_workers_sandbox ON exec_workers(provider_id, sandbox) WHERE sandbox IS NOT NULL;

CREATE TABLE IF NOT EXISTS exec_runtimes (  -- one driver per runtime installation (I06)
  runtime TEXT NOT NULL CHECK (runtime = 'rex'),  -- Rex only (§1)
  instance TEXT NOT NULL,                  -- RuntimeCap::instance: Rex's server.status.host_id (B5)
  worker_id TEXT NOT NULL REFERENCES exec_workers(worker_id),
  seen_at TEXT NOT NULL,
  PRIMARY KEY (runtime, instance)
);

CREATE TABLE IF NOT EXISTS exec_providers (
  provider_id TEXT PRIMARY KEY,
  kind TEXT NOT NULL,                      -- yard
  label TEXT NOT NULL UNIQUE,
  key TEXT NOT NULL UNIQUE,
  enrollment INTEGER NOT NULL,
  state TEXT NOT NULL,
  grant_json TEXT NOT NULL,
  pools TEXT,                              -- last PoolOffer list, JSON
  session_id TEXT,
  connection INTEGER NOT NULL DEFAULT 0,
  commands_acked INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS exec_invites (  -- one-use enrollment codes
  invite_id TEXT PRIMARY KEY,
  code_hash TEXT NOT NULL UNIQUE,          -- sha256 of the secret; the secret is never kept
  kind TEXT NOT NULL,                      -- host | provider
  label TEXT NOT NULL,
  grant_json TEXT NOT NULL,
  expires_at TEXT NOT NULL,
  used_at TEXT,
  used_by TEXT,                            -- the worker or provider id it made
  created_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS exec_runs (
  run_id TEXT PRIMARY KEY,
  docket TEXT NOT NULL,
  ordinal INTEGER NOT NULL,                -- the n in D-12/rn
  role_kind TEXT NOT NULL,
  role_instance TEXT,                      -- NULL for agent
  spec TEXT NOT NULL,                      -- normalized RunSpec, canonical bytes
  spec_digest TEXT NOT NULL,
  policy TEXT NOT NULL,                    -- effective policy, JSON (§7.2)
  principal TEXT NOT NULL,                 -- the Submitter: owner | controller:review | controller:build
  origin TEXT NOT NULL,                    -- api | start | join | review | build
  made_docket INTEGER NOT NULL DEFAULT 0,  -- 1: the accept opened the docket
  desired TEXT NOT NULL,                   -- run | cancel
  status TEXT NOT NULL,                    -- RunStatus
  revision INTEGER NOT NULL,
  current_n INTEGER,
  queue_code TEXT,
  queue_text TEXT,
  queue_since TEXT,
  requeues INTEGER NOT NULL DEFAULT 0,
  outcome TEXT,
  parent_run TEXT,
  holds_role INTEGER NOT NULL DEFAULT 1,   -- 0 once ended or superseded: it gives up its role instance
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS exec_runs_ordinal ON exec_runs(docket, ordinal);
-- One live run per role instance: two builders on one Build can't both be live.
-- A superseded run gives up the role (holds_role = 0) in the same transaction
-- that inserts its successor, though it's still stopping.
CREATE UNIQUE INDEX IF NOT EXISTS exec_runs_role ON exec_runs(role_instance) WHERE role_instance IS NOT NULL AND holds_role = 1;
CREATE INDEX IF NOT EXISTS exec_runs_docket ON exec_runs(docket, status);
CREATE INDEX IF NOT EXISTS exec_runs_status ON exec_runs(status);
-- The run event reads what changed since its high-water mark by this (M1-E r2).
CREATE INDEX IF NOT EXISTS exec_runs_updated ON exec_runs(updated_at);

CREATE TABLE IF NOT EXISTS exec_requests (  -- request-ID idempotency
  principal TEXT NOT NULL,
  request_id TEXT NOT NULL,
  spec_digest TEXT NOT NULL,
  run_id TEXT NOT NULL REFERENCES exec_runs(run_id),
  response TEXT NOT NULL,                  -- the original 202 body, exact bytes
  created_at TEXT NOT NULL,
  PRIMARY KEY (principal, request_id)
);

CREATE TABLE IF NOT EXISTS exec_owner_commands (  -- command-ID idempotency for run and worker commands
  principal TEXT NOT NULL,
  command_id TEXT NOT NULL,
  subject TEXT NOT NULL,                   -- run:<id> | worker:<id>
  digest TEXT NOT NULL,                    -- of the command body
  response TEXT NOT NULL,
  created_at TEXT NOT NULL,
  PRIMARY KEY (principal, command_id)
);

CREATE TABLE IF NOT EXISTS exec_attempts (
  run_id TEXT NOT NULL REFERENCES exec_runs(run_id),
  n INTEGER NOT NULL,
  worker_id TEXT REFERENCES exec_workers(worker_id),       -- NULL while a pool's offer is with its provider
  provider_id TEXT REFERENCES exec_providers(provider_id), -- a pool's
  enrollment INTEGER,
  boot_id TEXT,                            -- the boot that reserved it
  phase TEXT NOT NULL,                     -- AttemptPhase
  prior_phase TEXT,                        -- set exactly while unknown: the phase it left, A23's target (V7)
  reason TEXT,
  revision INTEGER NOT NULL,
  activation TEXT NOT NULL CHECK (activation IN ('required', 'not_required')),  -- N7
  kind TEXT NOT NULL CHECK (kind IN ('remote', 'embedded', 'basic', 'attached')),  -- AttemptKind: set by begin(), never changed (M1-A r1)
  held INTEGER NOT NULL DEFAULT 0,         -- V8: 1 while an attempt ended by mark_lost, or superseded from Unknown (M3, r2-call1), keeps its slot and workspace lock, until stop or absence proof
  offer_id TEXT UNIQUE,                    -- dispatched attempts only
  workspace_key TEXT,                      -- dispatched attempts only
  placement TEXT,                          -- PlacementNote, JSON
  obs_quality TEXT NOT NULL DEFAULT 'unknown',
  obs_reason TEXT,
  obs_at TEXT,
  outcome TEXT,
  end_reason TEXT,
  exit INTEGER,
  receipt TEXT,                            -- digest of the admitted receipt's blob
  ended_at TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  PRIMARY KEY (run_id, n),
  CHECK (worker_id IS NOT NULL OR (provider_id IS NOT NULL AND phase IN ('offered', 'ended'))),
  CHECK ((activation = 'required') = (offer_id IS NOT NULL AND workspace_key IS NOT NULL)),  -- N7
  CHECK ((activation = 'required') = (kind IN ('remote', 'embedded'))),  -- M1-A r1
  CHECK (held = 0 OR (phase = 'ended' AND (outcome IS 'lost' OR outcome IS 'superseded')))  -- V8; M3 widened it (r2-call1)
);
-- One active attempt per run; with exec_runs_role, one per role instance.
CREATE UNIQUE INDEX IF NOT EXISTS exec_attempts_active ON exec_attempts(run_id) WHERE phase <> 'ended';
-- One writer per mutable workspace. Folders are shared on purpose. A held
-- (marked lost, V8) attempt keeps its lock until stop or absence proof.
CREATE UNIQUE INDEX IF NOT EXISTS exec_attempts_writer ON exec_attempts(workspace_key) WHERE (phase <> 'ended' OR held = 1) AND workspace_key NOT LIKE 'folder:%';
CREATE INDEX IF NOT EXISTS exec_attempts_worker ON exec_attempts(worker_id, phase);

-- R5-1 (M1-F): each attempt mark_lost ended (A28) while its run was at
-- desired = cancel. The cancel stands for its pane (V13a), whatever the run
-- does next (a retry): it's closed when it turns up by its name.
CREATE TABLE IF NOT EXISTS exec_canceled_lost (
  run_id TEXT NOT NULL,
  n INTEGER NOT NULL,
  at TEXT NOT NULL,
  PRIMARY KEY (run_id, n),
  FOREIGN KEY (run_id, n) REFERENCES exec_attempts(run_id, n)
);

CREATE TABLE IF NOT EXISTS exec_bindings (
  binding_id TEXT PRIMARY KEY,
  run_id TEXT NOT NULL,
  n INTEGER NOT NULL,
  generation INTEGER NOT NULL,
  worker_id TEXT NOT NULL,
  runtime TEXT NOT NULL CHECK (runtime = 'rex'),
  instance TEXT NOT NULL,
  session TEXT,
  window TEXT,
  block TEXT,
  label TEXT NOT NULL,
  agent_session TEXT,
  activation TEXT NOT NULL CHECK (activation IN ('required', 'not_required')),  -- the attempt's (N7)
  correlation TEXT UNIQUE,                 -- dispatched attempts only
  state TEXT NOT NULL,                     -- pending | live | stale | released
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  FOREIGN KEY (run_id, n) REFERENCES exec_attempts(run_id, n),
  CHECK ((activation = 'required') = (correlation IS NOT NULL))  -- N7
);
-- At most one active binding per attempt, and one per pane.
CREATE UNIQUE INDEX IF NOT EXISTS exec_bindings_attempt ON exec_bindings(run_id, n) WHERE state <> 'released';
CREATE UNIQUE INDEX IF NOT EXISTS exec_bindings_pane ON exec_bindings(instance, block) WHERE block IS NOT NULL AND state <> 'released';

CREATE TABLE IF NOT EXISTS exec_activations (
  activation_id TEXT PRIMARY KEY,
  binding_id TEXT NOT NULL UNIQUE REFERENCES exec_bindings(binding_id), -- one activation per binding, ever
  run_id TEXT NOT NULL,
  n INTEGER NOT NULL,
  intent_revision INTEGER NOT NULL,
  state TEXT NOT NULL,                     -- issued | consumed | refused | fenced
  issued_at TEXT NOT NULL,
  settled_at TEXT
);

CREATE TABLE IF NOT EXISTS exec_allocations (
  run_id TEXT NOT NULL,
  n INTEGER NOT NULL,
  class TEXT NOT NULL,                     -- slot:<worker> (M1); permit:<account> (M3)
  amount INTEGER NOT NULL,
  state TEXT NOT NULL,                     -- provisional | claimed | released
  updated_at TEXT NOT NULL,
  PRIMARY KEY (run_id, n, class)
);

CREATE TABLE IF NOT EXISTS exec_outbox (   -- commands to a principal, kept until acked
  principal TEXT NOT NULL,                 -- worker:<id> | provider:<id>
  cmd_seq INTEGER NOT NULL,
  command_id TEXT NOT NULL UNIQUE,
  lane TEXT NOT NULL,
  run_id TEXT,
  n INTEGER,
  body TEXT NOT NULL,                      -- the WireCommand, JSON
  state TEXT NOT NULL,                     -- pending | acked | void
  created_at TEXT NOT NULL,
  PRIMARY KEY (principal, cmd_seq)
);
CREATE INDEX IF NOT EXISTS exec_outbox_pending ON exec_outbox(principal, state, cmd_seq);

CREATE TABLE IF NOT EXISTS exec_events (   -- every event taken or refused: dedupe and evidence
  principal TEXT NOT NULL,
  stream TEXT NOT NULL,                    -- attempt:<run>.<n> | principal
  seq INTEGER NOT NULL,
  event_id TEXT NOT NULL,
  digest TEXT NOT NULL,
  bytes TEXT NOT NULL,                     -- exact; M3 compaction may keep only digest
  disposition TEXT NOT NULL,               -- admitted | late | refused | conflict
  reason TEXT,                             -- V7: a ReasonCode. Refused: no_edge or ambiguous_edge (step()'s), or the failed check's; conflict: stream_conflict
  entry TEXT,                              -- the record entry it produced
  received_at TEXT NOT NULL,
  PRIMARY KEY (principal, stream, seq)
);
CREATE UNIQUE INDEX IF NOT EXISTS exec_events_id ON exec_events(principal, event_id);

CREATE TABLE IF NOT EXISTS exec_cursors (
  principal TEXT NOT NULL,
  stream TEXT NOT NULL,
  committed INTEGER NOT NULL,              -- highest contiguous seq admitted
  PRIMARY KEY (principal, stream)
);

CREATE TABLE IF NOT EXISTS exec_receipts (
  run_id TEXT NOT NULL,
  n INTEGER NOT NULL,
  digest TEXT NOT NULL,                    -- its blob in `blobs`
  worker_id TEXT NOT NULL,
  outcome TEXT NOT NULL,
  disposition TEXT NOT NULL,               -- admitted | late
  entry TEXT,
  at TEXT NOT NULL,
  PRIMARY KEY (run_id, n, digest)
);
-- One terminal outcome slot per attempt.
CREATE UNIQUE INDEX IF NOT EXISTS exec_receipts_one ON exec_receipts(run_id, n) WHERE disposition = 'admitted';

CREATE TABLE IF NOT EXISTS exec_deliveries (
  delivery_id TEXT PRIMARY KEY,
  binding_id TEXT NOT NULL,
  generation INTEGER NOT NULL,
  kind TEXT NOT NULL,
  text_digest TEXT NOT NULL,
  state TEXT NOT NULL,                     -- queued | sent | delivered | refused | uncertain | stale
  disposition TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS exec_tokens (   -- M2: run-scoped wh credentials
  token_id TEXT PRIMARY KEY,
  hash TEXT NOT NULL UNIQUE,               -- sha256 of the secret
  run_id TEXT NOT NULL,
  n INTEGER NOT NULL,
  binding_id TEXT NOT NULL,
  generation INTEGER NOT NULL,
  scope TEXT NOT NULL,                     -- RunScope, JSON
  expires_at TEXT NOT NULL,
  claimed_at TEXT,
  revoked_at TEXT
);

CREATE TABLE IF NOT EXISTS exec_audit (    -- owner actions on workers, providers and invites
  at TEXT NOT NULL,
  principal TEXT NOT NULL,
  action TEXT NOT NULL,                    -- invite | enroll | drain | undrain | revoke | resolve
  subject TEXT NOT NULL,
  reason TEXT
);

-- V2: record entries a committed edge names that this hub can't sign now,
-- because the docket's pen is away. Drained in `seq` order once the docket
-- is writable here again (§5.4 #6). Never dropped.
CREATE TABLE IF NOT EXISTS exec_record_outbox (
  seq INTEGER PRIMARY KEY,                 -- the order they're drained in
  docket TEXT NOT NULL,
  kind TEXT NOT NULL,                      -- release | observed | set | note
  body TEXT,                               -- a note's text
  data TEXT NOT NULL,                      -- the entry's data, JSON, as it would have been signed
  blobs TEXT,                              -- JSON list of blob digests it names (a receipt), already in `blobs`
  run_id TEXT NOT NULL,
  n INTEGER,                               -- the attempt; NULL for a run's own entry (R2)
  queued_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS exec_record_outbox_docket ON exec_record_outbox(docket, seq);
COMMIT;
```

### 5.3 The worker journal (`worker/journal.db`)

```sql
CREATE TABLE IF NOT EXISTS wj_meta (k TEXT PRIMARY KEY, v TEXT NOT NULL);
  -- boot_id; per control plane (S9): control.<id>.key (pinned fingerprint), .worker_id, .enrollment, .endpoint
-- Every table below names its control plane (`control`): a worker linked to two
-- (the laptop in M2, S9) arbitrates slots and workspace locks across both.
CREATE TABLE IF NOT EXISTS wj_commands (   -- every command applied: re-delivery returns this
  control TEXT NOT NULL,
  command_id TEXT NOT NULL,
  cmd_seq INTEGER NOT NULL,
  type TEXT NOT NULL,
  disposition TEXT NOT NULL,               -- accepted | rejected | expired (S4: journaled is accepted)
  at TEXT NOT NULL,
  PRIMARY KEY (control, command_id),
  UNIQUE (control, cmd_seq)
);
CREATE TABLE IF NOT EXISTS wj_fences (     -- S4: a Cancel for an attempt not seen yet declines its later Offer
  control TEXT NOT NULL,
  run_id TEXT NOT NULL,
  n INTEGER NOT NULL,
  at TEXT NOT NULL,
  PRIMARY KEY (control, run_id, n)
);
CREATE TABLE IF NOT EXISTS wj_reservations (
  offer_id TEXT PRIMARY KEY,
  control TEXT NOT NULL,
  run_id TEXT NOT NULL,
  n INTEGER NOT NULL,
  slots INTEGER NOT NULL,
  workspace_key TEXT,
  boot_id TEXT NOT NULL,
  lease_until_mono_ms INTEGER NOT NULL,    -- this boot's monotonic clock
  state TEXT NOT NULL,                     -- held | preparing | launched | released | void
  UNIQUE (control, run_id, n)
);
-- One live writer per mutable workspace, enforced locally too.
CREATE UNIQUE INDEX IF NOT EXISTS wj_lock ON wj_reservations(workspace_key)
  WHERE workspace_key IS NOT NULL AND workspace_key NOT LIKE 'folder:%' AND state IN ('held', 'preparing', 'launched');
CREATE TABLE IF NOT EXISTS wj_launches (
  control TEXT NOT NULL,
  binding_id TEXT NOT NULL,
  spawn INTEGER NOT NULL,
  run_id TEXT NOT NULL,
  n INTEGER NOT NULL,
  generation INTEGER NOT NULL,
  correlation TEXT NOT NULL UNIQUE,
  idempotency_key TEXT,
  intent_at TEXT NOT NULL,                 -- committed before the runtime call
  create_state TEXT NOT NULL,              -- pending | not_created | created | unknown
  session TEXT,
  window TEXT,
  block TEXT,
  why TEXT,
  registered_block TEXT,
  registered_pid INTEGER,
  registered_at TEXT,
  void INTEGER NOT NULL DEFAULT 0,         -- V6: the fence. Set once, never cleared; a void launch's wrapper gets nothing
  void_reason TEXT,                        -- V6: a ReasonCode: not_created | runtime_restarted (a replacement spawn), wrapper_gone, activation_expired, wrapper_timeout
  voided_at TEXT,
  PRIMARY KEY (binding_id, spawn)
);
CREATE UNIQUE INDEX IF NOT EXISTS wj_launches_pane ON wj_launches(block) WHERE block IS NOT NULL AND void = 0;
CREATE TABLE IF NOT EXISTS wj_activations (
  control TEXT NOT NULL,                   -- S9 note
  activation_id TEXT PRIMARY KEY,
  binding_id TEXT NOT NULL UNIQUE,
  boot_id TEXT NOT NULL,
  deadline_mono_ms INTEGER NOT NULL,
  received_at TEXT NOT NULL,
  consumed_at TEXT,                        -- committed before the wrapper gets anything
  exec TEXT,                               -- admitting | started | failed | refused (N1: started only after A11 commits; refused also covers an exec that failed before admission, exec_why `exec_failed: …`)
  exec_why TEXT,
  activate TEXT                            -- the Activate's exact bytes, so a restarted worker hands the same registered wrapper the same Launch (§8.3; M1-C)
);
CREATE TABLE IF NOT EXISTS wj_deliveries (
  control TEXT NOT NULL,                   -- S9 note
  delivery_id TEXT NOT NULL,               -- a delivery's, or an answer's nonce (M2-D)
  binding_id TEXT NOT NULL,
  generation INTEGER NOT NULL,
  intent_at TEXT NOT NULL,                 -- committed before typing
  disposition TEXT,                        -- JSON; NULL after a crash mid-type means uncertain
  PRIMARY KEY (control, delivery_id)       -- another control plane's IDs are its own (M2-D r1)
);
CREATE TABLE IF NOT EXISTS wj_events (     -- the durable outbox
  control TEXT NOT NULL,
  stream TEXT NOT NULL,
  seq INTEGER NOT NULL,
  event_id TEXT NOT NULL UNIQUE,
  lane TEXT NOT NULL,
  digest TEXT NOT NULL,
  bytes TEXT NOT NULL,
  acked INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (control, stream, seq)
);
CREATE TABLE IF NOT EXISTS wj_cursors (
  control TEXT NOT NULL,
  stream TEXT NOT NULL,
  next_seq INTEGER NOT NULL,
  acked INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (control, stream)
);
```

**The fence's home is `wj_launches.void` (V6).** A replacement spawn (A8a, or §8.5 rule 6), `WrapperGone` (B4, N5) and a missed register deadline (V4) each set `void`, `void_reason` and `voided_at` in one journal transaction that first checks that the launch's activation isn't consumed (`wj_activations.consumed_at` is NULL). A consumed one is never voided: it takes the `NotAdmitted` rows of §8.6 instead. Consuming (§8.3 step 4) checks `void` in its own journal transaction and refuses a void launch, so a fence and a consume can't both win.

A worker can't journal (disk full, I/O error): it stops taking offers (`Declined { reason: disk_low, permanent: false }`), keeps answering Inspect and Cancel from memory, and shows the fault in `wh worker status` (WH-FLEET §5).

### 5.4 Transaction boundaries

All control-plane writes happen under the hub lock (`Shared::lock`, `src/hub.rs:125`) in one SQLite transaction, with no runtime, network or git call inside. The worker's writes happen under its own journal lock. The two locks are never held together: the embedded worker lets go of its journal before calling into the control plane, and control code never calls the worker while holding the hub lock (it queues a command and returns).

| # | Boundary | Code | In the one transaction | After commit |
| --- | --- | --- | --- | --- |
| 1 | **Accept** | `control::accept::submit(shared, principal, req)` | 1. Look up `exec_requests (principal, request_id)`: same digest → return the stored response (replay); other digest → `request_conflict`. 2. Recheck, reading inside the tx: the docket exists, `is_open()`, no `hold`, `Core::writable` (no `pen_away`), the role instance free (or `supersede` names its live run, which goes to Stopping and gives up the role here). A shared docket never reaches accept: it stays on the legacy path, and the API refuses it (§6.4, N9). 3. New docket: `Tx::next_docket`, then the signed `open`. 4. Insert `exec_runs` (rev 1, `queued`, the next ordinal) and `exec_requests` with the response bytes. 5. Append `run requested`. | Parsed-state cache, `docket` event, wake the dispatcher. |
| 2 | **Dispatch** | `control::dispatch::place(core, run)` | Revision and authority recheck; `scheduler::choose` (pure, in memory); insert `exec_attempts` (A1), `exec_allocations` provisional, `exec_outbox` Offer; run `placing`. | Wake the worker's link (embedded: a channel; remote: answer its waiting exchange). |
| 3a | **Worker reserve** | `worker::journal::reserve(offer)` | Journal tx: check the TTL on the monotonic clock and this boot; insert `wj_reservations` (the `wj_lock` index is the workspace lock); append `Reserved` to `wj_events`. A storage error is a decline. | Send on the next exchange. |
| 3b | **Worker activate** | `worker::activate::consume(correlation)`, then the `/exec` handler | Journal tx: `wj_activations.consumed_at` for an activation received this boot, unexpired, binding matching the registered wrapper, its launch not void (V6). Then, separately, the wrapper's exec report: `exec: admitting` on the embedded worker (N1), or `exec: started` with `Started` in `wj_events` on a remote link. | The Launch goes to the wrapper only after the first commit. Embedded (B2, N1): the handler journals `exec: admitting`, lets go of the journal, commits A11 under the hub lock (`control::admit::started_embedded`: A11 from Starting, or A23a from Unknown with prior Starting, V3; idempotent: a 200 if the attempt is already Running for this binding), runs `agents::adopt` after the commit succeeds under the same lock (it's memory only), journals `exec: started`, and only then answers the wrapper, which only then execs. |
| 4 | **Admit** | `control::admit::batch(core, principal, events)` | Per event in stream order: verify principal, session, generation, sequence; `exec_events` row; the transition (`execution::transition::step`, for transition events) or its handler (§4.2's other events) against the attempt's revision; a refused one is stored `refused` and the cursor moves on; only a database error stops the batch; attempt, run, binding, allocation rows; receipt blob and `exec_receipts`; the record entries the edge names (§6); follow-up commands into `exec_outbox`. | Memory fold (`memory::after_append`, a no-op for these kinds), `docket` events, `control::live` updates for remote bindings (B6), wake the dispatcher. An embedded attempt's end isn't admitted here: the tracker's release commits it (A19t, B1). |
| 5 | **Acknowledge** | `control::admit` then `exchange` reply | The reply reads `exec_cursors.committed` after the commit. A repeated `(stream, seq)` with the same digest returns its stored disposition; another digest stops that stream (`conflict`, A26). | Worker journal tx: `wj_events.acked`, then trim. |
| 6 | **Drain (V2)** | `control::record_outbox::drain(core, docket)`, where `agents::settle` runs on a pen's return (`fleet/follow.rs:796`), just before it; and at boot for each docket with queued rows that's writable here | One `Core::commit` per docket: each `exec_record_outbox` row in `seq` order is signed as the hub (`Who::Hub`), its `data` gaining `queued_at`, appended, and deleted. A refusal (the pen moved again) stops the drain and leaves the rest queued. | Memory fold, `docket` events. Then `agents::settle`, which finds the drained `release` entries on the record and doesn't repeat them. |

### 5.5 Making `Store::append_folded` transaction-aware

`append_folded` (`src/store.rs:1031–1077`) opens, commits and updates the parsed cache itself, and `Core::append_entry` (`src/hub.rs:436–508`) signs, then calls it. Accept and Admit need several entries and `exec_*` rows in one commit. The refactor:

```rust
// src/store.rs
pub struct Tx<'a> {
    tx: rusqlite::Transaction<'a>,
    own: &'a str,
    states: Vec<String>, // folded states to put in `parsed` after commit
}

impl Store {
    /// One write transaction (BEGIN IMMEDIATE). On Ok it commits, then the
    /// parsed cache takes each state written. On Err or a panic: nothing.
    pub fn write<R>(&mut self, f: impl FnOnce(&mut Tx<'_>) -> Result<R>) -> Result<R>;

    /// Unchanged signature and behavior: `self.write(|tx| tx.append_folded(...))`.
    pub fn append_folded(&mut self, docket: &str, envelope: &str, kind: &str, at: &str, keyid: &str,
                         fold: impl FnOnce(&Stored, Option<DocketState>) -> Option<DocketState>) -> Result<Stored>;
}

impl Tx<'_> {
    pub fn conn(&self) -> &rusqlite::Connection;
    /// Today's append_folded body: last_of, may_write, journal_take, the INSERT
    /// (the entries_pen trigger still applies), files_put, the fold.
    pub fn append_folded(&mut self, docket: &str, envelope: &str, kind: &str, at: &str, keyid: &str,
                         fold: impl FnOnce(&Stored, Option<DocketState>) -> Option<DocketState>) -> Result<Stored>;
    /// Today's next_docket body (src/store.rs:951), in this transaction.
    pub fn next_docket(&mut self, fleet: &crate::fleet::Identity) -> Result<(String, i64)>;
    pub fn put_blob(&mut self, digest: &str, bytes: &[u8], at: &str) -> Result<()>;
    pub fn put_key(&mut self, keyid: &str, name: &str, at: &str) -> Result<()>;
    pub fn state(&self, docket: &str) -> Result<Option<DocketState>>;
}

// src/hub.rs
/// What `append_entry` checks and signs, without storing (S1). It carries
/// everything append_entry reads besides the store: a split borrow of Core.
pub struct Signer<'a> {
    keys: &'a mut Keyring,
    fleet: &'a crate::fleet::Identity,
    fleet_held: &'a Option<String>,         // checked by Tx::next_docket too
    owner: &'a str,
    team: Option<&'a crate::team::member::Team>, // aliases (shared-as) and shares
    link: &'a crate::fleet::link::Link,     // peer_home, and the roster for pen_ok and reclaims
    refused: Vec<Refusal>,                  // count_write calls, made after the transaction
}
pub struct Staged {
    pub docket: String, pub kind: String, pub at: String, pub keyid: String,
    pub envelope: String, pub entry: Entry,
    pub stored: Option<Stored>,             // set by Tx::append_staged (S1)
}

impl Core {
    /// Several entries and other writes in one commit. First, outside any
    /// transaction, it makes sure each signer in `as_` has its key, in the
    /// order `append_entry` does today (`keys.get_or_create`, `store.put_key`,
    /// then `fleet::link::new_key`, so the fleet log names a key before
    /// anything it signs is stored). Then `f` gets the store's transaction and
    /// a signer (a split borrow of `Core { store, keys, team, link, .. }`).
    pub fn commit<R>(&mut self, as_: &[Who], f: impl FnOnce(&mut Tx<'_>, &mut Signer<'_>) -> Result<R>) -> Result<(R, Vec<Staged>)>;
}

impl Signer<'_> {
    /// `append_entry`'s checks, then the signature. Reads the docket's state
    /// through `tx`: a shared docket (its entries go through the workspace
    /// outbox) and a docket whose pen is away are refused here, before
    /// anything is stored. A pen-away refusal (`Unwritable::PenAway`) isn't an
    /// error for an edge that must commit: it queues the entry in
    /// `exec_record_outbox` instead (V2, §6.2). A docket `tx.next_docket` just made is this hub's
    /// own and passes. Never makes a key: one `commit` didn't prepare is an error.
    pub fn sign(&mut self, tx: &Tx<'_>, docket: &str, kind: &str, who: &Who, body: Option<String>, data: Value, blobs: Vec<String>) -> Result<Staged>;
    /// Accept's and A1's recheck (S1, S8): this hub writes `docket` now (its own,
    /// or its pen is here; not a shared docket's alias elsewhere).
    pub fn writable(&self, tx: &Tx<'_>, docket: &str) -> std::result::Result<(), Unwritable>;
}

impl Tx<'_> {
    /// Store a staged entry and fold it (`DocketState::apply`, as append_entry does).
    pub fn append_staged(&mut self, s: &Staged) -> Result<Stored>;
}
```

`Core::append_entry` becomes `commit(&[who], |tx, s| tx.append_staged(&s.sign(tx, ..)?))` plus the same after-commit steps (`crate::memory::after_append`, the `docket` event). `count_write` runs after the transaction, from `Signer::refused`, whether it committed or not (S1). `fleet::link::new_key` stays before the store write, as now (`src/hub.rs:492–500`). Its behavior and every existing test stay the same. The pen check stays twice, as now: `pen_away` before signing, and `may_write` plus the `entries_pen` trigger inside the transaction.

**The tracker's writes in a transaction (S1).** M1-B owns the record-writing cores of `agents::release_as`, `release_only`, `claim_in` and `join`, as functions over `(&mut Tx, &mut Signer)` in `src/control/agent_tx.rs`, so a release and the attempt's end (A19t), or a join and its attached run (A32), commit together. M1-D switches `agents.rs`'s callers to them. `flush_turn` runs before the commit, as it runs before a release today.

### 5.6 Table classes (`src/fleet/tables.rs`)

Every new hub table is **Local**: never sent to a peer, never taken from one. Each is still essential to recovery: the signed log can't rebuild runs in flight, cursors, pending commands or unconsumed activations (WH-FLEET §3). The `TABLES` list and the table in `docs/fleet.md` ("Every table, classed") get one row each in the same commit; `every_table_is_classed` and `the_doc_classes_every_table_as_the_code_does` enforce both. The worker journal is a separate database and isn't classed.

| Table | Class | Rule |
| --- | --- | --- |
| `exec_workers` | Local | Workers this control plane enrolled, and their grants: the control plane's own |
| `exec_runtimes` | Local | Which worker drives each runtime installation: one driver each |
| `exec_providers` | Local | Providers enrolled here, and their pools |
| `exec_invites` | Local | One-use enrollment codes, by hash only |
| `exec_runs` | Local | Runs and their state: the record keeps their milestones |
| `exec_requests` | Local | Each request ID's run and first response, for replay |
| `exec_owner_commands` | Local | Each owner command ID's result, for replay |
| `exec_attempts` | Local | Each run's attempts, placement and phase |
| `exec_bindings` | Local | Each attempt's runtime target and generation |
| `exec_activations` | Local | One-time activations issued, and their fate |
| `exec_allocations` | Local | Slots and permits held per attempt |
| `exec_outbox` | Local | Commands to each worker or provider, until acknowledged |
| `exec_events` | Local | Every worker event taken or refused, by stream and sequence |
| `exec_cursors` | Local | The committed cursor per worker stream |
| `exec_receipts` | Local | Terminal receipts per attempt; their bytes are blobs the record names |
| `exec_deliveries` | Local | Input sent to bindings, and how it went |
| `exec_tokens` | Local | Run-scoped `wh` credentials, by hash only |
| `exec_audit` | Local | Owner actions on workers, providers and invites |
| `exec_record_outbox` | Local | Run entries waiting for their docket's pen to come back (V2). Essential for disaster recovery: they're on no record yet |

`fleet_seen`'s rule widens to "Peers' and workers' requests that wrote here lately", since the worker transport reuses it (§10.2).

### 5.7 Migration fixtures

W03 adds three store fixtures under `tests/fixtures/execution/v1/stores/` (built by a test helper, as `store_before_strands` builds its fixture in `src/store.rs` tests): a `3cea05b` store (no `exec_*`), an M1 store with runs in every phase, and a partly upgraded one (some `exec_*` tables made by hand, then `migrate` again). Opening each must keep every entry byte (the existing strand tests' check) and converge on the same schema.

## 6. Record integration

### 6.1 No new kind [decided here]

Run milestones reuse existing kinds with versioned `data`. No new kind, so no format version, no dual reader, and no fold change (`fold::VERSION` stays 6). Reasons:

- `observed` already carries hub-witnessed protocol milestones under `data.what` with their own fields: `review-event`, `build-event`, `listen`, `check-error`, `linear` (`src/review/`, `src/build/`, `src/calls.rs:515`, `src/checks.rs:214`, `src/linear.rs:238`). A run's milestones are the same sort of thing.
- A new kind is refused on shared dockets (`team::shared::KINDS`, `src/team/shared.rs:17,143`) until every workspace hub knows it.
- `claim` and `release` already mean "an agent is on the docket" and "one agent left it" (`docs/record.md`), which is what binding and ending a bound attempt are. Extra fields in `data` are ignored by `DocketState::apply` (`src/record/fold.rs:306`).
- Peers admit any kind from a live key in the right role (`Roster::admits`, `src/fleet/roster.rs:315`); `claim` and `release` stay hub-only there (`HUB_ONLY`).

### 6.2 What goes on the record

All are written by the hub (`Who::Hub`, mark **witnessed**) in the same control transaction as the state change, unless noted.

| Milestone | Edge | Entry | `data` added (all optional for readers) |
| --- | --- | --- | --- |
| A new docket for a run | R1 | `open` (existing) | `run` |
| Run requested | R1 | `observed` | `{what: "run", v: 1, event: "requested", run, alias, role, origin, spec: <spec_digest>, placement: <mode>}` |
| Agent on the docket | A11, A31, A31a (V1), A32 (one claim each) | `claim` (existing, `source: "wheelhouse"`; `join` for an attached run) | `run`, `attempt`, `binding`, `generation`, `worker` (label) |
| Prompt it started with | A11 | `note` (existing, `Who::Owner`, `via: "prompt"`) | unchanged |
| Under way | A11 | `set {status: in_progress}` (existing, only from `todo`) | unchanged |
| Waiting on a person | A14 | `observed {what: "blocked"}` (existing, `agents::status`) | unchanged |
| Retried | R5 (an owner's retry, A28 included) | `observed` | `{what: "run", v: 1, event: "retried", run, attempt: n, by}` |
| Cancel requested | A20, R2 | `observed` | `{…, event: "cancel-requested", run, by, reason}` |
| Suspended, resumed | A16, A17, A17w | `observed` | `{…, event: "suspended" \| "resumed", run, attempt, worker}` |
| Uncertain, reconciled, quarantined | A9, A31u, A22, A23, A23a, A26, A33 (`reason: stalled`, V8) | `observed` | `{…, event, run, attempt, reason}` |
| Agent left | A19, A19t (the tracker's own release, B1), and A21, A25, A27, A28 if claimed | `release` (existing) | `run`, `attempt` |
| Attempt or run ended | A8, A12, A19, A19t, A21, A24, A25, A27, A28, A31n, R2 | `observed` | `{…, event: "ended", run, attempt, outcome, reason, exit}`; `blobs: [receipt]` when there is one; `by` for A27 and A28 |
| A pen move past a quarantined attempt | §4.6, §7.4 (V8) | `note` (existing, `Who::Hub`) | `{via: "pen", quarantined: ["D-12/r2.1"]}` |
| A docket made for a run that never started | A8, A12 | `note` and `set {status: dropped}` (existing, as `start.rs:146–154`) | unchanged |

Ordering inside one transaction: `release` before `observed ended`, then the status `set` from `agents::release_as`. Order never depends on clock time.

A3 writes nothing unless the run ends with it (R6). **(M1-F, lead)**

**While the docket's pen is away (V2).** An edge's control rows always commit. The record entries it names that this hub can't sign now, because `Signer::sign` refuses with `pen_away`, go into `exec_record_outbox` (§5.2) in the same transaction, in the order above, instead of the record. That's the trigger, not an error. The status `set` from `agents::release_as` isn't queued: like `agents::settle` on a pen's return, the drain writes the release and the run's entries, never a status the docket may have moved past while its pen was away **[decided here]**. It covers every edge that ends an attempt or a run (A8, A12, A19, A19t, A21, A24, A25, A27, A28, A31n, R2) and the observations that follow evidence (A9, A22, A26, A31u, A33), so a stall or a pane closing while the pen is away still commits. An edge that starts an agent (A11, A23a) refuses instead, as `/exec` does (N1). The queue drains in order when the docket is writable here again (§5.4 #6), and each entry's `data` gains `queued_at`. An entry for a docket that never comes back stays queued, and `wh doctor` lists it by docket and age. It's never dropped silently.

**Reported, not witnessed (M2).** When the worker isn't embedded, `observed run` entries that rest on its report carry `reported_by: {worker, label}` and name the signed receipt in `blobs`. **[decided here]** `record::mark` (`src/record/mod.rs:49`) gains one reader rule: an `observed` whose `data.reported_by` is set marks **said**. Older readers show it as witnessed. That's display only: `wh verify` is unaffected. Decided (§16 Q3).

### 6.3 What stays off the record

Offers, reservations, preparation progress, allocations, capacity, inventory, exchanges and heartbeats, observation quality (`current`, `stale`, `unreachable`), placement scoring, queue position, run tokens, worker enrollment and grants (`exec_audit` keeps those), raw logs and secrets. A delivery to a pane keeps today's record shape: an owner prompt is a `note` as now; a message is a `messages` row.

### 6.4 Shared dockets [decided here]

Shared (Teams) dockets stay outside the run model in M1 and M2 (N9, extending Q8). A start, a `wh join` or a `wh leave` on a shared docket (`team.shares(docket)`) takes the legacy path: M0's `start::start` and `settle`, and today's join and leave. No run, attempt or binding is made, and the shared record is written exactly as today, through `team::member::append` and the workspace outbox. Those appends can't share a `Core::commit`, and Teams is a non-regression in v1 (T17). `POST /api/v1/runs` refuses a shared docket: 422 `invalid_spec` ("shared dockets aren't in Fleet v2 yet"). Revisit with W16.

**Sharing a docket that has runs (V11d, V13d).** A shared docket has no runs (N9), so `team::member::share` leaves none live before the alias. One share of a docket runs at a time. It judges what's live, not what it canceled, under the hub lock each time it looks (V13d):
1. **Look:** every live run on the docket that isn't on a tracked pane.
2. **Cancel** those not yet at `desired = cancel` (R2 in the queue; A20, or A20u for a basic one in Unknown).
3. **Wait,** without the lock, up to 45 s (a basic create's wait and a margin), until the only ones left are basic Unknown runs at `desired = cancel`. Each look also checks the share can still go (its pen here, not shared meanwhile), so a pen move during the wait refuses it before anything is made on the workspace.
4. **Recheck,** in the same lock hold that makes the alias: the pen, `shared_as`, and the live runs. If only canceled basic Unknown runs remain, they're marked lost (A28, `lost`, `via: share`, audited with reason `shared`) and held until absence proof, then the alias is made; such a run's pane, if it turns up, takes M0's path onto the shared docket. If anything else is live, the share is refused and nothing is marked lost: the cancels stand, and the message says so, naming each run and what to do (`wh run show …`, then share again).

A run on a pane the tracker follows ends at the alias, on the docket's own record, as M1-D2 wrote it (`exited`, `left`, `via: share`); nothing else is canceled there. The backstop: an admitted transition never fails because its docket was shared after the fact (`Unwritable::Shared`). It commits, and its record entries are dropped, with a log line naming the run and the entry and a `dropped: …` note in its `exec_events` row.

### 6.5 Fixtures and views

- `tests/fixtures/execution/v1/record.json` holds every `observed run` data shape and the enriched `claim` and `release`. A test folds them with `fold::fold` and asserts the state equals the fold of the same entries without the new fields (the fold ignores them).
- Run milestones are on the record, rendered compactly (S7): `diffs.rs` `label_of`, the timeline and the CLI's record view (`wh show`; the review's "`wh log`" is `wh show`, since there's no `wh log`) show one short line each ("Run D-12/r2 requested", "… ended: exited"). M1-E owns it.
- Run milestones aren't work (S7): `agents::never_work` (`src/agents.rs:390`) counts `observed` with `what: "run"` as quiet, like `blocked` and `error`, so `wh leave` still drops an empty pane docket.

## 7. Dispatcher and surfaces

### 7.1 One entry point

```rust
// src/control/dispatch.rs
/// Who submits a run (not the wire `Principal`, which is a worker or provider).
/// Stored as `exec_runs.principal` and `exec_requests.principal`:
/// `owner`, `controller:review`, `controller:build`.
pub enum Submitter { Owner, Controller(ControllerKind) }
pub enum ControllerKind { Review, Build }

/// Every creation surface ends here. Accepts (§5.4 #1), then places and
/// drives the run. Returns once the run is durable; never waits on a runtime.
pub fn submit(shared: &Shared, by: &Submitter, req: RunRequest, origin: Origin, policy: PolicyInput) -> Result<Accepted, ApiError>;

/// For callers that need a pane back (the legacy start route, Review, Build):
/// wait until the attempt is Running, Ended, or Unknown, or the timeout passes.
/// Waits on the run's `tokio::sync::watch` channel, which each commit that
/// changes the run notifies (S6); never polls under the hub lock.
pub async fn until_bound(shared: &Shared, run: RunId, timeout: Duration) -> Bound;

pub enum Bound {
    Running { binding: Binding, created: crate::runtime::Created },
    Ended(AttemptEnd),
    Unknown { reason: ReasonCode },
    Waiting { status: RunStatus, queue: Option<QueueReason> }, // the timeout passed
}

pub enum Origin { Api, Start, Join, Review, Build }

/// From in-process callers only. The owner API can't set these.
pub struct PolicyInput {
    pub launch: LaunchInput,          // Profile (derive argv like start.rs) | Argv(Vec<String>) for controllers
    pub deliver_after_ready: bool,    // the worker pastes the prompt once Ready (`then_deliver`): M2's remote and sandbox starts; Review and Build from M4. In M1 Review and Build keep `panes::deliver`
    pub session_label: String,        // start::SESSION, review::session_name(), build's
    pub place: Place,
    pub label: Option<String>,        // a fixed pane label (Build's `t.label(role)`); else start::pane_name
}
```

The effective policy that `submit` stores in `exec_runs.policy` is `PolicyInput` plus what the control plane adds: the resolved argv (`start::program`, `start::prompt_args`, the runtime's `unset` list from `start.rs:116–121`), the code source, and the resource ceiling. `PATH` isn't policy: the worker adds its own login shell's when it builds the Launch (S6), so nothing heavy runs under the hub lock.

### 7.2 Surfaces

| Surface | Today (`3cea05b`) | M1 | What the old caller gets |
| --- | --- | --- | --- |
| `wh start` (`src/main.rs:726`) | `POST /api/agents/start` | The CLI makes a request ID per invocation and sends it as `x-wh-request-id`. Same body. | The same line it prints today. On `outcome_unknown` (502) it prints the request ID and `wh run show <alias>`, and exits 3. |
| `POST /api/agents/start` (`src/server.rs:2165` → `start::start`) | Validates, opens, sends the task, adopts, claims | `start::start` becomes an adapter: the legacy body → `RunRequest` (normalized as vector A, the path canonicalized before the accept transaction, S6), `submit`, then `until_bound` for up to 45 s. With no `x-wh-request-id`, the server makes one: no replay across separate requests, as WH-FLEET §4 says. No new prompt-length refusal: today's limits stay (S7). | **200** `{docket, block, pane, others}` as today, plus `run`, `attempt`, `request_id` (additive), only once bound. Refusals: **400** `{error}` as today, plus `code`. Unknown or not bound in time: **502** `{error, code: "outcome_unknown", docket, run, request_id}`; never an invented pane. |
| Composer `/task` (`server.rs:1268` `compose` → `Command::Task`) | Returns the prompt; the app opens Add an agent, which posts to the start route | Unchanged: the start goes through the row above. | Unchanged. |
| Composer `@agent`, `/ask`, `/decide`, notes | Input to existing panes, or the record | Not creation. `send_to` stays; in M2 a managed pane on another worker gets a `Deliver` by binding (§10.6). | Unchanged. |
| `wh join` (`main.rs:806` → `/api/join` → `agents::join`, `src/agents.rs:438`) | Claims the running pane for a docket | **Attaches, never allocates.** No create, wrapper or activation. From a Herdr terminal, or onto a shared docket, the join stays on the legacy path and makes no run (N7, N9). `agents::join` runs as today and, in the same commit, records an `origin: join` run born Running (A32), `activation: not_required`, with a binding of the existing pane; its `claim` (`source: "join"`) gets the run fields. A pane bound to a dispatched run is refused: 409 `binding_managed` ("this pane is D-12/r2's"). A join binding is exempt: a second `wh join` ends the old join run (`exited`, `joined_elsewhere`) in the join's own commit, so moving a pane between dockets works as today (B3). | Same JSON. |
| `wh leave` (`/api/leave` → `agents::leave`, `src/agents.rs:479`) | Releases the pane; it gets a docket of its own | From a Herdr terminal, or a shared docket, the leave stays on the legacy path (N7, N9). From a managed pane, the leave ends the attempt (`exited`, `left`) in the same commit (A19t). The pane goes unmanaged and gets its own docket as today (B3). Run milestones don't count as work, so `never_work` still drops an empty pane docket (S7). | Same JSON. |
| An agent's own `/clear`, a fork, or a resume of another session (`agents::hook` `SessionStart`) | Releases the pane from its docket, opens or resumes another | In a managed pane, the attempt ends (`exited`, `new_session`) in the same commit as the tracker's release (A19t). The pane goes unmanaged and the tracker moves it as today (`resumed_docket`, `open_for`) (B3). A resume of the binding's own session keeps the attempt and raises the binding's generation (A29). | Unchanged. |
| Review reviewer (`src/review/rounds.rs:783`) and checker (`:1117`) via `review::panes::open` | `rt.open`, `adopt`, settle, `panes::deliver` | **Unchanged launch** (S2). In the same commit as Review's own `claim` (one claim, not two), an attached run is recorded: `origin: review`, role `reviewer` (instance `review:<repo>#<pr>/r<round>/<name>`) or `checker` (`…/r<round>/check`), born Running (A32), `activation: not_required`. A close of its pane (`panes::close`) ends the run through the tracker (B1). Dispatch and the wrapper for Review are M4. | `runtime::Created`, as now. |
| Build roles (`open_role`, `src/build/steps.rs:342`, which opens at `:373`; called from `:444`, `:948–949`, `src/build/address.rs:460`, `src/build/prereview.rs:67`) | Close any pane with the label, `panes::open_in`, adopt, claim, settle, deliver | **Unchanged launch** (S2), with an attached run (`origin: build`, instance `build:<docket>/<role>`) recorded in the claim's commit, as for Review. Its label-based close (`steps.rs:368–371`) stays: recording the new run gives up the old run's role in the same commit (`holds_role = 0`), and the old run ends when the tracker lets its pane go (B1). Dispatch and the wrapper for Build are M4. | `runtime::Created`. |
| `--host rex:<h>` (`start.rs` remote branch) | `rt.open` on that host, the brief in the prompt | `Placement::Basic`: the attempt names the hub's embedded worker (N7) with `activation: not_required`; the binding names the host's Rex by its `host_id`. No journal and no wrapper (there's no `wh` there). The attempt is born Starting (A30) and goes Running on M0's `Created` outcome (A31); M0's other two outcomes take A31n and A31u (N6); an Unknown basic attempt doesn't block the pen, and goes Running when the tracker adopts its pane by its label (A31a, V1). `prompt_elsewhere` is kept. Refused with 409 `runtime_enrolled` when the host's `host_id` (from `rex hosts list`) is an enrolled worker's runtime instance: one driver per Rex (S10). | As the start row above. |
| Herdr: `--host herdr:<m>`, a local start when `runtime::spawn_kind()` is Herdr, Review or Build on such a Mac | `start::start` and `panes::open_in` on Herdr | **Untouched** (Rex only, §1). `start::start` sends these to its M0-fixed body, kept as `start::legacy`; `review::panes::open_in` keeps its direct `rt.open` when the spawn runtime is Herdr. No run, attempt or binding; M0's guarantees still hold there. | Exactly today's. `POST /api/v1/runs` refuses them: 422 `invalid_spec` ("Fleet v2 runs agents in Rex only"). |
| A start on a shared (Teams) docket | M0's `start::start` | **Untouched**: the legacy path, no run (N9, §6.4). | Exactly today's. `POST /api/v1/runs` refuses it: 422 `invalid_spec`. |
| `POST /api/v1/runs`, `wh run start` | New | Native (§9). | 202. |
| `POST /api/dockets` (`server.rs:663`), Build's `start_from` (`steps.rs:60`) | Open dockets with no agent | Not runs. Unchanged. | Unchanged. |

A grep for `rt.open(`, `panes::open`, `open_in(` and `open_role(` on the M1 head must find only the dispatcher's worker path, Review's and Build's unchanged launch sites (S2), and the two Herdr legacy branches named above (WH-FLEET §9 asks for the search).

### 7.3 Panes, hooks, and the one owner of "the agent left"

**One owner (B1).** For an embedded attempt, M0's tracker decides that an agent left. `agents::judge` runs its `Grace` only while the mirror shows the pane `Seen::Gone`, and `agents::tick` releases it once the grace is over (M0, `src/agents.rs`). That release ends the attempt in the same `Core::commit` (A19t): the `release`, the `run ended` entry, and `agents::release_as`'s status rule. The receipt is an `observed_exit` one that the worker's key signs on request (an embedded attempt never has a worker receipt, V9), through `worker::ReceiptSigner`: a lock-free handle on the key, with no journal read under the hub lock. A `Settle` command then tells the worker to free its reservation and lock. The worker never writes record entries for a pane the tracker owns, and never sends `Finishing`, `Ended`, or an exit's `Stopped` for one. A remote attempt (M2) has no tracker entry on the control plane (B6): its worker's events drive A18–A21.

| What ends an embedded attempt | Tracker path | Outcome, reason |
| --- | --- | --- |
| The pane closed, or the agent exited, past the grace | `tick` → `release` | `exited`, `pane_closed` or `agent_exited` (`canceled` when `desired = cancel`) |
| `/clear`, a fork, or a resume of another session | `agents::hook` `SessionStart` → `release` or `release_as` | `exited`, `new_session` (B3) |
| `wh leave` | `agents::leave` → `release_only` | `exited`, `left` (B3) |
| A second `wh join` of a join run | `agents::join` → `release_as` | `exited`, `joined_elsewhere` (B3) |
| Review or Build closed its pane | `panes::close`, then `tick` | `exited`, `pane_closed` (S2) |
| The pen came back and the pane's agent left meanwhile | `agents::settle` (M0 `src/agents.rs:168–184`, called from `fleet/follow.rs:796`) → `release` | `exited`, `pane_closed` or `agent_exited` (note) |
| A cancel with `keep_pane` | the cancel's own commit → `release_only` | `canceled`, `canceled_by_owner` (N3) |
| A cancel with `close_pane` of an attached or basic run | the control plane closes the pane after the commit, then `tick` | `canceled`, `canceled_by_owner` (N3) |
| A cancel of a run already canceled (V11) | nothing: a no-op 200 in every phase; with `close_pane`, a basic or attached attempt in Stopping whose pane is live gets its close again, as each liveness sweep does (§4.6) | (as the first cancel's) |
| The agent's exec failed (`/exec {ok: false}`) | the `/exec` handler → `release` | `failed`, `exec_failed` (N10) |

A `/clear` on a fresh docket, which today re-claims without a release (`agents::hook`'s `fresh` branch), also ends the attempt with `new_session`. In M2 a remote attempt's `/clear` ends the same way, through the worker's `Ended` (B3 note).

**No automatic close while a run is live (V12).** The tracker's `set {status: done}` on a release (M0's, when the last agent leaves), and every other automatic close of an agent docket (`wh leave`'s drop of a docket that was never work, a stray docket's drop, a docket made for a run that never started), doesn't fire while any other run on that docket isn't Ended: Unknown, Quarantined and Stopping count as live. When the last such run ends, the docket isn't closed then either: closing it is the owner's, or the next agent release's, as today. A docket with no runs keeps M0's behavior exactly.

**Adopted before the agent runs (B2, N1).** On the embedded worker, the local endpoint's `/exec` handler commits A11 before it answers the wrapper: the `claim`, `set in_progress` and the prompt's `note` in one `Core::commit`. `agents::adopt` (memory only) runs after the commit succeeds, under the same lock, with `pending_prompt`. The journal says `exec: admitting` before and `exec: started` only after. The wrapper calls `execvp` only after that answer (§8.3 step 5). So the agent's first hook always finds its pane tracked on its run's docket. Also:

- `agents::hook` looks for a binding on the block first (`control::bindings::by_block`). A block with a binding is never given a docket of its own.
- After a restart, `agents::load` takes a live binding's docket over any claim with a session. Today a claim with a session wins (`src/agents.rs:113–116`), which would let a stray docket win.
- M0's stray-docket cleanup stays (M0 `start::settle`), and A11 runs the same cleanup.
- On boot, `agents::load` also tracks the panes of live **attached** bindings, Review and Build included (V5). It doesn't judge them there: the mirror is empty at load. The tracker's grace, which starts only once the follower has read the server in full, ends a gone one through A19t. Nothing is judged before that first complete read.
- A test sends `SessionStart` and `UserPromptSubmit` before `Started` is admitted, and checks there's one docket.

**Panes nobody started through Wheelhouse.** Auto-adoption stays. For a pane it doesn't track, `agents::reconcile_one` (`src/agents.rs:162`) checks, in order:

1. Its binding, as above: adopt into the run's docket. A `pending` one is skipped until activation: the wrapper isn't an agent (`Pane::is_agent` is false for `wh`).
2. On a Mac whose worker serves a remote control plane too (the laptop in M2), the worker's partition set (B6, §11): skip the pane entirely.
3. `review::pane_docket`, then `build::pane_docket`, then `open_for`, as today.

Herdr terminals never have bindings, so they always take step 3, exactly as today.

**Remote bindings (B6).** On the control plane, a binding on a remote worker never enters `core.agents.by_block`. Instead the control plane keeps `control::live::Bindings`, one entry per binding: program status, input readiness, last turn and observation, fed only by that worker's events. Views (`/api/state`, the docket page) read it for remote bindings. A remote `Hook` event goes through `control::live::hook(tx, signer, binding, …)`, which writes the entries `agents::hook` would (the claim with its session, a turn, a prompt's note), keyed by the binding, never by block.

### 7.4 The pen

`fleet::pen::movable` (`src/fleet/pen.rs:42`), used by `give` (`:193`), `ask` (`:288`) and `hand_to` (`:384`), also refuses while `control::store::blocking_pen(conn, docket)` finds an attempt for which `transition::blocks_pen(phase, kind)` holds (M1-A r1): "D-12 has a run starting (D-12/r2): try again when it's running, or cancel it". That covers runs, durably. For `start::legacy` (Herdr), M0's in-memory `Starting` ticket (`core.starting`, M0 `src/start.rs:44–80`) stays beside it (S7). `blocks_pen()` also holds for an attempt Unknown after Running. That's acceptable, because today's `at_work` (M0 `src/fleet/pen.rs:169`) already refuses an ask while an agent works the docket (S7). A forced move (`force`) cancels the blocking attempts (A20) and says so in its reply.

A **Quarantined** attempt doesn't block an ordinary pen move (V8, §4.6). `give`, `ask` and `hand_to` go ahead, and the move writes a `note` naming it, as `give_with` does for a start under way (`src/fleet/pen.rs:311–317`): "D-12/r2.1 is quarantined (stalled) as D-12's pen went to mbp: it keeps its slot until you retry it or mark it lost", with `data {via: "pen", quarantined: ["D-12/r2.1"]}`. The attempt keeps its slot, its workspace and its attention item.

### 7.5 Placement in M1 and M2

`scheduler::choose(&Snapshot, &RunSpec) -> Result<Choice, Vec<ReasonCode>>` is pure (WH-FLEET §7: no I/O in scoring). M1 and M2 implement only:

| Placement | M1 | M2 |
| --- | --- | --- |
| `pin` | That worker, if `active` and capable; else queued with `pinned_worker_offline` or `pinned_worker_draining`. | Same. |
| `auto` | The embedded worker (the only one). | The laptop's own control plane: its own worker only (S9). The Studio: the submitting endpoint's worker when eligible, else the other eligible worker; ties broken by run ID. |
| `pool` | Refused: `invalid_spec` ("no pools yet"). | Refused. M3. |
| `basic` | The basic host, unless it's an enrolled runtime (S10). | Same. |

A1 rechecks `Signer::writable` (S8). A queued run whose docket's pen left while it waited is held, with queue reason `pen_away`, and isn't offered. It's offered again when the pen comes back: a pen's return wakes the dispatcher (S8 note). The legacy start route always pins `local` to the endpoint's worker, so no existing call moves.

### 7.6 Two kinds of capacity in the filter [Yard 1]

`scheduler::choose` sees each candidate as `Capacity::Fixed` (a worker: slots from its last `CapacityNow`, minus charged attempts) or `Capacity::Elastic` (a provider pool: no slot count; eligible if its `PoolOffer.capabilities` and the grant allow the spec). For Fixed, reserving is the worker's atomic decision (A2). For Elastic, reserving is a `ReserveCapacity` command and the provider may answer `CapacityQueued` (§10.9). Affinity: a pool with `Affinity::Docket` is offered the docket as `affinity_key`, so the provider can reuse that docket's sandbox (Yard's sandbox per docket). Built in M3 and later; the types are fixed now.

## 8. The embedded worker (fleet of one)

### 8.1 Its boundary inside `wh serve`

| Part | Where | Notes |
| --- | --- | --- |
| Worker task | `src/worker/mod.rs`: `worker::boot` synchronously before `agents::load`, then `worker::run_embedded(shared)` supervised in `serve` (§8.1 boot order, N8) | Owns the journal. Talks to a control plane only through a `ControlLink`. |
| Links | `trait ControlLink { register, exchange }` with `Embedded` (direct typed calls into `control::admit` and the outbox, under the hub lock) and `Remote` (HTTPS, §10) | Same messages, same sequence numbers, same outbox rows; embedded just skips HTTP. A worker may hold both at once: the laptop in M2 (S9, §11). |
| Observation | `trait Observe` over the hub's mirror (`Mirror::panes`, `host_links`, M0's coverage), Rex panes only | The hub's Rex follower (`runtime::rex::follow`), as today; the embedded worker never starts a second one. It ignores Herdr terminals, which the legacy hub keeps following (`runtime::herdr::follow`) unchanged. |
| Runtime calls | `worker::rex::RexAdapter` only (§8.7), never `runtime::Runtime` or `runtime::herdr` directly | Never under the hub lock. |
| Local endpoint | `/worker/local/v1/*` on the hub's unix socket (`paths::socket`, mode 0600) | The wrapper's routes (§8.3). A worker-only install serves the same routes on its own socket. |
| Receipt signer | `worker::ReceiptSigner`: a lock-free handle on the worker key | Signs the tracker's `observed_exit` receipts on request (B1). No journal access. |
| Partition set | `worker::Partition`: an in-memory set of the blocks the worker holds for a remote control plane | Filled from `Bound` or `Registered`, and kept for a remote attempt until its `Ended` is acked (S9 note), for an embedded one until `Settle` or the release. Rebuilt at boot from launches that haven't ended (N8). Read by `agents::hook` and the pane-keyed legacy routes without a journal read (B6, §11). Its lock is a leaf: never held while taking the hub lock or the journal lock (N8). |

Lock rule: the worker never holds its journal lock while taking the hub lock, and control code never awaits the worker. Admission, the outbox, the receipt signer and the partition set are the only meeting points. Of those, only admission takes the hub lock: the `/exec` handler (B2) takes it after letting go of the journal. The partition set's lock is a leaf (N8).

**Boot order (N8)**, against `serve` on the int head (`src/main.rs`, around lines 1356–1365):

1. Open the store and build `Core`, as now.
2. **Before `agents::load` (`:1356`), synchronously:** `worker::boot`. It opens the journal (§5.3), makes the boot ID, rebuilds `worker::Partition` from the launches that haven't ended, and installs `worker::ReceiptSigner`. Nothing here takes the hub lock.
3. `agents::load(&mut core)` (`:1356`), which now checks bindings first (B2), then `hub::Shared::new` (`:1358`).
4. The supervisors, as now: the Rex follower (`runtime::rex::follow`, `:1362`) and `agents::tick_loop` (`:1365`) start only after step 2, so neither sees a pane before the partition and signer exist. Then `worker::run_embedded`: §8.6's reconciliation, then offers.

### 8.2 Its journal and identity

At the first M1 start, `worker::Journal::open` makes `<WH_STATE>/worker/journal.db`, a worker key, and a `worker_id`. The control plane enrolls it itself: an `exec_workers` row, `kind: embedded`, `label` = the fleet node id (`studio`, `mbp`) or `this-mac`, `trust: owner`, every role. `exec.embedded_worker` names it. Capacity is `Fixed` with `slots = u32::MAX` in M1, so nothing queues that doesn't today **[decided here]**. M3 makes slots a setting. A worker linked to a second control plane (S9) has one `worker_id` per control plane, and every journal row names its control plane (§5.3).

### 8.3 The wrapper and the one-time activation

Rex can't create a pane conditionally, and its create key dies with a restart (§8.4). So the pane starts something inert. The wrapper is the `wh` binary itself, run by its absolute path (the worker's own `current_exe`, N) under a hidden subcommand: `<path to wh> __activate --correlation <32 hex> --socket <path>`. Its argv holds no task and no secret. `__activate` skips `wh`'s normal startup work: no settings load, no hub contact but the socket (N).

| Step | Wrapper | Worker | Journal (committed before the next step) |
| --- | --- | --- | --- |
| 1 | | `Bind` arrives. The worker picks the pane's name itself (N): `Bind.label` (`D-12`), or the first free `D-12-2`, `D-12-3`, … in that session of its own Rex, as `start::pane_name` does. Journals the launch, then calls `RexAdapter::create` with the wrapper's argv, the name, cwd and key. Records M0's outcome: `Created` (identity), `NotCreated`, or `Unknown`. Renaming is cosmetic and never fails the launch (M0). | `wj_launches` intent (`pending`), then `create_state`. `Bound`, `NotCreated` or `CreateUncertain` in `wj_events`. |
| 2 | Starts in the pane. First announces itself with an OSC 7501 program-status report (B5): record `id: "wh"`, `app: "wh"`, `state: "working"`, `title: "<correlation>"`, `msg: "Waiting for Wheelhouse to start this agent"`. `Pane::app()` ignores a record whose `app` is `wh`, so the wrapper is never taken for an agent (N4). Then reads its pane id from `REX_BLOCK` (not `runtime::pane_from_env`, which prefers a Herdr id) and sends `POST /worker/local/v1/register {correlation, block, pid}`. While the socket is down (the worker restarting), it retries with backoff inside its 120 s budget (N). | Finds the launch by correlation. Void (a later spawn replaced it, or it was fenced: V6): **410** `gone`; the wrapper exits and the worker closes the pane (N). Already registered from another pane, or the receipt names another block: **409** `duplicate_wrapper`; the wrapper exits 0 with nothing. Else records it. A registration that comes before the create's reply fills in the identity, since it proves the creation. | `registered_*`. `Registered` event. |
| 3 | `POST /worker/local/v1/activate {correlation}`, held for up to 25 s and repeated, for at most 120 s in all. Then exits 75 with "Wheelhouse didn't start this agent". | Waits for an `Activate` (A10) for this binding. | |
| 4 | | `Activate` arrives: checks the binding, generation, this boot, the monotonic deadline, and that no activation was consumed for this binding. Consumes it, in a journal transaction that also checks that the launch isn't void and refuses a void one (V6). Answers the wrapper with the `Launch` (argv, env, unset, cwd), adding `PATH` from its own login shell (`review::agentcli::agent_path`, read once per boot, S6). | `wj_activations.consumed_at`, before the answer leaves. |
| 5 | Applies env and unset, changes directory, reports `POST /worker/local/v1/exec {correlation, ok: true}`, and waits for the answer. Only a 200 lets it go on: it clears its OSC 7501 record (id `wh`, N4), then `execvp`s the agent. A transport failure or a 5xx means "poll `/activate` again", which hands back the same `Launch` to the same registered wrapper, then `/exec` again (N1). A 409 means exit without exec. If `execvp` fails, it reports `{ok: false, why}`, prints it and exits 127. | Embedded (B2, N1): journals `exec: admitting`, lets go of the journal, and commits A11 through the idempotent `control::admit::started_embedded`: it commits A11 from Starting, or A23a from Unknown with prior Starting (V3), if that's missing, and answers 200 if the attempt is already Running for this binding. `agents::adopt` runs after the commit succeeds, under the same lock. Then it journals `exec: started` and answers 200. Its refusals (N1): the docket was closed or put on hold meanwhile, so it starts anyway, as M0's `settle` does (int head `src/start.rs:316–336`), with the claim and a note; the pen is gone (unwritable), so 409, `exec: refused`, and the worker closes the pane with proof (`NotAdmitted`, A12); the run was canceled meanwhile, so 409, `exec: refused`, and `Stopped {never_started: true}` (A21); a database error is a 5xx, and the wrapper retries. An `{ok: false}` report after a 200 ends the attempt through the tracker (A19t, `failed`, `exec_failed`, N10). Remote: journals `Started` before answering 200; the stream's order puts every later `Hook` after it; an exec failure is `ExecFailed` plus an `Ended` with a `failed` receipt. | `exec: admitting`, then `exec: started` only after A11 commits (N1); or `refused`, or `failed`. |
| 6 | (the agent runs) | `then_deliver`, when set: waits for `Ready` and delivers once (§8.5). In M1 nothing sets it. | `wj_deliveries`. `Delivered`. |

What this guarantees:

- A pane never sees its task before the activation is consumed, and an activation is consumed at most once (`wj_activations.binding_id` is unique; so is `exec_activations.binding_id`).
- The agent's first hook finds its pane already on its run's docket (B2).
- A second wrapper with the same correlation, or one from a replaced spawn, gets nothing.
- After a worker restart, the same registered wrapper (same correlation, block and pid) polling again gets the same `Launch` for the consumed activation. No other process can.
- **A wrapper's liveness is its process, not its pane (B4, N5).** The worker judges it by the pane's foreground process: the file name of the worker's own `current_exe()` (not a literal `wh`) and the registered pid, compared together since pids are reused. The pid comes from the mirror: M1-C adds the foreground pid to `mirror::Pane` and `owner { pid, name }` to `mirror::Record` (`src/mirror.rs`, additive fields M1-C owns), read from `com.superlogical.terminal.process` and the status record's `owner`. **`WrapperGone` never races an activation (N5, V6):** the worker first fences the launch (`wj_launches.void`, in a journal transaction that first checks that its activation isn't consumed, §5.3), then checks the process, then closes the pane with proof and sends `WrapperGone` (A12). A consumed activation is never closed by `WrapperGone`: if its wrapper died before admission, that's `NotAdmitted` (§8.6). So no attempt stays in Starting, and `blocks_pen()` never wedges.
- A refusal at activation (the docket was held, the run canceled) leaves an inert wrapper, which the worker closes with proof (A12). The agent never ran.
- **A registration deadline (V4).** From `Bound` (the create's `Created`), the wrapper has `register_deadline` to register: a worker setting, `execution.register_deadline`, default 60 s, on the worker's monotonic clock. Past it, the worker fences the launch (V6), checks the pane's foreground process (never a leftover `wh` status record), closes the pane with proof, and sends `WrapperGone {reason: wrapper_timeout}`: A12. A pane whose wrapper can't start (a bad path, a shell from a Rex restore) never leaves the attempt in Starting.
- **Two activation forms [decided here].** `ExecGate`, above, is the default for every Mac worker. `DeliveryGate` is for a worker whose runtime has `create_idempotency: server_lifetime` and which delivers the task by paste (deckhand's model): the agent starts with no task, and the activation gates the first `Deliver` instead of the exec. In both, the task is released only after the activation is consumed. A worker says which it uses in its features (`activation.exec_gate`, `activation.delivery_gate`).

The OSC 7501 record is readable through both backends: rex-rs's `com.superlogical.terminal.program_status` returns `ProgramStatusRecord { id, state, app, title, msg, owner { pid, name }, … }` (`rex-rs api/types.rs`), and the hub's mirror already keeps `id`, `state`, `app` and `title` per record (`mirror::Record`); M1-C adds `owner` (N5). Rex documents what a report carries, not its escape bytes here. M1-C pins the exact bytes with a fixture captured from Rex 1.0.1 and teaches `scripts/fake-rex` the same record. A fake-rex test pins both N4 rules: the record is cleared before exec, and `Pane::app()` ignores `app: "wh"`.

### 8.4 Create idempotency: correcting WH-FLEET §6 step 4 [Yard 9]

WH-FLEET §6 step 4 says not to assume Rex supports create-by-idempotency-key. That's wrong for Rex's API (S-30's intent already says so, D7 and its "Rex via rex-rs" paragraph): `session.create`, `session.new_window`, `session.new_split`, `session.new_block` and `session.new_layer` take an `idempotency_key` of up to 128 bytes (rex-rs `api/session.rs:201,823,873,927,994`, API revision 31). It holds for the same method by the same principal "a short time later", and it doesn't survive a Rex restart (Yard POC). The Rex CLI doesn't expose it.

Rules:

1. A worker whose `RexAdapter` uses the Api backend sends `wh-<binding id>-<spawn>` on the create call, and says `create_idempotency: server_lifetime`. It says so only once its creates carry the key (`worker::rex::KEYS_WIRED`, turned on with the line in `worker::commands` that passes it); until then, `none` (M3-C r1).
2. The key never replaces the journal: the launch intent is committed before the call, and recovery after a restart searches by correlation (§8.6), as deckhand records each task's session on its volume before typing.
3. The Cli backend (M1's only one) says `none`. The wrapper and journal carry the guarantee alone.

### 8.5 Safe input [Yard 8]

Every `Deliver`, and every `then_deliver`, follows deckhand's rules:

1. Read the program status and the screen first (`RexAdapter::records`, `capture`), and classify `InputReadiness`. Claude Code's classifier is deckhand's `classify`, ported to `runtime::readiness(app, lines, state)`. Other agents use program status only (`runtime::between_turns`); with no status, the answer is `Unknown`.
2. Type only at `Ready`. `Busy` and `Unknown` are waited out up to `wait_ms`. A `Dialog` that's `dismissable` is closed with Esc when `dismiss_safe_dialogs` is set, then read again. Anything else (`Dialog`, `SignIn`, `Draft`) is refused at once, with the screen's last 12 lines and the reason.
3. Journal the delivery's intent before typing. Type with `RexAdapter::type_text`, which keeps `runtime::Runtime::submit_checked`'s bracketed paste and `check: true` read. Record `Delivered`. A failure after the text may have reached the pane (`runtime::MaybeTyped`, `PastedNoEnter`) is `Uncertain` and is never retyped (`runtime::pasted`).
4. One delivery ID is delivered at most once. A repeat returns its first disposition (`Duplicate`).
5. A delivery naming an older binding generation is `Stale`.
6. After a restart, a delivery with intent and no disposition is `Uncertain`. A pane that never got its initial prompt and whose foreground process isn't the agent (Rex brought it back as a shell) is replaced with a new spawn and generation, never typed into.

The control plane's existing paths keep their checks: `approve.rs` answers prompts with live revalidation; `submit_err` maps `MaybeTyped` to 409 (`src/server.rs:1261`).

### 8.6 Recovery: at boot, and when Rex restarts

This runs when the worker boots, and again whenever its Rex's `instance_id` changes, which means a Rex restart or restore (B4, B5). Recovery never blocks new starts (S7).

1. **Worker boot only.** Open the journal and make a new boot ID. Void reservations from another boot that never launched (A3). Activations received in another boot and never consumed are void too; they take the `activation_expired` row below.
2. **Coverage.** Launches whose panes are under complete coverage (M0) are settled at once. Only launches under partial coverage wait, up to 30 s, and then stay `Unknown`. New offers are taken as soon as the journal is reconciled; unaffected work goes on meanwhile.
3. For each launch that isn't void, the evidence is the pane's status record with `app: "wh"` and `title` = its correlation (§8.3 step 2), and its foreground process (name and pid):

| Journal says | Rex shows (complete coverage unless it says otherwise) | Becomes |
| --- | --- | --- |
| intent, no create reply | a pane whose `wh` record has this correlation | `Created`; wait for its wrapper |
| intent, no create reply | no such record anywhere | `NotCreated` |
| intent, no create reply | no wrapper record visible: partial coverage, or a Rex that doesn't keep it | `Unknown` until the wrapper registers or absence is proved (B5) |
| created, not registered | its pane, with the `wh` record and the wrapper its foreground process | kept: the wrapper registers, until `register_deadline` (V4) |
| created, not registered | the pane shows a shell, or its foreground process isn't the wrapper | V4: fence the launch, close with proof, `WrapperGone {reason: wrapper_timeout}`, A12 |
| created, not registered | its pane gone | `NotStarted` (A12) |
| registered, not activated | foreground `wh` with the registered pid | kept: the wrapper polls again |
| registered, not activated | a shell in the pane, or another pid | `WrapperGone`: fence the launch (V6), close with proof, A12 (B4) |
| registered, not activated | its pane gone | A12 |
| activation received, not consumed, past its deadline | anything | `WrapperGone` (`activation_expired`): fence the launch (V6), close with proof, A12 (B4); the run is requeued (R4), counted (§27.2); no record entry unless R6; a made docket is kept |
| activation consumed, `exec: admitting` or exec reported, the control plane still Starting or Unknown (prior Starting) (V3) | the wrapper (or its agent) alive | Run the idempotent `/exec` admission again (A11, or A23a from Unknown, N1, V3) |
| activation consumed, `exec: admitting` or exec reported, the control plane still Starting or Unknown (prior Starting) (V3) | the wrapper gone | `NotAdmitted`: close with proof, A12 (N1) |
| activation consumed, exec started | the pane with its agent | `Continue` |
| activation consumed, exec started | a shell in the pane, or the pane gone | The attempt ends, never `Continue` (B5). Embedded: the tracker's grace ends it (A19t, `exited`). Remote: `exited` with a receipt, or `lost` when the exit can't be shown (A19, A25). |
| activation consumed, no exec report | the wrapper alive | Kept: it polls `/activate` again and calls `/exec` (N1). The agent can't have run: it execs only after admission |
| activation consumed, no exec report | the wrapper gone | `NotAdmitted`: close with proof, A12 (N1) |
| anything | partial coverage | `Unknown` (A22) |

4. Deliveries with intent and no disposition become `Uncertain`.
5. On boot, register with a full inventory (embedded: in-process). Act on the verdicts. After a Rex restart only, send an inventory snapshot instead.

### 8.7 The runtime adapter: Rex only

The worker reaches its runtime through one type, so the boundary WH-FLEET §9 asks for stays even with one runtime behind it. It's an enum over two Rex backends: no trait object, no new dependency for dispatch.

```rust
// src/worker/rex.rs
pub struct RexAdapter {
    backend: RexBackend,
    /// `server.status.host_id`, stable across Rex restarts: RuntimeCap::instance (B5).
    instance: String,
    /// `server.status.instance_id`, new each time Rex starts: RuntimeCap::boot.
    /// The adapter watches it; a change re-runs §8.6 (B4, B5).
    boot: String,
}

pub enum RexBackend {
    /// rex-rs (crate `rex-rs`, API revision 31) on the local server's socket.
    Api(rex::Client),
    /// `crate::runtime::rex::Rex`: spawns the rex CLI. The fallback, and M1's only backend.
    Cli(crate::runtime::rex::Rex),
}

pub struct CreateReq<'a> {
    pub session_label: &'a str,          // `wheelhouse`, Review's, Build's
    pub label: &'a str,                  // the pane's name
    pub cwd: &'a str,
    pub argv: &'a [String],              // the wrapper's: `wh __activate --correlation …`
    pub place: &'a Place,
    pub idempotency_key: Option<&'a str>, // `wh-<binding>-<spawn>`; the CLI backend ignores it
}

/// How typing went: the outcomes `runtime::pasted` already tells apart.
pub enum Typed { Sent, NotSent(String), Maybe(String) } // Maybe: MaybeTyped or PastedNoEnter

impl RexAdapter {
    /// Api if it connects and the server speaks revision 31; else Cli.
    pub async fn open(setting: RexSetting) -> RexAdapter;
    pub fn capability(&self) -> RuntimeCap;   // create_idempotency: server_lifetime for Api, none for Cli
    pub async fn create(&self, req: &CreateReq<'_>) -> CreateOutcome;      // §3.11's three outcomes (M0)
    pub fn inventory(&self, observe: &dyn Observe) -> RuntimeInventory;   // coverage from M0's mirror
    pub async fn records(&self, block: &str) -> Result<Vec<crate::mirror::Record>>;
    pub async fn capture(&self, block: &str, lines: usize) -> Result<String>;
    pub async fn readiness(&self, block: &str, app: AgentApp) -> InputReadiness; // §8.5
    pub async fn type_text(&self, block: &str, text: &str) -> Typed;
    pub async fn rename(&self, block: &str, name: &str) -> Result<()>;   // cosmetic, never fails a launch
    pub async fn close(&self, block: &str) -> Result<()>;
}

pub enum RexSetting { Auto, Api, Cli } // `execution.rex` in settings; default Cli until the Api backend's hardware qualification (§22.3, M3-C r1)
```

| Operation | Api backend (rex-rs) | Cli backend (`src/runtime/rex.rs`) |
| --- | --- | --- |
| create | `session.create` (no session yet) or `session.new_window` / `new_split` (in `wheelhouse`), with `idempotency_key` | `Rex::start` / `run_in` (`rex new`, `rex run`), no key; M0's outcomes |
| inventory | M2: the mirror, as Cli; M3: `session.list`, `list_blocks` and block events on the one connection | The hub's mirror and M0's coverage |
| records, capture | `com.superlogical.terminal.program_status`, `Terminal::tail` (as deckhand) | `rex api` program status, `rex capture` |
| type_text | `block.event` paste, then `com.superlogical.terminal.write` of Enter (as deckhand's `type_prompt`) | `Rex::paste`, `submit` |
| rename, close | `session.set_block_label` (and `set_window_label`), `block.close` | `block rename`, `close_block` |

The Cli backend watches `instance_id` by reading `server.status` whenever the follower reconnects; the Api backend reads it on each connection (N5). With `Auto`, a connection failure or `NoCommonRevision` falls back to Cli, and `wh worker status` and the worker's `RuntimeCap` say which backend is in use. The adapter only reaches the local Rex: a `basic` placement on another Rex host stays on the hub's `rex -S` CLI path (§7.2).

### 8.8 Rex CLI or rex-rs

**Recommendation:** keep the Rex CLI in M1 (`execution.rex = cli`). In M2, `auto`: rex-rs for the worker's create call only (`session.create` or `session.new_window` with the key), falling back to the CLI. Move observation and everything else to the Api backend in M3, as the intent plans. Either way the worker calls only `RexAdapter`, so the switch never reaches the protocol.

Reasons:

- M1 promises no workflow change and measures P01 against `3cea05b`, whose launch cost is the CLI's. M0 has just fixed the CLI paths.
- The create call is where the key pays off, and it's one call: small enough for M2, and it tests rex-rs against the real Macs before M3 moves the follower.
- The follower (`runtime::rex::follow`) carries M0's coverage fix and the fleet's foreign-server exclusion. Moving it is M3's larger job.
- The alternative, all of rex-rs in M2, would cut the cold-follow cost (2+2S+3P processes per host, architecture §06) a milestone earlier, but it puts two risky changes in the two-Mac milestone.

## 9. Owner API v1 for M1–M2

### 9.1 Rules

- Served on the hub's existing listeners with their existing checks: unix socket, loopback HTTP, and the tailnet listener behind `owner_only` and `guard` (`src/server.rs:191–330`). The principal is `owner`.
- Reads never take the hub lock: `GET /api/v1/runs*` and `/api/v1/workers*` read through `Store::readers()` (S6).
- Request and response bodies are the types in §3. Every error is `{"error": ApiError}` (§3.5).
- GET answers carry an `ETag` and honor `If-None-Match`, as every hub GET does.
- Idempotency: a `POST /api/v1/runs` with a seen `(principal, request_id)` and the same spec digest answers **202** with the stored body, byte for byte, plus `x-wh-replayed: true` **[decided here]**. Another digest: **409** `request_conflict`. A replay from a principal that can no longer see the docket gets **404**, and the stored body isn't shown. Commands use `command_id` the same way (`exec_owner_commands`).

### 9.2 Endpoints

| Method and path | Milestone | Body | Success | Errors |
| --- | --- | --- | --- | --- |
| `POST /api/v1/runs` | M1 | `RunRequest` | **202** `{run: RunState, request: {id, replayed: false}}`; `Location: /api/v1/runs/{id}` | 400 `malformed`, `unsupported_version`; 422 `invalid_spec`, `unsupported_feature`; 404 docket; 409 `request_conflict`, `docket_closed`, `docket_held`, `docket_not_writable`, `role_busy`; 429; 503 |
| `GET /api/v1/runs/{run}` | M1 | | **200** `RunState` with `attempts`, plus `permitted: ["cancel", "retry", "resolve", "mark_lost"]` (what's allowed now) | 404 |
| `GET /api/v1/runs?docket=D-12&status=live&limit=50&after=<run>` | M1 | | **200** `{runs: [RunState], next: <run> \| null}`; `status` is `live`, `ended` or `all`; newest first | 400 |
| `POST /api/v1/runs/{run}/commands` | M1 | `{command_id, action: "cancel" \| "retry" \| "resolve" \| "mark_lost", expected_revision, expected_attempt?, reason?, as?: "lost" \| "canceled", supersede?: bool, keep_pane?: bool}` | **200** `{run: RunState with attempts, plus permitted}` (M1-D1 r4) | 409 `stale_revision` (with `revision`), `already_ended`; 422 a `resolve` without `as`, a `mark_lost` without `reason` (V8) |
| `GET /api/v1/workers` | M1 | | **200** `{workers: [WorkerView]}` | |
| `GET /api/v1/workers/{worker}` | M1 | | **200** `WorkerView` with its live attempts | 404 |
| `POST /api/v1/workers/invites` | M2 | `{label, kind: "host" \| "provider", grant: Grant, ttl_s?: 900}` | **201** `{invite, code, expires_at, control: {id, fingerprint, endpoint}}`. `code` is shown once and never kept. | 409 `label_taken` |
| `POST /api/v1/workers/{worker}/commands` | M2 | `{command_id, action: "drain" \| "undrain" \| "revoke", expected_enrollment, reason}` | **200** `WorkerView` | 409 `stale_revision` |
| `POST /api/v1/bindings/{binding}/deliveries` | M2 | `{delivery_id, generation, kind, text}` | **202** `{delivery, state: "queued"}`; the disposition comes back on the run | 409 `stale_revision` (generation) |
| `POST /api/v1/bindings/{binding}/answer` | M2 | `{nonce, generation, prompt: <digest of the prompt seen>, choice}` | **200** `{result: "confirmed" \| "stale" \| "unavailable" \| "uncertain"}` | 409 stale; 502 uncertain |

`WorkerView` is `{worker, label, kind, state, observation, capacity: CapacityNow, capabilities (summary: os, runtimes, agents, tools), grant, attempts: [AttemptRef], last_seen_at}`. A worker's view never shows another project's repo names to a principal that can't see them (WH-FLEET §7 step 6).

On `GET /api/v1/runs/{run}` and `GET /api/v1/runs`, a live remote run carries two M2 runtime fields read from `control::live` and `exec_deliveries`:

- `live: {state, prompt, seen}`: `state` is the pane's latest headline (`working`, `idle`, `blocked`, `exited`, or `null`), `prompt` is the validated `PromptSeen` (§3.13) when one permission prompt is waiting for a supported app (else `null`), and `seen` is the current attempt's `Observation` (§3.4, or `unreachable` when its worker is unreachable).
- `attempts[*].binding.blocked_by: {delivery, state}`: present on the current attempt's binding while an unresolved delivery (`queued`, `expired`, or `uncertain`) blocks more typing (T11). The 409 from `POST /api/v1/bindings/{binding}/deliveries` and the 409/502 from docket Chat `send` also include `delivery` and `binding` directly on the error body.

`/api/state`'s `attention` list carries one `kind: "prompt"` item per live remote binding that has a validated permission prompt or a `blocked` live state: `{kind: "prompt", docket, title, run, alias, binding, generation, worker, prompt: PromptSeen | null, text, at, actions}`. Answerable permission prompts on reachable workers carry `actions: ["approve", "deny"]`. Unreachable workers carry `actions: []` with `"last heard ..."` in `text`; blocked panes with no answerable prompt (questions, multiple prompts, hidden characters, missing timestamp, or unsupported apps) carry `prompt: null`, `actions: []`, and `"{alias} on {worker} is waiting: answer it in its pane"`.

The change feed and snapshot (`/api/v1/changes`, `/api/v1/snapshot`) are M3. Until then, clients learn of changes from `/api/events`, which gains a `{"type": "run", "run": "<id>", "docket": "D-12", "revision": 4}` event, and re-read the run. Remote live state changes emit docket-scoped `{"type": "live", "dockets": ["D-12"]}` events, and prompt or reachability transitions emit `{"type": "docket", "docket": "D-12"}`.

### 9.3 Examples

Submit (fixture `api/success.json`):

```http
POST /api/v1/runs
x-wheelhouse: 1
content-type: application/json

{"v":1,"request_id":"d799ea38df6c4621924c0e6580551bf0","spec":{"v":1,"target":{"kind":"new_docket"},"role":{"kind":"agent"},"agent":{"app":"claude-code"},"prompt":{"text":"Fix the flaky retry test"},"workspace":{"kind":"folder","path":"/Users/you/git/api"},"placement":{"mode":"pin","worker":"5f0c2a9be1d84f7aa0c3e6d1b2f49a77"}}}
```

```http
HTTP/1.1 202 Accepted
location: /api/v1/runs/7c1e5a0b9d2f4e6a8b3c1d0e9f8a7b6c

{"run":{"run":"7c1e5a0b9d2f4e6a8b3c1d0e9f8a7b6c","alias":"D-57/r1","docket":"D-57","role":{"kind":"agent"},"spec_digest":"sha256:a4b08cf76bb7ac6416ee804bd00fe495fb8f5f01e58cab76627b818a7361949d","desired":"run","status":"queued","revision":1,"created_at":"2026-12-12T18:04:11.120Z","updated_at":"2026-12-12T18:04:11.120Z"},"request":{"id":"d799ea38df6c4621924c0e6580551bf0","replayed":false}}
```

Refused, held docket (fixture `api/denied.json`):

```http
HTTP/1.1 409 Conflict

{"error":{"code":"docket_held","message":"D-42 is on hold (waiting on the design review): resume it first.","retry":"after_change","correlation":"3fa9c210","docket":"D-42"}}
```

Stale cancel (fixture `api/stale.json`):

```http
POST /api/v1/runs/7c1e5a0b9d2f4e6a8b3c1d0e9f8a7b6c/commands
{"command_id":"0a1b2c3d4e5f60718293a4b5c6d7e8f9","action":"cancel","expected_revision":3}

HTTP/1.1 409 Conflict
{"error":{"code":"stale_revision","message":"D-57/r1 changed since revision 3: it's running now. Look again before canceling.","retry":"after_change","correlation":"77e0d1aa","revision":5,"run":"7c1e5a0b9d2f4e6a8b3c1d0e9f8a7b6c"}}
```

### 9.4 Status codes in one place

| Situation | Code |
| --- | --- |
| Accepted, whatever happens next (queued included) | 202 |
| Replay of an accepted request | 202 with `x-wh-replayed: true` |
| Malformed, duplicate field, bad ID, unknown version | 400 |
| Normalization refused, unknown required feature | 422 |
| No credentials | 401 |
| Not allowed (or 404 where existence is private) | 403 / 404 |
| Same request ID with another intent; docket closed, held or not writable; role busy; stale revision; already ended; binding managed; duplicate wrapper; label taken; a command the run's state doesn't take (`invalid_state`, M1-E r2) | 409 |
| A void launch, a token already claimed; cursor expired (M3) | 410 |
| Admission pressure | 429 with `retry_after_ms` |
| The runtime may have acted and the outcome isn't known yet | 502 `outcome_unknown` (only from the legacy start route and `until_bound` callers; v1 answers 202 and the run shows `uncertain`) |
| The control plane can't take writes | 503 |

### 9.5 CLI

| Command | Calls | Notes |
| --- | --- | --- |
| `wh run start [--codex\|--agy\|--pi] [--docket D-12] [-C DIR] [--title T] [--on WORKER \| --auto] [--request-id HEX] [--wait] [--json] [PROMPT \| -]` | `POST /api/v1/runs` | Prints `D-57/r1 queued (request d799ea38)`. `--wait` follows until bound. `wh start` keeps its own output and route. |
| `wh run ls [--docket D-12] [--all] [--json]` | `GET /api/v1/runs` | Live runs by default. |
| `wh run show RUN [--json]` | `GET /api/v1/runs/{run}` | `RUN` is an ID, an 8-hex prefix, or an alias (`D-57/r1`), resolved by asking the hub. |
| `wh run follow RUN [--json]` | `/api/events` and `GET /api/v1/runs/{run}` | Prints each status change until it ends. |
| `wh run cancel RUN [--reason TEXT] [--keep-pane]` | `POST …/commands` `cancel` | Reads the revision first. On `stale_revision`, shows the new state and asks again. |
| `wh run retry RUN [--supersede]` | `POST …/commands` `retry` | `--supersede` ends an uncertain or quarantined attempt as `superseded` first (A28). |
| `wh run resolve RUN --as lost\|canceled --reason TEXT` | `POST …/commands` `resolve` | Quarantined runs only, with stop or isolation proof (A27). |
| `wh run mark-lost RUN --reason TEXT` | `POST …/commands` `mark_lost` | An Unknown or Quarantined attempt, on the owner's word: it ends `lost`, with no new attempt (A28, V8). Its slot and any mutable workspace lock stay held until stop or absence proof (§4.6). The attention item's "Mark lost". |
| `wh workers ls [--json]`, `wh workers show WORKER [--json]` | `GET /api/v1/workers` | M1 lists the embedded worker (a basic placement has no worker of its own, N7). |
| `wh workers invite NAME [--projects 'captjt/*'] [--roles agent,reviewer] [--pool P] [--provider] [--ttl 15m]` | `POST /api/v1/workers/invites` | M2. Prints the code once, with the control key's fingerprint. |
| `wh workers drain\|undrain WORKER [--reason TEXT]`, `wh workers revoke WORKER --reason TEXT` | `POST /api/v1/workers/{w}/commands` | M2. |
| `wh worker enroll --server URL [--name mbp] [--code -]` | `POST /worker/v1/enroll` on the control plane | M2, on the worker machine (§10.3). It asks for the code with no echo; `--code -` reads it from stdin. The code never goes in argv (V14b). |
| `wh worker status [--json]`, `wh worker leave [--control ID] [--new-key]` | the local journal and link | M2. `--new-key` makes the worker a new key, a clone's remedy (§10.3, M2-A r2 N8). |

Exit codes for `wh run` and `wh workers`: **0** done (accepted, or for `follow`, ended `exited` or `completed`); **1** an error not listed here; **2** refused (4xx other than a stale revision); **3** uncertain: transport failure after sending, or `outcome_unknown`. It prints the request ID and the command that shows the run. **4** ended otherwise (`failed`, `lost`, `canceled`, `not_started`), from `follow`. `--json` prints the response body, or `{"error": ApiError}`, on stdout in every case. Shell completion lists live run aliases and worker labels (`src/complete.rs`).

### 9.6 The agent's `wh` by token (M2) [Yard 6]

A managed agent's `wh` reaches the control plane one of two ways, with the same routes:

- **Through its worker's local endpoint** (Macs): at `/activate` the worker sets `WH_SOCKET` to its own socket, `WH_RUN`, `WH_BINDING` and `WH_RUN_TOKEN_FILE` (a 0600 file in the run's 0700 directory); its values win over `Launch.env`'s, which may carry `WH_RUN` and `WH_BINDING` (M2-C, the lead's word on M2-A's Open 4). The local endpoint takes `/agent/v1/*` only from a process descended from the run's agent (the registered wrapper's pid, by the socket's peer credentials: `LOCAL_PEEREPID` on macOS, `SO_PEERCRED` on Linux), still the pane's foreground process. It forwards to the control plane over the worker's link, signed as the worker, with **the token of the launch that check found, which it mints itself**: never a token file or bearer the caller sent (V15, B1).
- **Directly, with the token** (a sandbox, or deckhand; M5): `Authorization: Bearer whrun1_…` on `https://<control>/agent/v1/*`. **V15 (B1):** only for a sandbox worker's run. A token for a run on a host worker is refused without that worker's signature, and `/agent/v1/hook` is a sandbox's alone (a host worker sends `Hook` events).

Routes under `/agent/v1/`, each needing its `AgentGrant`: `brief`, `recall`, `memory` (a proposal, never accepted by an agent, as `/api/memory/accept` refuses a pane today), `note`, `messages` (send), `messages/{n}/reply`, `messages/wait`, `artifacts` (attach), `images`, `hook`, `share`, `checks` (report only: `reported`, never `witnessed`). The token's docket and binding scope every one: the docket in a request body is ignored, never trusted (WH-FLEET §4). There's no route for approve, deny, pick, settings, pen, start, cancel or publish. A token is revoked when its binding's generation moves on or its attempt ends, and expires after 12 hours unless the worker renews it.

**V15 (M2-C r1), the token's reach:**

- **Messages (B3).** A token's `messages` reaches `me`, `@<its own docket>`, and the agents on its own docket by their address; anything else is refused ("this run's wh reaches its own docket and you; message other dockets from the Studio"). `reply` takes only a message to or from the token's binding, by its key (`binding:<hex>`), never by the address it shows. Local callers with no token are as before.
- **Memory (S4).** `recall` and `memory` use the run's repo: its Git workspace's, else what its worker read from the run's own folder and wrote into the body it signs. A caller's `repo` is never used; `id` finds only that repo's memories, and `all` is refused.
- **Revocation and renewal (B2).** A worker's revoke revokes its runs' tokens, and a token claimed before its worker's latest enrollment is refused and revoked. A token is renewed only by a request its worker signed while `active` or `draining` (an agent's request through it, or a claim again), never by a bare bearer.
- **Bodies (S5).** The token is checked from the headers before any of the body is read; `artifacts` reads up to `artifacts::MAX` as base64, `checks` 1 MiB, every other route 256 KiB.
- **What's reported (S1, S2).** A remote run's `check` entries and its hooks' entries (the claim, a prompt's note, a turn) carry `reported_by {worker, label}`, and `record::mark` reads any entry with it as **said**. A reported check never folds into the witnessed checks (fold version 7).
- **Extra sub-routes, behind their families' grants:** `GET /agent/v1/images/{digest}` (an image's bytes, only one of the docket's), `GET /agent/v1/share/{message}` and `POST /agent/v1/share/{message}/down` (the worker's watch of its preview; only a message the binding sent). The worker's own endpoint also answers `POST /agent/v1/share/stop` and `GET /agent/v1/checks/{run}` (only that run's). Any other path under `/agent/v1/` is 404.

## 10. Worker protocol for M2

### 10.1 Transport [decided here]

Worker-initiated HTTPS, request and response, with a bounded long poll. No WebSocket, no server-sent stream, no connection from the control plane to a worker **[Yard 3]**.

| Route (on the control plane) | Who | Body → reply |
| --- | --- | --- |
| `POST /worker/v1/enroll` | a new worker or provider, with an invite code | `Enroll` → `Enrolled` (§10.3) |
| `POST /worker/v1/register` | an enrolled principal, each new connection | `Register` → `Welcome` |
| `POST /worker/v1/exchange` | the same, in steady state | `ExchangeRequest` → `ExchangeResponse` |
| `GET /worker/v1/blobs/{digest}?attempt=<run>.<n>` | a worker, for an input or bundle its attempt names | bytes; 404 unless the attempt's Prepare named that digest |
| `PUT /worker/v1/blobs/{digest}?attempt=<run>.<n>&purpose=<p>` | a worker, for a receipt, artifact or return bundle | 201 once the bytes hash to the digest; ≤ 25 MiB (`artifacts::MAX`) |
| `POST /worker/v1/tokens/claim` | a worker, for an activation that asked for a token | **V15:** `{activation, generation, hash}` → `{token, expires_at, scope}`. Keyed by `(binding, generation)`: the same hash again is the same token, renewed; another hash is 410 `gone`; a generation other than the binding's is 409 `stale_revision` |

Every reply to `enroll`, `register`, `exchange` and `tokens/claim` is signed by the control plane (§10.2, S4), so a TLS-terminating gateway can't alter a `Launch`. A `register` reply's signature covers its whole body, as an exchange's does (V14a).

Where it listens: the control plane's tailnet listener (`tailnet::listen_addr`, 127.0.0.1:7501), published by `wh web --publish` at `https://<studio>.<tailnet>.ts.net:7500` (`src/tailnet.rs`). `/worker/v1/*` is outside `owner_only` (`src/server.rs:222`): a tagged node or a sandbox carries no `Tailscale-User-Login`. It's also exempt from `guard`'s same-site write check, as `/fleet/v1/` is (`src/server.rs:239–247`). Each request is authenticated by worker credentials instead (§10.2). The host-name check stays.

Why this shape:

- **No new dependency.** `axum` (no `ws` feature) and `reqwest` are already in `Cargo.toml`. deckhand is axum and rex-rs too.
- **Works through anything:** `tailscale serve`, a Kubernetes gateway, an HTTP proxy. A paused sandbox holds nothing open.
- **One request type to fault-inject.** Drop, delay, duplicate and reorder are all one request (T08).
- **Latency.** A host worker keeps one exchange waiting (`wait_ms` up to 10 s), so a command reaches it as soon as it's queued. That waiting exchange is also the heartbeat.

What's reused, and what's new:

| From | Reused | New |
| --- | --- | --- |
| `src/fleet/wire.rs` | The signed-request scheme: the lines a signature covers, the body's SHA-256, the 5-minute window (`WINDOW_MS`), `Seen` for replay, `Refusal::Skew` and `skew_words` for a clock off by more than the window | Its own domain line (`wh-worker-req/v1`); keys come from `exec_workers`, not the fleet roster |
| `src/fleet/api.rs` | `signed_at`'s structure: verify off the hub lock, recheck under it; `fs::seen_put` for writes across a restart; `Bad` with `skew_ms` | The `/worker/v1` routes and their principal |
| `src/fleet/store.rs` | `fleet_seen` for remembered requests | `exec_*` tables |
| `src/record/envelope.rs` | DSSE `Envelope::sign` and `verify` for receipts | The receipt payload type |
| `src/record/keys.rs` | Ed25519 keys and key IDs | The worker's and control's keys, outside the fleet roster |

What's not reused: the fleet's hub-to-hub routes and the roster. A worker isn't a hub, isn't on `F-0`, and can't read or write the record (I03, I08). `/fleet/v1/*` keeps serving paired hubs as it does.

### 10.2 Authentication

| Principal | Credential | Checked |
| --- | --- | --- |
| Host worker | Its Ed25519 key, made on the worker at enrollment. Headers `x-wh-worker: <worker id>`, `x-wh-time`, `x-wh-content-sha256: <hex sha256 of the body>` (V14g), `x-wh-sig` over `wh-worker-req/v1\n<control id>\n<worker id>\n<enrollment>\n<METHOD>\n<path and query>\n<x-wh-time>\n<hex sha256 of the body>`. | The key is `exec_workers.key` for that ID and enrollment, state `active` or `draining`; the time is within 5 minutes (replay only, as `wire::verify`); never seen before (`Seen`, and `fleet_seen` for POST and PUT). The signature is checked from the headers alone, the body named by `x-wh-content-sha256`, before the body is read and before the request takes any slot, rate token or replay entry; an unsigned request takes no upload slot. The body, once read, must hash to that header: if not, 400, and the request stays remembered as seen (V14g). A request over its worker's rate is refused before `fleet_seen` is written (M2-A r2, N6). Each worker has its own memory of requests and its own rate: one that floods gets 429 with `retry_after_ms`, and no other worker does. A final refusal is 401 with `"refusal": "revoked"` or `"not_enrolled"` beside `error`, and only that stops a worker's link for good; any other 401 registers again, with backoff and jitter. A worker that changed while its request was checked gets 503 with `retry_after_ms` (M2-A r1, Sec-2). Every non-2xx reply to `register`, `exchange` and `blobs` carries `x-wh-control-sig` over `wh-refusal/v1\n<control>\n<worker>\n<enrollment>\n<status>\n<hex sha256 of the body>\n<hex sha256 of the request's x-wh-sig value>`, the enrollment being the one the control plane holds for that worker (0 for none). Bound to the request, it can't be replayed onto another. The worker acts on a refusal's fields (`revoked`, `not_enrolled`, `retry_after_ms`, a 413) only when that checks against its pin; an unsigned or unchecked refusal is transient: it registers again with backoff and jitter, and never marks its pin stopped. It waits at most 60 s for any `retry_after_ms`. Enroll's 403 stays bare: there's no pin yet, and the worker stops nothing on it (V14e). |
| Provider | The same scheme with `x-wh-provider`, against `exec_providers.key`. | The same. |
| Sandbox worker | `Authorization: Bearer whsbx1.<base64url payload>.<base64url signature>`. The payload is `{v: 1, control, provider, sandbox, worker, boot, rk, exp}` (`rk`: lowercase hex SHA-256 of the UTF-8 string `ed25519:<hex>` sent in `CapacityReserved.receipt_key`, first 16 bytes, not raw key bytes, V26; `exp` in Unix seconds); the provider's key signs `wh-sandbox-cred/v1\n` followed by the payload bytes. Providers mint credentials with at most 10 minutes' life (V25). | The provider is `active` or `draining`; the signature verifies; `exp` is at most 600 s past the control plane's clock and hasn't passed by the control plane's clock with the same 5-minute (300 s) allowance, so no accepted credential works more than 15 minutes after the control plane first sees it (V25); `worker` equals the derived ID (§10.3); `rk` is a valid 32-hex fingerprint (a row with no key yet accepts any well-formed `rk` until `CapacityReserved` sets one) and, once the sandbox row has a key, equals the fingerprint of `exec_workers.key` (a mismatch gets final 401 `not_enrolled` when `rk` matches a retired key of this worker in `exec_worker_keys`, and a transient 401 otherwise so a new pod racing ahead of `CapacityReserved` retries with backoff, V26); the sandbox isn't gone. |
| Managed agent | A run token (§9.6). | `exec_tokens` by hash: not revoked, not expired, the generation current, its attempt not ended, its worker neither revoked nor enrolled again since the claim, and for a sandbox its provider not revoked (V25); signed by the binding's worker unless it's a sandbox's (V15). |
| The control plane, to a worker | TLS to the enrolled endpoint, and `Welcome.signature`: base64 of the `exec-control` key's Ed25519 signature over the lines `wh-welcome/v1\n<control>\n<authority>\n<principal kind>:<id>\n<enrollment>\n<session>\n<connection>\n<boot>`. `Enrolled` is signed the same way over `wh-enrolled/v1\n<control>\n<authority>\n<worker or provider id>\n<enrollment>\n<its key>\n<hex sha256 of the invite code exactly as the Enroll carried it>` (V14h: the code's hash binds the reply to its request). Every `exchange` and `tokens/claim` reply carries `x-wh-control-sig`: the same key's signature over `wh-exchange-resp/v1\n<control>\n<session>\n<lowercase hex SHA-256 of the exact body bytes>` (S4). A `register` reply carries it too, over `wh-register-resp/v1\n<control>\n<session>\n<lowercase hex SHA-256 of the exact body bytes>`, and the worker checks it before it acts on any verdict, ack, grant, tuning or feature; `Welcome.signature` stays (V14a). | The worker checks it against the fingerprint it pinned at enrollment, before acting on anything in the reply. A Welcome with another control ID, or an older authority generation, is refused; so is a reply whose signature doesn't check. |

Secrets never go in argv, logs, events or the record. `runtime::redact_secrets` learns the `whinv1_`, `whrun1_` and `whsbx1.` prefixes. For its expiry sweep of `fleet_seen`, M2-A adds `CREATE INDEX IF NOT EXISTS fleet_seen_at ON fleet_seen(at)` (S6).

### 10.3 Enrollment

**A Mac, or any host with a person present (M2).**

1. On the Studio: `wh workers invite mbp --projects 'captjt/*'`. The control plane stores the code's hash in `exec_invites` and prints, once:
   `whinv1_<43 base64url chars>.<32 hex: the control key's fingerprint, the first 16 bytes of the SHA-256 of its public key>` (V14b), the endpoint URL, and an expiry (15 minutes).
2. On the MacBook Pro: `wh worker enroll --server https://studio.<tailnet>.ts.net:7500`, which asks for the code with no echo (`--code -` reads it from stdin; it never goes in argv, V14b). The worker makes its key, then sends
   `POST /worker/v1/enroll {v: 1, code, kind: "host", key: "ed25519:…", label: "mbp", capabilities}`.
3. The control plane, under the hub lock: the code's hash is in `exec_invites`, unused, unexpired → mark it used, insert `exec_workers` (`enrollment: 1`, the invite's grant), append `exec_audit`. Reply `Enrolled {control, authority, worker, enrollment, grant, control_key}`, signed with the control key.
4. The worker checks the signature against the fingerprint in the code, over the hash of the code it sent (V14h), pins the control ID, key and endpoint in `wj_meta`, then registers (§10.4). It refuses, pinning nothing (V14h):
   - before sending, a code whose fingerprint is its own hub's control key, so the code isn't spent;
   - an `Enrolled` whose lines name another code;
   - an `Enrolled` at or below the enrollment already pinned for that control plane and key;
   - a control ID already pinned with another key, until `wh worker leave` for it. The code was spent and made a worker row there, so it says to `wh workers revoke` that row on the control plane.

A used, expired or unknown code is 403 with nothing more said. Enrollment is independent of fleet pairing (`wh fleet add`) and of `rex hosts` (WH-FLEET §5).

**A provider (designed now, built after M5) [Yard 5].** Enrolled once, the same way, with `kind: "provider"`: a person runs `wh workers invite yard --provider` and gives the code to the Yard controller's configuration. From then on the provider mints credentials for its own sandboxes (§10.2). No person reads a code per pod. A revoked provider re-enrolls only with a new key (reusing a revoked provider's key is refused).

**A sandbox's credentials (S5, V25, V26).** The provider hands each sandbox incarnation two things through one channel: a Kubernetes Secret, mounted at `/run/wh/` and written by the Yard controller. The Secret is per incarnation, or the old pod is confirmed deleted before the new incarnation's Secret is written (V26). It holds `credential`, the current `whsbx1` bearer (at most 10 minutes' life, §10.2, V25, carrying `rk` = the first 16 bytes of SHA-256 over the UTF-8 string `ed25519:<hex>` of that incarnation's `receipt_key`, V26), and `receipt.seed`, the sandbox's own Ed25519 receipt key. A provider mints or refreshes `whsbx1` only for the pod that holds that sandbox incarnation's receipt key, never by looking up a sandbox name's current key (V26). The controller rewrites `credential` every 5 minutes, and before the pod starts on every wake, so a woken sandbox never starts with an expired one. deckhand rereads the file before each exchange. If it's older than 8 minutes (a controller that's behind), deckhand asks for a fresh one through the Yard gateway (`POST /deckhand/v1/credential`, which wakes nothing since the sandbox is awake); the gateway requires proof of possession of `receipt.seed` (a signature over a challenge) and sets `rk` from that proved key (V26). The receipt key is made when the sandbox is created and kept across pauses. Its public half is registered with the control plane in `CapacityReserved.receipt_key` and kept as that sandbox worker's `exec_workers.key`; A19 verifies receipts against it, and once the sandbox row has a key, V26 requires every `whsbx1` request (`register`, `exchange`, `blobs`, `tokens/claim`) to match its `rk` fingerprint (a row with no key yet accepts any well-formed `rk` until `CapacityReserved` sets one; a mismatch against a retired key in `exec_worker_keys` gets a final 401 `not_enrolled`, while an unseen key gets a transient 401 so a new pod ahead of `CapacityReserved` retries with backoff). A recreated sandbox gets a new receipt key. Revoking a provider refuses its credentials at once, revokes its sandbox workers (whose attempts move through A22 and unbound offers through A3), revokes their run tokens, and queues `ReleaseSandbox` for its sandboxes (V25).

**A sandbox worker.** Never enrolls itself. Its ID is derived, so a replaced pod (Yard's pause and resume) is the same worker and never counts as new capacity:

```text
worker_id = first 16 bytes of SHA-256("wh-sandbox-worker/v1\n" || <provider id, 32 hex> || "\n" || <sandbox id>)
```

At `CapacityReserved` (A2), or at its first `register` if that comes first, the control plane upserts its `exec_workers` row (`kind: sandbox`, `trust: sandbox`, the pool's grant). `exec_workers_sandbox` keeps it to one row. Register-before-reserve creates a new sandbox row only while that provider's sandbox rows with no attempt number fewer than its unbound offers; until a sandbox's row exists, its requests charge only the provider's rate bucket and keep no per-name `seen` entry. An owner's `wh workers revoke` on a sandbox row sticks permanently regardless of any new receipt key, so the provider must pick a new sandbox name. When a sandbox registers, the control plane accepts only the row's current `enrollment` or `0` (a fresh pod asking for its current enrollment) and refuses any other non-zero enrollment with a final `401 not_enrolled`, preventing a stale incarnation from superseding a recreated sandbox's session; the signed `Welcome.header.principal` returns the row's authoritative `enrollment`, which the sandbox adopts for its exchanges and receipts from then on.

**Rotation and re-enrollment.** A new key under the same worker ID raises `enrollment`. The old key, sessions and in-flight commands die with it. Attempts the old enrollment held go to Unknown until the new one's inventory reconciles them (T07).

**A cloned worker (M2-A r2, N8).** Two machines with one worker key are quarantined (`duplicate_worker`). The remedy: `wh workers revoke` it on the control plane, then on each machine `wh worker leave --new-key`, which makes that machine a new worker key, and enroll each with an invite of its own. `--new-key` is refused while another control plane is still pinned (its enrollment names the old key), and while this hub's own runs are live there (their receipts are signed with it). This hub's own control plane takes the new key at once.

### 10.4 Register, Welcome and inventory

1. The worker sends `Register` with a full `Inventory` and its `Cursors`. At most 8 registers are processed at once; the 9th gets **429** with `retry_after_ms` and jitter (WH-FLEET §5's eight concurrent cold handshakes).
2. The control plane, off the lock: authenticate. Under the lock, in one transaction:
   - Negotiate: `minor = min(theirs.max, ours.max)` if `≥ max(theirs.min, ours.min)`, else **400** `unsupported_version`. Features: the intersection. A worker missing a feature some run needs is ineligible for that run, visibly (`missing_tool`, `unsupported_mode`).
   - `connection += 1`, a new `session_id`, the new `boot_id`. An older session's exchanges are refused from now on (**401**). A control plane's restart ends every session too: what it keeps in memory for one (events held past a hole, the last inventory, its health) went with its boot. So the next exchange is a 401 that isn't final, and the worker registers again, its inventory in full (M2-A r4).
   - Runtime instances: each `RuntimeCap::instance` (Rex's `host_id`) goes into `exec_runtimes` for this worker. A runtime whose `boot` (`instance_id`) differs from the last one seen restarted: its attempts are reconciled as §8.6 says, and later inventories carry the new `boot` (B5). One that another live worker holds is a **duplicate**: that runtime is quarantined for both (no offers, attempts on it `Inspect`) until an owner revokes one (T07, I06).
   - Reconcile every attempt the control plane has on this worker against the inventory, by the §8.6 table: `Continue` when the binding is live with its correlation and generation under complete coverage; `Inspect` when coverage is partial; `Stop` when it was canceled or superseded meanwhile; `Void` for an offer or reservation the control plane no longer holds. A new boot voids unused offers (A3).
   - `acks`: `exec_cursors.committed` per stream the worker reported.
3. `Welcome` goes back with the verdicts, the grant, the tuning, and its signature. For a sandbox worker, `Register` matches on the derived worker ID and `whsbx1` credential and accepts only the row's current `enrollment` or `0` ("a fresh pod, tell me"), refusing any other non-zero enrollment with a final `401 not_enrolled`; `Welcome.header.principal` carries the row's authoritative `enrollment` for the sandbox's subsequent exchanges and receipts.
4. After that, inventory travels as deltas on `exchange` (`base` = the last revision). A delta whose `base` isn't the control plane's last → `snapshot_wanted: true`, and the worker sends a full one. Freshness is the receiver's monotonic time since the last exchange; nothing orders by the worker's clock (WH-FLEET §5).

### 10.5 Sequences, acknowledgments and replay

**Exchange semantics (S4).**

- A new exchange from the same session supersedes the one waiting: the waiting one is answered at once, empty but for acks.
- A command journaled in `wj_commands` is accepted; that's what `ack_commands` says. Its execution is asynchronous, and its effects come back as events.
- Order is per attempt: commands for one attempt run in `cmd_seq` order; commands for different attempts may interleave.
- A `Cancel` for an attempt the worker hasn't seen leaves a fence (`wj_fences`), and its later `Offer` is declined (`canceled_by_owner`).
- Lanes order streams, never events within one: a stream's events in an exchange are a contiguous run by `seq`.

**Commands (control plane → worker).** `cmd_seq` grows by one per principal and enrollment, never reused, across sessions and boots (`exec_outbox`). A new enrollment starts at `cmd_seq` 1, and so does its `principal` event stream at `seq` 1, on both sides; the worker's journal keeps them per control plane and enrollment. Attempt streams stay per attempt: an attempt a rotated worker's inventory still holds continues its stream. An old enrollment's pending commands are void (V14c). **Within one enrollment the sequence stays contiguous (V16):** a pending row is never set `void`, since the worker's `ack_commands` (its highest contiguous journaled `cmd_seq`) would never pass the hole, and every later command would stay pending. A command that must not run any more is rewritten in place, keeping its `cmd_seq` and `command_id`, as a harmless one: the no-op is `ReleaseOffer {offer, attempt}` (§10.6), which a worker acknowledges and ignores when it holds no such offer. A3w's Offer and Prepare are the case (§18.8). What may still set `void`: a `CommandRejected` (the worker journaled it, so its ack covers it), a revoke (the revoked principal's sequence ends with its `Revoke`; enrolled again, the old stream is archived and the new one starts at 1), and V14c's archive (the old enrollment's sequence, never the live one). Every exchange returns all unacked commands for that principal, in lane order, up to the limits. The worker applies them in `cmd_seq` order, journals each in `wj_commands`, and sends `ack_commands` = its highest contiguous journaled `cmd_seq`. A command seen before (`command_id` in `wj_commands`) isn't applied again: its first disposition stands. A command whose deadline passed when it arrives is rejected (`expired`). On an ack the control plane marks rows `acked`.

**Events (worker → control plane).** Each stream (`attempt:<run>.<n>`, or `principal`) has its own `seq` from 1 with no gaps. The worker journals the event's exact bytes and digest before sending (`wj_events`) and resends everything unacked on each exchange. The control plane, per stream:

| Arrives | Does |
| --- | --- |
| `seq = committed + 1`, digest matches its bytes | Admit (§5.4 #4), cursor +1 |
| `seq ≤ committed`, same digest as stored | Duplicate: nothing changes; the cursor is answered again |
| `seq ≤ committed`, another digest | **Conflict**: stored `conflict`, that stream stops, the attempt goes to Quarantined (A26) unless it's already Ended, which it stays; reason `stream_conflict` |
| `seq > committed + 1` | Held in memory, at most 64 per stream; `need {stream, from_seq: committed + 1}`. Never acknowledged across a hole |
| For an attempt that isn't its run's current one | Stored with `late`, never advances anything |

**The lost-acknowledgment example** (WH-FLEET §6), as these rules play it: the worker has acks through 12, journals 13 (`Ended`, a receipt), sends it; the control plane commits 13, the receipt and the run's end; the reply is lost. On reconnect `Register.cursors.written` says 13 and `Welcome.acks` says 13: the worker marks 13 acked. If it resends 13 first, the same digest returns cursor 13, with no second result, notification or checker run. Different bytes stop the stream. A missing 12 holds 13 until 12 arrives. A newer attempt's win makes 13 `late`. W08 tests all four across a real database restart.

**Trimming.** A worker drops an event's bytes only after the ack is committed in its journal. The control plane keeps `exec_events.bytes` through M2; compaction that keeps only digests is M3 (§21.6): **(M3)** after `execution.events_keep` an event keeps its digest and loses its bytes, after `execution.events_drop` its row goes and its stream gets a floor, and a resend at or below the floor is acknowledged and admits nothing (`below_floor`).

### 10.6 Commands and what each one does

| Command | Lane | Worker does | Replies with | Notes |
| --- | --- | --- | --- | --- |
| `Offer` | run | Decide locally and atomically (§5.4 #3a): slots counting unmanaged agents, the workspace lock, its own grant and capabilities, the TTL | `Reserved` or `Declined` | The same offer again returns its first disposition (`wj_commands`) |
| `Prepare` | run | Folder: check it exists and is inside the worker's allowed roots. Git: `LocalClone` (fetch, verify `head`, a new worktree) or `Bundle` (GET the blob, verify its digest, `git bundle verify`, clone or fetch from it, as deckhand's `repos.rs` does; no credentials). Inputs: GET each blob, verify, write into the run's directory | `Preparing` (renews the lease), `Prepared` or `PrepareFailed` | Never a path from another machine without local validation (WH-FLEET §8) |
| `Bind` | run | §8.3 step 1 | `Bound`, `NotCreated`, `CreateUncertain`, later `Registered` | |
| `Activate` | control | §8.3 steps 4 and 5 | `Started`, `ActivationRefused`, `ExecFailed` | Delayed past its TTL, or after a newer generation: refused |
| `Deliver` | input | §8.5 | `Delivered` | Never queued for later if the binding isn't live: `Stale` at once |
| `Answer` | input | §9.2's answer (M2-D): read the prompt again now and press its key only if it's the one named (its digest), at the binding's current generation, the only prompt waiting, from an agent whose keys Wheelhouse knows. The nonce, then the prompt, journaled before the key. Refused once `ttl_ms` passed since `issued_at_ms` | `Delivered` under the nonce: `Delivered` (confirmed), `Stale`, `Refused` (unavailable), `Uncertain` | Once per nonce and once per prompt. Never kept for a worker that's away: the control plane answers `unavailable`, and rewrites one its worker didn't take in time to generation 0, so it can only come back `Stale` |
| `Inspect` | control | Answer from the journal and a fresh inventory, with coverage | an inventory snapshot, then events for anything it settles | Resolves uncertainty only on positive evidence |
| `Cancel` | control | Fence: an unconsumed activation for that attempt is refused from now on; for an attempt not seen yet, a `wj_fences` row declines its later Offer (S4). Then stop the agent (close the pane, or with `close_pane: false`, interrupt and release it), release the workspace by policy | `Stopped` | Cancel is never a success (WH-FLEET §5) |
| `ReleaseOffer` | run | Release an unused reservation for that offer, if any | `Declined {reason: offer_expired}` | Only unused capacity; a launched attempt ignores it. **It's the outbox's no-op (V16):** a pending command rewritten in place takes its body, and a worker that holds no such offer journals it, acknowledges it and does nothing (§10.5) |
| `Drain`, `Undrain` | control | Stop (or resume) taking offers; existing work goes on | `Drained {active}` | |
| `Revoke` | control | Stop taking offers, close the session, mark its pin stopped (through the pin it came over only); keep the journal for an owner to inspect | none. A worker's waiting exchange is answered 200, signed, with the `Revoke`; a revoked provider's next exchange (waiting or not) gets one signed 200 carrying its pending `ReleaseSandbox` commands followed by `Revoke`; subsequent requests get the signed final 401 (V14f) | Live attempts go Unknown at the control plane (A22); ones not yet bound end `not_started` (A3) |
| `Settle` | control | The control plane ended the attempt itself (the tracker's release of an embedded attempt, A19t, B1): free its reservation and lock, keep the workspace by policy, send nothing more for it | none | Embedded only in M1 and M2 |
| (no command) | | The registered wrapper's process is gone, an activation expired unconsumed, or the wrapper missed its register deadline (V4): fence the launch (V6), close the pane with proof | `WrapperGone` | A12 (B4) |
| `ReserveCapacity`, `Wake`, `ReleaseSandbox` | run, control, run | Provider only (§10.9) | `Capacity*`, `Sandbox*` | |

**Code out [Yard 7].** A worker that changed commits (Build, M4) uploads a `ReturnBundle` with `PUT /worker/v1/blobs` and names it in its receipt's `outputs`. Only the control plane's publisher pushes. No worker gets GitHub credentials, and a Mac worker's own credentials are never used to publish for the fleet.

### 10.7 Run tokens and the run-scoped endpoint (M2)

1. With `Launch.token: true`, the worker, after consuming the activation, mints the secret (§3.12, V15) and calls `POST /worker/v1/tokens/claim {activation, generation, hash}` with its SHA-256. It writes the secret to `<run dir>/token` (0600) and puts its path in `WH_RUN_TOKEN_FILE`. The control plane stores only the hash. **V15 (S6):** a claim is keyed by `(binding, generation)`, and the same hash again is the same token (a reply lost on its way is harmless; a worker renews a live run's token this way). After a rebound (A29) the worker claims a new token for the new generation, and the old one is refused. The token file goes when its launch ends or stops, and at the worker's boot for every launch that isn't live (S7).
2. The worker's local endpoint (`/agent/v1/*` on `WH_SOCKET`) forwards to the control plane with **its launch's own token**, over HTTPS, signed as the worker too: the agent's request is the agent's, and it came through this worker. A hook that reaches the hub without the token (a Rex restore lost the pane's variables, §11) becomes the same event only from a process in that pane, under its foreground process (`Worker::remote_hook`, S3). A hook from an agent the pane's agent runs (a `claude -p` from a tool) is left alone: it never ends the run.
3. **On a host worker the agent runs as the owner's own user.** It can read every run's token file, the worker's key and the hub's socket. These checks keep an agent to the `wh` it was given; they can't contain a hostile one. Only a separate user or a sandbox (M5) can.
4. Hooks: the agent's hooks call `wh hook`, which reaches `WH_SOCKET` (or, after a Rex restore lost it, the legacy hub's socket, which routes it to the worker by the partition set, §11). The local endpoint turns each hook into a `Hook` event on the attempt's stream. The control plane applies it through `control::live::hook`, keyed by binding (B6): the `claim`, `turn` and prompt `note` entries `agents::hook` would write, without the remote block ever entering `core.agents.by_block`.
5. `wh share` resolves to the executing worker's loopback service (WH-FLEET §9 step 4); `wh check` runs on the worker that holds the checkout, and its result is `reported`.

### 10.8 Lanes, limits and timeouts

Lanes are served in order: **control** (Cancel, Activate, Inspect, Drain, Revoke), **input** (Deliver), **run** (Offer, Prepare, Bind; durable run events), **telemetry** (inventory deltas, capacity; the newest replaces the rest). An exchange reply fills control first and never leaves out a control command for lack of room. A worker sends events in the same order. Blobs travel on their own requests and never block an exchange.

Backpressure: a full worker outbox stops new reservations (`Declined {disk_low}`) before storage runs out, and keeps control and terminal events flowing. A control plane over its admission limit answers **429** to new runs and to `register`, never to an exchange carrying control-lane traffic.

| Setting | Initial value | Where |
| --- | --- | --- |
| Exchange wait (heartbeat) | 10 s, with up to 2 s of jitter | `Tuning.max_wait_ms` |
| Stale after | 30 s with no exchange (three missed) | `Tuning.stale_after_ms`; observation `unreachable` |
| Unused offer | 30 s on the worker's monotonic clock | `offer_ttl_ms` |
| Preparation lease | 120 s, renewed by `Preparing` | `prepare_lease_ms` |
| Activation | 60 s from receipt | `activation_ttl_ms` |
| Wrapper registration | 60 s from `Bound`, then the launch is fenced and its pane closed (`wrapper_timeout`) | `execution.register_deadline`, a worker setting; §8.3 (V4) |
| Wrapper waiting for activation | 120 s, then exit 75 | §8.3 |
| Delivery waiting for Ready | 90 s for an initial prompt, the caller's `wait_ms` otherwise | §8.5 |
| Concurrent registers | 8 | §10.4 |
| Per exchange | 256 events, 64 KiB each, 1 MiB body | `Tuning` |
| Out-of-order buffer | 64 events per stream | §10.5 |
| Request clock window | 5 min (`wire::WINDOW_MS`) | §10.2 |
| Sandbox credential | at most 15 min | §10.2 |
| Run token | 12 h, renewed while the binding lives | §9.6 |
| Starting with no admitted progress | 10 min, then a reconciliation; quarantined (`stalled`) if it can't settle it | `execution.starting_stall`, a control-plane setting; §4.6 (V8) |
| Unknown | 30 min, the same | `execution.unknown_stall`; §4.6 (V8) |
| Invite | 15 min | §10.3 |

An active process has no reassignment deadline. None of these timeouts ends an attempt by itself (A3, A22). The stall settings only move an attempt where a person sees it (A33, V8); the register deadline ends one only after the worker proves the pane closed (V4).

### 10.9 Provider pools (contract only) [Yard 1, 2, 5]

A provider is one enrolled principal speaking the same `register` and `exchange`. Its `Register` lists `PoolOffer`s instead of capabilities. Its streams carry the `Capacity*` and `Sandbox*` events.

| Step | Control plane | Provider | Sandbox worker (deckhand) |
| --- | --- | --- | --- |
| Reserve | A1 makes the attempt; `ReserveCapacity {offer, pool, affinity_key: docket}` | Finds or claims the docket's sandbox (Yard: resume if paused, claim from the warm pool) | |
| Queue | Attempt stays Offered with observation `unknown {provider_queued}`; the offer's TTL renews while `CapacityQueued` keeps coming | `CapacityQueued {position}` | |
| Reserved | A2 with the sandbox's derived worker ID (refused via A3 with a **counted** requeue, `ReleaseOffer`, and — only when that sandbox is idle with no live attempt — `ReleaseSandbox {keep_volume: false, reason: "sandbox_refused"}` if the sandbox row is `revoked` or `quarantined` after the upsert; a busy quarantined sandbox stays intact for inspection). Until the sandbox registers or exchanges after A2, capped at `execution.sandbox_start_after` (default 600 s), A3w judges the attempt by the provider's link (or a `revoked`/`quarantined` sandbox row at once); after the sandbox checks in or the allowance elapses, A3w judges by the sandbox's own link, counting quiet time from the later of its last exchange and A2 (including a `Stopping` attempt, which ends `canceled`). When `execution.sandbox_start_after` runs out without the sandbox ever checking in, A3w ends the attempt with `sandbox_start_timeout` (not `withdrawn`, shown in `wh run show` as "sandbox never started") and the requeue is **counted** against `MAX_REQUEUES` so a broken pool ends the run instead of cycling | `CapacityReserved {sandbox, worker, receipt_key}`, and writes the sandbox's Secret: its credential and receipt key (§10.3, S5). On receiving `ReleaseSandbox` with `reason: "sandbox_refused"`, the provider must pick a new sandbox name for that docket on subsequent reservations | Starts, `register`s with the credential |
| Prepare, Bind, Activate | As for a host, addressed to the sandbox worker; code as `Bundle` only | | Clones from the bundle, creates with the idempotency key, `DeliveryGate` activation |
| Pause | A16 on `SandboxSuspended` | Idle pause (pod deleted, volume kept) | Stops exchanging (paused) |
| Wake | `Wake {sandbox}` when a command or a person needs it | Resumes the pod | New boot: `register`, inventory, A17 or A17w |
| End | A19 or A21; `ReleaseSandbox {keep_volume}` follows the docket's state after A19's status rule runs: an ordinary docket closes (`done`) when its last run ends, releasing its sandbox volume (`keep_volume: false`) at once; Review and Build dockets stay open, keeping their volumes (`keep_volume: true`). Any status change closing (`done`) or dropping (`dropped`) a docket (whether committed locally or arriving by replication) queues `ReleaseSandbox {keep_volume: false}` idempotently (at most once per reservation, swept by the scheduler's periodic pass as well as local commits) for every idle sandbox whose latest attempt affinity is that docket | Pauses or deletes it | |

A provider may also send events for its sandboxes on their behalf (Yard step 4's merged stream, not M5): it puts them on the sandbox's stream with that sandbox's sequence, signed as itself, and the control plane admits them only for sandboxes it owns. Never two senders for one stream at once: the provider claims a stream with `Register` for that sandbox, or the sandbox does, not both. Until Yard step 4 builds that claim, M5 refuses and drops provider-sent events on a sandbox's attempt stream. A provider treats a signed final `401 {"refusal": "revoked"}` as "release every sandbox" (so even if the one signed 200 carrying `ReleaseSandbox` and `Revoke` is lost in flight, the provider still tears down all of its sandboxes).

## 11. Q1: one driver on the MacBook Pro

During M2 the laptop's legacy hub holds its `D-` dockets and observes its own Rex, and its new worker must drive panes in that same Rex for the Studio.

**Decision: the worker runs inside the MacBook Pro's existing `wh serve`, as its embedded worker, linked both to the laptop's own control plane and to the Studio's** (§16 Q5, S9).

- **Two control planes, one authority each (S9).** The laptop's embedded control plane stays the authority for the dockets it writes (its `D-` dockets, with the pen here), and places those runs only onto its own worker. The Studio is the control plane for everything else, and for everything new. This follows D3: in-flight laptop dockets finish where they are. Setting `execution.control = "https://studio…:7500"` adds the Studio link; it doesn't replace the local one, so nothing is orphaned.
- **One worker, two links (S9).** The laptop's worker takes offers from both control links. Its journal arbitrates between them: every journal row names its control plane (§5.3), and slots and workspace locks are counted across both, so neither control plane can over-book the Mac.
- **Routing a start made on the laptop (S9).** If the target is a docket this hub writes (`Core::writable`: a `D-` docket with the pen here), the start goes to the local control plane. Anything else goes to the Studio: a new docket, an `S-` docket, or a docket whose pen is the Studio's. The laptop's hub forwards it to the Studio's `POST /api/v1/runs` over the tailnet as the owner, with the same request ID, and relays the answer. So a new docket started from the laptop is an `S-` docket.
- **What the laptop's clients show (S9).** Its own dockets and runs, as today. The Studio's runs placed on this Mac, from the worker journal, labeled "on the Studio". `wh run show` and `wh run cancel` go to the run's own control plane: a run this hub has, locally; any other ID, at the Studio.
- **One process, one Rex follower.** The hub's `runtime::rex::follow` feeds both the legacy agent tracker and the worker's inventory (`Observe`, §8.1). One driver per Rex holds by construction. The laptop's Herdr terminals, if it has any, stay the legacy hub's alone (Rex only, §1).
- **Partition by binding (B6).** A pane the worker holds for the Studio is the worker's alone. The worker keeps `worker::Partition`, an in-memory set of those blocks, never a journal read under the hub lock. `agents::hook` checks it first, and so does every pane-keyed legacy route: `/api/hook`, `/api/join`, `/api/leave`, `/api/panes/name`, `/api/whoami`, `send_to`, and the approve and pick paths. `agents::reconcile_one` skips such a pane (§7.3). The legacy hub never types into it, and its input comes only through `Deliver` from the Studio.
- **Hooks.** A managed pane's `WH_SOCKET` names the worker's local endpoint, so its hooks reach the worker, which sends them to the Studio as `Hook` events. After a Rex restore the pane's environment may have lost `WH_RUN` and `WH_SOCKET`, and its hooks then reach the legacy hub's socket. The partition set routes them to the worker; they never open a docket (B6). An unmanaged pane's hooks reach the legacy hub as now.
- **The Studio doesn't follow the laptop's Rex** as a basic host. Enrollment records the laptop's runtime instance (`host_id`) in `exec_runtimes`, and the Studio's `runtime::rex::follow_hosts` (`src/runtime/rex.rs:837`) skips it, the way it skips a paired peer's servers (`link.foreign`, `fleet_servers`). A basic `rex:` start on it is refused (S10).
- **Pairing and enrollment don't depend on each other.** If the Macs are paired, the pen and replication go on as today for `D-` and `S-` dockets.

**Alternative: a separate `wh worker serve` process** on the laptop, with its own rex-rs connection, and the legacy hub told to ignore the worker's panes (by session label or a shared exclusion list). Simpler code boundaries, and it's what a Linux host or pod runs anyway. But two processes observe one Rex, and a classification bug or a stale exclusion list lets both act on a pane: the "two drivers" WH-FLEET §9 refuses. Keep it for worker-only machines.

**Decided** (the lead, 2026-12-12, §16 Q5): the laptop keeps one `wh serve` with both roles through M2. Jordan is told and can override.

## 12. k8s readiness check (D4)

Walked against one headless, ephemeral Linux pod running Rex and deckhand (Yard's sandbox), with no person present.

| Contract | Pod's view | Verdict |
| --- | --- | --- |
| `src/execution/` | `serde`, `serde_json`, `sha2`: all build on Linux and in deckhand | OK |
| Enrollment | The provider is enrolled once; the pod gets a minted credential, no invite, no person (§10.3) | OK |
| Identity across pod replacement | Derived worker ID from provider and sandbox; new boot ID; `exec_workers_sandbox` keeps one row | OK: never counted twice |
| Transport | Outbound HTTPS from the pod (through Yard's egress proxy and the tailnet or gateway), no listener on the pod | OK; the egress allowlist must name the control plane's host |
| Auth | Bearer credential, ≤ 15 min, refreshed from the provider | OK |
| Code in | `CodeSource::Bundle` only for `TrustClass::Sandbox`; no local clone cache assumed | OK |
| Code out | `ReturnBundle`, published by the control plane | OK |
| Workspace modes | `Folder` refused for sandbox trust (no registered folders) | OK |
| Activation | `DeliveryGate` with Rex's `idempotency_key` and the journal on the volume | OK |
| Journal | On the sandbox's volume, kept across pauses (deckhand's `tasks/` today) | OK; a deleted volume is a lost worker: attempts reconcile to Lost or NotStarted |
| Suspend | `AttemptPhase::Suspended`, observation `suspended`, `Wake` | OK |
| `wh` inside | Run token by bearer (§9.6), `/agent/v1/*` | OK |
| Capabilities | `os: linux`, `ephemeral: true`, `RuntimeCap` for Rex | OK |
| Readiness classifier | deckhand's `classify` is the contract's (§3.9) | OK |

What would block a pod today, and who owns it:

1. **`wh` isn't qualified on Linux.** Its service install is LaunchAgents only (`src/service.rs:47–55`), `power.rs` gates its macOS parts with `cfg(target_os)`, and no CI builds it for Linux. A pod doesn't need `wh`: deckhand implements the protocol. If a pod ever runs `wh worker serve`, M5 must build and test that path on Linux first. **Owner:** M5's design.
2. **Rex CLI assumptions.** `src/runtime/rex.rs` finds `rex` on PATH or `WH_REX`; a pod uses rex-rs on Rex's socket. `RexAdapter`'s Api backend covers it (§8.7); M3 makes it the default.
3. **The tailnet listener is the only remote door.** `/worker/v1` on `tailnet::listen_addr` needs the pod on the tailnet or a gateway that forwards to it. Yard's plan has both (its "Next" section, Phase 3). **Owner:** the Yard integration.
4. **`mark()` and evidence.** A sandbox's checks are `reported` forever until a trusted runner repeats them. Fine, and intended.
5. **Clock.** Sandbox credentials use wall-clock expiry. A pod with a badly wrong clock is refused with `Refusal::Skew`'s message. Acceptable: pods have NTP.

None of these changes an M1 or M2 type, table or message.

## 13. Yard: Wheelhouse steps 2–4 on these contracts

Yard plan §11's steps, read against what this document freezes. Step 1 (sandboxes as basic Rex hosts) is today's path, `Placement::Basic`. Step 5 (Build and Review in sandboxes) is M4 plus step 3.

| Yard step | What it asked for | Where it lands in Fleet v2 | What's left to build |
| --- | --- | --- | --- |
| **2. Yard as a sandbox provider** | New docket offers "Run in a Yard sandbox" with a template. The hub calls the Yard API, waits for Ready, starts the agent through its Rex host path. Done pauses or deletes the sandbox. | A provider principal (`ProviderIdentity`, `exec_providers`), enrolled once (§10.3). Its templates are pools (`PoolOffer`, `Capacity::Elastic`). "Run in a Yard sandbox" is `Placement::Pool {pool: "yard:<template>"}`. "Wait for Ready" is the attempt going Offered → Reserved → Starting on the provider's `CapacityReserved` and the sandbox worker's `register`. The agent starts through the sandbox worker's `Bind` and `Activate`, not the hub's Rex host path, so the hub never follows the sandbox **[Yard 3]**. Done is `ReleaseSandbox {keep_volume}`. | The Yard controller speaking `register` and `exchange` as a provider; the scheduler's Elastic branch (M3+); clients' pool picker. |
| **3. `wh` inside sandboxes** | A docket-scoped token minted per sandbox; sandboxed agents can brief, send, attach and remember, never approve or change Settings. The hub needs a token path for `tag:yard-sandbox`. | `RunScope` and run tokens (§3.12, §9.6), scoped to run, docket, role, binding and expiry, with `AgentGrant`s that exclude approve and Settings. `/agent/v1/*` takes `Authorization: Bearer whrun1_…` directly, outside `owner_only`, which is the token path a tagged node needs. | Issue tokens to sandbox attempts (`Launch.token`), and deckhand writing the token file. Built with M2's token work; only the issuing to sandboxes waits. |
| **4. Yard as a runtime adapter (one merged event stream)** | deckhand holds the only connection to its Rex; the controller serves one stream for every sandbox; Wheelhouse follows that instead of N hosts. | There is no follower to replace: workers and providers push. Each sandbox worker's attempt streams, or the provider sending them on the sandboxes' behalf (§10.9), are the merged stream, admitted by `exchange` with per-stream sequences and acks. Inventory and coverage come from `RuntimeInventory`, not a hub-held follower, so an idle sandbox can pause. | deckhand emitting `EventBody` from program status and its `Input` classifier; the provider aggregating if hundreds of sandboxes make per-sandbox exchanges costly. |

What Fleet v2 changes in Yard's plan: step 2 no longer starts agents "through the Rex host path it already has" (that would hold a follower to each sandbox and keep it awake). It goes through the worker protocol from the start. Yard's own task API (`POST /v1/tasks`, `{repo, ref, agent, prompt, template, docket}`) maps onto `ReserveCapacity` plus `Prepare` (repo and ref as a bundle), `Bind` and `Activate` (agent and prompt), with the attempt as the task ID, so a retry is idempotent on both sides. Per V26 (§10.3), the Yard controller and gateway must mint `whsbx1` credentials per sandbox incarnation key (using a per-incarnation Secret or confirming the old pod deleted before writing the new Secret, and requiring a signed challenge proving possession of `receipt.seed` on `POST /deckhand/v1/credential`), never by looking up the sandbox name's current key.

## 14. Fixtures and tests

### 14.1 The fixture set

`tests/fixtures/execution/v1/`, landed with this document and read by nothing yet. M1-A's first test decodes every one into the §3 types and checks every digest and signature. The keys come from fixed test seeds named in each file (M1's embedded worker: bytes 0 to 31; the enrolled laptop: bytes 32 to 63; the Studio's control key: 32 bytes of 7; the Mac's own hub's `exec-control` key, for a `control_observed` receipt: bytes 64 to 95, V9). The `api/` files are M1 on one Mac (`D-` dockets) except `queued.json`; the `wire/` files are M2 on the Studio (`S-` dockets) with the laptop enrolled. They were checked with `ed25519-compact`, the crate `src/record/keys.rs` uses.

| File | What it pins | Proves |
| --- | --- | --- |
| `digest-vectors.json` | Normalization of a legacy start body and of a loosely spelled spec; canonical bytes; digests; five refusals | T04 |
| `api/success.json` | Submit → 202 → Running: rows (the columns that matter; the attempt with its `offer_id`, V9), binding, the four record entries, one runtime create | T04, T05 (happy path) |
| `api/denied.json` | Held, closed, not writable, role busy, missing: the codes, zero creates, no rows, no entries; the legacy route's 400 | T01, I04 |
| `api/queued.json` | A pin to an unreachable worker: 202 `queued` with its reason, no attempt | T09 (placement refusal is visible), T06 (pre) |
| `api/stale.json` | A cancel against an old revision: 409 with the current one, nothing changed | T12 |
| `api/replayed.json` | Same ID same intent: 202, same bytes, `x-wh-replayed`; same ID other intent: 409; concurrent duplicates: one run | T04, I05 |
| `api/canceled.json` | Cancel in queue (R2, M1); cancel of an embedded attempt after activation, ended by the tracker with an `observed_exit` receipt (A20, A19t, B1); cancel of a remote attempt with a late success receipt (A20, A20b, A21, §4.4, M2); cancel after a result (409) | T12 |
| `api/unknown.json` | A lost create reply: Unknown, the wrapper's registration proves creation, reconciled with no second create; the legacy route's 502 | T03, T05 |
| `wire/register-welcome.json` | A reconnect with a new boot and a live attempt: Register, the signed Welcome, `continue`, the cursors | T07, J1 step 4 |
| `wire/exchange.json` | Offer → Reserved → Prepare → Prepared → Bind → Bound, Registered → Activate → Started as exchanges, with each command's expected revision, each reply's exact bytes and its `x-wh-control-sig` (S4; the Activate reply's `Launch.env` in `BTreeMap` order, re-signed, M1-A r1); the local endpoint's register, activate and exec; a duplicate wrapper refused | T08, T09, T21 |
| `wire/lost-ack.json` | WH-FLEET §6's four branches with exact bytes and a signed receipt | T04, T05, T08 |
| `record.json` | Every run milestone's entry shape, including a reported one and its marks | I09, §6 |
| `api/not-admitted.json` | V9: a journal at `exec: admitting` (T05's `exec.admitting`), the attempt Unknown with prior Starting, and `NotAdmitted` ending it through A12 (V3); the wrapper-alive variant takes A23a | T05, V3 |
| `api/basic.json` | V9: a basic `rex:` start whose create is unknown (A31u), adopted by its label (A31a, V1), then ended by the tracker with a `control_observed` receipt signed by the hub's `exec-control` key | T03, V1 |
| `api/stalled.json` | V9: an attempt Unknown past `unknown_stall`, a reconciliation that can't settle it, A33 (`stalled`), its attention item; a pen move's note; `mark_lost` (A28) | V8 |
| `api/pen-away.json` | V9: a tracker release while the docket's pen is away: the control rows commit, two `exec_record_outbox` rows, drained in order on the pen's return | V2 |

M1-B adds the three store fixtures of §5.7. Nothing else is frozen here: a package that needs another shape adds a fixture in the same directory, and a change to an existing one needs a revision of this document.

### 14.2 Test plan by package

| Package | Tests | T-IDs |
| --- | --- | --- |
| M1-A types | Decode every fixture; digest vectors; the generated transition test over every `(phase, event, actor)` and every value of the facts the guards read: each row taken exactly when its guard passes, no two guards passing for one input (V7); the same for the run edges, `begin` and `blocks_pen(phase, kind)` (M1-A r1); the import-whitelist test for `src/execution/` | T04 (digest), T12 (cancel edges) |
| M1-B control store | `Store::write` commits all or nothing (extend `a_batch_that_crashes_partway_leaves_nothing`); every partial unique index refuses its second row (one active attempt per run, one live run per role instance, one writer per workspace, one admitted receipt, one live binding per pane, one activation per binding); accept replay and conflict, including two threads racing one request ID; the pen still refuses inside `Tx::append_folded`; migration from the three store fixtures; `every_table_is_classed`; the agent cores over `Tx` (S1): a release and A19t in one commit, a join and A32 in one commit; `never_work` ignores run milestones (S7); a run that ends while its docket's pen is away commits its rows and queues its entries in `exec_record_outbox`, and the pen's return drains them in order before `settle`, with one `release` (V2); a refused event's `exec_events.reason` (V7) | T04, T05, T19 (old stores) |
| M1-C worker core | Rex only: no Herdr adapter or parity tests (§1). Journal transactions and the `wj_lock` index; the wrapper against `scripts/fake-rex` with a new world flag `exec_argv: true` (a new pane runs its argv with `REX_BLOCK` set, so the wrapper really registers) and `drop_create_reply: true`; duplicate wrapper; activation expiry on the monotonic clock; a wrapper killed after registering, and a Rex restore that leaves a shell, each end Starting through `WrapperGone` (B4); §8.6's recovery table row by row, at boot and on a changed `instance_id` (B4, B5); a fake-rex world with no wrapper record stays `Unknown` (B5); the wrapper's record is cleared before exec and `Pane::app()` ignores `app: "wh"` (N4); `WrapperGone` fences the activation before it looks, and never closes a consumed one (N5); the pid and `owner` read through the new mirror fields (N5); `/exec` is idempotent, and a 5xx sends the wrapper back to `/activate` for the same `Launch` (N1); a wrapper that never registers (fake-rex runs a shell instead) is fenced, its pane closed, and `WrapperGone {wrapper_timeout}` sent after `register_deadline` (V4); a fence and a consume racing on one launch: exactly one wins, and a void launch's wrapper gets 410 (V6); §8.5's delivery rules (port deckhand's `classify` tests: ready, placeholder, draft, dismissable upsell, trust dialog, sign-in, busy) | T02 (via M0's coverage), T03, T05, T06 (local), T21 |
| M1-D dispatcher and surfaces | Every surface in §7.2 goes through `submit` (a test double counts calls); the legacy start route's 200, 400 and 502 shapes; `wh join` never creates (zero creates in fake-rex's world); Review and Build launches still pass `scripts/review-e2e.sh` and `scripts/build-e2e.sh`; Herdr starts and Herdr Review and Build take the legacy path untouched (no new Herdr tests; a Herdr-only step in a mixed suite that breaks is removed, D8); `agents::reconcile_one` doesn't adopt a pending binding; a pen move waits for a starting run; **a `SessionStart` and a `UserPromptSubmit` sent before `Started` is admitted leave one docket** (B2); the tracker's release ends the attempt once, with one `release` (B1); `/clear`, a resume of another session, `wh leave` and a second `wh join` each end the attempt with their reason, and the pane moves as today (B3); Review and Build record one claim and an attached run (S2); a basic `rex:` start on an enrolled Rex is refused (S10); a queued run whose pen left is held `pen_away` (S8); a cancel with `keep_pane` ends a tracker-owned attempt in its own commit, and one with `close_pane` of an attached run closes the pane after the commit (N3); `/exec` on a held docket starts anyway with a note, and on a docket whose pen left refuses (N1); an exec failure ends through A19t `failed` (N10); `wh join` and `wh leave` from a Herdr terminal, and any start, join or leave on a shared docket, make no run (N7, N9); attached Review and Build panes are tracked at boot and judged only after the follower's first complete read, and a gone one ends through A19t then (V5); an Unknown basic attempt whose pane the tracker adopts by its label goes Running through A31a, with its claim (V1); a Starting attempt with no progress for `starting_stall` gets one reconciliation, then A33 (`stalled`), its attention item, and a pen move past it that writes the note; `mark_lost` ends it `lost` (V8) | T01, T04, T12, T17 (shared dockets untouched), T21 |
| M1-E owner API and CLI | Each endpoint against the `api/` fixtures, byte for byte where the fixture gives bytes; CLI exit codes 0 to 4; JSON output; completion of aliases | T04, T12, T16 (CLI part) |
| M1-F qualification | **T05 kill matrix** below; T04 concurrency (100 identical submits in parallel: one run); T12 cancel at every phase; **P01**: local p95 from `wh start` to its HTTP 200, measured the same way in both builds (S7), `3cea05b` against the M1 head, 50 starts each on fake-rex and 10 on real Rex, with `src/bench.rs`; a new suite `runs` in `scripts/e2e.sh` | T04, T05, T12, P01 |

**T05 kill points** (M1). Each is a named fault point, compiled only under `cfg(any(test, feature = "faults"))`, that aborts the process (`WH_FAULT=<name>`). After a restart the state must match the right-hand column.

| Kill after | Recovered state |
| --- | --- |
| `accept.commit` (before the reply) | The run exists; replaying the request ID returns it; no runtime call yet |
| `dispatch.commit` | Offer in the outbox; the worker gets it on boot |
| `reserve.journal` (before `Reserved` is sent) | Reservation held; `Reserved` resent; no second reservation. **M1 (one process, M1-F, lead):** the new boot declines the reservation (A3 `new_boot`), and the run is placed again on attempt 2, with one pane and nothing on the record. The M2 reading, where only the control plane dies, is the row as written. |
| `launch.intent` (before the create call) | §8.6 row 2: `NotCreated` under complete coverage, then a new spawn |
| `launch.created` (before the receipt is journaled) | §8.6 row 1: found by correlation, `Created`; no second pane |
| `wrapper.registered` | The wrapper registers again; nothing launched twice |
| `activate.issued` (control committed, worker not told) | The Activate is resent from the outbox; consumed once |
| `activate.consumed` (before the wrapper hears) | The wrapper's next poll gets the same Launch (consumption is idempotent for that wrapper's correlation); never a second activation |
| `exec.admitting` (after the journal says `admitting`, before A11 commits) | The wrapper is alive and retries (`/activate`, then `/exec`): the idempotent admission commits A11 once. With the wrapper gone: `NotAdmitted`, A12. Never Starting forever (N1, N11) |
| `exec.admitted` (after A11 commits, before `exec: started` and the 200) | The wrapper's retried `/exec` gets 200 at once (already Running for this binding); one `claim` on the record (N1, N11) |
| `tracker.release` (before its commit) | Nothing was written; the grace runs again after the restart and releases once, with one `release` and one `run ended`. After the commit: `Settle` is resent from the outbox (N11) |
| `admit.commit` (before the ack) | The lost-ack branch: duplicate, same cursor, no second `release`. **M1 (one process, M1-F, lead):** the new boot declines the reservation (A3 `new_boot`), and the run is placed again on attempt 2, with one pane and nothing on the record. The M2 reading, where only the control plane dies, is the row as written. |

M2 packages and their T-IDs are in §15.2. J1 steps 1 to 4 run with two scratch hubs on stand-ins first (`WH_STATE`, `WH_SOCKET`, `WH_HTTP`, `WH_TAILNET` per hub, `scripts/fake-rex` per hub), then on the two real Macs, recorded as separate results ("passed with stand-ins" and "qualified on hardware", WH-FLEET §15).

## 15. Work breakdown

Each package is sized for one agent and owns its files. Shared files get one owner each: `src/main.rs` and the `router()` in `src/server.rs` belong to M1-E, and other packages send it the lines they need. The lead owns this document and the fixtures.

### 15.1 M1

| Package | Scope | Owns | Needs | Runs alongside |
| --- | --- | --- | --- | --- |
| **M1-A · Execution types** (W01) | `src/execution/` exactly as §3, the digest, `transition.rs` and its generated test, fixture decoding | `src/execution/` | this document | nothing: it's first, and small |
| **M1-B · Control store** (W03) | `Store::write`, `Tx`, `Core::commit`, `Signer` with all it carries, `append_staged` (§5.5, S1); `src/control/store.rs` (DDL, queries); accept (§5.4 #1) and admit (#4, #5) transactions, with `started_embedded` for the `/exec` handler (B2); replay; the agent cores over `Tx` (`release_as`, `release_only`, `claim_in`, `join`) and A19t (S1, B1); `Envelope::sign_as` and `verify_as`; table classes and the `docs/fleet.md` rows; migration fixtures; `exec_record_outbox`, queueing on `pen_away`, and its drain on a pen's return and at boot (V2); `exec_attempts.kind` (M1-A r1); `exec_attempts.held` and releasing a marked-lost attempt's slot and lock on stop or absence proof (V8) | `src/store.rs`, `src/hub.rs` (the append path only), `src/control/{store,accept,admit,agent_tx,record_outbox}.rs`, `src/fleet/follow.rs` (the drain's call before `settle`), `src/record/envelope.rs` (the two functions), `src/fleet/tables.rs`, `docs/fleet.md` (its table) | M1-A | M1-C |
| **M1-C · Worker core** (W04 local, Rex only) | `src/worker/`: `worker::boot` before `agents::load` (N8), journal, launch, the wrapper (`wh __activate`, its OSC 7501 record and clearing it, B5, N4), `Pane::app()` ignoring `wh` and the new `mirror::Pane` pid and `mirror::Record` owner fields (N4, N5), the local endpoint's handlers (`/exec` calling M1-B's `started_embedded`, B2), recovery at boot and on a Rex restart (B4, B5), `WrapperGone`, the register deadline (V4) and the launch fence (V6), `worker::reconcile_one` for the stall pass (V8), `ReceiptSigner`, safe delivery, the readiness classifier; `worker::rex::RexAdapter` with its Cli backend (§8.7); fake-rex's `exec_argv` and `drop_create_reply` | `src/worker/`, `scripts/fake-rex`, `src/mirror.rs` (those two structs' new fields and `Pane::app`), `src/main.rs` (the `worker::boot` call, sent to M1-E's owner) | M1-A, M0 merged | M1-B |
| **M1-D · Dispatcher and surfaces** (W07, smaller after S2; built as two packages, M1-D1 and M1-D2, below the table) | `src/control/dispatch.rs`, `src/scheduler/` (pin, embedded-only auto, basic with S10, the S8 hold); `start::start` as an adapter, with its Herdr and shared-docket branches kept as `start::legacy` (N9); the start, join and leave handlers; `agents.rs` switched to M1-B's cores, `hook` and `load` checking bindings first (B2), `/clear`, resume, leave and join ending attempts (B3), cancels with `keep_pane` or `close_pane` (N3), `never_work` (S7), Herdr and shared-docket joins and leaves left legacy (N7, N9); Review's and Build's attached runs in their claim's commit, with their launches unchanged (S2); `load` tracking attached panes without judging them (V5); the tracker's A31a adoption (V1); `control::liveness::sweep` and A33 (V8); `pen::movable`, and the pen move's note for a quarantined attempt (V8) | `src/control/{dispatch,liveness}.rs`, `src/scheduler/`, `src/start.rs`, `src/agents.rs`, `src/review/rounds.rs` (its `adopt`), `src/build/steps.rs` (`open_role`'s claim), `src/fleet/pen.rs`, the start, join and leave handlers in `src/server.rs` | M1-B, M1-C | M1-E |
| **M1-E · Owner API and CLI** | `/api/v1/runs*`, `/api/v1/workers` (read), the `run` event; `wh run` (`mark-lost` included, V8), `wh workers ls\|show`; completions; timeline labels for `what: run`; the quarantined attempt's attention item (V8); `wh doctor`'s list of queued record entries (V2) | `src/control/api.rs`, `src/main.rs`, `src/server.rs` `router()`, `src/complete.rs`, `src/diffs.rs`, `src/evidence.rs` (`attention`), `src/doctor.rs` | M1-B (it can start against the fixtures once M1-A lands) | M1-D |
| **M1-F · Qualification** | Fault points and the T05 matrix, T04 concurrency, T12 matrix, P01, the `runs` e2e suite | `src/fault.rs` (new, test-only), `scripts/runs-e2e.sh`, `scripts/e2e.sh` (registration) | M1-D, M1-E | |

**M1-D's split (the lead, at integration).** M1-D runs as two packages side by side:
- **M1-D1 · Dispatcher and the embedded link:** `src/control/{dispatch,embedded,normalize}.rs`, `src/scheduler/`, `src/start.rs`, the start handler. It covers `submit` and `until_bound`, placement, `worker::Admit` and the embedded `ControlLink`, the start adapter with `start::legacy`, basic placement, cancels (N3), the forced move's cancel (A20), and normalization. `src/control/normalize.rs` had no owner before.
- **M1-D2 · Tracker, attached runs and liveness:** `src/agents.rs`, `src/control/liveness.rs`, Review's `adopt`, Build's `open_role` claim, `src/fleet/pen.rs`, and the join and leave handlers. It covers the tracker on M1-B's cores, bindings first, joins and leaves, attached runs, V5, V1 (A31a), V8, and the pen.

Order: A, then B and C together, then D1, D2 and E together, then F. M1 adds no UI beyond the run milestones' compact lines in the timeline and `wh show` (S7).

### 15.2 M2

| Package | Scope | Owns | Needs | Proves |
| --- | --- | --- | --- | --- |
| **M2-A · Transport and enrollment** (W08 core) | `/worker/v1/*`; signed and bearer auth; invites and `enroll`; `register` and `Welcome`; `exchange`, cursors, lanes, limits; `ControlLink::Remote`; reply signatures and the exchange semantics (S4); the `fleet_seen.at` index (S6); the `owner_only` and `guard` exemptions; `wh workers invite\|drain\|undrain\|revoke`, `wh worker enroll\|status\|leave`; secret redaction | `src/control/{worker_api,enroll}.rs`, `src/worker/link.rs`, `src/server.rs` (exemptions) | M1 | T07, T08, P03 (on stand-ins) |
| **M2-B · The laptop's worker** (§11) | `execution.control` setting, adding the Studio link beside the local control plane (S9); the worker's arbitration across both links and the routing of the laptop's starts (S9); `worker::Partition` and its checks in `agents::hook` and the pane-keyed routes (B6); the Studio's `follow_hosts` skipping enrolled runtime instances; `RexAdapter`'s Api backend for create (§16 Q2) | `src/worker/`, `src/settings/` (the keys), `src/runtime/rex.rs` (`follow_hosts` skip), `Cargo.toml` (rex-rs) | M2-A | T02 (remote), T21, J1 step 4 |
| **M2-C · Run-scoped `wh`** (W09) | Run tokens and their claim; `/agent/v1/*`; the local endpoint's proxy; `control::live` (per-binding state) and `Hook` events through `control::live::hook` (B6); brief, recall, send, reply, wait, attach, images, checks (reported), share | `src/control/agent_api.rs`, `src/worker/local.rs`, `src/client.rs` (token file) | M2-A | T10 |
| **M2-D · Live input by binding** | `Deliver`; `/api/v1/bindings/*/deliveries` and `answer`; `approve.rs` revalidation through the worker; the composer's `@agent` by binding | `src/approve.rs`, `src/worker/deliver.rs`, `send_to` in `src/server.rs` | M2-A, M1-C's delivery rules | T11 |
| **M2-E · Web and phone** | Run and worker views (alias, placement, `uncertain`, `suspended`, `unreachable`), reading `control::live` for remote bindings (B6), an invite flow, a binding's live prompt answered from the phone. The Mac app may trail to M3 | `web/src/` | M1-E | T16 (web and phone part) |
| **M2-F · Two-Mac qualification** | J1 steps 1 to 4 both ways; lid close and reconcile; T09 to T11 on the real Macs; a two-hub stand-in suite | `scripts/fleet-v2-e2e.sh` | all of M2 | J1, T09, T10, T11 |

M2-B, M2-C and M2-D can run side by side once M2-A lands.

### 15.3 M3

The contract is §17 to §24, §27 and §28's M3 rows, and §29.1 to §29.3. **Every file M3 touches has one owner** (M3r1-B4), in the table after this one; a package that needs a line in another's file sends it to the owner. A package with new routes serves them from its own module's `routes()` (`control::placement`, `control::changes`, `control::pools`), and M3-F merges each into `router()` with one line.

| Package | Scope | Needs | Runs alongside | Proves |
| --- | --- | --- | --- | --- |
| **M3-A · Types, storage, views and settings** (W05, W10 pre) | §28.2's and §28.3's M3 additions; `src/execution/placement.rs` (§18.10), `feed.rs` (§21.2) and `views.rs` (§23.2), with their builders in `control::views` (M3r1-B4); A3w and A6r in `transition.rs` and §4.2, `counted` in `run_step` (§27); `migrate_m3` and its call, every M3 table, column, index and trigger (§18.12, §19.5, §21.5–§21.7), and the store's column plumbing (`RunRow`, `insert_run`, `put_run_moved`, the allocation helpers and `held`); `Store::changed`, the store-instance check and `Store::restore_from`, the bulk flag in `insert_ordered_batch`; the worker's capabilities (`repos`, `modes`, `local_clone`, `Limits.slots`, `disk_free_mb`); `Clock` (§18.14); table classes; §18.13's settings; decoding `m3/` | this document; M2-A merged (A21u, `Core.workers`) | nothing: it's first | T22 and T08 (pre: the rows, triggers and fixtures) |
| **M3-B · Scheduler, dispatch and run edges** (W05) | §18 but §18.11's worker side: eligibility (row 0 included), rank, fairness, permits, explain and preview (`src/scheduler/`); the pass with `Facts`, held dockets, locked keys, `commit_plan`'s recheck, the fast path, A3w at the start of the pass (`control::dispatch`); the retry placed by the pass, `Dispatch::place` removed (M3r1-S1), A28 supersede holding allocations; R1's new columns (`control::accept`); R4 counted or not, `queue_seq` kept, A16 releasing only the slot and A17 charging it again, the receipt-by-enrollment check (`control::admit`); the folder rule, the project key and replays across the upgrade (`control::normalize`); §3.8's workspace keys in `place_in`; `Prepare.source = LocalClone`; the placement routes | M3-A | M3-C, M3-D, M3-E, M3-I | T06, T22, P02 with M3-Q |
| **M3-I · Isolated Git workspaces** (W06 core) | §18.11's worker side: `Prepare` from a `LocalClone`, per-clone serialized fetches, release on every end, the sweeper (M3r1-S15) | M3-A | M3-B, M3-C, M3-D, M3-E | T09 (clean Git) |
| **M3-C · Rex adapter on rex-rs** (§8.8, §22) | The dependency and the three bumps (§22.1); `RexBackend::Api` and every operation (§22.2); choosing and falling back (§22.3); the local follower on rex-rs (§22.4); the key's resend rule (§22.5); MockServer tests | M3-A | M3-B, M3-D, M3-E, M3-I | T02, T03, T21; P01 on the Api backend with M3-Q |
| **M3-D · Change feed and compaction** (W10 core) | `/api/v1/snapshot`, `/api/v1/changes`, the `changes` hint (§21.2–§21.4, §21.8); feed and event-store compaction (§21.5, §21.6) | M3-A | M3-B, M3-C, M3-E, M3-I | T08, T16 (feed) |
| **M3-E · Pools, grants, rotation and links** (W08 rest) | §19 but the provider routes (M5): host pools and their routes, grant changes and `ExchangeResponse.grant` (applied before commands), grant declines uncounted, invites naming pools and labels, rotation by invite on both sides with `exec_worker_keys` and `worker.seed.next`; the register limit and its `retry_after_ms` (§20.1); `Links` on the `Clock`, `exec_workers.obs_quality` written on transitions; a revoke releasing held allocations (M3r1-S7); `control::embedded`'s grant, `rekeyed` and re-register (M3-C's line) | M3-A; M2-A merged | M3-B, M3-C, M3-D, M3-I | T07 (rotation, drain, revoke), T09 (pools) |
| **M3-F · Owner API, CLI, admission and operations** (W10, W18 core) | The owner routes on `control::views` (§23.2), `RunState`'s additions; run admission limits (§20); every §23.1 command, `wh store restore`; `wh doctor`'s fleet checks (§23.3); `wh worker status` (§23.4); fleet attention items; a mark-lost on a revoked worker releasing (M3r1-S7); merging the route modules | M3-A; M3-B, M3-D and M3-E's route modules (it can start on the fixtures) | M3-G, M3-H | T08 (admission), T16 (CLI) |
| **M3-G · Web and phone** (W11) | §24.1 and §24.2: the picker and its preview, the explanation, workers with grant and rotate, pools, fleet attention; `RunBook` on the feed (§21.8) | M3-F (it can start on the fixtures) | M3-H, M3-Q | T16, T09 |
| **M3-H · Mac app** (W12) | §24.3: M2's runs, run detail, workers and attention, from the feed, with typed models decoding the fixtures; M3's explanation read-only | M3-D, M3-F | M3-G, M3-Q | T16 (Mac) |
| **M3-Q · Qualification** | §29.3: the simulator on `FakeClock`, T06, T07, T08, T22, P02, P03 (simulated), P01 again on the Api backend, the `placement` e2e suite, M3's kill points | all of M3 | | T06, T07, T08, T22, P02, P03, P01 |

**Who owns each file M3 touches (M3r1-B4):**

| File | Owner | Lines others send |
| --- | --- | --- |
| `src/execution/` (all), `src/execution/fixtures.rs` | M3-A | |
| `src/clock.rs` (new) | M3-A | |
| `src/control/store.rs`, `src/control/views.rs` (new, with `LinkSource`'s signature, §23.2) | M3-A | queries a package needs go in its own module, not here; M3-E implements `LinkSource` in `worker_api.rs` (r2-N6) |
| `src/store.rs` | M3-A | |
| `src/fleet/tables.rs`, `docs/fleet.md` (its table) | M3-A | |
| `src/settings/registry.rs` (`execution.*`) | M3-A | |
| `src/worker/link.rs` (capabilities, limits, disk) | M3-A | |
| `src/scheduler/` (with `fixtures.rs`, test-only) | M3-B | |
| `src/control/liveness.rs` (r2-N6) | M3-B | |
| `src/control/api.rs`: the `Dispatch` trait and the retry and supersede call sites (r2-N6) | M3-B, landing before M3-F's changes to the file | |
| `src/control/dispatch.rs`, `normalize.rs`, `placement.rs` (new), `accept.rs`, `admit.rs` | M3-B | M3-D: the event floor's check (§21.6); M3-E: the receipt check by enrollment (§18.12) |
| `src/worker/workspace.rs` (new), `src/worker/commands.rs` | M3-I | M3-E: the Offer's grant declines |
| `Cargo.toml`, `Cargo.lock`, `src/worker/rex.rs`, `src/runtime/rex.rs` | M3-C | |
| `src/control/changes.rs` (new), `src/control/compact.rs` (new) | M3-D | |
| `src/control/pools.rs` (new), `enroll.rs`, `worker_api.rs`, `embedded.rs`, `src/worker/remote.rs`, `src/worker/rotate.rs` (new), `src/worker/signer.rs` (r2-N6) | M3-E | M3-C: `embedded`'s re-register on a backend switch |
| `src/control/api.rs` (the rest), `src/control/admission.rs` (new), `src/runs_cli.rs`, `src/main.rs`, `src/server.rs` (`router()`), `src/complete.rs`, `src/doctor.rs`, `src/evidence.rs` (`attention`), `src/hub.rs` (`Shared.admission`), `src/worker/status.rs` (new), `src/start.rs` (the legacy 429, §20.3, r2-N6) | M3-F | each package: its `routes()` and accessors; M3-A: `Core.clock` in `hub.rs` and `mod clock` in `main.rs`, landing first (r2-N6) |
| `web/src/` | M3-G | |
| `mac/Sources/Wheelhouse/` | M3-H | |
| `src/control/sim.rs` (new), `src/fault.rs` (M3's points), `scripts/placement-e2e.sh` (new), `scripts/e2e.sh`, `scripts/p01-real-rex.sh` | M3-Q | |

**Each package declares its own new modules** in their parent `mod.rs` (or `main.rs`'s list), in the commit that adds them: a `mod` line is never sent to another package (r2-N6).

Order: M3-A; then M3-B, M3-C, M3-D, M3-E and M3-I together; then M3-F; then M3-G and M3-H together; then M3-Q. M3 ships to the two Macs once M3-Q passes on the integrated head; the Mac app's placement picker may follow in M4 (§24.3).

### 15.4 M4

The contract is §25 to §27, §28's M4 rows and §29.4. Jordan's answers #23 and #24 (§31) settle what was **Blocked**, so nothing blocks a package. **Every file M4 touches has one owner** (M4r1-S12), in the table after this one.

| Package | Scope | Needs | Runs alongside | Proves |
| --- | --- | --- | --- | --- |
| **M4-A · Types, storage and hooks** (W13 pre) | `src/execution/effect.rs` (§25.3, `Lookup` included); `Checkpoint`, `FileChange`, `Excluded`, `ResultSpec` (§26.5, §26.6); protocol minor 1 (§28.1); §28.2's and §28.3's M4 additions; `EffectId`; A3b and A19t's outcomes (§27); `migrate_m4` (`exec_effects`, `exec_lineages`, `exec_checkpoints`, `exec_results`, `finish_requested_at`, `wj_results`, their feed triggers) and the `engine` migration's helper; the hook registry (`control::hooks`, M4r1-S12); table classes; decoding `m4/` | M3 merged | nothing | T13, T15 (pre) |
| **M4-B · Publisher and effect ledger** (W13) | §25: `control::role::intake` and the refusal of `wh review on` and `wh build resume` (`controllers`); the publisher's loop, lookups (`control::publisher::lookup`), the absence rules, the status table, push mechanics from a verified bundle, order, generation and task joins, restore (E13), kill switch, durable hooks; `control::effects` (the table, `propose`, `authorize` with chains, `invalidate`, `settled`, `retry`, routes); the grep test (`#[ignore]`); fake-gh's commands and fault flags (below) | M4-A | M4-C, M4-F | T15, T14 (provider side), T20 (provider half) |
| **M4-C · Workspaces, results and checkpoints** (W06) | §26.3 to §26.6: inputs and their purposes, `blind` clones, full and thin bundles (`control::bundles`, A3b), the writable lineage and its states, cutting, verifying (with the recomputed tree) and restoring checkpoints, moves with preview, `accept_loss` and `restore_from_branch`, `ReleaseLineage`, the blob routes and quotas, result markers, versions and admission, `finish`, A19 and A19t outcomes, A19t's wait for results, `Settle` beyond the embedded worker, `Refresh` | M4-A | M4-B, M4-F | T13 |
| **M4-F · Checks: reported and repeated** (W13) | §26.7: `RunChecks` in a scratch worktree on the worker, `ChecksReported` with its generation, `check-report` entries, the control plane's repeat | M4-A | M4-B, M4-C | T10, T15 (the repeat opens its gate) |
| **M4-D · Review through the dispatcher** (W14) | §26.1 to §26.3, §26.6, §26.8 for Review: `engine`, reviewers and the checker as runs, inputs at `.tmp/inputs/`, `/agent/v1`'s blind refusals, results, `Refresh` and deltas, checker-only refresh, `finish`, proposals at preview and posting through effects, `review::on_effect`, the legacy path renamed `legacy_run` | M4-B, M4-C | M4-E, M4-G | T14 |
| **M4-E · Build through the dispatcher** (W15) | §26.1, §26.2, §26.5, §26.9 for Build: `engine`, roles as runs on the lineage, the checker from the bundle, checks through M4-F, the gates as approvals of whole chains, push, PR, reviewers and address effects, `build::on_effect`, §25.9's actions, the legacy path renamed `legacy_open_pr` and `legacy_push` | M4-B, M4-C, M4-F | M4-D, M4-G | T15, T13 (Build's handoff), T12 |
| **M4-G · Owner API, CLI and attention** | §28.4's M4 routes merged, `wh effect`, `wh lineage`, `RunState.results`, `wh doctor`'s effect line, every effect attention item (§25.6, M4r1-S12) and evidence's report words (from M4-F) | M4-B, M4-C (it can start on the fixtures) | M4-D, M4-E, M4-H | T16 (CLI) |
| **M4-H · Web, phone and Mac** | Effects (list, detail, authorize, deny, retry, resolve), lineages (preview and move, restore from a branch), results on a run's detail, Review's and Build's runs; the Mac app's M3 placement picker | M4-G | M4-Q | T16 |
| **M4-Q · Qualification** | §29.4: T13, T14, T15 and T20's provider half end to end on stand-ins, M4's kill points; un-ignores the grep test | all of M4 | | T13, T14, T15, T20 (provider half) |

**Who owns each file M4 touches (M4r1-S12):**

| File | Owner | Lines others send |
| --- | --- | --- |
| `src/execution/`, `src/execution/fixtures.rs`, `src/control/store.rs` (schema), `src/control/hooks.rs` (new), `src/control/views.rs` (M4's views: `EffectView`'s and `LineageView`'s builders, `RunState.results`), `src/store.rs` (`migrate_m4`'s call), `src/fleet/tables.rs`, `docs/fleet.md`, `src/settings/registry.rs` (M4 keys) | M4-A (r2-N6) | |
| `src/control/publisher/` (new, `lookup` included), `src/control/effects.rs` (new), `src/control/role.rs` (new), `src/fleet/controllers.rs` (the refusal), `scripts/fake-gh` | M4-B | |
| `src/worker/workspace.rs`, `results.rs` (new), `checkpoint.rs` (new), `journal.rs` (`wj_results`, r2-N6), `commands.rs`, `remote.rs` (their M4 parts: restore, `Refresh`, `RunChecks` routing, `Finish`, `ReleaseLineage`, the new events), `src/agents.rs` (A19t's wait), `src/control/{results,checkpoints,bundles,lineages}.rs` (new), `dispatch.rs`, `admit.rs`, `agent_tx.rs`, `worker_api.rs` (all blob routes) | M4-C | M4-F: `worker::checks::run`, called from `commands.rs` |
| `src/worker/checks.rs` (new), `src/control/checks.rs` (new), `src/checks.rs` | M4-F | |
| `src/review/`, `src/control/agent_api.rs` (blind refusals), `scripts/review-e2e.sh` | M4-D | |
| `src/build/`, `scripts/build-e2e.sh` | M4-E | |
| `src/control/api.rs`, `src/runs_cli.rs`, `src/main.rs`, `src/server.rs` (`router()`, and at boot the publisher's spawn and each controller's hook registration, r2-N6), `src/complete.rs`, `src/doctor.rs`, `src/evidence.rs`, `src/control/changes.rs` (the `effect` and `lineage` subjects, r2-N3) | M4-G | M4-F: `evidence::of`'s report words; M4-B: the attention items' data |
| `web/src/`, `mac/Sources/Wheelhouse/` | M4-H | |
| `src/fault.rs` (M4's points), `scripts/effects-e2e.sh` (new), `scripts/e2e.sh` | M4-Q | |

**fake-gh for M4 (M4r1-S12, owned by M4-B).** `scripts/fake-gh` answers, from files in `$WH_FAKE_GH`: `api --include` (and `-i`) with a status line and headers for `GET repos/{r}/pulls?head=…&state=all`, `…/pulls/{n}`, `…/pulls/{n}/reviews`, `…/pulls/{n}/comments`, `…/issues/{n}/comments`, and `POST` to the reviews, comment replies, issue comments, `pulls` and `requested_reviewers`; `pr view`, `pr list --state all`. Every write is logged in `writes.jsonl`, as now. Its fault flags are files: `drop-after-write` (make the write, log it, then exit as a dropped connection), `list-lag-s` (a new object is missing from lists for N s), `list-5xx` (lists answer 502), `rate-limit` (writes answer 429, or 403 with `x-ratelimit-remaining: 0`), `already-exists` (a `pulls` POST answers 422 "A pull request already exists").

Each package declares its own new modules in their parent `mod.rs`, as in M3 (r2-N6).

Order: M4-A; then M4-B, M4-C and M4-F together; then M4-D, M4-E and M4-G together; then M4-H; then M4-Q.

## 16. Decisions

### Round 2 changes

The independent design review (`spec/review-m1-contracts-r1.md`) found six blockers, ten should-fix items and some notes. The lead's decision on each is binding, and each change is marked in the text with its ID.

| ID | Decision, in short | Where |
| --- | --- | --- |
| B1 | One owner for "the agent left": for an embedded, basic or attached attempt, M0's tracker; its release ends the attempt in the same commit (A19t), with the worker's receipt or an `observed_exit` one the worker's key signs on request; `Settle` frees the worker. The worker writes nothing for a pane the tracker owns. Remote attempts keep A18–A21. | §4.1, §4.2 (A18, A19, A19t, A21), §5.4, §6.2, §7.3, §8.1, §10.6, `Settle` |
| B2 | The `/exec` handler commits A11 and `agents::adopt` before answering, and the wrapper execs only after. `agents::hook` and `agents::load` check bindings first; M0's stray-docket cleanup stays; a hook-before-admission test. | §5.4 #3b, §7.3, §8.3 step 5, §14.2 |
| B3 | `/clear`, a fork, a resume of another session, and `wh leave` end the attempt (`new_session`, `left`); A29 is a resume of the same session only; join runs are exempt from `binding_managed`, and a second join ends the old join run. | §4.2 (A19t, A29), §7.2, §7.3 |
| B4 | A wrapper's liveness is its process (`wh`, registered pid). A gone wrapper or an expired unconsumed activation: close with proof, `WrapperGone`, A12. Recovery runs again whenever Rex's `instance_id` changes. | §4.2 A12, §8.3, §8.6, `WrapperGone` |
| B5 | The wrapper announces its correlation in an OSC 7501 record (`id: "wh"`, `app: "wh"`, `title`); without it a launch stays Unknown. The missing recovery rows are added. `RuntimeCap::instance` = `host_id`; `boot` = `instance_id`. | §3.6, §3.13 (inventory), §8.3, §8.6, §8.7 |
| B6 | Remote bindings never enter `core.agents.by_block`; the control plane keeps `control::live` per binding. On the laptop, `agents::hook` and the pane-keyed routes check the worker's in-memory partition set first, which also routes hooks that lost `WH_SOCKET`. | §7.3, §8.1, §10.7, §11, §15.2 |
| S1 | `Signer` carries all `append_entry` reads, adds `writable`; `Staged` carries its `Stored`; `count_write` runs after the transaction. M1-B owns the agent cores over `Tx`; `flush_turn` runs before the commit. | §5.5, §15.1 |
| S2 | Review and Build in M1 launch as today and record attached runs in their claim's commit; dispatch and the wrapper for them are M4. Q12 reversed. | §7.2, §15.1, Q12 |
| S3 | Control edges for basic placements (A30, A31) and attached runs (A32); the generated test accepts them. | §4.1, §4.2 |
| S4 | Exchange semantics: superseding waits, accepted on journaling, order per attempt, cancel fences, lanes order streams only. Replies signed with `exec-control`. | §5.3 (`wj_fences`), §10.1, §10.2, §10.5, §10.6 |
| S5 | deckhand: the per-sandbox Secret channel for the `whsbx1` credential (refreshed on wake) and a per-sandbox receipt key registered with the control plane. Contract only. | §10.3, §10.9, `CapacityReserved.receipt_key` |
| S6 | Nothing heavy under the hub lock: `canonicalize` before accept, `PATH` at the worker, `until_bound` on a watch channel, API reads through `readers()`, a `fleet_seen.at` index. | §3.2, §7.1, §8.3 step 4, §9.1, §10.2 |
| S7 | Run milestones are on the record, rendered compactly; `never_work` ignores them, and a docket with a run that isn't Ended isn't dropped (V12); P01 measures start to HTTP 200; recovery never blocks new starts; no new prompt limit; M0's `Starting` ticket stays for Herdr; `blocks_pen()` on Unknown is acceptable. | §1, §3.2, §6.5, §7.4, §8.6, §14.2 |
| S8 | A1 rechecks `writable`; a run whose pen left is held `pen_away`. | §4.2 A1, §7.5 |
| S9 | The laptop's own control plane stays the authority for its `D-` dockets; its worker takes offers from both links, and its journal arbitrates; routing and what the laptop shows. | §5.3, §7.5, §8.1, §8.2, §11, §15.2 |
| S10 | A basic `rex:` start on an enrolled worker's Rex is refused (`runtime_enrolled`). | §7.2, §7.5, `ErrorCode::RuntimeEnrolled` |
| N | The wrapper runs by absolute path, skips `wh`'s startup work, retries `register` while the socket is down; the worker closes panes refused with 410 and picks a free pane name itself. | §8.3, `Bind.label` |

### Round 3 changes

The verification of round 2 (`spec/review-m1-contracts-r2.md`) found B1, B3, B5, B6, S4, S7, S8 and S9 resolved, one new blocker (N1), and should-fix gaps N2–N11. The lead's decisions are binding, and each change is marked with its ID.

| ID | Decision, in short | Where |
| --- | --- | --- |
| N1 | The journal says `exec: admitting` before A11 and `exec: started` only after it commits. `/exec` is idempotent; a failed `/exec` sends the wrapper back to `/activate` for the same `Launch`. A recovery row re-runs admission or gives `NotAdmitted` → A12. Refusals: a closed or held docket starts anyway with a note (as M0's `settle`); an unwritable one refuses (A12); a database error is a 5xx. | §4.2 A12, §5.3 `wj_activations.exec`, §5.4 #3b, §7.3, §8.3 step 5, §8.6, `NotAdmitted` |
| N2 | Positive evidence leaves Unknown: `Started` (A23a), a verified receipt (A19), a tracker release (A19t). Reconciliation reruns when new evidence for an Unknown attempt arrives. | §4.2 |
| N3 | A cancel with `keep_pane` on a tracker-owned attempt: `release_only`, A19t `canceled` and `Settle` in its commit, the interrupt after. An attached or basic run with `close_pane`: the control plane closes the pane after the commit, and the tracker ends it. | §4.2 A19t, A20; §7.3 |
| N4 | The wrapper clears its OSC 7501 record before exec; `Pane::app()` ignores `app: "wh"`; a fake-rex test pins both. | §8.3, §14.2 |
| N5 | M1-C adds the pid to `mirror::Pane` and `owner` to `mirror::Record`. Liveness compares with `current_exe()`'s file name. `WrapperGone` fences the activation first and never closes a consumed one. The Cli backend reads `instance_id` on every reconnect. | §8.3, §8.7, §15.1 |
| N6 | Basic create outcomes have their own Control edges (A31n, A31u); creating is `transition::begin`; a basic attempt in Unknown doesn't block the pen. The table's markdown is fixed. | §3.4, §4.1, §4.2, §7.2 |
| N7 | An `activation` column (`required`, `not_required`); `offer_id`, `workspace_key` and `exec_bindings.correlation` are nullable with CHECKs; `Binding.correlation` is optional; attached and basic attempts name the embedded worker (no `basic` worker kind); a basic attempt's receipt is `control_observed`; Herdr joins and leaves stay legacy; `agents::load` ends attached runs whose panes are gone. | §2, §3.4, §3.6, §3.7, §3.10, §5.2, §7.2, §7.3 |
| N8 | `worker::boot` (journal, partition, signer) runs synchronously before `agents::load`; the partition's lock is a leaf; the follower and tick start after. | §8.1 |
| N9 | Shared (Teams) dockets stay outside the run model in M1 and M2: starts, joins and leaves take the legacy path; the API refuses them. | §5.4, §6.4, §7.2 |
| N10 | An exec failure after admission ends through A19t (`failed`, `exec_failed`); A13 is removed. | §4.2 A13, A19, A19t; §8.3 |
| N11 | T05's impossible M1 rows are replaced by `exec.admitting`, `exec.admitted` and `tracker.release`. | §14.2 |
| Notes | A19t from Quarantined is refused and stored; `agents::settle` is a tracker path; A23 judges by process; a receipt's class is separate from its reason; an embedded attempt has no worker receipt; `adopt` runs after the commit, memory only; a `/clear` on a fresh docket ends with `new_session` too; `wj_activations` and `wj_deliveries` get `control`; a contended workspace holds the run (`contended`), not counted toward R4's 3; the partition covers remote attempts until their `Ended` is acked; a pen's return wakes the dispatcher. | §3.10, §4.2, §4.3, §5.3, §7.3, §7.5, §8.1 |

### Round 4 changes

The focused verification of round 3 (`spec/review-m1-contracts-r3.md`) found N3, N4, N5, N8, N9, N10 and N11 resolved, five holes where an attempt could stay stuck or end wrongly, and a gap in §4's edge model. The lead's decisions V1–V9 are binding, and each change is marked with its ID. §4 uses the names `src/execution/transition.rs` uses, and the lead's decisions on M1-A's contract deltas (`spec/review-m1-a-r1.md`) are marked **M1-A r1** (the lead, 2026-12-12).

| ID | Decision, in short | Where |
| --- | --- | --- |
| V1 | A31a: Unknown (basic) → Running when the tracker adopts the pane by its label with the agent shown; the binding goes live and the claim is written, as A31. A23 never applies to a basic attempt (`restorable`). | §4.1, §4.2 (A23, A31a, A31u), §4.5, §6.2, §7.2 |
| V2 | Entries an edge can't sign while the docket's pen is away go into `exec_record_outbox` in the same commit. They drain in order on the pen's return, before `agents::settle`, and at boot. They're never dropped, and `wh doctor` lists them. | §5.2, §5.4 #6, §5.5, §5.6, §6.2, §15.1 |
| V3 | `started_embedded` takes A11 from Starting, or A23a from Unknown (prior Starting). A12 also leaves Unknown (prior Starting) on `wrapper_gone` and `not_admitted`. §8.6's two N1 rows say so. | §4.2 (A11, A12, A23a), §5.4 #3b, §8.3 step 5, §8.6 |
| V4 | A wrapper has `register_deadline` (60 s from `Bound`, a worker setting) to register. Past it, the launch is fenced, the pane is checked by its process and closed with proof, and `WrapperGone {wrapper_timeout}` goes to A12. §8.6 gets the row. | §3.13, §4.2 A12, §8.3, §8.6, §10.6, §10.8 |
| V5 | `agents::load` tracks the panes of live attached bindings (Review and Build included) and judges none at load. The tracker's grace, after the follower's first complete read, ends a gone one (A19t). | §7.3, §14.2 |
| V6 | The fence is `wj_launches.void`, with `void_reason` and `voided_at` (`JournalLaunch.void`, `LaunchVoid`). It's set in a journal transaction that first checks the activation isn't consumed; consuming checks `void` in its own transaction. | §3.11, §5.3, §5.4 #3b, §8.3, §8.6 |
| V7 | §4's edge model. The key is `(phase, event, actor, guard)`; each edge has an `Edge` id (A12 and A29 take two rows); §4.5 defines every guard. Targets are `Phase`, `Same` and `Prior` (`prior_phase`, also on `AttemptState`). `step()` refuses `no_edge` or `ambiguous_edge` (`exec_events.reason`), and a generated test shows no two guards pass for one input. A9's Observer half is A22; A17 splits into A17 and A17w. | §3.4, §4, §4.2, §4.5, §5.2 |
| V8 | The liveness safety net. Starting with no progress for `starting_stall` (10 min), or Unknown for `unknown_stall` (30 min), gets one reconciliation, then A33 to Quarantined (`stalled`). Quarantined keeps its slot and workspace, doesn't block pen moves (the move writes a note), and shows an attention item: Inspect, Retry, Mark lost. Mark lost is A28 on a new owner event, `mark_lost` (outcome `lost`, no new attempt; `POST …/commands {action: "mark_lost"}`, `wh run mark-lost`); A27 is unchanged. It keeps the slot and any mutable workspace lock (`exec_attempts.held`) until stop or absence proof (the lead, reply #3). | §3.4, §3.5 `Stalled`, §4.1, §4.2 (A28, A33), §4.6, §6.2, §7.4, §9.2, §9.5, §10.8, §15.1 |
| M1-A r1 | M1-A's 13 contract deltas, adopted as written: `step(&Attempt, &Event, Actor) -> Result<Step, Refused>` over rows `{edge, from, on, guard, to}`; edge ids with A17w; the guards and their definitions; targets `Phase`, `Same`, `Prior`; `AttemptKind`; `Evidence` and the control plane's events; the constants; `blocks_pen(phase, kind)`; `begin(kind) -> &Begin`; run edges as a table with their guards; `prior_phase`; `JournalLaunch.void`. Also: A26 excludes Quarantined; `no_edge` and `ambiguous_edge` are `ReasonCode`s that `Refusal` maps onto; `AttemptKind` is stored (`exec_attempts.kind`, with CHECKs); `wire/exchange.json`'s Activate reply is re-signed with `Launch.env` sorted. | §3.5, §4, §4.2 A26, §4.3, §5.2, §7.4, §14.1, `wire/exchange.json` |
| V9 | §7.3 no longer says an embedded attempt's receipt may be the worker's. `api/success.json`'s attempt row has an `offer_id`, and its rows are labeled partial. New fixtures: `api/not-admitted.json`, `api/basic.json`, `api/stalled.json`, `api/pen-away.json`. | §7.3, §14.1, `tests/fixtures/execution/v1/` |

Decided here in round 4, for the lead's check:

- **A remote worker that can't be reached hasn't run the stall's pass.** Its attempts keep their phase with observation `unreachable` (D2) until it reconnects, so a closed lid isn't quarantined (§4.6).
- **`gone` is only ever found for a remote attempt.** An embedded attempt's end stays the tracker's (B1), so A25 never races A19t.
- **The status `set` isn't queued while the pen is away**, as `agents::settle` writes none on a pen's return (§6.2).

### Round 1 decisions

The lead decided each of these on 2026-12-12. Each was recommended here and accepted as written; round 2 reversed Q12 (S2).

| # | Question | Decision |
| --- | --- | --- |
| Q1 | WH-FLEET §6 step 4 assumes Rex has no idempotent create. Rex's API has one (§8.4). | **Yes, use it beside the journal.** The intent already says so (D7, D8, and its "Rex via rex-rs" paragraph): no intent edit. |
| Q2 | rex-rs for the worker's create call in M2, or all of rex-rs in M3? | **rex-rs for create in M2, observation in M3** (§8.8). |
| Q3 | Should `record::mark` read `data.reported_by` as **said** (§6.2)? Older builds keep showing those entries as witnessed. | **Yes.** |
| Q4 | Should `wh join` make an attached run (§7.2)? | **Yes.** |
| Q5 | Through M2, the MacBook Pro runs one `wh serve` with both roles: the legacy hub for its `D-` dockets, and the worker for the Studio (§11). | **Yes.** Decided by the lead; Jordan is told and can override. |
| Q6 | Rollback for M1: keep the pre-M1 start path behind a setting for one release? | **No legacy setting.** The previous binary is the rollback (§5.7's fixtures test it). Herdr's legacy body stays for Herdr only (Q11). |
| Q7 | One activation per binding, ever: an expired activation ends the attempt (`not_started`) and the run requeues. | **Yes.** |
| Q8 | No run milestones on shared (Teams) dockets in M1 and M2 (§6.4). | **Yes.** |
| Q9 | Long-poll HTTPS or a WebSocket for the worker transport (§10.1)? | **Long poll.** |
| Q10 | A replayed `POST /api/v1/runs` answers 202 with the stored bytes and `x-wh-replayed: true`. | **Yes.** |
| Q11 | Rex only: Herdr starts, and Review and Build on a Herdr Mac, keep the M0-fixed legacy body (`start::legacy`, `panes::open_in`'s direct open), outside the run model, until Herdr's removal is decided (§7.2). | **Yes.** |
| Q12 | Review and Build's local launches (`review::panes::open_in`, `build::steps::open_role`) route through the dispatcher in M1 (§7.2). | **Reversed in round 2 (S2):** in M1 they launch as today and record attached runs; the dispatcher and wrapper for them are M4. |

Nothing here blocks M1.

## 17. M3 and M4: scope and decisions

§17 to §31 extend this document to M3 and M4, and outline M5's design (§30). They're written the way §1 to §15 were for M1 and M2: types, tables, wire messages and routes exact enough that packages built side by side invent nothing shared. Their status is line 3's, for M3 and M4: frozen once the lead accepts them, and a change after that needs a revision here first, with new fixtures. Nothing in §1 to §16 changes meaning. Where a row, type or table there gains something, the addition is stated here, marked **(M3)** or **(M4)**, and the package that lands it also lands the line in the older section, in the same commit, so the two never disagree. **[decided here]** marks a choice this round makes for the lead to review.

| Input | Pinned |
| --- | --- |
| Code baseline | `7f5307e` (`feat/fleet-v2`: M0, M1, M2-E's phase 1). Line numbers below are at that commit. |
| M2-A's branch | `fleet-v2/m2-a-transport` at `8a56c94`, under review: `src/control/{worker_api,enroll}.rs`, `src/worker/remote.rs`, V14a–h and A21u. Its §10 is the transport M3 builds on. Where M3 touches its files, it says so. |
| rex-rs | crate `rex-rs` 0.1.1 on crates.io, API revision 31 (Rex 1.0.1): tag `v0.1.1`, commit `208f531` (M3r1 notes) |
| Yard | `a06e50e`: `poc/README.md`, `docs/yard-plan.html` §10–§11, `poc/deckhand/src/main.rs` |

### 17.1 What M3 and M4 deliver

| Milestone | Delivers | Acceptance |
| --- | --- | --- |
| M3 · Placement, pools, operations | The scheduler's four stages (§18): eligibility, rank, reserve, explain, with fairness across projects and roles, account permits and `auto` across every enrolled worker. Isolated Git workspaces from local clones, so more than one worker can take the same run (§18.11). Host pools, labels, per-project grants and rotation by invite (§19). Admission limits (§20). The change feed and snapshot, and compaction of the event store (§21). The worker's Rex adapter on rex-rs, with the CLI as its fallback (§22). Complete JSON from `wh workers` and `wh run`, `wh doctor`'s fleet checks and one stuck-state table (§23). Placement in the web and phone apps, and the Mac app at M2's level (§24). | T06, T07, T08, T22. P02 and P03 on stand-ins, labeled simulated. |
| M4 · Review, Build and the publisher | Controllers only on the control plane, and one credentialed publisher with an effect ledger (§25). Review's blind reviewers and fresh checker, and Build's roles, as dispatched runs; one writable workspace lineage per Build; checkpoints handed off through blobs and verified by bytes, mode and revision; results admitted from the worker; checks run where the checkout is, reported until the control plane repeats them (§26). | T13, T14, T15, and T20's provider half on stand-ins. |

### 17.2 Deferred

| Item | Where it lands |
| --- | --- |
| Provider pools in use (Yard as a provider, sandbox workers, `whsbx1` credentials issued), headless enrollment | Designed in §10.9, §13 and §30; built after M5's decision. M3 has the types and `eligible_pool`'s unit tests only; the provider path (routes, commands, `ReserveCapacity` at A1) is built in M5 with `scripts/fake-yard` (M3r1-S19). |
| A Kubernetes worker | Needs a new decision (S-30 M5). Not planned here. |
| Linear writes through the effect ledger | After M4. `src/linear.rs` keeps writing as it does. |
| Teams in the run model | Unchanged (§6.4, N9). Shared dockets stay on the legacy path through M4. |
| Following basic Rex hosts (`rex -S`) through rex-rs | After M4: M3 moves only the local server's follower (§22.4). |
| Live checkpoint of processes, scrollback or sessions | Never: a checkpoint carries files and commits only (WH-FLEET §8). |
| Failover, detached work, history conversion | Cut (D1, D2, D3). |

### 17.3 Constraints carried from M1 and M2

| From | Constraint on M3 and M4 |
| --- | --- |
| D1, §3.1 | One control plane, one `authority_generation`. The publisher fences on it (§25.6). |
| D2 | An unreachable worker's attempts keep their phase, observation `unreachable`, and stay charged. New work goes elsewhere or waits (§18.3, §18.8). |
| D3, S9 | The laptop's own control plane stays the authority for its `D-` dockets. M4's controllers run on the Studio only (§25.1). |
| D4 | Every type passes §12's pod walk; nothing in `src/execution/` grows an import. M5 checks M3 and M4 again (§30.2). |
| D8 | Rex only. The rex-rs backend is Rex's; the Herdr follower is untouched. |
| I06, §5.2 | One writer per mutable workspace: `exec_attempts_writer`. A writable lineage moves only through a verified checkpoint (§26.5). |
| I07, V8 | Elapsed time never proves success or an exit. Unknown, Quarantined and held attempts stay charged: no free slot, no free permit (§18.7). |
| B1 | The tracker owns an embedded attempt's end. Dispatched Review and Build runs on the embedded worker end through A19t, remote ones through A19 (§26). |
| S6 | Nothing heavy under the hub lock. Each stage below says where it runs (§18.1). |
| V2, V12 | Entries a committed edge can't sign while the pen is away queue in `exec_record_outbox`. No automatic close while a run is live. Both hold for every run M4 dispatches. |
| §6.1 | No new record kind. M3 and M4 add `data.what` values to `observed` only: `check-report` (§26.7), `effect` (§25.4) and `lineage` (§26.5). |
| V2 | Effect, lineage and check-report entries go through `Signer::sign`, which queues them in `exec_record_outbox` while a docket's pen is away (M4r1-S10). |
| §10.5, V14c | Per-stream sequences, no ack across a hole, per-enrollment commands. Compaction keeps those rules (§21.6). |

### 17.4 How the choices steer toward Yard

| Yard's direction | Where M3 and M4 meet it | What Yard gets without change |
| --- | --- | --- |
| A provider pool with per-docket affinity (Yard 1) | The scheduler's candidates are fixed workers and elastic pools (§18.2). A `pool` placement naming `yard:<template>` reserves through `ReserveCapacity` with the docket as `affinity_key`; account permits and fairness apply to both kinds the same way. | A Yard provider that registers its `PoolOffer`s is placed onto with no scheduler change. |
| Suspended is a state (Yard 2) | A suspended attempt releases its slot and keeps its workspace (§4.2 A16); the scheduler counts it as no load (§18.7) and never withdraws it (§27). | Idle pause costs no capacity. |
| Workers push (Yard 3) | The change feed and every M4 handoff (results, checkpoints, check reports) travel on the worker's own exchange and blob PUTs (§21, §26). The control plane never reads a worker's files. | deckhand sends the same events. |
| deckhand implements the protocol (Yard 4) | M4's new commands and events are additions to `src/execution/` behind protocol minor 1 and named features (§28). | A deckhand that negotiates minor 0 keeps working; one that negotiates 1 gets Review and Build. |
| Code as git bundles, credentials only at the publisher (Yard 7) | Every Build commit reaches GitHub as a verified bundle pushed by the publisher, even from the embedded worker (§25.4, §26.5). Checkpoints are bundles plus a file manifest. | A sandbox builder returns a bundle; nothing in it holds a token. |
| Per-task blind reviewers in sandboxes (Yard plan §11 step 5) | Each reviewer is its own dispatched run with `blind` isolation and its own inputs (§26.3). Placement can name a pool. | Pointing Review's placement at `yard:review` makes each reviewer a per-task sandbox. |
| rex-rs (Yard 9) | The worker's adapter uses rex-rs for create with `idempotency_key`, and for the event stream (§22). deckhand uses the same crate and version. | One client library on both sides. |

The Kubernetes worker itself isn't built (§17.2).

## 18. The scheduler (M3)

M1 and M2 place by pin, or onto the one eligible worker (§7.5), one run at a time under the hub lock (`dispatch::place`, `src/control/dispatch.rs:488`). M3 replaces that with WH-FLEET §7's four stages over every queued run at once: **eligibility**, then **rank**, then **reserve**, then **explain**. `src/scheduler/` stays pure (no I/O, no clock, no lock); `control::dispatch` reads, commits and explains.

### 18.1 Where each stage runs (S6)

The dispatcher's pass (`dispatch::pass`, `src/control/dispatch.rs:720`) holds the hub lock for the whole pass today and reads the snapshot once per run (`place` → `snapshot`, one `SUM` per worker). At 50 workers and 100 queued runs that's 5,000 queries under the lock. M3's pass:

| Step | What | Lock | Code |
| --- | --- | --- | --- |
| 1 | **Withdraw what's stuck** (A3w, §18.8: M3r1-S9), then copy the memory facts (`Facts`, below) | the hub lock: one `Core::commit` for the withdrawals, then memory copies only | `dispatch::withdraw(&mut Core, &dyn Clock)`, `dispatch::facts(&Core) -> Facts` |
| 2 | Read the snapshot and the demand from one read transaction | none: a reader (`Store::readers()`, `src/store.rs:870`) | `dispatch::snapshot_on(&Connection, &Facts, &Settings) -> (Snapshot, Vec<Demand>)` |
| 3 | Eligibility, rank, fairness, permits: the plan | none: pure | `scheduler::plan(&Snapshot, &[Demand], &Fair) -> Plan` |
| 4 | Reserve: each planned offer rechecked and committed (A1), each wait's reason written when its code changed | the hub lock, one `Core::commit` with a savepoint per placement and per wait | `dispatch::commit_plan(&mut Core, &Plan, &Facts) -> Committed` |
| 5 | Drive what's placed (Prepare, withheld Activates) | the hub lock, as today's `drive` | `dispatch::drive` |
| 6 | Spawn basic creates; wake links | none | as today |

```rust
// src/control/dispatch.rs (M3): what step 1 copies, so nothing in 2–4 reads memory under the lock again.
pub struct Facts {
    pub clock: Arc<dyn Clock>,                       // §18.14 (M3r1-S17)
    pub now_mono_ms: u64,                            // clock.mono_ms() at the copy (r2 notes)
    pub now: String,                                 // clock.wall() at the copy, RFC 3339 ms
    pub embedded_linked: bool,                       // Runs::linked
    /// Per remote worker, from M2-A's `worker_api::Links`.
    pub links: BTreeMap<WorkerId, LinkFacts>,
    /// Dockets a run is held for (pen away, or otherwise unwritable): `Runs::held` (M3r1-B3).
    pub held: BTreeMap<String, ReasonCode>,
    pub fair: Fair,                                  // Runs::fair
    pub pass: u64,
}

pub struct LinkFacts {
    pub since_last_exchange_ms: u64,                 // from the last exchange, or from this control plane's boot if none since (M3r1-S9)
    pub minor: u16,
    pub features: BTreeSet<String>,
    pub capacity: Option<CapacityNow>,               // its last report; none before its first exchange after a restart (M3r1-S6)
}
```

**Held runs aren't planned (M3r1-B3).** `Runs::held` becomes a map that lasts across passes: commit's recheck adds a docket when it holds a run for it (`pen_away`, `docket_not_writable`), and an entry goes when a `docket` or `pen` event for that docket arrives (the loop already watches them, §7.5), or after 60 s, whichever is first. `snapshot_on` leaves every run on a held docket out of `Demand`; its explanation says `Stage::Held`, and its stored queue reason stays. So a run whose pen is on the laptop for a day never takes a slot in the plan, and commit's `Signer::writable` check is only a recheck.

Explain (§18.10) runs off the lock on a reader, on request, with the same `scheduler::explain` and the dispatcher's current `Facts`. Step 4's recheck is what makes an off-lock plan safe: the plan is a proposal, and only a committed A1 reserves anything.

**The recheck (step 4), per planned offer, inside its savepoint (M3r1-S2):**

1. The run: `status = queued`, `desired = run`, `revision` equal to the plan's, no attempt that isn't Ended.
2. A1's checks as today (`place_in`, `src/control/dispatch.rs:518`): `Signer::writable` (a pen away holds the run, S8: the placement's savepoint rolls back, `pen_away` is written as a wait in its own savepoint, as any wait is, and the docket goes into `Runs::held`, r2-N8), authority generation.
3. The worker: `exec_workers.revision` equal to the snapshot's (the column triggers of §21.7 raise it on any change to state, grant, label, enrollment, capabilities or observation, so this covers a drain, a revoke, a narrowed grant and a removed repo, M3r1-S2a); for a named host pool, `exec_pools.revision` and `generation` equal to the snapshot's.
4. Its slots: `SELECT COALESCE(SUM(amount), 0) FROM exec_allocations WHERE class = ?1 AND state <> 'released'` on the new `exec_allocations_class` index (§18.12), plus the worker's `unmanaged` from the same `Facts` the plan used, plus this run's slots, within its effective slots (§18.7) and the interactive reserve at the plan's `effective` priority (§18.6) (M3r1-S2b).
5. Its permits: the applying accounts and each `max` **recomputed from the current `execution.accounts`** (not the plan's), and the same sum on each `permit:<account>` within it (M3r1-S2c).
6. A writable lineage's key: free of any attempt not Ended or `held`, and (M4) its `exec_lineages` row naming the planned home (or none) at the generation the snapshot read.

**Every other failed recheck writes nothing (M3r1-S2f, r2-N8).** The pen hold (item 2) is the one failure that writes, and only as a wait in its own savepoint. Any other failure's savepoint rolls back, the run stays queued with its stored reason and revision, and the next pass plans it again from a fresh snapshot; its explanation is computed live (§18.10). The dispatcher is woken again at most once per pass for all failed rechecks together (M3r1-S2e). **A wait** is written in a savepoint of its own, only when its code changed, and only if the run's revision is still the plan's; otherwise it's skipped (M3r1-S2d). A database error stops the commit, as admission's does.

**Locked keys are planned, not discovered (M3r1-S2e).** The snapshot holds `locked`: every non-folder workspace key that an attempt not Ended, or `held` (V8), still holds. A run whose writable key is in it waits `workspace_locked` in the plan and takes no slot there, so a lineage held by a Quarantined attempt never costs other runs a slot pass after pass.

**The fast path at submit.** `submit_in` (`src/control/dispatch.rs:337`) places a new run at once, under the lock it already holds, only when no other run is queued with `desired = run`: it builds the snapshot under the lock for that one run and calls the same `scheduler::plan`, and keeps its `Fair` as a pass does. Otherwise it wakes the dispatcher and returns; the next pass places it in its turn. A lone start costs what it costs today (P01), and no start skips the queue **[decided here]**.

**A retry doesn't place inline (M3r1-S1).** R5 requeues the run (in A28's transaction for `wh run retry --supersede`) and wakes the dispatcher; the pass places it, or the fast path when nothing else waits. `Dispatch::place` (`src/control/dispatch.rs:1491`) and `place_tx` go, and so do `scheduler::choose` and `waiting`.

### 18.2 Types (`src/scheduler/mod.rs`)

`src/scheduler/` imports `crate::execution` and `sha2` only, like `src/execution/` imports `serde` and `sha2` only (§3.0). A test greps its `use` lines.

```rust
use std::collections::{BTreeMap, BTreeSet};

/// Who a queued run competes with for its turn (§18.6). Stored as `exec_runs.project`.
/// `repo:<owner>/<name>` for a Git workspace, or for a folder inside a repo
/// Build or Review has configured (`checks::target`'s rule, src/checks.rs:45);
/// `folder:<canonical path>` for any other folder. Decided at accept.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProjectKey(pub String);

/// A fairness flow: one project's runs of one role kind.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FlowKey { pub project: ProjectKey, pub role: RoleKind }

/// One queued run, as the scheduler sees it.
#[derive(Clone, Debug)]
pub struct Demand {
    pub run: RunId,
    pub revision: Revision,
    pub docket: String,
    pub spec: RunSpec,                       // `exec_runs.spec`, normalized
    pub project: ProjectKey,                 // `exec_runs.project`
    pub queue_seq: u64,                      // `exec_runs.queue_seq`: the order it entered Queued (§18.12)
    pub waited_ms: u64,                      // now − `exec_runs.queued_at`, the control plane's own clock (never `queue_since`, which moves when the reason does)
    #[doc = "the submitting endpoint's worker, for `auto` (§18.4)"]
    pub origin: Option<WorkerId>,            // `exec_runs.origin_worker`
    /// M4: the worker that holds its writable lineage's workspace (§26.5).
    pub lineage_home: Option<WorkerId>,
    /// M4: the protocol features its role needs (`exec_runs.policy.features`, §26.2); empty for M3's runs.
    pub needs: BTreeSet<String>,
    /// M3r1-S3: workers that declined, or failed to prepare, this run's attempts, from
    /// `exec_attempts` (`worker_id`, `end_reason`, `ended_at`): row 0 (§18.3).
    pub declined: Vec<Declined>,
    /// The workspace key it needs while it waits, for `Snapshot::locked` (M4's writable lineages).
    pub writer_key: Option<String>,
}

/// One earlier attempt of the run that a worker declined or couldn't prepare (M3r1-S3).
#[derive(Clone, Debug)]
pub struct Declined {
    pub worker: WorkerId,
    pub reason: ReasonCode,
    pub permanent: bool,                     // the Declined or PrepareFailed said so
    pub ago_ms: u64,                         // since its `ended_at`, on Facts' clock
}

/// A fixed-capacity worker (an enrolled host, the embedded worker, a
/// sandbox once its provider reserved it).
#[derive(Clone, Debug)]
pub struct Candidate {
    pub worker: WorkerId,
    pub label: String,
    pub kind: WorkerKind,
    pub state: WorkerState,
    pub enrollment: EnrollmentGen,
    pub revision: u64,                       // `exec_workers.revision`, for the recheck (M3r1-S2a)
    /// `LinkFacts.since_last_exchange_ms < stale_after_ms`; the embedded worker:
    /// `Facts.embedded_linked` (M3r1-S9).
    pub reachable: bool,
    pub grant: Grant,
    pub caps: Option<Capabilities>,          // its last Register's; none: never registered
    pub minor: u16,                          // the protocol minor its session negotiated (§28.1)
    pub features: BTreeSet<String>,          // its session's negotiated features (`Welcome.features`)
    /// min(grant.max_slots, caps.limits.slots), each 0 or `u32::MAX` read as
    /// unlimited; `u32::MAX` is unlimited (§18.7, M3r1-S6).
    pub slots: u32,
    pub charged: u32,                        // §18.7
    pub unmanaged: u32,                      // `LinkFacts.capacity`'s `unmanaged_agents`; 0 before its first report (M3r1-S6)
    pub preparing: u32,                      // its attempts in Offered, Reserved or Preparing
    pub disk_free_mb: Option<u64>,           // its last report; none (or a reported 0) is unknown, which passes row 12 (M3r1-S6)
    /// Repos it can prepare from a local clone: `WorkspaceCaps.repos` (§18.11).
    pub repos: BTreeSet<String>,
}

/// A provider's pool: elastic capacity (§3.6 `Capacity::Elastic`, §10.9).
#[derive(Clone, Debug)]
pub struct PoolCandidate {
    pub provider: ProviderId,
    pub label: String,                       // the provider's: `yard`
    pub pool: String,                        // `yard:rex-claude`
    pub state: WorkerState,                  // the provider's
    pub reachable: bool,
    pub grant: Grant,                        // the provider's: its `pools` say which of its pools may be used
    pub offer: PoolOffer,                    // §3.13: capabilities, affinity, max
    pub charged: u32,                        // allocations on `pool:<provider>:<pool>`
    pub preparing: u32,
}

/// A host pool an owner defined (§19.1).
#[derive(Clone, Debug)]
pub struct HostPool {
    pub name: String,
    pub generation: u64,                     // `exec_pools.generation` (M3r1 notes): a re-created pool is a new one
    pub revision: u64,                       // `exec_pools.revision`, for the recheck (M3r1-S2a)
    pub projects: BTreeSet<String>,
    pub roles: BTreeSet<RoleKind>,
}

/// An account whose concurrent agents are limited: a provider permit (§18.9).
#[derive(Clone, Debug)]
pub struct Account {
    pub name: String,                        // `claude`, `codex-team`
    pub apps: BTreeSet<AgentApp>,
    pub workers: BTreeSet<String>,           // worker labels, or `*`
    pub max: u32,
    pub charged: u32,                        // allocations on `permit:<name>`
}

/// The scheduler's settings (§18.13), read once per pass. Not the wire's
/// `Tuning` (§3.13), which the Welcome carries: this one stays in `src/scheduler/`.
#[derive(Clone, Debug)]
pub struct Tuning {
    pub interactive_reserve: u32,            // 1
    pub max_offers_per_pass: u32,            // 64
    pub max_preparing: u32,                  // 4 per worker with finite slots, or pool; none for unlimited (M3r1 notes)
    pub normal_ages_ms: u64,                 // 600_000: normal waits like interactive after 10 min
    pub background_ages_ms: u64,             // 1_800_000: background like normal after 30 min, interactive after 40
    pub project_max_active: Option<u32>,     // none: no cap
    pub min_disk_mb: u64,                    // 2_048
    pub declined_for_ms: u64,                // 600_000: row 0 (M3r1-S3)
}

#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub embedded: Option<WorkerId>,          // as in M1
    pub workers: Vec<Candidate>,
    pub pools: Vec<PoolCandidate>,
    pub host_pools: BTreeMap<String, HostPool>,
    pub accounts: Vec<Account>,
    pub runtimes: BTreeMap<String, WorkerId>, // as in M1 (S10)
    pub hosts: BTreeMap<String, String>,      // as in M1 (S10)
    /// Live attempts per project (not Ended, or held), for `project_max_active`.
    pub active: BTreeMap<ProjectKey, u32>,
    /// Non-folder workspace keys an attempt not Ended, or `held`, holds (M3r1-S2e).
    pub locked: BTreeSet<String>,
    pub tuning: Tuning,
}

/// What fairness remembers between passes: memory only (`Runs::fair`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Fair {
    pub clock: u64,                          // +1 per placement
    pub served: BTreeMap<FlowKey, u64>,      // the clock when the flow last placed a run
}

#[derive(Clone, Debug)]
pub struct Plan {
    pub offers: Vec<Planned>,                // commit order
    pub waits: Vec<Wait>,                    // every other run in the demand
    pub fair: Fair,                          // kept only for what commits (§18.6)
}

#[derive(Clone, Debug)]
pub struct Planned {
    pub run: RunId,
    pub revision: Revision,
    pub to: Destination,
    pub slots: u32,
    pub permits: Vec<String>,                // accounts charged, one permit each
    pub flow: FlowKey,
    pub effective: Priority,                 // after aging: the recheck applies row 14 with it
    pub rank: Rank,                          // of the chosen candidate
    pub note: PlacementNote,                 // §3.4, as `exec_attempts.placement`
}

/// Named so it isn't `spec::Target` or §24.1's `PlacementTarget` (M3r1-S16).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Destination {
    Worker { worker: WorkerId, kind: AttemptKind },          // A1 to a fixed worker
    Pool { provider: ProviderId, pool: String },             // A1 with ReserveCapacity (§10.9)
    Basic { worker: WorkerId },                              // A30, as in M1
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Wait {
    pub run: RunId,
    pub revision: Revision,
    pub code: ReasonCode,                    // `exec_runs.queue_code`
    pub text: String,                        // `exec_runs.queue_text` (§18.10's words)
}

/// A candidate's place in the order (§18.4): defined in `src/execution/placement.rs`
/// (§18.10), since the explanation carries it, and re-exported here.
pub use crate::execution::placement::Rank;

pub fn check(snap: &Snapshot, spec: &RunSpec) -> Result<(), Refusal>;               // M1's, gains §18.5's pool refusal
pub fn eligible(snap: &Snapshot, d: &Demand, c: &Candidate) -> Result<(), Vec<ReasonCode>>;
pub fn eligible_pool(snap: &Snapshot, d: &Demand, p: &PoolCandidate) -> Result<(), Vec<ReasonCode>>;
pub fn rank(d: &Demand, c: &Candidate) -> Rank;
pub fn plan(snap: &Snapshot, demand: &[Demand], fair: &Fair) -> Plan;
pub fn explain(snap: &Snapshot, demand: &[Demand], fair: &Fair, run: RunId) -> Explanation; // §18.10
pub fn preview(snap: &Snapshot, d: &Demand, fair: &Fair) -> Explanation;                    // §18.10, for a run not made
pub fn any_other(workers: &[Candidate], spec: &RunSpec, excluded: &BTreeSet<WorkerId>) -> bool; // §18.3: rows 1 and 3 to 11 pass for a worker not in `excluded` (r2 notes)
```

M1's `choose` and `waiting` go with `place_tx`: a retry is placed by the pass (M3r1-S1).

**Fixtures for the serde-free types (r2 notes).** `src/scheduler/` stays serde-free, so `src/scheduler/fixtures.rs` (`#[cfg(test)]`, M3-B) mirrors `Snapshot`, `Candidate`, `Demand`, `Declined`, `HostPool`, `Account`, `Tuning`, `Fair` and `Plan` with serde, field for field, and converts each into the real type. `m3/placement.json` and `m3/fairness.json` decode through it. `Candidate.caps` is §3.6's `Capabilities` as a worker sends it; `Fair.served` is `[{project, role, at}]`, since a JSON key can't be a struct; a fixture's run aliases sit beside, in `aliases`, never inside a `Demand` (r2-N7).

### 18.3 Eligibility

A candidate is eligible for a run when every row below passes, checked in this order; the first that fails is the candidate's reason, and the rest are still evaluated for the explanation (§18.10). Rows 0 to 12 are static for the pass; 13 to 16 depend on what this pass placed before.

| # | Check | Fails with | Passes when |
| --- | --- | --- | --- |
| 0 | Declined here (M3r1-S3) | `declined_here` | No earlier attempt of this run on this worker ended with a decline or a prepare failure (`Demand.declined`) that is `permanent`, or that ended under `declined_for_ms` (10 min) ago. A fixed tie hash would otherwise send the run back to the worker that just refused it. **Not applied** to a pinned run, nor when this worker is the run's only candidate passing rows 1 to 11 (r2-N6): there a temporary decline is tried again, and the worker's own rows say why it waits. |
| 1 | State | `worker_draining`, `worker_quarantined` (revoked workers aren't candidates) | `state = active`. A duplicate Rex or a cloned key quarantines a worker (§10.4, M2-A), so this row covers them. |
| 2 | Reachable | `worker_unreachable` | `LinkFacts.since_last_exchange_ms < stale_after_ms` (30 s), measured from the last exchange or, after a control-plane restart with none since, from its boot (M3r1-S9), and `!LinkFacts.offer_silent` (V18: set when a worker loses an unacked offer and cleared on its next Register or Exchange request arrival). The embedded worker: its link registered. No offer goes to a sleeping laptop; its register wakes the dispatcher (D2). |
| 3 | Pin, pool | `not_in_pool` | `pin`: it's the pinned worker. `pool` naming a host pool: `grant.pools` holds the pool's name. `auto`: any. |
| 4 | Role | `grant_role` | `grant.roles` holds the run's `RoleKind`, and so does the host pool's `roles` when one is named (empty means any). |
| 5 | Project | `grant_project` | Git: the repo matches a pattern in `grant.projects`, and in the host pool's `projects` when one is named (empty means any). A folder: `grant.trust = owner` (a folder isn't matched against patterns). Patterns: `*`, `owner/*`, `owner/name`. |
| 6 | Protocol | `missing_feature` | Each feature the run's role needs (§28.1) is in its negotiated `features`, and its `minor` is at least the one that carries them. |
| 7 | Platform | `os_mismatch` | Each `requires` entry `os:<x>` equals `caps.os`, `arch:<x>` equals `caps.arch`. |
| 8 | Tools and labels | `missing_tool` | Each other `requires` entry is in `caps.tools`, or, written `label:<x>`, in `grant.labels` (§19.3). |
| 9 | Agent | `missing_agent` | `caps.agents` has the run's app; with a model set, that `AgentCap.models` lists it, or is empty. |
| 10 | Runtime | `runtime_unavailable` | A `RuntimeCap` of kind `rex` with `coverage: true` whose instance isn't quarantined. |
| 11 | Workspace | `unsupported_mode`, `no_source` | Folder: `caps.workspace.folder`, and the run is pinned to it (§18.5). Git: the mode is in `caps.workspace.modes`; and the repo is in `repos` (a local clone, §18.11), or `caps.workspace.bundles` is set and the mode allows a bundle (M4, §26.4). Writable (M4): the lineage has no home, or this is it (`lineage_home`, §26.5); while it's `moving`, never the home it's moving away from (M4r1-S4). Any run whose writer key is in `Snapshot.locked` fails here too, as `workspace_locked`, for every candidate (M3r1-S2e). A writable run whose lineage is `parked` (M4) fails here for every candidate, with the lineage's `reason` (`checkpoint_mismatch` or `checkpoint_incomplete`), until the owner moves it (r2-N4). |
| 12 | Disk | `disk_low` | `disk_free_mb ≥ min_disk_mb`. No report, or a reported 0, is unknown, and passes (M3r1-S6). A worker reports the free space of the volume that holds `WH_STATE` (`statvfs`), in MiB (r2 notes). |
| 13 | Slots | `no_capacity` | `slots − charged − unmanaged ≥ spec.resources.slots`, counting what this pass placed. Unlimited slots always pass. |
| 14 | Interactive reserve | `interactive_reserve` | The run's effective priority (§18.6) is `interactive`, or after it the worker keeps `interactive_reserve` slots free. A worker whose slots don't exceed the reserve has none. Unlimited slots have none. |
| 15 | Preparing | `preparing_full` | `preparing < max_preparing`, counting this pass: no fan-out takes every worker's preparation at once. A worker with unlimited slots has no such limit, so a fleet of one queues nothing it didn't before (X10, M3r1 notes). |
| 16 | Permits | `permit_exhausted` | Every account that applies (§18.9) has `charged < max`, counting this pass. |

**A per-worker permanent failure** (a `Declined {permanent: true}`, or a `PrepareFailed {permanent: true}` such as `no_source` or `unsupported_mode`) excludes that worker for the rest of the run's life (row 0), and requeues the run **uncounted** (R4, §27.2) when another candidate could still take it: `scheduler::any_other(&workers, &spec, &excluded)`, a pure check of rows 1 and 3 to 11 against the worker rows read in the admitting transaction. When the run is pinned, or no other candidate exists, it ends as today (R6, `not_started`) (M3r1-S3).

A provider pool (`eligible_pool`) runs rows 1 to 5 against the provider and its `grant`, rows 6 to 11 against `PoolOffer.capabilities` (`bundles` only: a sandbox has no local clone or folder, §12), row 13 against `PoolOffer.max` (none: unlimited), and rows 15 and 16 as for a worker. Rows 12 and 14 don't apply: a provider queues on its own (§10.9). **In M3 this is types and `eligible_pool`'s unit tests only (M3r1-S19):** M2-A has no provider principal, so the provider path (`ReserveCapacity` at A1, a provider's `ReleaseOffer`, provider routes) is built in M5 with `scripts/fake-yard` (§30.3).

Run-level checks come before any candidate, as in M1: a run on a docket in `Facts.held` isn't in `Demand` at all (M3r1-B3; commit rechecks `Signer::writable`, S8), and S10's basic host. **Unknown attempts are never a free slot** (§18.7).

### 18.4 Rank

Among the eligible candidates, the highest `Rank` wins, compared field by field:

1. **`affinity`.** 2: the worker holds the run's writable lineage (M4; row 11 already makes it the only one while the lineage has a home). 1: the repo is in its `repos`, so the checkout is a local fetch, not a clone. 0: neither. A folder run has one candidate (§18.5).
2. **`origin`.** The submitting endpoint's worker (`exec_runs.origin_worker`), for `auto` only: M2's "the submitting endpoint's worker when eligible" (§7.5), now below affinity.
3. **`free_permille`.** `(slots − charged − unmanaged − this run's slots) × 1000 / slots`, integer division, the subtraction saturating at 0, computed after this pass's earlier placements. Unlimited slots (0 or `u32::MAX` in either `grant.max_slots` or `caps.limits.slots`, M3r1-S6): 1000. More free first: load spreads. It's computed for ineligible candidates too, for the explanation, so it never underflows or divides by zero (M3r1-S16).
4. **`tie`.** Lower first: the first 8 bytes of `SHA-256("wh-rank/v1\n" || <run id hex> || "\n" || <worker id hex>)`, as 16 lowercase hex digits. Equal candidates rotate by run identity, deterministically (WH-FLEET §7 step 4). For a pool, the worker id is the provider's id.

Fixed workers rank before elastic pools when both are eligible, which only an `auto` run with `requires: ["label:…"]` matching a provider could see: **`auto` never places onto a provider pool** **[decided here]**: sandboxes cost money, so only an explicit `pool` placement spends them. The display score in the explanation is `affinity × 100 + free_permille / 20 + (origin ? 10 : 0)`, close to WH-FLEET's "100 cache points plus 0 to 50 availability points"; ordering never reads it.

**The placement note** (`exec_attempts.placement`, §3.4's `PlacementNote`) says why the chosen candidate won, in order: `pinned` for a pin; `only_worker` when it was the only eligible candidate; `repo_cached` for affinity 1 (`holds_lineage` for 2, M4); `origin` when it's the submitting worker; `most_free` when it beat another eligible candidate on `free_permille`. Its text is the place (`This Mac` for the embedded worker, else the label) and each code's words, joined by ` · `: `pinned`, `the only worker`, `checkout here`, `holds the workspace`, `where you started it`, `most free`, as in `mbp · the only worker · checkout here · where you started it`.

### 18.5 Placement modes in M3

| Placement | M3 |
| --- | --- |
| `pin` | That worker only. Rows 1 and 2 failing hold the run with `pinned_worker_draining`, `pinned_worker_offline` (unreachable, quarantined, unknown), as M1. |
| `pool` | A host pool (`exec_pools`, §19.1): its members by `grant.pools`. A provider pool (`<provider label>:<template>`): that pool only. `check` refuses an unknown pool name with `invalid_spec` ("there's no pool `gpu`"), before accept. |
| `auto` | Every fixed worker. Never a provider pool. |
| `basic` | As M1 (S10). |
| `this_device` | Pin to `Ctx.worker`, as M1. |

**A folder is on one Mac (M3, §3.2's normalization).** A `folder` workspace with `auto`, or no placement, normalizes to `pin` with `Ctx.worker`: the path names a folder on the submitting endpoint's machine. With `pool`, it's refused `invalid_spec` ("a folder is on one Mac: pin the run to it"). A submit from the phone or the web reaches the hub with `Ctx::here`, whose worker is the hub's embedded one, so its folder runs pin to the hub's Mac, as they run today (M3r1 notes). Vector A is unchanged (the legacy route already pins); a v1 API body with a folder and `auto` now digests as a pin, as it always placed.

**Replays across the upgrade (M3r1 notes).** A request accepted before M3 is answered from `exec_requests` by `(principal, request_id)` and compared with the digest stored then: the incoming spec is digested for that comparison with the rules it was accepted under (a folder with `auto` stays `auto`), when the stored row is older than meta `exec.m3_at` (set by `migrate_m3`). Stored digests and bytes are never recomputed.

### 18.6 Fairness

Fairness decides which queued run takes its turn; eligibility and rank decide where it goes. `plan` is deterministic: the same snapshot, demand and `Fair` give the same plan.

**Effective priority (aging).** Interactive stays interactive. Normal counts as interactive once `waited_ms ≥ normal_ages_ms` (10 min). Background counts as normal once `waited_ms ≥ background_ages_ms` (30 min), and as interactive once `waited_ms ≥ background_ages_ms + normal_ages_ms` (40 min). Nothing waits behind the interactive reserve for longer than its aging time while a slot is free: that's "no starvation under eligible spare capacity" (T22).

**The pass.** With a budget of `max_offers_per_pass` offers:

```text
for class in [interactive, normal, background] (effective):
    flows ← the demand of this class, grouped by FlowKey, each flow's runs by queue_seq
    repeat:
        order the flows by (fair.served[flow] or 0, the flow's oldest queue_seq, FlowKey)  -- least recently served first
        placed_any ← false
        for flow in order:
            for run in flow, oldest first, not yet decided:
                if project_max_active is set and the project's live attempts (snapshot + this pass) reach it:
                    every remaining run of this project waits `project_cap`; next flow
                try every candidate the placement allows (§18.5), rows 1 to 16, then rank
                if one is eligible: place it on the best one; charge slots, preparing, permits, active
                                    fair.clock += 1; fair.served[flow] ← fair.clock
                                    placed_any ← true; budget −= 1; next flow   -- one run per flow per turn
                else: remember its reasons; try the flow's next run                -- skip-ahead: one blocked run never blocks its flow
            if budget = 0: stop the pass
    until not placed_any
every run not placed waits, with §18.10's code and text
```

**`fair_share` (M3r1-S16).** A run that is eligible against the pass's starting snapshot, but whose every eligible candidate lost the slot, the reserve's slot, its preparation room or its permit to an earlier placement in the same pass, waits `fair_share`. So does a run the budget never reached. A run that was ineligible before the pass began waits with its candidates' own code.

A wait is written (`dispatch::wait_in`) only when its code's **class** changes (V17), so a queued run's revision doesn't churn with every pass: the capacity class is `fair_share`, `no_capacity`, `permit_exhausted`, `interactive_reserve` and `project_cap`, stored as the first one seen (a run that waits on capacity keeps that code while it moves among them), and every other code is its own class. Its stored code and text can lag behind the pass's ("7 of 8" once a slot frees, `fair_share` for what is now `no_capacity`), and `GET /api/v1/runs/{run}/placement` is always current, with the live code.

What this gives:

- **Across projects and roles:** a flow is one project's runs of one role kind, so a Review fan-out (`reviewer`) and Build (`builder`, `checker`) on the same repo take turns, and so do two repos. Within a round every flow with something placeable places exactly one run.
- **Work-conserving:** a flow with nothing placeable is skipped, so a lone project uses every slot. No cap applies unless the owner sets `project_max_active`.
- **Bounded offers:** at most 64 per pass, at most 4 preparing per worker with finite slots, or per pool (row 15).
- **No head-of-line blocking:** a pinned run waiting on a sleeping laptop doesn't hold back its flow's other runs.
- **Late interactive work:** the interactive class plans first, and row 14 keeps one slot per worker for it while non-interactive work waits (or ages).

`Fair` is memory only (`Runs::fair`): a restart starts every flow at 0, which only reorders ties. `commit_plan` keeps `fair.served` entries only for placements that committed; a skipped recheck leaves the flow's previous value.

### 18.7 Charging: what a slot is, and why Unknown is never free

A worker's **effective slots** are `min(grant.max_slots, caps.limits.slots)`, where **0 and `u32::MAX` both mean unlimited** in either (M3r1-S6; today's workers report `u32::MAX`, `src/worker/link.rs:83`). For the embedded worker, `caps.limits.slots` is the new setting `execution.slots` (§8.2's "M3 makes slots a setting"): **0, the default, is unlimited**, as M1's `u32::MAX`, so a fleet of one queues nothing it doesn't today **[decided here]**; owners who want fairness to bite set it. A host worker reports its own `execution.slots` the same way. An invite's grant has `max_slots: 4` unless the owner says otherwise (M2-A's `DEFAULT_SLOTS`), so an enrolled Mac is limited by its grant from the start. A sandbox's slots are its pool's `PoolOffer.capabilities.limits.slots`.

**Charged** is the sum of `exec_allocations.amount` on `slot:<worker>` (or `pool:<provider>:<pool>`, or `permit:<account>`) with `state <> 'released'`. **Scheduling reads allocations only**: `AttemptPhase::charges_slot()` (§3.4), which leaves Offered out, describes a phase, and no placement reads it (M3r1 notes). Allocations are released only by the edges §4.2 names (A3, A3w, A6, A6r, A8, A16's slot, A19, A19t, A21, A24, A25, A27, A28 on a Quarantined attempt or with proof, §4.6 step 6), and by the release rules below. So:

- **Unknown, Quarantined and held attempts stay charged.** They keep `claimed` allocations until an edge releases them (I07, V8). A worker whose report says `slots_free: 4` while the control plane charges 3 has `slots − 3 − unmanaged` free here: the worker's own number never frees what the control plane charges. That is "no unknown attempt treated as a free slot" (T22).
- **A28 `supersede` of an Unknown attempt keeps it charged (M3r1 notes; r2-call1, replacing round 2's allocation state).** It takes `mark_lost`'s mechanism (V8), since the old process may still be running: `exec_attempts.held = 1`, its allocations left `claimed`, its workspace lock kept. V8's CHECK widens to `held = 0 OR (phase = 'ended' AND (outcome IS 'lost' OR outcome IS 'superseded'))` (§18.12; `IS`, not `IN`, so a held row with no outcome never passes, as M1's `IS 'lost'` didn't: M3-A r1), and `release_held` and `held_on_block` (`src/control/store.rs:1145`, `:1156`) release it by the same stop or absence proof (§4.6 step 6), or by revocation (below). There's no allocation-level `held` state.
- **Revocation is isolation proof (M3r1-S7).** Revoking a worker fences its runtime instance (A27's wording, "worker revoked and its runtime instance fenced"), so a revoke releases the allocations and workspace lock of every held attempt on that worker (`release_held` for each), in the revoke's transaction; a `mark_lost` or `supersede` of an attempt whose worker is already revoked releases at once. A lost laptop's two Unknown attempts never pin the fleet's `claude` permits for good.
- **An unreachable worker's attempts stay charged** (D2), and it gets no new offer anyway (row 2).
- **Suspended releases its slot, keeps its workspace and pool charge** (A16): A16 releases only `slot:<worker>` and keeps `pool:<provider>:<pool>` charged, so a paused sandbox still counts against the pool's `max` while imposing no compute slot load.
- **Offered charges** (`provisional`): an offer in flight holds its slot and permit, so two offers can't race the last one (T06).
- **Unmanaged agents** (`CapacityNow.unmanaged_agents`, WH-FLEET §7 step 5) count against slots, never against permits. Before a worker's first report after a control-plane restart, `CapacityNow` is unknown: no slots are used beyond its allocation rows (M3r1-S6).
- **Budgets survive a crash.** Allocations are rows: a restarted control plane charges exactly what it charged, and the first pass after `serve` boots runs only after `settle_left` and the embedded link's register (as today), so no queue opens on a half-read budget.

### 18.8 Withdrawing an offer from an unreachable worker (A3w)

An `auto` or `pool` run whose offer went to a worker that then stopped reporting would wait on a closed lid, and I11 says a slow or offline worker can't keep healthy ones from work. M3 adds **A3w** (§27): an attempt with no Bind is withdrawn when all of these hold, checked by `dispatch::withdraw` at the **start** of each pass, under step 1's lock, so the same pass's plan sees what it freed (M3r1-S9b):

- it's Offered, Reserved or Preparing (it ends `not_started`, reason `withdrawn`), or Stopping after a cancel that came before any Bind (it ends `canceled`, reason `canceled_by_owner` or `canceled_by_controller`, as its cancel said) (M3r1-S8);
- no `Bind` was ever issued for it (no `exec_bindings` row and no `bind` command in `exec_outbox` for the attempt): nothing can have been created. Bind is only ever written in A5's commit, so the From set alone implies it; the check stays as a guard;
- its worker's `since_last_exchange_ms ≥ stale_after_ms + withdraw_after_ms` (30 s + 120 s): measured from its last exchange, or, after a control-plane restart with no exchange since, from this control plane's boot (M3r1-S9a); or it's `draining`, `quarantined` or `revoked`; or (**V18**) the attempt is still `Offered`, its `offer` row in `exec_outbox` is still `pending` (never acked), and no new Register or Exchange request has arrived from its worker since that row was queued (or since this control plane's boot) for at least `execution.offer_unacked_after` (default 10 s, hub monotonic clock, M3r1-S9); replying to an already-held exchange refreshes row 2's staleness timestamp only and never counts as a new arrival. A worker that loses an unacked offer to V18 is marked `offer_silent` and treated as unreachable by row 2 until its next request arrival, so the withdrawn run doesn't bounce back to it; another dark worker that hasn't been offered anything yet can still receive an offer until its own V18 withdrawal or the 30 s staleness sweep. For a sandbox worker (§10.9), the `revoked`/`quarantined` check runs immediately, and until the sandbox registers or exchanges after A2 (capped at `execution.sandbox_start_after`, default 600 s, whose expiry ends the attempt with `sandbox_start_timeout` and counts as a requeue against `MAX_REQUEUES`) A3w judges by the provider's link instead of the sandbox's own;
- its run's placement isn't a `pin` to that worker: a pin waits for its worker. (A Stopping attempt is withdrawn even when pinned: its run is canceled, so nothing waits for the worker.)

On a hub restart, workers back off up to 30 s before reconnecting, so pending offers are withdrawn through V18's boot rule once `offer_unacked_after` elapses; that's safe by V16 because each pending `Offer` is rewritten in place as `ReleaseOffer` and a reconnecting worker gets `Void`.

The same transaction releases its allocations; rewrites the attempt's still-pending `offer` and `prepare` rows in `exec_outbox` in place as its `ReleaseOffer {offer, attempt}` (each keeps its `cmd_seq` and `command_id`, still pending), so a reconnecting worker never reserves a dead offer and its command stream has no hole (M3r1-S9d; V16, §10.5); with none pending (the Offer was acknowledged), queues one `ReleaseOffer {offer, attempt}` for the principal holding the offer (its worker; a provider's, in M5), applied on reconnect as §10.6 says; and, for a not-started one, requeues the run through R4, **uncounted** (§27.2) and keeping its `queue_seq` and `queued_at` (M3r1-S5). The run's queue reason is A3w's `withdrawn` text until the next pass places it or writes a different code (M3r1 notes: the edge that requeues writes the reason; afterwards the plan's code wins).

When the worker comes back, Register's verdict for the withdrawn attempt is `Void` (§10.4), so it releases locally. Its `Reserved` or `Prepared` for that attempt, sent before it slept, is stored **`late`** once the run has a newer current attempt (`admit_one` checks `is_late` before `step()`, `src/control/admit.rs:700`), or refused `no_edge` while the withdrawn attempt is still the run's current one (M3r1-S9c). This is the one place elapsed time ends an attempt that never left the control plane's hands; A3's "except for a revoked worker" already does the same for revocation. A3w's core guard holds under every reconnect order: M2-A clears a link's session on any failure (`worker/remote.rs:757`), so a returning worker always registers first.

### 18.9 Account permits

An account is a model provider's login whose concurrent agents are limited: a Claude subscription, a Codex team. **Accounts are a setting**, `execution.accounts` **[decided here]**, so the owner keeps them with the rest of the hub's configuration (Settings, `wh settings`), and the scheduler reads them each pass with no table:

```json
[{"name": "claude", "apps": ["claude-code"], "workers": ["*"], "max": 6},
 {"name": "codex", "apps": ["codex"], "workers": ["studio"], "max": 2}]
```

- An account **applies** to a run on worker W when its `apps` has the run's app and its `workers` has W's label or `*`. Every applying account is charged one permit (class `permit:<name>`, amount 1), provisional at A1, claimed at A2, released with the attempt's other allocations. Most runs charge one account.
- No account applies: no permit needed (an app nobody limited).
- Lowering `max` below what's charged ends nothing: new work waits until enough attempts end.
- Permits are fleet-wide across Review, Build and interactive work (WH-FLEET §7 step 3). An exhausted account queues work even with 200 free slots: row 16 fails for every candidate the account covers.
- A sandbox charges the accounts that name its pool's provider label (`yard`) or `*`.
- **Suspended keeps its permits** (A16 releases the slot only): a woken agent must never find its account full.

### 18.10 Explain

"Why isn't my run placed?" is answered as data, the same for the CLI, the web, the phone and the Mac.

```rust
// src/execution/placement.rs (M3): pure types, shared with clients.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Explanation {
    /// The run, its revision and status when this was computed; all three
    /// none for a preview of a run not made (M3r1-S16).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<RunId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<Revision>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<RunStatus>,
    pub stage: Stage,
    /// The live computation, never the stored `exec_runs.queue_code` (M3r1-S16).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<ReasonCode>,
    pub text: String,                        // one line, by §18.10's tables
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue: Option<QueueView>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub candidates: Vec<CandidateView>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub permits: Vec<PermitView>,
    pub at: String,
}

/// Where a run is in its way to an agent: WH-FLEET §7 step 6's separation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    Held,          // pen away, docket held or closed: nothing is tried
    Eligibility,   // no candidate passes rows 1 to 12
    Capacity,      // eligible, but slots, the reserve or preparation are full (13 to 15)
    Permits,       // an account is at its limit (16)
    Queue,         // placeable, but other flows go first this pass
    Provider,      // offered to a pool; the provider queued it (CapacityQueued)
    Preparation,   // offered, reserved or preparing
    Startup,       // starting: create, wrapper, activation
    Placed,        // running, waiting, suspended, finishing
    Ended,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct QueueView {
    pub priority: Priority,                  // asked
    pub effective: Priority,                 // after aging
    pub waited_ms: u64,
    pub ahead_in_flow: u32,                  // older runs of its own flow still queued
    pub flows: u32,                          // flows with queued work of its class
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CandidateView {
    pub kind: String,                        // `worker` | `pool`
    pub label: String,                       // `studio`, `yard:rex-claude`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker: Option<WorkerId>,
    pub eligible: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasons: Vec<ReasonCode>,            // every failing row, in §18.3's order
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slots: Option<(u32, u32)>,           // (charged + unmanaged, slots); none: unlimited
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rank: Option<Rank>,
    pub score: u32,                          // §18.4's display score; 0 when not eligible
    pub chosen: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PermitView { pub account: String, pub charged: u32, pub max: u32 }

/// A candidate's place in the order (§18.4). Compared field by field, the
/// greater first, except `tie`, which is reversed in the comparison (lower first).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rank {
    pub affinity: u8,                        // 2 holds the lineage, 1 has the repo locally, 0 neither
    pub origin: bool,                        // the submitting endpoint's worker
    pub free_permille: u16,                  // slots free after this run, per 1,000 of its slots; 1,000 when unlimited
    pub tie: String,                         // §18.4's hash: 16 lowercase hex digits; lower wins. A string, so JavaScript clients compare it exactly
}

impl Rank {
    /// The order `plan` takes: (affinity, origin, free_permille) greater first, then `tie` lower first
    /// (16 hex digits compare as their big-endian u64 does).
    pub fn key(&self) -> (u8, bool, u16, std::cmp::Reverse<&str>);
}
```

**The run's code** when it waits is the reason of the candidate that got furthest down §18.3's rows (the one closest to placing), ties by rank: **that candidate is the `<label>` in its text** (M3r1-S16). With no candidate at all, `no_eligible_worker`. A pin's code is its worker's (`pinned_worker_offline`, `pinned_worker_draining`, or the row's). `fair_share` is §18.6's rule. A run on a held docket is `Stage::Held` with its stored reason. Its words while it waits:

| Code | Text |
| --- | --- |
| `pinned_worker_offline` | `Waiting · pinned to <label>, which isn't reporting` |
| `pinned_worker_draining` | `Waiting · pinned to <label>, which is draining` |
| `no_capacity` | `Waiting · no free slot: <label> <used> of <slots>[, <label> <used> of <slots>…]` (eligible workers, by rank) |
| `interactive_reserve` | `Waiting · <label>'s last free slot is kept for interactive work (this run counts as interactive in <minutes> min)` |
| `preparing_full` | `Waiting · <label> is preparing <n> runs already` |
| `permit_exhausted` | `Waiting · the <account> account is at its limit (<charged> of <max>)` |
| `fair_share` | `Waiting · other runs took the free slots first this pass` |
| `project_cap` | `Waiting · <project> has <n> runs live, its limit` |
| `not_in_pool` | `Waiting · no worker in pool <pool> can take it` |
| `missing_tool`, `missing_agent`, `os_mismatch`, `missing_feature` | `Waiting · no worker has <what>` (the first missing thing on the labelled candidate: a tool `rust`; a label `the label gpu`; an app with its model `Claude Code with opus`, without one `Claude Code`; a platform `linux`; a feature by its name) (M3-B r1) |
| `no_source` | `Waiting · no worker has <repo> checked out` |
| `unsupported_mode` | `Waiting · no worker prepares <mode> workspaces` |
| `worker_unreachable` | `Waiting · <label> isn't reporting` (the only candidate) |
| `withdrawn` | `Waiting · taken back from <label>, which stopped reporting` (until the next pass places it, §18.8) |
| `grant_project`, `grant_role` | `Waiting · no worker is allowed <repo or role>`: the repo (`acme/api`), or the role's runs (`builder runs`) (M3-B r1) |
| `disk_low` | `Waiting · <label> is low on disk (<n> MB free)` |
| `no_eligible_worker` | `Waiting · no worker can take it now` |
| `declined_here` | `Waiting · <label> turned it down <n> min ago; no other worker can take it now` |
| `workspace_locked` | `Waiting · its workspace is still held by an earlier attempt` |
| `pen_away` | as M1 (S8) |

**Its words at the other stages (M3r1-S16)**, from the run's current attempt:

| Stage | Text |
| --- | --- |
| `held` | the stored queue text (`pen_away`, `docket_not_writable`) |
| `provider` | `Offered to <pool>, which is making a sandbox[ (<position> in its queue)]` |
| `preparation` | `Offered to <label>[, which isn't reporting: A3w takes it back at <time>]`; for a pin, `…: it starts when <label> is back` |
| `startup` | `Starting on <label>` |
| `placed` | the placement note's text (§18.4) |
| `ended` | `Ended: <outcome words>` |

**What it never says (WH-FLEET §7 step 6).** No other run's docket, repo or title; `fair_share` names none. Labels are the owner's own workers. A run token can't read any of it (§9.6: no route).

**Where.** `GET /api/v1/runs/{run}/placement` answers the `Explanation`, computed off the lock on a reader with the same snapshot code, the dispatcher's current `Facts` and its `Fair`; `wh run why RUN [--json]` prints it (§23.1). A queued run's `queue` (§3.3) keeps the code and text the last pass wrote (when its class changed, V17: the capacity codes are one class), so `RunState` alone says why in one line, possibly with an older capacity code or older numbers; the explanation's `code` is always the live one. `POST /api/v1/placement/preview {spec: RawRunSpec}` normalizes and explains a run that doesn't exist yet, writing nothing (§24): `scheduler::preview`, with `run`, `revision` and `status` none. Where it would start, its text is `Would start on <label> · <how> · <free> of <slots> free` (`<how>`: the placement note's words; `no slot limit` for unlimited slots), as §24.2 shows; on a held docket it's held, with the docket's stored reason (M3-B r1).

```rust
// src/execution/placement.rs (M3r1-S16): one choice in a client's placement picker (§24.1).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PlacementTarget {
    pub kind: TargetKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker: Option<WorkerId>,             // kind worker
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool: Option<String>,                 // kind pool
    pub label: String,                        // `Auto`, `This Mac`, `mbp`, `mac`
    pub reachable: bool,                      // auto and pools: any member reachable
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slots: Option<(u32, u32)>,            // (used, total); none: unlimited, or a pool
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub members: Vec<String>,                 // a host pool's worker labels
    pub note: String,                         // `6 of 8 free`, `isn't reporting`, `draining`
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetKind { Auto, Worker, Pool }

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PlacementTargets { pub targets: Vec<PlacementTarget>, pub default: PlacementDefault }

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PlacementDefault { Auto, Worker { worker: WorkerId }, Pool { pool: String } }
```

### 18.11 Isolated Git workspaces from local clones (M3)

`eligible` refuses every Git workspace today (`src/scheduler/mod.rs`, "prepared from M3 (local clones) and M4 (Build)"), so in M1 and M2 only folder runs exist, and a folder belongs to one Mac (§18.5). For `auto` to mean anything across workers in M3, and for T22 and P02 to run on real placements, M3 prepares the simplest Git mode **[decided here]**: `isolated`, from a clone the worker already has. M4 adds `blind`, `writable`, bundles and checkpoints (§26.4). If the lead prefers to keep all Git preparation in M4, M3's multi-worker placement is proven in the simulator only (§29.3), and nothing else here changes.

| Step | Worker (`src/worker/workspace.rs`, new) |
| --- | --- |
| Capabilities | `WorkspaceCaps.modes ∋ isolated`, `local_clone: true`, and the new `WorkspaceCaps.repos` (§28.2): each `owner/name` whose clone is configured on this Mac, as Build and Review name them (`[repos.<owner/name>] checkout`, `build::config`, `review::config`). Reported by `worker::link`'s capabilities (M3-A, M3r1-B4). Sent at Register; a change re-registers. |
| `Prepare { source: LocalClone { repo } }` | Resolve `repo` to its configured checkout, never to a path from the control plane (WH-FLEET §8). `git fetch --no-tags origin <head>` there with the owner's own access, then `git worktree add --detach <WH_STATE>/worker/ws/<run>.<n> <head>`. Verify `rev-parse HEAD` equals `head`. **Fetches and worktree changes on one clone are serialized** by a per-clone lock in the worker, since the clone is the owner's live Build and Review checkout; a git lock error (`index.lock`, `shallow.lock`) is `PrepareFailed { reason: workspace_locked, permanent: false }`, retried, never permanent (M3r1-S15). |
| Answer | `Preparing` while it fetches (renewing the lease), then `Prepared { cwd, head }`; `PrepareFailed { revision_unavailable, permanent: false }` when the fetch can't find `head`, `{no_source, permanent: true}` when the repo isn't configured here. |
| Release (M3r1-S15) | **An isolated worktree is removed when its attempt ends**, whatever ended it: a receipt's `WorkspaceDisposition::Released`, a `Settle` (the tracker's end of an embedded attempt), a `Void` verdict or `ReleaseOffer` (A3, A3w), a decline, and A6 and A6r's failed preparations. The one exception is an end that keeps it: `retained` (a failure kept for inspection) or, in M4, `kept` for a lineage handoff (§26.5). `Settle` gains `workspace: WorkspaceDisposition` (§28.2); the tracker sends `released` unless the run's policy says otherwise. A **sweeper** (`worker::workspace::sweep`, hourly) removes `retained` worktrees after 7 days and any worktree under `worker/ws/` that no journal row names. It never runs a blanket `git worktree prune` in a clone: of a clone's `worktrees/` entries it drops only its own, those whose `gitdir` resolves to a folder right under the real `worker/ws/`, once that folder is gone (M3-I r1). |

On the control plane, `dispatch::prepare` (`src/control/dispatch.rs:689`) fills `Prepare.source = LocalClone { repo }` for a Git workspace on a worker whose `repos` has it, and the workspace key follows §3.8 exactly (`git:<repo>:isolated:<run>.<n>`): `place_in` builds `git:<repo>:<lineage or run>` today, which M3 corrects. A5's check (prepared head equals the spec's) is already there.

### 18.12 Tables

Added by `control::store::migrate_m3`, called from `store::migrate` right after §5.2's schema, in one `BEGIN; … COMMIT;`. Columns use the `pragma_table_info` check `fleet/store.rs:433` uses, then `ALTER TABLE … ADD COLUMN`; tables and indexes are `IF NOT EXISTS`. Older builds ignore all of it.

```sql
-- exec_runs: fairness and placement facts, set at accept (R1) and kept.
ALTER TABLE exec_runs ADD COLUMN project TEXT;          -- ProjectKey (§18.2); NULL on rows from before M3: backfilled below
ALTER TABLE exec_runs ADD COLUMN priority TEXT;         -- the spec's Priority, for queries
ALTER TABLE exec_runs ADD COLUMN queue_seq INTEGER;     -- set each time it enters Queued (R1, R4, R5) from meta `exec.queue_seq` + 1
ALTER TABLE exec_runs ADD COLUMN queued_at TEXT;        -- set with queue_seq: aging counts from it (§18.6); `queue_since` moves with each new reason
ALTER TABLE exec_runs ADD COLUMN origin_worker TEXT;    -- the submitting endpoint's worker (§18.4), or NULL
ALTER TABLE exec_runs ADD COLUMN queue_stage TEXT;      -- r2-A2: the stored reason's Stage (§18.10), written with queue_code and queue_text; QueueReason.stage reads it
UPDATE exec_runs SET project = CASE json_extract(spec, '$.workspace.kind')
         WHEN 'git' THEN 'repo:' || json_extract(spec, '$.workspace.repo')
         ELSE 'folder:' || json_extract(spec, '$.workspace.path') END
  WHERE project IS NULL;
UPDATE exec_runs SET priority = json_extract(spec, '$.priority') WHERE priority IS NULL;
-- M3-A r1: every run that hasn't ended, once, at the upgrade (meta `exec.m3_at` absent), never on a later open:
UPDATE exec_runs SET queue_seq = rowid, queued_at = COALESCE(queue_since, updated_at) WHERE queue_seq IS NULL AND status <> 'ended';
-- then meta `exec.queue_seq` = MAX(queue_seq), so the next run enters after every old one,
-- and meta `exec.m3_at` = now (§18.5's replays).
CREATE INDEX IF NOT EXISTS exec_runs_queue ON exec_runs(status, desired, queue_seq);

-- exec_workers: a revision for commands and rechecks, raised by §21.7's column trigger,
-- never by a writer (M3r1-B1); the observation a client shows; the negotiated minor (§28.1).
ALTER TABLE exec_workers ADD COLUMN revision INTEGER NOT NULL DEFAULT 1;
ALTER TABLE exec_workers ADD COLUMN obs_quality TEXT NOT NULL DEFAULT 'unknown';  -- current | stale | unreachable | unknown: written by M2-A's freshness sweep on a transition only
ALTER TABLE exec_workers ADD COLUMN minor INTEGER NOT NULL DEFAULT 0;

-- M3r1-B2: every key a worker has held, by enrollment, so a receipt verifies against
-- the key of its own `enrollment`, even after a rotation retired that key.
CREATE TABLE IF NOT EXISTS exec_worker_keys (
  worker_id TEXT NOT NULL REFERENCES exec_workers(worker_id),
  enrollment INTEGER NOT NULL,
  key TEXT NOT NULL,                       -- ed25519:<hex>
  retired_at TEXT,                         -- set when a rotation or re-enrollment replaces it
  PRIMARY KEY (worker_id, enrollment)
);
INSERT OR IGNORE INTO exec_worker_keys (worker_id, enrollment, key)
  SELECT worker_id, enrollment, key FROM exec_workers WHERE key IS NOT NULL;
-- The enrollment that reserved an attempt; `enrollment` follows a rotation (M3r1-S10b).
ALTER TABLE exec_attempts ADD COLUMN first_enrollment INTEGER;
UPDATE exec_attempts SET first_enrollment = enrollment WHERE first_enrollment IS NULL;

-- Charged sums by class, for the recheck (§18.1) and the snapshot.
CREATE INDEX IF NOT EXISTS exec_allocations_class ON exec_allocations(class, state);

-- r2-call1: V8's CHECK widens, so a supersede of an Unknown attempt is held as mark_lost's is (§18.7):
--   CHECK (held = 0 OR (phase = 'ended' AND (outcome IS 'lost' OR outcome IS 'superseded')))   (IS, as M1's: a NULL outcome never passes)
-- SQLite can't change a CHECK in place: migrate_m3 rebuilds exec_attempts inside its transaction,
-- with foreign keys off, before §21.7's triggers are made (M3-A r1): the rows (rowids kept) are copied
-- out to a scratch table, the table is dropped and made again from §5.2's own statement (with the
-- columns migrations add to it), the rows copied back, and §5.2's indexes made again. No
-- ALTER TABLE … RENAME, which would quote the name in sqlite_master: an upgraded store keeps the very
-- statement a new one has. A foreign key the copy would break fails it; one broken before stays as it was.
```

**V8's CHECK (r2-call1).** M3-A changes §5.2's line and `src/control/store.rs`'s schema in the same commit as the rebuild, as §28.2 says for §3's blocks: a fresh store gets the widened CHECK from the schema, an existing one from the rebuild.

**Table classes (§5.6, r2-A4).** `exec_worker_keys` is **Local**, like `exec_workers`: "Every key a worker held, by enrollment: the control plane's own". So are `exec_pools` (§19.5) and `exec_changes` (§21.7). M3-A adds each to `src/fleet/tables.rs` and `docs/fleet.md`'s table.

The pools, invites and change-feed tables are in §19.5 and §21.7. `exec_allocations.class` gains two forms beside `slot:<worker>`: `permit:<account>` (§18.9) and `pool:<provider>:<pool>` (§18.5), and `exec_allocations.state` keeps its values: a held attempt's allocations stay `claimed` (r2-call1, §18.7). No new class needs its own table. R4 keeps a run's `queue_seq` and `queued_at` (M3r1-S5): only R1 and R5 set new ones.

**Receipts by enrollment (M3r1-B2).** A19's receipt check (`verified_receipt`, M2-A's `src/control/admit.rs:1095`) verifies the envelope against `exec_worker_keys.key` for `(receipt.worker, receipt.enrollment)`, retired or not, and requires `first_enrollment ≤ receipt.enrollment ≤ enrollment` for that attempt (a rotation moves `exec_attempts.enrollment` forward, §19.4; `first_enrollment` is the one that reserved it). So an `Ended` signed by the old key and resent after a rotation is admitted, and a retired key can't sign for an attempt reserved after it was retired. Every enrollment and rotation inserts its row and retires the previous one in the same transaction, the embedded worker's rekey included (r2-N1, §19.4).

### 18.13 Settings

Owned by M3-A in `src/settings/registry.rs`, beside `execution.starting_stall`. **Defaults are as the registry stores them (M3-A r1):** a duration in seconds, as every duration setting is (`execution.starting_stall` is `600`), a size in MB; only `execution.aging`, an object, takes words (`10m`) or seconds.

| Key | Default | Where | Meaning |
| --- | --- | --- | --- |
| `execution.slots` | `0` (unlimited) | each worker | This worker's slots (`Limits.slots`, §3.6). |
| `execution.accounts` | `[]` | control plane | Account permits (§18.9). |
| `execution.interactive_reserve` | `1` | control plane | Row 14. |
| `execution.max_preparing` | `4` | control plane | Row 15. |
| `execution.max_offers_per_pass` | `64` | control plane | §18.6's budget. |
| `execution.aging` | `{"normal": "10m", "background": "30m"}` | control plane | §18.6. |
| `execution.project_max_active` | none | control plane | §18.6's optional cap. |
| `execution.min_disk` | `2048` (MB) | control plane | Row 12. |
| `execution.withdraw_after` | `120` (s) | control plane | §18.8: withdrawn at `stale_after` + this after the last exchange. |
| `execution.offer_unacked_after` | `10` (s) | control plane | §18.8 (V18): an unacknowledged `Offered` attempt on a silent worker is withdrawn early after this long with no exchange since it was queued. |
| `execution.sandbox_start_after` | `600` (s) | control plane | §10.9: cap on the provider-link grace after `CapacityReserved` before a sandbox attempt is judged by the sandbox's own link. |
| `execution.declined_for` | `600` (s) | control plane | Row 0 (M3r1-S3). |
| `execution.rex` | `cli` | each worker | §22.3: `cli` until the Api backend is qualified on real hardware, then `auto` (M3-C r1, the lead's decision). |
| `execution.admission` | `{"submit_per_s": 20, "submit_burst": 100, "queued_max": 1000, "queued_per_project": 200}` | control plane | §20.1 (r2-A3). An object: a missing key takes its default; 0 turns that limit off; any other key, or a value that isn't a non-negative integer, is refused when it's set. |
| `execution.events_keep`, `execution.events_drop` | `604800`, `2592000` (s: 7 and 30 days) | control plane | §21.6. |
| `execution.changes_keep` | `604800` (s: 7 days) | control plane | §21.5. |

### 18.14 The clock (M3r1-S17)

Everything here that measures time reads one injectable clock, so the simulator (§29.3) runs A3w's 150 s, row 0's 10 min and T22's 40-minute aging bound in CI with no waiting.

```rust
// src/clock.rs (new, M3-A): crate-level, no I/O beyond the system clock.
pub trait Clock: Send + Sync {
    /// Milliseconds on a monotonic clock from an arbitrary origin, this process only.
    fn mono_ms(&self) -> u64;
    /// The wall clock, RFC 3339 UTC to the millisecond (`crate::time::now_ms`'s format).
    fn wall(&self) -> String;
}
pub struct SystemClock;                              // std::time::Instant and time::OffsetDateTime
#[cfg(any(test, feature = "faults"))]
pub struct FakeClock { /* both clocks moved by `advance(ms)` */ }
```

`Core` holds an `Arc<dyn Clock>` (`Core.clock`, `SystemClock` in `serve`). `Core.clock` in `src/hub.rs` and `mod clock` in `src/main.rs` are M3-A's lines in M3-F's files, and land first (r2-N6). M2-A's `worker_api::Links` takes it in place of `std::time::Instant` for each link's last exchange; `dispatch::facts`, `dispatch::withdraw`, `drive`, the demand build (`waited_ms`, `Declined.ago_ms`) and the liveness sweep read it, never `Instant::now()` or `time::now_ms()` directly.

## 19. Pools and grants (M3)

### 19.1 Pools

A **pool** is a name a run can be placed by (`Placement::Pool { pool }`). There are two kinds, told apart by their names:

| Kind | Name | Defined by | Members |
| --- | --- | --- | --- |
| Host pool | `mac`, `gpu`: `^[a-z0-9][a-z0-9-]{0,31}$` | The owner: `exec_pools` (§19.5), with `wh pools set` | Enrolled host workers (and the embedded one) whose `grant.pools` names it |
| Provider pool | `<provider label>:<template>`, `yard:rex-claude`: it always has a `:` | The provider's `Register.pools` (`PoolOffer`, §3.13), kept in `exec_providers.pools` | The provider's sandboxes, made on demand (§10.9). M3 defines the type and `eligible_pool` only; the provider path is M5's (M3r1-S19). |

A host pool carries its own allowance: `projects` (repo patterns) and `roles`, both empty for "anything its members' grants allow". A run placed by a host pool must pass the pool's allowance and its worker's grant (§18.3 rows 4 and 5). A provider pool's allowance is the provider's grant: its `pools` names which of its offered pools may be used at all, and its `projects` and `roles` apply as for a host.

A pool with members or live runs can't be removed: `DELETE` answers 409 `invalid_state` naming them; an unknown pool is 404 `not_found` (M3r1 notes). Renaming is remove and add. **Each pool has a generation** (`exec_pools.generation`, from meta `exec.pool_gen` + 1 at each create): a pool removed and made again under its name is a new pool, never mistaken for the old one by a client, a recheck or a run placed by it (M3r1 notes).

### 19.2 Grants

`Grant` (§3.6) is what the owner allows a worker or provider, as opposed to what its capabilities say it can do; the scheduler uses both (§18.3). M3 adds one field, and a way to change a grant without re-enrolling.

```rust
// §3.6 Grant, (M3): its existing serde attributes kept (M3r1 notes).
pub struct Grant {
    pub revision: u64,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub projects: BTreeSet<String>,
    pub roles: BTreeSet<RoleKind>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub pools: BTreeSet<String>,
    pub max_slots: u32,                       // 0 or u32::MAX: unlimited (M3r1-S6)
    pub trust: TrustClass,
    /// (M3) Owner-set labels a run's `requires: ["label:<x>"]` matches (§19.3).
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub labels: BTreeSet<String>,
}
```

**Changing a grant.** `POST /api/v1/workers/{worker}/commands {command_id, action: "grant", expected_enrollment, grant, reason}`: under the lock, the named pools must exist (422 `invalid_spec` otherwise), `grant.revision` becomes the stored one + 1, `exec_workers.grant_json` changes (§21.7's column trigger raises `exec_workers.revision` and writes the change row), `exec_audit` gets `grant`. Runs already placed keep going: a narrowed grant ends nothing, as a drain doesn't. The next pass uses the new grant. (A provider's is the same command at `/api/v1/providers/{provider}/commands`, in M5, M3r1-S19.)

**The worker learns it** from `ExchangeResponse.grant` (§28.2): the control plane sets it on the first exchange reply after the change, and on every reply until the worker's next `Register`, whose `Welcome.grant` carries it. **The worker applies a reply's `grant` before any of its commands** (M3r1-S12), so an `Offer` planned under a widened grant, arriving in the same reply, is judged by it. A worker uses its grant only to decline what it may not take (§10.6 `Offer`), and **a decline for a grant reason is never permanent and never counted** (`Declined {reason: grant_role | grant_project | not_in_pool, permanent: false}`, R4 uncounted, §27.2): a grant mismatch is a race the next pass settles, never a reason to end a run.

### 19.3 Labels and `requires`

A run's `requires` (`Placement`'s set, §3.2) is matched by §18.3's rows 7 and 8:

| Entry | Matches |
| --- | --- |
| `os:macos`, `os:linux` | `Capabilities.os` |
| `arch:aarch64`, `arch:x86_64` | `Capabilities.arch` |
| `label:<name>` | `Grant.labels`: set by the owner, never by the worker, so a worker can't claim a label to attract work |
| anything else (`git`, `rust`, `xcode`) | `Capabilities.tools`: the worker's own report |

Label names follow the pool name rule. `wh run start --requires rust --requires label:gpu` and the web's picker (§24) send them.

### 19.4 Invites name pools and labels; rotation (M2-A's Open 6)

`POST /api/v1/workers/invites` (§9.2) takes a `Grant`, so an invite already names pools and labels: the enrolled worker starts with them. M3 checks that each pool exists (422 `invalid_spec`) and adds `--label` to `wh workers invite`.

**Rotation by invite (M3).** §9.2 refuses an invite for a live label (`label_taken`), so a new key today means revoke, invite, enroll (M2-A, deviation 3): the worker's attempts go Unknown at the revoke and its run history has a gap. M3 adds a rotation that proves continuity instead:

```text
POST /api/v1/workers/invites {"label": "mbp", "kind": "host", "rotate": true}
  → 201 {invite, code, expires_at, control, rotates: "<worker id>"}
```

1. **The invite.** `rotate: true` names a live worker by `label`: state `active`, `draining` or `quarantined`; any other is 404 `not_found`. `grant` may be omitted (the worker keeps its own) or given (it replaces the grant at enrollment). Making one first marks the worker's **expired** unused rotation invites dead (`used_at = expires_at`, `used_by = 'expired'`), in the same transaction, so an invite left to expire never blocks the next (M3r1-S11). Then at most one unused rotation invite per worker (`exec_invites_rotate`, §19.5): a second live one is 409 `label_taken` naming the first's expiry. Audited `invite` with `rotate`.
2. **On the worker:** `wh worker rotate [--control ID]` asks for the code with no echo (V14b; `--code -` reads stdin), makes the new key and **writes it to `worker.seed.next` (0600) before sending anything** (M3r1-S10a), then sends `POST /worker/v1/enroll` with the new key and a proof made with the old one:

   ```rust
   // `Enroll` (M2-A's control::enroll; M3-E owns the addition, M3r1-B4), (M3):
   #[serde(default, skip_serializing_if = "Option::is_none")]
   pub prior: Option<Prior>,

   pub struct Prior {
       pub worker: WorkerId,
       pub enrollment: EnrollmentGen,       // the one being replaced
       pub sig: String,                     // base64 Ed25519 by the OLD key over the lines below
   }
   ```

   ```text
   wh-rotate/v1
   <control id>
   <worker id>
   <old enrollment>
   <the new key, ed25519:<hex>>
   <hex sha256 of the code exactly as the Enroll carries it>
   ```

3. **The control plane, under the lock:** the code's hash is an unused, unexpired rotation invite for `prior.worker`; `prior.enrollment` is the worker's current one; `sig` verifies under `exec_workers.key`. Then, in one transaction:
   - the invite is used (`used_by` the worker);
   - `key` becomes the new key, `enrollment` + 1, `connection` 0, `session_id` NULL; `exec_worker_keys` gets the new row and the old one's `retired_at` (M3r1-B2);
   - V14c's archive of the old enrollment's principal stream runs; **every unacked command whose attempt isn't Ended is moved, not copied**, to the new enrollment (`UPDATE exec_outbox SET principal = 'worker:<id>', cmd_seq = <the new enrollment's next>, state = 'pending'`, in their old order, `command_id` unchanged, so `exec_outbox.command_id UNIQUE` holds and the worker's `wj_commands` applies each at most once), (M3r1-S10b, S10c). An `Offer`, `Prepare` or `Bind` is moved like an `Activate`: nothing a live attempt waits for is lost. Commands for Ended attempts are voided, as V14c says;
   - **every attempt on the worker that isn't Ended moves to the new enrollment, whether or not a command moved with it** (r2-N1): `UPDATE exec_attempts SET enrollment = <new> WHERE worker_id = ? AND phase <> 'ended'`. The common case is a Running attempt with nothing unacked: it ends after the rotation, and its receipt (the new key, the new enrollment) verifies by §18.12's rule;
   - `exec_audit` gets `rotate`.

   **Its attempts keep their phases** (the same machine and journal continue): their observation becomes `unknown {unreconciled}` until the new enrollment's `Register`, whose inventory gives each its verdict, as after any reconnect. The reply is `Enrolled`, signed as V14h says.

   **A replayed rotation is idempotent (M3r1-S10a).** An `Enroll` whose code is a rotation invite already used by this same worker, with this same new key, isn't refused: the control plane signs and returns the same `Enrolled` again (same enrollment), and changes nothing. So a lost reply, or a crash before the worker renamed `worker.seed.next`, is recovered by sending the same request again.
4. **The worker:** checks `Enrolled` (V14h), then renames `worker.seed.next` over `worker.seed` (atomic, as `leave --new-key` does, M2-A r2 N8), swaps the key in `ReceiptSigner`, pins the new enrollment, and registers. **At boot, a pending rotation is finished by resending it, never by guessing (r2-call5, replacing round 2's register with the next key).** Step 2 also writes the `Enroll` it sends, code included, to `worker.enroll.next` (0600) beside `worker.seed.next`, both before the request leaves. At boot, if both are there, the worker sends that same `Enroll` again:
   - **A committed rotation** is answered by the idempotent replay above with the same `Enrolled`. The worker verifies it (V14h), renames `worker.seed.next` over `worker.seed`, deletes `worker.enroll.next`, and goes on as above.
   - **A definite refusal** means the rotation never committed: the signed 403 for a code that's used by another key or expired unused, or a signed `not_enrolled` (V14e) after the request authenticated. The worker deletes both files and keeps its old key.
   - **Anything else** (a transport failure, a 5xx, a 429) backs off and sends the same `Enroll` again.
   - **The worker never registers with the next key before an `Enrolled` for it verifies.** So a crash at any point leaves it on exactly one key that the control plane holds for it.

   **The embedded worker's rekey moves its enrollment too (r2-N1).** `wh worker leave --new-key` on the hub's own Mac (M2-A r2 N8) makes a new key, and `embedded::rekeyed` (M3-E) applies it in one transaction as step 3 does, with no invite or `prior` (the process that holds the old key is the one asking): `key` becomes the new key, `enrollment` + 1, `exec_worker_keys` gets the new row and retires the old one, every attempt of the embedded worker that isn't Ended moves to the new enrollment with its unacked commands, and `exec_audit` gets `rotate`. M2-A's `enroll_embedded` updates only `key` on a conflict, so without this the embedded worker stays at enrollment 1 for good and §18.12's rule can't tell its old receipts from its new ones.

A rotation with a missing or failing `prior` is 403 with nothing said, as a bad code is. A worker pinned to more than one remote control plane is refused locally (`wh worker rotate` names them): its one key serves every pin, so the others would lose it. A lost key can't rotate: revoke, invite and enroll stay the path for it, and its attempts go Unknown as §10.3 says. **A quarantined worker stays quarantined through a rotation** until the owner revokes it (M3r1-S10): rotation is never a remedy for a clone, where two machines hold one key and either could rotate it.

### 19.5 Tables

```sql
CREATE TABLE IF NOT EXISTS exec_pools (    -- host pools (§19.1); provider pools are in exec_providers.pools
  name TEXT PRIMARY KEY,                   -- ^[a-z0-9][a-z0-9-]{0,31}$
  description TEXT,
  projects TEXT NOT NULL DEFAULT '[]',     -- JSON repo patterns; [] = any
  roles TEXT NOT NULL DEFAULT '[]',        -- JSON RoleKinds; [] = any
  generation INTEGER NOT NULL,             -- meta `exec.pool_gen` + 1 at each create (M3r1 notes)
  revision INTEGER NOT NULL DEFAULT 1,     -- +1 on every change, by §21.7's trigger
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);

ALTER TABLE exec_invites ADD COLUMN rotates TEXT;          -- the worker a rotation invite names (§19.4), else NULL
CREATE UNIQUE INDEX IF NOT EXISTS exec_invites_rotate ON exec_invites(rotates) WHERE rotates IS NOT NULL AND used_at IS NULL;

ALTER TABLE exec_providers ADD COLUMN revision INTEGER NOT NULL DEFAULT 1;  -- raised by §21.7's trigger; for commands' expected_revision (M5)
```

`exec_pools` is **Local** (§5.6): the `TABLES` list and `docs/fleet.md`'s table get its row ("Host pools the owner defined") in the same commit.

### 19.6 Routes and commands

| Method and path | Body | Success | Errors |
| --- | --- | --- | --- |
| `GET /api/v1/pools` | | **200** `{pools: [PoolView]}`: host pools and provider pools | |
| `PUT /api/v1/pools/{name}` | `{command_id, description?, projects?, roles?, expected_revision?}` | **200** `PoolView`. With `expected_revision` absent it creates, and is 409 `stale_revision` if the pool exists (no blind overwrite); with it, it updates that revision (M3r1 notes). `command_id` replays through `exec_owner_commands` (subject `pool:<name>`). | 409 `stale_revision`; 422 a bad name |
| `DELETE /api/v1/pools/{name}` | `{command_id, expected_revision}` | **200** `{removed: name}` | 404 `not_found`; 409 `stale_revision`, `invalid_state` (members or live runs, named) |
| `POST /api/v1/workers/{worker}/commands` | gains `action: "grant"` with `grant` | **200** `WorkerView` | as M2, plus 422 an unknown pool |
| `POST /api/v1/workers/invites` | gains `rotate?: bool` | **201** gains `rotates` | 404 rotate of no live worker; 409 a second rotation |
| (M5) `GET /api/v1/providers…`, `POST /api/v1/providers/{provider}/commands` | `{command_id, action: "drain" \| "undrain" \| "revoke" \| "grant", expected_revision, reason, grant?}` | **200** `ProviderView` | as for workers. Not built in M3 (M3r1-S19). |

`PoolView` (`src/execution/views.rs`, M3r1-B4) is `{name, kind: "host" | "provider", generation, provider?, description?, projects, roles, members: [{worker, label, state}], offer?: PoolOffer, revision}`. CLI (§23.1): `wh pools ls|show|set|rm`, `wh workers grant WORKER [--projects P]… [--roles R]… [--pool P]… [--label L]… [--slots N] [--reason TEXT]`, `wh workers invite NAME --rotate`, `wh worker rotate`. `wh providers …` waits for M5.

## 20. Admission limits (M3)

§10.8 says an overloaded control plane answers 429 to new runs and registers; only registers have a limit (8 at once, M2-A's Open 5). M3 sets the run limits and how `retry_after_ms` is chosen.

### 20.1 What's limited

| Limit | Default | Checked | Answer |
| --- | --- | --- | --- |
| New runs per submitter | token bucket, 20 per second, burst 100, per `Submitter` principal (`owner`, `controller:review`, `controller:build`) | `dispatch::submit_spec`, after normalization, off the lock (M3r1-S18): every surface reaches it, the legacy start route included (`start.rs` calls `submit_spec`, not `submit`) | 429 `admission_pressure`, `retry_after_ms` = the time to the next token + 0–250 ms jitter |
| Queued runs, fleet-wide | 1,000 with `status = queued` | the same place, by a reader: `SELECT COUNT(*) FROM exec_runs WHERE status = 'queued'` (`exec_runs_status`) | 429, `retry_after_ms` = 5,000 + 0–1,000 ms jitter |
| Queued runs per project | 200 | the same place, with the project key normalization just made (the canonical path and `checks::target`'s repo mapping, §18.2: why the check is after normalization, M3r1-S18): `… AND project = ?` | 429, the same wait |
| Registers at once | 8 (M2) | M2-A's semaphore in `worker_api::Links` (`MAX_REGISTERS`), which **stays there**, owned by M3-E (M3r1-B4) | 429, `retry_after_ms` = 500 + 250 × min(6, the registers refused in the last second) + 0–500 ms jitter: `Links` counts refusals in a one-second window, since a `try_acquire` has no queue to measure (M3r1-S18). M3 replaces M2-A's flat 500–2,000. |
| A worker's request rate | M2-A's token bucket (100/s, burst 400) | M2-A | unchanged |

`execution.admission` holds the first three's values, as §18.13's JSON (r2-A3): `submit_per_s` and `submit_burst` for the bucket, `queued_max` and `queued_per_project` for the counts. **`control::admission::Admission` covers runs only** (M3r1-B4): the token buckets, held by `Shared.admission` (`src/hub.rs`, M3-F) behind its own leaf `Mutex`, never under the hub lock (S6). The counts are approximate by design: two submits can both pass a count of 999 (the bucket bounds how far over it goes).

### 20.2 What's never refused with 429

- A replay: a `(principal, request_id)` already in `exec_requests` answers its stored body (§9.1) before any limit is checked. The check is a reader query, off the lock.
- Owner commands on existing runs and workers (cancel, retry, resolve, mark lost, drain, grant): they free capacity or change nothing's size. Retry makes an attempt, not a run.
- An exchange carrying control-lane traffic (§10.8), `tokens/claim`, blob GETs, the local endpoint's routes, `/agent/v1/*`.
- Reads.

### 20.3 The answer

```http
HTTP/1.1 429 Too Many Requests
retry-after: 6
content-type: application/json

{"error":{"code":"admission_pressure","message":"Wheelhouse has 1000 runs waiting: try again in a few seconds.","retry":"later","correlation":"5b1e09c2","retry_after_ms":5412}}
```

`retry-after` is `retry_after_ms` in whole seconds, rounded up. The legacy start route (`POST /api/agents/start`) answers the same status and `retry-after` in its own body shape, as it does for its other codes (`start.rs`'s `Answer::coded`, §7.2): `{"error": "<the message>", "code": "admission_pressure", "retry_after_ms": 5412}`, where `error` is the message string, not an object (r2-N7). M3-F owns it (r2-N6).

**Callers.** `wh run start` and `wh start` wait `retry_after_ms` and send again with the same request ID, for up to 30 s in all, printing `Wheelhouse is busy: trying again in 6 s`, then exit 2 with the request ID. Review and Build (M4 controllers) treat 429 as "not this tick": the next tick submits again with the same request ID. The web and phone show the message and a retry button that reuses the request ID.

## 21. The change feed and snapshot (M3)

M1 and M2 clients learn of changes from `/api/events` hints and re-read (`{"type": "run", …}`, §9.2; M2-E's `RunBook`). M3 adds WH-FLEET §4's `GET /api/v1/snapshot` and `GET /api/v1/changes`: a consistent starting point, then ordered changes from a cursor, with an explicit answer when a cursor is too old.

### 21.1 Subjects, and what orders them (M3r1-B1)

A change names a **subject** and, when served, carries the subject's current object. **The feed orders a subject's changes by the change row's `seq`, never by the object's revision** (M3r1-B1): a run's object (`RunState` with its attempts) changes when `exec_runs.revision` doesn't (an observation goes `unreachable`, a binding fills in, an allocation is held), so the revision can't order them. Each change row is written by a trigger (§21.7), so no writer has to remember one. Revisions keep their meaning for commands: `expected_revision` compares `exec_runs.revision` (desired and status), so an observation flip never makes a command stale.

| Subject | Object (types in `src/execution/`, builders in `control::views`, M3-A, M3r1-B4) | Change rows come from | Removed when |
| --- | --- | --- | --- |
| `run:<id>` | `RunState` with attempts, `permitted` (§9.2) and (M4) `results` | `exec_runs` (insert; `revision`), `exec_attempts`, `exec_bindings`, `exec_allocations` (insert, or an update of a column a view shows), (M4) `exec_results` (insert, r2-N3) | never (an ended run stays) |
| `worker:<id>` | `WorkerView` (§23.2) | `exec_workers` (insert; `state`, `grant_json`, `label`, `enrollment`, `key`, `capabilities`, `obs_quality`, `minor`); **`exec_attempts` and `exec_allocations` of the attempts it holds** (its `charged` and `attempts`, r2-N3) | revoked |
| `provider:<id>` (M5) | `ProviderView` (§23.2) | `exec_providers` (insert; `state`, `grant_json`, `label`, `enrollment`, `pools`) | revoked |
| `pool:<name>` | `PoolView` (§19.6) | `exec_pools` (insert, update, delete); **a member's `state` or `grant_json` change, for each pool in its grant before or after** (its `members`, r2-N3) | deleted |
| `docket:<D-n>` | `{docket, head, status}`: a hint, `head` the journal number of its last entry, its change row's revision (M3-A r1); clients read the docket as today | `entries` (insert), except bulk imports (§21.7) | never |
| `effect:<id>` (M4) | `EffectView` (§25.3) | `exec_effects` (insert; `revision`) | never |
| `lineage:<name>` (M4) | `LineageView` (§28.4) | `exec_lineages` (insert; `revision`) | never |

**Effect and lineage revisions are raised by their writers (r2 notes).** `control::effects` and `control::lineages` raise `exec_effects.revision` and `exec_lineages.revision` on every change to a row, in the transaction whose trigger writes the change row, as `put_run` does for runs: their revisions are what owner commands compare (`expected_revision`). Workers, providers and pools have column triggers instead (§21.7).

**What the feed doesn't track, on purpose (r2-N3).** `WorkerView.capacity`, `WorkerView.link` and an observation's age (`obs_at`, and `age_ms` built from it) change with every exchange: a change row for each would be one per worker every 10 s. No change row follows them. A client shows them as of its last read, renders an age from its timestamp locally, and re-reads `GET /api/v1/workers/{worker}` (or the run) every 10 s while a view showing them is open. A transition that matters (`obs_quality` going `stale` or `unreachable`, a drain) is a column the triggers do watch.

### 21.2 Types (`src/execution/feed.rs`)

```rust
/// Opaque to clients: `c1.<epoch: 16 hex>.<seq: decimal>`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Cursor(pub String);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Subject {
    Run { run: RunId },
    Worker { worker: WorkerId },
    Provider { provider: ProviderId },
    Pool { pool: String },
    Docket { docket: String },
    Effect { effect: EffectId },            // M4-A adds it with `EffectId` (§25.3)
    Lineage { lineage: String },            // M4-A adds it (§26.5)
    /// A subject this client doesn't know (a newer server's): skipped, never an error.
    #[serde(other)]
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeOp { Upsert, Remove }

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Change {
    /// What orders it (M3r1-B1): its row in exec_changes; in a snapshot page,
    /// the snapshot's cursor seq, so any later change replaces it.
    pub seq: u64,
    pub subject: Subject,
    pub op: ChangeOp,
    pub revision: u64,                       // the object's own revision, as served: for display and commands, never for ordering
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub object: Option<serde_json::Value>,   // none for a removal
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SnapshotPage {
    pub cursor: Cursor,                      // the same on every page of one snapshot: where its changes start
    pub items: Vec<Change>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page: Option<String>,                // the next page's token; none on the last
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChangesPage {
    pub changes: Vec<Change>,
    pub next: Cursor,
    pub more: bool,                          // more rows past `next`: ask again at once
}
```

### 21.3 `GET /api/v1/snapshot`

`?kinds=run,worker,pool,docket,effect,lineage&docket=D-12&limit=200&page=<token>`. M4-G owns the `effect` and `lineage` additions to `control::changes` (r2-N3, N6). Owner only, on the existing listeners (§9.1), read through `Store::readers()`, never the hub lock.

1. **Page one** reads `MAX(seq)` from `exec_changes` **first**, and makes that the snapshot's `cursor`. Then it reads current objects: live runs, plus runs that ended in the last 7 days (with `docket=`, every run on that docket); every worker and pool not removed; open dockets' hints; and (M4, r2-N3) every effect not settled or settled in the last 7 days, and every lineage not `ended`. In kind order (`run`, `worker`, `pool`, `docket`, `effect`, `lineage`), then by id, up to `limit` (≤ 500). Each item's `seq` is the cursor's.
2. **Later pages** carry `(cursor, kind, last id)` in their token, and read objects after it. They read current state, not state as of the cursor.
3. **No hole.** Anything that changed after the cursor was read has a change row after it, so the first `changes` call from `cursor` delivers it, even if a page already showed it. Clients keep the object from the higher `seq` (§21.8), so seeing a newer object twice is harmless. This is the "no hole between last page and first delta" WH-FLEET §4 asks for, without holding a read transaction across requests.
4. A page token from another epoch, or whose cursor fell below the floor or above `MAX(seq)` (§21.5), is 410 `cursor_expired`.
5. **(M3-D r1)** A subject whose object can't be built from what the store holds (a grant that isn't JSON) is left out of the page and logged with a correlation; the page is served. A provider's pool is left out until M5 serves its change rows (§17.2).

### 21.4 `GET /api/v1/changes`

`?cursor=<c>&limit=500&wait_ms=25000&kinds=…&docket=…`.

1. Parse the cursor: another epoch, `seq < floor`, or **`seq > MAX(seq)`** (a store restored by copying keeps its sequence below a client's cursor, M3r1-S14) is **410** `cursor_expired` ("Take a fresh snapshot"). A malformed one is 400.
2. Read rows with `seq > cursor's seq`, in order, up to `limit` rows **scanned**, keeping those that match `kinds` and `docket`. **Collapse:** a subject that appears more than once in the page is sent once, at its last row's place. Each change's `object` is the subject's current one, read in the same read transaction. **(M3-D r1)** A subject whose object can't be built is sent as a `remove` and logged with a correlation; only the database's own failure (busy, full, broken) fails a page, as 503.
3. `next` is the cursor of **the highest seq scanned**, matched or not (M3r1-S14), so a filtered poll never rescans the tail; `more` says whether a row past it exists.
4. **Long poll.** With no matching row after the cursor: **arm** the wait on `Store::changed` first (`Notify::notified()` created and enabled before reading, since `notify_waiters` doesn't reach a waiter that arms later), **then** read once more, release the reader, and wait up to `wait_ms` (≤ 25,000) (M3r1-S14). Answer an empty page at the deadline. A new request from the same client replaces nothing: they're independent reads.
5. Every page rechecks the caller (WH-FLEET §4: "recheck grants on every page"). In M3 the only principal with access is the owner; a run token gets 403 (§9.6 has no route here).

`/api/events` gains a hint `{"type": "changes", "seq": N}` after each commit that wrote a change row, coalesced to at most one per 250 ms, so a client holding no long poll knows to ask. M1's `{"type": "run", …}` event stays through M3 for clients that haven't moved (M2-E's `RunBook` until M3-G moves it), and is dropped in M4.

### 21.5 Feed compaction and epochs

- **Floor.** `control::compact::changes`, hourly, deletes `exec_changes` rows older than `execution.changes_keep` (7 days) but always keeps the newest 100,000, in batches of 5,000 per transaction under the lock. It writes meta `exec.changes_floor` = the lowest kept `seq` − 1. A cursor below it gets 410.
- **What goes, exactly (M3-D r1).** Only a prefix by `seq`: a row's age is its `at` (the subject's `updated_at`, or an entry's `at`, when the trigger wrote it), so an old row after a young one waits, and the floor says exactly what's gone. A row whose `at` is older than its writing (an observation's flip keeps its attempt's `updated_at`) may go sooner than 7 days after it was written: never a silent hole, at worst an earlier 410. At least the newest row always stays, and the feed's `MAX(seq)` is read as never below the floor, so a snapshot's cursor is never one that's already 410.
- **Epoch.** Meta `exec.changes_epoch`, 16 random hex digits, made by the migration. Every older cursor gets 410 once it changes. A new epoch never reuses an old one's sequence within one store: `seq` is `AUTOINCREMENT`.
- **A restored store rotates it (M3r1-S14).** At its first open the hub writes a random `exec.store_instance` (32 hex) into `meta` and a copy into `<WH_STATE>/store-instance`, a file beside the database, outside it. At every open, `Store::open` compares them: a database copied from a backup brings an old `store_instance` that doesn't match the file (or there's no file), so the hub makes a new epoch, a new `store_instance` in both places, and raises `exec.authority` (WH-FLEET §13), before serving anything. And `wh store restore <backup>` (the CLI is M3-F's, `Store::restore_from` M3-A's), run with the hub stopped, copies the backup into place and does the same explicitly, saying so.
- **What the check sees, and what it can't (M3-A r1).** A store older than M3 copied over an M3 store (no `exec.store_instance`, the file present) rotates too. `restore_from` copies the backup beside the store, checks it (`meta` and `entries`, SQLite's `quick_check`) and rotates the copy before anything is replaced; then the live store and its `-wal` and `-shm` move aside as `wheelhouse.db.before-restore`, and it says when the copy's `exec.control_id` differs. A whole-folder restore (Time Machine, `cp -R` of `WH_STATE`) brings the file with it, so it can't be told from a restart: `wh store restore` is the supported path, and after a folder restore the owner runs `wh store rotate` (M3-F), which rotates the epoch and raises the authority as a restore does.

### 21.6 Compacting the event store (§10.5's "M3")

`exec_events.bytes` grows with every worker event and has no bound in M2. M3 compacts it in two steps, by `control::compact::events`, hourly, in batches under the lock:

| After | For | Becomes | A resend of that `(stream, seq)` |
| --- | --- | --- | --- |
| `execution.events_keep` (7 days) | events of attempts Ended that long ago, and principal-stream events acked that long ago | `bytes = ''`; `digest`, `event_id`, `disposition`, `reason`, `entry` kept: a **tombstone** | Same digest: the duplicate's stored disposition, as today. Another digest: stored `conflict` (A26 has no row for an Ended attempt, so nothing moves), as today. |
| `execution.events_drop` (30 days) | the same, and every row of an enrollment V14c archived | the rows are deleted; `exec_cursors.floor` = the stream's committed cursor | **Below the floor:** `seq ≤ floor` is acknowledged (the cursor answered again), admitted nowhere, counted as `stale`, and logged with reason `below_floor` (M3r1 notes: not "stale epoch", which is the feed's word). Nothing is stored. |

```sql
ALTER TABLE exec_cursors ADD COLUMN floor INTEGER NOT NULL DEFAULT 0;  -- events at or below it were dropped (§21.6)
```

**Batches and their cost (M3-D r1).** Each batch holds to 5,000 rows and 2 MiB of event bytes (its first row always goes, however large), in its own transaction under the lock, which is let go between batches. Ended attempts are found by an index of their own, made at every open right after `migrate_m3`, partial so no query of another phase reads it (the attention list keeps `exec_attempts_active`):

```sql
CREATE INDEX IF NOT EXISTS exec_attempts_ended ON exec_attempts(ended_at) WHERE phase = 'ended';
```

A held attempt (V8) keeps its events whole until it's released; a live stream a conflict stopped keeps its marker, as a tombstone, so it stays stopped. Every resend found at or below a floor is counted (`compact::below_floor_seen`), and compaction's hourly log line gives the hour's count.

Receipts aren't events: their blobs, named by the record, are never compacted. An event whose `entry` names a record entry loses only its bytes; the entry has everything a reader needs. A worker's journal trims on ack as it does now (§10.5), so the only thing a below-floor resend can be is a worker restored from an old backup, which §10.4's Register reconciles anyway. The floor's check is a line in `admit::batch` (M3-B's file), sent by M3-D (M3r1-B4).

### 21.7 Tables and triggers

```sql
CREATE TABLE IF NOT EXISTS exec_changes (
  seq INTEGER PRIMARY KEY AUTOINCREMENT,
  subject TEXT NOT NULL,                   -- run:<id> | worker:<id> | provider:<id> | pool:<name> | docket:<D-n> | effect:<id> | lineage:<name>
  revision INTEGER NOT NULL,               -- the subject's revision when the row was written (display only)
  op TEXT NOT NULL CHECK (op IN ('upsert', 'remove')),
  docket TEXT,                             -- for `docket=`: a run's, a docket's, an effect's, a lineage's (r1)
  at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS exec_changes_subject ON exec_changes(subject, seq);
```

**The triggers, exactly (M3-A r1).** The block below is `control::store::M3_TRIGGERS` word for word; a test compares the two, as §5.2's block is compared with `SCHEMA`. `migrate_m3` makes each one again at every open (dropped and made in its transaction), so a store never keeps an older text of one. What they add to round 3's text, each authorized in review r1:

- **Every update trigger fires on a new value only:** `WHEN OLD.x IS NOT NEW.x` for each column it watches. A write of the same value (the tracker rewriting an attempt's `obs_quality = 'current'` with a new `obs_at`, a register rewriting the same capabilities) writes no row, as §21.1 asks.
- **A worker's row that an attempt or an allocation writes is a `remove` once the worker is revoked**, as the worker's own row is: otherwise a revoke's A3 or A22, committed after the revoke's own `remove`, brings the worker back in every client.
- **A new worker writes its pools' rows** (an enrollment whose grant names a pool changes its `members`), and **a worker's rename** writes its pools' rows and a run row for each run with a live or held attempt on it (`AttemptState.worker_label`). **A binding's `instance`** is watched.
- **A grant that isn't JSON names no pool** (`json_valid`): it never stops a write to its worker, a revoke included.
- **`exec_changes_pool_gone`'s `at` is the pool's `updated_at`**, which `control::store::delete_pool` sets from the `Clock` just before it deletes; a trigger can't read the clock.

```sql
CREATE TRIGGER IF NOT EXISTS exec_changes_run_new AFTER INSERT ON exec_runs BEGIN
  INSERT INTO exec_changes(subject, revision, op, docket, at) VALUES ('run:' || NEW.run_id, NEW.revision, 'upsert', NEW.docket, NEW.updated_at);
END;
CREATE TRIGGER IF NOT EXISTS exec_changes_run AFTER UPDATE OF revision ON exec_runs WHEN OLD.revision IS NOT NEW.revision BEGIN
  INSERT INTO exec_changes(subject, revision, op, docket, at) VALUES ('run:' || NEW.run_id, NEW.revision, 'upsert', NEW.docket, NEW.updated_at);
END;

CREATE TRIGGER IF NOT EXISTS exec_changes_attempt_new AFTER INSERT ON exec_attempts BEGIN
  INSERT INTO exec_changes(subject, revision, op, docket, at)
  SELECT 'run:' || r.run_id, r.revision, 'upsert', r.docket, NEW.updated_at FROM exec_runs r WHERE r.run_id = NEW.run_id;
  INSERT INTO exec_changes(subject, revision, op, docket, at)
  SELECT 'worker:' || w.worker_id, w.revision, CASE w.state WHEN 'revoked' THEN 'remove' ELSE 'upsert' END, NULL, NEW.updated_at FROM exec_workers w
  WHERE w.worker_id = NEW.worker_id;
END;
CREATE TRIGGER IF NOT EXISTS exec_changes_attempt AFTER UPDATE OF phase, prior_phase, reason, revision, held, worker_id, placement,
    obs_quality, obs_reason, outcome, end_reason, exit, receipt, enrollment ON exec_attempts
  WHEN OLD.phase IS NOT NEW.phase OR OLD.prior_phase IS NOT NEW.prior_phase OR OLD.reason IS NOT NEW.reason OR OLD.revision IS NOT NEW.revision
    OR OLD.held IS NOT NEW.held OR OLD.worker_id IS NOT NEW.worker_id OR OLD.placement IS NOT NEW.placement OR OLD.obs_quality IS NOT NEW.obs_quality
    OR OLD.obs_reason IS NOT NEW.obs_reason OR OLD.outcome IS NOT NEW.outcome OR OLD.end_reason IS NOT NEW.end_reason OR OLD.exit IS NOT NEW.exit
    OR OLD.receipt IS NOT NEW.receipt OR OLD.enrollment IS NOT NEW.enrollment BEGIN
  INSERT INTO exec_changes(subject, revision, op, docket, at)
  SELECT 'run:' || r.run_id, r.revision, 'upsert', r.docket, NEW.updated_at FROM exec_runs r WHERE r.run_id = NEW.run_id;
  INSERT INTO exec_changes(subject, revision, op, docket, at)
  SELECT 'worker:' || w.worker_id, w.revision, CASE w.state WHEN 'revoked' THEN 'remove' ELSE 'upsert' END, NULL, NEW.updated_at FROM exec_workers w
  WHERE w.worker_id = NEW.worker_id;
END;

CREATE TRIGGER IF NOT EXISTS exec_changes_binding_new AFTER INSERT ON exec_bindings BEGIN
  INSERT INTO exec_changes(subject, revision, op, docket, at)
  SELECT 'run:' || r.run_id, r.revision, 'upsert', r.docket, NEW.updated_at FROM exec_runs r WHERE r.run_id = NEW.run_id;
END;
CREATE TRIGGER IF NOT EXISTS exec_changes_binding AFTER UPDATE OF state, generation, instance, session, window, block, label, agent_session ON exec_bindings
  WHEN OLD.state IS NOT NEW.state OR OLD.generation IS NOT NEW.generation OR OLD.instance IS NOT NEW.instance OR OLD.session IS NOT NEW.session
    OR OLD.window IS NOT NEW.window OR OLD.block IS NOT NEW.block OR OLD.label IS NOT NEW.label OR OLD.agent_session IS NOT NEW.agent_session BEGIN
  INSERT INTO exec_changes(subject, revision, op, docket, at)
  SELECT 'run:' || r.run_id, r.revision, 'upsert', r.docket, NEW.updated_at FROM exec_runs r WHERE r.run_id = NEW.run_id;
END;

CREATE TRIGGER IF NOT EXISTS exec_changes_allocation_new AFTER INSERT ON exec_allocations BEGIN
  INSERT INTO exec_changes(subject, revision, op, docket, at)
  SELECT 'run:' || r.run_id, r.revision, 'upsert', r.docket, NEW.updated_at FROM exec_runs r WHERE r.run_id = NEW.run_id;
  INSERT INTO exec_changes(subject, revision, op, docket, at)
  SELECT 'worker:' || w.worker_id, w.revision, CASE w.state WHEN 'revoked' THEN 'remove' ELSE 'upsert' END, NULL, NEW.updated_at FROM exec_workers w
  WHERE w.worker_id = (SELECT worker_id FROM exec_attempts WHERE run_id = NEW.run_id AND n = NEW.n);
END;
CREATE TRIGGER IF NOT EXISTS exec_changes_allocation AFTER UPDATE OF state, amount ON exec_allocations
  WHEN OLD.state IS NOT NEW.state OR OLD.amount IS NOT NEW.amount BEGIN
  INSERT INTO exec_changes(subject, revision, op, docket, at)
  SELECT 'run:' || r.run_id, r.revision, 'upsert', r.docket, NEW.updated_at FROM exec_runs r WHERE r.run_id = NEW.run_id;
  INSERT INTO exec_changes(subject, revision, op, docket, at)
  SELECT 'worker:' || w.worker_id, w.revision, CASE w.state WHEN 'revoked' THEN 'remove' ELSE 'upsert' END, NULL, NEW.updated_at FROM exec_workers w
  WHERE w.worker_id = (SELECT worker_id FROM exec_attempts WHERE run_id = NEW.run_id AND n = NEW.n);
END;

CREATE TRIGGER IF NOT EXISTS exec_changes_worker_new AFTER INSERT ON exec_workers BEGIN
  INSERT INTO exec_changes(subject, revision, op, docket, at) VALUES ('worker:' || NEW.worker_id, NEW.revision, 'upsert', NULL, NEW.updated_at);
  INSERT INTO exec_changes(subject, revision, op, docket, at)
  SELECT 'pool:' || p.name, p.revision, 'upsert', NULL, NEW.updated_at FROM exec_pools p
  WHERE json_valid(NEW.grant_json) AND p.name IN (SELECT value FROM json_each(NEW.grant_json, '$.pools'));
END;
CREATE TRIGGER IF NOT EXISTS exec_changes_worker AFTER UPDATE OF state, grant_json, label, enrollment, key, capabilities, obs_quality, minor ON exec_workers
  WHEN OLD.state IS NOT NEW.state OR OLD.grant_json IS NOT NEW.grant_json OR OLD.label IS NOT NEW.label OR OLD.enrollment IS NOT NEW.enrollment
    OR OLD.key IS NOT NEW.key OR OLD.capabilities IS NOT NEW.capabilities OR OLD.obs_quality IS NOT NEW.obs_quality OR OLD.minor IS NOT NEW.minor BEGIN
  UPDATE exec_workers SET revision = revision + 1 WHERE worker_id = NEW.worker_id;
  INSERT INTO exec_changes(subject, revision, op, docket, at)
  VALUES ('worker:' || NEW.worker_id, NEW.revision + 1, CASE NEW.state WHEN 'revoked' THEN 'remove' ELSE 'upsert' END, NULL, NEW.updated_at);
  INSERT INTO exec_changes(subject, revision, op, docket, at)
  SELECT 'pool:' || p.name, p.revision, 'upsert', NULL, NEW.updated_at FROM exec_pools p
  WHERE p.name IN (SELECT value FROM json_each(CASE WHEN json_valid(NEW.grant_json) THEN NEW.grant_json ELSE '{}' END, '$.pools')
                   UNION SELECT value FROM json_each(CASE WHEN json_valid(OLD.grant_json) THEN OLD.grant_json ELSE '{}' END, '$.pools'))
    AND (NEW.state IS NOT OLD.state OR NEW.grant_json IS NOT OLD.grant_json OR NEW.label IS NOT OLD.label);
  INSERT INTO exec_changes(subject, revision, op, docket, at)
  SELECT DISTINCT 'run:' || r.run_id, r.revision, 'upsert', r.docket, NEW.updated_at FROM exec_runs r JOIN exec_attempts a ON a.run_id = r.run_id
  WHERE a.worker_id = NEW.worker_id AND (a.phase <> 'ended' OR a.held = 1) AND NEW.label IS NOT OLD.label;
END;

CREATE TRIGGER IF NOT EXISTS exec_changes_provider_new AFTER INSERT ON exec_providers BEGIN
  INSERT INTO exec_changes(subject, revision, op, docket, at) VALUES ('provider:' || NEW.provider_id, NEW.revision, 'upsert', NULL, NEW.updated_at);
END;
CREATE TRIGGER IF NOT EXISTS exec_changes_provider AFTER UPDATE OF state, grant_json, label, enrollment, pools ON exec_providers
  WHEN OLD.state IS NOT NEW.state OR OLD.grant_json IS NOT NEW.grant_json OR OLD.label IS NOT NEW.label OR OLD.enrollment IS NOT NEW.enrollment
    OR OLD.pools IS NOT NEW.pools BEGIN
  UPDATE exec_providers SET revision = revision + 1 WHERE provider_id = NEW.provider_id;
  INSERT INTO exec_changes(subject, revision, op, docket, at)
  VALUES ('provider:' || NEW.provider_id, NEW.revision + 1, CASE NEW.state WHEN 'revoked' THEN 'remove' ELSE 'upsert' END, NULL, NEW.updated_at);
END;

CREATE TRIGGER IF NOT EXISTS exec_changes_pool_new AFTER INSERT ON exec_pools BEGIN
  INSERT INTO exec_changes(subject, revision, op, docket, at) VALUES ('pool:' || NEW.name, NEW.revision, 'upsert', NULL, NEW.updated_at);
END;
CREATE TRIGGER IF NOT EXISTS exec_changes_pool AFTER UPDATE OF description, projects, roles ON exec_pools
  WHEN OLD.description IS NOT NEW.description OR OLD.projects IS NOT NEW.projects OR OLD.roles IS NOT NEW.roles BEGIN
  UPDATE exec_pools SET revision = revision + 1 WHERE name = NEW.name;
  INSERT INTO exec_changes(subject, revision, op, docket, at) VALUES ('pool:' || NEW.name, NEW.revision + 1, 'upsert', NULL, NEW.updated_at);
END;
CREATE TRIGGER IF NOT EXISTS exec_changes_pool_gone AFTER DELETE ON exec_pools BEGIN
  INSERT INTO exec_changes(subject, revision, op, docket, at) VALUES ('pool:' || OLD.name, OLD.revision, 'remove', NULL, OLD.updated_at);
END;

CREATE TRIGGER IF NOT EXISTS exec_changes_docket AFTER INSERT ON entries
  WHEN NOT EXISTS (SELECT 1 FROM meta WHERE k = 'exec.changes_bulk') BEGIN
  INSERT INTO exec_changes(subject, revision, op, docket, at) VALUES ('docket:' || NEW.docket, COALESCE(NEW.journal, NEW.seq), 'upsert', NEW.docket, NEW.at);
END;
```

**M4's triggers (r1, r1-S4, r2-N3).** The block below is `control::store::M4_TRIGGERS` word for word; a test compares the two. `exec_changes_effect` watches `revision` (plus `state`, `basis`, `receipt`, `reason`, `handled_at`, `absent_at`, `absence_proved_at`), `exec_changes_worker_lineage` propagates a worker's rename to its active lineages, lineage rows carry `docket`, and `exec_changes_result` writes a `run:` row without touching `exec_runs.revision`:

```sql
CREATE TRIGGER IF NOT EXISTS exec_changes_effect_new AFTER INSERT ON exec_effects BEGIN
  INSERT INTO exec_changes(subject, revision, op, docket, at) VALUES ('effect:' || NEW.effect_id, NEW.revision, 'upsert', NEW.docket, NEW.updated_at);
END;
CREATE TRIGGER IF NOT EXISTS exec_changes_effect AFTER UPDATE OF revision, state, basis, receipt, reason, handled_at, absent_at, absence_proved_at ON exec_effects
  WHEN OLD.revision IS NOT NEW.revision OR OLD.state IS NOT NEW.state OR OLD.basis IS NOT NEW.basis OR OLD.receipt IS NOT NEW.receipt
    OR OLD.reason IS NOT NEW.reason OR OLD.handled_at IS NOT NEW.handled_at OR OLD.absent_at IS NOT NEW.absent_at
    OR OLD.absence_proved_at IS NOT NEW.absence_proved_at BEGIN
  INSERT INTO exec_changes(subject, revision, op, docket, at) VALUES ('effect:' || NEW.effect_id, NEW.revision, 'upsert', NEW.docket, NEW.updated_at);
END;

CREATE TRIGGER IF NOT EXISTS exec_changes_lineage_new AFTER INSERT ON exec_lineages BEGIN
  INSERT INTO exec_changes(subject, revision, op, docket, at) VALUES ('lineage:' || NEW.lineage, NEW.revision, 'upsert', NEW.docket, NEW.updated_at);
END;
CREATE TRIGGER IF NOT EXISTS exec_changes_lineage AFTER UPDATE OF revision ON exec_lineages WHEN OLD.revision IS NOT NEW.revision BEGIN
  INSERT INTO exec_changes(subject, revision, op, docket, at) VALUES ('lineage:' || NEW.lineage, NEW.revision, 'upsert', NEW.docket, NEW.updated_at);
END;
CREATE TRIGGER IF NOT EXISTS exec_changes_worker_lineage AFTER UPDATE OF label ON exec_workers WHEN OLD.label IS NOT NEW.label BEGIN
  INSERT INTO exec_changes(subject, revision, op, docket, at)
  SELECT 'lineage:' || l.lineage, l.revision, 'upsert', l.docket, NEW.updated_at FROM exec_lineages l
  WHERE l.worker_id = NEW.worker_id AND l.state <> 'ended';
END;

CREATE TRIGGER IF NOT EXISTS exec_changes_result AFTER INSERT ON exec_results BEGIN
  INSERT INTO exec_changes(subject, revision, op, docket, at)
  SELECT 'run:' || r.run_id, r.revision, 'upsert', r.docket, NEW.at FROM exec_runs r WHERE r.run_id = NEW.run_id;
END;
```

**Bulk imports skip the docket trigger (M3r1 notes).** `Store::insert_ordered_batch` (`src/store.rs:1292`, a peer's replicated strand) writes meta `exec.changes_bulk = 1` at the start of its transaction and deletes it before commit, then writes one `docket:` row per docket the batch touched, at its newest entry. The strand migration (`migrate_strands`) copies into a new table, which has no trigger yet. So a thousand-entry import is one hint per docket, not a thousand.

**Writers keep nothing in mind.** `exec_runs.revision` still moves on every committed change to the run row itself (§3.1, `put_run`, `src/control/store.rs:695`); every other change row comes from the triggers above. M2-A's freshness sweep (`worker_api.rs`) writes `exec_workers.obs_quality` on a transition (current, stale, unreachable) and never on a heartbeat, so 50 workers' exchanges don't flood the feed; it already writes `exec_attempts.obs_quality`, which the attempt trigger covers.

`Store::write` (`src/store.rs`) notifies a `tokio::sync::Notify`, `Store::changed`, after each commit that wrote a change row (the newest `seq` in `sqlite_sequence` moved, M3-A r1), so a long poll never wakes for nothing; the long poll arms itself on it (§21.4). **The paths that commit without `Store::write` notify it too (r2 notes):** `Store::insert_ordered` (`src/store.rs:1223`, one entry from a peer), `Store::insert_ordered_batch` (`:1292`, a peer's strand) and `Store::drop_docket` (`:901`). The migrations at open run before anything listens, so they don't. The entries trigger runs inside `Tx::append_folded`'s transaction, so a record entry and its hint commit together. `exec_changes` is **Local** (§5.6): "Change rows for clients' cursors; rebuilt as a new epoch if lost".

### 21.8 What clients do

| Situation | Client |
| --- | --- |
| Start, or no cached state | `GET /api/v1/snapshot` page by page, keep the cursor, then `changes` from it |
| A change | **Keep the object if its `seq` is higher than the one held** for that subject (a snapshot item's `seq` is its cursor's); else ignore it. `remove` drops it (M3r1-B1). |
| `more: true` | Ask again at once from `next` |
| An empty page | Ask again (long poll), or wait for a `changes` hint |
| **410 `cursor_expired`** | Drop every cached run, worker, pool, effect and lineage; take a new snapshot. Show nothing stale as actionable meanwhile (WH-FLEET §11). |
| A transport failure | Ask again from the same cursor, with backoff: reads are idempotent |
| A run event (M1 hint) | M3 clients ignore it once they use the feed |

`RunBook` (`web/src/runs.ts`) moves to this in M3-G; the Mac app's store (M3-H) uses it from the start; `wh run follow` uses `changes` with `kinds=run` and the run's docket (§23.1).

## 22. The runtime adapter on rex-rs (M3)

§8.7 fixed the adapter's shape (`RexAdapter`, `RexBackend::{Api, Cli}`) and §8.8 planned the move: the Cli backend in M1, rex-rs for the worker's create in M2, observation in M3. The lead moved M2's part into M3 with the rest (ledger, 2026-12-12), so M3 brings the whole Api backend. Today `src/worker/rex.rs` has only `RexBackend::Cli`, and `RexAdapter::open` ignores its setting.

### 22.1 The dependency [decided here]

**Recommendation: crates.io, pinned exactly.**

```toml
# Cargo.toml, [dependencies]
rex-rs = { version = "=0.1.1", default-features = false }
# [dev-dependencies]
rex-rs = { version = "=0.1.1", features = ["testing"] }
```

| Option | Builds from a clean clone in CI | Verdict |
| --- | --- | --- |
| **crates.io `=0.1.1`** | Yes: the registry and `Cargo.lock`'s checksum, like every other dependency. | **Chosen.** It's published (MIT, Rust 1.85 ≤ Wheelhouse's 1.88), and deckhand already uses it (`yard/poc/Cargo.lock`: `rex-rs 0.1.1`, crates.io), so the worker and deckhand speak to Rex through one library. |
| git, pinned `tag = "v0.1.1"` (`208f531`) | Yes, with network access to GitHub at build time | Works, but it's slower, needs GitHub in every build, and makes a second source of truth for a version crates.io already has. Keep it for a fix that isn't released yet. |
| path (`../rex-rs`) | No: outside the repository | Refused by the brief. |

- **Why exact (`=`):** rex-rs speaks exactly one Rex API revision (31) and asks the server for it (`Error::NoCommonRevision` otherwise, rex-rs README "API revisions"). A minor update can change that revision, so moving it is a deliberate change with its own P01 run, never a `cargo update` side effect.
- **No `tls`:** the worker talks to its own Rex over the local socket (`REX_SERVER`, then the default socket, as the `rex` CLI does). Remote Rex hosts stay on the CLI (§22.4).
- **New crates in the lock:** `tokio-tungstenite` and `uuid` are new; `tokio`, `base64 0.23.1`, `futures-util`, `percent-encoding`, `thiserror` and `tracing` are there already. **Three must be bumped (M3r1 notes):** rex-rs needs `serde ≥ 1.0.230`, `serde_json ≥ 1.0.157` and `bytes ≥ 1.12.2`, and the lock has 1.0.229, 1.0.154 and 1.12.1. M3-C raises them in `Cargo.toml` and `Cargo.lock` in the same commit.
- **Its name in code:** the library is named `rex`, which is ambiguous inside `src/worker/` and `src/runtime/` (each has `pub mod rex`). Write `::rex::…` everywhere (M3r1 notes).
- **Nothing to publish for M3.** A later Rex API revision needs a new rex-rs release first. That's Jordan's repository; it isn't blocking (§31, Open).

`src/execution/` doesn't import rex-rs: only `src/worker/rex.rs` and `src/runtime/rex.rs` do (§3.0's rule holds, D4).

### 22.2 The Api backend

This is `RexBackend`'s one definition: `Api` wraps `ApiRex` in place of §8.7's bare `rex::Client`.

```rust
// src/worker/rex.rs
pub enum RexBackend {
    /// rex-rs on the local server's socket.
    Api(ApiRex),
    /// `crate::runtime::rex::Rex`: spawns the rex CLI. The fallback.
    Cli(crate::runtime::rex::Rex),
}

pub struct ApiRex {
    client: rex::Client,                     // Client::builder().name("wheelhouse-worker").kind("wheelhouse").version(<wh version>)
    /// Each create in flight: key → the server `instance_id` it was sent to (§22.5 step 3).
    keys: Mutex<BTreeMap<String, String>>,
}
```

| Operation | Api backend (rex-rs 0.1.1, API revision 31) | Cli backend (unchanged) |
| --- | --- | --- |
| ids | `server.status` → `host_id` (instance), `instance_id` (boot), on each connection and reconnection | `rex api server.status` on the follower's reconnect (N5) |
| create, no session yet | `api::session::Create { label: Some(session_label), initial_windows: [InitialWindow { window_label: Some(label), layout: Layout::terminal(ShellOptions::command(argv).cwd(cwd)).label(label) }], idempotency_key: Some(key) }`. No `client.attach`: every connection calls `session.attach_all` (scope `all`), which lets it call methods on every session without joining one (M3-C). No `env` option: nothing secret or per-run goes into Rex's saved environment (§3.12) | `Rex::start` (`rex new`) |
| create, in a session | `api::session::NewWindow { session_id, window_label: Some(label), layout, idempotency_key: Some(key) }`; `Place::Beside` is `api::session::NewSplit { …, idempotency_key }` beside the anchor | `Rex::run_in` |
| outcomes | `Ok(output)`: `Created` with its ids. A server error with a status that says it refused (`err.code()` not found, invalid, conflict): `NotCreated`. `Error::ConnectionLost`, a timeout, or any other error: §22.5, then `Unknown`. | M0's three outcomes |
| rename | `api::session::SetBlockLabel` (cosmetic, never fails a launch) | `block rename` |
| close | `api::block::Close` (`block.close`) | `close_block` |
| records | `call_block(block, terminal::ProgramStatus {})` | `rex api … program_status` |
| foreground | `call_block(block, terminal::Process {})` | `com.superlogical.terminal.process` |
| capture | rex-rs's `Terminal::format` (text, trimmed): replies of at most `max_bytes`, the rest by `blob_read`, since Rex refuses a reply past its 1 MiB message cap and a long-lived pane's scrollback is larger; then the last lines, as `rex capture --trim` (M3-C r1) | `rex capture` |
| type_text | the same `check: true` read `runtime::Runtime::submit_checked` does; `block.event` paste (Rex brackets it when the program asked); then Enter as Rex's key event, a press then a release, as `rex send-key enter` sends it, retried on a new connection when one dropped. A failure after the paste is `Typed::Maybe`, never a second paste (M3-C r1) | `Rex::paste`, `submit` |
| keys | `block.event` key events, a press then a release each, with the fields `rex send-key` sends (`key`, `text`, `unshifted_codepoint`), so a program in the kitty keyboard protocol reads what the CLI would give it (M3-C r1) | `rex send-key` |
| inventory | the follower's mirror (§22.4) | the follower's mirror |

`RuntimeCap` from the Api backend says `create_idempotency: server_lifetime` once its creates carry the key; before that, and from the Cli backend, `none` (§8.4, M3-C r1).

### 22.3 Choosing the backend, and falling back

`execution.rex` (`auto`, `api`, `cli`) keeps its default, `cli`, in this release (M3-C r1, the lead's decision, amending X18). `auto` moves every hub's local follower to rex-rs, not only fleet runs, and the Api backend has no end-to-end coverage yet (`WH_REX` keeps the CLI in e2e) and hasn't run against real Claude Code or Antigravity. The default moves to `auto` after that qualification on the user's hardware. `auto` and `api` work as built meanwhile, and M3-Q's P01 on the Api backend stays.

| Setting | At worker boot, and after every Rex restart (a new `instance_id`) |
| --- | --- |
| `cli` | Cli. |
| `auto` | **Cli when `WH_REX` is set**: that's `scripts/fake-rex` or a test's stand-in, which only speaks the CLI, so every e2e suite keeps running unchanged. Otherwise Api if `Client::connect` succeeds and the server speaks revision 31; Cli on `NoCommonRevision`, on a socket that isn't there, or on any connection error. |
| `api` | Api; a failure to connect is the worker's fault (`wh worker status` and `wh doctor` show it), with no fallback. For tests on real Rex. |

**At runtime,** the Api backend reconnects on `ConnectionLost` (`client.reconnect()`, which keeps the client's id and attachments when the server still holds it, then a fresh connect), with backoff from 1 s to 30 s. Under `auto`, three failed reconnects in a row switch it to Cli until the next Rex restart or worker boot. A switch changes `RuntimeCap.create_idempotency`, so the worker registers again (a new connection generation) to tell its control planes; the embedded worker's in-process registration does the same (one line in `control::embedded`, M3-E's file, sent by M3-C, M3r1-B4). `wh worker status --json` names the backend in use and why (`api`, `cli: WH_REX set`, `cli: no common revision`, `cli: fell back after 3 failed reconnects`).

### 22.4 The local follower on rex-rs ("the event stream in place of CLI polling")

The hub's follower of the local Rex server (`runtime::rex::follow` → `follow_server(None)` → `follow_once`, `src/runtime/rex.rs:628–794`) spawns `rex events`, then reads a snapshot through CLI calls (2+2S+3P processes per cold follow, architecture §06). M3 moves the **local** server's follower to rex-rs when the backend is Api; the follower and the worker share one `::rex::Client` through a swappable handle (`Arc<ArcSwap>`-like: `RexAdapter::client() -> ::rex::Client`), owned by `worker::rex::RexAdapter`, because `Client::reconnect()` returns a new `Client` (M3r1 notes).

1. Subscribe first (`client.events()`), then `session.attach_all`: its sessions and the `seq` it was read at; then `session.view` for each, and `program_status` and `process` for each block, as `follow_once`'s `snapshot` does. Apply the snapshot to the mirror with the same `install` (`src/runtime/rex.rs:796`).
2. Then apply events with `seq` above the snapshot's, in order, through the same `apply_event_on` (`src/runtime/rex.rs:1095`), fed each event's JSON (`serde_json::to_value(&event.event)`, which is the frame `rex events` prints). The mirror, M0's coverage, `agents::reconcile` and the worker's `Observe` don't change.
3. `Error::EventsLost(n)` (the subscriber fell behind): the server's link and every pane on it go partial, and every session on it unread (`Failed`), so a pane made in the window and missing from the mirror is unknown, never gone (M3-C r1). Then a fresh `attach_all` snapshot. Never silently missed (I07).
4. `Error::ConnectionLost`: `lost()` as today (`src/runtime/rex.rs:683`); reconnect; read `server.status`; a changed `instance_id` re-runs §8.6's recovery (B4, B5), as the Cli backend's reconnect does.
5. Remote Rex hosts (`follow_hosts`, `src/runtime/rex.rs:1149`, basic `rex -S` hosts) keep the CLI in M3: they're legacy, and rex-rs would need its `tls` feature and Tailscale endpoints there (§17.2).

The Cli follower stays, and is what runs under `cli` or `WH_REX`. A test runs both followers over `rex::testing::MockServer` and fake-rex on the same scripted world and compares the mirrors.

### 22.5 When the key doesn't survive a Rex restart (M3r1-S13)

Rex dedupes an `idempotency_key` only against an earlier **successful** call by the same principal "a short time later" (rex-rs `api/session.rs:212`, `schema/llms.txt`), with no window stated, and the key dies with the server (Yard POC). **The key is best-effort only.** The journal is the guarantee, and a resend never relies on the key alone:

1. The key is `wh-<binding id>-<spawn>` (§8.4), journaled with the intent in `wj_launches.idempotency_key` before the call (§8.3 step 1). It's sent on every create, so a resend Rex does dedupe costs nothing.
2. **Never resend while the first call may still be running.** On `Error::Timeout` (rex-rs: "the server may still finish it", `error.rs:147`), the worker waits for the call's own reply or for the connection's close; it doesn't resend meanwhile.
3. **A lost reply, same server:** once the connection has closed (`ConnectionLost`), the worker reconnects and reads `server.status`. If `instance_id` is the one the create was sent to, it **looks first**, reading every terminal pane of the target session (`session.list_blocks`) and its status, and matching as the sweep does (`worker::recover`'s `facts`, M3-C r1): the pane whose wrapper status record has its correlation as `title` (§8.3 step 2); else the one pane with the launch's name, when no other pane has the name, no other create in flight makes it, it isn't held for another launch (the partition), and it carries no wrapper's record. Found: the outcome is `Created` with those ids, and nothing is sent. A name that can't be told is `Unknown`. Not found, with that read complete: it sends the same call with the same key **once**, but only when the first call didn't go past its wait (`waits.create`) before its connection closed, since such a call may still run on the server, and only when it has a key (M3-C r1). Rex returns the first call's answer if it ran and still dedupes, or creates now. A read that fails, a call past its wait, a call with no key, or a second failure is `Unknown` (`CreateUncertain`, A9), for §8.6's recovery.
4. **A Rex restart in between** (another `instance_id`): never resend. The outcome is `Unknown` (A9), and §8.6's recovery finds the pane by the wrapper's status record and correlation, or proves it absent, as it does for the Cli backend today.
5. **A new spawn** (A8a, or §8.5 rule 6) has a new key (`…-2`): a key is never reused across spawns.
6. The key is never a reason to skip the journal's intent, and a create with a key is never treated as "can't have happened" without §8.6's evidence. So a second pane with one correlation (A26) can't come from a resend: the look in step 3 sees the first. `rex::testing::MockServer` can script drops and replies (`on`, `drop_controls`) but doesn't implement keys, so M3-C's tests exercise this logic, not Rex's dedupe.

### 22.6 What stays the same

The adapter's boundary: the worker calls only `RexAdapter`, never `runtime::Runtime` for its own panes (§8.1). The wrapper, activation and safe-input rules (§8.3, §8.5) are backend-blind. Herdr is untouched (D8). M1's P01 is measured again on the Api backend on real Rex, against the M2 head, in M3-Q (§29.3).

## 23. Operations and diagnostics (M3)

### 23.1 CLI: complete JSON

Every command below takes `--json` and prints the API's body, or `{"error": ApiError}`, on stdout; exit codes as §9.5.

| Command | Calls | M3 |
| --- | --- | --- |
| `wh run show RUN` | `GET /api/v1/runs/{run}` | Adds `placement` (the `Explanation`, §18.10) and `allocations` (§23.2) to the JSON; the human view prints the explanation's one line and its stage. |
| `wh run why RUN` | `GET /api/v1/runs/{run}/placement` | New: the candidates, each eligible or with its reasons, slots, rank and score; permits; queue position. |
| `wh run ls` | `GET /api/v1/runs` | Gains `--project P`, `--worker W`, `--status queued` and a `WHY` column for queued runs (the queue code's words). |
| `wh run start` | `POST /api/v1/runs` | Gains `--pool P`, `--requires X` (repeated), `--priority interactive\|normal\|background`, `--repo owner/name --head SHA [--base SHA]` for an isolated Git workspace, and `--preview` (`POST /api/v1/placement/preview`, nothing accepted). 429: §20.3. |
| `wh run follow RUN` | `GET /api/v1/changes?kinds=run&docket=…` | Moves from `/api/events` to the feed (§21.8). |
| `wh workers ls`, `show` | `GET /api/v1/workers…` | The full `WorkerView` (§23.2). `ls` adds `POOLS`, `SLOTS used/total`, `SEEN`, `BACKEND`. |
| `wh workers grant` | `POST …/commands {action: "grant"}` | New (§19.6). |
| `wh workers invite NAME --rotate` | `POST /api/v1/workers/invites` | New (§19.4). |
| `wh pools ls\|show\|set\|rm` | `/api/v1/pools` | New (§19.6). |
| `wh providers ls\|show\|drain\|undrain\|revoke\|grant` | `/api/v1/providers…` | M5 (M3r1-S19). |
| `wh worker status` | the local journal and links | The full `WorkerStatus` (§23.4). |
| `wh worker rotate` | `POST /worker/v1/enroll` | New (§19.4). |
| `wh store restore <backup>`, `wh store rotate` | the store, with the hub stopped | New (§21.5, M3-A r1): `restore` on `Store::restore_from`; `rotate` on `control::store::rotate_instance`, for after a whole-folder restore. |

### 23.2 `WorkerView`, complete

§9.2's `WorkerView` (`src/control/api.rs:850`) moves to `src/execution/views.rs`, with `ProviderView`, `PoolView`, `RuntimeView`, `LinkView` and `AttemptBrief`, and its builder to `control::views` (both M3-A's), so the feed (M3-D) serves the same objects as the owner API (M3-F) without waiting for it (M3r1-B4). It becomes, with every field present (`null` when unknown):

```rust
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkerView {
    pub worker: WorkerId,
    pub label: String,
    pub kind: WorkerKind,
    pub state: WorkerState,
    pub enrollment: EnrollmentGen,           // M2-A added it
    pub revision: u64,                        // §18.12
    pub observation: Observation,
    pub capacity: Option<CapacityNow>,        // its last report; none before its first since this control plane booted (M3r1-S6, r2-A5); slots_free is the control plane's (§18.7)
    pub charged: u32,                          // allocations on slot:<worker>
    pub slots: Option<u32>,                    // effective; none: unlimited
    pub capabilities: Option<Capabilities>,    // in full (M2 sent a summary)
    pub grant: Grant,
    pub pools: Vec<String>,                    // grant.pools, for display
    pub runtimes: Vec<RuntimeView>,            // per RuntimeCap: instance, boot, backend, coverage, quarantined
    pub link: Option<LinkView>,                // none for the embedded worker
    pub attempts: Vec<AttemptBrief>,           // live and held: {attempt, alias, phase, observation, held}
    pub quarantine_reason: Option<String>,     // why, when state is quarantined (r2 notes): "duplicate Rex mini (host_id …)", "cloned key"
    pub last_seen_at: Option<String>,
}

pub struct RuntimeView { pub instance: String, pub boot: String, pub backend: String, pub coverage: Coverage, pub quarantined: bool }
pub struct LinkView {
    pub connection: ConnectionGen,
    pub session_age_ms: u64,
    pub minor: u16,
    pub features: BTreeSet<String>,
    pub commands_pending: u32,                 // exec_outbox rows not acked
    pub events_held: u32,                      // held past a hole (§10.5)
    pub streams_stopped: u32,                  // streams stopped by a conflict
    pub inventory_rev: u64,
    pub last_register_at: Option<String>,
}
pub struct AttemptBrief { pub attempt: AttemptRef, pub alias: String, pub phase: AttemptPhase, pub observation: Observation, pub held: bool }
```

**Where the link's facts come from (r2-A5, r2-N6).** `control::views` builds a `WorkerView` from the store and one accessor, whose signature M3-A declares and M3-E implements on `worker_api::Links`:

```rust
// src/control/views.rs (M3-A): the signature only. `worker_api::Links` implements it (M3-E).
pub trait LinkSource {
    fn capacity(&self, w: WorkerId) -> Option<CapacityNow>;   // none before its first report since boot
    fn link(&self, w: WorkerId) -> Option<LinkView>;          // none for the embedded worker, or with no session
    fn runtimes(&self, w: WorkerId) -> Option<Vec<RuntimeSeen>>; // M3-A r1: its last inventory's; none before its first since boot
}

/// One runtime as a worker's link last saw it (M3-A r1): its `RuntimeCap`
/// and the coverage its last inventory reported for that instance.
pub struct RuntimeSeen { pub cap: RuntimeCap, pub coverage: Coverage }
```

**`RuntimeView`'s source (M3-A r1).** `runtimes` gives each runtime's `RuntimeCap` and its last inventory's coverage; M3-E implements it on `Links`. Until it answers (or for a worker with no session), `worker_view` takes each `RuntimeCap` of the worker's stored capabilities, with `Complete` coverage when the cap says it can report one. Either way `backend` is `api` when the runtime creates with Rex's key (`create_idempotency: server_lifetime`, §8.4) and `cli` otherwise, and `quarantined` is the worker's own state.

`ProviderView` is the same shape for a provider, with `pools: Vec<PoolView>` and no `runtimes`: a type only in M3; served from M5 (M3r1-S19). A run's `allocations` (in `wh run show --json`) are `[{attempt, class, amount, state}]`.

### 23.3 `wh doctor`'s fleet checks

`src/doctor.rs` gains a "Fleet" group. Each is a `Report` line (`ok`, `note`, `warn`, `bad`) with its fix, from the owner API's reads (no hub lock):

| Check | `bad` / `warn` when | Fix it prints |
| --- | --- | --- |
| Control plane | no `exec.control_id`, or the embedded worker isn't enrolled or linked | `wh serve` restart; the log line to grep |
| Workers reporting | an active worker unreachable for 10 min (`warn`), 24 h (`bad`) | wake it, or `wh workers drain <label>` |
| Quarantined workers | any (`bad`) | the quarantine's reason, then `wh workers revoke <label>` and `wh worker leave --new-key` there |
| Duplicate Rex | a runtime instance two workers report (`bad`) | as above |
| Rex backend | a worker on `cli` while `auto` and no `WH_REX` (`note`), or `api` failing (`bad`) | the reason from `wh worker status` |
| Clock skew | a worker refused with skew in the last hour (`warn`) | fix its clock (NTP) |
| Stalled attempts | any Quarantined (`warn`), any Unknown over `unknown_stall` (`warn`) | `wh run show`, then retry or mark lost |
| Queued with no eligible worker | a run queued over 10 min with stage `eligibility` (`warn`) | `wh run why <alias>` |
| Accounts at their limit | an account full for 30 min with runs waiting on it (`note`) | raise `execution.accounts` or wait |
| Command backlog | a worker with over 1,000 commands pending (`warn`) | it's unreachable or stuck: `wh workers show` |
| Held events, stopped streams | any stream stopped by a conflict (`bad`) | `wh run show` the attempt; it's quarantined |
| Record entries waiting for a pen | as M1-E (V2) | as M1-E |
| Change feed | the floor passed a client's cursor recently (`note`) | none: clients resnapshot |
| Event store | `exec_events` over 1 GB (`warn`) | `execution.events_drop` |
| Disk | a worker under `min_disk` (`warn`) | free space there |
| Invites | unused invites past their expiry (`note`) | none: they're dead |
| Effects (M4) | an effect `unknown` over 10 min (`bad`) | `wh effect show`, then resolve |

### 23.4 Worker diagnostics

`wh worker status --json` reads the worker's own journal and memory, never a control plane. `worker::status::status()` (`src/worker/status.rs`, new, M3-F) builds it from read-only accessors each owner provides: `RexAdapter::backend_info()` (M3-C), `remote::links_status()` (M3-E), `workspace::list()` (M3-I) (M3r1-B4):

```rust
pub struct WorkerStatus {
    pub boot: BootId,
    pub backend: String,                      // api | cli, and why (§22.3)
    pub rex: RexIds,                          // instance, boot
    pub coverage: Coverage,
    pub journal: JournalStatus,               // path, bytes, ok or its fault (disk full, §5.3)
    pub links: Vec<LinkStatus>,               // one per control plane it's pinned to
    pub reservations: Vec<JournalReservation>,
    pub launches: Vec<JournalLaunch>,         // not yet ended
    pub partition: u32,                       // blocks held for remote control planes (B6)
    pub workspaces: Vec<WorkspaceStatus>,     // §18.11, M4's lineages: key, path, bytes, disposition
}
pub struct LinkStatus {
    pub control: ControlId, pub endpoint: String, pub label: String, pub worker: WorkerId, pub enrollment: EnrollmentGen,
    pub state: String,                        // registering | linked | backing_off | stopped (and why: revoked, not_enrolled, clone)
    pub connection: ConnectionGen, pub last_exchange_at: Option<String>, pub backoff_ms: u64,
    pub unacked_events: u32, pub outbox_full: bool, pub draining: bool,
}
```

### 23.5 Stuck states, and what an owner does

One table, used by the CLI's messages, `wh doctor`, the web's attention items and the Mac app. "Shows" is what `wh run show` and the run's detail say.

| State | Shows | It ends by itself when | The owner does |
| --- | --- | --- | --- |
| Queued, no eligible worker | `Waiting · no worker has rust` (stage `eligibility`) | a worker that can take it registers or a grant changes | `wh run why`; change the run (`cancel`, start again with other `requires`), or grant a worker |
| Queued, pinned to an absent worker | `Waiting · pinned to mbp, which isn't reporting` | the worker registers | wake it, or cancel and start elsewhere |
| Queued, no slot, reserve, preparing full | stage `capacity` | attempts end | wait; raise `execution.slots` |
| Queued, account full | `Waiting · the claude account is at its limit (6 of 6)` | an attempt on it ends | wait; raise the account's `max` |
| Queued, fair share | `Waiting · other runs took the free slots first this pass` (§18.10's words) | its turn | nothing |
| Queued, pen away | as S8 | the pen comes back | `wh pen ask` |
| Offered to a worker that went quiet | stage `preparation`, observation `unreachable` | A3w withdraws it after 2 min (not a pin), or the worker answers | nothing; a pin waits for its worker |
| Provider queued | stage `provider`, `position` | the provider reserves | nothing, or cancel |
| Starting, no progress | §4.6: reconciled, then Quarantined (A33) | evidence arrives | Inspect, retry, mark lost (§4.6) |
| Unknown | `uncertain` with its reason | reconciliation (A23, A24, A25) | wait for `unknown_stall`, then as Quarantined |
| Quarantined | attention item (§4.6) | never | Inspect, `wh run retry --supersede`, `wh run mark-lost`, `wh run resolve` |
| Held after mark lost, or after a supersede of an Unknown attempt | its slot and permits still charged and its workspace lock still held (`exec_attempts.held`, r2-call1) | stop or absence proof (§4.6 step 6), or revoking its worker (M3r1-S7) | close the pane, or revoke the worker: a revoke releases them at once |
| Suspended | `suspended`, its wake policy | woken (A17, A17w) | open it to wake it, or cancel |
| Worker unreachable | observation `unreachable` on its attempts | it reconnects (D2) | wake it; `wh workers drain` to stop new offers |
| Worker quarantined | `quarantined` with the reason | never | revoke one, `wh worker leave --new-key` |
| Worker draining with live work | `draining`, `Drained {active}` | its attempts end | wait, or cancel them |
| Worker revoked with live work | its attempts Unknown (A22) | another enrollment's inventory, or never | `wh run mark-lost`: on a revoked worker it releases at once (M3r1-S7); or enroll it again |
| Offered to a worker that declined it | stage `eligibility` or `capacity` for 10 min with `declined_here` | another worker takes it, or 10 min pass | nothing; a pinned run that's declined permanently ends `not_started` (M3r1-S3) |
| Stream stopped by a conflict | the attempt Quarantined, `stream_conflict` | never | as Quarantined; inspect the worker |
| Record entries waiting for a pen | `wh doctor`'s list (V2) | the pen comes back | `wh pen ask` |
| Client cursor expired | the client resnapshots (§21.8) | at once | nothing |
| Admission pressure | 429 with a wait | the queue drains | wait; the CLI retries |
| Effect unknown (M4) | attention item (§25.6) | reconciliation finds it, or proves it absent | `wh effect resolve` |
| Checkpoint refused (M4) | the lineage's state `parked`, the reason | its home comes back (§26.5) | `wh lineage show`; retry from the last verified checkpoint, or wait for the home |
| A role ended without its result (M4) | `exited`, `result_missing`; Review's or Build's attention item | never | Retry the role (a new run), or go on with the results there are (§26.6) |
| Role waiting in the queue (M4) | the controller's progress shows "waiting for a worker" and the run's stage | a worker can take it | `wh run why`; Review's or Build's `placement` setting |

## 24. Placement in the web, phone and Mac app (M3)

The data is the owner API's; each surface shows the same words (§18.10's table) and offers the same actions. M2-E's views (`web/src/RunViews.tsx`, `Workers.tsx`, `runs.ts`) are the base.

### 24.1 Data

| Need | Read | Notes |
| --- | --- | --- |
| Where a new run can go | `GET /api/v1/placement/targets?docket=D-12` → `PlacementTargets` (§18.10, M3r1-S16; fixture `m3/targets.json`) | `default` is the docket's last run's placement, else `auto` for a Git workspace and this device (the hub's Mac, from the phone) for a folder. |
| Why it would wait, before submitting | `POST /api/v1/placement/preview {spec}` → `Explanation` with no `run` | Debounced 300 ms as the picker changes; nothing is accepted. |
| Why a run waits, or where it went | `GET /api/v1/runs/{run}/placement` → `Explanation` | Re-read when a change for the run arrives (§21.8). |
| Runs, workers, pools | the feed (§21) | `RunBook` moves to it. Providers come with M5. |

### 24.2 Web and phone (M3-G)

| Place | Shows | Does |
| --- | --- | --- |
| Add an agent (`WherePicker`, `web/src/Where.tsx`) | `Auto`, `This Mac`, each worker (reachable, `used/total`), each pool; for a Git workspace, `repo` and `head`; a `requires` field; the priority; the preview's one line under it ("Would start on studio · cached checkout · 6 of 8 free", "Would wait · no worker has rust") | Submits with the choice; a folder offers only this device (§18.5) |
| A run's detail (`RunDetail`) | the explanation: stage, one line, candidates as rows (label, eligible or reasons, slots, score, chosen), permits, queue position | Cancel, retry as today; "Why" opens the candidate list |
| A docket's runs (`RunsPanel`) | the queue code's words under a queued run | as M2 |
| Workers (Settings › Workers) | `WorkerView` in full: pools, labels, slots, backend, link, attempts | Drain, undrain, revoke (with a reason), grant (pools, labels, projects, roles, slots), invite (with pools and labels, and `--rotate` for a live worker); M2-E's phase 2 brings drain, undrain, revoke and invite, and M3-G adds grant and rotate |
| Pools (Settings › Pools, new) | host pools with members, provider pools with their offers | Add, edit, remove a host pool |
| Inbox, attention | M1's quarantined items, plus `wh doctor`'s `bad` fleet lines as items (a quarantined worker, a stopped stream) | Open the run or worker |

On a phone, the picker is a sheet with the same rows; candidates and permits fold under "Why". All controls are 44 px or more, as M2-E's.

### 24.3 Mac app (M3-H)

The Mac app may trail by one milestone (S-30), so in M3 it reaches M2's level: runs on a docket and a run's detail with its permitted actions, workers in Settings, the quarantined attention item, all from the feed (§21), as typed Swift models decoded from the same fixtures (`tests/fixtures/execution/v1/`). It shows M3's explanation read-only in a run's detail. The placement picker (`mac/Sources/Wheelhouse/Where.swift`), pools and grants may land in M4.

## 25. M4: controllers and the publisher

### 25.1 Controllers take new work only on the control plane (M4r1-B4)

Review (`review::watch::run`, `src/review/watch.rs:20`) and Build (`build::watch::run`, `src/build/watch.rs:13`, and `build::intake`) are controllers: they decide which roles to start and which outward effects to ask for. They already run on one Mac at a time, through the arbitration in `src/fleet/controllers.rs` ("Controllers on either Mac", `docs/fleet.md`): `controllers::on` says a controller is on in this hub's settings, `controllers::may_run` holds it while a peer has it on, and turning it on takes the peer's working state in a signed one-time hand-over (`controllers::handover`, refused unless the peer has it off and drained). M4 keeps that mechanism and adds one gate:

- **Intake = `control::role::intake(&Core) ∧ controllers::on(&Core, ctl) ∧ controllers::may_run(&shared, ctl)`.** `role::intake` is true when this hub has no `execution.control` setting (it's its own control plane: the Studio, or a fleet of one), false on a hub linked as another control plane's worker (the laptop, S9). `review::watch` picks up a new PR, and `build::intake` takes a new issue or spec, only when all three hold. So exactly one consumer takes each new PR or issue (WH-FLEET §10), and two hubs never review one PR twice.
- **Moving Review or Build to the Studio** is the existing hand-over: `wh review on` (or `wh build resume`) on the Studio, which `controllers` refuses while the laptop still has a round or Build in flight, until it's off and drained. Jordan decided the Studio takes all new Review and Build work once the laptop is linked (#23, §31).
- **On a hub with `execution.control` set,** `wh review on` and `wh build resume` are refused: "Review and Build take new work on the Studio (studio): turn them on there". Its in-flight work keeps going (D3).
- **An engine per PR and per Build (M4r1-S11, r1).** Review's tracked PR row and Build's task gain `engine: "legacy" | "v2"`. M4's migration sets `legacy` on every PR and Build in flight at the upgrade (including `queued` ones, r1), on every hub, the Studio included; new ones get `v2`. A missing `engine` is read as `v2`, except `legacy` on a hub whose spawn runtime is Herdr (D8, r1). A `legacy` one finishes on M1's path (attached runs, panes opened by the controller, its own `gh` writes) wherever it is; only `v2` work is dispatched and published through effects. A hub whose spawn runtime is Herdr keeps `legacy` for new work too (D8), since its launches make no run.
- A worker-only install (§12, M5) has no hub and runs no controller. Its boot starts the worker only (W08: "prove worker boot starts no controller"); a test asserts no `review::watch` or `build::watch` task in a worker-only process.
- `wh doctor` warns when a hub with `execution.control` set still has Review or Build on: "Review and Build take new work on the Studio now".

### 25.2 One credentialed publisher

`control::publisher` is one task in the control plane's `serve` (`publisher::run(shared)`, supervised), and the **only** code that writes to GitHub for `v2` work. It owns every write that Review and Build make today:

| Today | Write | Becomes the effect kind |
| --- | --- | --- |
| `review::post::run` (`src/review/post.rs:490`) | `POST repos/{repo}/pulls/{pr}/reviews` | `review_post` |
| `review::post::run` (`:497`) | `POST …/pulls/{pr}/comments/{id}/replies` | `comment_reply`, one each |
| `build::steps::open_pr` (`src/build/steps.rs:1319`) | `git push` of the branch, fast-forward | `push` |
| `build::steps::open_pr` (`:1368`) | `gh pr create`, with `--reviewer` (or reuse by `gh pr list --head`) | `pr_create` (one `POST repos/{r}/pulls`), then `reviewers_request` (M4r1-B6) |
| `build::address::push` (`src/build/address.rs:851`, `:863`) | `git push`, with `--force-with-lease` after a rebase | `push` |
| `build::address::push` (`:876`) | thread replies | `comment_reply`, one each |
| `build::address::push` (`:888`) | the answers' comment, `POST repos/{repo}/issues/{n}/comments` | `issue_comment` |
| `build::address::push` (`:898`) | `POST …/pulls/{n}/requested_reviewers` | `reviewers_request` |

**Credentials: decided (#24, §31).** The publisher uses Jordan's own `gh` login on the Studio: fixed-path `gh` (`/opt/homebrew/bin/gh`, `/usr/local/bin/gh`, resolved once at boot, never through `PATH`, V21) and its credential helper for `git push` (`credential.helper=!'<abs_gh>' auth git-credential`). Only the publisher uses it, and no worker ever sees it. It stays behind one interface, `control::publisher::Credential` (a `gh` login today; a GitHub App's key could replace it), so a change of credential is one implementation. Before any change of credential, every Unknown and Sending effect is drained, since a lookup finds what "this login" sent (M4r1 notes).

- **No worker holds GitHub credentials (§10.6, Yard 7).** Every `Launch` the control plane makes adds `GH_TOKEN`, `GITHUB_TOKEN`, `GH_ENTERPRISE_TOKEN`, `GH_HOST`, `GIT_ASKPASS` and `SSH_AUTH_SOCK` to `Launch.unset`, and the agent wall (`agentcli`) keeps its credential stripping, disallowed tools and push restriction. A Mac worker's own `gh` login is never used for fleet work.
- **The grep rule (M4r1-S11, S12, notes, r2).** A test fails if any of these appears in `src/` outside `src/control/publisher/` and the named legacy functions: `gh` with `-X POST|PATCH|PUT|DELETE` or `--method` of the same (literal or variable, chained or array), `gh api` with `-f`, `-F`, `--field`, `--raw-field`, or `--input` and no explicit `-X GET` outside `graphql`, `gh api graphql` with a `mutation`, `gh pr` with `create|edit|comment|review`, `gh issue` with `comment`, `git … push` (through `git`, `/usr/bin/git`, `sh -c`, a variable/const, or any helper), or any `reqwest` (or other HTTP client) non-GET request to `api.github.com`. Four forms are banned **everywhere, the publisher included**, since nothing in Wheelhouse merges: `pr merge`, `PUT …/merge`, `enablePullRequestAutoMerge`, and `mergePullRequest`. The legacy functions are exactly: `review::post::legacy_run` (today's `run`), `build::steps::legacy_open_pr` (today's `open_pr` write half), and `build::address::legacy_push` (today's `push`: its push, replies, comment and re-request). The test lands with M4-B as `#[ignore]` (the legacy code is renamed by M4-D and M4-E), and M4-Q removes the `#[ignore]`.
- **The publisher can't change a payload or a destination** (WH-FLEET §4): it sends the stored payload's exact bytes to the stored target.
- **Publisher-owned bare clone and threat model (V20, V21, r2, r4, r5).** The publisher defends against what an agent can plant through a repo, a worktree, or git and `gh`'s own config. An agent able to write `$HOME` can replace the `wh` binary or a launch agent; defending against that stays out of scope, matching §26.7.3. The publisher never runs `git` in a worker workspace or in a shared checkout (`cfg.repos[repo].checkout`). It keeps its own bare clone per repo under `<WH_STATE>/publisher/<owner>/<name>.git`, created with `git clone --bare` from the repo's canonical HTTPS URL, with symlink, uid, and `0700` checks on every folder under `<WH_STATE>/publisher/`. `git` and `gh` run by fixed absolute path resolved once at boot (`/usr/bin/git`, `/opt/homebrew/bin/git`, `/usr/local/bin/git`; `/opt/homebrew/bin/gh`, `/usr/local/bin/gh`), never through `PATH`. Every publisher `git` call sets `GIT_CONFIG_GLOBAL=/dev/null`, `GIT_CONFIG_NOSYSTEM=1`, and `GIT_TERMINAL_PROMPT=0` (without overriding `XDG_CONFIG_HOME`, which would break `gh auth git-credential`, r5), strips inherited `GIT_*`, `*ASKPASS*`, `GH_*`, `HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`, and `NO_PROXY` variables, passes `SAFE_GIT`, `-c core.sshCommand=ssh`, `-c core.askPass=`, `-c http.proxy=`, `-c http.sslCAInfo=`, `-c gc.auto=0`, `-c maintenance.auto=false`, `-c credential.helper=`, and `-c credential.helper=<the fixed absolute gh helper>`, sets `GH_CONFIG_DIR=<WH_STATE>/publisher/gh`, and passes `--end-of-options` before positional arguments. Before each network call, the clone's `config` file is rewritten whole from a fixed template containing only `remote.origin.url = <canonical URL>`, and both `git config --get remote.origin.url` and `git ls-remote --get-url <url>` must equal the canonical URL. Every `gh` call (including git's credential helper) runs with `GH_CONFIG_DIR=<WH_STATE>/publisher/gh` (`0700`, symlink/uid/mode checked), whose `config.yml` is rewritten from a fixed template (no `http_unix_socket`, aliases, or host overrides) and whose `hosts.yml` copies only `github.com`'s `user` and `git_protocol` from the owner's `gh` config dir at boot and after any auth-expired result (keeping the token in the keychain), clears `GH_*`, `HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`, and `NO_PROXY` except what the publisher sets, and runs a fail-closed `gh config get http_unix_socket` check (top-level and `-h github.com`) inside `run_gh` before every call, refusing with attention `"gh is set to route requests through a socket"`.

### 25.3 The effect ledger: types (`src/execution/effect.rs`)

```rust
ids!(EffectId);                              // (M4) added to §3.1's list

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectKind { Push, PrCreate, ReviewPost, CommentReply, IssueComment, ReviewersRequest }

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectState { Proposed, Authorized, Sending, Confirmed, Unknown, Denied, Invalidated, Failed }

impl EffectState {
    pub fn is_terminal(self) -> bool { matches!(self, Self::Confirmed | Self::Denied | Self::Invalidated | Self::Failed) }
}

/// Exactly what goes out: stored as a blob (`exec_effects.payload` is its digest),
/// its bytes `serde_json::to_vec(&payload)` (declaration order).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Payload {
    Push {
        repo: String, branch: String,
        new: GitOid,                         // the tip to push
        bundle: Digest,                      // the ReturnBundle it comes from (§26.5): verified before sending
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lease: Option<GitOid>,               // the remote tip it must replace; none: the branch must not exist yet
        rewrite: bool,                       // a rebase: `--force-with-lease=<ref>:<lease>`; else fast-forward only
    },
    /// One `POST repos/{repo}/pulls` (M4r1-B6): reviewers are their own `ReviewersRequest`.
    PrCreate {
        repo: String, base: String, branch: String, head: GitOid,
        title: String, body: Digest,         // the body's blob: the exact text checked at the gate
        draft: bool,
    },
    ReviewPost {
        repo: String, pr: u64, head: GitOid,
        marker: String,                      // `round=R head=SHA v=N` (M4r1-B3)
        review: serde_json::Value,           // `post::render`'s payload, as rendered at proposal
    },
    CommentReply { repo: String, pr: u64, reply_to: u64, body: String },   // body ends with the op_key's marker
    IssueComment { repo: String, number: u64, body: String },              // the same
    /// `pr` is `{"from_parent": "pr_number"}` when its parent is the `pr_create` that opens the PR (r2-N2b).
    ReviewersRequest { repo: String, pr: PrRef, reviewers: Vec<String> },
}

/// A PR number, given or taken from the parent's receipt (r2-N2b).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PrRef { Number(u64), Parent(ParentRef) }

/// A field of the parent effect's Confirmed receipt, resolved by the publisher at send time (r2-N2b).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParentRef { pub from_parent: ParentField }

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParentField { PrNumber }                // the parent's `ProviderReceipt::Pr.number`

/// Why it may be sent: an owner's approval on the record, or a standing order.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Basis {
    pub kind: BasisKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry: Option<String>,               // the `approval` entry's id (`sha256:…`), for `approval`
    pub detail: String,                      // "post = auto in review.lua", "rule allowed it: low risk, 0 blocking", "you approved the push"
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BasisKind { Approval, Policy, Rule }

/// What the provider said it did.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProviderReceipt {
    Pushed { branch: String, sha: GitOid },
    /// `reused`: the PR existed before this effect's first send (M4r1-S20).
    Pr { number: u64, url: String, reused: bool },
    Review { id: u64, url: String, state: String },
    Comment { id: u64, url: String },
    Requested { reviewers: Vec<String> },
}

/// What one lookup found (M4r1-B2). Never an `Option`: a lookup that failed is not absence.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "found", rename_all = "snake_case")]
pub enum Lookup {
    Found { receipt: ProviderReceipt },
    Absent,
    Failed { why: String },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EffectView {
    pub effect: EffectId,
    pub op_key: String,
    pub kind: EffectKind,
    pub controller: String,                  // `review` | `build` | `owner`
    pub docket: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<RunId>,
    pub repo: String,
    pub target: String,                      // display: `acme/api#61`, `acme/api refs/heads/wh/D-40`
    pub payload: Digest,
    pub state: EffectState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub basis: Option<Basis>,
    pub sends: u32,                          // sends that may have reached GitHub; deferrals don't count (M4r1-S8)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt: Option<ProviderReceipt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<ReasonCode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,              // GitHub's words, or the owner's text on E12
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_by: Option<String>,         // E12's `by` (M4r1-S17)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<EffectId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handled_at: Option<String>,          // its controller's hook ran (M4r1-S1)
    pub revision: u64,
    pub permitted: Vec<String>,              // `authorize`, `deny`, `resolve`, `lookup`, `retry`
    pub created_at: String,
    pub updated_at: String,
}

pub const MAX_SENDS: u32 = 3;                // E10: sends after a proved absence, then the owner decides
pub const ABSENCE_AFTER_MS: u64 = 120_000;   // M4r1-B2: an Absent counts only from a lookup started this long after `sent_at`
pub const ABSENCE_GAP_MS: u64 = 60_000;      // M4r1-B2: review and comment kinds need two Absent reads this far apart
```

**Operation keys (M4r1-B6).** `exec_effects.op_key` is unique: one row per deliberate outward action (WH-FLEET §10: "scoped by controller, occurrence, action, target and version"). **Every op_key ends in `v<n>`:**

| Kind | `op_key` |
| --- | --- |
| `review_post` | `review:<repo>#<pr>:r<round>:post:<head>:v<n>` |
| `comment_reply` | `review:<repo>#<pr>:r<round>:reply:<comment id>:v<n>`, `build:<docket>:a<round>:reply:<comment id>:v<n>` |
| `push` | `build:<docket>:open:push:<branch>:<new>:v<n>`, `build:<docket>:a<round>:push:<branch>:<new>:v<n>` |
| `pr_create` | `build:<docket>:open:pr:<branch>:v<n>` |
| `issue_comment` | `build:<docket>:a<round>:answers:v<n>` |
| `reviewers_request` | `build:<docket>:open:rerequest:v<n>`, `build:<docket>:a<round>:rerequest:v<n>` |

Proposing an existing `op_key` with the same payload digest returns the existing effect; with another digest it's refused, and the controller raises `v`. **`v<n+1>` is refused while any older version of that action is Sending or Unknown** (M4r1-B3): the older one must settle first, so two versions are never live at GitHub's door. A Proposed or Authorized older version is invalidated in the new one's transaction (E4, `newer_version`).

**A child names its parent's receipt, not a value it can't know yet (r2-N2b, r1-S5).** `ParentRef` is the one way a payload refers to another effect's result, and only `ReviewersRequest.pr` may use it, only when the effect's `parent` is a `pr_create`: `control::effects::propose` refuses any other use (`invalid_spec`). The payload's digest covers the reference, `{"from_parent":"pr_number"}`, not the number, so one approval authorizes the whole chain before the PR exists (§25.8). When the parent confirms, the confirming transaction resolves and stores each child's `target` from the parent's receipt (`control::store::resolve_children`) and raises the child's `revision` (r1-S5); at E5 the publisher resolves the PR number from the parent's Confirmed receipt and sends, looks up and records it. `EffectView.target` reads only the stored target: `acme/api#88` once stored, and `acme/api (the PR its parent opens)` before.

**Markers come from the op_key (M4r1-B3).** A `comment_reply` or `issue_comment` body ends with `\n\n<!-- wh-effect <first 16 hex of sha256(op_key)> -->`, and a review's body ends with `<!-- pr-review round=R head=SHA v=N -->` (post.rs's marker with the version added). A marker is the same for the same action whatever ledger row carries it, so a re-proposal after a restore, or a second identical `post`, finds what's already on GitHub instead of posting it again, and versions never confirm each other.

### 25.4 The state machine

`control::effects::step(state, on, actor) -> Result<EffectState, Refusal>`, a table like §4.2's, tested the same way (every `(state, on, actor)` with every value of the facts its checks read; exactly one row or `no_edge`).

| # | From → To | On (actor) | Checked first | Persisted (one control transaction) |
| --- | --- | --- | --- | --- |
| E1 | none → Proposed | `propose` (Controller, Owner) | the docket is writable here or queues its entries (§25.8); the `op_key` is new, or the same with the same digest (returns it); no older version Sending or Unknown (M4r1-B3) | `exec_effects` row, the payload blob; `parent` set for an ordered chain (§25.5); an older Proposed or Authorized version E4 |
| E2 | Proposed → Authorized | `authorize` (Owner: an approval; Controller: its standing order) | the docket isn't held; the payload digest is the one approved (M4r1-S7); a `Basis`; from a pane (a `block` or a run token), refused, as `wh review post` is today (M4r1 notes) | `basis`. One approval authorizes a whole chain: every child gets E2 in the same transaction with the same `basis` (M4r1-S7). Record: `observed {what: "effect", event: "authorized"}` |
| E3 | Proposed or Authorized → Denied | `deny` (Owner) | an Authorized one not yet sent (M4r1-S18) | Record: `… event: "denied"` |
| E4 | Proposed or Authorized → Invalidated | `invalidate` (Controller: `head_moved`, `draft_changed`, `newer_version`, `stood_down`; Owner: `docket_closed`) | | `reason`. Record: `… event: "invalidated"` |
| E5 | Authorized → Sending | `send` (Publisher) | `execution.publisher = on`; the docket isn't held; `parent` is Confirmed; the preflight (§25.5) found it not done, by its absence rule, and its preconditions hold | `state`, `sends + 1`, `publisher` = the current generation, `sent_at`. **Committed before the request leaves.** |
| E5c | Authorized → Confirmed | `found` (Publisher) | the preflight found it already done (a crash after the provider's success, a restore) | `receipt`. Record: `… event: "confirmed"` |
| E5i | Authorized → Invalidated | `stale` (Publisher) | the preflight found a precondition broken: `branch_moved` (off the lease), `head_moved` (the PR's head isn't the review's), `pr_closed`, `bundle_bad` | `reason`. Record: `… event: "invalidated"`; the controller is woken |
| E6 | Sending → Confirmed | `sent` (Publisher) | a success with the provider's ids; `publisher` is the current generation (M4r1-S9) | `receipt`, `settled_at`. Record: `… event: "confirmed"`; then its hook (§25.8) |
| E7 | Sending → Failed | `refused` (Publisher) | a refusal that proves nothing was written (§25.5's table); `publisher` is the current generation | `reason: provider_refused`, `detail`. Record: `… event: "failed"` |
| E7d | Sending → Authorized | `deferred` (Publisher) | a refusal that says "not now" and proves no write, or a local failure before anything was sent (§25.5's table); `publisher` is current | `next_at`, and `sends − 1`: **a deferral doesn't count** (M4r1-S8). Its next preflight follows the absence rule (M4r1-B2) |
| E8 | Sending → Unknown | `lost` (Publisher; at boot, `restarted`) | a timeout, a lost connection, a 5xx other than 503, any answer it can't read; at boot, every Sending row; `publisher` is current, or the row is the boot sweep's | `reason: lookup_needed` or `publisher_restarted`. Record: `… event: "unknown"`. Attention after 10 min. |
| E9 | Unknown → Confirmed | `found` (Publisher) | a lookup that succeeded and found it (§25.5) | `receipt`. Record: `… event: "confirmed"`; then its hook |
| E10 | Unknown → Authorized | `absent` (Publisher) | absence **proved by §25.5's rule**, its preconditions still hold, `sends < MAX_SENDS`, and **`basis` is set** (M4r1-B1) | `reason`, `absent_at`, `absence_proved_at` and `sent_at` cleared (r1-S4, r1-S10); it sends again through E5 |
| E10p | Unknown → Proposed | `absent` (Publisher) | as E10, but `basis` is none (M4r1-B1) | `reason: restored`: it needs its approval again |
| E11 | Unknown → Invalidated | `absent` (Publisher) | proved absent, and a precondition no longer holds | Record: `… event: "invalidated"` |
| E12 | Unknown → Confirmed or Failed | `resolve` (Owner) | the owner's word, with a reason (`wh effect resolve E --as confirmed\|failed --reason TEXT`); as confirmed, it may carry the receipt fields the controller needs, `receipt?: ProviderReceipt` (a `pr_number` the owner read on GitHub) (M4r1-S17) | `reason: resolved`, `detail` = the owner's text, `resolved_by`, `receipt` when given. Record: `… event: "resolved"`; then its hook |
| E13 | Authorized or Sending → Unknown (Proposed and Unknown keep their state) | `restored` (Control, at boot) | `exec.authority` rose since the publisher last ran: the store was restored, and anything authorized or unknown may have gone out after the backup. **Proposed rows stay Proposed** (M4r1-B1): they were never approved in this ledger | `reason: restored` on moved rows; every non-terminal row (Proposed, Authorized, Sending and Unknown) gets `sent_at` set to boot time (`sends = 0` included) and `absent_at`, `absence_proved_at` and `next_at` cleared (r1-S10, r2) |
| E14 | Unknown → Failed | `retry` (Owner) (r2-N2, r1-S4) | `sends = MAX_SENDS` and absence proved by §25.5's rule and recorded (`absence_proved_at` set, r1-S4) | `reason: retried`. In the same transaction the effect's controller proposes `v<n+1>` (E1, §25.9), which the v+1 rule then allows: the older version is no longer Unknown. Record: `… event: "failed"` |

`retry` is a row only from Unknown (E14, r2-N2). After Failed or Invalidated, the owner's `retry` asks the effect's controller to propose `v<n+1>` of the same action, built afresh (§25.9) (M4r1-B6), and the old row stays as it ended. From Unknown at `MAX_SENDS` with a recorded absence, E14 ends the old row Failed (`retried`) and proposes `v<n+1>` in one transaction, so the v+1 rule holds without a 409.

A lookup that **fails** (GitHub unreachable, a 5xx, a read error, a login failure) is never absence: the effect stays Unknown and the lookup is tried again after 1, 2, 5, 10 and then every 30 min (WH-FLEET §10). With `sends = MAX_SENDS`, a proved absence leaves it Unknown for the owner.

### 25.5 Preflight, lookup and order

**Lookups are the publisher's (M4r1-B2).** `control::publisher::lookup(kind, payload, op_key) -> Lookup` (M4-B), never `review::post::find_posted`, which reads any `gh` error as "not posted". Every GitHub read goes through `gh api --include` (or direct HTTP), so the publisher reads the **status line and headers**, not just stderr (M4r1-S8).

**Preflight is a lookup (r4).** Before E5 the publisher does exactly what a lookup does (off the hub lock), so a restore, a crash after success, or an effect missing from a restored ledger is found, not sent twice. In E13's transaction (triggered when `exec.authority` differs from `exec.publisher_authority`, or when `exec.publisher_authority` is absent while any non-terminal row exists), the publisher persists meta `exec.publisher_restored_at` = boot time; for every row, the absence rule uses `max(sent_at, restored_at)` whenever `restored_at` is within `ABSENCE_AFTER_MS + ABSENCE_GAP_MS` of the preflight, so a row re-proposed after a restore still requires the full 2 min wait and two reads:

| Kind | Endpoint (the publisher's own login) | Found | Absent | Precondition |
| --- | --- | --- | --- | --- |
| `push` | `git ls-remote <url> refs/heads/<branch>` (the full ref: `--heads <branch>` matches by suffix, M4r1 notes) | the remote tip is `new` | it's `lease` (or there's no such ref and `lease` is none) | the same: any other tip breaks it (`branch_moved`) |
| `pr_create` | `GET repos/{r}/pulls?head={owner}:{branch}&state=all`, paginated | **any PR, in any state, whose `head.sha` is `head`** (M4r1-S20); `reused` is true when it was found before this effect's first send | the list answered with none | the branch's remote tip is `head` |
| `review_post` | `GET repos/{r}/pulls/{pr}/reviews`, paginated | a review by this login whose body has the marker (with `v=N`) | the list answered without it | the PR is open at `head` (`GET repos/{r}/pulls/{pr}`: `head.sha`, `state`) |
| `comment_reply` | `GET repos/{r}/pulls/{pr}/comments`, paginated: a reply is a review comment, never an issue comment (M4r1-B2) | a comment by this login with the marker and `in_reply_to_id = reply_to` | the list answered without it | the PR is open; the comment it answers exists |
| `issue_comment` | `GET repos/{r}/issues/{n}/comments`, paginated | a comment by this login with the marker | the list answered without it | the PR or issue is open |
| `reviewers_request` | no read: GitHub ignores a reviewer already requested, so a second send can't duplicate it (r2 notes) | | **absent by rule**, at once: no 2 min wait and no second read | the PR is open (its number from the parent's receipt, r2-N2b) |

**When "absent" counts (M4r1-B2, r1-S4, r1-S10, r2).** GitHub's lists can lag an object just made, and a request cut off by a deadline, a crash or a restore can still complete. So, for any effect with `sent_at` set (a lookup after E8, the preflight after E7d, or any non-terminal row reset by E13 including `sends = 0`, Proposed and Unknown, r1-S10, r2):
- an `Absent` counts only from a lookup that **started at least `ABSENCE_AFTER_MS` (2 min) after the last `sent_at`**; an earlier one is retried at that time;
- for `review_post`, `comment_reply` and `issue_comment`, which GitHub doesn't dedupe, it needs **two `Absent` reads at least `ABSENCE_GAP_MS` (60 s) apart**, both after that 2 min (`exec_effects.absent_at` keeps the first; an `absent_at` earlier than `sent_at + ABSENCE_AFTER_MS` never counts, r2);
- `push` (a resend of the same `new` is "up to date") and `pr_create` (GitHub refuses a second open PR for one head, below) need one; `reviewers_request` needs none, since it's absent by rule (r2 notes).
- **Recording proof (r1-S4):** the publisher sets `exec_effects.absence_proved_at` when proof completes (two reads 60 s apart and 2 min after `sent_at` where the kind needs two; one read after 2 min for `push` and `pr_create`; at once for `reviewers_request`). E10 clears `absent_at`, `absence_proved_at` and `sent_at` so the next preflight takes one `Absent` at once (r1-S10). Any write of `absent_at` or `absence_proved_at` raises `revision`, so the feed emits a change row and `effect_permitted` offers `retry` (E14) only with `absence_proved_at` set.
A preflight for an effect with `sent_at` unset (never sent, or cleared by E10) outside a post-restore window takes one `Absent` at once.

**How a send's answer is read (M4r1-S8):**

| Answer | Row |
| --- | --- |
| 2xx with the object's ids | E6 |
| 400, 404, 410, 422 (other than below), a 403 that isn't a rate limit; `git push` rejected (non-fast-forward, stale lease) | E7 (Failed) |
| **422 "A pull request already exists for …"** on `pr_create` | a lookup at once, which finds it: E6 with `reused: true`, never Failed (M4r1-B6) |
| 429; 403 with `x-ratelimit-remaining: 0` or a secondary rate limit; 503 with `Retry-After`; 401 (the sign-in expired) | E7d, with publisher-level attention for 401 and rate limits ("GitHub's sign-in on studio expired: run `gh auth login` there") |
| a local failure before anything was sent: `gh` missing, not signed in, the bundle fetch into the publishing clone failed | E7d (`next_at` + 1 min, attention after 10 min) |
| a timeout (60 s), a lost connection, any other 5xx, an answer it can't read, `git push` failing after it connected | E8 |

**Push mechanics (V20, r2).** The publisher never uses a worker workspace or any checkout an agent can reach. It keeps its own bare clone per repo under `<WH_STATE>/publisher/<owner>/<name>.git`, created with `git clone --bare` from the repo's canonical HTTPS URL. Before any network call, it verifies that `git config --get remote.origin.url` matches that canonical URL. It fetches origin first so the clone holds the bundle's prerequisites, fetches the payload's verified bundle (`git fetch <bundle> <ref>:refs/wh/publish/<effect>`), checks that `new` is that ref's tip and that `lease` is its ancestor (fast-forward) or that `rewrite` is set, then runs `git push --force-with-lease=refs/heads/<branch>:<lease or empty> <url> refs/wh/publish/<effect>:refs/heads/<branch>` under `SAFE_GIT` and the hardened git flags and environment in §25.2. A lease on every push, even a fast-forward, makes it a compare-and-swap on the remote: a branch someone else moved is a definite refusal (E7), never an overwrite (T15).

**Deadlines.** Every provider call has a 60 s deadline (`git push` and `gh` alike); past it the call is abandoned and the effect is E8 (Unknown). So no effect stays Sending, and the one-per-repo index never wedges a repo.

**Order.** `parent` chains effects that must go in order: a PR after its push, its reviewers after the PR; a round's replies, then its answers' comment, then its re-request, each the parent of the next (`build::address::push`'s "contract's order"). A child waits until its parent is Confirmed; a parent that ends Failed, Denied or Invalidated invalidates its waiting children (E4, `reason: parent_failed`). **Effects on one repo send one at a time, the oldest eligible first** (M4r1-S19): one whose docket is held, whose parent isn't Confirmed, or whose `next_at` hasn't come doesn't block the repo. `repo` is stored lower-cased, so the one-per-repo index can't be dodged by case. Different repos go in parallel. A review's replies have the review as parent, so a review that posted but lost two of its replies is never posted again to repair them: only the two replies are looked up and sent (WH-FLEET §10).

### 25.6 Fencing and the kill switch

- **One publisher.** There's one control plane (D1); the publisher runs only in its `serve`, only when `control::role::intake` is true (§25.1). A hub's `legacy` work (§25.1) keeps its own `gh` until it finishes, and never publishes a `v2` run's effects.
- **Its generation.** Meta `exec.publisher_gen` grows by one each time the publisher starts. A Sending row carries the generation that sent it. **Before the boot sweep, every send task of an older generation in this process is aborted and joined** (a supervisor restart of the task, M4r1-S9). Then, before any send: every Sending row is moved to Unknown (E8, `publisher_restarted`); and when `exec.authority` differs from meta `exec.publisher_authority`, every Authorized or Sending row to Unknown (E13, `restored`); then the meta is updated. **E6, E7, E7d and E8 commit only when the row's `publisher` is the current generation**; an older task's answer is logged and dropped. So one request never goes out twice, and a restored ledger reconciles before anything goes out (T20's provider half).
- **Kill switch.** `execution.publisher`: `on` sends; `hold` sends nothing (E5 waits), and lookups still run, so Unknown effects can still be confirmed. The owner can hold it from Settings or `wh settings set execution.publisher hold`. A held docket (`hold` on the record) holds its own effects the same way.
- **Attention (M4-G's).** An effect Unknown for 10 min is an attention item, `{docket, kind: "effect", effect, text: "D-40's PR may have opened: GitHub didn't answer. Look, then resolve it."}`, with **Look** (`wh effect show`, the lookups' answers), **Look again** (`lookup`) and **Resolve**; a Failed or Invalidated effect whose controller is waiting on it, with **Retry** (§25.9); and the publisher-level ones above (sign-in expired, rate limited).

### 25.7 Tables

```sql
CREATE TABLE IF NOT EXISTS exec_effects (
  effect_id TEXT PRIMARY KEY,
  op_key TEXT NOT NULL UNIQUE,             -- ends in :v<n> (M4r1-B6)
  controller TEXT NOT NULL,                -- review | build | owner
  kind TEXT NOT NULL,                      -- EffectKind
  docket TEXT NOT NULL,
  run_id TEXT,                             -- the run whose result it publishes, if any
  repo TEXT NOT NULL,                      -- `owner/name`, lower-cased (M4r1-S19)
  target TEXT NOT NULL,                    -- display, as EffectView.target
  payload TEXT NOT NULL,                   -- the payload blob's digest (in `blobs`)
  basis TEXT,                              -- Basis, JSON; set by E2
  state TEXT NOT NULL CHECK (state IN ('proposed','authorized','sending','confirmed','unknown','denied','invalidated','failed')),
  sends INTEGER NOT NULL DEFAULT 0,        -- sends that may have reached GitHub (deferrals don't count)
  publisher INTEGER,                       -- the publisher generation that last sent it
  receipt TEXT,                            -- ProviderReceipt, JSON
  reason TEXT,                             -- a ReasonCode
  detail TEXT,                             -- the provider's words, display-safe; or the owner's text on E12
  resolved_by TEXT,                        -- E12 (M4r1-S17)
  absent_at TEXT,                          -- the first Absent read counted toward two (M4r1-B2)
  absence_proved_at TEXT,                  -- when absence proof completed; cleared at E10 (r1-S4)
  parent TEXT REFERENCES exec_effects(effect_id),
  next_at TEXT,                            -- the next lookup or deferred send
  handled_at TEXT,                         -- its controller's hook ran (M4r1-S1)
  revision INTEGER NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  sent_at TEXT,
  settled_at TEXT,
  CHECK (state <> 'confirmed' OR receipt IS NOT NULL OR reason IS 'resolved')  -- confirmed by the provider's ids, or by the owner's word (E12, r1)
);
CREATE INDEX IF NOT EXISTS exec_effects_state ON exec_effects(state, next_at);
CREATE INDEX IF NOT EXISTS exec_effects_docket ON exec_effects(docket, created_at);
CREATE INDEX IF NOT EXISTS exec_effects_unhandled ON exec_effects(state) WHERE handled_at IS NULL AND state IN ('confirmed','failed','invalidated','denied');
-- At most one effect in flight per repo.
CREATE UNIQUE INDEX IF NOT EXISTS exec_effects_sending ON exec_effects(repo) WHERE state = 'sending';
```

The change feed's triggers (§21.7) write `effect:` rows for `exec_effects` inserts and changes of `revision`, `state`, `basis`, `receipt`, `reason`, `handled_at`, `absent_at` and `absence_proved_at` (r1, r1-S4). `exec_effects` is **Local** and **essential to disaster recovery**: the signed log can't rebuild what was sent (WH-FLEET §3).

### 25.8 How controllers use it

`control::effects` is the controllers' only door:

```rust
// src/control/effects.rs (M4-B)
pub fn propose(tx: &mut Tx, s: &mut Signer, p: &Proposal) -> Result<EffectId>;          // E1
pub fn authorize(tx: &mut Tx, s: &mut Signer, e: EffectId, basis: Basis) -> Result<()>;  // E2, and its chain's children
pub fn invalidate(tx: &mut Tx, s: &mut Signer, e: EffectId, why: ReasonCode) -> Result<()>; // E4
/// Wait for a settled state, up to `timeout`, on the effect's watch (as `until_bound`).
pub async fn settled(shared: &Shared, e: EffectId, timeout: Duration) -> EffectView;
pub struct Proposal { pub op_key: String, pub controller: &'static str, pub docket: String, pub run: Option<RunId>,
                      pub repo: String, pub target: String, pub payload: Payload, pub parent: Option<EffectId> }

// src/control/hooks.rs (M4-A, M4r1-S12): what a controller does once its effect settles.
pub trait EffectHook: Send + Sync {
    /// Called after an effect is Confirmed, Failed, Invalidated or Denied, with no lock held.
    /// Idempotent: it may run again after a crash. It returns once its own writes are done.
    fn settled<'a>(&'a self, shared: &'a Shared, e: &'a EffectView) -> BoxFuture<'a, Result<()>>;
}
pub fn register(controller: &'static str, hook: Arc<dyn EffectHook>);   // `review`, `build`, at boot
```

**Hooks are durable (M4r1-S1).** After a settling commit (which also calls `control::store::resolve_children` when an effect confirms so any `ParentRef` child's stored `target` and `revision` update in the same transaction, r1-S5), the publisher calls the controller's registered hook, then sets `handled_at` in its own commit. At boot, and every pass, it calls the hook again for every settled effect with no `handled_at` (`exec_effects_unhandled`). Each hook is idempotent: `build::on_effect` writes `pr_number` only if unset, the `opened` event only once (keyed by the effect), closes panes that are open; `review::on_effect` marks the round posted only if not. A crash between E6 and the hook (kill point `publisher.confirmed`, §29.4) therefore loses nothing. **An effect with `controller: owner` has no hook** (r2 notes): its settling commit sets `handled_at` itself.

**Record entries queue while the pen is away (M4r1-S10).** Every `observed {what: "effect"}` entry, and the hooks' entries, go through `Signer::sign`, which queues them in `exec_record_outbox` when the docket's pen is away (V2), so an effect always reaches its terminal state.

**Approvals and `seen` (M4r1-S7).**
- **`seen` is the payload digest:** the digest of the exact bytes the publisher will send. `wh review preview` shows the rendered payload and its digest; `wh review post` approves that digest; Build's gates show the push's `new`, the PR's title and body, and approve their payloads' digests.
- **Review in `ask` mode proposes at preview time**: `wh review preview` renders the review (off the lock: `pr_diff`, the login), proposes `review_post` and its `comment_reply` children, and shows them. `wh review post` is the owner's E2 for the review, with the same `approval` entry as today, and so for each reply in the same transaction. A preview after the draft changed proposes `v<n+1>` (and E4s the old one, `draft_changed`).
- **`auto` is a standing order the owner wrote**: the repo's `post = "auto"` in `review.lua`, or a posting rule that passed (`rule`), named in `basis.detail`. A ready marker alone never authorizes anything: the checker's `READY_TO_POST` triggers the controller to check the standing order, which is the basis.
- **Build's E2 checks**, in the gate's transaction: `approved_head == push.new`; the PR payload's `body` digest equals the digest of the text the owner was asked about (`asked_pr`); its `title` is the asked one; no `.tmp/` files between `base_head` and `new` (today's `open_pr` checks, moved before the proposal).

### 25.9 What a controller does when an effect doesn't confirm (M4r1-B6)

| Kind | Failed | Invalidated | Denied | Unknown at `MAX_SENDS`, proved absent | What the owner sees and can do |
| --- | --- | --- | --- | --- | --- |
| `review_post` | the round stays `awaiting`; attention "GitHub refused the review: <detail>" | `head_moved`: Review follows the head (`saw_head`), and the next round's review is a new action; `draft_changed`: the new version is already proposed | the round stays `awaiting` with nothing to post | attention | **Retry** (a fresh `v<n+1>` rendered now), **Resolve**, or dismiss the round |
| `comment_reply` | the review stands; attention per reply | `parent_failed`: none sent | | attention | **Retry** that reply |
| `push` | Build's step stays at its gate; attention with GitHub's words (a rejected lease means someone pushed: "wh/D-40 moved on GitHub") | `branch_moved`: the same, and the owner decides (look, then retry on the new tip after a rebase round) | the step stays at its gate | attention | **Retry** (re-proposed against the current remote tip as `lease`, after the owner looked) |
| `pr_create` | Build stays `opening`; attention | `branch_moved` (a CI bot pushed after the publisher): Build re-checks the branch and proposes a new push and PR at the new tip, or asks the owner | stays `opening` | attention | **Retry**; Resolve with a `pr_number` |
| `issue_comment` | attention; the round's replies stand | `parent_failed` | | attention | **Retry** |
| `reviewers_request` | attention, nothing blocks | `parent_failed` | | attention (absent by rule, §25.5) | **Retry** |

**`retry`** is `POST /api/v1/effects/{effect}/commands {action: "retry"}`: allowed on Failed, Invalidated, and Unknown with `sends = MAX_SENDS` after a recorded absence (E14 first, r2-N2). It wakes the controller with the effect; the controller re-renders the action from its current state and proposes `v<n+1>` (refused while an older version is Sending or Unknown), with a fresh basis where its policy needs one. The owner never edits a payload.

## 26. M4: Review and Build through the dispatcher

### 26.1 What changes from M1 (S2 reversed)

In M1 and M2, Review and Build open their panes themselves (`review::panes::open_in`, `src/review/panes.rs:69`; `build::steps::open_role`, `src/build/steps.rs:343`) and record an attached run in their claim's commit (A32, S2). In M4 every role they start is a **dispatched run**: `dispatch::submit(shared, &Submitter::Controller(kind), req, Origin::Review | Origin::Build, policy)`, and records the run. They don't wait for a pane (`until_bound`): a role may wait in the queue, so each controller's own loop follows its runs' status and results on each tick (`rounds::progress`, `src/review/rounds.rs:996`, reads `exec_results` and `RunState`, never a worktree's status file, which may be on another Mac). The dispatcher places it (§18), the worker prepares its workspace, launches the wrapper and activates it, and its end comes through A19 (remote) or A19t (embedded, B1).

- `open_reviewer` (`src/review/rounds.rs:774`), `start_checker` (`:1036`), `open_role` (`src/build/steps.rs:343`, its callers at `:467`, `:971–972`, `src/build/address.rs:460`, `src/build/prereview.rs:67`) call `submit` instead of opening a pane. Their `adopt` and claim code goes: A11 writes the claim (§6.2).
- Herdr Macs keep the legacy launch (D8, Q11): `panes::open_in`'s Herdr branch and Build's are untouched, and still record no run; their PRs and Builds are `engine: legacy` (§25.1).
- **`legacy` work keeps M1's attached runs, on any hub, until each is done** (M4r1-S11): `rounds::progress` reads worktree status files for a `legacy` PR, as today, and `exec_results` and `RunState` for a `v2` one. Only `v2` work does what this section says.
- §7.2's grep for `rt.open(`, `panes::open`, `open_in(` and `open_role(` on the M4 head finds only the dispatcher's worker path and the two Herdr branches.

### 26.2 Roles as runs

| Role | `RoleSpec` | Workspace | Inputs (§26.3) | Result (§26.6) |
| --- | --- | --- | --- | --- |
| Review reviewer `name` | `reviewer`, instance `review:<repo>#<pr>/r<round>/<name>`, round | `git {repo, base, head: round head, mode: blind}` | its brief (`briefs.rs`, per reviewer), the PR's context (`github::fetch_context`) | `draft`: `.tmp/rounds/<r>/review.json`, `.tmp/rounds/<r>/report.md`, ready at `READY_TO_POST <head>` (`rounds::ready_for`) |
| Review checker | `checker`, `review:<repo>#<pr>/r<round>/check` | `git {…, head: round head, mode: isolated}` | the merge brief (`parts/merge-drafts.md`), each admitted draft | `verified`: `.tmp/rounds/<r>/review.verified.json`, ready at the checker's marker as `start_checker` sets it |
| Build planner and builder | `builder`, `build:<docket>/builder` | `git {repo, base, head: base head, mode: writable, lineage: "build:<docket>"}` | the plan or build brief, the issue's snapshot | `plan` (`.tmp/plan.md`, at `PLANNED`), then `built` (at `BUILT <head>`, with a `ReturnBundle`) |
| Build checker | `checker`, `build:<docket>/checker` | `git {…, head: checked head, mode: isolated}`, code from the lineage's bundle | the check brief | `verdict`, at the checker's marker |
| Pre-review reviewer `i` | `reviewer`, `build:<docket>/prereview/<i>` | `git {…, mode: blind}` | its brief | `draft` |
| Address round | `builder`, `build:<docket>/builder` (supersedes the last) | the lineage | the address brief, the PR's threads snapshot | `replies` (`.tmp/replies.json`, at `BUILT <head>`, with a `ReturnBundle`) |

- **Placement.** Review and Build configs gain `placement` (`auto` by default; `pool:<name>`, or `pin:<label>`) and `requires`, per repo (`[repos.<owner/name>]`), so a repo whose tests need `xcode` says so once. Priority `normal`.
- **Policy.** As M1's (`PolicyInput`, §7.1): `launch: Argv(…)` from `agentcli::reviewer` or Build's `wall::argv`, `deliver_after_ready: true` (the prompt goes through `then_deliver`, §8.5, never `panes::deliver`), the same session labels and pane labels.
- **Features (r1-S3).** Each of these roles needs protocol minor 1's features (§28.1) for every command and event it uses:
  - every Review and Build role needs `inputs.v1`, `results.v1` and `finish.v1` (§26.3, §26.6, §27.3);
  - Review's roles also need `refresh.v1` (§26.8: live reviewers receive `Refresh` on mid-round head moves);
  - Build roles on a writable lineage (planner, builder and address round) also need `checkpoints.v1`, `lineages.v1` and `checks.v1` (§26.5, §26.7);
  - Build's isolated checker and pre-review reviewers need `inputs.v1`, `results.v1` and `finish.v1`.
  A worker without any required feature isn't eligible (§18.3 row 6, `missing_feature`).
- **Supersede.** A controller ends its own run by `cancel` (A20, Controller) or replaces it with `RunRequest.supersede` (the same instance, §5.4 #1): a new round's reviewers, Review's checker-only refresh, Build's address round.
- **Finish (M4r1-S15).** Controllers end interactive roles themselves (agents don't exit on their own), so a cancel would leave a reviewer with its draft `canceled`. `dispatch::finish(shared, by: Controller, run)` ends a run whose required results are all admitted (else 409 `invalid_state`), **without changing `desired`**: for an embedded attempt the control plane closes its pane after the commit and the tracker's release ends it (A19t); for a remote one it queues `Finish {attempt, generation}` (§28.1), the worker closes the pane and reports `Ended` (A19). Either way §27.3's rule makes it `completed`. `exec_runs.finish_requested_at` records the ask (a run change, so a revision).

### 26.3 Inputs, context and blind separation

`Prepare.inputs` (`InputRef`, §3.13) carries every file a role starts with, as blobs the control plane holds: never a path, never another run's directory (WH-FLEET §8).

- **Where they land (M4r1 notes).** With `inputs.v1`, the worker writes each into `<workspace>/.tmp/inputs/<purpose>/<name>`, for every `InputRef.purpose`: M2's `image`, `brief` and `file`, and M4's `context`, `draft` and `snapshot`; any other purpose is refused (`PrepareFailed {reason: invalid_input, permanent: true}`). `name` is a file name, checked locally (no `/`, no `..`, ≤ 128 bytes). Briefs name those paths. A minor-0 worker keeps M2's rule (the run's directory). `.tmp/` is already outside every commit (Build refuses `.tmp/` files, `src/build/steps.rs:1290`).
- **The context manifest.** The controller writes the run's inputs into `exec_runs.policy` as `inputs: [InputRef]`, in the accept transaction, after putting the blobs (off the lock: `fetch_context`, briefs, snapshots are I/O). `dispatch::prepare` copies them into `Prepare.inputs`. A changed required input means a new run (WH-FLEET §8: "A changed required revision invalidates the old release").
- **Blind (`IsolationMode::Blind`, M4r1-S13).** Each reviewer is its own run: its own attempt, workspace key (`git:<repo>:blind:<run>.<n>`), run directory, run token and agent session. Its inputs are its own brief and the PR's context, nothing of another reviewer's.
  - **Its own repository, not a worktree:** a blind workspace is `git clone --shared <the worker's configured clone> <WH_STATE>/worker/ws/<run>.<n>` (from a bundle: its own clone of the bundle), detached at `head`. Objects are shared through alternates, but there's no shared worktree list, so `git worktree list` in one reviewer's repository shows no other's.
  - **No talk between them:** `/agent/v1` refuses `messages` (send and reply), `note` and `brief` reads that would reach another run of the same round while either run's role is blind: 403, "reviewers in a round don't see each other's work".
  - Its result is admitted to the control plane (§26.6) and isn't a docket artifact: no `/agent/v1/artifacts` listing shows it, and only a checker run's `Prepare` names it. Reviewers can be on different workers.
  - **What channel remains: none, beyond the owner.** A reviewer reaches another only through what the owner sends to both. (Today's reviewers share a checkout's worktrees and the checker reuses the first reviewer's worktree; M4 ends both.)
- **The fresh checker.** A new run, `isolated`, at the round head, whose inputs are the admitted drafts as `draft/<name>-review.json` and `draft/<name>-report.md`, plus the merge brief. Its worktree has no reviewer's probes or builds in it; the brief says each draft's reviewer and agent, as `start_checker` does now.

### 26.4 Workspaces in M4

M3 prepares `isolated` from a local clone (§18.11). M4 adds, in `src/worker/workspace.rs`:

| Mode | Source | Prepared | Kept |
| --- | --- | --- | --- |
| `blind` | as `isolated` | a worktree of its own, detached at `head` | released at the end |
| `isolated` from a bundle | `CodeSource::Bundle {digest, bytes, refs, base}` | `GET /worker/v1/blobs/{digest}`, verify the digest, `git bundle verify`, clone (a full bundle) or fetch (a thin one, into the clone that has `base`) from it into the worker's bundle cache for that repo, then a worktree at `head` (deckhand's `repos.rs` does the same) | released |
| `writable` | the lineage's home worker: its existing worktree; a new home: the lineage's checkpoint (§26.5) | the lineage's worktree at `<WH_STATE>/worker/lineages/<lineage>/<generation>` (M4r1-S4) | **kept** between attempts (`WorkspaceDisposition::Kept`); released by `ReleaseLineage` when the Build ends or the lineage moves |

**Which source.** `dispatch::prepare` chooses: `LocalClone` when the worker's `repos` has the repo and its trust is `owner`; else `Bundle`. A bundle is made by the control plane from its own clone, off the lock in `control::bundles::make(repo, base, head, full) -> Result<CodeSource>`, kept as a blob keyed by `(repo, base, head, full)` so a fan-out of reviewers makes one. **Full or thin (M4r1-S3):** a worker whose `repos` doesn't have the repo, and any bundle for a spec with no `base`, gets a **full** bundle (`git bundle create <file> <head>`, every object reachable from `head`; `CodeSource::Bundle.base` none), which clones on an empty worker. A worker that has the repo gets a **thin** one (`base..head`, `base` set as its prerequisite), which it fetches into the clone that already has `base`; a thin bundle whose prerequisite the worker lacks is `PrepareFailed {reason: revision_unavailable, permanent: false}`, and the next Prepare sends a full one. Bundles over 25 MiB go up and down in chunks (§26.5's blob routes). The attempt stays Reserved until the bundle exists; then Prepare goes out. **A bundle that can't be made** (the control plane's clone lacks `head`, a git error) ends the attempt `not_started`, reason `bundle_failed`, through A3b (§27.1), and the run requeues counted (M4r1 notes). A sandbox (`TrustClass::Sandbox`) only ever gets bundles (§12).

**Platform requirement (macOS 11 or later).** Wheelhouse requires macOS 11 (Darwin 20) or later on macOS hubs and workers. All filesystem access beneath a workspace root goes through `src/worker/safe_fs.rs` using kernel directory descriptors (`openat` with `O_NOFOLLOW` / `O_DIRECTORY`, `O_NOFOLLOW_ANY` on macOS 11+, and `openat2` with `RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS` on Linux with a component-walk fallback).

### 26.5 The writable lineage and the checkpoint handoff (T13)

A Build keeps **one writable workspace lineage**, `build:<docket>`: one worktree, on one worker at a time, across plan, build, check rounds and address rounds. `exec_attempts_writer` (§5.2) keeps one writer on its key at a time; `exec_lineages` says where it lives. **M4-C creates the `exec_lineages` row** in the accept transaction of a Build's first role on that lineage (M4r1 notes).

```rust
// src/execution/workspace.rs, (M4)
pub const CHECKPOINT_VERSION: u32 = 1;

/// A lineage's state at a cut: what a new home restores, and checks it got.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Checkpoint {
    pub v: u32,                               // CHECKPOINT_VERSION
    pub lineage: String,                      // `build:D-40`
    pub generation: u32,                      // the lineage's generation it was cut in
    pub repo: String,
    pub base: GitOid,                         // the Build's base: the bundle's prerequisite
    pub tip: GitOid,                          // HEAD at the cut
    pub bundle: ReturnBundle,                 // §3.8: a thin bundle of base..tip, refs `refs/heads/wh/<docket>` → tip
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dirty: Vec<FileChange>,               // what differs from `tip` in the worktree, in path order
    /// One tar of every `Write`'s bytes, by path (M4r1-S2): one blob per checkpoint, not one per file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files: Option<Digest>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub excluded: Vec<Excluded>,              // what a restore won't have, listed before anyone relies on it
    pub tree: Digest,                         // the tree digest after restoring (rule below)
    pub creator: AttemptRef,
    pub worker: WorkerId,
    pub at: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "change", rename_all = "snake_case")]
pub enum FileChange {
    /// mode: 0o100644, 0o100755 or 0o120000 (a symlink: its target is the content).
    /// `untracked`: a file git doesn't track and doesn't ignore (M4r1-S5): carried, so nothing is lost without consent.
    Write { path: String, mode: u32, digest: Digest, bytes: u64, #[serde(default, skip_serializing_if = "std::ops::Not::not")] untracked: bool },
    Delete { path: String },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Excluded { pub path: String, pub why: ExcludeWhy }

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExcludeWhy { Ignored, Oversized, SymlinkOutside, Lfs, Submodule, HardLink, SpecialFile, UnsafePath }
```

**The tree digest (M4r1-S6).** Over every file **a restore produces**, in byte order of their paths: the tracked files at `tip`, with `dirty` applied (untracked writes included), **minus** every `excluded` path:

```text
tree = "sha256:" + lowerhex(SHA-256("wh-tree/v1\n" || for each path: "<mode, 6 octal digits> <lowerhex SHA-256 of its bytes> <path>\n"))
```

A symlink's bytes are its target. An excluded tracked file (an oversized one, an LFS object, a submodule) isn't in `tree`, since a restore doesn't have it. So bytes, modes and the revision (`tip`) are all checked: the three T13 asks for.

**The checkpoint's tar (r2-N7).** `checkpoint.files` is reproducible: the same `dirty` makes the same bytes on any machine, so the digest can be checked and the fixture computed. `worker::checkpoint::pack` writes it itself, not through a tar crate, so these bytes are the contract:
- POSIX ustar (POSIX.1-1988), one 512-byte header per `Write` in `dirty`, **in byte order of `path`**, then its bytes padded with zeros to a multiple of 512, then two zero blocks, and nothing after them (no padding to a record);
- every entry a regular file (typeflag `0`) holding the `Write`'s bytes (a symlink's target, for `0o120000`); the restore takes each file's mode from `dirty`, never from the tar;
- `name` the path when it fits in 100 bytes, else split at the leftmost `/` that fits into `prefix` (at most 155) and `name` (at most 100), as Python's `tarfile` does (r1); a path that can't be split is excluded as `oversized`;
- `mode` the `Write`'s mode `& 0o7777` (`0644`, `0755`, `0` for a symlink); `uid`, `gid` and `mtime` 0; `uname`, `gname` and `linkname` empty; `devmajor` and `devminor` 0; `magic` `ustar\0`, `version` `00`; no extended (`x`, `g`) or GNU headers;
- each numeric field in octal digits, zero-padded to its width less one, then a NUL; `chksum` six octal digits, a NUL and a space, summed over the header with `chksum` as eight spaces.

**When a checkpoint is cut.** At the end of every builder attempt (plan, build, address), the worker cuts one before it releases the lineage's lock: `git bundle create` of `base..HEAD` (its `ReturnBundle`, `purpose=return_bundle`), one tar of every changed tracked file and every untracked, non-ignored file (`purpose=checkpoint_files`), and the manifest (`purpose=checkpoint`). Files over 25 MiB, ignored files, symlinks out of the worktree, LFS objects and submodules are listed in `excluded`, never sent (WH-FLEET §8). It sends `CheckpointReady { checkpoint: <manifest digest> }` (§28.1) and names the manifest in its receipt's `outputs` (A19); an embedded attempt names it in the tracker's release (A19t's `observed_exit` receipt, signed by the worker key as now).

**The lineage's last writer (M4r1-B5).** `exec_lineages.last_writer` is the attempt that last became the lineage's writer: set when an attempt on the lineage's key takes A11 or A23a, which is the attempt with the highest `lineage_seq` (below, r2-N4). A checkpoint counts only if it's that attempt's.

**Verifying it (control plane, off the lock, M4r1-S6).** `control::checkpoints::verify(digest)`:
1. every blob present with its digest and size;
2. the bundle fetched into the control plane's own clone (`git fetch <bundle> refs/heads/wh/<docket>:refs/wh/checkpoints/<digest>`, which is also `git bundle verify`), its ref equal to `tip`, `tip` descending from `base`;
3. **the tree recomputed**: a scratch worktree of the control plane's clone at `tip` (`<WH_STATE>/checkpoints/<digest>`), the tar applied, `dirty`'s deletions made, `excluded` paths removed, and §26.5's digest computed; it must equal `tree`. The scratch worktree is then removed.

Then, under the lock, `exec_checkpoints.state = verified`, and **`exec_lineages.checkpoint` moves to it only if its `generation` equals the lineage's and its `creator` is the lineage's `last_writer`, or its creator's `lineage_seq` is higher than the current pointer's creator's** (M4r1-B5, r2-N4). An older or other-generation checkpoint is kept as `verified` and never pointed at. A missing blob, a bad bundle or a tree that doesn't match is `refused` (`checkpoint_incomplete` or `checkpoint_mismatch`).

**Blobs for M4 (M4r1-S2).** M2-A's blob routes serve only `Prepare.inputs` and `source`, and take PUTs only for a live attempt. M4-C owns all of `worker_api.rs`'s blob routes (`blob_get`, `blob_put`, their quotas) and makes them:

| Route | Who, for what | Allowed when |
| --- | --- | --- |
| `GET /worker/v1/blobs/{digest}?attempt=<run>.<n>` | a worker, a blob a command to it names | the digest is in that attempt's `Prepare` (`source`, `inputs`, `checkpoint`), in the named checkpoint's manifest (its `bundle`, `files`), or in a `Refresh.source` for that attempt; the worker holds the attempt |
| `PUT /worker/v1/blobs/{digest}?attempt=<run>.<n>&purpose=<p>` | a worker, an attempt's output | the worker holds the attempt, or held it and it ended within `blob_grace` (10 min); **or** the worker is the attempt's lineage's home and the blob belongs to that lineage's latest checkpoint (no time limit: a home that comes back finishes its upload) |
| `PUT /worker/v1/blobs/{digest}?lineage=<l>&generation=<g>&purpose=check_output` | the lineage's home, a `RunChecks` output | the worker is that generation's home; **its quota** is 16 blobs and 200 MiB per `(lineage, generation, head)`, and a check's output is cut to its last 4 MiB before it's put (r2 notes) |

**The purpose set, once:** `receipt`, `artifact`, `result`, `return_bundle`, `checkpoint`, `checkpoint_files`, `check_output`. Any other is 400. **Sizes:** 25 MiB per request (`artifacts::MAX`). A blob larger than that (a bundle, a checkpoint's tar) goes up in 16 MiB chunks: `PUT /worker/v1/blobs/{digest}/chunks/{i}?total=<n>&…` with each chunk's own `x-wh-content-sha256`, assembled and verified against `{digest}` on the last, up to 1 GiB per blob; and comes down with HTTP `Range`. A checkpoint is at most 3 blobs (bundle, tar, manifest), so the per-attempt quota (16 blobs) is never its limit; its bytes count toward a quota of 2 GiB per attempt for `return_bundle` and `checkpoint_files`, 200 MiB for the rest.

**Lineage states (M4r1-S5):**

| State | Means | Leaves by |
| --- | --- | --- |
| `live` | it has a home worker, which holds its worktree | **moving**: the owner's move, or an automatic one (below); **parked**: step 2 finds no checkpoint of the current generation to move (the home keeps its worktree and its generation); **ended**: the Build ends (Done, discarded), and `ReleaseLineage` goes to the home |
| `moving` | its next builder run is placed with no home (row 11) and restores the checkpoint; the only state in which `Prepare.checkpoint` is set (r2-N4) | **live**: A5 of the restore on the new home; **parked**: the restore failed (`checkpoint_mismatch`, `checkpoint_incomplete`); **ended**: the Build ends (r2-N4) |
| `parked` | no home that can run it and no checkpoint it can restore; **every candidate fails row 11** with the lineage's `reason` (r2-N4) | **live**: its home comes back, **only when it was parked by step 2** (the generation never moved, so the home's worktree is still this generation's); **moving**: the owner's move with `accept_loss`, or `restore_from_branch`, **the only way out after a failed restore** (the move raised the generation, so the old home's return revives nothing, r2-N4); **ended**: the Build ends (r2-N4) |
| `ended` | released | never |

**"Newer" is a sequence the control plane stamps (r2-N4).** At A5 of every writer attempt on the lineage's key, the control plane raises `exec_lineages.writer_seq` and copies it into `exec_attempts.lineage_seq`, in A5's transaction. It only grows. `last_writer` is the attempt with the highest `lineage_seq`, and a checkpoint is newer than another when its creator's `lineage_seq` is higher. Attempt numbers and times never decide it.

**Moving a lineage (the handoff).** In order, refusing at the first that fails:

1. **The old writer has stopped.** No attempt on the lineage's key holds it: none not Ended, none `held` (V8). An old writer still running blocks it: `lineage_busy` (T13: "active old writer").
2. **The last writer's checkpoint** is verified, of the lineage's current generation, and is what `exec_lineages.checkpoint` names (M4r1-B5). If it isn't (the last attempt's upload never finished), the lineage **parks**, and only the owner can move it, naming what's lost: `{action: "move", accept_loss: {checkpoint: <the newest verified one>, lost_attempt: <last_writer>}}`, the reply and the record saying "restores X, losing attempt Y's work".
3. **A preview first (M4r1-S5).** `{action: "preview_move"}` answers, writing nothing, `{checkpoint, tip, excluded, lost_attempt?, expected_checkpoint}`; a `move` must carry that `expected_checkpoint`, and is refused (`stale_revision`) if the pointer moved since.
4. **The move commits:** `exec_lineages.worker_id` NULL, `generation + 1`, `state = moving`; on the docket's record, `observed {what: "lineage", v: 1, event: "moved", lineage, from, generation, checkpoint, excluded: [paths], lost_attempt?}`, so what a restore won't carry is said where the owner looks; a `ReleaseLineage {lineage, generation: <old>}` goes to the old home, on the control lane, for when it's back (M4r1-S4). The old home's pending `RunChecks` for the old generation are rewritten in place as the no-op `ReleaseOffer` (V16). The next builder run is placed by §18 with no lineage home, never on the home it's moving from; row 11 needs `writable` and `bundles` (`unsupported_mode` otherwise: T13's "unsupported mode").
5. **Restore on the new home:** `Prepare { source: <a full or thin bundle of tip from the control plane's clone, by §26.4's rule>, checkpoint: Some(digest) }` (§28.1), set by `dispatch::prepare` only while the lineage is `moving` (a live lineage's run goes to its home, whose worktree is there, r2-N4): clone or fetch, check out `tip`, apply the tar and the deletions in order, compute the tree digest, and answer `Prepared { cwd, head: tip, tree }`. A5's check gains: for a restore, `head == checkpoint.tip` and `tree == checkpoint.tree`. **A mismatch ends the attempt** (M4r1-S6): the worker answers `PrepareFailed { reason: checkpoint_mismatch, permanent: true }`, and a `Prepared` whose head or tree doesn't match is taken as that same `prepare_failed` (A6, never a refused event that leaves it Preparing); the lineage goes back to `parked`: nothing runs on a restore that doesn't match (T13: "incomplete bundle, missing file").
6. On A5: `exec_lineages.worker_id` is the new home, `state = live`, and the worktree lives at `…/lineages/<lineage>/<generation>`. "No implicit loss of local edits": everything uncommitted is restored by bytes (untracked files included) or listed in `excluded`, which the preview showed.

**Automatic moves (M4r1-S5).** `dispatch::drive` moves a lineage by itself, under the lock, only when step 1 passes, step 2's checkpoint exists, **every `excluded` entry is `Ignored`** (anything else needs the owner's consent), and its home is revoked or quarantined, or unreachable with a run waiting for it for `execution.lineage_auto_move` (default 30 min, longer than `withdraw_after` on purpose: a sleeping laptop usually comes back). Otherwise the lineage waits for its home, and its run shows why.

**Restore from GitHub (M4r1-S5).** `{action: "restore_from_branch", branch?: "wh/D-40", accept_loss: {lost_attempt}}`: for a parked lineage with a dead home and no usable checkpoint, a new generation from the branch's remote tip (`ls-remote`, the control plane's clone fetches it), with no dirty files, the record naming the attempt whose unpushed work is lost. So a lineage is never stuck for good.

**The old home** after a move holds a worktree for a generation it no longer owns: `ReleaseLineage` (applied when it's back) releases exactly that generation's path, so a late release can never touch the new generation's worktree; Register's verdict for the lineage's old attempts is `Stop` or `Void`. A `ChecksReported` from a worker that isn't the generation's home is stored `late` (M4r1-S4).

**`Settle` beyond the embedded worker (M4r1 notes).** §10.6 says `Settle` is "embedded only". From M4 the control plane sends it to any worker whose attempt it ended without that worker's own `Ended` (A27, A28, the tracker's A19t, a `finish` on the embedded worker), with the workspace's disposition (§28.2), so the worker frees the reservation and lock and keeps or releases the workspace as told.

### 26.6 Results: what a role hands back

A role's result is files its agent writes and a marker it sets, as today's agents do (`review.json` and `READY_TO_POST`). The control plane can't read a worker's disk, so the worker watches for them and hands them over.

- **The spec.** `exec_runs.policy.results: [ResultSpec]`:

  ```rust
  #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
  pub struct ResultSpec {
      pub name: String,                     // `draft`, `verified`, `plan`, `built`, `verdict`, `replies`
      pub files: Vec<String>,               // workspace-relative, checked locally as InputRef names are
      pub marker: Marker,
      pub required: bool,                   // the role is `completed` only with it (§27.3)
      #[serde(default, skip_serializing_if = "std::ops::Not::not")]
      pub bundle: bool,                     // also cut a ReturnBundle of base..HEAD (Build)
  }
  #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
  pub struct Marker { pub file: String, pub prefix: String }   // ready when the file's first line starts with `prefix`
  ```

- **The worker** (`src/worker/results.rs`) checks each marker every 2 s while the attempt runs and once at its end. When one reads ready, it PUTs each file as a blob (`purpose=result`), a bundle when asked, and sends `ResultReady` on the attempt's stream (§28.1): `{name, version, marker, files: [{path, digest, bytes}], bundle?}`. A later ready marker with other content is a new version, as a reviewer's draft updated after a delta is.
- **A stable read (M4r1-S16).** The worker reads the marker, then each file, then the marker again two seconds later, and each file again: only when the marker's line and every file's size and digest are the same both times does it hand them over. A file half written by the agent is never a result.
- **The version survives a crash (M4r1-S16).** The worker journals each version before sending (`wj_results (control, run_id, n, name, version, digest_of_files)`, a new journal table); after a restart, content it already sent keeps its number, and new content takes the next. So v1 never comes back with other bytes.
- **Before the end.** A remote worker checks every marker once more when its agent's process ends, and sends any `ResultReady` before its `Ended` on the same stream, so A19 sees it admitted. The embedded worker does the same check when the mirror shows the pane gone, then sets `worker::Results::finished(attempt)`, a lock-free leaf like `Partition` (§8.1). The tracker's release (A19t) of an attempt whose role has a required result waits, staying in its grace, until `finished` is set or 30 s more have passed (M0's `GRACE` is 6 s); past that, it ends `exited`, `result_missing`, and a result arriving later is stored `late` and never used. So the outcome is exact, and bounded.
- **The control plane** admits it (`control::results::admit`, in §5.4 #4's transaction): every blob present with its digest; the attempt is the run's current one **and isn't Ended** (M4r1-S16). It writes `exec_results` (§26.10) and wakes the run's controller (`review::on_result`, `build::on_result`). A result for an attempt that isn't current, or that has ended, is stored `late` and never wakes anyone (§4.4); a version number seen before with other content is refused (`result_conflict`, logged).
- **Partial drafts.** A marker that never reads ready is no result. A reviewer run that ends with no admitted `draft` ends `exited`, reason `result_missing` (§27.3), and Review's attention says so ("codex ended without a draft: retry it, or check with the drafts there are"), with **Retry** (a new run, `supersede`) and **Check now** (the checker with the drafts admitted). It never waits forever, and it never posts what wasn't admitted.

### 26.7 Checks: run where the checkout is, reported until repeated

`checks::run` (`src/checks.rs`) runs a repo's checks in the hub's own worktree and writes `check` entries that the hub saw, so they're **witnessed**; `checks::passed_at` (`:240`) gates Build's open and push on them. With the lineage on another worker, the hub has no worktree to run them in.

1. **On the worker holding the checkout.** The Build controller sends `RunChecks` to the lineage's home (§28.1): `{lineage, generation, head, checks: [CheckDef]}`, where `CheckDef = {name, run, timeout_s, required, digest}` comes from Build's config (`CheckSpec`) and `digest` is the SHA-256 of `name\nrun\ntimeout` so the definition the worker ran is pinned. **The worker runs them in a scratch worktree at `head`** (`git worktree add --detach` from the lineage's repository, removed after), never in the lineage's own worktree, so the next builder isn't disturbed and a formatter's edits never reach the next checkpoint (M4r1-S14). It runs behind its own wall (`checks::walled`'s rules) and answers `ChecksReported {lineage, generation, head, dirty: false, reports: [CheckReport]}`, each `{name, digest, exit, ok, ms, output: Digest, patch: Option<Digest>}`, with each output PUT as a `check_output` blob (§26.5). A report for a generation that isn't the lineage's current one, or from a worker that isn't its home, is stored `late` (M4r1-S4).
2. **Reported.** The control plane writes one `observed` entry per report, `data: {what: "check-report", v: 1, name, digest, head, dirty, ok, exit, ms, output, patch, reported_by: {worker, label}}`, signed by the hub, marked **said** by §6.2's `reported_by` rule. It's not a `check` entry: `fold` (`CheckBrief`) and `checks::latest` read only `check`, so a report never opens a gate (WH-FLEET §8: "A worker signature alone cannot promote a check to witnessed").
3. **Repeated by a trusted runner.** The control plane itself is the trusted runner in M4. When every required report passed at `head` (or Build's step asks regardless), `checks::repeat(shared, docket, lineage, head)` fetches the lineage's latest verified bundle into a scratch worktree of the control plane's own clone (`<WH_STATE>/checks/<docket>`), checks out `head`, and runs `checks::run` there: those are `check` entries, witnessed, and `passed_at` reads them. A failure the worker didn't see is shown beside the report ("passed on mbp, failed here"). **The repeat runs in today's walled runner** (`checks::walled`), as Build's checks do now (M4r1-S14): builder-written code runs on the Mac that holds the publisher's credential, with the wall's limits (it keeps `HOME`, and doesn't block the macOS keychain where `gh` keeps its token). That's no regression for the owner's own Macs; a runner with no credentials, which sandboxed work needs, is an open M5 item (§30.2).
4. **The embedded worker's lineage** is the hub's own disk: Build runs `checks::run` in it directly, as today, and the result is witnessed with no repeat.
5. **`wh check` from a managed agent** (`/agent/v1/checks`, §9.6) stays report-only: it writes the same `check-report`.

`evidence::of` (`src/evidence.rs:31`) lists reports as `said` ("`test` passed on mbp at 2222222, not repeated here yet"), and a docket's done still needs witnessed or checkable evidence.

### 26.8 Review: rounds, heads and the provider (T14)

| Situation | M4 |
| --- | --- |
| **Round inputs** | Each reviewer's run carries its round in `RoleSpec.round`, its brief and the PR's context snapshot for that head (§26.3). A changed brief or config makes the next round's runs, never edits a live one. |
| **The head moves mid-round** | `follow_head` waits for pushes to stop, as today. Then `send_deltas` (`src/review/rounds.rs:1502`) sends each live reviewer the new commits (a reviewer whose attempt has ended gets no `Refresh`: Review supersedes it with a new run at the new head, M4r1 notes): `Refresh {attempt, source, head}` (§28.1) puts them in the reviewer's workspace as `refs/wh/round-head` without touching its working tree, the worker answers `Refreshed {head}`, then the delta's message goes as a `Deliver` (§8.5) by binding. A reviewer whose draft then names the new head (`READY_TO_POST <new>`) hands in a new result version. `stand_down` cancels the round's runs (A20, Controller) when the change is too large, as its rules say today. |
| **Checker-only refresh** | Only the base moved (`set_aside_check`): Review supersedes the checker run (`supersede`, a new run of the same instance) with the same drafts as inputs at the new head. |
| **Partial drafts** | §26.6. |
| **Post policies** | `ask`, `auto`, `rule` are the effect's basis (§25.8): `approval`, `policy`, `rule`. A ready marker alone never authorizes anything. |
| **No stale draft posted** | The `review_post` effect's payload is the verified draft as rendered at preview (`ask`) or when the standing order fires (`auto`, `rule`), and `seen` is that payload's digest (§25.8, M4r1-S7); the preflight's precondition is the PR open at the round head. A moved head invalidates it (E5i), and Review follows the head (`saw_head`). |
| **A lost provider reply** | `review_post` goes Sending → Unknown (E8); the publisher's own lookup reads `pulls/{pr}/reviews` for the marker with its `v=N` (E9: found, confirmed; E10: proved absent by two reads 60 s apart, at least 2 min after the send, then sent again). A failed lookup is never absence (M4r1-B2). |
| **Duplicate review or reply** | Impossible by the marker lookup before every send (§25.5), and each reply is its own effect. |

### 26.9 Build: lineage, wall and the publisher (T15)

| Step | M4 |
| --- | --- |
| Plan | A builder run on the lineage, result `plan`. Approval as today. |
| Build | The same lineage (the next builder run supersedes the plan's: one writer). Result `built` with its `ReturnBundle`; the checkpoint at its end. |
| Independent check | A checker run, `isolated`, at `built`'s head from the bundle: never the builder's worktree. |
| Checks | §26.7: reported on the lineage's worker, repeated on the control plane, `passed_at` on the repeat. |
| Pre-review | Blind reviewer runs, as Review's. |
| Approval | The open gate (`ask_open`): the owner's answer authorizes the whole chain, `push`, `pr_create` and `reviewers_request`, in one transaction with one basis (M4r1-S7). Build's E2 checks (§25.8): `approved_head == push.new`, the PR payload's body digest is the asked text's, no `.tmp/` files, no first person. |
| Push | A `push` effect from the bundle, leased (§25.5): no branch overwrite. |
| PR reuse | `pr_create`'s preflight finds any PR whose head is the pushed tip (`reused: true`); a 422 "already exists" on the send is a lookup, then Found (M4r1-B6, S20). Reviewers are their own `reviewers_request` after it. |
| Failure after push, before the PR's answer | `push` Confirmed; `pr_create` Sending → Unknown at the crash or timeout; its lookup finds the PR by branch (E9). One PR, one push (T15). |
| Address | A builder run on the lineage with the threads' snapshot; result `replies` and a bundle; then `push` (leased on `pushed_head`, `rewrite` after a rebase), each `comment_reply`, `issue_comment`, `reviewers_request`, chained. |
| Merge | Read only, as today (`step_open`'s polling). Not an effect: GitHub merges, not Wheelhouse. |

The agent wall (`agentcli`) is unchanged: credential stripping, disallowed tools, no push. A builder in a sandbox has nothing to strip.

### 26.10 Tables

```sql
CREATE TABLE IF NOT EXISTS exec_lineages (   -- one writable workspace lineage per Build (§26.5)
  lineage TEXT PRIMARY KEY,                -- build:<docket>
  repo TEXT NOT NULL,
  docket TEXT NOT NULL,
  worker_id TEXT REFERENCES exec_workers(worker_id),  -- its home; NULL while it moves or before its first attempt
  prev_worker TEXT,                        -- the home it's moving away from, never the restore's (M4r1-S4)
  generation INTEGER NOT NULL DEFAULT 1,   -- +1 each time it moves
  checkpoint TEXT,                         -- the verified checkpoint a move restores: the last writer's (M4r1-B5)
  last_writer_run TEXT,                    -- the attempt that last became its writer (A11, A23a) (M4r1-B5)
  last_writer_n INTEGER,
  writer_seq INTEGER NOT NULL DEFAULT 0,   -- raised at A5 of each writer attempt (r2-N4)
  state TEXT NOT NULL CHECK (state IN ('live', 'moving', 'parked', 'ended')),
  reason TEXT,
  revision INTEGER NOT NULL DEFAULT 1,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS exec_checkpoints (
  digest TEXT PRIMARY KEY,                 -- the manifest blob's
  lineage TEXT NOT NULL REFERENCES exec_lineages(lineage),
  generation INTEGER NOT NULL,
  run_id TEXT NOT NULL,
  n INTEGER NOT NULL,
  worker_id TEXT NOT NULL,
  tip TEXT NOT NULL,
  tree TEXT NOT NULL,
  files TEXT,                              -- the tar's digest (M4r1-S2)
  state TEXT NOT NULL CHECK (state IN ('pending', 'verified', 'refused')),
  reason TEXT,
  at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS exec_checkpoints_lineage ON exec_checkpoints(lineage, generation, at);

CREATE TABLE IF NOT EXISTS exec_results (    -- what a role handed back (§26.6)
  run_id TEXT NOT NULL,
  n INTEGER NOT NULL,
  name TEXT NOT NULL,
  version INTEGER NOT NULL,                -- 1, 2, …: a new ready marker with other content
  marker TEXT NOT NULL,                    -- the marker's first line: `READY_TO_POST 2222222`
  files TEXT NOT NULL,                     -- JSON [{path, digest, bytes}]
  bundle TEXT,                             -- a ReturnBundle, JSON, when the spec asked for one
  disposition TEXT NOT NULL CHECK (disposition IN ('admitted', 'late')),
  at TEXT NOT NULL,
  PRIMARY KEY (run_id, n, name, version)
);

-- (M4r1-S15) a controller's `finish` (§26.2):
ALTER TABLE exec_runs ADD COLUMN finish_requested_at TEXT;
-- (r2-N4) the lineage's sequence when this writer attempt took A5; NULL for every other attempt:
ALTER TABLE exec_attempts ADD COLUMN lineage_seq INTEGER;
```

```sql
-- The worker journal (§5.3), (M4r1-S16): a result's version survives a crash.
CREATE TABLE IF NOT EXISTS wj_results (
  control TEXT NOT NULL,
  run_id TEXT NOT NULL,
  n INTEGER NOT NULL,
  name TEXT NOT NULL,
  version INTEGER NOT NULL,
  digest TEXT NOT NULL,                    -- over its files' digests, in path order
  sent INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (control, run_id, n, name, version)
);
```

All three `exec_` tables are **Local** and essential to recovery (a moved lineage, an admitted draft). The feed gains `lineage:` subjects for `exec_lineages` (carrying `docket`, with `exec_changes_worker_lineage` propagating a worker rename to its active lineages, §21.7, r1). Review's tracked PR row and Build's task gain `engine` (§25.1, M4r1-S11): in their own JSON state, set by `migrate_m4` (`legacy` for every one in flight).

## 27. The state machine's additions

### 27.1 Rows added to §4.2

The package that lands a row appends it to `transition.rs`'s `EDGES` and to §4.2's table, in the same commit (M3-A for A3w and A6r, M4-A for A3b). No phase is added. Counted after M2-A's A21u lands (47 ids, 44 step edges, 47 rows), M3 makes **49 ids, 46 step edges, in 49 rows**, and M4 **50, 47, in 50**.

| # | From → To | On (event, actor) | Guard | Persisted |
| --- | --- | --- | --- | --- |
| A3w | Offered, Reserved, Preparing or Stopping → Ended (`not_started`; `canceled` from Stopping) (M3; Stopping: M3r1-S8; unacked Offer: V18) | `withdraw` (Scheduler) | `dispatched`. Checked first (§18.8): no `Bind` was ever issued for the attempt (no `exec_bindings` row, no `bind` in `exec_outbox`), so nothing was created; its worker's time since its last exchange (or since this control plane's boot, if none since) is at least `stale_after + withdraw_after` (the control plane's monotonic clock, M3r1-S9), or it's `draining`, `quarantined` or `revoked`, or (V18) the attempt is still `Offered`, its `offer` row in `exec_outbox` is still `pending`, and no new Register or Exchange request has arrived from the worker since that row was queued (or since this boot) for at least `execution.offer_unacked_after`; from Offered, Reserved or Preparing, the run's placement isn't a `pin` to it. | Control tx: allocations released; the attempt's pending `offer` and `prepare` rows in `exec_outbox` rewritten in place as its `ReleaseOffer {offer, attempt}`, still pending (M3r1-S9d, V16), or, with none pending, an outbox `ReleaseOffer` to its worker for when it's back. Not started: the run requeued (R4) with reason `withdrawn`, uncounted, keeping `queue_seq` and `queued_at` (§27.2). Canceled: R6 ends the run `canceled`; record `run ended`. |
| A3b | Offered or Reserved → Ended (`not_started`) (M4, M4r1 notes) | `source_failed` (Control) | `dispatched`. Checked first: the control plane couldn't make the attempt's bundle (`control::bundles::make` failed); no `Prepare` was sent. | Control tx: allocations released; outbox `ReleaseOffer`; run requeued (R4), counted, reason `bundle_failed`. Record: none. |
| A6r | Reserved → Ended (`not_started`) (M3) | `prepare_failed` (Worker) | `dispatched`. Checked first: nothing was created. A `PrepareFailed` the worker sends before any `Preparing`, from checking the `Prepare` alone: a folder's missing path, M3's `no_source` or `unsupported_mode`, M4's `invalid_input` (§26.3). Anything that fails once preparing has begun (a bundle that won't fetch, a restore that doesn't match) is A6 from Preparing (r2 notes). It closes contracts round 4's gap: A6 left only Preparing. | As A6: journal lock and reservation released; allocations released; requeue by §27.2. |

`On` gains `Withdraw` (M3) and `SourceFailed` (M4); `Event` gains `Withdraw` and `SourceFailed`; `Edge` gains `A3w`, `A6r` (M3) and `A3b` (M4). `Edge::A3w.outcomes()` is `[NotStarted, Canceled]`, by the phase it leaves. All three are rows `step()` walks: the generated test covers them with every `(phase, event, actor)` as it does the rest, and a test asserts A3w's guard never passes from Starting (a Bind was issued there by A5).

### 27.2 The run's requeue count (M3r1-S4, S5)

R4's `requeue` guard counts `exec_runs.requeues` (§4.3). M3 gives `RunEvent::AttemptEnded` a field, `counted: bool`, and changes the guard:

```rust
RunEvent::AttemptEnded { outcome: Outcome, retryable: bool, requeues: u32, counted: bool }

// RunGuard::Requeue, (M3):
let requeue = matches!(*e, RunEvent::AttemptEnded { outcome: Outcome::NotStarted, retryable: true, requeues, counted }
                        if !counted || requeues < MAX_REQUEUES)
    && r.desired == Desired::Run;
```

An **uncounted** requeue passes whatever the count, and doesn't increment `exec_runs.requeues`. Uncounted are: `contended` (S9 note), `withdrawn` (A3w), a decline or prepare failure for a grant reason (§19.2, M3r1-S12), a decline from a worker that is now `draining`, and a per-worker permanent failure while another candidate exists (§18.3, M3r1-S3). So a flapping laptop can't use up a run's three automatic requeues, and a run with `requeues = 3` isn't ended because a laptop slept. M3-A's generated `run_step` walk covers `counted` both ways.

**An R4 for `not_started` keeps the run's `queue_seq` and `queued_at`** (M3r1-S5): a withdrawn or declined run keeps its place in its flow and its aging. Only R1 (accept) and R5 (an owner's retry) set new ones. A run with none (one an older build made after the upgrade, since §18.12's backfill runs once) takes the next place when it's queued, as R1's does (`put_run_moved`, M3-A r1).

### 27.3 Outcomes for roles with a required result (M4)

§3.5 says `completed` is "the role's required result was admitted". M4 makes it exact, for A19 (remote) and A19t (embedded, B1):

- A run whose policy names a `required` result (§26.6) ends **`completed`** when every required result has an admitted version for the attempt at the moment its end commits, and **`exited`** with reason `result_missing` otherwise.
- A19: a receipt that says `completed` without them is recorded `exited`, `result_missing`; a receipt that says `exited` with them is recorded `completed`. The receipt's own words stay in its blob; `AttemptEnd.outcome` is the control plane's.
- A19t: the tracker's release (§7.3) reads `exec_results` in the same `Core::commit`. `Edge::A19t.outcomes()` gains `Completed`: `[Exited, Canceled, Failed, Completed]`.
- **A controller's `finish` (M4r1-S15)** ends a run this way with `desired` still `run` (§26.2), so a reviewer finished with its draft admitted is `completed`. A cancel stays a cancel: a run canceled (`desired = cancel`) with a draft is still `canceled` (§4.4: a cancel's win is final).
- `failed` is untouched. A role with no required result (an interactive agent) is never `completed`, as M1.

### 27.4 The effect state machine

§25.4's table is `control::effects::EDGES`, with its own generated test: every `(state, on, actor)` with every value of the facts its checks read (lookup found, proved absent, failed; preconditions held or broken; `sends` below or at `MAX_SENDS`; **`basis` set or none**, so E10 and E10p are told apart, M4r1-B1; the row's `publisher` the current generation or an older one, M4r1-S9) gives exactly the row's target or `no_edge`, and no two rows pass at once. The walk includes the restore case: a Proposed row is never moved by E13, and an Unknown row with no basis never reaches Authorized. It lives in `src/control/effects.rs`, not `src/execution/`, because its checks read the store; its types are in `src/execution/effect.rs`.

### 27.5 The generated tests, all together

| Test | Package | Covers |
| --- | --- | --- |
| `transition`'s generated walk | M3-A, then M4-A | A3w (with Stopping), A6r with §4.2's rows, 49 ids; A3b, 50 ids |
| `run_step`'s walk | M3-A | `counted` both ways (§27.2) |
| `scheduler::plan` properties | M3-B | Deterministic (the same input, the same plan, 1,000 seeded snapshots); work-conserving (a lone flow fills every eligible slot); no starvation (with spare eligible capacity, every run places within its aging bound plus one pass); bounded offers (≤ 64 per pass, ≤ 4 preparing per worker); permits never over `max`; an Unknown attempt's slot never offered; a run on a held docket, or with a locked key, never takes a slot in the plan (M3r1-B3, S2e); a worker in row 0 is never chosen (M3r1-S3) |
| `effects::step`'s walk | M4-B | §25.4, E1 to E14 with E5c, E5i, E7d and E10p (E14: r2-N2); the restore case (M4r1-B1) |
| `results`, A19 and A19t outcomes | M4-C | §27.3's four cases |

## 28. Additions to types, wire and the owner API

### 28.1 Protocol minor 1 (M4)

`PROTOCOL_MINOR` becomes 1. Everything in minor 1 is gated by negotiated feature (`Command::feature()`, `EventBody::feature()`, r1-S3), never by minor alone, and only for a role that needs its feature (§18.3 row 6). Under **V19**, `outbox_push` queues a command only when the principal's negotiated features include it (typed refusal `OutboxError::UnsupportedFeature`), `Register` rewrites any pending row whose feature is no longer negotiated in place as `ReleaseOffer {offer, attempt}` (naming the command's real offer (`p.offer` for `Prepare`), and nil only when the command names no offer, r2-SF1; keeping `cmd_seq`, `command_id` and `state = 'pending'`, V16, marked `superseded = 'feature'` so producers can re-queue when the feature returns), and `exchange` never filters `exec_outbox`. A worker does not journal a minor-1 event for a control plane whose `Welcome.features` omit it; an event already journaled before a control-plane rollback is sent as-is (logged once per stream, never held), and a minor-0 control plane stores an undecodable body `refused` and moves the stream cursor on (r2-SF2). A deckhand or `wh` worker at minor 0 keeps working for everything M1 to M3 send.

| Feature | Adds |
| --- | --- |
| `inputs.v1` | `Prepare.inputs` land at `<workspace>/.tmp/inputs/<purpose>/<name>` (§26.3) |
| `results.v1` | `Activate.results`, `Activate.docket`, `EventBody::ResultReady`; the worker watches `policy.results` markers (§26.6, r1) |
| `checkpoints.v1` | `Prepare.checkpoint`, `Prepare.lineage_generation` (on restore), `Activate.docket`, `Prepared.tree`, `EventBody::CheckpointReady`; cutting at a builder's end (§26.5, r1) |
| `refresh.v1` | `Command::Refresh`, `EventBody::Refreshed` (§26.8) |
| `checks.v1` | `Command::RunChecks`, `EventBody::ChecksReported` (§26.7) |
| `lineages.v1` | `Command::ReleaseLineage`, `Prepare.lineage_generation`, `Activate.lineage_generation` (§26.5, M4r1-S4, r1) |
| `finish.v1` | `Command::Finish` (§26.2, M4r1-S15) |

```rust
// src/execution/wire.rs, (M4). Appended to the enums: strict, as §3.0 says.
pub enum Command {
    // … M1 and M2's …
    Refresh(Refresh),                        // run lane
    RunChecks(RunChecks),                    // run lane
    ReleaseLineage(ReleaseLineage),          // control lane (M4r1-S4)
    Finish(Finish),                          // control lane (M4r1-S15)
}

/// Release exactly that generation's worktree of the lineage; a newer generation's is never touched.
pub struct ReleaseLineage { pub lineage: String, pub generation: u32 }

/// A controller's finish: close the attempt's pane and report `Ended`; `desired` is unchanged.
pub struct Finish { pub attempt: AttemptRef, pub generation: BindingGen }

pub struct Refresh {
    pub attempt: AttemptRef,
    pub source: CodeSource,                  // LocalClone, or a Bundle of base..head
    pub head: GitOid,
    pub git_ref: String,                     // `refs/wh/round-head`: fetched into, never checked out
}

pub struct RunChecks {
    pub lineage: String,
    pub generation: u32,                     // M4r1-S4: a report names it; another generation's is late
    pub head: GitOid,                        // refused (`ChecksReported` with no reports, reason head_moved) if the lineage has no such commit
    pub checks: Vec<CheckDef>,               // run in a scratch worktree at `head` (§26.7, M4r1-S14)
}
pub struct CheckDef { pub name: String, pub run: String, pub timeout_s: u32, pub required: bool, pub digest: Digest }

pub enum EventBody {
    // … M1 and M2's …
    // attempt stream
    ResultReady { name: String, version: u32, marker: String, files: Vec<FileRef>, #[serde(default, skip_serializing_if = "Option::is_none")] bundle: Option<ReturnBundle> },
    CheckpointReady { checkpoint: Digest },
    Refreshed { head: GitOid },
    // principal stream (a lineage outlives its attempts)
    ChecksReported { lineage: String, generation: u32, head: GitOid, dirty: bool, reports: Vec<CheckReport>, #[serde(default, skip_serializing_if = "Option::is_none")] refused: Option<ReasonCode> },
}

pub struct FileRef { pub path: String, pub digest: Digest, pub bytes: u64 }
pub struct CheckReport { pub name: String, pub digest: Digest, #[serde(default)] pub exit: Option<i32>, pub ok: bool, pub ms: u64, pub output: Digest, #[serde(default)] pub patch: Option<Digest> }

// Optional fields on existing messages (a minor-0 peer ignores them; nothing sends them without the feature):
pub struct Prepare {
    /* … */
    #[serde(default, skip_serializing_if = "Option::is_none")] pub checkpoint: Option<Digest>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub lineage_generation: Option<u32>, // r1
}
pub struct Activate {
    /* … */
    #[serde(default, skip_serializing_if = "Vec::is_empty")] pub results: Vec<ResultSpec>,          // r1 (`results.v1`)
    #[serde(default, skip_serializing_if = "Option::is_none")] pub docket: Option<String>,          // r1 (`results.v1` / `checkpoints.v1`)
    #[serde(default, skip_serializing_if = "Option::is_none")] pub lineage_generation: Option<u32>, // r1 (`lineages.v1`)
}
// EventBody::Prepared gains `#[serde(default, skip_serializing_if = "Option::is_none")] tree: Option<Digest>` so minor-0 bytes stay the same (r1).
```

`ResultReady`, `CheckpointReady` and `Refreshed` aren't transitions: §4.2's "events that aren't transitions" table gains them, handled by `control::results::admit`, `control::checkpoints::take` and Review's refresh handler; `ChecksReported` by `control::checks::take`. Each is refused for an attempt that isn't its run's current one (stored `late`), as every attempt-stream event is.

### 28.2 Additions to existing types (M3 and M4)

All are additive: an optional field with `#[serde(default)]`, readable by an older peer, which ignores it (§3.0). Each package lands the line in its §3 block in the same commit.

| Type (section) | Field | M | Meaning |
| --- | --- | --- | --- |
| `Grant` (§3.6) | `labels: BTreeSet<String>` | M3 | §19.3 |
| `WorkspaceCaps` (§3.6) | `repos: BTreeSet<String>` | M3 | §18.11 |
| `ExchangeResponse` (§3.13) | `grant: Option<Grant>` | M3 | §19.2 |
| `Enroll` (M2-A's `control::enroll`) | `prior: Option<Prior>` | M3 | §19.4; M3-E's, not M3-A's (M3r1-B4) |
| `RunState` (§3.3) | `project: Option<String>`, `priority: Option<Priority>` | M3 | §18.12's columns, for clients |
| `QueueReason` (§3.3) | `stage: Option<Stage>` | M3 | §18.10 |
| `Settle` (§3.13) | `workspace: Option<WorkspaceDisposition>` | M3 | §18.11 (M3r1-S15); none: `released` |
| `CodeSource::Bundle` (§3.8) | `base: Option<GitOid>` | M4 | §26.4: the prerequisite of a thin bundle; none: a full one (M4r1-S3) |
| `RunState` (§3.3) | `results: Vec<ResultView>` (`{attempt: AttemptRef, name, version, marker, files, at}`, r1) | M4 | §26.6 |
| `RunState` (§3.3) | `finish_requested_at: Option<String>` | M4 | §26.2 |
| `Prepare` (§3.13) | `checkpoint: Option<Digest>`, `lineage_generation: Option<u32>` (r1) | M4 | §26.5 |
| `Activate` (§3.13) | `results: Vec<ResultSpec>`, `docket: Option<String>`, `lineage_generation: Option<u32>` (r1) | M4 | §26.5, §26.6, §28.1 |
| `EventBody::Prepared` | `tree: Option<Digest>` | M4 | §26.5 |
| `WireEvent`'s `Stream` | none: `ChecksReported` uses `Stream::Principal` | M4 | §28.1 |

### 28.3 `ReasonCode` additions

Appended to §3.5's enum before `#[serde(other)] Other`, so an older reader shows them as `other`:

```rust
    // M3: eligibility and placement (§18.3, §18.10)
    WorkerDraining, WorkerQuarantined, WorkerUnreachable, NotInPool, GrantRole, GrantProject,
    MissingFeature, OsMismatch, RuntimeUnavailable, NoSource, InteractiveReserve, PreparingFull,
    PermitExhausted, FairShare, ProjectCap, Withdrawn, DeclinedHere,
    // M3: why a candidate won (§18.4's placement note)
    RepoCached, Origin, MostFree, HoldsLineage,
    // M3: the event store (§21.6); `BelowFloor`, not "stale epoch" (M3r1 notes). No `IdentityRotated`:
    // nothing used it (r2 notes).
    BelowFloor,
    // M4: results, workspaces and effects (§25, §26)
    ResultMissing, ResultConflict, CheckpointIncomplete, CheckpointMismatch, LineageBusy, BundleFailed,
    InvalidInput, HeadMoved, DraftChanged, NewerVersion, StoodDown, BranchMoved, PrClosed, BundleBad,
    ParentFailed, ProviderRefused, LookupNeeded, PublisherRestarted, Restored, Resolved, Finished,
    Retried,                                 // E14 (r2-N2)
```

`workspace_locked` (§18.3 row 11) and `docket_closed` (E4) are M1's already. `Finished` is a remote `Finish`'s receipt reason (§26.2).

No `ErrorCode` is added: placement and effects answer with M1's codes (`invalid_spec`, `invalid_state`, `stale_revision`, `not_found`, `label_taken`, `admission_pressure`, `cursor_expired`).

### 28.4 Owner API additions

Every route is on the existing listeners with their checks (§9.1); reads go through `Store::readers()`; commands take `command_id` and `expected_revision` and replay through `exec_owner_commands` (subject `pool:<name>`, `provider:<id>`, `effect:<id>`, `lineage:<name>`). Each new route lives in its package's module (`control::placement`, `control::changes`, `control::pools`, `control::effects`, `control::lineages`) as `routes()`, and the API package merges it (§15.3, §15.4). Every command route on a subject that doesn't exist answers 404 `not_found` (M4r1 notes).

| Method and path | M | Body | Success | Errors |
| --- | --- | --- | --- | --- |
| `GET /api/v1/runs/{run}/placement` | M3 | | **200** `Explanation` (§18.10) | 404 |
| `POST /api/v1/placement/preview` | M3 | `{spec: RawRunSpec}` | **200** `Explanation` for a run not made | 400, 422 as `POST /api/v1/runs`; 409 `runtime_enrolled` for a basic host whose Rex is an enrolled worker's (S10) |
| `GET /api/v1/placement/targets?docket=` | M3 | | **200** `PlacementTargets` (§18.10, M3r1-S16) | |
| `GET /api/v1/snapshot` | M3 | | **200** `SnapshotPage` (§21.3) | 400; 410 `cursor_expired` |
| `GET /api/v1/changes` | M3 | | **200** `ChangesPage` (§21.4) | 400; 410 `cursor_expired` |
| `GET /api/v1/pools`, `PUT`, `DELETE /api/v1/pools/{name}` | M3 | §19.6 | §19.6 | §19.6 |
| `GET /api/v1/providers`, `GET /api/v1/providers/{p}`, `POST …/commands` | **M5** (M3r1-S19) | §19.6 | `ProviderView` (§23.2) | as workers |
| `POST /api/v1/workers/{w}/commands` `grant` | M3 | §19.2 | `WorkerView` | §19.6 |
| `POST /api/v1/workers/invites` `rotate` | M3 | §19.4 | §19.4 | §19.4 |
| `GET /api/v1/effects?docket=&state=&limit=&after=` | M4 | | **200** `{effects: [EffectView], next}` | |
| `GET /api/v1/effects/{effect}` | M4 | | **200** `EffectView`, plus `lookups: [{at, found, detail}]` (the last 10) | 404 |
| `POST /api/v1/effects/{effect}/commands` | M4 | `{command_id, action: "authorize" \| "deny" \| "resolve" \| "lookup" \| "retry", expected_revision, as?: "confirmed" \| "failed", receipt?: ProviderReceipt, reason?}`. From a managed pane (a `block`, or a run token), every action is refused, as `wh review post` is today (M4r1 notes). | **200** `EffectView` | 404; 409 `stale_revision`, `invalid_state` (an action its state doesn't take; `retry` while an older version is Sending or Unknown); 422 `resolve` without `as` and `reason` |
| `GET /api/v1/lineages/{lineage}` | M4 | | **200** `LineageView` (`src/execution/views.rs`) `{lineage, repo, docket, worker?, label?, generation, state, reason?, last_writer?: AttemptRef, checkpoint?: {digest, tip, tree, excluded, creator, at}, revision}` | 404 |
| `POST /api/v1/lineages/{lineage}/commands` | M4 | `{command_id, action: "preview_move" \| "move" \| "restore_from_branch", to?: worker (reserved: refused `invalid_spec` in M4, V23), expected_checkpoint?, accept_loss?: {checkpoint?, lost_attempt}, branch?, expected_revision, reason}` (§26.5) | **200** `LineageView`; `preview_move` **200** `{checkpoint, tip, excluded, lost_attempt?, expected_checkpoint}` and writes nothing | 404; 409 `stale_revision` (the checkpoint moved since the preview), `invalid_state` with `lineage_busy` or `checkpoint_incomplete` |

CLI for M4: `wh effect ls [--docket D] [--state unknown]`, `wh effect show E`, `wh effect authorize|deny|retry E`, `wh effect resolve E --as confirmed|failed --reason TEXT [--pr N]`, `wh effect lookup E`; `wh lineage show L`, `wh lineage move L [--to W] --reason TEXT` (which previews first and asks), `wh lineage restore L --from-branch [B] --reason TEXT`. `wh store restore <backup>` (M3, §21.5).

### 28.5 Settings (M4)

| Key | Default | Meaning |
| --- | --- | --- |
| `execution.publisher` | `on` | `on` or `hold` (§25.6) |
| `execution.blob_grace` | `10m` | §26.5's grace window |
| `execution.lineage_auto_move` | `30m` | §26.5: how long a home is unreachable before an automatic move (M4r1-S5) |
| Review and Build's `placement`, `requires` per repo | `auto`, none | §26.2 |

## 29. Fixtures and tests for M3 and M4

### 29.1 The fixture set

`tests/fixtures/execution/v1/m3/` and `…/m4/`, landed with this document and read by nothing yet: `every_fixture_file_is_decoded_here` (`src/execution/fixtures.rs:234`) walks `""`, `api` and `wire` only, so they don't fail it. **M3-A adds `"m3"` to that walk** and decodes each file into its types; **M4-A adds `"m4"`**. Keys come from the same fixed seeds as §14.1 (the laptop's worker: bytes 32 to 63; the Studio's control key: 32 bytes of 7), plus the laptop's rotated key: bytes 96 to 127. Every digest, tie hash and signature in them was computed, not typed, and a change to one needs a revision here first.

| File | What it pins | Proves |
| --- | --- | --- |
| `m3/placement.json` | One pass over a snapshot of three workers (one unreachable), two accounts, a held docket and five queued runs: each candidate's rows (row 0 included), ranks and tie hashes, the plan's offers in order, each wait's live code and text (the label is the candidate that set the code; `fair_share` for a run that lost its slot this pass), the fairness state after, one run's `Explanation`, and a preview's | T22, T06 (pre), §18 |
| `m3/fairness.json` | Four passes: a noisy project's 12 normal runs, then a late interactive run of another project, on two workers of 2 slots; which run each pass places, aging, the interactive reserve | T22 |
| `m3/targets.json` | `PlacementTargets` for a docket: auto, three workers, a host pool, the default (M3r1-S16) | T09, T16 |
| `m3/withdraw.json` | A3w: an `auto` run offered to a laptop that goes quiet; withdrawn at 150 s after its last exchange, at the start of a pass, and re-offered to the Studio in that same pass; its pending Offer voided; the laptop's `Reserved` stored `late` and its Register verdict `void`; the requeue uncounted with its `queue_seq` kept. A pinned run that keeps its offer, and a canceled one in Stopping that's withdrawn `canceled`. | T22, I11 |
| `m3/feed.json` | A two-page snapshot and its cursor; a `changes` page where an attempt's observation changed with no run revision (ordered by `seq`), a collapsed subject, a removal; an empty long poll; 410 for a cursor below the floor, above `MAX(seq)`, and of another epoch | T08, T16 |
| `m3/compaction.json` | `exec_events` rows before and after both steps, the stream's floor, a same-digest resend of a tombstone, and a below-floor resend | T08 |
| `m3/admission.json` | 429 for a submit over the token bucket, over the queue cap, over a project's cap (after normalization), and a register over 8 at once, with their `retry_after_ms` and `retry-after`; a replay that isn't limited | T08 |
| `m3/rotate.json` | A rotation invite, `wh worker rotate`'s `Enroll` with its `prior` lines and signature by the old key, the control plane's rows before and after (`exec_worker_keys`, the moved command, every live attempt moved, r2-N1), the attempts keeping their phases, an old-key receipt and a new-key receipt admitted, a replayed rotation answered with the same `Enrolled`, the boot resend's answers (r2-call5) and the embedded worker's rekey | T07 |
| `m4/effects.json` | T15's failure after push and before the PR's answer, step by step through the ledger, with the PR's reviewers as their own effect; a review whose answer was lost (E8, E9); a reply whose lookup fails (stays Unknown), then two absent reads 60 s apart (E10); a restore (E13) that leaves a Proposed row alone; a retry at `MAX_SENDS` (E14, r2-N2); a reviewers request naming its PR by `ParentRef` (r2-N2b); a hook re-driven at boot; op keys with `v<n>` and their markers | T15, T14, T20 (provider half) |
| `m4/checkpoint.json` | A builder's checkpoint with a changed file, a mode change, a deletion, an untracked file and exclusions, packed in one ustar tar whose bytes are given (r2-N7); its tree digest worked out line by line; verification's recomputation; a restore that matches, and one that doesn't (`checkpoint_mismatch`) and parks the lineage (r2-N4) | T13 |
| `m4/results.json` | Two reviewers' `ResultReady` and their `exec_results` rows, a second version after a delta, the checker's `Prepare.inputs`, a `finish` ending `completed`, and `result_missing` | T14 |
| `m4/review-runs.json` | Both reviewers' and the checker's `RunRequest`s with their normalized specs, canonical bytes and digests, policy inputs (and where they land), results, features and workspace keys, regenerated (r2-N7) | T14 |
| `m4/checks.json` | `RunChecks` with its generation, `ChecksReported`, the `check-report` entries, the control plane's repeated `check` entries, and what `passed_at` reads | T10, T15 |

### 29.2 M3: tests by package

| Package | Tests | T-IDs |
| --- | --- | --- |
| M3-A types, storage, views | Decode `m3/`; `transition`'s generated walk with A3w (Stopping included) and A6r (49 ids); `run_step` with `counted` both ways; `migrate_m3` on the three §5.7 stores and on an M2 store, twice, converging; the triggers: a run row per attempt, binding and allocation change with `exec_runs.revision` untouched, a worker row per column change and none for `last_seen_at`, no `docket:` row per entry inside `insert_ordered_batch`; the store-instance check rotates the epoch on a copied store; `every_table_is_classed`; V8's widened CHECK after the rebuild (a superseded attempt held, any other outcome refused) on a fresh store and a migrated one (r2-call1); worker rows from an attempt's and an allocation's change, pool rows from a member's state and grant (r2-N3) | T22, T08 (pre) |
| M3-B scheduler, dispatch, run edges | `m3/placement.json`, `fairness.json`, `withdraw.json` replayed byte for byte through `plan` and `commit_plan`; §27.5's properties; the recheck: a placement whose run, worker or pool revision, slot, permit or account settings changed between plan and commit writes nothing and is planned again; a wait whose run moved is skipped; the fast path places a lone run in the submit's commit; a retry is placed by the pass; an old-key receipt after a rotation is admitted; the import whitelist for `src/scheduler/`; row 0 skipped for a pin and for a sole candidate (r2-N6); a pen hold written as a wait while every other failed recheck writes nothing (r2-N8); a supersede of an Unknown attempt held, then released by stop proof (r2-call1) | T06, T22, P02 (sim) |
| M3-I isolated workspaces | Prepare from a local clone; two fetches on one clone serialized; a worktree removed on every kind of end (receipt, `Settle`, void, decline, A6, A6r); the sweeper | T09 |
| M3-C rex-rs adapter | Every operation on `rex::testing::MockServer`; §22.5: no resend on a timeout, a resend only after `session.view` shows nothing, none across a restart; `EventsLost` makes coverage partial and resyncs; the two followers give one mirror on one scripted world; `auto` picks Cli under `WH_REX`; a switch re-registers | T02, T03, T21 |
| M3-D feed and compaction | `m3/feed.json` and `compaction.json`; no hole: a change committed between a snapshot's cursor and its last page is in the first `changes` page; an observation flip reaches a client with no run revision; the long poll arms before it reads; 410 on floor, above `MAX(seq)`, and epoch; a filtered poll's `next`; a below-floor resend is acked and admits nothing | T08, T16 |
| M3-E pools, grants, rotation, links | Pools and their allowances in §18.3's rows; a grant change reaches the worker in `ExchangeResponse.grant`, applied before an Offer in the same reply; a grant decline is uncounted; `m3/rotate.json`; a rotation with a bad `prior`, a second live rotation invite, an expired one that doesn't block, a replayed rotation, a crash with `worker.seed.next` answered by each of the boot resend's four outcomes (r2-call5), a rotation of a revoked worker, a quarantined worker staying quarantined; a revoke releasing held allocations; a Running attempt with nothing unacked moved by a rotation and its new-key receipt admitted, and the embedded rekey raising the enrollment (r2-N1) | T07, T09 (pool refusals) |
| M3-F API, CLI and operations | Every §28.4 M3 route; `m3/admission.json`, the legacy route's 429 included; CLI exit codes and `--json` for each command in §23.1; every `wh doctor` fleet check (§23.3) in a scratch world; a mark-lost on a revoked worker releasing | T08, T16 |
| M3-G web and phone | The picker, preview, explanation and workers views against the fixtures; `RunBook` on the feed, including 410 and a repeated change; narrow layouts | T16, T09 |
| M3-H Mac app | Swift models decoding `api/`, `wire/` and `m3/`; runs, run detail, workers and attention from the feed | T16 |
| M3-Q qualification | §29.3, on `FakeClock` | T06, T07, T08, T22, P02, P03, P01 |

### 29.3 M3: qualification on stand-ins

Each result is recorded "passed with stand-ins" and labeled **simulated** (WH-FLEET §15). Nothing here claims 50 physical hosts.

- **The simulator** (`src/control/sim.rs`, `cfg(test)` and `feature = "faults"`): one control plane on a scratch store with a `FakeClock` (§18.14), and N simulated workers as in-process `ControlLink::Remote` peers on an in-memory transport (M2-A's two-hub harness without HTTP), each with its own journal, the same `FakeClock`, and a scripted world (reserve at once; prepare in a seeded 50–500 ms; create, register and start in a seeded 100–800 ms). Seeds are recorded with each result.
- **T06:** two runs for one last slot, one last permit, one lineage key: one wins, the other waits with the right code. Repeated with the commit killed at `dispatch.planned` (nothing reserved; re-planned after the restart) and at `dispatch.committed` (the offer resent from the outbox), and with an offer that expires at the worker (A3, requeued).
- **T07 (M3 part):** a rotation during live work keeps every attempt's phase and continues its streams; a drained worker gets no offers and its unbound ones are withdrawn; a revoked one's are A3 and A22, as M2.
- **T08 (M3 part):** a client whose cursor falls below the floor resnapshots and misses nothing; 1,000 queued runs answer 429 with a wait; compaction during traffic loses no admitted event.
- **T22:** a project with 200 queued normal runs and a late interactive run of another project on 5 workers × 4 slots with an account of 12: the interactive run places in the next pass; with spare eligible capacity no run waits past its aging bound plus one pass; quota saturation queues work with free slots; a pin to an unreachable worker never blocks its flow; draining workers get nothing; 50 cold reconnects at once get 429 with waits and all link within 30 s; no Unknown attempt's slot is ever offered.
- **P02:** 5, 10 and 50 workers, 4 slots each, 100 ready roles across 10 projects, 3 client tasks submitting through the HTTP API on loopback, sufficient permits. Report p95 durable acceptance (target < 250 ms) and p95 eligible dispatch to reservation (target < 1 s), and separately queue wait, preparation, spawn and first output (all simulated).
- **P03:** 50 workers registering at once, then 10 made unreachable. Report p95 healthy inventory within 5 s of a register slot opening, and that runs for the 40 healthy workers place within 1 s while the 10 are gone (no 30 s stall). Repeated with slow inventory and clock offsets of ±4 min (inside the window) and ±6 min (refused with skew, then fixed).
- **P01, again:** M1's P01 on the Api backend: 50 starts on real Rex on a scratch server (as `scripts/p01-real-rex.sh`), against the M2 head on the Cli backend. Within 10%, or an approved exception with its diagnosis.
- **A new e2e suite, `placement`**, in `scripts/e2e.sh` with its own ports: two scratch hubs on stand-ins, three workers (one embedded), pools, a pin, `auto`, an impossible requirement (J1 step 5's four cases), `wh run why` and the feed from the CLI.

### 29.4 M4: tests by package

| Package | Tests | T-IDs |
| --- | --- | --- |
| M4-A types and storage | Decode `m4/`; the effect walk (§27.4); `migrate_m4` on M3 stores; a run row from a result (r2-N3, moved from M3-A: `exec_results` is M4's, M3-A r1); protocol minor 1's negotiation: a minor-0 worker is never sent a minor-1 command, and is ineligible for roles that need one (`missing_feature`) | T13, T15 (pre) |
| M4-B publisher | `m4/effects.json` replayed through the publisher against `scripts/fake-gh` and a bare repo (`WH_GIT_BASE`); E1 to E14 each by a test; a failed lookup is never absence; absence needs the 2 min and two-read rules; a 422 "already exists" is Found; deferrals don't count; an older generation's answer is dropped; one in flight per repo; the kill switch; hooks re-driven at boot; the grep rule (§25.2, `#[ignore]` until M4-Q); kill points `publisher.sending`, `publisher.sent` and `publisher.confirmed`; E14 and its `v<n+1>` in one transaction (r2-N2); a `ParentRef` resolved at send, and refused outside `ReviewersRequest` under a `pr_create` (r2-N2b) | T15, T14, T20 (provider half) |
| M4-C workspaces, results and checkpoints | `blind`, `isolated` from a bundle, `writable` lineage on stand-in workers with real git; `m4/checkpoint.json`'s tree digest; a restore to an empty worker; each blocked handoff (incomplete bundle, missing file, unsupported mode, old writer active, a mismatch); the grace window; `m4/results.json`; kill points `checkpoint.cut`, `results.admit`, `lineage.move`; `worker::checkpoint::pack` reproduces `m4/checkpoint.json`'s tar byte for byte (r2-N7); a parked lineage failing row 11, its old home's return after a failed restore reviving nothing, `lineage_seq` deciding the pointer (r2-N4) | T13 |
| M4-D Review | `scripts/review-e2e.sh` with dispatched runs on two scratch workers; `m4/review-runs.json`; blind contexts (a reviewer's token can't list another's draft); changed head with `Refresh` and a delta; checker-only refresh; partial drafts; `ask`, `auto`, `rule`; a missing marker lookup; a lost reply | T14 |
| M4-E Build | `scripts/build-e2e.sh` through plan, build, check, pre-review, approval, push, PR reuse, address and merge, with the lineage moved once between workers; a failure after push before the PR's answer; a rebase round's lease | T15, T13, T12 |
| M4-F checks | `m4/checks.json`; a report never opens a gate; the repeat's result does; the embedded lineage's checks are witnessed directly; `wh check` from a pane stays reported | T10, T15 |
| M4-G API, CLI | §28.4's M4 routes; `wh effect`, `wh lineage`; the effect attention items (§25.6), which are M4-G's only (M4r1-S12); an `authorize` from a pane refused | T16 |
| M4-H clients | Effects (Unknown, Failed, retry, resolve) and lineages (move with its preview, restore from a branch) in the web, phone and Mac (M3's placement in the Mac app, which trailed) | T16 |
| M4-Q qualification | T13, T14, T15 and T20's provider half end to end on stand-ins, each recorded "passed with stand-ins" | T13, T14, T15, T20 |

**M4's kill points** (`cfg(any(test, feature = "faults"))`, `WH_FAULT=<name>`), with the state after a restart:

| Kill after | Recovered state |
| --- | --- |
| `publisher.sending` (E5 committed, request not sent) | Sending → Unknown (E8, `publisher_restarted`); the lookup proves it absent; sent once (E10, E5) |
| `publisher.sent` (GitHub answered, E6 not committed) | Sending → Unknown; the lookup finds it (E9); never sent twice |
| `publisher.confirmed` (E6 committed, the hook not run) | Confirmed with no `handled_at`; the hook runs at boot, once in effect: `pr_number` set, one `opened` event (M4r1-S1) |
| `checkpoint.cut` (bundle made, `CheckpointReady` not journaled) | The worker cuts it again from the same worktree at recovery; the same digest, or a new one; the old attempt's end names whichever was sent |
| `results.admit` (before its commit) | The event is resent; admitted once (`(run, n, name, version)`) |
| `lineage.move` (the move committed, `Prepare` not sent) | `moving`; the dispatcher places the next builder run and issues the restore |

## 30. M5: an outline of its design

M5 delivers P04 and P05 on stand-ins and **a written design** for headless enrollment and ephemeral workers, checked against the M1 to M3 contracts (S-30 M5). This is that design's outline: the questions it answers and where each already has a contract. Building a Kubernetes worker needs a new decision (S-30), and nothing here plans one.

### 30.1 What the design covers

| Part | The design says | Starts from |
| --- | --- | --- |
| Providers | A provider enrolls once with a person present (`wh workers invite yard --provider`), registers `PoolOffer`s, and serves `ReserveCapacity`, `Wake`, `ReleaseSandbox`; its grant names its pools. How a provider reports capacity it can't promise (Kueue, warm pools) as `CapacityQueued`. | §10.3, §10.9, §19.1, §18.3 (elastic rows) |
| Headless enrollment | No person per pod. Two forms to choose between: (a) the provider mints a `whsbx1` credential per sandbox (§10.2, designed), (b) workload identity: a Kubernetes service account token, exchanged at the provider for a `whsbx1`. The design picks one and says how a credential is revoked within 15 minutes. | §10.2, §10.3 (S5) |
| Ephemeral workers | A sandbox's worker ID is derived (provider, sandbox), so a replaced pod is the same worker; every start is a new boot; its journal lives on the sandbox's volume. A deleted volume is a lost worker: its attempts reconcile to Lost or NotStarted by proof, never by time. Suspended is a state, and A3w never withdraws a Suspended attempt (it isn't Offered, Reserved or Preparing). | §3.4, §10.3, §12, §27.1 |
| deckhand as the in-pod worker | What deckhand implements for minor 0 (agents: register, exchange, journal, `DeliveryGate` activation, rex-rs inventory, bundles in) and for minor 1 (Review and Build: inputs, result markers, checkpoints, `RunChecks`, `Refresh`). Its existing routes map onto commands: `POST /v1/tasks` is `Prepare` plus `Bind` plus `Activate`; `PUT /v1/repos/{name}` is a `Bundle` source; `GET /v1/repos/{name}/bundle` is a `ReturnBundle`; `/v1/prompt` is `Deliver`. | §3.9, §8.3's `DeliveryGate`, §28.1, `yard/poc/deckhand/src/main.rs` |
| Sandboxes and the scheduler | A `pool` placement naming `yard:<template>`, docket affinity as `affinity_key`, account permits charged per sandbox, the provider's queue shown as stage `provider`. | §18.3–§18.10 |
| Code and credentials | Bundles in, `ReturnBundle`s and checkpoints out, the publisher alone pushing (§25, §26). A sandbox's checks stay reported unless the control plane repeats them. | §25, §26.5, §26.7 |
| The Linux worker binary | Whether a pod ever runs `wh worker serve` instead of deckhand. If it does: Linux CI for `wh`, no LaunchAgents (`src/service.rs`), `power.rs`'s macOS parts gated. | §12 item 1 |

### 30.2 The check against M1 to M3

The design walks §12's table again with what M3 and M4 added, and states each verdict. Known so far:

| Contract | A pod's view | Verdict to confirm |
| --- | --- | --- |
| Scheduler (§18) | elastic rows, `bundles` only, no local clone or folder, `auto` never places onto a pool | OK |
| A3w (§18.8) | a provider that goes quiet with an unbound offer is withdrawn, and `ReleaseOffer` waits for it | OK |
| Change feed (§21) | owner-only; a sandbox never reads it | OK |
| rex-rs (§22) | deckhand already uses rex-rs 0.1.1; `idempotency_key` with the journal on the volume | OK |
| Admission (§20) | a provider's registers count toward 8 at once; its sandboxes' registers too | To size: hundreds of sandboxes waking at once may need a provider-merged stream (Yard step 4, §13) |
| Effects (§25) | no credentials in a pod: everything publishes from the control plane | OK |
| Checkpoints (§26.5) | a sandbox's lineage lives on its volume; suspending keeps it; deleting it moves the lineage by its last verified checkpoint | OK |
| Results and checks (§26.6, §26.7) | deckhand watches markers and runs checks behind its own sandbox | OK; reported forever unless repeated |
| The repeat runner (§26.7) | M4 repeats checks on the control plane in today's walled runner, which keeps `HOME` and doesn't block the keychain where `gh` keeps the publisher's token: fine for the owner's own Macs, not for builder code from a sandbox | **Open (M4r1-S14):** sandboxed work needs a repeat runner with no credentials (a scratch user, or a sandbox of its own); M5's design decides which |
| Rotation (§19.4) | a sandbox never rotates: its credential is minted fresh, and a new receipt key comes with a recreated sandbox | OK |
| Fairness (§18.6) | a pool's sandboxes are one candidate; `max_preparing` bounds a fan-out into a pool | OK |

### 30.3 P04 and P05 on stand-ins

| | P04 | P05 |
| --- | --- | --- |
| Workload | 300 visible agents (observed or waiting), 60 simultaneous asks per kind, 500 status changes per second in bursts | 24 hours of mixed work, then a 24-hour backlog with the control plane down, a restart, disk pressure, delayed receipts, grant changes |
| Stand-ins | the M3 simulator (§29.3) with 50 simulated workers × 6 agents; `scripts/fake-rex` worlds for 20 real panes; `scripts/fake-phone.py` as 3 clients on the feed | the same, plus a fake provider (`scripts/fake-yard`, new: speaks provider `register` and `exchange`, makes simulated sandboxes that suspend on idle and wake on `Wake`) |
| Measures | p95 event-to-visible (a worker's event to the client's feed): target < 1 s, p99 < 3 s; every ask reachable past the first page; no repeated actuation | no lost committed event under recoverable faults; no false completion; no duplicate effect (the publisher against fake-gh with its list lag, its answers dropped after a write, its 5xx and 429, below); no stale approval; storage, memory, file descriptors and feed lag bounded after the backlog drains |
| Faults | seeded: worker restarts, dropped and duplicated exchanges, a 410 per client per hour | the above, plus `ENOSPC` in a worker's journal (§5.3: it declines with `disk_low`), clock offsets, a restore of the control plane's store mid-run (E13), and fake-gh's faults (M4r1 notes): `list-lag-s` up to 90 s, `drop-after-write` on 1 write in 20, `list-5xx` and `rate-limit` bursts |
| Labeled | simulated (stand-ins) | simulated (stand-ins) |

### 30.4 What a Kubernetes worker build would need decided

Not planned here. The decision M5 hands Jordan names: deckhand only, or `wh` on Linux as well; who owns the Yard provider (the Yard controller speaking `register` and `exchange`); the gateway (the tailnet, or Yard's gateway as the one tailnet node); whether sandboxes may run writable Build lineages or only blind reviewers first; and the cost guard (a provider pool's `max`, its own queue, and account permits).

### 30.5 M5's packages (lead, 2026-12-16)

M5 builds the provider path on stand-ins, runs P04 and P05, and writes the design §30.1 to §30.4 outline. The sandbox's own side (deckhand, the Kubernetes Secret, Yard's controller) stays contract only.

| Package | Scope | Depends on | Tests |
| --- | --- | --- | --- |
| **M5-A · The provider path** (W08's provider rest, M3r1-S19) | A provider principal: `wh workers invite NAME --provider`, enroll with `kind: "provider"`, `exec_providers` rows and their `revision`; provider `register` with `PoolOffer`s (kept in `exec_providers.pools`) and `exchange` signed with `x-wh-provider` (§10.2); `ReserveCapacity` at A1 for a `pool` placement, `CapacityQueued` (TTL renew, observation `unknown {provider_queued}`, stage `provider`), `CapacityReserved` at A2 with the derived sandbox worker ID (§10.3) and the `exec_workers` upsert (`kind: sandbox`); a sandbox worker's `register` and `exchange` with a `whsbx1` bearer (§10.2's checks, V15 for its run tokens); `SandboxSuspended` (A16), `Wake`, `ReleaseSandbox {keep_volume}`, and a provider's `ReleaseOffer`; the provider routes and commands (§19.6, §28.4's M5 rows), `ProviderView`, the feed's `provider:<id>` subject and provider pools in the feed (§21); `wh providers ls\|show\|drain\|undrain\|revoke\|grant`; a simulated provider in `control::sim` and `scripts/fake-yard` (a stand-in Yard over HTTP whose sandboxes are simulated inside it, suspend on idle and wake on `Wake`); a new e2e suite `providers` | M4 merged | M5-P, M5-D | §10.9's table end to end on stand-ins; a sandbox replaced under one derived ID is the same worker; a deleted volume reconciles by proof, never by time; A3w withdraws a quiet provider's unbound offer and never a Suspended attempt; a revoked provider's credentials stop within 15 minutes; `eligible_pool` against a live provider |
| **M5-P · P04 and P05** (§30.3) | P04 against a scratch hub over HTTP (the simulator's 50 workers × 6 agents, fake-rex worlds for 20 real panes, 3 feed clients), measuring event-to-visible at the client; P05 in the simulator on the `FakeClock` (24 simulated hours of mixed work, a 24-hour backlog with the control plane down, a restart, `ENOSPC`, clock offsets, an E13 restore, grant changes, fake-gh's faults), then its provider part after M5-A merges | M4 merged; M5-A for P05's provider part | M5-A, M5-D | P04 and P05's measures, labeled simulated |
| **M5-D · The design** (§30.1, §30.2, §30.4) | `docs/fleet-m5-design.md`: each §30.1 part decided or offered as options, §30.2's walk repeated against the code with each verdict cited, and §30.4's decision list for Jordan with a recommendation on each | M4 merged | M5-A, M5-P | Reviewed by the lead; Jordan decides §30.4 |

**V24 (lead, 2026-12-16).** A sandbox in the stand-ins is simulated inside the provider (`control::sim`'s provider, `scripts/fake-yard`), but authenticates as its own sandbox worker with a `whsbx1` the provider minted, so the control plane's sandbox checks run for real. Nothing builds deckhand or a Linux `wh`. P05's 48 hours are simulated hours on the `FakeClock`; P04's latencies are wall-clock.

## 31. M3 and M4: decisions

Decided in round 1 (X1 to X26), each marked **[decided here]** in its section; in round 2 (X27 to X63) by the lead's decisions on the two design reviews, each marked with its review ID; and in round 3 (X64 to X74) by the lead's decisions on the verifier's review, each marked `r2-<ID>`:

| # | Decision | Why |
| --- | --- | --- |
| X1 | The scheduler plans off the lock from a reader snapshot and commits under it with rechecks, in one commit per pass with a savepoint per placement (§18.1). | S6: today's pass reads one snapshot per run under the lock, 5,000 queries at P02's size. The recheck keeps the plan safe. |
| X2 | A lone submit is placed in its own commit; otherwise the pass places it (§18.1). | P01 for a fleet of one, without letting submit order skip fairness. |
| X3 | Fairness: priority classes with aging (10 and 30 min), flows of (project, role kind) served least-recently-first with skip-ahead, an interactive reserve of 1 slot per worker, ≤ 64 offers per pass, ≤ 4 preparing per worker; no project cap unless set (§18.6). | T22's "no starvation under eligible spare capacity" (aging bounds the reserve's wait), and work-conserving by default. |
| X4 | A run's project is `repo:<owner/name>`, or a folder's configured repo, else `folder:<path>`, decided at accept (§18.2). | Fairness needs a stable, cheap key; Build and Review already map folders to repos (`checks::target`). |
| X5 | Rank: affinity, then the submitting worker, then load, then a SHA-256 tie by run and worker (§18.4). | The brief's order (pins and pools filter first), M2's origin rule kept below the cache, deterministic rotation. |
| X6 | `auto` never places onto a provider pool (§18.4). | Sandboxes cost money: only an explicit `pool` spends it. |
| X7 | A folder run with `auto` normalizes to a pin to the submitting worker; with a pool it's refused (§18.5). | A folder is on one Mac; M1's scheduler could have offered one to any owner Mac. |
| X8 | Unreachable workers get no offers, and A3w withdraws an unbound offer from one at `stale_after + withdraw_after` after its last exchange, or an unacked `Offered` attempt after `execution.offer_unacked_after` with no new request arrival since queuing, uncounted (§18.8, §27.1; revised by X37 and V18). | I11 and P03: a sleeping laptop can't hold an `auto` run or stall placement for 150 s before staleness trips. No Bind was issued, so nothing can have been created. |
| X9 | Accounts are a setting, `execution.accounts`; permits are allocations on `permit:<account>` (§18.9). | No new table or route; budgets survive a crash because allocations do. |
| X10 | `execution.slots` defaults to unlimited (§18.7). | M1's promise: a fleet of one queues nothing new. Owners turn fairness on by setting it. |
| X11 | M3 prepares isolated Git workspaces from local clones (§18.11). | Without a run more than one worker can take, M3's `auto` and fairness are exercised only in the simulator. The lead may move it to M4; nothing else changes. |
| X12 | Host pools in `exec_pools`, membership in `Grant.pools`, owner-set labels in `Grant.labels`, grants changed by a command and pushed in `ExchangeResponse.grant` (§19). | One source of truth per fact; workers can't claim labels. |
| X13 | Rotation by invite with a proof signed by the old key; attempts keep their phases (§19.4). | WH-FLEET §13: "Key rotation … requires proof of continuity". A lost key keeps M2's revoke path. |
| X14 | Admission: per-submitter token buckets, fleet and per-project queue caps, replays and commands never limited (§20). | M2-A's Open 5, with nothing that could block a cancel or a retry. |
| X15 | The change feed's rows are written by SQLite triggers; the snapshot reads current objects after fixing its starting cursor (§21; ordering by X27). | No code path can forget a change row, and no read transaction spans HTTP requests. |
| X16 | Event-store compaction: tombstones after 7 days, rows dropped and a per-stream floor after 30; a resend below the floor is acked and admits nothing (§21.6). | §10.5's "M3", keeping dedupe as long as a worker could resend. |
| X17 | rex-rs from crates.io, `=0.1.1` (tag `v0.1.1`), no default features, with `serde`, `serde_json` and `bytes` raised to what it needs (§22.1). | Builds from a clean clone; the same library as deckhand; exact because it speaks exactly one API revision. |
| X18 | `execution.rex` defaults to `auto`, which is Cli whenever `WH_REX` is set (§22.3). **Amended (M3-C r1, lead):** the default stays `cli` in this release, and moves to `auto` after the Api backend's hardware qualification. | Every e2e suite keeps its stand-in; real Rex gets rex-rs. Amended: `auto` would move every hub's follower to rex-rs on upgrade, before the Api backend has run end to end or against real agents. |
| X19 | The key is best-effort: a create is resent once, only to the same `instance_id`, only after the connection closed and `session.view` shows nothing, never on a timeout (§22.5, M3r1-S13). | Rex states no dedupe window; across a restart, and whenever in doubt, the journal decides. |
| X20 | Controllers take new work only where `execution.control` is unset, and where `controllers::on` and `may_run` allow (§25.1, M4r1-B4). Jordan confirmed it (#23). | One consumer per source; the laptop's in-flight `D-` work finishes where it is (D3). |
| X21 | Every outward write is an effect; a preflight lookup before every send, by X47's rules; leases on every push; one in flight per repo (§25). | T15 and T14 without trusting the ledger's own memory; a restore is safe (T20). |
| X22 | Every Build commit reaches GitHub as a verified bundle pushed from the control plane's clone, even from the embedded worker (§25.5, §26.5). | One path to test; Yard 7 by construction. |
| X23 | Results are files plus a marker the worker watches, admitted as `ResultReady` (§26.6). | Today's agents already write them; prompts don't change their contract. |
| X24 | Reported checks are `observed check-report` entries, not `check`; the control plane repeats them to make them witnessed (§26.7). | No fold change (`fold::VERSION` stays 6), and no report can open a gate. |
| X25 | M4's new commands and events are protocol minor 1, behind named features (§28.1). | Decision enums are strict (§3.0); a minor-0 deckhand keeps working. |
| X26 | The PUT grace window is 10 min after `ended_at`, same quota (§26.5). | M2-A's Sec-4 note: a checkpoint's blobs come after the end. |
| X27 | The feed orders a subject's changes by the change row's `seq`; triggers on `exec_attempts`, `exec_bindings` and `exec_allocations` write run rows without touching the run's revision; workers, providers and pools get column triggers (§21.1, §21.7). | M3r1-B1: an observation flip changes a run's object but not its revision; no writer has to remember a change row. |
| X28 | `exec_worker_keys` keeps every key by enrollment, and a receipt verifies against its own enrollment's key (§18.12). | M3r1-B2: an `Ended` signed by the old key and resent after a rotation would otherwise be refused, and its attempt never end. |
| X29 | Held dockets are a plan input (`Facts.held`); their runs aren't planned (§18.1). | M3r1-B3: a run whose pen is away would take a slot in every plan. |
| X30 | Every file M3 and M4 touch has one owner; view types live in `src/execution/views.rs` and their builders in `control::views` (§15.3, §15.4). | M3r1-B4, M4r1-S12: no package invents another's code. |
| X31 | A retry is placed by the pass, never inline; `Dispatch::place` goes (§18.1). | M3r1-S1: an inline place has no `Facts` and skips fairness. |
| X32 | The recheck compares worker and pool revisions, recomputes accounts from current settings, and writes nothing when it fails; locked writer keys are planned (§18.1). | M3r1-S2: a narrowed grant or a held lineage key can't slip through, and a failed recheck can't loop or starve others. |
| X33 | Row 0, `declined_here`: a worker that declined or couldn't prepare a run's attempt waits 10 min for it, or for good when it was permanent; a per-worker permanent failure requeues, uncounted, while another candidate exists (§18.3). | M3r1-S3: one bad worker can't end an `auto` run while others sit idle. |
| X34 | `RunEvent::AttemptEnded` carries `counted`; an R4 for `not_started` keeps `queue_seq` and `queued_at` (§27.2). | M3r1-S4, S5: a flapping laptop can't end a run or reset its aging. |
| X35 | Disk with no report (or 0) is unknown and passes; slots of 0 or `u32::MAX` are unlimited; `max_preparing` doesn't apply to unlimited workers (§18.3, §18.7). | M3r1-S6, notes: today's workers report `disk_free_mb: 0` and `slots: u32::MAX`. |
| X36 | Revocation is isolation proof: a revoke, or a mark-lost on a revoked worker, releases a held attempt's allocations and lock; a supersede of an Unknown attempt is held until proof, as mark-lost's is (§18.7; the mechanism revised by X65). | M3r1-S7, notes: fleet-wide permits can't be pinned by a dead laptop, and Unknown is never free. |
| X37 | A3w also ends a Stopping attempt with no Bind (`canceled`), is measured from the last exchange (or boot) as `stale_after + withdraw_after`, runs at the start of the pass, and voids the attempt's pending Offer and Prepare (§18.8, §27.1). | M3r1-S8, S9. |
| X38 | Rotation persists `worker.seed.next`, answers a replay with the same `Enrolled`, moves (not copies) the old enrollment's live commands, keeps a quarantined worker quarantined, and clears expired invites first (§19.4; every live attempt moves, X64; the boot recovery, X66). | M3r1-S10, S11. |
| X39 | A worker applies a reply's grant before its commands; a grant decline is never permanent and never counted (§19.2). | M3r1-S12. |
| X40 | A copied store rotates its feed epoch (`store_instance`), a cursor above `MAX(seq)` is 410, a filtered poll's `next` is the highest seq scanned, and the long poll arms before it reads (§21.4, §21.5). | M3r1-S14. |
| X41 | An isolated worktree is removed when its attempt ends however it ends, unless the end keeps it; a sweeper clears the rest; fetches on one clone are serialized (§18.11). | M3r1-S15. |
| X42 | `Explanation` has optional `run`, `revision` and `status` (for previews), a live `code`, a text for every stage, the label of the candidate that set the code, and `fair_share` for a slot lost this pass; `PlacementTarget` is typed (§18.10). | M3r1-S16. |
| X43 | One injectable `Clock` for every timer the scheduler, the links and the sweep read (§18.14). | M3r1-S17: the simulator runs 150 s and 40 min in CI. |
| X44 | Run limits are checked in `submit_spec`, after normalization; the register limit stays in `Links`, with a refusal-rate wait (§20.1). | M3r1-S18, B4. |
| X45 | M3's provider part is types and `eligible_pool`'s unit tests; the provider path is M5's (§18.3, §19.6). | M3r1-S19: M2-A has no provider principal. |
| X46 | E13 moves only Authorized and Sending rows; E10 needs a `basis`, and E10p returns a basis-less one to Proposed (§25.4). | M4r1-B1: a restore can never send what nobody approved. |
| X47 | Lookups are the publisher's and typed (`Found`, `Absent`, `Failed`); an absence counts only 2 min after the last send, and twice 60 s apart for reviews and comments; each kind names its endpoint (§25.5). | M4r1-B2. |
| X48 | Markers come from the op_key; `v<n+1>` is refused while an older version is Sending or Unknown (§25.3). | M4r1-B3. |
| X49 | Every op_key ends in `v<n>`; an owner's `retry` asks the controller for `v<n+1>`; §25.9 says what each kind's controller and owner do; `pr_create` is one POST with reviewers apart; a 422 "already exists" is Found (§25.3, §25.9). | M4r1-B6. |
| X50 | A lineage keeps its last writer, and a move restores only that attempt's checkpoint; otherwise it parks for the owner, who names the loss (§26.5). | M4r1-B5. |
| X51 | Hooks are durable (`handled_at`, re-driven at boot, idempotent) (§25.8). | M4r1-S1. |
| X52 | Blob routes cover checkpoints, refresh bundles and check outputs; one purpose set; a checkpoint is three blobs (bundle, tar, manifest); large blobs go in chunks (§26.5). | M4r1-S2. |
| X53 | A full bundle for a worker without the repo or a spec without a base, a thin one otherwise; `CodeSource::Bundle.base` (§26.4). | M4r1-S3. |
| X54 | Lineage worktrees by generation, `ReleaseLineage`, a state table, a preview with `expected_checkpoint`, untracked files carried, automatic moves only when every exclusion is ignored and after 30 min, `restore_from_branch`, and verification that recomputes the tree (§26.5). | M4r1-S4, S5, S6. |
| X55 | One approval authorizes a chain; `seen` is the payload digest; Review proposes at preview; `auto` is a standing order the owner wrote; Build's E2 checks (§25.8). | M4r1-S7. |
| X56 | Statuses are read with `gh api --include`; 401, rate limits and local failures defer and don't count; 503 is a deferral only (§25.5). | M4r1-S8. |
| X57 | Old send tasks are aborted and joined before the boot sweep; E6, E7, E7d and E8 commit only for the current generation (§25.6). | M4r1-S9. |
| X58 | Effect entries queue in `exec_record_outbox` while the pen is away (§25.8). | M4r1-S10. |
| X59 | Every PR and Build has an `engine`; work in flight at the upgrade stays `legacy` wherever it is, and Herdr control planes stay `legacy` (§25.1). | M4r1-S11. |
| X60 | Blind reviewers get their own `git clone --shared`; `/agent/v1` refuses messages, notes and briefs between blind runs of a round; no channel remains beyond the owner (§26.3). | M4r1-S13. |
| X61 | `RunChecks` runs in a scratch worktree at `head`; the control plane repeats in today's walled runner; a credential-free runner for sandboxes is M5's open item (§26.7, §30.2). | M4r1-S14. |
| X62 | A controller's `finish` ends a run `completed` once its required results are admitted, without changing `desired` (§26.2, §27.3). | M4r1-S15. |
| X63 | Results: admitted only for a current attempt not Ended, read stably, versions journaled; E12 keeps the owner's text, `by` and receipt; `deny` from Authorized; "oldest eligible" per repo with `repo` lower-cased; `pr_create` found by head in any state (§25, §26.6). | M4r1-S16 to S20. |
| X64 | A rotation, and the embedded worker's rekey, move every attempt not Ended to the new enrollment, not only those whose commands moved (§19.4). | r2-N1: a Running attempt with nothing unacked ends after the rotation, and its new-key receipt must verify; the embedded worker otherwise stays at enrollment 1. |
| X65 | A supersede of an Unknown attempt uses `mark_lost`'s mechanism: `exec_attempts.held = 1`, allocations left `claimed`, V8's CHECK widened to `superseded` (§18.7, §18.12). | r2-call1: one hold mechanism, released by `release_held` and `held_on_block`; no allocation-level state. |
| X66 | A pending rotation is finished at boot by resending the kept `Enroll` (`worker.enroll.next`); the worker never registers with the next key before `Enrolled` verifies (§19.4). | r2-call5: the idempotent replay answers a committed rotation; only a definite refusal deletes the next key. |
| X67 | `ParentRef`: `ReviewersRequest.pr` may be `{"from_parent": "pr_number"}` under a `pr_create` parent, resolved at send; the digest covers the reference (§25.3). | r2-N2b: one approval authorizes a chain whose PR doesn't exist yet. |
| X68 | E14: the owner's `retry` on an Unknown effect at `MAX_SENDS` with a recorded absence ends it Failed (`retried`) and proposes `v<n+1>` in the same transaction (§25.4). | r2-N2: the v+1 rule holds without an automatic 409. |
| X69 | A worker gets change rows from its attempts and allocations, a pool from its members' state and grant, a run from its results; the snapshot serves effects and lineages; capacity, link and observation ages are untracked by design (§21). | r2-N3: the last objects whose views changed without a change row. |
| X70 | Lineages: `parked` fails row 11 for every candidate; `Prepare.checkpoint` only while `moving`; after a failed restore only the owner leaves `parked`; `moving` and `parked` end with the Build; `lineage_seq` orders writers (§26.5). | r2-N4. |
| X71 | The checkpoint's tar is POSIX ustar with fixed header bytes, written by Wheelhouse, not a tar crate (§26.5). | r2-N7: `checkpoint.files` must be reproducible to be checked. |
| X72 | A failed recheck writes nothing, except the pen hold, which is a wait in its own savepoint (§18.1). | r2-N8. |
| X73 | Row 0 doesn't apply to a pinned run, or to a sole candidate (§18.3). | r2-N6 (the verifier's S3 note). |
| X74 | `exec_runs.queue_stage`; `execution.admission`'s JSON; `exec_worker_keys` is Local; `WorkerView.capacity` is an `Option`, from a `LinkSource` accessor (§18.12, §18.13, §23.2). | r2-A2 to A5. |
| V18 | A3w withdraws an `Offered` attempt early when its `exec_outbox` Offer row is still `pending` and no new Register or Exchange request has arrived from its worker since the row was queued (or boot) for `execution.offer_unacked_after` (default 10 s, monotonic hub clock); replying to an already-held exchange refreshes row 2's staleness clock only and doesn't count as an arrival. A worker that loses an offer to V18 is marked `offer_silent` in row 2 until its next request arrival (another dark worker that hasn't been offered anything yet can still receive one until its own withdrawal or staleness); pins still wait (§18.3, §18.8, §18.13, §27.1, X8). | M3-Q P03 probes: an `auto` run offered to a newly silent worker (including one that went dark mid long-poll) before the 30 s staleness sweep otherwise waited 150 s; V18 bounds each dark-worker hop to ~10 s + one pass with V16 in-place `ReleaseOffer` and `Void` safety (including across hub restarts while workers back off). |
| V19 | Commands and events are gated by negotiated feature (`Command::feature()`, `EventBody::feature()`), never by filtering in `exchange` (r1-B1, r1-S3, r2-SF1, r2-SF2): `outbox_push` queues a command only when the principal's negotiated features include it (typed refusal `OutboxError::UnsupportedFeature`); when a worker re-registers with features that no longer cover a pending row, `Register` rewrites that row in place as `ReleaseOffer {offer, attempt}` naming the command's real offer (`p.offer` for `Prepare`) and nil only when the command names no offer (so a superseded `Prepare` releases the reservation, sends `Declined`, and ends and requeues the attempt via A3), keeping `cmd_seq`, `command_id` and `state = 'pending'` (V16), and marks `superseded = 'feature'` (keeping the original command body for producers via `outbox_superseded`); `exchange` never filters; workers never journal minor-1 events for a control plane whose `Welcome.features` omit them, and send any already-journaled minor-1 event as-is (logged once per stream, never held, so a minor-0 control plane stores an undecodable body `refused` and advances the stream cursor, §28.1). | M4-A r1 probe P4 and r2 probes Q3, Q4, Q5: filtering a minor-1 command out of `exchange` left a `cmd_seq` hole that `commands_acked` could never cross, rewriting a `Prepare` with a nil offer left its reservation Held forever, and holding an already-journaled minor-1 event on the worker blocked later events on the same stream (including `Principal`). |
| V20 | The publisher never uses a checkout an agent can reach (`cfg.repos[repo].checkout`). It keeps its own bare clone per repo under `<WH_STATE>/publisher/<owner>/<name>.git`, created with `git clone --bare` from the repo's canonical HTTPS URL, fetched from origin before fetching the verified bundle, and pushed from it (§25.2, §25.5; hardened further by V21). Every publisher git call passes `SAFE_GIT`, `ssh_command()`, `-c core.askPass=`, `-c http.proxy=`, `-c http.sslCAInfo=`, `-c gc.auto=0`, `-c maintenance.auto=false`, `-c credential.helper=`, and `-c credential.helper=<the fixed absolute gh helper>`, strips inherited `GIT_*` and `*ASKPASS*` variables, and verifies `remote.origin.url` and `git ls-remote --get-url` before any network call. | M4-B r2 probes `probe2_c` and `probe2_d`: worktrees share `.git/config` with `cfg.repos[repo].checkout`, so planted `url.<x>.insteadOf` redirected the publisher's fetch and push to an attacker's remote (running its `pre-receive` hook and confirming a push that never reached the real remote), and planted `core.askPass` ran despite `GIT_TERMINAL_PROMPT=0`. |
| V21 | The publisher's threat model matches §26.7.3: it defends against what an agent can plant through a repo, a worktree, or git and `gh`'s own config (amended r5). An agent able to write `$HOME` can replace the `wh` binary or a launch agent; defending against that stays out of scope. Every publisher `git` call sets `GIT_CONFIG_GLOBAL=/dev/null` and `GIT_CONFIG_NOSYSTEM=1` (never overriding `XDG_CONFIG_HOME`, so `gh auth git-credential` works), passes `-c core.sshCommand=ssh` (never `rounds::ssh_command()`), and gives the credential helper the publisher's `gh` env and `GH_CONFIG_DIR`. Before each network call, the bare clone's `config` file is rewritten whole from a fixed template containing only `remote.origin.url` (canonical URL) and verified with `git ls-remote --get-url`. Both `git` and `gh` run by fixed absolute path resolved once at boot (`/usr/bin/git`, `/opt/homebrew/bin/git`, `/usr/local/bin/git`; `/opt/homebrew/bin/gh`, `/usr/local/bin/gh`), never through `PATH`, and the git credential helper uses that same absolute `gh`. Every `gh` the publisher runs uses `GH_CONFIG_DIR=<WH_STATE>/publisher/gh` (`0700`, lstat/uid/mode checked): its `config.yml` comes from a fixed template with no `http_unix_socket`, aliases, or host overrides, and its `hosts.yml` copies only `github.com`'s `user` and `git_protocol` from the owner's `gh` config dir at boot and after an auth-expired result (the token stays in the keychain). `gh` runs with `GH_*`, `HTTP(S)_PROXY`, `ALL_PROXY`, and `NO_PROXY` cleared except what the publisher sets, and `run_gh` runs a fail-closed `gh config get http_unix_socket` check (top-level and `-h github.com`) before every call, refusing with attention `"gh is set to route requests through a socket"` (§25.2). | M4-B r4 probes `probe4_b`, `globalcfg.sh`, `probe4_e`, `urlnamed_remote.sh`, and r5 probes `gh_xdg_credhelper.sh`, `gh_socket.sh`, `gh_socket_host.sh`, `probe5_c`: global `~/.gitconfig`, `include.path`, `[remote "<canonical URL>"]`, `PATH` hijacking, `XDG_CONFIG_HOME=/dev/null` breaking `gh auth git-credential`, and a planted `http_unix_socket` receiving tokens on lookups or host-scoped config before a pre-send check ran. |
| V22 | A hub with live v2 Review or Build rounds refuses a change to `execution.control` (409, naming the rounds: finish or cancel them first). The publisher runs only where `role::intake` holds, so a round that outlived its control plane would never publish. |
| V23 | A lineage move names no target in M4: `to` on `preview_move` and `move` is reserved and refused `invalid_spec`. The next builder run is placed by §18, never on the home it moves from (§26.5 step 4). | |
| V25 | The control plane refuses a `whsbx1` whose `exp` is more than 600 s past its own clock, and accepts it until `exp` plus §10.2's 300 s allowance, so no accepted credential works more than 15 minutes after the control plane could first see it, whatever the provider's clock; providers mint credentials with at most 10 minutes' life. Revoking a provider refuses its credentials at once, revokes its sandbox workers (whose attempts move by A22), revokes their run tokens, and queues `ReleaseSandbox` for its sandboxes (§10.2, §10.3). | M5-D r1 audit: `verify_sandbox` previously added 300 s to both sides of 900 s (20 to 25 minutes), and revoking a provider left its sandboxes' run tokens alive. |
| V26 | `SandboxClaim` (`whsbx1`) carries a required `rk` field: the lowercase hex SHA-256 fingerprint (first 16 bytes) over the UTF-8 string `ed25519:<hex>` sent in `CapacityReserved.receipt_key` (not raw key bytes). A row with no key yet accepts any well-formed `rk` until `CapacityReserved` sets one. Once the sandbox row has a key, `register`, `exchange`, `blobs`, and `tokens/claim` require `rk` to match `exec_workers.key`'s fingerprint: a mismatch matching a retired key of this worker (`exec_worker_keys.retired_at IS NOT NULL`) gets a final `401 not_enrolled`, while an unseen key gets a transient 401 so a new pod ahead of `CapacityReserved` backs off and retries. Providers mint or refresh `whsbx1` only for the incarnation holding the matching receipt key (per-incarnation Secret or old pod confirmed deleted before writing the new Secret; gateway refresh requires proof of possession of `receipt.seed` via a signed challenge), never by sandbox name (§10.2, §10.3, §13). | M5-A r4 and r5 reviews: binds `whsbx1` to the incarnation's receipt key across restarts and enrollment `0`, prevents a racing new incarnation from being permanently bricked by a final 401 before `CapacityReserved` lands, and prevents name-keyed minting from bypassing the binding. |

### Decided by Jordan

| # | Question | Answer |
| --- | --- | --- |
| #24 | Which GitHub credential does the publisher use? (round 1's **Blocked** item) | **Jordan's own `gh` login on the Studio.** Only the publisher uses it, and no worker ever sees it. `publisher::Credential` stays the interface (§25.2). |
| #23 | Does the laptop keep reviewing and building on its own once linked? (round 1's Open) | **No: the Studio takes all new Review and Build work once the laptop is linked** (X20 as written, with M4r1-B4's arbitration). In-flight laptop work finishes where it is (§25.1). |

Nothing is blocked.

### Open

- **rex-rs releases.** A Rex API revision after 31 needs a rex-rs release before the worker can use it. rex-rs is Jordan's repository; nothing in M3 needs one.
- **A credential-free repeat runner** for sandboxed work: M5's design (§30.2, M4r1-S14).
- **M2 open items this design assumes are closed:** M2-A's Open 3 (V8's sweep for remote attempts, step 2 of its review), Open 4 (`Launch.env` set by the worker, M2-C), and B6's partition on the laptop (M2-B).

### Round 2 changes

The two independent design reviews (`spec/review-m3-contracts-r1-m3.md`, `spec/review-m3-contracts-r1-m4.md`) found 10 blockers and about 40 should-fix items; the lead's decisions on each (`spec/review-m3-contracts-r1.md`) are binding. Each change is marked in the text with its ID.

| ID | Decision, in short | Where |
| --- | --- | --- |
| M3r1-B1 | The feed orders by change `seq`; triggers below the run row; column triggers for workers, providers and pools; `exec_workers.obs_quality` | §18.12, §21.1, §21.2, §21.3, §21.7, §21.8; X27 |
| M3r1-B2 | `exec_worker_keys`; receipts verify by their own enrollment, bounded by `first_enrollment` | §18.12, §19.4; X28 |
| M3r1-B3 | `Facts.held`; held runs not in `Demand`, `Stage::Held` | §18.1, §18.3, §18.10; X29 |
| M3r1-B4 | One owner per file; views in `src/execution/views.rs` and `control::views` (M3-A); `accept.rs` and `admit.rs` to M3-B; `link.rs` to M3-A; `embedded.rs` to M3-E; the register limit in `Links`; `Shared.admission` to M3-F; `Enroll` to M3-E | §15.3, §20.1, §21.1, §23.2, §23.4, §28.2; X30 |
| M3r1-S1 | A retry is placed by the pass; `Dispatch::place`, `place_tx`, `choose`, `waiting` go | §18.1, §18.2; X31 |
| M3r1-S2 | (a) worker and pool revisions rechecked; (b) `unmanaged` from `Facts`; (c) accounts from current settings; (d) waits rechecked in savepoints; (e) locked keys in the snapshot, one wake per pass; (f) a failed recheck writes nothing | §18.1, §18.2, §18.3; X32 |
| M3r1-S3 | Row 0 `declined_here`; per-worker permanent failures uncounted unless pinned or alone | §18.2, §18.3, §23.5, §27.2; X33 |
| M3r1-S4, S5 | `counted`; R4 keeps `queue_seq` and `queued_at` | §18.8, §18.12, §27.2; X34 |
| M3r1-S6 | Unknown disk passes; 0 and `u32::MAX` unlimited; `CapacityNow` unknown before a first report | §18.1, §18.2, §18.3, §18.4, §18.7, §19.2; X35 |
| M3r1-S7 | Revocation releases held allocations; so does a mark-lost on a revoked worker | §18.7, §23.5; X36 |
| M3r1-S8 | A3w from Stopping with no Bind, `canceled` | §18.8, §27.1; X37 |
| M3r1-S9 | A3w: from the last exchange or boot, `stale_after + withdraw_after`, at the start of the pass, outbox voids, "late" | §18.1, §18.3, §18.8, §27.1, `m3/withdraw.json`; X37 |
| M3r1-S10 | Rotation: `worker.seed.next` and replays, moved commands with `exec_attempts.enrollment`, quarantined stays | §18.12, §19.4; X38 |
| M3r1-S11 | Expired rotation invites cleared first | §19.4; X38 |
| M3r1-S12 | Grant before commands; grant declines uncounted | §19.2, §27.2; X39 |
| M3r1-S13 | Key best-effort; look before a resend; never on a timeout | §22.5; X19 |
| M3r1-S14 | 410 above `MAX(seq)`; `store_instance` and `wh store restore`; `next` = highest scanned; arm before read | §21.3, §21.4, §21.5; X40 |
| M3r1-S15 | Isolated worktrees removed on every end; `Settle.workspace`; sweeper; serialized fetches | §18.11, §28.2; X41 |
| M3r1-S16 | `PlacementTarget`; optional `Explanation` fields; live `code`; stage texts; label rule; `fair_share` rule; saturating rank | §18.2, §18.4, §18.6, §18.10, §24.1, `m3/targets.json`; X42 |
| M3r1-S17 | `Clock` | §18.1, §18.14, §29.3; X43 |
| M3r1-S18 | Run limits in `submit_spec` after normalization; the register wait | §20.1; X44 |
| M3r1-S19 | Providers are types and unit tests in M3; routes and commands in M5 | §17.2, §18.3, §19.1, §19.2, §19.6, §23.1, §28.4; X45 |
| M3r1 notes | rex-rs tag `v0.1.1` and the three bumps; `::rex::`; phone folder runs pin to the hub's Mac; replays across the upgrade; supersede holds allocations; pool generations; pool commands with `command_id` and `expected_revision`, 404; bulk imports skip the docket trigger; `max_preparing` for unlimited workers; `Grant`'s serde; `charges_slot()`; `BelowFloor`; which writer's text wins | §17, §18.3, §18.5, §18.7, §18.8, §19.1, §19.2, §19.5, §19.6, §21.6, §21.7, §22.1, §22.4, §28.3 |
| M4r1-B1 | E13 only Authorized and Sending; E10 needs a basis; E10p | §25.4, §27.4; X46 |
| M4r1-B2 | Typed lookups owned by the publisher; absence rules; endpoints per kind | §25.3, §25.5, §26.8; X47 |
| M4r1-B3 | Markers from the op_key with `v=N`; v+1 refused while an older one is live | §25.3, §25.4; X48 |
| M4r1-B4 | Intake = `role::intake ∧ controllers::on ∧ may_run`; the hand-over; refusals on a linked hub | §25.1, §15.4; X20, X49 |
| M4r1-B5 | Last writer; pointer moves only for the current generation and a newer creator; park and `accept_loss` | §26.5, §26.10; X50 |
| M4r1-B6 | `v<n>` on every op_key; `retry`; §25.9's table; `pr_create` one POST; 422 is Found | §25.2, §25.3, §25.5, §25.9, §26.9, §28.4; X49 |
| M4r1-S1 | `handled_at`, durable idempotent hooks, kill point `publisher.confirmed` | §25.7, §25.8, §29.4; X51 |
| M4r1-S2 | Blob routes, purposes, quotas, chunks; one tar per checkpoint; M4-C owns the blob routes | §26.5, §15.4; X52 |
| M4r1-S3 | Full and thin bundles; `CodeSource::Bundle.base` | §26.4, §28.2; X53 |
| M4r1-S4 | Worktrees by generation; `ReleaseLineage`; generation on checks; non-home reports late | §26.4, §26.5, §26.7, §28.1; X54 |
| M4r1-S5 | Lineage states; `restore_from_branch`; `preview_move` and `expected_checkpoint`; untracked included; automatic moves only when exclusions are ignored | §26.5, §28.4, §28.5; X54 |
| M4r1-S6 | Verification recomputes the tree; the tree rule for exclusions; a mismatch ends the attempt | §26.5; X54 |
| M4r1-S7 | One approval per chain; `seen` is the payload digest; proposals at preview; standing orders; Build's E2 checks | §25.4, §25.8, §26.8, §26.9; X55 |
| M4r1-S8 | `gh api --include`; 401 and rate limits defer with attention; local failures defer; deferrals don't count; 503 once | §25.4, §25.5; X56 |
| M4r1-S9 | Old tasks aborted and joined; generation checks on E6, E7, E7d, E8 | §25.4, §25.6, §27.4; X57 |
| M4r1-S10 | Effect entries through `exec_record_outbox` | §25.8; X58 |
| M4r1-S11 | `engine: legacy \| v2`; grep exemptions completed; Herdr control planes legacy | §25.1, §25.2, §26.1, §26.10; X59 |
| M4r1-S12 | Files assigned; the hook registry in M4-A; the grep test ignored until M4-Q; fake-gh's commands and flags | §15.4, §25.2, §25.8, §29.4; X30 |
| M4r1-S13 | Blind clones; `/agent/v1` refusals; no channel beyond the owner | §26.3; X60 |
| M4r1-S14 | `RunChecks` in a scratch worktree; the walled repeat; §30.2 open | §26.7, §28.1, §30.2; X61 |
| M4r1-S15 | A controller's `finish` | §26.2, §27.3, §28.1, §26.10; X62 |
| M4r1-S16 | Results: current and not Ended, stable reads, journaled versions | §26.6, §26.10; X63 |
| M4r1-S17 | E12 keeps text, `by` and receipt | §25.3, §25.4, §25.7; X63 |
| M4r1-S18 | `deny` from Authorized | §25.4; X63 |
| M4r1-S19 | Oldest eligible per repo; `repo` lower-cased | §25.5, §25.7; X63 |
| M4r1-S20 | `pr_create` found by head in any state; `reused` defined | §25.3, §25.5; X63 |
| M4r1 notes | Merge forms banned everywhere; `refs/heads/…` with `ls-remote`; the asker check on `authorize`; the missing reasons and 404s; where each `InputRef.purpose` lands; `Refresh` for an ended reviewer; a failed bundle ends the attempt (A3b); `Settle` beyond embedded; who makes `exec_lineages`; fake-gh's lag and drop for P05 | §25.2, §25.4, §25.5, §26.3, §26.4, §26.5, §26.8, §27.1, §28.3, §28.4, §30.3 |
| #23, #24 | Jordan's answers | §25.1, §25.2, §31 |

### Round 3 changes

An independent verifier checked round 2 against every review ID (`spec/review-m3-contracts-r2.md`); the lead's decisions on what it found are binding. Each change is marked in the text with `r2-<ID>`.

| ID | Decision, in short | Where |
| --- | --- | --- |
| r2-N1 | Every live attempt moves to the new enrollment on a rotation; the embedded rekey raises the enrollment and writes `exec_worker_keys` | §18.12, §19.4, `m3/rotate.json`; X64 |
| r2-N2b | `ParentRef` (`PrRef`, `ParentField`), only in `ReviewersRequest.pr` under a `pr_create` parent; resolved at send | §25.3, §25.5, `m4/effects.json`; X67 |
| r2-call1 | A supersede of an Unknown attempt takes `mark_lost`'s hold; V8's CHECK widens; no allocation `held` state; §23.5's wording | §18.7, §18.12, §23.5; X65 |
| r2-call5 | The kept `Enroll` (`worker.enroll.next`) is resent at boot; definite and transient refusals; never the next key first | §19.4, `m3/rotate.json`; X66 |
| r2-N2 | E14: `retry` from Unknown at `MAX_SENDS` with a recorded absence, then `v<n+1>` in the same transaction; `Retried` | §25.4, §25.9, §27.4, §27.5, §28.3, `m4/effects.json`; X68 |
| r2-N3 | Worker rows from attempts and allocations; pool rows from members; the `exec_results` trigger; effects and lineages in the snapshot (M4-G); untracked fields said once | §21.1, §21.3, §21.7, §15.4; X69 |
| r2-N4 | `parked` fails row 11; `Prepare.checkpoint` only while `moving`; parked after a failed restore leaves only by the owner; `moving` and `parked` end with the Build; `lineage_seq` and `writer_seq` | §18.3, §26.5, §26.10, `m4/checkpoint.json`; X70 |
| r2-N6 | Ownership: `Dispatch` and the retry and supersede call sites (M3-B), `liveness.rs` (M3-B), `signer.rs` (M3-E), `start.rs`'s 429 (M3-F), `Core.clock` and `mod clock` (M3-A), `LinkSource` (M3-A, M3-E), M4's views and `migrate_m4`'s call (M4-A), `journal.rs`'s `wj_results` (M4-C), the publisher's spawn and hook registration (M4-G); each package declares its own modules; row 0's exemptions | §15.3, §15.4, §18.3, §18.14, §20.3, §23.2; X73 |
| r2-N7 | Fixtures: `caps` as `Capabilities` and demands as `Demand` (through `src/scheduler/fixtures.rs`); the feed's worker with full capabilities; `"patch":null`; the rotation receipt's `binding` and `exit`; `targets.json`'s default `auto`; the legacy 429's `error` as a string; `review-runs.json` regenerated; the checkpoint tar's format | §18.2, §20.3, §26.5, §29.1, `m3/`, `m4/`; X71 |
| r2-N8 | The pen hold is a wait in its own savepoint; every other failed recheck writes nothing | §18.1; X72 |
| r2-A1 | Follows from call 1 | §18.7, §18.12 |
| r2-A2 | `exec_runs.queue_stage` | §18.12; X74 |
| r2-A3 | `execution.admission`'s JSON | §18.13, §20.1; X74 |
| r2-A4 | `exec_worker_keys` (and `exec_pools`, `exec_changes`) Local | §18.12; X74 |
| r2-A5 | `WorkerView.capacity: Option<CapacityNow>`; `LinkSource`; `Core.clock` | §18.14, §23.2; X74 |
| r2-A6 | Fixtures as in N7 | `m3/`, `m4/` |
| r2 notes | `mono_ms`; `scheduler::any_other` declared; `src/scheduler/fixtures.rs`; the paths that bypass `Store::write` notify `Store::changed`; effect and lineage revisions raised by their writers; `disk_free_mb` of the volume holding `WH_STATE`; `WorkerView.quarantine_reason`; owner effects handled at confirm with no hook; the lineage `check_output` PUT's quota; A6r's and `reviewers_request`'s wording; `IdentityRotated` removed | §18.1, §18.2, §18.3, §21.1, §21.7, §23.2, §25.5, §25.8, §25.9, §26.5, §27.1, §28.3 |
