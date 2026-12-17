# Fleet v2 M5 Design: Headless Enrollment and Ephemeral Workers

**Status:** Written design for S-30 M5 (`docs/fleet-v2.md` §30.1 to §30.4, row M5-D in §30.5). Audited against commit `67b4136` (`feat/fleet-v2`) and the Yard POC (`yard/poc/`).

**Scope:** This document hands Jordan the five decisions needed before any Kubernetes worker build starts (§1), settles the architecture for every part in §30.1 (§2), re-walks the §12 and §30.2 contract tables against the actual code at `67b4136` (§3), and maps Yard's `deckhand` onto protocol minor 0 and minor 1 (§4). Package M5-A builds and verifies the control-plane provider path beside this design on stand-ins (`scripts/fake-yard` and `control::sim`, §30.5 V24). Nothing here builds `deckhand`, a Kubernetes Secret controller, or a Linux `wh` binary. Anything not yet in `67b4136` is marked **proposed**.

---

## 1. Decisions for Jordan (§30.4)

Five choices gate a Kubernetes worker build. None of them changes the M1 to M4 contracts on the Macs. Every recommendation below keeps the Studio control plane free of Kubernetes dependencies, keeps credentials out of sandboxes, and ships value in small steps.

| # | Question | Recommendation | Why it matters |
| --- | --- | --- | --- |
| 1 | `deckhand` only, or `wh` on Linux too? | **`deckhand` only** in sandboxes; share `src/execution/` as a pure crate (`wh-execution`, proposed). | Keeps `wh` macOS-only and avoids shipping ONNX (`fastembed`), SQLite hub code, and LaunchAgent paths into Linux containers. |
| 2 | Who owns the Yard provider? | **Yard (`yard-controller`)** owns the provider (`yard-controller provider`, proposed). | Keeps Kubernetes API and `agent-sandbox` logic inside Yard; Wheelhouse speaks only the provider HTTP protocol. |
| 3 | Tailnet per pod, or Yard's gateway? | **Yard's gateway** as the single tailnet node. | Avoids per-pod Tailscale auth keys, DERP relay churn, and tailnet device sprawl while keeping end-to-end signed messages. |
| 4 | Blind reviewers first, or writable Build lineages too? | **Blind reviewers and checkers first**; writable Build lineages second, after a credential-free repeat runner ships. | Blind reviewers never push code and never run untrusted build code on the Studio Mac; Build lineages currently hit open item M4r1-S14. |
| 5 | What is the cost guard? | **Four layered guards:** no `auto` onto pools, `PoolOffer.max` + `max_preparing`, `execution.accounts` permits, and Yard idle pause + cluster quota. | Prevents a single bug or fan-out on either side from running up unbounded cloud compute or model spend. |

### 1.1 In-pod worker: `deckhand` only, or `wh` on Linux as well

- **Option A: `deckhand` only in pods.** Extract `src/execution/` into a small shared crate (`wh-execution`, proposed) that depends only on `serde`, `serde_json`, and `sha2`. `deckhand` stays the in-pod supervisor, adds the worker protocol client, and drives local Rex over its Unix socket through `rex-rs`. `wh` stays macOS-only for hubs and Mac workers.
- **Option B: Build and ship `wh worker serve` (proposed) on Linux too.** Gate macOS code in `wh`, strip or feature-gate hub-only crates (`fastembed`, `web-push-native`), add Linux CI, and run `wh worker serve` inside pods instead of (or alongside) `deckhand`.

