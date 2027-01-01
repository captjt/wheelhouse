#!/usr/bin/env bash
# Hermetic offline unit tests for deploy/k8s/wh-yard-entrypoint.
# Requires only sh, jq, and mktemp (no Docker, kind, or network).
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
ENTRYPOINT="$ROOT/deploy/k8s/wh-yard-entrypoint"

command -v sh >/dev/null 2>&1 || { echo "test-wh-yard-entrypoint: sh is required" >&2; exit 1; }
command -v jq >/dev/null 2>&1 || { echo "test-wh-yard-entrypoint: jq is required" >&2; exit 1; }

TMP_ROOT="$(mktemp -d)"
cleanup() { rm -rf "$TMP_ROOT"; }
trap cleanup EXIT

passed=0
failed=0

pass() {
    passed=$((passed + 1))
    printf 'PASS  %s\n' "$1"
}

fail() {
    failed=$((failed + 1))
    printf 'FAIL  %s\n' "$1" >&2
}

assert_eq() {
    local label="$1" got="$2" want="$3"
    if [[ "$got" == "$want" ]]; then
        pass "$label"
    else
        fail "$label (got: ${got:-<empty>}, want: ${want:-<empty>})"
    fi
}

assert_file_absent() {
    local label="$1" path="$2"
    if [[ ! -e "$path" ]]; then
        pass "$label"
    else
        fail "$label (unexpected file exists: $path)"
    fi
}

file_mode() {
    if stat -f '%OLp' "$1" >/dev/null 2>&1; then
        stat -f '%OLp' "$1"
    else
        stat -c '%a' "$1"
    fi
}

assert_file_mode_0600() {
    local label="$1" path="$2"
    if [[ ! -f "$path" ]]; then
        fail "$label (missing file: $path)"
        return
    fi
    local mode
    mode="$(file_mode "$path")"
    if [[ "$mode" == "600" ]]; then
        pass "$label"
    else
        fail "$label (expected mode 600, got $mode on $path)"
    fi
}

# Create stub `wh` and `yard-entrypoint` binaries for hermetic runs.
BIN_DIR="$TMP_ROOT/bin"
mkdir -p "$BIN_DIR"

cat >"$BIN_DIR/wh-stub" <<'SH'
#!/bin/sh
set -eu
if [ "${1:-}" = "--version" ]; then
    printf '%s\n' "${WH_STUB_VERSION:-wh 0.1.0-test}"
    exit 0
fi
printf '%s\n' "$*" >>"$WH_STUB_LOG"
SH
chmod +x "$BIN_DIR/wh-stub"

cat >"$BIN_DIR/yard-entrypoint-stub" <<'SH'
#!/bin/sh
set -eu
jq -n \
    --arg claude_oauth "${CLAUDE_CODE_OAUTH_TOKEN-__UNSET__}" \
    --arg anthropic_key "${ANTHROPIC_API_KEY-__UNSET__}" \
    --arg llm_token_file "${YARD_LLM_TOKEN_FILE-__UNSET__}" \
    --arg gac "${GOOGLE_APPLICATION_CREDENTIALS-__UNSET__}" \
    --arg agy_adc "${AGY_ADC_AUTH-__UNSET__}" \
    --arg egress_inject "${YARD_EGRESS_INJECT-__UNSET__}" \
    --arg egress_ca "${YARD_EGRESS_CA_FILE-__UNSET__}" \
    --arg ssl_cert "${SSL_CERT_FILE-__UNSET__}" \
    --arg args "$*" \
    '{
        CLAUDE_CODE_OAUTH_TOKEN: $claude_oauth,
        ANTHROPIC_API_KEY: $anthropic_key,
        YARD_LLM_TOKEN_FILE: $llm_token_file,
        GOOGLE_APPLICATION_CREDENTIALS: $gac,
        AGY_ADC_AUTH: $agy_adc,
        YARD_EGRESS_INJECT: $egress_inject,
        YARD_EGRESS_CA_FILE: $egress_ca,
        SSL_CERT_FILE: $ssl_cert,
        args: $args
    }' >"$YARD_STUB_OUT"
SH
chmod +x "$BIN_DIR/yard-entrypoint-stub"

