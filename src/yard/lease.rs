//! Minimal Kubernetes `coordination.k8s.io/v1` Lease holder for single-replica
//! `wh yard serve` leader election.
//!
//! Fleet v2 quarantines a provider seen from two concurrent boots taking turns.
//! Pairing `strategy: Recreate` on the Deployment with a Kubernetes Lease held
//! before registering guarantees that an old pod finishes shutting down (or
//! loses its lease) before a replacement registers with the control plane.
//!
//! Uses only the pod's in-cluster ServiceAccount token and CA certificate plus
//! `reqwest` — no Kubernetes client crate required.

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;

const SA_TOKEN_PATH: &str = "/var/run/secrets/kubernetes.io/serviceaccount/token";
const SA_CA_PATH: &str = "/var/run/secrets/kubernetes.io/serviceaccount/ca.crt";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LeaseConfig {
    pub namespace: String,
    pub name: String,
    /// Holder identity (defaults to `$HOSTNAME` or random boot id).
    #[serde(default)]
    pub holder: Option<String>,
    /// Lease duration in seconds (default 30).
    #[serde(default)]
    pub duration_secs: Option<u32>,
}

#[derive(Deserialize)]
struct LeaseObj {
    metadata: LeaseMeta,
    #[serde(default)]
    spec: LeaseSpec,
}

#[derive(Deserialize)]
struct LeaseMeta {
    #[serde(rename = "resourceVersion", default)]
    resource_version: Option<String>,
}

#[derive(Default, Deserialize)]
struct LeaseSpec {
    #[serde(rename = "holderIdentity", default)]
    holder_identity: Option<String>,
    #[serde(rename = "leaseDurationSeconds", default)]
    lease_duration_seconds: Option<i64>,
    #[serde(rename = "renewTime", default)]
    renew_time: Option<String>,
}

struct K8sClient {
    base: String,
    token_path: PathBuf,
    http: reqwest::Client,
}

impl K8sClient {
    fn in_cluster() -> Result<Self> {
        let host = std::env::var("KUBERNETES_SERVICE_HOST").context("KUBERNETES_SERVICE_HOST not set (not running in Kubernetes)")?;
        let port = std::env::var("KUBERNETES_SERVICE_PORT_HTTPS").or_else(|_| std::env::var("KUBERNETES_SERVICE_PORT")).unwrap_or_else(|_| "443".into());
        let host_fmt = if host.contains(':') && !host.starts_with('[') { format!("[{host}]") } else { host };
        let ca_pem = std::fs::read(SA_CA_PATH).with_context(|| format!("reading {SA_CA_PATH}"))?;
        let cert = reqwest::Certificate::from_pem(&ca_pem).context("parsing Kubernetes cluster CA PEM")?;
        let http = crate::crypto::http_client_builder().no_proxy().add_root_certificate(cert).connect_timeout(Duration::from_secs(10)).timeout(Duration::from_secs(15)).build()?;
        Ok(Self { base: format!("https://{host_fmt}:{port}"), token_path: PathBuf::from(SA_TOKEN_PATH), http })
    }

    fn bearer(&self) -> Result<String> {
        let tok = std::fs::read_to_string(&self.token_path).with_context(|| format!("reading {}", self.token_path.display()))?;
        Ok(format!("Bearer {}", tok.trim()))
    }
}

fn rfc3339_micros_now() -> String {
    let now = time::OffsetDateTime::now_utc();
    let fmt = time::format_description::parse_borrowed::<2>("[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:6]Z").expect("valid format");
    now.format(&fmt).unwrap_or_else(|_| crate::time::now_ms())
}

fn is_expired(spec: &LeaseSpec) -> bool {
    let Some(renew_s) = spec.renew_time.as_deref() else { return true };
    let Ok(renew) = time::OffsetDateTime::parse(renew_s, &time::format_description::well_known::Rfc3339) else {
        return true;
    };
    let dur = spec.lease_duration_seconds.unwrap_or(30).max(5);
    let expiry = renew + time::Duration::seconds(dur);
    time::OffsetDateTime::now_utc() >= expiry
}

