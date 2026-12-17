# Fleet v2 M5 Design: Headless Enrollment and Ephemeral Workers

**Status:** Written design for S-30 M5 (`docs/fleet-v2.md` §30.1 to §30.4, row M5-D in §30.5; round 2, incorporating V25). Audited against commit `67b4136` (`feat/fleet-v2`) and the Yard POC (`yard/poc/`).

**Scope:** This document hands Jordan the five decisions needed before any Kubernetes worker build starts (§1), settles the architecture for every part in §30.1 (§2), re-walks the §12 and §30.2 contract tables against the code at `67b4136` (§3), and maps Yard's `deckhand` onto protocol minor 0 and minor 1 (§4). Package M5-A builds and proves the control-plane provider path beside this design on stand-ins (`scripts/fake-yard` and `control::sim`, §30.5 V24). Nothing here builds `deckhand`, a Kubernetes Secret controller, or a Linux `wh` binary. Anything not yet in `67b4136` is marked **proposed**.

---

## 1. Decisions for Jordan (§30.4)

Five choices gate a Kubernetes worker build. None changes how Wheelhouse works on the two Macs today, though this design proposes specific contract amendments for sandboxes: **V25** (15-minute credential ceiling and provider revocation in §2.2, landing with M5-A), workload identity replacing the per-sandbox Secret channel (§2.2), and, if chosen in §1.4, amending the check-witness rule so a Yard verifier sandbox can open Build gates.

**Plain-English terms used below:**
- **Control plane (Studio):** The Mac Studio running Wheelhouse, owning dockets, scheduling, and all GitHub writes.
- **Worker (`deckhand` or `wh`):** The process beside Rex that starts agents, watches them, and reports back to the Studio.
- **Provider (`yard-controller`):** The cluster service that creates, pauses, wakes, and deletes Kubernetes sandboxes on request.
- **Blind reviewer vs writable Build:** A blind reviewer reads a pull request in a disposable copy and never pushes code; a writable Build edits a branch over several rounds and must pass witnessed checks before pushing.
- **Witnessed check:** A test or build run executed by a trusted runner, required before Wheelhouse opens a pull request or pushes.

| # | Question | Recommendation | Why it matters (money, risk, time) |
| --- | --- | --- | --- |
| 1 | `deckhand` as worker + Linux `wh` client, or Linux `wh` as worker too? | **`deckhand` as worker + Linux `wh` client**; share wire/signing types in one crate. | Keeps one process per pod (no two supervisors on Rex), but costs ~3 to 5 weeks to implement and maintain a second worker protocol in Yard. |
| 2 | Who owns the Yard provider? | **Yard (`yard-controller`)** owns the provider subcommand. | Keeps Kubernetes API and sandbox lifecycle code in one repo (~1 week); avoids maintaining a second Kubernetes client binary in Wheelhouse. |
| 3 | Tailnet per pod, or Yard's gateway? | **Yard's gateway** as one tailnet node, forwarding TLS untouched (layer 4). | Eliminates per-pod Tailscale keys and device churn without letting the gateway read sandbox bearer tokens. |
| 4 | Blind reviewers first, or writable Builds too (plus where checks are witnessed)? | **Blind reviewers and checkers first**; keep writable Builds on Macs until Jordan picks where checks are witnessed. | Cuts initial `deckhand` work in half (~4 to 5 days for Review) and avoids running untrusted sandbox build code on the Studio Mac or weakening the witness rule right away. |
| 5 | What is the cost guard? | **Concurrency + timeout caps on both sides** (concrete defaults in §1.5), with optional daily spend cap. | Bounds both cloud pods and model seats; explicitly names the two remaining exposures (tokens per session and kept disks). |

### 1.1 In-pod worker: `deckhand` plus a Linux `wh` client, or `wh` on Linux as worker too

Inside any sandbox pod, the agent itself runs the `wh` CLI (`wh brief`, `wh send`, `wh recall`, `wh note`, `wh attach`, `wh check`, `wh hook`) using its per-run token. That means a **Linux `wh` client** (or a small replacement CLI shipped by `deckhand`) is needed under **both** options, along with Linux CI. The real choice is what runs the **worker** protocol inside the pod:

- **Option A: `deckhand` as the in-pod worker, plus a Linux `wh` client (recommended).** Extract Wheelhouse's wire types and signing code into a small shared Rust crate. `deckhand` (currently 936 lines) adds the worker protocol client and stays the sole supervisor beside Rex, serving Yard's idle controller too. Build a slim Linux `wh` client for the agent inside the pod.
- **Option B: Run `wh worker serve` (proposed) on Linux as the in-pod worker (which also provides the Linux `wh` client).** Gate macOS-only parts of `wh` (LaunchAgents, desktop notifications, local embeddings), add Linux CI, and reuse Wheelhouse's existing worker implementation (~19,300 lines with tests, ~13,900 lines without tests).

**Cost and trade-off of each:**
- **Option A's real cost:** Building and maintaining a **second implementation** of the worker protocol in the Yard repository: durable journal, crash recovery, safe prompt delivery, receipts, checkpoints, and checks (~2,800 to 4,000 new lines for basic agents, plus ~1,630 to 2,270 lines for Review and Build, §4.2 to §4.3). Every future protocol minor version must be implemented in both repositories, kept in agreement by running Wheelhouse's protocol contract fixtures and worker end-to-end suites against `deckhand`. Both options also pay the cost of building and testing a Linux `wh` client (or an agent CLI in `deckhand`).
- **Option B's real cost:** Extracting a clean worker-only build of `wh` on Linux (~1 to 2 weeks of feature-gating and Linux CI), plus either teaching `wh` to serve Yard's idle-activity check or running `deckhand` beside `wh` (which puts two supervisors on one Rex socket, risking conflicting reads and duplicate actions).
- **What Option A gives up:** Reusing Wheelhouse's 13,900-line tested Mac worker.
- **If undecided now:** No sandbox worker code starts; M5-A's stand-in provider and Macs keep working unchanged.

**Recommendation: Option A (`deckhand` as the worker, plus a Linux `wh` client).** One supervisor owns the pod's Rex socket, idle reporting, and Wheelhouse link, avoiding dual-driver bugs inside the pod. Keep the two protocol implementations aligned through the shared types/signing crate and shared contract tests.

### 1.2 Who owns the Yard provider

The Fleet v2 contract already sets the provider's shape: an enrolled cluster service speaking the worker HTTP protocol (`register` and `exchange`) with namespace-scoped Kubernetes RBAC on `agent-sandbox` objects. The open choice is which repository and binary owns that service:

- **Option A: A subcommand of `yard-controller` (`yard-controller provider`, proposed, recommended).** Lives in the Yard repository beside `idle` and `gateway` (`yard-controller` is 611 lines today), reusing Yard's existing `Sandboxes` Kubernetes helper. Rough estimate: ~600 to 1,000 new lines (~1 week).
- **Option B: A Wheelhouse-maintained provider binary (`wh-yard-provider`, proposed) deployed in the cluster.** Lives in the Wheelhouse repository, reusing M5-A's provider protocol client directly, and calls the Kubernetes API using namespace-scoped RBAC.

**Cost and trade-off of each:**
- Option A keeps all Kubernetes CRD and `agent-sandbox` details inside Yard so CRD upgrades touch one repo; Yard imports Wheelhouse's shared wire/signing crate.
- Option B keeps protocol upgrades inside Wheelhouse, but splits Kubernetes `agent-sandbox` logic across two repos (`idle` and `gateway` in Yard, `provider` in Wheelhouse).
- **If undecided now:** Yard's cluster controller does not connect to Wheelhouse; only M5-A's stand-in provider runs in tests.

**Recommendation: Option A (`yard-controller` owns the provider).** One repository owns every Kubernetes call.

### 1.3 The gateway: every pod on the tailnet, or Yard's gateway as one tailnet node

- **Option A: Put each sandbox pod on the tailnet.** Every pod gets a single-use Tailscale auth key and joins as its own tagged node. Traffic between the pod and the Studio stays inside WireGuard end to end.
- **Option B: Yard's gateway (`yard-gw`) is the single tailnet node, forwarding at layer 4 (SNI passthrough, recommended).** `yard-gw` joins the tailnet once as `tag:yard-gateway` with a Tailscale ACL allowing HTTPS only to the Studio's tailnet port. Adding outbound forwarding to Studio is a new role for `yard-gw` (today it proxies inbound traffic into sandboxes). Because `yard-gw` forwards TCP/TLS without terminating TLS, the pod's HTTPS session terminates directly at the Studio's `.ts.net` certificate.

**Cost and trade-off of each:**
- Option A requires per-pod Tailscale key minting, creates tailnet device churn on every pause/resume, and forces pod traffic over relayed Tailscale connections through Yard's egress proxy.
- Option B needs one tailnet node and zero per-pod Tailscale keys. Importantly, **layer-4 SNI passthrough matters for security**: while the Studio signs its replies *to* workers, inbound sandbox requests authenticate with bearer tokens (sandbox credentials and 12-hour agent run tokens). If `yard-gw` terminated TLS instead of passing it through, `yard-gw` could read and replay those bearer tokens; with layer-4 passthrough, bearers stay encrypted end to end between the pod and the Studio, and the Studio's `.ts.net` hostname check passes automatically. On the Studio, the tailnet owner check refuses any tagged node everything except worker and agent routes.
- **If undecided now:** Pods have no network path to the Studio; stand-ins continue over loopback HTTP.

**Recommendation: Option B (`yard-gw` as the single tailnet node with layer-4 TLS passthrough).**

### 1.4 Workloads first: blind reviewers only, or writable Builds too (and where checks are witnessed)