run_entrypoint() {
    local home_dir="$1" files_dir="$2" wh_log="$3" out_json="$4"
    shift 4
    env -i \
        PATH="$PATH" \
        HOME="$home_dir" \
        YARD_FILES_DIR="$files_dir" \
        YARD_ENTRYPOINT_BIN="$BIN_DIR/yard-entrypoint-stub" \
        WH_BIN="$BIN_DIR/wh-stub" \
        WH_STUB_LOG="$wh_log" \
        YARD_STUB_OUT="$out_json" \
        "$@" \
        sh "$ENTRYPOINT"
}

# ---- Test 1: Zero-secret Yard 0.2 mode ------------------------------------------------
t1="$TMP_ROOT/t1-zero-secret"
mkdir -p "$t1/home" "$t1/files"
printf '%s\n' '-----BEGIN CERTIFICATE-----' 'DUMMY' '-----END CERTIFICATE-----' >"$t1/ca.pem"

env -i \
    PATH="$PATH" \
    HOME="$t1/home" \
    YARD_FILES_DIR="$t1/files" \
    YARD_LLM_TOKEN_FILE="$t1/files/token" \
    YARD_EGRESS_INJECT="anthropic,codex,google" \
    YARD_EGRESS_CA_FILE="$t1/ca.pem" \
    YARD_ENTRYPOINT_BIN="$BIN_DIR/yard-entrypoint-stub" \
    WH_BIN="$BIN_DIR/wh-stub" \
    WH_STUB_LOG="$t1/wh.log" \
    YARD_STUB_OUT="$t1/out.json" \
    sh "$ENTRYPOINT" --extra-arg hello

assert_eq "zero-secret: CLAUDE_CODE_OAUTH_TOKEN left unset" \
    "$(jq -r '.CLAUDE_CODE_OAUTH_TOKEN' "$t1/out.json")" "__UNSET__"
assert_eq "zero-secret: ANTHROPIC_API_KEY left unset" \
    "$(jq -r '.ANTHROPIC_API_KEY' "$t1/out.json")" "__UNSET__"
assert_eq "zero-secret: GOOGLE_APPLICATION_CREDENTIALS left unset" \
    "$(jq -r '.GOOGLE_APPLICATION_CREDENTIALS' "$t1/out.json")" "__UNSET__"
assert_eq "zero-secret: AGY_ADC_AUTH left unset" \
    "$(jq -r '.AGY_ADC_AUTH' "$t1/out.json")" "__UNSET__"
assert_eq "zero-secret: YARD_LLM_TOKEN_FILE preserved" \
    "$(jq -r '.YARD_LLM_TOKEN_FILE' "$t1/out.json")" "$t1/files/token"
assert_eq "zero-secret: YARD_EGRESS_INJECT preserved" \
    "$(jq -r '.YARD_EGRESS_INJECT' "$t1/out.json")" "anthropic,codex,google"
assert_eq "zero-secret: YARD_EGRESS_CA_FILE preserved" \
    "$(jq -r '.YARD_EGRESS_CA_FILE' "$t1/out.json")" "$t1/ca.pem"
assert_eq "zero-secret: SSL_CERT_FILE delegated to yard-entrypoint" \
    "$(jq -r '.SSL_CERT_FILE' "$t1/out.json")" "__UNSET__"
assert_eq "zero-secret: CLI args passed through to yard-entrypoint" \
    "$(jq -r '.args' "$t1/out.json")" "--extra-arg hello"

assert_file_absent "zero-secret: ~/.claude/.credentials.json untouched" \
    "$t1/home/.claude/.credentials.json"
assert_file_absent "zero-secret: ~/.codex/auth.json untouched for yard-entrypoint" \
    "$t1/home/.codex/auth.json"
assert_file_absent "zero-secret: antigravity-oauth-token-unified untouched for yard-entrypoint" \
    "$t1/home/.gemini/antigravity-cli/antigravity-oauth-token-unified"
assert_file_absent "zero-secret: antigravity-oauth-token untouched" \
    "$t1/home/.gemini/antigravity-cli/antigravity-oauth-token"
assert_file_absent "zero-secret: antigravity-oauth-token-unified-session untouched" \
    "$t1/home/.gemini/antigravity-cli/antigravity-oauth-token-unified-session"

