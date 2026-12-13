# Fleet v2 contracts: M1 and M2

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

Contents: [1 Scope](#1-scope-and-decisions) · [2 Vocabulary](#2-vocabulary-and-identifiers) · [3 Types](#3-rust-types-srcexecution) · [4 State machine](#4-state-machine) · [5 Storage](#5-storage) · [6 Record](#6-record-integration) · [7 Dispatcher](#7-dispatcher-and-surfaces) · [8 Embedded worker](#8-the-embedded-worker-fleet-of-one) · [9 Owner API](#9-owner-api-v1-for-m1m2) · [10 Worker protocol](#10-worker-protocol-for-m2) · [11 Q1](#11-q1-one-driver-on-the-macbook-pro) · [12 k8s check](#12-k8s-readiness-check-d4) · [13 Yard](#13-yard-wheelhouse-steps-24-on-these-contracts) · [14 Fixtures and tests](#14-fixtures-and-tests) · [15 Work breakdown](#15-work-breakdown) · [16 Decisions](#16-decisions)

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
     ActivationId, CorrelationId, SessionId, BootId, ControlId, InviteId, TokenId, DeliveryId);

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
    pub created_at: String,
    pub updated_at: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attempts: Vec<AttemptState>,         // oldest first, all of them
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct QueueReason {
    pub code: ReasonCode,
    pub text: String,                        // display-safe: no other project's names
    pub since: String,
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
    pub max_slots: u32,
    pub trust: TrustClass,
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
    Bundle { digest: Digest, bytes: u64, refs: BTreeMap<String, GitOid> },
}