Running Review in sandboxes is straightforward: blind reviewers and checkers read a disposable copy of a pull request, upload review files, and never push code or trigger checks on the Studio.

Running **writable Builds** in sandboxes raises a harder **trust decision**: under today's contract, a worker's check report never opens a Build gate; the Studio repeats checks itself to witness them. Today's Studio repeat runner executes repository test code as Jordan's own macOS user, with `$HOME` intact and access to the macOS login keychain (where `gh` keeps the GitHub push token) and Studio's local HTTP port. Repeating code written by a sandboxed builder there breaks sandbox containment.

Three options exist for writable Builds and check witnessing:

| Option | Where Build runs | Where checks are witnessed | Trust and contract impact | Cost and trade-off |
| --- | --- | --- | --- | --- |
| **1. Keep writable Builds on Macs (recommended for Phase 1)** | Macs only; sandboxes run blind reviewers and checkers only. | Studio Mac (as today). | **No contract change.** Studio never runs untrusted sandbox build code. | Ships elastic Review fan-out fast (~4 to 5 days of minor-1 `deckhand` work); gives up elastic Linux Build capacity for now. |
| **2. Sandboxed Builds + isolated Studio repeat runner** | Yard sandboxes. | Studio Mac under a separate scratch user (or macOS `sandbox-exec` + disabled/authenticated local HTTP). | **No contract change.** Trust stays on Jordan's Mac. | Needs macOS user/sandbox setup and separate toolchains on Studio; residual risk of local macOS kernel/loopback escape; works for macOS/Xcode checks too. |
| **3. Sandboxed Builds + Yard verifier sandbox** | Yard sandboxes. | A fresh, credential-free verifier sandbox in Yard (no LLM, no tokens, pinned check commands). | **Amends the witness contract (§26.7, §12 item 4).** Yard (the same cluster/provider that ran the builder) becomes a check witness; a compromised provider or cluster could witness its own builder's checks. | Strongest OS/network isolation from the Studio Mac and scales horizontally on Linux; requires trusting the cluster boundary and cannot run macOS/Xcode checks. |

- **If undecided now:** Phase 1 can still ship blind reviewers and checkers in sandboxes; writable Builds stay on owner Macs.

**Recommendation:** Ship **Option 1 first** (blind reviewers and isolated checkers in sandboxes, writable Builds on Macs). When Jordan wants writable Linux Builds in sandboxes (Phase 2), choose explicitly between **Option 2** (keep check witnessing on the Studio with a locked-down scratch user or `sandbox-exec`) and **Option 3** (amend §26.7 to trust a separate credential-free Yard verifier pool).

### 1.5 The cost guard

Two real approaches bound cloud compute and model spend:

- **Option A: Layered concurrency and timeout guards on both sides (recommended baseline).**
  - **Explicit opt-in only:** automatic placement never chooses a provider pool or an active sandbox worker; only an explicit pool target spends cloud compute.
  - **Finite pool ceiling (proposed):** require every pool offer to carry a finite maximum (refuse unlimited offers), plus a per-pool burst cap of 4 preparing runs at once.
  - **Fleet-wide model permits:** cap concurrent model sessions across Macs and sandboxes combined (paused sandboxes keep their permits so waking them cannot breach the cap).
  - **Provider queue and idle backstops:** Yard pauses idle sandboxes automatically, expires queued capacity requests that wait too long, and enforces a Kubernetes namespace quota on pods, CPU, memory, and storage.
- **Option B: Option A plus a hard daily budget.** Add a daily cap on sandbox-hours in Yard and a daily dollar/token cap on the per-sandbox LLM gateway.

**Recommended starting defaults for Jordan to approve:**
- Pool maximum: **10 concurrent sandboxes** per template (`yard:rex-claude`).
- Account permits: **6 concurrent Claude sessions**, **2 concurrent Codex sessions** across the whole fleet.
- Idle auto-pause: **15 minutes** (`yard.dev/idle-after`).
- Provider queue timeout: **10 minutes** before declining an unfulfilled capacity request.
- Cluster namespace quota: pods/CPU/memory matching pool maxima plus warm spares, plus a PVC storage cap.

**Remaining exposure under Option A (why Option B exists):**
1. **Model spend per session:** Permits cap *concurrency*, not tokens. One runaway agent loop inside one seat can spend heavily unless the LLM gateway enforces a per-sandbox or daily token/dollar budget.
2. **Kept disks after finished runs:** While a paused attempt holds its pool count, a finished sandbox whose volume is kept for inspection releases its pool count and needs a cluster PVC quota or volume expiry TTL.

- **If undecided now:** No production pool is registered; M5-A stand-ins use small test caps.

**Recommendation: Start with Option A using the defaults above, and add the LLM gateway token/dollar cap from Option B before running unattended Review fan-outs.**

---

## 2. Architecture by Part (§30.1)

Each subsection states its conclusion first, cites what `docs/fleet-v2.md` and `67b4136` already decide, notes where M5-A's stand-ins prove the control-plane half (§30.5), and settles open design questions.

### 2.1 Providers

**Conclusion:** A provider is one enrolled principal (`kind: "provider"`) speaking the signed worker transport (`x-wh-provider`), advertising templates as `PoolOffer`s, and reporting unpromised cluster capacity as `CapacityQueued`. M5-A proves the control-plane side end to end against `scripts/fake-yard` and `control::sim` (e2e suite `providers`, §30.5 V24).

**Already decided:**
- **Enrollment:** One-time human enrollment with `wh workers invite yard --provider` (`docs/fleet-v2.md` §10.3, §30.5). The `exec_providers` table (`src/control/store.rs:59-73`) and its change-feed triggers (`src/control/store.rs:520-528`) exist at `67b4136`. `EnrollKind::Provider` exists in `src/control/enroll.rs:69` (refused at `src/control/enroll.rs:478, 581` until M5-A enables it).
- **Grant:** A provider's `Grant` names which of its offered pools (`grant.pools`), projects (`grant.projects`), and roles (`grant.roles`) the control plane may use (§19.1, §19.2). `PoolView` already reads `exec_providers.pools` via `provider_pools` (`src/control/views.rs:288-308`).
- **Lifecycle commands:** `ReserveCapacity`, `Wake`, `ReleaseSandbox`, and `ReleaseOffer` exist in `src/execution/wire.rs` (§3.13, §10.9).