if grep -q 'codex_hooks = true' "$t1/home/.codex/config.toml"; then
    pass "zero-secret: ~/.codex/config.toml enables codex_hooks"
else
    fail "zero-secret: ~/.codex/config.toml missing codex_hooks = true"
fi

assert_eq "zero-secret: agy settings onboardingComplete=true" \
    "$(jq -r '[.colorScheme, .onboardingComplete] | @tsv' "$t1/home/.gemini/antigravity-cli/settings.json")" \
    "$(printf 'terminal\ttrue')"
assert_eq "zero-secret: agy onboarding flags all true" \
    "$(jq -r '[.onboardingComplete, .consumerOnboardingComplete, .enterpriseOnboardingComplete] | @tsv' "$t1/home/.gemini/antigravity-cli/onboarding.json")" \
    "$(printf 'true\ttrue\ttrue')"
assert_eq "zero-secret: wh hooks/skill install invoked once each" \
    "$(tr '\n' ',' <"$t1/wh.log")" "hooks install,skill install,"
assert_eq "zero-secret: ~/.yard/wh-setup stamped" \
    "$(cat "$t1/home/.yard/wh-setup")" "wh 0.1.0-test"

# ---- Test 2: Idempotent second boot ---------------------------------------------------
jq '.colorScheme = "solarized"' "$t1/home/.gemini/antigravity-cli/settings.json" \
    >"$t1/home/.gemini/antigravity-cli/settings.json.tmp"
mv "$t1/home/.gemini/antigravity-cli/settings.json.tmp" \
    "$t1/home/.gemini/antigravity-cli/settings.json"

run_entrypoint "$t1/home" "$t1/files" "$t1/wh.log" "$t1/out2.json" \
    YARD_EGRESS_INJECT="anthropic,codex,google"

assert_eq "idempotent reboot: wh hooks/skill install not re-run when wh-setup matches" \
    "$(wc -l <"$t1/wh.log" | tr -d ' ')" "2"
assert_eq "idempotent reboot: custom agy colorScheme preserved" \
    "$(jq -r '.colorScheme' "$t1/home/.gemini/antigravity-cli/settings.json")" "solarized"
assert_eq "idempotent reboot: onboardingComplete stays true" \
    "$(jq -r '.onboardingComplete' "$t1/home/.gemini/antigravity-cli/settings.json")" "true"

# ---- Test 3: Legacy direct-file mode (Yard 0.1 compatibility) -------------------------
t3="$TMP_ROOT/t3-legacy"
mkdir -p "$t3/home" "$t3/files"
printf '  dummy-oauth-token-value  \r\n' >"$t3/files/oauth-token"
printf '{"claudeAiOauth":{"accessToken":"dummy"}}\n' >"$t3/files/claude-credentials"
printf '{"auth_mode":"chatgpt","tokens":{"access_token":"dummy-codex","refresh_token":""}}\n' >"$t3/files/codex-auth"
printf '{"access_token":"dummy-google","refresh_token":""}\n' >"$t3/files/agy-oauth-token-unified"
printf '{"type":"authorized_user","client_id":"dummy"}\n' >"$t3/files/agy-adc"

run_entrypoint "$t3/home" "$t3/files" "$t3/wh.log" "$t3/out.json" \
    ANTHROPIC_API_KEY="stale-api-key-must-be-unset"

assert_eq "legacy: CLAUDE_CODE_OAUTH_TOKEN exported and trimmed" \
    "$(jq -r '.CLAUDE_CODE_OAUTH_TOKEN' "$t3/out.json")" "dummy-oauth-token-value"
assert_eq "legacy: ANTHROPIC_API_KEY unset when oauth-token present" \
    "$(jq -r '.ANTHROPIC_API_KEY' "$t3/out.json")" "__UNSET__"
assert_eq "legacy: YARD_LLM_TOKEN_FILE disabled alongside oauth-token" \
    "$(jq -r '.YARD_LLM_TOKEN_FILE' "$t3/out.json")" "$t3/files/.disabled-oauth"
assert_eq "legacy: GOOGLE_APPLICATION_CREDENTIALS exported for agy-adc" \
    "$(jq -r '.GOOGLE_APPLICATION_CREDENTIALS' "$t3/out.json")" "$t3/files/agy-adc"
