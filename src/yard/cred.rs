//! In-cluster sandbox credential refresh endpoint (`D4`).
//!
//! Each sandbox worker's `whsbx1.` bearer credential is short-lived (default
//! 8 minutes, strictly within the control plane's 10-minute `exp` ceiling /
//! 15-minute total lifetime). When a sandbox worker starts or approaches expiry,
//! it POSTs a [`CredRequest`] signed by its private ML-DSA-65 (or legacy
//! Ed25519) receipt key to `POST /v1/credential`.
//!
//! The connector checks:
//! 1. Provider ID matches this connector and timestamp is within ±5 minutes.
//! 2. Yard reports the sandbox belongs to this provider (`wheelhouse.provider`
//!    label) and is currently `starting` or `ready`.
//! 3. Signature verifies against the sandbox's `wheelhouse.receipt-key` (+
//!    optional `wheelhouse.receipt-pubkey`) annotation.
//! 4. Returns a freshly minted `whsbx1.` bearer credential signed by this
//!    connector's ML-DSA-65 provider key.

use anyhow::{Context, Result};
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::json;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::sync::Notify;

use super::api::YardClient;
use super::connector::{ANN_RECEIPT_KEY, ANN_RECEIPT_PUBKEY, LABEL_PROVIDER};
use crate::control::enroll::{self, SandboxClaim};
use crate::execution::ids::{ControlId, ProviderId};
use crate::record::keys::Key;
use crate::worker::sandbox::{CredRequest, CredResponse, cred_req_lines};

/// Maximum clock skew accepted on sandbox credential refresh requests (±5 min).
const MAX_SKEW_MS: i64 = 5 * 60 * 1000;
/// Default credential TTL (8 min, inside the control plane's 600 s `SANDBOX_MAX_S`).
pub const DEFAULT_CRED_TTL_SECS: i64 = 480;

#[derive(Clone)]
pub struct CredState {
    pub control: ControlId,
    pub provider: ProviderId,
    pub provider_key: Arc<Key>,
    pub yard: YardClient,
    pub ttl_secs: i64,
}

fn err(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(json!({ "error": msg.into() }))).into_response()
}

async fn healthz() -> impl IntoResponse {
    (StatusCode::OK, Json(json!({ "ok": true })))
}

async fn issue_credential(State(st): State<CredState>, Json(req): Json<CredRequest>) -> Response {
    if req.provider != st.provider {
        return err(StatusCode::FORBIDDEN, "provider id mismatch");
    }
    if !enroll::sandbox_name_ok(&req.sandbox) {
        return err(StatusCode::BAD_REQUEST, "invalid sandbox name");
    }
    let now_ms = crate::time::unix_ms();
    if (now_ms - req.ts).abs() > MAX_SKEW_MS {
        return err(StatusCode::UNAUTHORIZED, "credential request timestamp outside 5-minute window");
    }
    let sb = match st.yard.get_sandbox(&req.sandbox).await {
        Ok(Some(s)) => s,
        Ok(None) => return err(StatusCode::NOT_FOUND, "sandbox not found in Yard"),
        Err(e) => {
            say!("yard cred: reading sandbox {} failed: {e:#}", req.sandbox);
            return err(StatusCode::BAD_GATEWAY, "Yard API unavailable");
        }
    };
    if sb.labels.get(LABEL_PROVIDER).map(String::as_str) != Some(st.provider.hex().as_str()) {
        return err(StatusCode::FORBIDDEN, "sandbox does not belong to this provider");
    }
    if !sb.phase.has_pod() {
        return err(StatusCode::FORBIDDEN, format!("sandbox {} is {:?}, not starting/ready", req.sandbox, sb.phase));
    }
    let Some(rk) = sb.annotations.get(ANN_RECEIPT_KEY) else {
        return err(StatusCode::FORBIDDEN, "sandbox has no receipt-key annotation");
    };
    let rpk = sb.annotations.get(ANN_RECEIPT_PUBKEY).map(String::as_str);
    let pk = match crate::crypto::PublicKey::from_wire(rk, rpk) {
        Ok(pk) => pk,
        Err(e) => return err(StatusCode::FORBIDDEN, format!("sandbox receipt key invalid: {e}")),
    };
    let lines = cred_req_lines(req.provider, &req.sandbox, req.boot, req.ts);
    if !enroll::verify_lines_with(&pk, &lines, &req.sig) {
        return err(StatusCode::UNAUTHORIZED, "invalid receipt key signature");
    }

    let ttl = st.ttl_secs.clamp(60, enroll::SANDBOX_MAX_S);
    let exp = (now_ms / 1000) + ttl;
    let claim = SandboxClaim {
        v: 1,
        control: st.control,
        provider: st.provider,
        sandbox: req.sandbox.clone(),
        worker: enroll::sandbox_worker(st.provider, &req.sandbox),
        boot: req.boot,
        rk: enroll::receipt_key_fingerprint_pk(&pk),
        exp,
    };
    let token = enroll::sandbox_credential(&st.provider_key, &claim);
    (StatusCode::OK, Json(CredResponse { token, exp })).into_response()
}

/// Bind and spawn the in-cluster credential server, returning its bound local address.
pub async fn start_cred_server(listen: &str, state: CredState, shutdown: Arc<Notify>) -> Result<(SocketAddr, tokio::task::JoinHandle<()>)> {
    let listener = tokio::net::TcpListener::bind(listen).await.with_context(|| format!("binding Yard credential server on {listen}"))?;
    let local = listener.local_addr()?;
    let app = Router::new().route("/v1/credential", post(issue_credential)).route("/healthz", get(healthz)).with_state(state);
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                shutdown.notified().await;
            })
            .await;
    });
    Ok((local, handle))
}