**How unpromised capacity works (Kueue, warm pools, autoscaling):**
1. The control plane commits A1 (`Offered`) and queues `ReserveCapacity { offer, pool, affinity_key, resources, ttl_ms }` on the provider's outbox.
2. When Yard binds a warm spare or wakes a paused sandbox immediately (under ~1 s in `yard/poc/README.md:92, 100`), it emits `CapacityReserved { offer, sandbox, worker, receipt_key }` directly, committing A2 (`Reserved`).
3. When no warm spare is free, Kueue holds the workload, or the cluster autoscaler must add a node, Yard cannot promise a start time. Instead of declining or letting the 30 s `offer_ttl_ms` expire, Yard emits `CapacityQueued { offer, position }` on its provider stream and repeats it every 15 s (half of `offer_ttl_ms`) while queued.
4. Each `CapacityQueued` renews the offer's TTL on the control plane, keeps the attempt in `Offered` with observation `unknown { provider_queued }`, and sets `Stage::Provider` (`src/execution/placement.rs:45`) so clients explain why the run waits without withdrawing it.
5. If Kueue rejects the workload, quota is exhausted, or the wait exceeds the provider's queue timeout (recommended default: 10 min, proposed), Yard emits `CapacityDeclined { offer, reason: no_capacity | quota_exceeded }`, ending the attempt `not_started` (A3) and requeuing the run.
6. If the provider stops exchanging for `stale_after_ms + withdraw_after_ms` (or misses V18's `offer_unacked_after`), A3w withdraws the unbound attempt and rewrites or queues `ReleaseOffer { offer, attempt }` (§18.8).

### 2.2 Headless enrollment and 15-minute revocation (V25)

**Conclusion:** Pick **Option (b): Kubernetes projected ServiceAccount JWT exchanged at `yard-controller` for a `whsbx1` bearer** on production clusters (amending §10.3 S5's "one channel" rule), keeping `whsbx1` unchanged on the wire to Wheelhouse. Enforce the 15-minute ceiling and provider revocation through **V25** (lead, 2026-12-16), which M5-A lands in §10.2, §10.3, §31, and the control plane, and proves in its `whsbx1` unit tests and `providers` e2e suite.

#### Choosing between (a) and (b)

| Criterion | Option (a): Provider-written Secret (`whsbx1` per sandbox, §10.3 S5) | Option (b): Projected SA JWT exchanged at provider for `whsbx1` (proposed, amends §10.3 S5) |
| --- | --- | --- |
| How pod gets `whsbx1` | Yard writes Kubernetes Secret `/run/wh/credential` every 5 min and before every wake; fallback `POST /deckhand/v1/credential` past 10 min. | Kubelet projects a pod-bound SA JWT (`audience: "yard-provider"`, `expirationSeconds: 600`, tmpfs). `deckhand` calls `POST /provider/v1/credential` (proposed) on `yard-controller`; Yard checks `TokenReview` and returns a fresh `whsbx1`. |
| Live bearer in etcd | Yes: every sandbox's active `whsbx1` is written into etcd Secrets. | **No:** `whsbx1` exists only in memory; zero live bearer credentials are stored in etcd. |
| Pod binding and deletion | Secret lives until the controller deletes or rotates it. | `TokenReview` binds the JWT to the exact live pod UID and namespace; deleting a pod stops its token from refreshing at once. |
| Extra cluster plumbing | None beyond S5's Secret mount and fallback route. | Adds a cluster-internal NetworkPolicy rule from pods to `yard-controller`'s credential endpoint (today pods can reach only DNS and `yard-egress`, `yard/poc/README.md:20`) and amends §10.3 S5's "one channel". |
| `receipt.seed` handling | Mounted in the same Secret (`/run/wh/receipt.seed`). | Still kept in a one-time per-sandbox Secret (never rotated every 5 min) or on a `deckhand`-only volume; public key sent in `CapacityReserved.receipt_key`. |
| In-pod isolation from agent | **Separate requirement under both options:** `deckhand` must run as a distinct uid (or unshared mount) from Rex/the agent container so the agent cannot read `whsbx1`, the SA JWT, or `receipt.seed`. | Same requirement. |
| Wheelhouse wire format | `whsbx1` bearer (§10.2). | **Identical `whsbx1` bearer.** M5-A's stand-ins (`scripts/fake-yard`) already prove the Wheelhouse half (V24). |

**Recommendation: Option (b) for production Kubernetes clusters.** Keeping live bearer tokens out of etcd, binding refresh to the live pod UID via `TokenReview`, and cutting off deleted pods immediately justify one extra internal NetworkPolicy rule and a small S5 amendment. Option (a) stays suitable for M5-A stand-ins where no kubelet exists.

#### Revocation within 15 minutes: V25 and the gaps at `67b4136`

At `67b4136`, `src/control/enroll.rs:259-263` follows §10.2's original wording ("at most 15 minutes from issue" with "the same 5-minute allowance"): `SANDBOX_MAX_S = 900` (`:188`) and `allowance = crate::fleet::wire::WINDOW_MS / 1000` (300 s, `:260`). Because 300 s is added on both sides (`claim.exp + 300 >= now_s` at `:261` and `claim.exp <= now_s + 900 + 300` at `:262`), a credential minted for 15 minutes remains accepted for **20 minutes** (and up to **25 minutes** at the upper bound).

Three additional revocation gaps exist at `67b4136` and are being closed by M5-A:
1. `verify_sandbox` (`src/control/enroll.rs:246-264`) is not called outside tests yet (`src/control/enroll.rs:233` is a doc comment on `SandboxCheck.provider_key`, not an active check).
2. `worker_api::known` (`src/control/worker_api.rs:228-232`) admits `kind == "host"` only.
3. `agent_api::check` (`src/control/agent_api.rs:241-245`) checks only the sandbox worker's `state` and re-enrollment, never its provider's state; without revoking sandbox workers on provider revoke, `whrun1_` run tokens would remain valid on `/agent/v1/*` for up to 12 hours (`TOKEN_TTL_SECS`, `src/control/agent_api.rs:48`).

**Target contract: V25 (lead, 2026-12-16; M5-A lands V25 in §10.2, §10.3, §31 with the code):**
- **Control-plane `whsbx1` ceiling:** Refuse any `whsbx1` whose `exp` is more than **600 s** past the control plane's own clock (`claim.exp <= now_s + 600`), and accept it until `claim.exp + 300 >= now_s` (§10.2's 300 s allowance). No credential can work more than **15 minutes** (900 s) after the control plane could first see it, regardless of the provider's clock.
- **Provider minting TTL:** Providers mint `whsbx1` with at most **10 minutes'** life (recommended ~8 min, refreshed every 4 to 5 min, so minor clock skew never causes false refusals).
- **Revoking a provider (`wh providers revoke`):**
  1. Sets `exec_providers.state = 'revoked'`, refusing its `whsbx1` credentials at once (the provider-active check).
  2. In the same transaction, revokes every `exec_workers` row with that `provider_id`, ending their live attempts via A22 and releasing held allocations (M3r1-S7).
  3. Runs `agent_api::revoke_worker` (`src/control/agent_api.rs:268`) for every revoked sandbox worker so their `whrun1_` run tokens stop immediately on `/agent/v1/*` too.
  4. Queues `ReleaseSandbox` to the provider for its sandboxes.
- **Stopping running agents and spend:** When Yard receives `ReleaseSandbox` or a signed 401 `revoked`, Yard pauses or deletes those sandboxes and revokes their per-sandbox LLM gateway tokens. **Wheelhouse cannot force that cluster-side step** if the provider is hostile or partitioned; revoking the provider cuts off Wheelhouse control and agent APIs immediately, and cluster-side spend stops when Yard (or the operator / LLM gateway) revokes the model tokens.

| Revocation case | Target mechanism (V25, built in M5-A) | Time to take effect |
| --- | --- | --- |
| Provider revoked (`wh providers revoke yard`) | Provider-active check fails; all its `exec_workers` rows and `whrun1_` run tokens revoked in the same transaction; attempts end via A22; `ReleaseSandbox` sent. | **Immediate** on Wheelhouse (next request); cluster agents/LLM spend stop when Yard or LLM gateway acts. |
| Single sandbox revoked or deleted (`wh workers revoke` or `SandboxGone`) | Worker row marked `revoked` or `SandboxCheck.gone = true` (`src/control/enroll.rs:258`); `revoke_worker` kills its run tokens (`src/control/agent_api.rs:268`). | **Immediate** (next request). |
| Leaked `whsbx1` before sandbox or provider is revoked | V25 ceiling: `claim.exp <= now_s + 600` plus 300 s allowance. | **At most 15 minutes** from first possible acceptance, whatever the provider's clock. |

### 2.3 Ephemeral workers

**Conclusion:** A sandbox's worker ID is derived deterministically from `(provider_id, sandbox_id)`, its journal lives on the sandbox PVC across pauses, a deleted volume reconciles by proof only, and `Suspended` is never withdrawn by A3w. M5-A's `providers` suite proves derived-ID replacement, deleted-volume reconciliation by proof, and `Suspended` immunity from A3w on stand-ins (§30.5).

**Already decided and present in `67b4136`:**
- **Derived worker ID:** `WorkerId::for_sandbox(provider, sandbox)` (`src/execution/worker.rs:208-218`, duplicated as `sandbox_worker` in `src/control/enroll.rs:205-210`) hashes `"wh-sandbox-worker/v1\n" || provider || "\n" || sandbox`. `exec_workers_sandbox` (`src/control/store.rs:49`) enforces one `exec_workers` row per `(provider_id, sandbox)` so pod replacement never double-counts capacity.
- **Boot and journal:** Every pod start generates a new `BootId`. The worker journal (`journal.db`) lives on the sandbox PVC beside Rex's state (`/home/agent/.yard/journal.db`, proposed). Across a Yard pause/resume (`operatingMode: Suspended` → `Running`), the PVC keeps launches, activations, bindings, delivery intents, and `wj_events` sequences intact.
- **Deleted volume:** If the PVC is deleted, Yard emits `SandboxGone { sandbox, volume_kept: false }`. Attempts on that worker reconcile to `Lost` (if bound or started) or `NotStarted` (if unbound) by positive proof, never by elapsed time (§10.3, §12). If a sandbox restarts with an empty journal under the same derived ID, its `Register` reports `cursors.written = []` and an empty `Inventory` with `Coverage::Complete`, reconciling missing bindings by positive absence proof (§8.6).
- **Suspend and A3w:** `AttemptPhase::Suspended` is first-class (`src/execution/transition.rs:660-662`, edges A16, A17, A17w). A3w (`src/execution/transition.rs:711`, `src/control/dispatch.rs:1058`) applies only to `Offered`, `Reserved`, `Preparing`, and `Stopping` with no binding, so a `Suspended` attempt is never withdrawn.

**Phase 2 note for paused-sandbox lineages:**
When a sandbox holding a `live` writable Build lineage pauses between runs (for example, between Build and an address round), it stops exchanging. At `67b4136`, `rows_1_to_11` (`src/scheduler/mod.rs:582`) marks a non-exchanging worker `WorkerUnreachable`. `lineages::auto_move` (`src/control/lineages.rs:743-768`) acts as a fallback only when a queued run has waited at least `execution.lineage_auto_move` (default 30 min, minimum 300 s, `src/settings/registry.rs:3767, 3843`), the lineage is not busy, and a verified checkpoint exists with only ignored exclusions. Before Phase 2 enables writable Build lineages in sandboxes, track paused sandbox state so a queued run targeting a lineage homed on a paused sandbox triggers `Wake { sandbox }` to its provider first (proposed); with working `Wake`, `auto_move` stays a clean fallback if the wake fails or the sandbox is gone.

### 2.4 `deckhand` as the in-pod worker

**Conclusion:** `deckhand` implements the worker protocol using `DeliveryGate` activation (§8.3), `rex-rs = "0.1.1"`, and a shared wire/signing crate. Its full route mapping and minor 0 / minor 1 breakdown are in §4.

**Concrete control-plane gap at `67b4136`:**
`docs/fleet-v2.md` §8.3 defines two activation features: `activation.exec_gate` (Mac wrapper) and `activation.delivery_gate` (`deckhand`, where the agent starts inert and `Activate` gates the first `Deliver`). At `67b4136`, `worker_api::FEATURES` (`src/control/worker_api.rs:72`) lists `"activation.exec_gate"` and the seven minor-1 features, but omits `"activation.delivery_gate"`. Because `negotiated_features` intersects offered features with `FEATURES` (`src/control/worker_api.rs:1267-1275`), `"activation.delivery_gate"` would be dropped on `Register`, and `wire::feature_minor` (`src/execution/wire.rs:31`) classifies every feature other than `"activation.exec_gate"` as minor 1. Before `deckhand` connects, add `"activation.delivery_gate"` to `FEATURES` and make `feature_minor("activation.delivery_gate") == 0` (proposed).

### 2.5 Sandboxes and the scheduler

**Conclusion:** Sandboxes enter scheduling only through explicit `Placement::Pool { pool: "yard:<template>" }`, pass `eligible_pool`, use `affinity_key` for per-docket or per-lineage reuse, charge fleet-wide account permits by provider label, and surface provider queuing as `Stage::Provider`. M5-A proves `eligible_pool` against a live stand-in provider, `CapacityQueued` / `Stage::Provider`, and `auto` exclusion in unit and `providers` e2e tests (§30.5).

**Already decided and present in `67b4136`:**
- `Placement::Pool` with a `:` names a provider pool (§19.1). `scheduler::check` (`src/scheduler/mod.rs:425`) checks `snap.pools`.
- `scheduler::eligible_pool` (`src/scheduler/mod.rs:733-789`) runs rows 1 to 5 against the provider and its grant, rows 6 to 11 against `PoolOffer.capabilities` with `folder = false`, `local_clone = false`, and `repos.clear()` forced (`:749-751`), row 13 against `PoolOffer.max` (`:779`, where `None` is currently unlimited; §1.5 proposes requiring finite `max` for providers), row 15 against `max_preparing` (`:782`), and row 16 against `snap.accounts` matching `p.label` (`:785`).
- `Stage::Provider` exists (`src/execution/placement.rs:45`).

**What M5-A wires up and one code gap to close:**
- At `67b4136`, `Planner` (`src/scheduler/mod.rs:874-1008`) and `dispatch::commit_plan` (`src/control/dispatch.rs:1476`) skip `Destination::Pool` ("provider pools come with M5"). M5-A wires `snap.pools` into `Planner`, `commit_plan`, and `Explain`.
- **Gap found at `67b4136`:** `workers_of` (`src/control/dispatch.rs:814`) loads every non-revoked `exec_workers` row (including `kind = 'sandbox'`) into `Snapshot::workers`, and `grant_and_caps` (`src/scheduler/mod.rs:468`) lets `Placement::Auto` match every candidate in `snap.workers`. Once M5-A inserts live `kind = 'sandbox'` rows into `exec_workers`, an `auto` run could match an active sandbox worker unless `grant_and_caps` excludes `c.kind == WorkerKind::Sandbox` from `Placement::Auto` and host pools. M5-A must guard this explicitly so X6 holds for active sandbox workers too.

### 2.6 Code and credentials

**Conclusion:** Sandboxes receive code only as verified `CodeSource::Bundle` blobs, return commits only as `ReturnBundle` and checkpoint blobs, hold zero GitHub or Linear credentials, and produce `reported` checks until a trusted runner repeats them.

**Already decided and enforced at `67b4136`:**
- **Bundles only:** `prepare_choice` (`src/control/dispatch.rs:1763`) chooses `LocalClone` only when `trust == TrustClass::Owner`. Any sandbox (`TrustClass::Sandbox`) always receives `CodeSource::Bundle`, full on first delivery (`base: None`) or thin (`base: Some(oid)`) when the worker already cached `base` (`:1768-1773`).
- **Single publisher:** `control::publisher` (`src/control/publisher/mod.rs:179-229`, `src/control/publisher/push.rs:77-370, 574-618`) owns every GitHub write, using fixed-path `git` and `gh`, publisher-owned bare clones under `<WH_STATE>/publisher/`, and publisher-owned `GH_CONFIG_DIR` (V20, V21). No worker ever receives GitHub credentials (`review::v2::LAUNCH_UNSET` at `src/review/v2.rs:44`, `build::agents::DISPATCH_UNSET` at `src/build/agents.rs:14-27`).
- **Large blobs:** Bundles and checkpoint tars above 25 MiB transfer in 16 MiB chunks up to 1 GiB (`src/control/worker_api.rs:524-528`), with a 2 GiB per-attempt quota for `return_bundle` and `checkpoint_files` (`:519`).
- **Reported checks:** `control::checks::take` (`src/control/checks.rs:266`) writes `observed { what: "check-report" }` (`:220`), which `evidence::of` appends via `evidence_reports` (`src/evidence.rs:60`) and `evidence::view` marks through `record::mark` (`src/evidence.rs:73-74`), never opening `checks::passed_at` (`src/checks.rs:858`).
- **Model credentials in pods:** Per Yard POC (`yard/poc/README.md:72, 111, 140-144`), sandboxes receive a per-sandbox LLM gateway token routed through `yard-egress` with `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1`, `DISABLE_AUTOUPDATER=1`, and `ENABLE_CLAUDEAI_MCP_SERVERS=false`, so personal OAuth tokens and personal MCP connectors never enter pods.

### 2.7 The Linux binary: agent `wh` client vs `wh worker serve`

**Conclusion:** Every sandbox pod needs a **Linux agent-facing `wh` client** (so agents inside pods can run `wh brief`, `send`, `recall`, `note`, `attach`, `check`, and `hook` with `WH_RUN_TOKEN_FILE` against `/agent/v1/*`, `src/client.rs:97-109`, §9.6, §12, §13 step 3), unless `deckhand` ships a replacement agent CLI. By contrast, a Linux **`wh worker serve`** binary is **not** needed when `deckhand` acts as the in-pod worker (§1.1).

Because the agent `wh` client runs on Linux either way, part of the Linux build cost (Linux CI plus gating macOS-only modules and hub-only crates) is paid under both Option A and Option B of §1.1.

**Audit of `wh` on Linux at `67b4136`:**

| Area | Status at `67b4136` | Needed for Linux `wh` client (Option A & B) | Extra needed for Linux `wh worker serve` (Option B only) |
| --- | --- | --- | --- |
| Subcommands | `WorkerCmd` (`src/runs_cli.rs:318-365`) has `enroll`, `status`, `rotate`, `leave`; no `serve`. Agent CLI calls `src/client.rs:97-117`. | Client subcommands talking to `/agent/v1/*` with `WH_RUN_TOKEN_FILE` (plus direct HTTPS mode when no local `WH_SOCKET` exists). | Add `wh worker serve` (proposed) starting worker loops only, with zero hub/controller tasks (§25.1). |
| Platform-gated modules | `src/power.rs:263-363`, `src/worker/safe_fs.rs:61-63, 1149, 1321`, `src/peer.rs:515`, and `src/images.rs:1214` already gate macOS vs Linux with `cfg(target_os)`. | Keep compiled and tested on Linux. | Same, plus testing `safe_fs` and `rex-rs` Unix socket paths on Linux. |
| Ungated macOS calls | `src/service.rs:47-55, 79, 196-216` hardcodes `Library/LaunchAgents` and `launchctl`; `src/notify.rs:333` spawns `osascript`. | Gate behind `cfg(target_os = "macos")` or a default `hub` Cargo feature. | Same. |
| Heavy hub-only deps | `Cargo.toml:35` pulls `fastembed` (`ort-download-binaries-rustls-tls`, ONNX Runtime); `Cargo.toml:52` pulls `web-push-native`. | Put behind a default `hub` Cargo feature so the Linux client binary stays small and cross-compiles cleanly on `x86_64` and `aarch64`. | Same, plus keeping `rusqlite`, `rex-rs`, and `ed25519-compact` enabled in a `worker` feature. |
| Linux CI | No `.github/` workflows exist in the repo at `67b4136`. | Add a Linux build and test job (required for any Linux `wh` artifact). | Add Linux worker tests (`safe_fs`, `rex-rs`, `workspace`) to that job. |

---

## 3. Contract Check Against `67b4136` (§30.2 and §12)

Every row of `docs/fleet-v2.md` §12 (M1 and M2 contracts) and §30.2 (M3 and M4 contracts) is re-checked below against the code at `67b4136`. Verdicts use three labels: **OK**, **OK with …** (contract sound, small code gap or M5-A wiring noted), and **Open** (decision presented to Jordan).

### 3.1 Re-walk of §12 (M1 and M2 contracts)

| Contract | Pod's view | Code at `67b4136` | Verdict |
| --- | --- | --- | --- |
| `src/execution/` | Pure wire types (`serde`, `serde_json`, `sha2`) build on Linux and in `deckhand`. | Purity test enforces zero hub imports (`src/execution/mod.rs:38, 80-114`); `pack_ustar` and `tree_digest` live here too (`src/execution/workspace.rs:117, 155`). Signing helpers (`src/control/worker_api.rs:79-86`, `src/record/keys.rs`, `src/record/envelope.rs`) live outside and must move into the shared crate (§4.2). | **OK with shared-crate move** |
| Enrollment | Provider enrolls once (`kind: "provider"`); pod never enrolls itself. | `EnrollKind::Provider` defined (`src/control/enroll.rs:69`), refused until M5-A (`src/control/enroll.rs:478, 581`). `exec_providers` table exists (`src/control/store.rs:59-73`). | **OK with M5-A** |
| Identity across pod replacement | Derived `WorkerId` from `(provider, sandbox)`; new `BootId`; one `exec_workers` row. | `WorkerId::for_sandbox` (`src/execution/worker.rs:208-218`), `sandbox_worker` (`src/control/enroll.rs:205-210`), unique index `exec_workers_sandbox` (`src/control/store.rs:49`). | **OK** |
| Transport | Outbound HTTPS through gateway to tailnet listener; no listener on pod; `/worker/v1/*` skips `owner_only`; Yard's egress allowlist must name the control plane's host (or `yard-gw` under §1.3 Option B). | Tailnet listener at `src/server.rs:237-253`; `owner_only` bypasses `/worker/v1/*` (`src/server.rs:263`); `guard` skips CSRF check (`:293`) while keeping `host_ok` (`:375-382`). | **OK** |
| Auth (`whsbx1`) | Bearer `whsbx1`, ≤ 15 min total window (V25), verified against active provider key; redacted in logs. | `verify_sandbox` exists (`src/control/enroll.rs:246-264`) but is unused outside tests; `worker_api::known` (`src/control/worker_api.rs:228-232`) is host-only; `FLEET_SECRET_PREFIXES` redacts `whsbx1.` (`src/runtime/mod.rs:171`). M5-A wires `verify_sandbox` and V25 (`exp <= now_s + 600` + 300 s allowance, provider revoke cascading to sandbox workers and run tokens, §2.2). | **OK with M5-A (V25)** |
| Code in | `CodeSource::Bundle` only for `TrustClass::Sandbox`; no local clone cache assumed. | `prepare_choice` uses `LocalClone` only for `TrustClass::Owner` (`src/control/dispatch.rs:1763`); sandboxes always get `Bundle` (`:1768-1773`). | **OK** |
| Code out | `ReturnBundle` uploaded to blob route; published only by control plane. | `PUT /worker/v1/blobs/{digest}` + chunked upload up to 1 GiB (`src/control/worker_api.rs:524-536, 1064-1065`); publisher pushes from bare clone (`src/control/publisher/push.rs:825, 1044`). | **OK** |
| Workspace modes | `Folder` refused for sandbox trust. | `grant_and_caps` requires `TrustClass::Owner` for `Folder` (`src/scheduler/mod.rs:484`); `eligible_pool` forces `folder = false` (`:749`). | **OK** |
| Activation | `DeliveryGate` with Rex `idempotency_key` and volume journal. | `idempotency_key` wired (`src/worker/rex.rs:631, 1130-1158`). **Gap:** `worker_api::FEATURES` (`src/control/worker_api.rs:72`) lists `activation.exec_gate` and the seven minor-1 features, omitting `"activation.delivery_gate"`, so `negotiated_features` (`:1267-1275`) drops it and `wire::feature_minor` (`src/execution/wire.rs:31`) classifies it as minor 1. | **OK with 2-line feature fix** |
| Journal | Lives on sandbox PVC across pauses; deleted volume reconciles by proof. | `src/worker/journal.rs:27-65` defines the SQLite journal schema; `SandboxGone` exists in `EventBody` (`docs/fleet-v2.md` §3.13); M5-A wires `SandboxGone` admission. | **OK with M5-A** |
| Suspend | `AttemptPhase::Suspended`, observation `suspended`, `Wake`. | Edges A16, A17, A17w exist (`src/execution/transition.rs:660-662`), `RunStatus::Suspended` (`:1207`). M5-A wires `SandboxSuspended` and `Wake` emission. | **OK with M5-A** |
| `wh` inside | Run token by bearer on `/agent/v1/*`, direct from sandbox; requires Linux `wh` client (§2.7). | `owner_only` bypasses `/agent/v1/*` (`src/server.rs:263`); `agent_api::check` allows bearer-only for `w.kind == "sandbox"` (`src/control/agent_api.rs:250-251`); `POST /agent/v1/hook` is sandbox-only (`:896-903`); client reads `WH_RUN_TOKEN_FILE` (`src/client.rs:97-109`). By contract (§9.6 B2, "never by a bare bearer"), `agent_api::check` renews only when `via.is_some()` (`:254`), so `deckhand` must renew live run tokens via `/worker/v1/tokens/claim` before the 12 h `TOKEN_TTL_SECS` (`:48`) expires. | **OK with Linux client + `deckhand` renewal** |
| Capabilities | `os: linux`, `ephemeral: true`, `RuntimeCap` for Rex. | `Capabilities` and `RuntimeCap` types support all fields (`src/execution/worker.rs:73-124`). | **OK** |
| Readiness classifier | `deckhand`'s `classify` is the contract's classifier. | `src/worker/readiness.rs:18-70` ports `yard/poc/deckhand/src/main.rs:113-151` verbatim, with matching unit tests (`src/worker/readiness.rs:73-120`). | **OK** |

### 3.2 Walk of §30.2 (M3 and M4 additions)

| Contract | Pod's view | Code at `67b4136` | Verdict |
| --- | --- | --- | --- |
| Scheduler (§18) | Elastic rows, `bundles` only, no local clone or folder, `auto` never places onto a pool or sandbox worker. | `eligible_pool` (`src/scheduler/mod.rs:733-789`) enforces bundles-only (`:749-751`). `Planner` (`:874-1008`) and `commit_plan` (`src/control/dispatch.rs:1476`) defer `Destination::Pool` to M5-A. **Gap:** `workers_of` (`src/control/dispatch.rs:814`) loads all non-revoked `exec_workers` including `kind = 'sandbox'`, and `grant_and_caps` (`src/scheduler/mod.rs:468`) lets `Placement::Auto` match any worker in `snap.workers`. M5-A must exclude `WorkerKind::Sandbox` from `Auto` and host pools. | **OK with M5-A + auto guard** |
| A3w (§18.8) | Quiet provider's unbound offer is withdrawn and `ReleaseOffer` waits; `Suspended` is never withdrawn. | Transition row A3w (`src/execution/transition.rs:711`) excludes `Suspended`. `dispatch::withdraw_with` (`src/control/dispatch.rs:1057-1059, 1147`) queries `kind IN ('remote', 'embedded')` and pushes `ReleaseOffer` to `worker_principal`; M5-A extends it to quiet providers. | **OK with M5-A** |
| Change feed (§21) | Owner-only; a sandbox never reads it. | `/api/v1/snapshot` and `/api/v1/changes` (`src/control/changes.rs:86-88`) sit behind `owner_only` (`src/server.rs:251, 263`). `exec_changes_provider` triggers exist (`src/control/store.rs:520-528`); `src/control/changes.rs:61, 432-434` defer `provider` and provider pools to M5-A. | **OK with M5-A** |
| rex-rs (§22) | `deckhand` already uses `rex-rs = "0.1.1"`; `idempotency_key` alongside volume journal. | `Cargo.toml:40` pins `rex-rs = "=0.1.1"` (matching `yard/poc/deckhand/Cargo.toml:13`). `KEYS_WIRED = true` (`src/worker/rex.rs:631`); `idempotency_key` wired (`src/worker/commands.rs:440`, `src/worker/rex.rs:937, 1130-1158`). Default `execution.rex` on Macs stays `"cli"` until hardware qualification (`src/settings/registry.rs:3802`). | **OK** |
| Admission (§20) | Provider and sandbox registers share the 8-concurrent semaphore; herd size is bounded by account permits and pool `max`. | `MAX_REGISTERS = 8` (`src/control/worker_api.rs:68, 579, 1204`); `register_wait` caps at 2.0 to 2.5 s (`:1052-1054`); `uploads` semaphore is 8 globally and 2 per worker (`:581, 650`). Run admission (`src/control/admission.rs:45-97`) limits submits, not wakes. **Sized in §3.4:** cheaper levers handle moderate herds; §10.9's merged stream covers events only and does not reduce registers or command exchanges without a contract extension. | **OK at permit-bounded scale; cheaper levers first (§3.4)** |
| Effects (§25) | Zero credentials in pods; Studio publisher alone pushes and calls GitHub. | `control::publisher` owns bare clones, fixed-path `git`/`gh`, and `<WH_STATE>/publisher/gh` (`src/control/publisher/mod.rs:179-229`, `src/control/publisher/push.rs:77-370, 574-618`). `Launch.unset` strips tokens (`src/review/v2.rs:44`, `src/build/agents.rs:14-27`). | **OK** |
| Checkpoints (§26.5) | Lineage lives on sandbox PVC; pause keeps it; deletion moves via last verified checkpoint. | `checkpoints::verify` (`src/control/checkpoints.rs:98`), `lineages::move_lineage` (`src/control/lineages.rs:399`), `pack_ustar` / `tree_digest` (`src/execution/workspace.rs:117, 155`). `lineages::auto_move` (`src/control/lineages.rs:743-768`) moves only when a run waits ≥ `execution.lineage_auto_move` (default 30 min, min 300 s, `src/settings/registry.rs:3767, 3843`) with a verified ignored-only checkpoint. **Phase 2 gap:** `rows_1_to_11` (`src/scheduler/mod.rs:582`) marks a paused sandbox `worker_unreachable` instead of triggering `Wake` (§2.3). | **OK with Phase 2 wake hook** |
| Results and checks (§26.6, §26.7) | `deckhand` watches markers and runs checks inside its sandbox; checks stay `reported` until repeated. | `control::results::admit` (`src/control/results.rs:104`), `control::checks::take` (`src/control/checks.rs:266`) writes `check-report` (`:220`), `evidence::of` lists them as `said` (`src/evidence.rs:60, 73-74`), `checks::passed_at` (`src/checks.rs:858`) ignores reports. | **OK** |
| The repeat runner (§26.7, M4r1-S14) | Repeating sandboxed builder code on Studio runs under Jordan's macOS user (`HOME` kept, keychain and loopback HTTP reachable). | `checks::repeat_with_run` (`src/checks.rs:690-799`) executes repo check commands through `checks::walled` (`src/checks.rs:154-194`), which preserves `HOME` (`:158`) and runs as the Studio user. **Decision for Jordan in §1.4 and §3.3.** | **Open (Jordan decides §3.3)** |
| Rotation (§19.4) | Sandboxes never rotate; fresh `whsbx1` per refresh, new `receipt_key` on recreation. | `enroll::invite` and `rotate` (`src/control/enroll.rs:507-515, 735-792`) are host-only. Recreated sandboxes deliver a fresh `receipt_key` in `CapacityReserved` (§10.3 S5). | **OK** |
| Fairness (§18.6) | Pool is one candidate; `max_preparing` bounds fan-out into a pool. | `Planner` (`src/scheduler/mod.rs:927-979`) enforces per-flow fairness and aging; `eligible_pool` (`:782`) enforces `max_preparing` (default 4). M5-A adds pools into `Planner`'s loop. | **OK with M5-A** |

### 3.3 Open item M4r1-S14: the repeat runner (three options and trust trade-offs)

**Conclusion:** Under the current contract, a sandbox's check report **never opens a Build gate** (§26.7 item 2 and item 3, §12 item 4, WH-FLEET §8: "A worker signature alone cannot promote a check to witnessed"; "The control plane itself is the trusted runner"). Repeating untrusted sandboxed builder code inside Studio's current `checks::walled` runner is unsafe, so Phase 1 keeps writable Builds on Macs (Option 3 below). Enabling writable Builds in sandboxes requires Jordan to pick between Option 1 (keep witnessing on the Studio with OS isolation) and Option 2 (explicitly amend §26.7 to trust a dedicated Yard verifier sandbox).

**Exact exposure on Studio at `67b4136`:**
- `checks::repeat_with_run` (`src/checks.rs:690-799`) clones the repo (`:773`), fetches the verified bundle (`:780`), checks out `head` (`:786`), and runs every check command behind `checks::walled` (`:154-194`).
- `checks::walled` clears tokens from the environment (`GH_TOKEN`, `GITHUB_TOKEN`, `GH_CONFIG_DIR`), but preserves `HOME` (`:158`) and executes as Jordan's own macOS uid on the Studio. That uid owns the macOS login keychain (where `gh` keeps the publisher's GitHub OAuth token, V21), `<WH_STATE>/publisher/gh`, `~/.ssh`, and the `wh` binary.
- Furthermore, `src/server.rs:230-235` serves the owner HTTP API on loopback TCP (`127.0.0.1:7500`). Unlike the Unix socket server (`peer::serve`, `src/peer.rs:108`, which reads kernel peer credentials via `peer_cred` at `src/peer.rs:77-84`), loopback TCP checks callers only on guarded routes (`acts_on_owner_gate`, `src/peer.rs:189`), only against processes descended from a known agent (`check_loopback_agent_with`, `src/peer.rs:569-600`, using `loopback_pids` at `:501`), and fails open when pid mapping fails (`:578-593`). That loopback exposure affects **M4's current walled runner** as well as any local scratch user.