/// [Yard 7] Commits a worker hands back. The control plane's publisher pushes them;
/// no worker holds provider (GitHub) credentials.
#[derive(Clone, Debug, Serialize, Deserialize)]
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
pub const PROTOCOL_MINOR: u16 = 0;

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
    Prepared { cwd: String, #[serde(default, skip_serializing_if = "Option::is_none")] head: Option<GitOid> },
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
pub struct ReleaseSandbox { pub sandbox: String, pub keep_volume: bool }

/// B1: the control plane ended this attempt itself (the tracker's release of
/// an embedded attempt). Free its reservation and lock; send nothing more for it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Settle {
    pub attempt: AttemptRef,
    pub outcome: Outcome,
    pub reason: ReasonCode,
}
```

## 4. State machine

**The edge model (V7).** `transition.rs` holds §4.2's table as data, `pub const EDGES: &[Row]`, one `Row` per table row, in the table's order. An edge's key is `(phase, event, actor, guard)`: a row stands for every phase in its From column with every `(event, actor)` pair in its On column, under its one guard. Each edge has its own `Edge` id, its `#`. A12, A20 and A29 take two rows each, one per guard. A1, A30 and A32 create an attempt (`BEGINS`, `begin`), so they're not rows: 47 ids in all, 3 begins and 44 step edges, in 47 rows (V10 added A31s, A31ns and A31us; V11 split A20 and added A20u; V13 added A8s; V14d added A21u). The guard is a named, pure predicate over the attempt (`Attempt`) and the event (`Event`, which carries the few facts a guard reads); §4.5 lists every guard with its definition. A row's target is a phase, `Same` (a loop: the phase doesn't change), or `Prior` (the phase before Unknown, kept on the attempt as `exec_attempts.prior_phase`).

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
| A12 | Starting → Ended (`not_started`) | `activation_refused`, `wrapper_gone`, `not_admitted` (Worker) | `dispatched`. Checked first: the agent never ran (the journal has no `exec: started`), and the pane is closed with proof. `wrapper_gone`: an unconsumed activation's launch fenced first (V6), then its wrapper found gone (B4, N5), or the wrapper missed its register deadline (`wrapper_timeout`, V4). `not_admitted`: the activation was consumed but `/exec` refused it, the pen being gone, or it was never admitted and its wrapper is gone (N1). | Control tx: binding `released`, `prior_phase` cleared. Record: `run ended`, and as A8 for a docket made by this run. |
| A12 | Unknown, prior Starting → Ended (`not_started`) (V3) | `wrapper_gone`, `not_admitted` (Worker) | `prior_starting` (V3). Checked first: as the row above. | As the row above. |
| A13 | (removed in round 3, N10) | | An exec failure always comes after admission now (§8.3 step 5): it ends the attempt through A19t (`failed`, `exec_failed`) for an embedded attempt, and through A19 for a remote one. | |
| A14 | Running → Waiting | `waiting` (Worker) | `always`. Checked first: positive status `blocked` held for `review::panes::BLOCKED_HOLD`, or a hook's question. | Control tx: phase, reason. Record: the `observed blocked` entry `agents::status` already writes. |
| A15 | Waiting → Running | `resumed` (Worker) | `always`. Checked first: positive status after the answer. A typed reply alone isn't proof (WH-FLEET §6). | Control tx: phase. |
| A16 | Running or Waiting → Suspended | `suspended` (Worker), `sandbox_suspended` (Provider) | `always`. Checked first: volume kept. **[Yard 2]** | Control tx: phase; slot released, workspace lock kept. Record: `run suspended`. |
| A17 | Suspended → Running | `woken` (Worker) | `agent_running`: the woken binding's agent isn't waiting on a person, by the inventory's program status (V7). Checked first: inventory showing the binding live, same block and correlation. Reconciled on the sandbox worker's new boot (Yard's block IDs survive a restore). The provider's `SandboxResumed` alone only updates the observation. | Control tx: phase; slot charged again. Record: `run resumed`. |
| A17w | Suspended → Waiting | `woken` (Worker) | `agent_waiting`: the woken binding's agent waits on a person, by the inventory's program status (V7). Checked first: as A17: inventory showing the binding live, same block and correlation. | Control tx: phase; slot charged again. Record: `run resumed`. |
| A18 | Running, Waiting or Suspended → Finishing | `finishing` (Worker) | `remote` (B1). Checked first: the process ended. | Control tx: phase. |
| A19 | Running, Waiting, Finishing or Unknown → Ended (`exited`, `completed`, `failed`: the receipt's) | `ended` (Worker) | `remote` (B1). From Unknown too, on a verified receipt (N2). Checked first: the receipt verifies under the worker's key, names this attempt and generation, and `events_through` is contiguous. An `ExecFailed` comes with a receipt saying `failed`, `exec_failed` (N10). `completed` needs the role's required outputs (M4). | Control tx: binding `released`; allocations released by the receipt's `workspace`; `exec_receipts` `admitted`; run `ended` (R6). Record: `release`, then `run ended` (receipt as a blob), then today's status rule (`agents::release_as`: the last agent on an ordinary docket sets it done). |
| A19t | Running, Waiting, Suspended, Stopping or Unknown → Ended (`exited`; `canceled` when `desired = cancel`; `failed` on an exec failure) | `release` (Tracker) | `tracker_owned`: an embedded, basic or attached attempt (B1). Checked first: the tracker's `Grace` is over (the mirror showed the pane `Seen::Gone` for the whole grace, M0), or a hook, `wh leave`, `wh join` or `agents::settle` released the pane (§7.3), or a cancel with `keep_pane` (N3), or the wrapper's `{ok: false}` exec report (`failed`, `exec_failed`, N10). From Quarantined there's no row: it's refused `no_edge` and stored; the tracker logs it, and its `release` stays on the record (note). | One `Core::commit`, as the release: binding `released`; allocations released; `exec_receipts` `admitted` with an `observed_exit` receipt: the worker key signs it through `worker::ReceiptSigner` for an embedded attempt, the control plane's `exec-control` key for a basic one (`control_observed`, N7), and an attached one has none (note: an embedded attempt has no worker receipt); run `ended` (R6); outbox `Settle` for a dispatched attempt (attached and basic ones hold nothing at a worker). Record: `release`, then `run ended`, then `agents::release_as`'s status rule. |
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

Creating an attempt isn't a step: `transition::begin(kind) -> &Begin` gives its edge, the one actor that may make it, and its first phase (Offered for a host or pool, Starting for a basic placement, Running for an attached one), and "none" is never an `AttemptPhase` (N6, M1-A r1). The generated `step()` test walks every row here, A17w, A19t, A23a, A31a, A31n, A31u and A33 included, with their actors and guards (V7); `begin` has its own test (S3, N6).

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

A transition event that the table refuses is stored with disposition `refused` and its reason (`no_edge`, `ambiguous_edge`, or the failed check's, V7), logged, and the stream's cursor moves past it: the worker never resends it forever, and nothing changes. Only a database error stops a batch. When an attempt is Unknown and new evidence for it arrives (an event, an inventory, a tracker observation), its reconciliation runs again (N2).

### 4.3 Run transitions and derived status

Run edges are a table too, with the same model as §4.2 (M1-A r1): `RUN_EDGES` holds R2–R6 as rows `{edge, from: &[RunStatus], on: &[(RunOn, Actor)], guard, to}`, R1 is `run_begin`, and `run_step()` refuses `no_edge` or `ambiguous_edge` as `step()` does. R4 and R6 are told apart by one fact the `attempt_ended` event carries, so exactly one passes.

| # | From → To | On (event, actor) | Guard | Persisted |
| --- | --- | --- | --- | --- |
| R1 | none → Queued | `run_begin` (Control: accept) | Not a `run_step()` row. Checked first: §5.4 step 1. | `exec_requests`, `exec_runs` rev 1, the `open` for a new docket, `run requested` |
| R2 | Queued → Ended (`canceled`) | `cancel` (Owner, Controller) | `always`. Checked first: no active attempt. | `desired = cancel`, outcome. Record: `run cancel-requested`, then `run ended`. |
| R3 | Queued → Placing | `dispatch` (Scheduler) | `desired_run`, with A1. | |
| R4 | Placing, Starting, Running, Waiting, Suspended, Finishing, Uncertain or Stopping → Queued | `attempt_ended` (Control) | `requeue`: the attempt ended `not_started` for a retryable reason, `desired = run`, and fewer than `MAX_REQUEUES` (3) automatic requeues so far **[decided here]**. A loser of a contention between two control planes for one workspace (`contended`, S9 note) is held instead, retried when the workspace frees, and never counted toward the 3. | Run `queued` with the reason. No record entry. |
| R5 | Ended (`failed`, `lost`, `not_started`, `superseded`) → Queued | `retry` (Owner) | `retryable_outcome`. Checked first: the last attempt is terminal, or A28 ends it in the same transaction; a `writable` workspace's lock is released. | Run `desired = run`, rev +1. Record: `run retried` with the new `n`. |
| R6 | Placing, Starting, Running, Waiting, Suspended, Finishing, Uncertain or Stopping → Ended (the attempt's outcome) | `attempt_ended` (Control) | `no_requeue`: anything R4 doesn't take. | Outcome copied from the attempt. |

| Run guard | Passes when |
| --- | --- |
| `always` | Always: nothing beyond the caller's checks. |
| `desired_run` | `desired = run`. |
| `requeue` | The `attempt_ended` says `not_started`, retryable, with fewer than `MAX_REQUEUES` requeues so far, and `desired = run`. |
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
    AttemptEnded { outcome: Outcome, retryable: bool, requeues: u32 }, // R4 or R6; a contended hold never counts (S9)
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
        let requeue = matches!(*e, RunEvent::AttemptEnded { outcome: Outcome::NotStarted, retryable: true, requeues } if requeues < MAX_REQUEUES)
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
| `dispatched` | The attempt was dispatched (embedded or remote): it has an offer, a workspace, a wrapper and an activation (N7). | A2–A7, A8s, A9, A10, A11, A12 (from Starting) |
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
   - **A cancel is a standing order (V13a, replacing V11's "Stopping only").** While a run's `desired` is `cancel`, its live attempt's pane is closed again until the attempt ends, in every live phase and for every kind. For a basic or attached attempt, the control plane's sweep (at boot, then each pass) closes the pane of any attempt that isn't Ended and whose binding has a block, Running included (A31a after the cancel); it stops when the tracker ends the attempt. For an embedded one, the worker's recovery closes again, each pass, the pane of a fenced launch that ran whose cancel asked to close it (`wj_fences.close_pane`), as it re-drives a fenced launch that never ran; the tracker then ends the attempt through A19t. A second cancel (`close_pane`, or `keep_pane` after a first that closed) issues the close again in any live phase (for an embedded one, a Cancel to its worker); the state doesn't change, and the answer is the no-op 200. A restart, or a Rex close that failed, never leaves a canceled agent running. Nor does a mark-lost: a canceled basic run marked lost (A28, by its owner or by a share, V13d) before its pane was seen keeps its name taken while A28 keeps the attempt charged, and its pane, turning up by that name on its host (its own, V13c), closes, with nothing on the record; the mark-lost looks once over the panes shown already, too, and the sweep closes such a pane again each pass until it's gone (V13, the cancel family's table).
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
  held INTEGER NOT NULL DEFAULT 0,         -- V8: 1 while an attempt ended by mark_lost keeps its slot and workspace lock, until stop or absence proof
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
  CHECK (held = 0 OR (phase = 'ended' AND outcome IS 'lost'))            -- V8
);
-- One active attempt per run; with exec_runs_role, one per role instance.
CREATE UNIQUE INDEX IF NOT EXISTS exec_attempts_active ON exec_attempts(run_id) WHERE phase <> 'ended';
-- One writer per mutable workspace. Folders are shared on purpose. A held
-- (marked lost, V8) attempt keeps its lock until stop or absence proof.
CREATE UNIQUE INDEX IF NOT EXISTS exec_attempts_writer ON exec_attempts(workspace_key) WHERE (phase <> 'ended' OR held = 1) AND workspace_key NOT LIKE 'folder:%';
CREATE INDEX IF NOT EXISTS exec_attempts_worker ON exec_attempts(worker_id, phase);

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
  delivery_id TEXT PRIMARY KEY,
  binding_id TEXT NOT NULL,
  generation INTEGER NOT NULL,
  intent_at TEXT NOT NULL,                 -- committed before typing
  disposition TEXT                         -- JSON; NULL after a crash mid-type means uncertain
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

1. A worker whose `RexAdapter` uses the Api backend sends `wh-<binding id>-<spawn>` on the create call, and says `create_idempotency: server_lifetime`.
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
| activation received, not consumed, past its deadline | anything | `WrapperGone` (`activation_expired`): fence the launch (V6), close with proof, A12 (B4) |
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

pub enum RexSetting { Auto, Api, Cli } // `execution.rex` in settings; default Cli in M1, Auto from M2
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

The change feed and snapshot (`/api/v1/changes`, `/api/v1/snapshot`) are M3. Until then, clients learn of changes from `/api/events`, which gains a `{"type": "run", "run": "<id>", "docket": "D-12", "revision": 4}` event, and re-read the run.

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
| Sandbox worker | `Authorization: Bearer whsbx1.<base64url payload>.<base64url signature>`. The payload is `{v: 1, control, provider, sandbox, worker, boot, exp}` (`exp` in Unix seconds); the provider's key signs `wh-sandbox-cred/v1\n` followed by the payload bytes. At most 15 minutes from issue. | The provider is `active`; the signature verifies; `exp` hasn't passed by the control plane's clock (the same 5-minute allowance); `worker` equals the derived ID (§10.3); the sandbox isn't gone. |
| Managed agent | A run token (§9.6). | `exec_tokens` by hash: not revoked, not expired, the generation current, its attempt not ended, its worker neither revoked nor enrolled again since the claim; signed by the binding's worker unless it's a sandbox's (V15). |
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

**A provider (designed now, built after M5) [Yard 5].** Enrolled once, the same way, with `kind: "provider"`: a person runs `wh workers invite yard --provider` and gives the code to the Yard controller's configuration. From then on the provider mints credentials for its own sandboxes (§10.2). No person reads a code per pod.

**A sandbox's credentials (S5, contract only; nothing is built).** The provider hands each sandbox two things through one channel: a per-sandbox Kubernetes Secret, mounted at `/run/wh/` and written by the Yard controller. It holds `credential`, the current `whsbx1` bearer (at most 15 minutes, §10.2), and `receipt.seed`, the sandbox's own Ed25519 receipt key. The controller rewrites `credential` every 5 minutes, and before the pod starts on every wake, so a woken sandbox never starts with an expired one. deckhand rereads the file before each exchange. If it's older than 10 minutes (a controller that's behind), deckhand asks for a fresh one through the Yard gateway (`POST /deckhand/v1/credential`, which wakes nothing since the sandbox is awake). The receipt key is made when the sandbox is created and kept across pauses. Its public half is registered with the control plane in `CapacityReserved.receipt_key` and kept as that sandbox worker's `exec_workers.key`; A19 verifies receipts against it. A recreated sandbox gets a new one.

**A sandbox worker.** Never enrolls itself. Its ID is derived, so a replaced pod (Yard's pause and resume) is the same worker and never counts as new capacity:

```text
worker_id = first 16 bytes of SHA-256("wh-sandbox-worker/v1\n" || <provider id, 32 hex> || "\n" || <sandbox id>)
```

At `CapacityReserved` (A2), or at its first `register` if that comes first, the control plane upserts its `exec_workers` row (`kind: sandbox`, `trust: sandbox`, the pool's grant). `exec_workers_sandbox` keeps it to one row.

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
3. `Welcome` goes back with the verdicts, the grant, the tuning, and its signature.
4. After that, inventory travels as deltas on `exchange` (`base` = the last revision). A delta whose `base` isn't the control plane's last → `snapshot_wanted: true`, and the worker sends a full one. Freshness is the receiver's monotonic time since the last exchange; nothing orders by the worker's clock (WH-FLEET §5).

### 10.5 Sequences, acknowledgments and replay

**Exchange semantics (S4).**

- A new exchange from the same session supersedes the one waiting: the waiting one is answered at once, empty but for acks.
- A command journaled in `wj_commands` is accepted; that's what `ack_commands` says. Its execution is asynchronous, and its effects come back as events.
- Order is per attempt: commands for one attempt run in `cmd_seq` order; commands for different attempts may interleave.
- A `Cancel` for an attempt the worker hasn't seen leaves a fence (`wj_fences`), and its later `Offer` is declined (`canceled_by_owner`).
- Lanes order streams, never events within one: a stream's events in an exchange are a contiguous run by `seq`.

**Commands (control plane → worker).** `cmd_seq` grows by one per principal and enrollment, never reused, across sessions and boots (`exec_outbox`). A new enrollment starts at `cmd_seq` 1, and so does its `principal` event stream at `seq` 1, on both sides; the worker's journal keeps them per control plane and enrollment. Attempt streams stay per attempt: an attempt a rotated worker's inventory still holds continues its stream. An old enrollment's pending commands are void (V14c). Every exchange returns all unacked commands for that principal, in lane order, up to the limits. The worker applies them in `cmd_seq` order, journals each in `wj_commands`, and sends `ack_commands` = its highest contiguous journaled `cmd_seq`. A command seen before (`command_id` in `wj_commands`) isn't applied again: its first disposition stands. A command whose deadline passed when it arrives is rejected (`expired`). On an ack the control plane marks rows `acked`.

**Events (worker → control plane).** Each stream (`attempt:<run>.<n>`, or `principal`) has its own `seq` from 1 with no gaps. The worker journals the event's exact bytes and digest before sending (`wj_events`) and resends everything unacked on each exchange. The control plane, per stream:

| Arrives | Does |
| --- | --- |
| `seq = committed + 1`, digest matches its bytes | Admit (§5.4 #4), cursor +1 |
| `seq ≤ committed`, same digest as stored | Duplicate: nothing changes; the cursor is answered again |
| `seq ≤ committed`, another digest | **Conflict**: stored `conflict`, that stream stops, the attempt goes to Quarantined (A26) unless it's already Ended, which it stays; reason `stream_conflict` |
| `seq > committed + 1` | Held in memory, at most 64 per stream; `need {stream, from_seq: committed + 1}`. Never acknowledged across a hole |
| For an attempt that isn't its run's current one | Stored with `late`, never advances anything |

**The lost-acknowledgment example** (WH-FLEET §6), as these rules play it: the worker has acks through 12, journals 13 (`Ended`, a receipt), sends it; the control plane commits 13, the receipt and the run's end; the reply is lost. On reconnect `Register.cursors.written` says 13 and `Welcome.acks` says 13: the worker marks 13 acked. If it resends 13 first, the same digest returns cursor 13, with no second result, notification or checker run. Different bytes stop the stream. A missing 12 holds 13 until 12 arrives. A newer attempt's win makes 13 `late`. W08 tests all four across a real database restart.

**Trimming.** A worker drops an event's bytes only after the ack is committed in its journal. The control plane keeps `exec_events.bytes` through M2; compaction that keeps only digests (and refuses stale epochs) is M3.

### 10.6 Commands and what each one does

| Command | Lane | Worker does | Replies with | Notes |
| --- | --- | --- | --- | --- |
| `Offer` | run | Decide locally and atomically (§5.4 #3a): slots counting unmanaged agents, the workspace lock, its own grant and capabilities, the TTL | `Reserved` or `Declined` | The same offer again returns its first disposition (`wj_commands`) |
| `Prepare` | run | Folder: check it exists and is inside the worker's allowed roots. Git: `LocalClone` (fetch, verify `head`, a new worktree) or `Bundle` (GET the blob, verify its digest, `git bundle verify`, clone or fetch from it, as deckhand's `repos.rs` does; no credentials). Inputs: GET each blob, verify, write into the run's directory | `Preparing` (renews the lease), `Prepared` or `PrepareFailed` | Never a path from another machine without local validation (WH-FLEET §8) |
| `Bind` | run | §8.3 step 1 | `Bound`, `NotCreated`, `CreateUncertain`, later `Registered` | |
| `Activate` | control | §8.3 steps 4 and 5 | `Started`, `ActivationRefused`, `ExecFailed` | Delayed past its TTL, or after a newer generation: refused |
| `Deliver` | input | §8.5 | `Delivered` | Never queued for later if the binding isn't live: `Stale` at once |
| `Inspect` | control | Answer from the journal and a fresh inventory, with coverage | an inventory snapshot, then events for anything it settles | Resolves uncertainty only on positive evidence |
| `Cancel` | control | Fence: an unconsumed activation for that attempt is refused from now on; for an attempt not seen yet, a `wj_fences` row declines its later Offer (S4). Then stop the agent (close the pane, or with `close_pane: false`, interrupt and release it), release the workspace by policy | `Stopped` | Cancel is never a success (WH-FLEET §5) |
| `ReleaseOffer` | run | Release an unused reservation for that offer, if any | `Declined {reason: offer_expired}` | Only unused capacity; a launched attempt ignores it |
| `Drain`, `Undrain` | control | Stop (or resume) taking offers; existing work goes on | `Drained {active}` | |
| `Revoke` | control | Stop taking offers, close the session, mark its pin stopped (through the pin it came over only); keep the journal for an owner to inspect | none. A worker's waiting exchange is answered 200, signed, with the `Revoke`; the next request gets the signed final 401 (V14f) | Live attempts go Unknown at the control plane (A22); ones not yet bound end `not_started` (A3) |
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
| Reserved | A2 with the sandbox's derived worker ID | `CapacityReserved {sandbox, worker, receipt_key}`, and writes the sandbox's Secret: its credential and receipt key (§10.3, S5) | Starts, `register`s with the credential |
| Prepare, Bind, Activate | As for a host, addressed to the sandbox worker; code as `Bundle` only | | Clones from the bundle, creates with the idempotency key, `DeliveryGate` activation |
| Pause | A16 on `SandboxSuspended` | Idle pause (pod deleted, volume kept) | Stops exchanging (paused) |
| Wake | `Wake {sandbox}` when a command or a person needs it | Resumes the pod | New boot: `register`, inventory, A17 or A17w |
| End | A19 or A21; `ReleaseSandbox {keep_volume}` by the docket's state | Pauses or deletes it | |

A provider may also send events for its sandboxes on their behalf (Yard step 4's merged stream): it puts them on the sandbox's stream with that sandbox's sequence, signed as itself, and the control plane admits them only for sandboxes it owns. Never two senders for one stream at once: the provider claims a stream with `Register` for that sandbox, or the sandbox does, not both.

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

What Fleet v2 changes in Yard's plan: step 2 no longer starts agents "through the Rex host path it already has" (that would hold a follower to each sandbox and keep it awake). It goes through the worker protocol from the start. Yard's own task API (`POST /v1/tasks`, `{repo, ref, agent, prompt, template, docket}`) maps onto `ReserveCapacity` plus `Prepare` (repo and ref as a bundle), `Bind` and `Activate` (agent and prompt), with the attempt as the task ID, so a retry is idempotent on both sides.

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
| `reserve.journal` (before `Reserved` is sent) | Reservation held; `Reserved` resent; no second reservation |
| `launch.intent` (before the create call) | §8.6 row 2: `NotCreated` under complete coverage, then a new spawn |
| `launch.created` (before the receipt is journaled) | §8.6 row 1: found by correlation, `Created`; no second pane |
| `wrapper.registered` | The wrapper registers again; nothing launched twice |
| `activate.issued` (control committed, worker not told) | The Activate is resent from the outbox; consumed once |
| `activate.consumed` (before the wrapper hears) | The wrapper's next poll gets the same Launch (consumption is idempotent for that wrapper's correlation); never a second activation |
| `exec.admitting` (after the journal says `admitting`, before A11 commits) | The wrapper is alive and retries (`/activate`, then `/exec`): the idempotent admission commits A11 once. With the wrapper gone: `NotAdmitted`, A12. Never Starting forever (N1, N11) |
| `exec.admitted` (after A11 commits, before `exec: started` and the 200) | The wrapper's retried `/exec` gets 200 at once (already Running for this binding); one `claim` on the record (N1, N11) |
| `tracker.release` (before its commit) | Nothing was written; the grace runs again after the restart and releases once, with one `release` and one `run ended`. After the commit: `Settle` is resent from the outbox (N11) |
| `admit.commit` (before the ack) | The lost-ack branch: duplicate, same cursor, no second `release` |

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
