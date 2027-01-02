//! Kubernetes / Yard sandbox provider integration (`wh yard serve`).
//!
//! Wheelhouse depends only on Yard's public HTTP API v0; Yard remains
//! completely standalone with zero Wheelhouse dependencies.

pub mod api;
pub mod codex_auth;
pub mod connector;
pub mod cred;
pub mod lease;
pub mod relay;
#[cfg(test)]
mod tests;

use anyhow::{Context, Result, anyhow, bail};
use clap::Subcommand;
use serde::Serialize;
use std::collections::BTreeSet;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// `wh yard` subcommands.
#[derive(Subcommand)]
pub enum YardCmd {
    /// Run the in-cluster Yard sandbox-provider connector (provider protocol,
    /// ML-DSA-65 sandbox credential refresh server, and TCP TLS-passthrough relay).
    Serve {
        /// Path to the JSON connector config (or set `WH_YARD_CONFIG`).
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Read-only diagnostics for a Yard connector config, token file, Yard API,
    /// templates, optional SOCKS5 proxy, and state directory.
    Doctor {
        /// Path to the JSON connector config (or set `WH_YARD_CONFIG`).
        #[arg(long)]
        config: Option<PathBuf>,
        /// Output diagnostics as JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct YardDoctorCheck {
    pub check: String,
    pub level: String, // "ok" | "warn" | "bad"
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct YardDoctorReport {
    pub ok: bool,
    pub bad: usize,
    pub warn: usize,
    pub checks: Vec<YardDoctorCheck>,
}

fn config_path(config: Option<PathBuf>) -> Result<PathBuf> {
    config.or_else(|| std::env::var_os("WH_YARD_CONFIG").filter(|v| !v.is_empty()).map(PathBuf::from)).ok_or_else(|| anyhow!("pass --config <PATH> or set WH_YARD_CONFIG"))
}

#[cfg(unix)]
fn is_dir_writable_readonly(dir: &Path) -> bool {
    let target = if dir.exists() { dir } else { dir.parent().unwrap_or(dir) };
    let Ok(meta) = std::fs::metadata(target) else { return false };
    if !meta.is_dir() {
        return false;
    }
    !meta.permissions().readonly() && (meta.permissions().mode() & 0o222 != 0)
}

#[cfg(not(unix))]
fn is_dir_writable_readonly(dir: &Path) -> bool {
    let target = if dir.exists() { dir } else { dir.parent().unwrap_or(dir) };
    std::fs::metadata(target).is_ok_and(|m| m.is_dir() && !m.permissions().readonly())
}

/// Run read-only diagnostics for a Yard connector configuration (never prints secrets).
pub async fn doctor(path: &Path) -> YardDoctorReport {
    let mut checks: Vec<YardDoctorCheck> = Vec::new();
    let push = |checks: &mut Vec<YardDoctorCheck>, check: &str, level: &str, text: String, fix: Option<String>| {
        checks.push(YardDoctorCheck { check: check.into(), level: level.into(), text, fix });
    };

    // 1. Validate ConnectorConfig JSON and pool mappings.
    let cfg = match connector::ConnectorConfig::load(path) {
        Ok(c) => {
            push(&mut checks, "config", "ok", format!("valid config for provider {:?} ({} pool(s))", c.provider_label, c.pools.len()), None);
            c
        }
        Err(e) => {
            push(
                &mut checks,
                "config",
                "bad",
                format!("config {} failed validation: {}", path.display(), crate::runtime::redact_secrets(&format!("{e:#}"))),
                Some("fix the connector JSON config and re-run `wh yard doctor`".into()),
            );
            return YardDoctorReport { ok: false, bad: 1, warn: 0, checks };
        }
    };

    // 2. Check yard_token_file readability and permissions (never print token content).
    match std::fs::metadata(&cfg.yard_token_file) {
        Ok(meta) => {
            if !meta.is_file() {
                push(
                    &mut checks,
                    "yard_token",
                    "bad",
                    format!("yard_token_file {} is not a regular file", cfg.yard_token_file.display()),
                    Some("mount a valid Yard tenant token file".into()),
                );
            } else {
                match std::fs::read_to_string(&cfg.yard_token_file) {
                    Ok(raw) if raw.trim().is_empty() => {
                        push(
                            &mut checks,
                            "yard_token",
                            "bad",
                            format!("yard_token_file {} is empty", cfg.yard_token_file.display()),
                            Some("populate the Yard tenant token secret".into()),
                        );
                    }
                    Ok(_) => {
                        #[cfg(unix)]
                        let mode = meta.permissions().mode() & 0o777;
                        #[cfg(unix)]
                        if mode & 0o077 != 0 && mode != 0o440 {
                            push(
                                &mut checks,
                                "yard_token",
                                "warn",
                                format!("yard_token_file {} is readable with mode {:04o} (recommend 0600 or 0440)", cfg.yard_token_file.display(), mode),
                                Some(format!("chmod 600 {}", cfg.yard_token_file.display())),
                            );
                        } else {
                            push(&mut checks, "yard_token", "ok", format!("yard_token_file {} readable (mode {:04o})", cfg.yard_token_file.display(), mode), None);
                        }
                        #[cfg(not(unix))]
                        push(&mut checks, "yard_token", "ok", format!("yard_token_file {} readable", cfg.yard_token_file.display()), None);
                    }
                    Err(e) => {
                        push(
                            &mut checks,
                            "yard_token",
                            "bad",
                            format!("cannot read yard_token_file {}: {e}", cfg.yard_token_file.display()),
                            Some("check file ownership and permissions".into()),
                        );
                    }
                }
            }
        }
        Err(e) => {
            push(
                &mut checks,
                "yard_token",
                "bad",
                format!("yard_token_file {} unavailable: {e}", cfg.yard_token_file.display()),
                Some("mount the Yard tenant token Secret at yard_token_file".into()),
            );
        }
    }

    // 3. Check state_dir writability (read-only metadata inspection; never creates or mutates files).
    if is_dir_writable_readonly(&cfg.state_dir) {
        let note = if cfg.state_dir.exists() { "writable" } else { "parent directory writable (not yet created)" };
        push(&mut checks, "state_dir", "ok", format!("state_dir {} {note}", cfg.state_dir.display()), None);
    } else {
        push(
            &mut checks,
            "state_dir",
            "bad",
            format!("state_dir {} is not writable", cfg.state_dir.display()),
            Some("mount a writable PVC at state_dir with matching fsGroup/permissions".into()),
        );
    }

    // 4. Probe Yard API /healthz and /v1/templates, verifying every configured pool.template exists.
    match api::YardClient::new(&cfg.yard_url, cfg.yard_token_file.clone()) {
        Ok(yard) => {
            match yard.healthz().await {
                Ok(()) => push(&mut checks, "yard_healthz", "ok", format!("Yard {} /healthz ok", cfg.yard_url), None),
                Err(e) => push(
                    &mut checks,
                    "yard_healthz",
                    "warn",
                    format!("Yard /healthz check failed: {}", crate::runtime::redact_secrets(&format!("{e:#}"))),
                    Some("verify yard_url and Yard server pod health".into()),
                ),
            }
            match yard.templates().await {
                Ok(templates) => {
                    let available: BTreeSet<&str> = templates.iter().map(|t| t.name.as_str()).collect();
                    let missing: Vec<String> =
                        cfg.pools.iter().filter(|p| !available.contains(p.template.as_str())).map(|p| format!("{} (template {})", p.pool, p.template)).collect();
                    if missing.is_empty() {
                        push(
                            &mut checks,
                            "yard_templates",
                            "ok",
                            format!("Yard /v1/templates ok ({} template(s); all {} configured pool(s) matched)", templates.len(), cfg.pools.len()),
                            None,
                        );
                    } else {
                        push(
                            &mut checks,
                            "yard_templates",
                            "bad",
                            format!("configured pool template(s) missing from Yard: {}", missing.join(", ")),
                            Some("apply the Yard SandboxTemplate manifests or fix pool.template names in config".into()),
                        );
                    }
                }
                Err(e) => {
                    push(
                        &mut checks,
                        "yard_templates",
                        "bad",
                        format!("Yard /v1/templates failed: {}", crate::runtime::redact_secrets(&format!("{e:#}"))),
                        Some("check yard_url, Yard API availability, and yard_token_file scopes (read,manage)".into()),
                    );
                }
            }
        }
        Err(e) => {
            push(&mut checks, "yard_api", "bad", format!("invalid yard_url {:?}: {e:#}", cfg.yard_url), Some("set yard_url to http:// or https://".into()));
        }
    }

    // 5. Check control_socks5 TCP reachability when configured.
    if let Some(socks5) = cfg.control_socks5.as_deref() {
        match connector::check_socks5(socks5).await {
            Ok(()) => push(&mut checks, "control_socks5", "ok", format!("SOCKS5 proxy {socks5} reachable"), None),
            Err(e) => push(&mut checks, "control_socks5", "bad", format!("{e:#}"), Some("check the Tailscale userspace sidecar container and control_socks5 address".into())),
        }
    }

    let bad = checks.iter().filter(|c| c.level == "bad").count();
    let warn = checks.iter().filter(|c| c.level == "warn").count();
    YardDoctorReport { ok: bad == 0, bad, warn, checks }
}

/// CLI entrypoint for `wh yard`.
pub fn run(cmd: YardCmd) -> Result<()> {
    match cmd {
        YardCmd::Serve { config } => {
            let path = config_path(config)?;
            let cfg = connector::ConnectorConfig::load(&path)?;
            let rt = tokio::runtime::Runtime::new()?;
            rt.block_on(async move {
                let running = connector::start(cfg).await?;
                let sd = running.shutdown.clone();
                #[cfg(unix)]
                {
                    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).context("installing SIGTERM handler")?;
                    tokio::select! {
                        _ = sd.notified() => {}
                        _ = tokio::signal::ctrl_c() => {}
                        _ = sigterm.recv() => {}
                    }
                }
                #[cfg(not(unix))]
                {
                    tokio::select! {
                        _ = sd.notified() => {}
                        _ = tokio::signal::ctrl_c() => {}
                    }
                }
                running.stop();
                Ok(())
            })
        }
        YardCmd::Doctor { config, json } => {
            let path = config_path(config)?;
            let rt = tokio::runtime::Runtime::new()?;
            let report = rt.block_on(doctor(&path));
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                for c in &report.checks {
                    let mark = match c.level.as_str() {
                        "ok" => "✓",
                        "warn" => "!",
                        _ => "✗",
                    };
                    println!("  {mark} {:<14} {}", c.check, c.text);
                    if let Some(fix) = &c.fix {
                        println!("    {:<14} → {fix}", "");
                    }
                }
            }
            if !report.ok {
                bail!("yard doctor found {} error(s) and {} warning(s)", report.bad, report.warn);
            }
            Ok(())
        }
    }
}