**Three options for Jordan:**

| Option | Isolation from Studio keychain & `$HOME` | Isolation from Studio loopback HTTP (`127.0.0.1:7500`) | Where trust sits (contract impact) | Practical cost & coverage |
| --- | --- | --- | --- | --- |
| **1. Isolated runner on Studio** (scratch macOS user `_whcheck`, or a macOS `sandbox-exec` profile denying network and keychain, with `WH_HTTP=off` or authenticated loopback) | Separate uid (`_whcheck`) or `sandbox-exec` seatbelts block keychain, `~/.ssh`, and `0700` `<WH_STATE>`. | Must disable loopback TCP (`WH_HTTP=off`), require a Unix socket only, or deny loopback sockets in `sandbox-exec`. | **Trust stays on Jordan's Studio Mac.** No contract amendment to §26.7. Residual risk is a local macOS kernel or seatbelt escape. | Scratch user needs root setup and toolchains; `sandbox-exec` + socket-only/denied-network profile is much cheaper to deploy. Supports macOS/Xcode checks natively. |
| **2. Dedicated credential-free verifier sandbox in Yard** (`yard:check-*` pool, fresh pod per repeat, zero tokens, no LLM, pinned `CheckDef.digest` at `src/checks.rs:38`) | Full container/gVisor kernel boundary, ephemeral PVC, zero Studio filesystem access. | Yard NetworkPolicy (`yard/poc/README.md:20`) blocks all access to Studio's owner API and arbitrary egress. | **Amends §26.7 and §12 item 4.** Yard (the same provider and cluster that ran the builder) becomes a check witness; a compromised provider or cluster could forge witnessed checks for its own builder. | Standard Yard template; scales horizontally; ~1 to 2 s warm claim; gVisor roughly doubles Rust compile time (`yard/poc/README.md:102, 159`), so build-heavy templates may use `runc` on dedicated nodes. Linux repos only (no Xcode). |
| **3. Keep writable Builds off sandboxes** | N/A: sandboxes run only blind reviewers and isolated checkers; Builds stay on owner Macs. | N/A. | **No contract amendment.** Zero change to trust boundaries. | Zero Phase 2 repeat-runner engineering; gives up elastic Linux Build capacity. |