**Cost of each:**
- Option A adds ~2,100 to 2,800 LOC in `deckhand` for minor 0 and ~1,600 to 2,200 LOC for minor 1 (§4.2, §4.3). `deckhand` already runs in every Yard pod, already speaks `rex-rs = "0.1.1"`, already owns the `/v1/activity` endpoint Yard's idle controller polls, and already handles git bundles and Claude Code trust prompts.
- Option B requires splitting `wh` into a worker-only binary or feature set (removing `fastembed`'s ONNX downloads at `Cargo.toml:35`, gating LaunchAgents in `src/service.rs:47-55` and `osascript` in `src/notify.rs:333`, adding `wh worker serve`, and adding Linux CI). Even then, Yard still needs `deckhand` (or a duplicate `/v1/activity` server) for its idle controller (`yard/poc/controller/src/idle.rs:139`), which creates two supervisors sharing one Rex socket.

**Recommendation: Option A (`deckhand` only).** One process owns the pod's Rex socket, idle reporting, and Wheelhouse worker link. Revisit a Linux `wh` worker binary only if standalone non-Kubernetes Linux VM workers become a requirement.

### 1.2 Who owns the Yard provider

- **Option A: Yard owns it (`yard-controller provider`, proposed).** A third subcommand inside `yard-controller` (beside `idle` and `gateway` in `yard/poc/controller/src/main.rs:55-58`) enrolls once with Wheelhouse, registers `PoolOffer`s from Kubernetes `SandboxTemplate`s and `SandboxWarmPool`s, handles `ReserveCapacity`, `Wake`, and `ReleaseSandbox`, and mints `whsbx1` credentials.
- **Option B: Wheelhouse owns a Kubernetes provider adapter.** Wheelhouse adds `kube` and `k8s-openapi` dependencies, holds a kubeconfig on the Studio, and talks directly to the Kubernetes API server.

**Cost of each:**
- Option A keeps Kubernetes credentials, RBAC, `agent-sandbox` CRDs, and warm-pool semantics inside the cluster where `yard-controller` already runs with an in-cluster ServiceAccount. It adds ~800 to 1,200 LOC to `yard-controller` using the shared `wh-execution` crate.
- Option B puts cluster-admin-like `Sandbox` credentials on the Studio Mac, couples Wheelhouse releases to `agent-sandbox` CRD versions, and breaks the provider abstraction in `docs/fleet-v2.md` §10.9.

**Recommendation: Option A (Yard owns the provider).** The Studio stays a clean control plane with zero Kubernetes dependencies, and any future provider (another cluster, microVMs) plugs into the exact same `/worker/v1/*` contract M5-A implements.

### 1.3 The gateway: every pod on the tailnet, or Yard's gateway as one tailnet node

- **Option A: Put each sandbox pod on the tailnet.** Each pod runs Tailscale (`tag:yard-sandbox`, single-use ephemeral auth key) and reaches `https://<studio>.<tailnet>.ts.net:7500` directly through `yard-egress` (`yard/poc/README.md:164-178`).
- **Option B: Yard's gateway is the single tailnet node.** `yard-gw` joins the tailnet once as `tag:yard-gateway`. Pods never join the tailnet; they reach Wheelhouse through an internal cluster endpoint on `yard-gw` (or `yard-egress` forwarding to `yard-gw`), which forwards HTTPS traffic to the Studio's tailnet listener (`src/tailnet.rs`, `src/server.rs:238-242`).

**Cost of each:**
- Option A forces Yard to mint and rotate a Tailscale auth key per pod, creates tailnet device churn on every pause/resume, forces all Tailscale traffic over DERP TCP relays through `yard-egress`, and exposes the Studio tailnet port to N pod identities.
- Option B needs one tailnet node (`yard-gw`), zero per-pod Tailscale keys, and one egress allowlist entry. Because Wheelhouse verifies `whsbx1` on every inbound sandbox request (`src/control/enroll.rs:246-264`) and signs every outbound `register`, `exchange`, `tokens/claim`, and error reply with `x-wh-control-sig` (`src/control/worker_api.rs:1069, 1238`), a TLS-terminating gateway cannot forge a `Launch` or tamper with a command (§10.1, S4, V14a). One detail to keep intact: `guard`'s `host_ok` check (`src/server.rs:375-382`) requires a `.ts.net` `Host` header on the tailnet listener, so `yard-gw` must forward the Studio's `.ts.net` hostname.

**Recommendation: Option B (Yard's gateway as the single tailnet node).** Simpler operations, faster pod starts, and identical cryptographic security.

### 1.4 Workloads first: blind reviewers only, or writable Build lineages too

- **Option A: Blind reviewers and isolated checkers first (Phase 1); writable Build lineages second (Phase 2).** Phase 1 runs Review's blind reviewers (`IsolationMode::Blind`), Review's isolated checker, and Build's pre-reviewers in sandboxes. Phase 2 adds Build's writable lineages (`IsolationMode::Writable`, checkpoints, `RunChecks`) only after a credential-free repeat runner replaces Studio's `checks::walled` for sandboxed code (§3.3).
- **Option B: Ship writable Build lineages on day one.** Requires implementing `checkpoints.v1`, `lineages.v1`, `checks.v1`, suspended-lineage wake logic (§3.2), and the credential-free repeat runner before any sandbox runs real work.

**Cost of each:**
- Option A cuts initial `deckhand` minor-1 scope roughly in half (~650 to 900 LOC vs ~1,600 to 2,200 LOC, §4.3), avoids touching Studio's repeat runner right away, and delivers immediate elastic fan-out for Review rounds (the highest-concurrency workload). Blind reviewers never push code and never execute builder-written tests on the Studio Mac.
- Option B delays first real use until every Build and repeat-runner risk is closed at once, and if shipped without fixing M4r1-S14, lets sandboxed builder code execute as Jordan's macOS user on the Studio during `checks::repeat` (`src/checks.rs:154-194, 794`).

**Recommendation: Option A (blind reviewers and checkers first, writable Build lineages in Phase 2).**

### 1.5 The cost guard

Unbounded elastic pools can burn both cloud compute (Kubernetes pods) and LLM quota (Anthropic/OpenAI accounts) if a controller loops or a user triggers a large fan-out.

- **Option A: Control-plane limits only.** Rely on `PoolOffer.max` and `execution.accounts`.
- **Option B: Layered guards on both sides.** Combine four controls:
  1. **Explicit opt-in only:** `Placement::Auto` never places onto a provider pool (decided in §18.4, X6; requires excluding `WorkerKind::Sandbox` rows from `auto` in `src/scheduler/mod.rs:468` and `src/control/dispatch.rs:814`). Only explicit `pool: yard:<template>` spends cloud money.
  2. **Pool and burst caps:** Every `PoolOffer` sets a finite `max` (never `None` in production; enforced by `eligible_pool` at `src/scheduler/mod.rs:779`), and `max_preparing` (default 4, `src/scheduler/mod.rs:782`) caps concurrent starts per pool.
  3. **Fleet-wide account permits:** `execution.accounts` (`permit:<account>`, `src/scheduler/mod.rs:785`, §18.9) bounds total concurrent model sessions across Macs and sandboxes combined. Suspended sandboxes keep their permits (A16 releases only the slot), so waking paused work cannot exceed the account ceiling.
  4. **Cluster-side backstop (proposed):** Yard's idle controller (`yard.dev/idle-after`, default 15 min, `yard/poc/controller/src/idle.rs:43`) pauses forgotten sandboxes, and a Kubernetes `ResourceQuota` (or Kueue `ClusterQueue` budget) enforces a hard ceiling on pod count, CPU, memory, and PVC storage independent of Wheelhouse.

**Cost of each:**
- Option A leaves no safety net if a scheduler bug or duplicate provider registration exceeds intended spend.
- Option B uses mechanisms already built in M3 (`eligible_pool`, `execution.accounts`, `max_preparing`) and Yard (`idle`), adding only a Kubernetes `ResourceQuota` manifest.

**Recommendation: Option B (layered guards on both sides).**

---

## 2. Architecture by Part (§30.1)

Each subsection below states the conclusion first, cites what `docs/fleet-v2.md` and `67b4136` already decide, and settles open design questions.

### 2.1 Providers

**Conclusion:** A provider is one enrolled principal (`kind: "provider"`) speaking the existing signed worker transport (`x-wh-provider`), advertising templates as `PoolOffer`s, and reporting unpromised cluster capacity as `CapacityQueued`. M5-A proves this entire control-plane path against `scripts/fake-yard` and `control::sim` (§30.5 V24).

**Already decided:**
- **Enrollment:** One-time human enrollment with `wh workers invite yard --provider` (`docs/fleet-v2.md` §10.3, §30.5). The `exec_providers` table (`src/control/store.rs:59-73`) and its change-feed triggers (`src/control/store.rs:520-528`) already exist at `67b4136`. `EnrollKind::Provider` exists in `src/control/enroll.rs:69` (currently gated off at `src/control/enroll.rs:478, 581` until M5-A enables it).
- **Grant:** A provider's `Grant` names which of its offered pools (`grant.pools`), projects (`grant.projects`), and roles (`grant.roles`) the control plane may use (§19.1, §19.2). `PoolView` already reads `exec_providers.pools` via `provider_pools` (`src/control/views.rs:288-308`).
- **Lifecycle commands:** `ReserveCapacity`, `Wake`, `ReleaseSandbox`, and `ReleaseOffer` are defined in `src/execution/wire.rs` (§3.13, §10.9).

**How unpromised capacity works (Kueue, warm pools, autoscaling):**
1. The control plane commits A1 (`Offered`) and queues `ReserveCapacity { offer, pool, affinity_key, resources, ttl_ms }` on the provider's outbox.
2. When Yard can bind a warm spare or wake a paused sandbox immediately (under ~1 s in `yard/poc/README.md:92, 100`), it emits `CapacityReserved { offer, sandbox, worker, receipt_key }` directly, committing A2 (`Reserved`).
3. When no warm spare is free, Kueue holds the workload, or the cluster autoscaler must add a node, Yard cannot promise a start time. Instead of declining or letting the 30 s `offer_ttl_ms` expire, Yard emits `CapacityQueued { offer, position }` on its provider stream and repeats it every 15 s (half of `offer_ttl_ms`) while the request stays queued.
4. Each `CapacityQueued` renews the offer's TTL on the control plane, keeps the attempt in `Offered` with observation `unknown { provider_queued }`, and sets `Stage::Provider` (`src/execution/placement.rs:45`) so clients explain why the run waits without withdrawing it.
5. If Kueue rejects the workload, quota is exhausted, or the wait exceeds the provider's own queue timeout (recommended default: 10 min, proposed), Yard emits `CapacityDeclined { offer, reason: no_capacity | quota_exceeded }`, which ends the attempt `not_started` (A3) and requeues the run.
6. If the provider stops exchanging altogether for `stale_after_ms + withdraw_after_ms` (or misses V18's `offer_unacked_after` before acknowledging the offer), A3w withdraws the unbound attempt and rewrites or queues `ReleaseOffer { offer, attempt }` (§18.8).

### 2.2 Headless enrollment and 15-minute revocation

**Conclusion:** Use **Option (b): Kubernetes workload identity (projected ServiceAccount JWT) exchanged at the Yard provider for a `whsbx1` credential** on real Kubernetes clusters, keeping the exact `whsbx1` wire format on the Wheelhouse side (`src/control/enroll.rs:186-264`). To guarantee passive revocation within **15 minutes** under `verify_sandbox`'s 5-minute clock-skew allowance (`src/control/enroll.rs:260-262`), providers must mint `whsbx1` with a **10-minute TTL** (refreshed every 5 minutes), or `verify_sandbox` must tighten sandbox skew allowance to 60 seconds.

#### Choosing between (a) and (b)

| Criterion | Option (a): Provider-written Secret (`whsbx1` per sandbox, §10.3 S5) | Option (b): Projected SA JWT exchanged at provider for `whsbx1` (proposed) |
| --- | --- | --- |
| How pod gets `whsbx1` | Yard controller writes Kubernetes Secret `/run/wh/credential` every 5 min and on every wake; fallback `POST /deckhand/v1/credential` past 10 min. | Kubelet projects pod-bound SA JWT (`audience: "yard-provider"`, `expirationSeconds: 600`, tmpfs). `deckhand` calls `POST /provider/v1/credential` (proposed) on Yard; Yard checks `TokenReview` and returns fresh `whsbx1`. |
| etcd write load | 1 Secret write every 5 min per running sandbox (200 pods = 40 etcd writes/min continuously). | **Zero** etcd writes for credential refresh. |
| Wake latency / sync lag | Kubelet Secret volume sync lags up to 60 to 90 s unless controller updates Secret before pod creation. | **Zero** sync lag: `deckhand` exchanges on startup in < 50 ms before its first `Register`. |
| Identity binding | Secret can be read by any workload with RBAC read on namespace Secrets. | `TokenReview` binds the JWT to the exact live pod UID, namespace, and ServiceAccount; a deleted pod's token is rejected immediately. |
| Wheelhouse changes | None: `verify_sandbox` (`src/control/enroll.rs:246-264`) checks `whsbx1`. | **None:** Wheelhouse still receives and verifies the exact same `whsbx1` bearer. |
| Stand-in / POC fit | Simple for M5-A stand-ins (`scripts/fake-yard`, V24) where no kubelet exists. | Requires a real kubelet `TokenReview` (production Kubernetes). |

**Recommendation: Option (b) for Kubernetes, with `whsbx1` unchanged on the wire.** Keep the sandbox's Ed25519 `receipt.seed` as a once-per-sandbox immutable secret (created once when the sandbox is first claimed, mounted `0400` to `deckhand`'s uid, never rotated every 5 min; its public key is sent in `CapacityReserved.receipt_key`). That eliminates etcd churn and kubelet propagation lag while leaving Wheelhouse's `verify_sandbox` untouched. Option (a) stays valid for stand-ins and single-node local kind POCs where etcd load is negligible.

#### Revocation within 15 minutes (and a code check at `67b4136`)

Revocation happens through three paths, depending on what failed:

| Revocation case | Mechanism | Time to take effect |
| --- | --- | --- |
| Provider compromised or retired (`wh providers revoke yard`) | `exec_providers.state` becomes `revoked`. Every sandbox request checks that its provider is `active` (`src/control/enroll.rs:233`). | **Immediate** (next request, ≤ 10 s). |
| Single sandbox deleted or revoked (`wh workers revoke <worker>` or `SandboxGone`) | `exec_workers.state` becomes `revoked` (or `SandboxCheck.gone = true` at `src/control/enroll.rs:258`), and `agent_api::revoke_worker` (`src/control/agent_api.rs:268`) revokes all its run tokens immediately. | **Immediate** (next request, ≤ 10 s). |
| Passive expiry (leaked `whsbx1` before `SandboxGone` arrives, or provider stops refreshing) | Control plane rejects expired `exp` in `verify_sandbox` (`src/control/enroll.rs:261`). | **See arithmetic below.** |

**Concrete timing gap found in `src/control/enroll.rs:259-263`:**
`SANDBOX_MAX_S` is `15 * 60` (900 s, `src/control/enroll.rs:188`), and `verify_sandbox` adds `allowance = crate::fleet::wire::WINDOW_MS / 1000` (300 s, 5 minutes) on **both** sides (`src/control/enroll.rs:260-262`):
- Lower bound (`:261`): `claim.exp + 300 >= now_s`
- Upper bound (`:262`): `claim.exp <= now_s + 900 + 300`

A credential minted with `exp = now + 900` (15 min) therefore remains valid for **20 minutes** (1,200 s) on the control plane's clock, and a misconfigured provider minting at the upper bound (`now + 1200`) stays valid for **25 minutes** (1,500 s). Both exceed the 15-minute guarantee in §10.2 and §30.1.

**Fix (two parts):**
1. Yard mints `whsbx1` with a **10-minute TTL** (`exp = now + 600`) and refreshes every 5 minutes (so even with a 5-minute clock-skew allowance, passive expiry is strictly ≤ 15 minutes).
2. Tighten `verify_sandbox`'s skew allowance for sandboxes (which run on NTP-synced Kubernetes nodes, §12 item 5) from 300 s to **60 s** (proposed) and enforce `claim.exp <= now_s + 900` (so `SANDBOX_MAX_S` is an absolute 15-minute ceiling including skew, never 20 to 25 minutes).

### 2.3 Ephemeral workers

**Conclusion:** A sandbox's worker identity is derived deterministically from `(provider_id, sandbox_id)`, its journal lives on the sandbox PVC across pauses, a deleted volume reconciles by proof only, and `Suspended` is never withdrawn by A3w.

**Already decided and present in `67b4136`:**
- **Derived worker ID:** `WorkerId::for_sandbox(provider, sandbox)` (`src/execution/worker.rs:208-218`, duplicated as `sandbox_worker` in `src/control/enroll.rs:205-210`) hashes `"wh-sandbox-worker/v1\n" || provider || "\n" || sandbox`. `exec_workers_sandbox` (`src/control/store.rs:49`) enforces one `exec_workers` row per `(provider_id, sandbox)` so pod replacement never double-counts capacity.
- **Boot and journal:** Every pod start generates a new `BootId`. The worker journal (`journal.db`) lives on the sandbox PVC beside Rex's state (`/home/agent/.yard/journal.db`, proposed). Across a Yard pause/resume (`operatingMode: Suspended` → `Running`), the PVC keeps reservations, launches, bindings, delivery intents, and `wj_events` sequences intact.
- **Deleted volume:** If the PVC is deleted, Yard emits `SandboxGone { sandbox, volume_kept: false }`. Attempts on that worker reconcile to `Lost` (if bound or started) or `NotStarted` (if unbound) by that positive proof, never by elapsed time (§10.3, §12). If a sandbox somehow restarts with an empty journal under the same derived ID, its `Register` reports `cursors.written = []` and an empty `Inventory` with `Coverage::Complete`, which reconciles missing bindings by positive absence proof (§8.6).
- **Suspend and A3w:** `AttemptPhase::Suspended` is first-class (`src/execution/transition.rs:660-662`, edges A16, A17, A17w). A3w (`src/execution/transition.rs:711`, `src/control/dispatch.rs:1058`) applies only to `Offered`, `Reserved`, `Preparing`, and `Stopping` with no binding, so a `Suspended` attempt is never withdrawn.

**Gap for paused-sandbox lineages (Phase 2):**
When a sandbox holding a `live` writable Build lineage pauses between runs (for example, between Build and an address round), it stops exchanging. At `67b4136`, `rows_1_to_11` (`src/scheduler/mod.rs:582`) marks that sandbox `WorkerUnreachable`, and `lineages::auto_move` (`src/control/lineages.rs:755-770`) treats any non-embedded worker with `workers.since(home) >= 30 min` as unreachable and auto-moves the lineage. Before Phase 2 enables writable Build lineages in sandboxes, add two rules (proposed):
1. Record `suspended` state on `exec_workers` (or track paused sandboxes from `SandboxSuspended` / `SandboxResumed`) so a queued run targeting a lineage homed on a paused sandbox triggers `Wake { sandbox }` to its provider instead of failing row 2 with `worker_unreachable`.
2. Teach `lineages::auto_move` (`src/control/lineages.rs:760-770`) to skip a paused sandbox whose `Wake` has not timed out (and only auto-move on `SandboxGone`, revoked/quarantined state, or a failed wake).

### 2.4 `deckhand` as the in-pod worker

**Conclusion:** `deckhand` implements the worker protocol using `DeliveryGate` activation (§8.3), `rex-rs = "0.1.1"`, and the shared `wh-execution` crate. Its full route mapping and minor 0 / minor 1 work breakdown are in §4.

**One concrete control-plane gap at `67b4136`:**
`docs/fleet-v2.md` §8.3 specifies two activation features: `activation.exec_gate` (Mac wrapper) and `activation.delivery_gate` (`deckhand`, where the agent starts inert and `Activate` gates the first `Deliver`). At `67b4136`, `worker_api::FEATURES` (`src/control/worker_api.rs:72`) lists only `"activation.exec_gate"`, and `wire::feature_minor` (`src/execution/wire.rs:31`) returns `1` for every feature string except `"activation.exec_gate"`. Before `deckhand` connects, add `"activation.delivery_gate"` to `FEATURES` and make `feature_minor("activation.delivery_gate") == 0` (proposed).

### 2.5 Sandboxes and the scheduler

**Conclusion:** Sandboxes enter scheduling only through explicit `Placement::Pool { pool: "yard:<template>" }`, pass `eligible_pool`, use `affinity_key` for per-docket or per-lineage reuse, charge fleet-wide account permits by provider label, and surface provider queuing as `Stage::Provider`.

**Already decided and present in `67b4136`:**
- `Placement::Pool` with a `:` names a provider pool (`§19.1`). `scheduler::check` (`src/scheduler/mod.rs:425`) already checks `snap.pools`.
- `scheduler::eligible_pool` (`src/scheduler/mod.rs:733-789`) runs rows 1 to 5 against the provider and its grant, rows 6 to 11 against `PoolOffer.capabilities` with `folder = false`, `local_clone = false`, and `repos.clear()` forced (`:749-751`), row 13 against `PoolOffer.max` (`:779`), row 15 against `max_preparing` (`:782`), and row 16 against `snap.accounts` matching `p.label` (`:785`).
- `Stage::Provider` exists (`src/execution/placement.rs:45`).

**What M5-A wires up and one code gap to close:**
- At `67b4136`, `Planner` (`src/scheduler/mod.rs:874-1008`) and `dispatch::commit_plan` (`src/control/dispatch.rs:1476`) skip `Destination::Pool` ("provider pools come with M5"). M5-A wires `snap.pools` into `Planner`, `commit_plan`, and `Explain`.
- **Gap found at `67b4136`:** `workers_of` (`src/control/dispatch.rs:814`) loads every non-revoked `exec_workers` row (including `kind = 'sandbox'`) into `Snapshot::workers`, and `grant_and_caps` (`src/scheduler/mod.rs:468`) lets `Placement::Auto` match every candidate in `snap.workers`. Once M5-A inserts live `kind = 'sandbox'` rows into `exec_workers`, an `auto` run could match an existing sandbox worker unless `grant_and_caps` rejects `c.kind == WorkerKind::Sandbox` for `Placement::Auto` (and host pools). M5-A must guard this explicitly so X6 ("`auto` never places onto a provider pool") holds for active sandbox workers too.

### 2.6 Code and credentials

**Conclusion:** Sandboxes receive code only as verified `CodeSource::Bundle` blobs, return commits only as `ReturnBundle` and checkpoint blobs, hold zero GitHub or Linear credentials, and produce `reported` checks until a credential-free runner repeats them.

**Already decided and enforced at `67b4136`:**
- **Bundles only:** `prepare_choice` (`src/control/dispatch.rs:1763`) chooses `LocalClone` only when `trust == TrustClass::Owner`. Any sandbox (`TrustClass::Sandbox`) always receives `CodeSource::Bundle`, full on first delivery (`base: None`) or thin (`base: Some(oid)`) when the worker already cached `base` (`:1768-1773`).
- **Single publisher:** `control::publisher` (`src/control/publisher/mod.rs:179-229`, `src/control/publisher/push.rs:77-370, 574-618`) owns every GitHub write, using fixed-path `git` and `gh`, publisher-owned bare clones under `<WH_STATE>/publisher/`, and publisher-owned `GH_CONFIG_DIR` (V20, V21). No worker ever receives GitHub credentials (`review::v2::LAUNCH_UNSET` at `src/review/v2.rs:44`, `build::agents::DISPATCH_UNSET` at `src/build/agents.rs:14-27`).
- **Large blobs:** Bundles and checkpoint tars above 25 MiB transfer in 16 MiB chunks up to 1 GiB (`src/control/worker_api.rs:524-528`), with a 2 GiB per-attempt quota for `return_bundle` and `checkpoint_files` (`:519`).
- **Reported checks:** `control::checks::take` (`src/control/checks.rs:266`) writes `observed { what: "check-report" }` (`:220`), which `evidence::of` marks `said` (`src/evidence.rs:937`) and `checks::passed_at` (`src/checks.rs:858`) ignores.
- **Model credentials in pods:** Per Yard POC (`yard/poc/README.md:72, 111, 140-144`), sandboxes receive a per-sandbox LLM gateway token routed through `yard-egress` with `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1`, `DISABLE_AUTOUPDATER=1`, and `ENABLE_CLAUDEAI_MCP_SERVERS=false`, so personal OAuth tokens and personal MCP connectors never enter pods.

### 2.7 The Linux worker binary

**Conclusion:** Sandbox pods run `deckhand`, not `wh worker serve`. Building `wh` on Linux is unnecessary for Kubernetes sandboxes and should stay deferred unless standalone Linux VM workers are needed later.

**Audit of `wh` on Linux at `67b4136`:**

| Area | Status at `67b4136` | Work needed if Linux `wh worker serve` is ever built |
| --- | --- | --- |
| Subcommand | `WorkerCmd` (`src/runs_cli.rs:318-365`) has `enroll`, `status`, `rotate`, `leave`; no `serve`. | Add `wh worker serve` (proposed) starting worker loops only, with zero hub/controller tasks (§25.1). |
| Platform-gated modules | `src/power.rs:263-363`, `src/worker/safe_fs.rs:61-63, 1149, 1321`, `src/peer.rs:515`, and `src/images.rs:1214` already gate macOS vs Linux with `cfg(target_os)`. | Keep tested in Linux CI. |
| Ungated macOS calls | `src/service.rs:47-55, 79, 196-216` hardcodes `Library/LaunchAgents` and `launchctl`; `src/notify.rs:333` spawns `osascript`. | Gate behind `cfg(target_os = "macos")` or feature `hub`. |
| Heavy hub-only deps | `Cargo.toml:35` pulls `fastembed` (`ort-download-binaries-rustls-tls`, ONNX Runtime); `Cargo.toml:52` pulls `web-push-native`. | Put behind a default `hub` Cargo feature so a Linux worker binary stays small and compiles cleanly on `x86_64` and `aarch64` Linux. |
| Linux CI | No `.github/` workflows exist in the repo at `67b4136`. | Add a Linux build and `cargo test` job before shipping any Linux binary. |

---

## 3. Contract Check Against `67b4136` (§30.2 and §12)

Every row of `docs/fleet-v2.md` §12 (M1 and M2 contracts) and §30.2 (M3 and M4 contracts) is re-checked below against the code at `67b4136`. Verdicts use three labels: **OK**, **OK with …** (contract sound, small code gap or M5-A wiring noted), and **Open** (design choice settled in §3.3 or §3.4).

### 3.1 Re-walk of §12 (M1 and M2 contracts)

| Contract | Pod's view | Code at `67b4136` | Verdict |
| --- | --- | --- | --- |
| `src/execution/` | Pure wire types (`serde`, `serde_json`, `sha2`) build on Linux and in `deckhand`. | Purity test enforces zero hub imports (`src/execution/mod.rs:38, 80-114`); `pack_ustar` and `tree_digest` live here too (`src/execution/workspace.rs:117, 155`). | **OK** |
| Enrollment | Provider enrolls once (`kind: "provider"`); pod never enrolls itself. | `EnrollKind::Provider` defined (`src/control/enroll.rs:69`), currently refused until M5-A (`src/control/enroll.rs:478, 581`). `exec_providers` table exists (`src/control/store.rs:59-73`). | **OK with M5-A** |
| Identity across pod replacement | Derived `WorkerId` from `(provider, sandbox)`; new `BootId`; one `exec_workers` row. | `WorkerId::for_sandbox` (`src/execution/worker.rs:208-218`), `sandbox_worker` (`src/control/enroll.rs:205-210`), unique index `exec_workers_sandbox` (`src/control/store.rs:49`). | **OK** |
| Transport | Outbound HTTPS through gateway to tailnet listener; no listener on pod; `/worker/v1/*` skips `owner_only`. | Tailnet listener at `src/server.rs:237-253`; `owner_only` bypasses `/worker/v1/*` (`src/server.rs:263`); `guard` skips CSRF check (`:293`) while keeping `host_ok` (`:375-382`). | **OK** |
| Auth (`whsbx1`) | Bearer `whsbx1`, ≤ 15 min, verified against active provider key; redacted in logs. | `verify_sandbox` exists (`src/control/enroll.rs:246-264`), `FLEET_SECRET_PREFIXES` redacts `whsbx1.` (`src/runtime/mod.rs:171`). `worker_api::authenticate` (`src/control/worker_api.rs:202, 231`) is host-only until M5-A. **Gap:** 5-min skew allowance at `enroll.rs:260-262` lets a 15-min token live 20 min (§2.2). | **OK with M5-A + TTL fix** |
| Code in | `CodeSource::Bundle` only for `TrustClass::Sandbox`; no local clone cache assumed. | `prepare_choice` uses `LocalClone` only for `TrustClass::Owner` (`src/control/dispatch.rs:1763`); sandboxes always get `Bundle` (`:1768-1773`). | **OK** |
| Code out | `ReturnBundle` uploaded to blob route; published only by control plane. | `PUT /worker/v1/blobs/{digest}` + chunked upload up to 1 GiB (`src/control/worker_api.rs:524-536, 1064-1065`); publisher pushes from bare clone (`src/control/publisher/push.rs:825, 1044`). | **OK** |
| Workspace modes | `Folder` refused for sandbox trust. | `grant_and_caps` requires `TrustClass::Owner` for `Folder` (`src/scheduler/mod.rs:484`); `eligible_pool` forces `folder = false` (`:749`). | **OK** |
| Activation | `DeliveryGate` with Rex `idempotency_key` and volume journal. | `idempotency_key` wired (`src/worker/rex.rs:631, 1130-1158`). **Gap:** `worker_api::FEATURES` (`src/control/worker_api.rs:72`) omits `"activation.delivery_gate"` and `wire::feature_minor` (`src/execution/wire.rs:31`) classifies it as minor 1. | **OK with 2-line feature fix** |
| Journal | Lives on sandbox PVC across pauses; deleted volume reconciles by proof. | `src/worker/journal.rs:27-65` defines the SQLite journal schema; `SandboxGone` exists in `EventBody` (`docs/fleet-v2.md` §3.13); M5-A wires `SandboxGone` admission. | **OK with M5-A** |
| Suspend | `AttemptPhase::Suspended`, observation `suspended`, `Wake`. | Edges A16, A17, A17w exist (`src/execution/transition.rs:660-662`), `RunStatus::Suspended` (`:1207`). M5-A wires `SandboxSuspended` and `Wake` emission. | **OK with M5-A** |
| `wh` inside | Run token by bearer on `/agent/v1/*`, direct from sandbox. | `owner_only` bypasses `/agent/v1/*` (`src/server.rs:263`); `agent_api::check` allows bearer-only for `w.kind == "sandbox"` (`src/control/agent_api.rs:250-251`); `POST /agent/v1/hook` is sandbox-only (`:896-903`). **Note:** auto-renewal on use requires `via.is_some()` (`:254`), so `deckhand` must renew live run tokens via `/worker/v1/tokens/claim` before the 12 h TTL (`:48`). | **OK with renewal note** |
| Capabilities | `os: linux`, `ephemeral: true`, `RuntimeCap` for Rex. | `Capabilities` and `RuntimeCap` types support all fields (`src/execution/worker.rs:73-124`). | **OK** |
| Readiness classifier | `deckhand`'s `classify` is the contract's classifier. | `src/worker/readiness.rs:18-70` ports `yard/poc/deckhand/src/main.rs:113-151` verbatim, with matching unit tests (`readiness.rs:73-120`). | **OK** |

### 3.2 Walk of §30.2 (M3 and M4 additions)

| Contract | Pod's view | Code at `67b4136` | Verdict |
| --- | --- | --- | --- |
| Scheduler (§18) | Elastic rows, `bundles` only, no local clone or folder, `auto` never places onto a pool. | `eligible_pool` (`src/scheduler/mod.rs:733-789`) enforces bundles-only (`:749-751`). `Planner` (`:874-1008`) and `commit_plan` (`src/control/dispatch.rs:1476`) defer `Destination::Pool` to M5-A. **Gap:** `workers_of` (`src/control/dispatch.rs:814`) loads all non-revoked `exec_workers` including `kind = 'sandbox'`, and `grant_and_caps` (`src/scheduler/mod.rs:468`) lets `Placement::Auto` match any worker in `snap.workers`. M5-A must exclude `WorkerKind::Sandbox` from `Auto` and host pools. | **OK with M5-A + auto guard** |
| A3w (§18.8) | Quiet provider's unbound offer is withdrawn and `ReleaseOffer` waits; `Suspended` is never withdrawn. | Transition row A3w (`src/execution/transition.rs:711`) excludes `Suspended`. `dispatch::withdraw_with` (`src/control/dispatch.rs:1057-1059, 1147`) queries `kind IN ('remote', 'embedded')` and pushes `ReleaseOffer` to `worker_principal`; M5-A extends it to quiet providers. | **OK with M5-A** |
| Change feed (§21) | Owner-only; a sandbox never reads it. | `/api/v1/snapshot` and `/api/v1/changes` (`src/control/changes.rs:86-88`) sit behind `owner_only` (`src/server.rs:251, 263`). `exec_changes_provider` triggers exist (`src/control/store.rs:520-528`); `changes.rs:61, 432-434` defer `provider` and provider pools to M5-A. | **OK with M5-A** |
| rex-rs (§22) | `deckhand` already uses `rex-rs = "0.1.1"`; `idempotency_key` alongside volume journal. | `Cargo.toml:40` pins `rex-rs = "=0.1.1"` (matching `yard/poc/deckhand/Cargo.toml:13`). `KEYS_WIRED = true` (`src/worker/rex.rs:631`); `idempotency_key` wired (`src/worker/commands.rs:440`, `src/worker/rex.rs:937, 1130-1158`). Default `execution.rex` on Macs stays `"cli"` until hardware qualification (`src/settings/registry.rs:3802`). | **OK** |
| Admission (§20) | Provider and sandbox registers share the 8-concurrent semaphore. | `MAX_REGISTERS = 8` (`src/control/worker_api.rs:68, 579, 1204`); `register_wait` caps at 2.0 to 2.5 s (`:1052-1054`); `uploads` semaphore is 8 globally and 2 per worker (`:581, 650`). Run admission (`src/control/admission.rs:45-97`) limits submits, not wakes. **Sized in §3.4:** works up to ~50 to 100 active sandboxes; hundreds waking at once need Yard step 4's merged stream. | **OK up to ~100 pods; merged stream past that (§3.4)** |
| Effects (§25) | Zero credentials in pods; Studio publisher alone pushes and calls GitHub. | `control::publisher` owns bare clones, fixed-path `git`/`gh`, and `<WH_STATE>/publisher/gh` (`src/control/publisher/mod.rs:179-229`, `push.rs:77-370, 574-618`). `Launch.unset` strips tokens (`src/review/v2.rs:44`, `src/build/agents.rs:14-27`). | **OK** |
| Checkpoints (§26.5) | Lineage lives on sandbox PVC; pause keeps it; deletion moves via last verified checkpoint. | `checkpoints::verify` (`src/control/checkpoints.rs:98`), `lineages::move_lineage` (`src/control/lineages.rs:399`), `pack_ustar` / `tree_digest` (`src/execution/workspace.rs:117, 155`). **Gap for Phase 2:** `lineages::auto_move` (`src/control/lineages.rs:755-770`) treats a paused sandbox as unreachable after 30 min, and `rows_1_to_11` (`src/scheduler/mod.rs:582`) marks it `worker_unreachable` instead of triggering `Wake` (§2.3). | **OK with Phase 2 wake fix** |
| Results and checks (§26.6, §26.7) | `deckhand` watches markers and runs checks inside its sandbox; checks stay `reported` until repeated. | `control::results::admit` (`src/control/results.rs:104`), `control::checks::take` (`src/control/checks.rs:266`) writes `check-report` (`:220`), `evidence.rs:937` marks it `said`, `checks::passed_at` (`src/checks.rs:858`) ignores reports. | **OK** |
| The repeat runner (§26.7, M4r1-S14) | Repeating sandboxed builder code on Studio runs under Jordan's macOS user (`HOME` kept, keychain reachable). | `checks::repeat_with_run` (`src/checks.rs:690-799`) executes repo check commands through `checks::walled` (`src/checks.rs:154-194`), which preserves `HOME` (`:158`) and runs as the Studio user. **Settled in §3.3.** | **Open → Settled (§3.3)** |
| Rotation (§19.4) | Sandboxes never rotate; fresh `whsbx1` per refresh, new `receipt_key` on recreation. | `enroll::invite` and `rotate` (`src/control/enroll.rs:507-515, 735-792`) are host-only. Recreated sandboxes deliver a fresh `receipt_key` in `CapacityReserved` (§10.3 S5). | **OK** |
| Fairness (§18.6) | Pool is one candidate; `max_preparing` bounds fan-out into a pool. | `Planner` (`src/scheduler/mod.rs:927-979`) enforces per-flow fairness and aging; `eligible_pool` (`:782`) enforces `max_preparing` (default 4). M5-A adds pools into `Planner`'s loop. | **OK with M5-A** |

### 3.3 Settling open item M4r1-S14: the credential-free repeat runner

**Conclusion:** Repeat sandboxed Linux Build checks in a **dedicated, credential-free verifier sandbox in Yard** (Option 2), never under Studio's current `checks::walled` runner (`src/checks.rs:154-194`). Refuse automatic Studio repeat for any lineage whose last writer had `TrustClass::Sandbox`.

**Why today's repeat runner cannot run sandboxed builder code:**
`checks::repeat_with_run` (`src/checks.rs:690-799`) clones the repo (`:773`), fetches the verified bundle (`:780`), checks out `head` (`:786`), and runs every check command behind `checks::walled` (`:154-194`). `checks::walled` clears tokens from the environment (`GH_TOKEN`, `GITHUB_TOKEN`, `GH_CONFIG_DIR`), but it preserves `HOME` (`:158`) and executes as Jordan's own macOS uid on the Studio. That uid owns the macOS login keychain (where `gh` keeps the publisher's GitHub OAuth token, V21), `<WH_STATE>/publisher/gh`, `~/.ssh`, and the `wh` binary. Any hostile `build.rs`, `Cargo.toml` test, or `npm test` script committed by a compromised sandboxed agent can ignore the environment variables and query `security find-generic-password` or read `<WH_STATE>`.

**Options compared:**

| Aspect | Option 1: Scratch macOS user on Studio (`_whcheck`) | Option 2: Dedicated verifier sandbox in Yard (recommended) |
| --- | --- | --- |
| Keychain and `$HOME` isolation | Good: separate uid has no access to Jordan's keychain, `~/.ssh`, or `0700` `<WH_STATE>`. | Strong: separate container/gVisor kernel boundary, ephemeral PVC, zero host filesystem access. |
| Studio loopback API exposure | **Weak unless fixed:** `src/server.rs:230-235` serves the full owner HTTP API on `127.0.0.1:7500` with no per-uid check (unlike `UnixListener` at `src/peer.rs:500`). A local scratch user can call `http://127.0.0.1:7500/api/v1/effects/*/commands` with `x-wheelhouse: 1` unless loopback HTTP is disabled or authenticated. | **Strong:** Yard NetworkPolicy (`yard/poc/README.md:20`) blocks all access to Studio's owner API and arbitrary egress; the pod reaches only package registries (if allowlisted) and its own worker endpoint. |
| Credentials held | None (if provisioned cleanly). | None: no GitHub token, no SSH key, no LLM token, no `wh` run token. Runs only `CheckDef` commands pinned by `CheckDef.digest` (`src/checks.rs:38`), never an LLM. |
| Setup and maintenance | Requires root (`sysadminctl`, `sudoers` or LaunchDaemon helper) plus separate Homebrew/Cargo/Node toolchains on Studio. | Standard Yard `SandboxTemplate` (`yard:check-rust`, `yard:check-node`, proposed); scales horizontally. |
| macOS / Xcode repos | Supported natively. | Not supported on Linux Kubernetes nodes. |
| Speed | Native Apple Silicon speed. | ~1 to 2 s warm-pool claim; gVisor roughly doubles Rust compile time (`yard/poc/README.md:102, 159`), so build-heavy verifier templates can use `runc` on dedicated nodes. |

**Recommendation and contract shape (proposed for Phase 2):**
1. **Use Option 2 (a dedicated Yard verifier sandbox)** for repeating checks from sandboxed Linux builds.
2. Add a `TrustClass::Verifier` grant level (or a control-plane setting `execution.repeat_pool = "yard:check-..."`, proposed). When Build needs to witness checks for a sandbox-built commit, the control plane reserves a fresh, single-use verifier sandbox from that pool (never reusing the builder's sandbox or volume), sends the verified bundle and `RunChecks` with pinned `CheckDef.digest`s, and promotes the resulting `ChecksReported` (verified against `head`, `digest`, and verifier pool membership) to witnessed `check` entries.
3. Add a guard in `checks::repeat_with_run` (`src/checks.rs:690`) that refuses to run `checks::walled` on the Studio Mac when the lineage's `last_writer` ran on a `TrustClass::Sandbox` worker, unless a configured credential-free repeat pool handles it.
4. Keep macOS-only repos (`os:macos` / `xcode`) on owner Macs (where the owner's Mac builds and repeats them as today).

### 3.4 Sizing admission (§20): hundreds of sandboxes waking at once

**Conclusion:** Per-sandbox `register` and `exchange` connections work cleanly up to **~50 to 100 active sandboxes** with `MAX_REGISTERS = 8`. Above **~100 to 200 active sandboxes** (hundreds waking together or reconnecting after a Studio restart), **Yard step 4's provider-merged stream (§10.9, §13) is needed**, along with client-side exponential backoff on 429s.

**Exact limits at `67b4136`:**
- `MAX_REGISTERS = 8` (`src/control/worker_api.rs:68, 579, 1204`): semaphore acquired **after** `pre_check` middleware (`:1067`) has already parsed headers and verified the Ed25519 signature.
- `register_wait(refused, jitter) = 500 + 250 * refused.min(6) + 0..500` ms (`src/control/worker_api.rs:1052-1054`): caps at **2,000 to 2,500 ms** regardless of herd size.
- Per-worker rate bucket: `RATE_PER_S = 100.0`, `RATE_BURST = 400.0` (`src/control/worker_api.rs:481-482`).
- Blob upload semaphore: 8 globally (`:581`), 2 per worker (`:650`).
- Run submission limits (`src/control/admission.rs:45-97`, `execution.admission`): 20 submits/s, burst 100, 1,000 queued fleet-wide, 200 per project. These gate `submit_spec`, not sandbox wakes or registers.
- Steady-state heartbeat: each awake worker holds one long-poll `POST /worker/v1/exchange` (`max_wait_ms = 10 s`, `stale_after_ms = 30 s`, §10.8).

**Herd behavior on a Studio restart or mass wake (assuming ~10 to 20 ms per `register` SQLite commit under the hub lock, ~50 to 80 commits/s effective throughput):**

| Awake sandboxes (N) | First-second registers | Retry pressure (every 2.0 to 2.5 s) | Convergence time | Steady-state long-polls | Assessment |
| --- | --- | --- | --- | --- | --- |
| 20 | 8 admitted, 12 get 429 | 12 retries in 500 ms window (~24 req/s) | ~2.5 s | 20 conns (~2 idle req/s) | Comfortable. |
| 50 | 8 admitted, 42 get 429 | 42 retries in 500 ms (~84 req/s); most fit in wave 2 | ~3 to 5 s | 50 conns (~5 idle req/s) | Comfortable. |
| 200 | 8 admitted, 192 get 429 | ~192 retries in 500 ms (~384 req/s); ~35 to 40 admitted per wave | ~12 to 18 s | 200 conns (~20 idle req/s) | Near `stale_after_ms` (30 s); tail risks `unreachable` churn. |
| 500 | 8 admitted, 492 get 429 | ~450+ retries every 2.25 s (~900 req/s); Ed25519 verification runs before semaphore | **30 to 45+ s** | 500 conns (~50 idle req/s) | **Breaks:** crosses `stale_after_ms` (30 s), saturates `pre_check` CPU, and holds 500 TLS streams open. |

**Why the cap at `refused.min(6)` hurts large herds:**
Because `register_wait` (`src/control/worker_api.rs:1053`) stops growing at 6 refusals/s, 500 sandboxes all wake up inside the same 500 ms jitter slice (`2,000..2,500 ms`) over and over, even though only ~25 to 40 can commit in 500 ms.

**Recommendations by scale:**
1. **Phase 1 (≤ 100 active sandboxes):** Keep per-sandbox `register` and `exchange` (what M5-A builds). Add two cheap safeguards (proposed): `deckhand` applies client-side exponential backoff with full jitter on consecutive 429s (up to 15 s), and `worker_api` scales `register_wait` or raises `MAX_REGISTERS` only if measured in P04.
2. **Scale past ~100 active sandboxes (hundreds waking together):** **Adopt Yard step 4's provider-merged stream (§10.9, §13).** The Yard controller registers **once**, claims sandbox streams on their behalf (never two senders per stream, §10.9), and batches up to 256 events per `exchange` (`Tuning.max_events`, §10.8). A 500-sandbox restart drops from 500 registers and 500 open long-polls to **1 register** and **1 exchange loop** (well inside `RATE_PER_S = 100.0`).
3. **Upload contention:** For fan-outs where many sandboxes upload `ResultReady` files or bundles at the same moment, the global 8-slot `uploads` semaphore (`src/control/worker_api.rs:581`) applies across all workers; `deckhand` must honor 429 `retry_after_ms` on `PUT /worker/v1/blobs/*` as `worker::remote` does.

---

## 4. `deckhand`'s Mapping and Protocol Additions

**Conclusion:** Every route in `yard/poc/deckhand/src/main.rs` and `repos.rs` maps directly onto Fleet v2's worker commands and events without changing Yard's core architecture. Adding minor 0 takes ~2,100 to 2,800 LOC (~2 to 3 engineer-weeks); adding minor 1 takes ~1,600 to 2,200 LOC (~1.5 to 2 engineer-weeks), split cleanly into Phase 1 (Review: ~650 to 900 LOC) and Phase 2 (Build: ~1,000 to 1,350 LOC).

### 4.1 Route-by-route mapping (`deckhand` POC → Fleet v2 worker protocol)

| `deckhand` route (`yard/poc/deckhand/src/`) | What it does today | Fleet v2 protocol equivalent | Notes and gaps |
| --- | --- | --- | --- |
| `GET /healthz` (`main.rs:241, 609`) | Calls Rex `server.status` and `server.version`. | `Register.capabilities` (`RuntimeCap { instance: host_id, boot: instance_id }`) + `ExchangeRequest` heartbeat. | Stays on `:7298` for Kubernetes readiness/liveness probes. Must watch `instance_id` changes to trigger §8.6 Rex-restart recovery. |
| `GET /v1/agents` (`main.rs:380, 610`) | Lists Rex sessions/blocks, reads `ProgramStatus` + screen, runs `classify`. | `Inventory` (`RuntimeInventory` with `PaneSeen { block, session, label, binding, correlation, state, input, prompt }`, `Coverage`, `unmanaged`) on `Register`, `ExchangeRequest` deltas, and `Inspect`. | Must report `Coverage::Partial` or `Failed` when any Rex call fails (never drop a live pane on a read error, M0 T02). |
| `GET /v1/screen` (`main.rs:417, 611`) | Tails last 30 lines of a terminal via `Terminal::tail`. | Internal input to `classify` (`InputReadiness`) and refusal evidence (last 12 non-empty lines, `main.rs:460-464`). | May stay on `:7298` for operator debugging behind gateway. |
| `GET /v1/activity` (`main.rs:260, 612`) | Reports busy/idle to `yard-controller idle` (`idle.rs:139`). | Stays on `:7298`. Drives Yard's idle pause → provider emits `SandboxSuspended` (A16). | Must NOT count `deckhand`'s own idle `exchange` long-polls as activity (`d.touch()` only on real commands; `main.rs:271` already excludes `"deckhand"` from `client.list`). |
| `POST /v1/prompt` (`main.rs:438, 613`) | Calls `wait_input`, refuses non-`Ready` with 409, runs `type_prompt`. | `Command::Deliver(Delivery)` and `Command::Answer(Answer)` → `EventBody::Delivered { delivery, disposition }`. | Add durable `wj_deliveries` intent before paste, `Uncertain` on post-paste error (§8.5), binding generation check (`Stale`), and `Answer`'s prompt-digest + nonce + TTL guards (§10.6). |
| `POST /v1/tasks` (`main.rs:478, 614`) | Creates worktree (`repos.worktree`), runs Rex `session.create` with `idempotency_key`, saves `.yard/tasks/<id>.json`, waits for `Ready`, types prompt. | Split into four commands: `Offer` → `Reserved`/`Declined`; `Prepare` (worktree + inputs) → `Prepared`/`PrepareFailed`; `Bind` (`session.create` + journal) → `Bound`/`NotCreated`/`CreateUncertain`; `Activate` (`DeliveryGate` + `then_deliver`) → `Started` + `Delivered`/`ActivationRefused`. | Replaces flat `.yard/tasks/<id>.json` with SQLite `journal.db` on the PVC; enforces one-time activation and `wj_fences` for `Cancel`. |
| `GET /v1/repos` (`main.rs:324, 615`, `repos.rs:125`) | Lists bundled repos, branches, ahead counts, worktrees. | Internal cache inspection. `WorkspaceCaps.repos` stays empty for sandboxes (`bundles: true`, `local_clone: false`, `folder: false`, §12). | Useful for local diagnostics; not sent as local clones. |
| `PUT /v1/repos/{name}` (`main.rs:329, 616`, `repos.rs:76-93`) | Streams bundle to disk, runs `git bundle list-heads`, clones or fetches `origin`, writes `.claude.json` trust (`repos.rs:44-60`). | `Prepare { source: Some(CodeSource::Bundle { digest, bytes, refs, base }) }` fetching `GET /worker/v1/blobs/{digest}?attempt=<run>.<n>`. | Must verify SHA-256 against `digest`, run `git bundle verify` (stronger than `list-heads`), support thin bundles (`base: Some(oid)` → `revision_unavailable` if missing, §26.4), support HTTP `Range` above 25 MiB, and keep `repos::trust` for Claude Code worktrees. |
| `GET /v1/repos/{name}/bundle` (`main.rs:365, 617`, `repos.rs:145-175`) | Exports commits ahead of `origin/*` as a git bundle (409 when none). | `ReturnBundle` upload via `PUT /worker/v1/blobs/{digest}?attempt=<run>.<n>&purpose=return_bundle` (16 MiB chunks past 25 MiB, up to 1 GiB), named in `ResultReady.bundle` or `Ended` receipt `outputs`. | Change ref range from `--not --remotes=origin` to explicit `base..HEAD` with `refs/heads/wh/<docket>` as §26.5 requires. |

### 4.2 Additions for protocol minor 0 (agents)

Sizes are grounded in Wheelhouse's own worker modules at `67b4136` (`src/worker/journal.rs` is 1,440 LOC, `remote.rs` 1,503 LOC, `commands.rs` 928 LOC, `recover.rs` 647 LOC, `deliver.rs` 402 LOC, all including tests). `deckhand` needs a smaller subset because it handles one control plane, one Rex socket, bundles only, and `DeliveryGate` only (no wrapper binary, no dual-hub laptop partition, no CLI Rex fallback, no key rotation).

| Component | What `deckhand` adds | Rough size |
| --- | --- | --- |
| 1. Shared wire types (`wh-execution`, proposed) | Extract `src/execution/` into a shared workspace/path crate; import wire, ID, state, and receipt types in `deckhand`. | ~200 LOC glue (0.5 day) |
| 2. Durable volume journal (`journal.db`) | SQLite database on PVC (`/home/agent/.yard/journal.db`, `0600`, WAL) with `wj_meta`, `wj_commands`, `wj_fences`, `wj_reservations`, `wj_launches`, `wj_activations`, `wj_deliveries`, `wj_events` (subset of `src/worker/journal.rs:27-65`). Replaces `.yard/tasks/*.json`. | ~400 to 600 LOC (2 to 3 days) |
| 3. Control-plane client and exchange loop | `reqwest` HTTPS client; `whsbx1` loader/refresher (Option (b) SA exchange or Option (a) file read); Ed25519 verification of `Welcome.signature` and `x-wh-control-sig` against pinned control key; `Register` + long-poll `ExchangeRequest`; lane ordering (`Control`, `Input`, `Run`, `Telemetry`); `cmd_seq` acking; per-stream event replay; 429 backoff with jitter. | ~500 to 700 LOC (3 to 4 days) |
| 4. Commands and `DeliveryGate` activation | Handlers for `Offer`, `Prepare` (blob `GET` + SHA-256 + `git bundle verify` + isolated/blind worktree + `repos::trust`), `Bind` (Rex `session.create` with `idempotency_key` + `Launch.unset`), `Activate` (`DeliveryGate`: consume activation once, start/deliver initial prompt, claim run token), `Deliver`, `Answer` (prompt digest + nonce + TTL), `Inspect`, `Cancel` (fence + stop/close), `ReleaseOffer`, `Drain`/`Undrain`, `Revoke`, `Settle`. | ~600 to 800 LOC (4 to 5 days) |
| 5. Inventory, recovery, receipts, and run tokens | Map `rex-rs` sessions/blocks/process/status into `RuntimeInventory` with exact `Coverage`; delta tracking (`base` revision + `snapshot_wanted`); boot and Rex-restart reconciliation (§8.6); DSSE `Ended` receipt signing using `receipt.seed`; `POST /worker/v1/tokens/claim`, writing `WH_RUN_TOKEN_FILE` (`0600`), and periodic renewal before 12 h expiry (§3.1). | ~400 to 500 LOC (2 to 3 days) |
| **Total minor 0** | Agents in sandboxes end to end (`activation.delivery_gate`). | **~2,100 to 2,800 LOC (~2 to 3 engineer-weeks)** |

### 4.3 Additions for protocol minor 1 (Review and Build, §28.1)

Each minor-1 feature is negotiated independently (`Command::feature()`, `EventBody::feature()`, V19), so `deckhand` can ship Review (Stage 1) before Build (Stage 2). Sizes are grounded in `src/worker/results.rs` (414 LOC), `src/worker/checkpoint.rs` (642 LOC), and `src/worker/checks.rs` (866 LOC).

| Stage | Feature (§28.1) | What `deckhand` adds | Rough size |
| --- | --- | --- | --- |
| **Stage 1 (Review + isolated checkers)** | `inputs.v1` | Fetch `Prepare.inputs` blobs (`GET /worker/v1/blobs/{digest}`), verify SHA-256, validate `purpose` (`src/worker/workspace.rs:65`) and filename (no `/`, no `..`, ≤ 128 B), write beneath `<workspace>/.tmp/inputs/<purpose>/<name>` using `openat2` (`RESOLVE_BENEATH \| RESOLVE_NO_SYMLINKS`, `src/worker/safe_fs.rs:61-63`). | ~150 to 250 LOC (1 day) |
| **Stage 1** | `results.v1` | Poll `Activate.results` markers every 2 s (`src/worker/results.rs:29`), perform 2 s stable double-read (`:32`), persist versions in `wj_results`, upload files (`PUT ...?purpose=result`) and optional `ReturnBundle`, emit `EventBody::ResultReady` before `Ended`. | ~300 to 400 LOC (2 days) |
| **Stage 1** | `refresh.v1` | Handle `Command::Refresh`: download `CodeSource::Bundle` (thin or full), fetch into `refs/wh/round-head` without touching the working tree, emit `EventBody::Refreshed { head }`. | ~100 to 150 LOC (0.5 to 1 day) |
| **Stage 1** | `finish.v1` | Handle `Command::Finish { attempt, generation }`: verify binding and generation, run final marker check, close pane, emit `Ended` with reason `finished`. | ~80 to 120 LOC (0.5 day) |
| **Stage 1 subtotal** | Review (blind reviewers + checker) and Build pre-reviewers | Unlocks elastic Review fan-out with no repeat-runner blocker. | **~650 to 900 LOC (~4 to 5 engineer-days)** |
| **Stage 2 (Build writable lineages)** | `lineages.v1` | Store writable worktrees by `<lineage>/<generation>` on PVC (`~/work/lineages/<lineage>/<generation>`), keep worktree across attempts (`WorkspaceDisposition::Kept`), handle `Command::ReleaseLineage { lineage, generation }` removing only that generation. | ~150 to 200 LOC (1 day) |
| **Stage 2** | `checkpoints.v1` | Cut checkpoint at builder end: thin bundle `base..HEAD` (`purpose=return_bundle`), worktree diff + untracked files + exclusions (`ignored`, `oversized`, `symlink_outside`, `lfs`, `submodule`, `hard_link`, `special_file`, `unsafe_path`), pack reproducible POSIX ustar tar and compute `tree_digest` using `wh-execution`'s shared `pack_ustar` / `tree_digest` (`src/execution/workspace.rs:117, 155`), chunked `PUT` up to 1 GiB, emit `CheckpointReady`; restore `Prepare.checkpoint` and verify `Prepared.tree`. | ~450 to 600 LOC (3 to 4 days) |
| **Stage 2** | `checks.v1` | Handle `Command::RunChecks`: make isolated `git clone --shared --no-checkout` scratch clone at `head` (`src/worker/checks.rs:4-13`), run each `CheckDef` behind walled env and timeout, keep 4 MiB ring tail, upload `purpose=check_output`, emit `ChecksReported` on `Stream::Principal`, track pending checks in `wj_meta` to emit `refused: new_boot` on crash. | ~400 to 550 LOC (2 to 3 days) |
| **Stage 2 subtotal** | Build writable lineages (gates on §3.3 repeat runner + §2.3 paused-lineage wake) | Full Build parity in sandboxes. | **~1,000 to 1,350 LOC (~6 to 8 engineer-days)** |
| **Total minor 1** | All seven minor-1 features | | **~1,650 to 2,250 LOC (~1.5 to 2 engineer-weeks)** |

---

## 5. Summary of Pre-Build Action Items

Before starting a Kubernetes worker build (after Jordan decides §1):

1. **In Wheelhouse (small contract cleanups found at `67b4136`):**
   - Exclude `WorkerKind::Sandbox` from `Placement::Auto` and host pools (`src/scheduler/mod.rs:468`, `src/control/dispatch.rs:814`); M5-A should land this with the provider path.
   - Add `"activation.delivery_gate"` to `worker_api::FEATURES` (`src/control/worker_api.rs:72`) and treat it as minor 0 in `wire::feature_minor` (`src/execution/wire.rs:31`).
   - Tighten `verify_sandbox` skew allowance (`src/control/enroll.rs:260-262`) or require ≤ 10-minute `whsbx1` TTLs so passive expiry stays strictly ≤ 15 minutes.
   - Extract `src/execution/` into a shared pure crate (`wh-execution`, proposed) for `deckhand` and `yard-controller`.
   - For Phase 2 (Build in sandboxes): guard `checks::repeat_with_run` (`src/checks.rs:690`) against `TrustClass::Sandbox` lineages, add the verifier repeat pool (`§3.3`), and handle waking paused sandboxes in the scheduler and `lineages::auto_move` (`src/control/lineages.rs:755-770`).
2. **In Yard (once §1 is approved):**
   - Add `yard-controller provider` (enrolls once, advertises `PoolOffer`s, serves `ReserveCapacity` / `CapacityQueued` / `CapacityReserved` / `Wake` / `ReleaseSandbox`, and exchanges projected SA JWTs for `whsbx1`).
   - Put `yard-gw` on the tailnet as the single `tag:yard-gateway` node forwarding to Studio's `.ts.net` tailnet listener.
   - Implement minor 0 + minor 1 Stage 1 (`inputs.v1`, `results.v1`, `refresh.v1`, `finish.v1`) in `deckhand` for blind reviewers and checkers first.
   - Add Yard step 4's provider-merged stream only when active sandbox concurrency approaches ~100 pods.
