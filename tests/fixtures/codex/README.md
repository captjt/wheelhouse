# Codex CLI 0.180.0 live approval fixtures

Captured live against installed `codex-cli 0.180.0` inside an isolated scratch Rex server (never touching live user sessions or `~/.codex/config.toml`).

Each pair consists of:
- `<name>.status.json` — raw `rex block call ... program_status '{}'` output
- `<name>.txt` — raw `rex capture --trim` output

## Verified live behaviors (codex-cli 0.180.0)

### OSC 7501 records
- Every permission approval overlay (`command`, `command-wrapped`, `edit`, `permissions`, `network`) emits:
  `{"id": "", "state": "blocked", "kind": "permission", "app": "codex", "effective_app": "codex", "updated_at": "..."}` — **empty `id` and no `msg`**.
- Directory trust (`TrustDirectoryWidget`, `trust.*`) emits:
  `{"id": "startup/trust", "state": "blocked", "kind": "permission", "app": "codex", ...}` — **no `msg`**.
- Hooks review (`hooks-review.*`) also emits `state: "blocked"`, `kind: "permission"`, with `id: "startup/hooks"` and no `msg` — **must fail closed** (never answered as an approval).
- Non-approval overlays (`full-access.*`, `request-user-input.*`) do not match approval headers or footers — **must fail closed**.

### Keystrokes (verified live)
- **Approval overlays** (`command`, `command-wrapped`, `edit`, `permissions`, `network`; footer `Press enter to confirm or esc to cancel`):
  - Approve: `["1"]` — immediately submits option `1.` (one-time allow), even when the cursor was moved down to option `2.`.
  - Deny: `["escape"]` — cleanly rejects without exiting Codex (verified on both `(esc)` and `(d)` final rows).
- **Directory trust dialog** (`Folder access` / `Trust this folder?`; footer `enter continue · esc back · ⌃c quit`):
  - Pressing `"1"` only moves the cursor to option `1.` and does **not** submit.
  - Approve: `["enter"]` when cursor `›` is already on `1. Trust and continue`; `["1", "enter"]` when cursor `›` is on another option (verified live that `1` moves to `1.` and `enter` confirms cleanly without stray characters).
  - Deny: `["escape"]` — declines trust and clears `startup/trust` to `idle`.