**Recommendation:** Adopt **Option 3 for Phase 1** (ship blind reviewers and checkers in sandboxes now; add a guard in `checks::repeat_with_run` at `src/checks.rs:690` refusing to run `checks::walled` on Studio for any lineage whose `last_writer` had `TrustClass::Sandbox`). For Phase 2, if Jordan wants writable Linux Builds in sandboxes: choose **Option 1 (`sandbox-exec` with network/keychain denied, or a scratch user with loopback HTTP fenced)** if keeping check witnessing strictly on the Studio Mac matters most, or **Option 2 (with an explicit §26.7 amendment)** if keeping untrusted build code off the Studio hardware altogether matters more than cluster-witness independence.

### 3.4 Sizing admission (§20): mass reconnects and Yard step 4's merged stream

**Conclusion:** Under §10.9 as contracted, **Yard step 4's merged stream merges events only**; each sandbox still registers and exchanges for its commands, so step 4 alone does **not** collapse N registers and N exchanges into one. Realistic herd size is bounded by fleet account permits and pool maxima (not unbounded hundreds of wakes, because `max_preparing` = 4 paces new starts), making a Studio restart the primary herd event. Cheaper levers (widening `register_wait`, raising `MAX_REGISTERS`, and jittering re-registers in Yard) handle permit-bounded fleets without a protocol extension; a full command-and-event merged stream is a **proposed contract extension** needed only at very large scale.