assert_eq "legacy: AGY_ADC_AUTH exported as true" \
    "$(jq -r '.AGY_ADC_AUTH' "$t3/out.json")" "true"

assert_file_mode_0600 "legacy: ~/.claude/.credentials.json mode 0600" \
    "$t3/home/.claude/.credentials.json"
assert_file_mode_0600 "legacy: ~/.codex/auth.json mode 0600" \
    "$t3/home/.codex/auth.json"
assert_file_mode_0600 "legacy: antigravity-oauth-token-unified mode 0600" \
    "$t3/home/.gemini/antigravity-cli/antigravity-oauth-token-unified"
assert_file_mode_0600 "legacy: antigravity-oauth-token-unified-session mode 0600" \
    "$t3/home/.gemini/antigravity-cli/antigravity-oauth-token-unified-session"

# Verify rotated codex-auth updates on second boot with 0600 permissions.
printf '{"auth_mode":"chatgpt","tokens":{"access_token":"rotated-codex","refresh_token":""}}\n' >"$t3/files/codex-auth"
run_entrypoint "$t3/home" "$t3/files" "$t3/wh.log" "$t3/out2.json"
assert_eq "legacy reboot: rotated codex-auth synced to ~/.codex/auth.json" \
    "$(jq -r '.tokens.access_token' "$t3/home/.codex/auth.json")" "rotated-codex"
assert_file_mode_0600 "legacy reboot: rotated ~/.codex/auth.json keeps mode 0600" \
    "$t3/home/.codex/auth.json"

# ---- Test 4: Legacy YARD_LLM_TOKEN_FILE OAuth guard vs API key passthrough ------------
t4a="$TMP_ROOT/t4a-token-oauth"
mkdir -p "$t4a/home" "$t4a/files"
printf 'sk-ant-oat01-dummy-legacy-slot\n' >"$t4a/files/token"

run_entrypoint "$t4a/home" "$t4a/files" "$t4a/wh.log" "$t4a/out.json" \
    YARD_LLM_TOKEN_FILE="$t4a/files/token" \
    ANTHROPIC_API_KEY="must-be-cleared"

assert_eq "legacy token OAuth guard: CLAUDE_CODE_OAUTH_TOKEN exported" \
    "$(jq -r '.CLAUDE_CODE_OAUTH_TOKEN' "$t4a/out.json")" "sk-ant-oat01-dummy-legacy-slot"
assert_eq "legacy token OAuth guard: ANTHROPIC_API_KEY unset" \
    "$(jq -r '.ANTHROPIC_API_KEY' "$t4a/out.json")" "__UNSET__"
assert_eq "legacy token OAuth guard: YARD_LLM_TOKEN_FILE disabled" \
    "$(jq -r '.YARD_LLM_TOKEN_FILE' "$t4a/out.json")" "$t4a/files/.disabled-oauth"

t4b="$TMP_ROOT/t4b-token-apikey"
mkdir -p "$t4b/home" "$t4b/files"
printf 'sk-ant-api03-dummy-key-slot\n' >"$t4b/files/token"

run_entrypoint "$t4b/home" "$t4b/files" "$t4b/wh.log" "$t4b/out.json" \
    YARD_LLM_TOKEN_FILE="$t4b/files/token"

assert_eq "legacy token API key: CLAUDE_CODE_OAUTH_TOKEN left unset" \
    "$(jq -r '.CLAUDE_CODE_OAUTH_TOKEN' "$t4b/out.json")" "__UNSET__"
assert_eq "legacy token API key: YARD_LLM_TOKEN_FILE passed through for apiKeyHelper" \
    "$(jq -r '.YARD_LLM_TOKEN_FILE' "$t4b/out.json")" "$t4b/files/token"

# ---- Test 5: Stale PVC secret scrub on Yard 0.1 -> 0.2 upgrade ------------------------
t5="$TMP_ROOT/t5-pvc-upgrade"
mkdir -p "$t5/home/.claude" "$t5/home/.codex" "$t5/home/.gemini/antigravity-cli" "$t5/files"
printf '{"claudeAiOauth":{"accessToken":"stale-claude"}}\n' >"$t5/home/.claude/.credentials.json"
printf '{"auth_mode":"chatgpt","tokens":{"access_token":"stale-codex","refresh_token":"stale-rt"}}\n' >"$t5/home/.codex/auth.json"
printf '{"access_token":"stale-google-u","refresh_token":"stale-rt"}\n' >"$t5/home/.gemini/antigravity-cli/antigravity-oauth-token-unified"
printf '{"access_token":"stale-google-l","refresh_token":"stale-rt"}\n' >"$t5/home/.gemini/antigravity-cli/antigravity-oauth-token"

