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

use anyhow::{Context, Result, anyhow};
use clap::Subcommand;
use std::path::PathBuf;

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
}

/// CLI entrypoint for `wh yard`.
pub fn run(cmd: YardCmd) -> Result<()> {
    match cmd {
        YardCmd::Serve { config } => {
            let path = config
                .or_else(|| std::env::var_os("WH_YARD_CONFIG").filter(|v| !v.is_empty()).map(PathBuf::from))
                .ok_or_else(|| anyhow!("pass --config <PATH> or set WH_YARD_CONFIG"))?;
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
    }
}