**Exact limits at `67b4136`:**
- `MAX_REGISTERS = 8` (`src/control/worker_api.rs:68, 579, 1204`): semaphore acquired after `pre_check` (`:1067`) verifies headers and signature.
- `register_wait(refused, jitter) = 500 + 250 * refused.min(6) + 0..500` ms (`src/control/worker_api.rs:1052-1054`): caps at **2,000 to 2,500 ms** regardless of herd size.
- Per-worker rate bucket: `RATE_PER_S = 100.0`, `RATE_BURST = 400.0` (`src/control/worker_api.rs:481-482`).
- Blob upload semaphore: 8 globally (`:581`), 2 per worker (`:650`).
- Run submission limits (`src/control/admission.rs:45-97`, `execution.admission`): 20 submits/s, burst 100, 1,000 queued fleet-wide, 200 per project (gates `submit_spec`, not wakes).
- Steady-state heartbeat: each awake worker holds one long-poll `POST /worker/v1/exchange` (`max_wait_ms = 10 s`, `stale_after_ms = 30 s`, §10.8).

**What actually bounds the herd size (`N`):**
- New sandbox starts are paced by `max_preparing = 4` per pool (`src/scheduler/mod.rs:782`), so hundreds of sandboxes do not cold-start simultaneously from one pass.
- Total live + suspended sandboxes are bounded by fleet-wide `execution.accounts` permits (suspended sandboxes keep their permits, §18.9) and each pool's `PoolOffer.max` (A16 releases only `slot:<worker>` at `src/control/admit.rs:170-175`, leaving `permit:` and `pool:` claimed). With the §1.5 defaults (6 Claude + 2 Codex permits, pool `max = 10`), `N` is **8 to 20**, not 500.
- A large herd (`N = 100 to 500`) occurs only if the permit ceiling is raised to hundreds and **the Studio restarts** (which invalidates every session and forces every awake sandbox to re-register, §10.4).

**Illustrative convergence table on a Studio restart (unmeasured assumption: 10 to 20 ms per `register` SQLite commit under the hub lock, ~50 to 80 commits/s; M5-P should measure real register cost against a scratch hub):**

| Awake sandboxes (`N`) | First-second registers | Retry pressure (every 2.0 to 2.5 s under `refused.min(6)`) | Assumed convergence | Effect if convergence passes 30 s (`stale_after_ms`) |
| --- | --- | --- | --- | --- |
| 20 (typical permit ceiling) | 8 admitted, 12 get 429 | 12 retries in 500 ms (~24 req/s) | ~2.5 s | None. |
| 50 | 8 admitted, 42 get 429 | 42 retries in 500 ms (~84 req/s) | ~3 to 5 s | None. |
| 200 | 8 admitted, 192 get 429 | ~192 retries in 500 ms (~384 req/s) | ~12 to 18 s | Still under 30 s; modest retry churn. |
| 500 | 8 admitted, 492 get 429 | ~450+ retries every 2.25 s (~900 req/s; Ed25519 verify is tens of µs each, only a few percent of one core, not CPU-bound) | ~30 to 45+ s | Delays new offers and flips running attempts to `Unknown` until each sandbox's register lands; **no work is lost** (A3w withdraws only unbound offers; running attempts reconcile back to `Running`). |

**Cheaper levers to pull before extending §10.9 (in order):**
1. **Jitter re-registers in Yard / `deckhand`:** after a Studio restart (non-final 401), spread re-register attempts with client-side exponential backoff and full jitter (for example, 0 to 15 s).
2. **Lift the `refused.min(6)` cap** in `register_wait` (`src/control/worker_api.rs:1053`) so `retry_after_ms` widens dynamically with real herd size instead of bunching retries into one 500 ms slice.
3. **Measure and tune `MAX_REGISTERS`** (`src/control/worker_api.rs:68`) in M5-P against a real scratch hub (simulated sandboxes registering at once) before assuming 8 is the bottleneck.
4. **Honor 429 `retry_after_ms` on blob uploads** (`uploads` semaphore is 8 globally at `src/control/worker_api.rs:581`).