# 5a. Without YARD_EGRESS_INJECT (legacy Yard 0.1 boot), existing PVC files are preserved.
run_entrypoint "$t5/home" "$t5/files" "$t5/wh.log" "$t5/out-legacy.json"
if [[ -s "$t5/home/.claude/.credentials.json" \
    && -s "$t5/home/.codex/auth.json" \
    && -s "$t5/home/.gemini/antigravity-cli/antigravity-oauth-token-unified" \
    && -s "$t5/home/.gemini/antigravity-cli/antigravity-oauth-token" ]]; then
    pass "pvc-upgrade: legacy boot without YARD_EGRESS_INJECT preserves existing PVC files"
else
    fail "pvc-upgrade: legacy boot unexpectedly removed PVC files"
fi

# 5b. Partial YARD_EGRESS_INJECT=anthropic scrubs only Claude credentials.
run_entrypoint "$t5/home" "$t5/files" "$t5/wh.log" "$t5/out-partial.json" \
    YARD_EGRESS_INJECT="anthropic"
assert_file_absent "pvc-upgrade: YARD_EGRESS_INJECT=anthropic scrubs stale ~/.claude/.credentials.json" \
    "$t5/home/.claude/.credentials.json"
if [[ -s "$t5/home/.codex/auth.json" \
    && -s "$t5/home/.gemini/antigravity-cli/antigravity-oauth-token-unified" \
    && -s "$t5/home/.gemini/antigravity-cli/antigravity-oauth-token" ]]; then
    pass "pvc-upgrade: YARD_EGRESS_INJECT=anthropic leaves non-injected provider files intact"
else
    fail "pvc-upgrade: YARD_EGRESS_INJECT=anthropic scrubbed non-injected provider files"
fi

# 5c. Full YARD_EGRESS_INJECT=anthropic,codex,google with empty /run/yard/files scrubs all stale PVC secrets.
printf '{"claudeAiOauth":{"accessToken":"stale-claude-2"}}\n' >"$t5/home/.claude/.credentials.json"
run_entrypoint "$t5/home" "$t5/files" "$t5/wh.log" "$t5/out-full.json" \
    YARD_EGRESS_INJECT="anthropic,codex,google"
assert_file_absent "pvc-upgrade: full inject scrubs stale ~/.claude/.credentials.json" \
    "$t5/home/.claude/.credentials.json"
assert_file_absent "pvc-upgrade: full inject scrubs stale ~/.codex/auth.json" \
    "$t5/home/.codex/auth.json"
assert_file_absent "pvc-upgrade: full inject scrubs stale antigravity-oauth-token-unified" \
    "$t5/home/.gemini/antigravity-cli/antigravity-oauth-token-unified"
assert_file_absent "pvc-upgrade: full inject scrubs stale antigravity-oauth-token" \
    "$t5/home/.gemini/antigravity-cli/antigravity-oauth-token"

# 5d. Hybrid mode: when a legacy file slot IS mounted alongside YARD_EGRESS_INJECT, sync preserves it.
printf '{"auth_mode":"chatgpt","tokens":{"access_token":"direct-slot-codex","refresh_token":""}}\n' >"$t5/files/codex-auth"
run_entrypoint "$t5/home" "$t5/files" "$t5/wh.log" "$t5/out-hybrid.json" \
    YARD_EGRESS_INJECT="anthropic,codex,google"
assert_eq "pvc-upgrade: mounted legacy codex-auth slot synced instead of scrubbed" \
    "$(jq -r '.tokens.access_token' "$t5/home/.codex/auth.json")" "direct-slot-codex"
assert_file_mode_0600 "pvc-upgrade: mounted legacy codex-auth keeps mode 0600" \
    "$t5/home/.codex/auth.json"

printf '\nSummary: %d passed, %d failed\n' "$passed" "$failed"
[[ "$failed" -eq 0 ]]