/// Acquire the Kubernetes Lease, then spawn a background renewer that triggers
/// `on_lost` if leadership is ever lost.
pub async fn acquire_and_hold(cfg: LeaseConfig, shutdown: Arc<Notify>, on_lost: Arc<Notify>) -> Result<tokio::task::JoinHandle<()>> {
    let k8s = Arc::new(K8sClient::in_cluster()?);
    let holder = cfg
        .holder
        .clone()
        .or_else(|| std::env::var("HOSTNAME").ok().filter(|s| !s.is_empty()))
        .unwrap_or_else(|| format!("wh-yard-{}", crate::worker::journal::random_id().short()));
    let dur = cfg.duration_secs.unwrap_or(30).max(10);
    let ns = cfg.namespace.clone();
    let name = cfg.name.clone();

    say!("yard lease: acquiring {ns}/{name} as {holder} (ttl {dur}s)");
    loop {
        match try_acquire(&k8s, &ns, &name, &holder, dur).await {
            Ok(true) => break,
            Ok(false) => {
                tokio::select! {
                    _ = shutdown.notified() => bail!("shutdown while waiting for Kubernetes Lease {ns}/{name}"),
                    _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                }
            }
            Err(e) => {
                say!("yard lease: acquire error ({e:#}); retrying in 3s");
                tokio::select! {
                    _ = shutdown.notified() => bail!("shutdown while waiting for Kubernetes Lease {ns}/{name}"),
                    _ = tokio::time::sleep(Duration::from_secs(3)) => {}
                }
            }
        }
    }
    say!("yard lease: acquired {ns}/{name} as {holder}");

    let renew_every = Duration::from_secs((u64::from(dur) / 3).max(3));
    let handle = tokio::spawn(async move {
        let mut misses = 0u32;
        loop {
            tokio::select! {
                _ = shutdown.notified() => break,
                _ = tokio::time::sleep(renew_every) => {}
            }
            match try_acquire(&k8s, &ns, &name, &holder, dur).await {
                Ok(true) => {
                    misses = 0;
                }
                Ok(false) => {
                    say!("yard lease: lost leadership of {ns}/{name} to another holder; stopping connector");
                    on_lost.notify_waiters();
                    break;
                }
                Err(e) => {
                    misses += 1;
                    say!("yard lease: renew failed ({misses}): {e:#}");
                    if misses >= 3 {
                        say!("yard lease: unable to renew {ns}/{name} after {misses} tries; stepping down");
                        on_lost.notify_waiters();
                        break;
                    }
                }
            }
        }
    });
    Ok(handle)
}

async fn try_acquire(k8s: &K8sClient, ns: &str, name: &str, holder: &str, dur: u32) -> Result<bool> {
    let url = format!("{}/apis/coordination.k8s.io/v1/namespaces/{ns}/leases/{name}", k8s.base);
    let res = k8s.http.get(&url).header("authorization", k8s.bearer()?).send().await.with_context(|| format!("GET {url}"))?;
    let now = rfc3339_micros_now();
    if res.status() == reqwest::StatusCode::NOT_FOUND {
        let create_url = format!("{}/apis/coordination.k8s.io/v1/namespaces/{ns}/leases", k8s.base);
        let body = json!({
            "apiVersion": "coordination.k8s.io/v1",
            "kind": "Lease",
            "metadata": { "name": name, "namespace": ns },
            "spec": {
                "holderIdentity": holder,
                "leaseDurationSeconds": dur,
                "acquireTime": now,
                "renewTime": now,
                "leaseTransitions": 0,
            }
        });
        let cr = k8s.http.post(&create_url).header("authorization", k8s.bearer()?).json(&body).send().await?;
        return match cr.status().as_u16() {
            200 | 201 => Ok(true),
            409 => Ok(false),
            code => Err(anyhow!("creating Lease {ns}/{name} returned {code}")),
        };
    }
    if !res.status().is_success() {
        bail!("GET Lease {ns}/{name} returned {}", res.status().as_u16());
    }
    let lease: LeaseObj = res.json().await.context("decoding Lease")?;
    let mine = lease.spec.holder_identity.as_deref() == Some(holder);
    if !mine && !is_expired(&lease.spec) {
        return Ok(false);
    }
    let rv = lease.metadata.resource_version.ok_or_else(|| anyhow!("Lease missing resourceVersion"))?;
    let body = json!({
        "apiVersion": "coordination.k8s.io/v1",
        "kind": "Lease",
        "metadata": { "name": name, "namespace": ns, "resourceVersion": rv },
        "spec": {
            "holderIdentity": holder,
            "leaseDurationSeconds": dur,
            "acquireTime": if mine { lease.spec.renew_time.as_deref().unwrap_or(&now) } else { &now },
            "renewTime": now,
        }
    });
    let pr = k8s.http.put(&url).header("authorization", k8s.bearer()?).json(&body).send().await?;
    match pr.status().as_u16() {
        200 => Ok(true),
        409 => Ok(false),
        code => Err(anyhow!("updating Lease {ns}/{name} returned {code}")),
    }
}