**What Yard step 4's merged stream actually covers, and what a full merge would require:**
- **As contracted in §10.9:** The provider may send attempt events on a sandbox's behalf, but §10.9 states "the provider claims a stream with `Register` for that sandbox", and `Register` names one `Principal` (`src/execution/wire.rs:74-87`). Moreover, commands for a sandbox worker (`Prepare`, `Bind`, `Activate`, `Deliver`, `Cancel`) live in that sandbox's outbox (`exec_outbox`), and nothing in §10.9 lets a provider fetch them. So §10.9's merged stream batches *events*, while each sandbox still registers and exchanges for *commands*.
- **Full merged stream (proposed contract extension, only if `N` grows past ~200 awake sandboxes):** Extend `Register` to claim a batch of sandbox streams in one call, allow `ExchangeResponse.commands` to carry provider-relayed sandbox commands addressed by `(worker_id, cmd_seq)`, and have `deckhand` talk to `yard-controller` inside the cluster instead of to Studio directly. Rough estimate: ~600 to 900 LOC across Wheelhouse (`worker_api.rs`, `outbox.rs`) and `yard-controller`, plus new contract fixtures. Do not build this unless permit ceilings grow into the hundreds and the three cheaper levers above prove insufficient in M5-P.

---

## 4. `deckhand`'s Mapping and Protocol Additions

**Conclusion:** Every route in `yard/poc/deckhand/src/main.rs` and `repos.rs` maps cleanly onto Fleet v2's worker commands and events without changing Yard's architecture. Adding minor 0 takes an estimated **~2,800 to 4,000 LOC** (~3 to 4 engineer-weeks); adding minor 1 takes an estimated **~1,630 to 2,270 LOC** (~1.5 to 2.5 engineer-weeks), split into Stage 1 (Review: **~630 to 920 LOC**, ~4 to 5 days) and Stage 2 (Build: **~1,000 to 1,350 LOC**, ~6 to 8 days).

### 4.1 Route-by-route mapping (`deckhand` POC → Fleet v2 worker protocol)

For a provider pool, **reservation belongs to the provider (`yard-controller`)**, not `deckhand`: A1 (`ReserveCapacity`), A2 (`CapacityReserved`), and `ReleaseOffer` travel on the provider's stream (§4.2 A1/A2, §10.6, §30.5). A sandbox worker receives `Prepare`, `Bind`, `Activate`, and steady-state commands directly after A2.

| `deckhand` route (`yard/poc/deckhand/src/`) | What it does today | Fleet v2 protocol equivalent | Notes and gaps |
| --- | --- | --- | --- |
| `GET /healthz` (`main.rs:241, 609`) | Calls Rex `server.status` and `server.version`. | `Register.capabilities` (`RuntimeCap { instance: host_id, boot: instance_id }`) + `ExchangeRequest` heartbeat. | Stays on `:7298` for Kubernetes readiness/liveness probes. Must watch `instance_id` changes to trigger §8.6 Rex-restart recovery. |
| `GET /v1/agents` (`main.rs:380, 610`) | Lists Rex sessions/blocks, reads `ProgramStatus` + screen, runs `classify`. | `Inventory` (`RuntimeInventory` with `PaneSeen { block, session, label, binding, correlation, state, input, prompt }`, `Coverage`, `unmanaged`) on `Register`, `ExchangeRequest` deltas, and `Inspect`. | Must report `Coverage::Partial` or `Failed` when any Rex call fails (never drop a live pane on a read error, M0 T02). |
| `GET /v1/screen` (`main.rs:417, 611`) | Tails last 30 lines of a terminal via `Terminal::tail`. | Internal input to `classify` (`InputReadiness`) and refusal evidence (last 12 non-empty lines, `main.rs:460-464`). | May stay on `:7298` for operator debugging behind gateway. |
| `GET /v1/activity` (`main.rs:260, 612`) | Reports busy/idle to `yard-controller idle` (`idle.rs:139`). | Stays on `:7298`. Drives Yard's idle pause → provider emits `SandboxSuspended` (A16). | Must NOT count `deckhand`'s own idle `exchange` long-polls as activity (`d.touch()` only on real commands; `main.rs:271` already excludes `"deckhand"` from `client.list`). |
| `POST /v1/prompt` (`main.rs:438, 613`) | Calls `wait_input`, refuses non-`Ready` with 409, runs `type_prompt`. | `Command::Deliver(Delivery)` and `Command::Answer(Answer)` → `EventBody::Delivered { delivery, disposition }`. | Add durable `wj_deliveries` intent before paste, `Uncertain` on post-paste error (§8.5), binding generation check (`Stale`), and `Answer`'s prompt-digest + nonce + TTL guards (§10.6). |
| `POST /v1/tasks` (`main.rs:478, 614`) | Creates worktree (`repos.worktree`), runs Rex `session.create` with `idempotency_key`, saves `.yard/tasks/<id>.json`, waits for `Ready`, types prompt. | Split into three worker commands (§30.1, §13): `Prepare` (bundle + worktree + inputs → `Prepared`/`PrepareFailed`), `Bind` (`session.create` + journal → `Bound`/`NotCreated`/`CreateUncertain`), and `Activate` (`DeliveryGate` + `then_deliver` → `Started` + `Delivered`/`ActivationRefused`). Reservation (`ReserveCapacity` / `ReleaseOffer`) happens earlier at the provider. | Replaces flat `.yard/tasks/<id>.json` with SQLite `journal.db` on the PVC; enforces one-time activation and `wj_fences` for `Cancel`. |
| `GET /v1/repos` (`main.rs:324, 615`, `repos.rs:125`) | Lists bundled repos, branches, ahead counts, worktrees. | Internal cache inspection. `WorkspaceCaps.repos` stays empty for sandboxes (`bundles: true`, `local_clone: false`, `folder: false`, §12). | Useful for local diagnostics; not advertised as local clones. |
| `PUT /v1/repos/{name}` (`main.rs:329, 616`, `repos.rs:76-93`) | Streams bundle to disk, runs `git bundle list-heads`, clones or fetches `origin`, writes `.claude.json` trust (`repos.rs:44-60`). | `Prepare { source: Some(CodeSource::Bundle { digest, bytes, refs, base }) }` fetching `GET /worker/v1/blobs/{digest}?attempt=<run>.<n>`. | Must verify SHA-256 against `digest`, run `git bundle verify` (stronger than `list-heads`), support thin bundles (`base: Some(oid)` → `revision_unavailable` if missing, §26.4), support HTTP `Range` above 25 MiB, and keep `repos::trust` for Claude Code worktrees. |
| `GET /v1/repos/{name}/bundle` (`main.rs:365, 617`, `repos.rs:145-175`) | Exports commits ahead of `origin/*` as a git bundle (409 when none). | `ReturnBundle` upload via `PUT /worker/v1/blobs/{digest}?attempt=<run>.<n>&purpose=return_bundle` (16 MiB chunks past 25 MiB, up to 1 GiB), named in `ResultReady.bundle` or `Ended` receipt `outputs`. | Change ref range from `--not --remotes=origin` (`repos.rs:168`) to explicit `base..HEAD` with `refs/heads/wh/<docket>` as §26.5 requires. |

### 4.2 Additions for protocol minor 0 (agents)

Estimates below are derived directly from Wheelhouse's non-test module sizes at `67b4136` (`src/worker/` is ~19,300 LOC total, ~13,900 non-test LOC), discounting Mac-only paths `deckhand` skips (no wrapper binary, no dual-hub laptop partition, no CLI Rex fallback, no local clone cache, no key rotation, no `Offer`/`ReleaseOffer`).

**New Cargo dependencies for `deckhand`** (not currently in `yard/poc/deckhand/Cargo.toml`): `reqwest` (HTTPS client with `rustls`), `rusqlite` (`bundled`, for the volume journal), `ed25519-compact` and `base64` (signature verification and DSSE receipts), `sha2` (digests), and the shared `wh-execution` crate (pinned by git tag or versioned crate release across the two repositories).

| Component | Wheelhouse anchor (non-test LOC at `67b4136`) | What `deckhand` adds (and what it skips) | Rough estimate |
| --- | --- | --- | --- |
| 1. Shared wire & signing crate (`wh-execution`, proposed) | `src/execution/` + request signing (`src/control/worker_api.rs:79-86`) + `src/record/keys.rs` (118) + `src/record/envelope.rs` (153) | Extract `src/execution/`, Ed25519 key/verify helpers, DSSE envelope signing, and `wh-worker-req/v1` / `x-wh-control-sig` signing lines into one dependency-light crate; add git-tag/version pinning and new `deckhand/Cargo.toml` deps. | **~400 to 600 LOC** (1 to 2 days) |
| 2. Durable volume journal (`journal.db`) | `src/worker/journal.rs` (1,159) | SQLite database on PVC (`/home/agent/.yard/journal.db`, `0600`, WAL) with `wj_meta`, `wj_commands`, `wj_fences`, `wj_launches`, `wj_activations`, `wj_deliveries`, `wj_events` (subset: one control plane, no `Offer` table, no rotation files). Replaces `.yard/tasks/*.json`. | **~400 to 600 LOC** (2 to 3 days) |
| 3. Control-plane client and exchange loop | `src/worker/remote.rs` (1,503) + `src/worker/link.rs` (578) | `reqwest` HTTPS client; `whsbx1` SA-token exchange and refresh; Ed25519 verification of `Welcome.signature` and `x-wh-control-sig` against pinned control key; `Register` + long-poll `ExchangeRequest`; lane ordering; `cmd_seq` acking; per-stream event replay; 429 exponential backoff with jitter. Skips invite enroll, key rotation, and multi-control-plane routing. | **~600 to 800 LOC** (3 to 4 days) |
| 4. Commands, bundles, and `DeliveryGate` activation | `src/worker/workspace.rs` (2,177) + `src/worker/commands.rs` (877) + `src/worker/deliver.rs` (363) + `src/worker/safe_fs.rs` (1,425) | Handlers for `Prepare` (blob `GET` with `Range`, SHA-256, `git bundle verify`, full/thin bundle cache, isolated/blind worktree + `openat2` path safety, `repos::trust`), `Bind` (Rex `session.create` + `idempotency_key` + `Launch.unset`), `Activate` (`DeliveryGate` one-time consumption + `then_deliver`), `Deliver`, `Answer` (prompt digest + nonce + TTL), `Inspect`, `Cancel` (`wj_fences` + close), `Drain`/`Undrain`, `Revoke`, `Settle`. Skips `Offer`, `ReleaseOffer`, `LocalClone`, `Folder`, and `ExecGate` wrapper. | **~800 to 1,100 LOC** (5 to 6 days) |
| 5. Inventory, recovery, receipts, and run tokens | `src/worker/rex.rs` (1,208) + `src/worker/recover.rs` (647) + `src/worker/observe.rs` (161) | Map `rex-rs` sessions/blocks/process/status to `RuntimeInventory` with exact `Coverage`; delta tracking (`base` + `snapshot_wanted`); boot and Rex-restart reconciliation (§8.6); DSSE `Ended` receipt signing with `receipt.seed`; `POST /worker/v1/tokens/claim`, writing `WH_RUN_TOKEN_FILE` (`0600`), and periodic renewal before 12 h expiry (§9.6 B2). Skips CLI Rex backend and wrapper pid tracking. | **~600 to 900 LOC** (4 to 5 days) |
| **Total minor 0** | | Agents in sandboxes end to end (`activation.delivery_gate`). | **~2,800 to 4,000 LOC (~3 to 4 engineer-weeks)** |

### 4.3 Additions for protocol minor 1 (Review and Build, §28.1)

Each minor-1 feature is negotiated independently (`Command::feature()`, `EventBody::feature()`, V19), so `deckhand` can ship Review (Stage 1) before Build (Stage 2). Sizes are derived from Wheelhouse's non-test modules: `src/worker/results.rs` (414 LOC), `src/worker/checkpoint.rs` (642 LOC), and `src/worker/checks.rs` (468 LOC).

| Stage | Feature (§28.1) | Wheelhouse anchor (non-test LOC) | What `deckhand` adds | Rough estimate |
| --- | --- | --- | --- | --- |
| **Stage 1 (Review + isolated checkers)** | `inputs.v1` | `src/worker/workspace.rs` + `safe_fs.rs` (inputs path) | Fetch `Prepare.inputs` blobs (`GET /worker/v1/blobs/{digest}`), verify SHA-256, validate `purpose` (`src/worker/workspace.rs:65`) and filename (no `/`, no `..`, ≤ 128 B), write beneath `<workspace>/.tmp/inputs/<purpose>/<name>` using `openat2` (`RESOLVE_BENEATH \| RESOLVE_NO_SYMLINKS`, `src/worker/safe_fs.rs:61-63`). | **~150 to 250 LOC** (1 day) |
| **Stage 1** | `results.v1` | `src/worker/results.rs` (414) | Poll `Activate.results` markers every 2 s (`src/worker/results.rs:29`), perform 2 s stable double-read (`:32`), persist versions in `wj_results`, upload files (`PUT ...?purpose=result`) and optional `ReturnBundle`, emit `EventBody::ResultReady` before `Ended`. | **~300 to 400 LOC** (2 days) |
| **Stage 1** | `refresh.v1` | `src/worker/workspace.rs` (refresh path) | Handle `Command::Refresh`: download `CodeSource::Bundle` (thin or full), fetch into `refs/wh/round-head` without touching the working tree, emit `EventBody::Refreshed { head }`. | **~100 to 150 LOC** (0.5 to 1 day) |
| **Stage 1** | `finish.v1` | `src/worker/commands.rs` (finish path) | Handle `Command::Finish { attempt, generation }`: verify binding and generation, run final marker check, close pane, emit `Ended` with reason `finished`. | **~80 to 120 LOC** (0.5 day) |
| **Stage 1 subtotal** | Review (blind reviewers + checker) and Build pre-reviewers | | Unlocks elastic Review fan-out with no repeat-runner blocker. | **~630 to 920 LOC (~4 to 5 engineer-days)** |
| **Stage 2 (Build writable lineages)** | `lineages.v1` | `src/worker/workspace.rs` (lineages path) | Store writable worktrees by `<lineage>/<generation>` on PVC (`~/work/lineages/<lineage>/<generation>`), keep worktree across attempts (`WorkspaceDisposition::Kept`), handle `Command::ReleaseLineage { lineage, generation }` removing only that generation. | **~150 to 200 LOC** (1 day) |
| **Stage 2** | `checkpoints.v1` | `src/worker/checkpoint.rs` (642) | Cut checkpoint at builder end: thin bundle `base..HEAD` (`purpose=return_bundle`), worktree diff + untracked files + exclusions, pack reproducible POSIX ustar tar and compute `tree_digest` using `wh-execution`'s shared `pack_ustar` / `tree_digest` (`src/execution/workspace.rs:117, 155`), chunked `PUT` up to 1 GiB, emit `CheckpointReady`; restore `Prepare.checkpoint` and verify `Prepared.tree`. | **~450 to 600 LOC** (3 to 4 days) |
| **Stage 2** | `checks.v1` | `src/worker/checks.rs` (468) | Handle `Command::RunChecks`: make isolated `git clone --shared --no-checkout` scratch clone at `head` (`src/worker/checks.rs:4-13`), run each `CheckDef` behind walled env and timeout, keep 4 MiB ring tail, upload `purpose=check_output`, emit `ChecksReported` on `Stream::Principal`, track pending checks in `wj_meta` to emit `refused: new_boot` on crash. | **~400 to 550 LOC** (2 to 3 days) |
| **Stage 2 subtotal** | Build writable lineages (gates on Jordan's §1.4/§3.3 repeat-runner decision + §2.3 wake hook) | | Full Build parity in sandboxes. | **~1,000 to 1,350 LOC (~6 to 8 engineer-days)** |
| **Total minor 1** | All seven minor-1 features | | | **~1,630 to 2,270 LOC (~1.5 to 2.5 engineer-weeks)** |

---

## 5. Summary of Pre-Build Action Items

Before starting a Kubernetes worker build (after Jordan decides §1):

1. **In Wheelhouse (contract cleanups and V25 found at `67b4136`):**
   - Land **V25** (M5-A): `verify_sandbox` enforces `claim.exp <= now_s + 600` (with 300 s allowance, ≤ 15 min total), wires the provider-active check into `worker_api`, and makes `wh providers revoke` revoke all of that provider's sandbox workers (ending attempts via A22), revoke their `whrun1_` run tokens, and queue `ReleaseSandbox`.
   - Exclude `WorkerKind::Sandbox` from `Placement::Auto` and host pools (`src/scheduler/mod.rs:468`, `src/control/dispatch.rs:814`); M5-A lands this with the provider path.
   - Add `"activation.delivery_gate"` to `worker_api::FEATURES` (`src/control/worker_api.rs:72`) and classify it as minor 0 in `wire::feature_minor` (`src/execution/wire.rs:31`).
   - Require finite `PoolOffer.max` for provider pools (proposed, §1.5), and measure concurrent register throughput in M5-P (§3.4).
   - Extract `src/execution/` plus key, DSSE envelope, and request/response signing helpers into a shared crate (`wh-execution`, proposed), and build a slim Linux `wh` client binary with Linux CI (§2.7).
   - For Phase 2 (writable Build lineages in sandboxes): guard `checks::repeat_with_run` (`src/checks.rs:690`) against `TrustClass::Sandbox` lineages, implement whichever repeat-runner option Jordan picks in §1.4 / §3.3, and add the paused-sandbox `Wake` hook for lineages (§2.3).
2. **In Yard (once §1 is approved):**
   - Add `yard-controller provider` (enrolls once, advertises finite-`max` `PoolOffer`s, serves `ReserveCapacity` / `CapacityQueued` / `CapacityReserved` / `Wake` / `ReleaseSandbox`, exchanges projected SA JWTs for ≤ 10-minute `whsbx1` bearers, and pauses sandboxes / revokes LLM tokens on `ReleaseSandbox` or signed 401 `revoked`).
   - Put `yard-gw` on the tailnet as `tag:yard-gateway` with layer-4 TLS/SNI passthrough to Studio's `.ts.net` tailnet listener and a scoped Tailscale ACL.
   - Implement minor 0 + minor 1 Stage 1 (`inputs.v1`, `results.v1`, `refresh.v1`, `finish.v1`) in `deckhand`, with `deckhand` isolated from the agent uid/container, periodic `tokens/claim` renewal, and Wheelhouse's contract fixtures run against `deckhand` in CI.
   - Keep per-sandbox registers with jittered backoff and wider `register_wait`; consider a §10.9 contract extension for a full command-and-event merged stream only if active permit ceilings grow past ~200 sandboxes.
