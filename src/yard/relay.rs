//! In-cluster TCP TLS-passthrough relay (`D3`) with optional RFC 1928 SOCKS5
//! upstream dialing (for a Tailscale userspace sidecar in the connector Pod).
//!
//! Sandboxes connect to this relay Service and negotiate TLS 1.3 directly with
//! the Wheelhouse control plane (`studio.<tailnet>.ts.net:7500`). The relay
//! never terminates TLS and never sees `whsbx1.` credentials or `whrun1_`
//! agent run tokens: it copies raw bytes between the inbound TCP stream and the
//! upstream TCP connection to the control plane.
//!
//! Because SOCKS5 `ATYP = 0x03` sends the control plane's hostname as a domain
//! name, Tailscale's userspace sidecar (`tailscaled --tun=userspace-networking
//! --socks5-server=localhost:1055`) resolves MagicDNS (`*.ts.net`) natively on
//! any Kubernetes cluster (kind on macOS, GKE, EKS, k3s, bare metal) without
//! host networking, `NET_ADMIN`, or CoreDNS changes.

use anyhow::{Context, Result, anyhow, bail};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, Semaphore};

/// Maximum concurrent tunneled TCP connections through one relay instance.
const MAX_CONNS: usize = 512;
/// Timeout for establishing the upstream TCP (or SOCKS5) connection.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// Parse `(host, port)` from an `http://` or `https://` URL.
pub fn parse_target_host_port(url: &str) -> Result<(String, u16)> {
    let (default_port, rest) = if let Some(r) = url.strip_prefix("https://") {
        (443u16, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (80u16, r)
    } else {
        bail!("control_url must start with http:// or https://: {url}");
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    anyhow::ensure!(!authority.is_empty(), "control_url has no host: {url}");
    if let Some(after) = authority.strip_prefix('[') {
        let end = after.find(']').ok_or_else(|| anyhow!("unclosed IPv6 literal in {url}"))?;
        let host = after[..end].to_string();
        let port = match after[end + 1..].strip_prefix(':') {
            Some(p) => p.parse::<u16>().with_context(|| format!("invalid port in {url}"))?,
            None => default_port,
        };
        return Ok((host, port));
    }
    match authority.rsplit_once(':') {
        Some((h, p)) => Ok((h.to_string(), p.parse::<u16>().with_context(|| format!("invalid port in {url}"))?)),
        None => Ok((authority.to_string(), default_port)),
    }
}

/// Dial `(target_host, target_port)` directly or via an RFC 1928 SOCKS5 proxy
/// (`host:port`, no-auth, domain-name `CONNECT` so Tailscale MagicDNS works).
pub async fn dial_upstream(target_host: &str, target_port: u16, socks5: Option<&str>) -> Result<TcpStream> {
    let fut = async {
        match socks5.map(str::trim).filter(|s| !s.is_empty()) {
            None => {
                let s = TcpStream::connect((target_host, target_port)).await.with_context(|| format!("connecting {target_host}:{target_port}"))?;
                let _ = s.set_nodelay(true);
                Ok(s)
            }
            Some(proxy) => dial_socks5(proxy, target_host, target_port).await,
        }
    };
    tokio::time::timeout(CONNECT_TIMEOUT, fut).await.map_err(|_| anyhow!("timed out connecting to {target_host}:{target_port}"))?
}

async fn dial_socks5(proxy: &str, target_host: &str, target_port: u16) -> Result<TcpStream> {
    let host_bytes = target_host.as_bytes();
    anyhow::ensure!(!host_bytes.is_empty() && host_bytes.len() <= 255, "SOCKS5 target hostname invalid length");
    let mut s = TcpStream::connect(proxy).await.with_context(|| format!("connecting to SOCKS5 proxy {proxy}"))?;
    let _ = s.set_nodelay(true);

    // 1. Greeting: VER=5, NMETHODS=1, METHOD=0 (no auth).
    s.write_all(&[0x05, 0x01, 0x00]).await.context("SOCKS5 greeting write")?;
    let mut greet_resp = [0u8; 2];
    s.read_exact(&mut greet_resp).await.context("SOCKS5 greeting read")?;
    anyhow::ensure!(greet_resp == [0x05, 0x00], "SOCKS5 proxy {proxy} refused no-auth handshake ({greet_resp:?})");

    // 2. CONNECT request: VER=5, CMD=1 (CONNECT), RSV=0, ATYP=3 (DOMAINNAME).
    let mut req = Vec::with_capacity(7 + host_bytes.len());
    req.extend_from_slice(&[0x05, 0x01, 0x00, 0x03, host_bytes.len() as u8]);
    req.extend_from_slice(host_bytes);
    req.extend_from_slice(&target_port.to_be_bytes());
    s.write_all(&req).await.context("SOCKS5 connect write")?;

    // 3. CONNECT reply: VER, REP, RSV, ATYP, BND.ADDR, BND.PORT.
    let mut head = [0u8; 4];
    s.read_exact(&mut head).await.context("SOCKS5 connect reply header")?;
    anyhow::ensure!(head[0] == 0x05, "SOCKS5 reply invalid version {}", head[0]);
    if head[1] != 0x00 {
        bail!("SOCKS5 proxy {proxy} failed to connect to {target_host}:{target_port} (reply code 0x{:02x})", head[1]);
    }
    let addr_len = match head[3] {
        0x01 => 4usize,
        0x04 => 16usize,
        0x03 => {
            let mut len = [0u8; 1];
            s.read_exact(&mut len).await.context("SOCKS5 reply domain len")?;
            len[0] as usize
        }
        other => bail!("SOCKS5 reply unknown ATYP 0x{other:02x}"),
    };
    let mut discard = vec![0u8; addr_len + 2];
    s.read_exact(&mut discard).await.context("SOCKS5 reply bind addr/port")?;
    Ok(s)
}

/// Bind and spawn the TCP passthrough relay, returning its bound local address.
pub async fn start_relay(listen: &str, target_host: String, target_port: u16, socks5: Option<String>, shutdown: Arc<Notify>) -> Result<(SocketAddr, tokio::task::JoinHandle<()>)> {
    let listener = TcpListener::bind(listen).await.with_context(|| format!("binding Yard TCP relay on {listen}"))?;
    let local = listener.local_addr()?;
    let sem = Arc::new(Semaphore::new(MAX_CONNS));
    let handle = tokio::spawn(async move {
        loop {
            let accepted = tokio::select! {
                _ = shutdown.notified() => break,
                res = listener.accept() => res,
            };
            let (mut inbound, _peer) = match accepted {
                Ok(v) => v,
                Err(e) => {
                    say!("yard relay accept error: {e}");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                }
            };
            let Ok(permit) = sem.clone().try_acquire_owned() else {
                drop(inbound);
                continue;
            };
            let host = target_host.clone();
            let proxy = socks5.clone();
            tokio::spawn(async move {
                let _permit = permit;
                let _ = inbound.set_nodelay(true);
                match dial_upstream(&host, target_port, proxy.as_deref()).await {
                    Ok(mut outbound) => {
                        let _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
                    }
                    Err(e) => {
                        say!("yard relay upstream dial failed: {e:#}");
                    }
                }
            });
        }
    });
    Ok((local, handle))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_https_and_http_targets() {
        assert_eq!(parse_target_host_port("https://studio.tail.ts.net:7500").unwrap(), ("studio.tail.ts.net".into(), 7500));
        assert_eq!(parse_target_host_port("https://studio.tail.ts.net").unwrap(), ("studio.tail.ts.net".into(), 443));
        assert_eq!(parse_target_host_port("http://127.0.0.1:7501/foo").unwrap(), ("127.0.0.1".into(), 7501));
        assert_eq!(parse_target_host_port("http://[::1]:7500").unwrap(), ("::1".into(), 7500));
    }

    #[tokio::test]
    async fn direct_relay_and_socks5_relay_forward_bytes() {
        // Echo upstream server.
        let echo_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let echo_addr = echo_listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = echo_listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 64];
                    if let Ok(n) = s.read(&mut buf).await {
                        let _ = s.write_all(&buf[..n]).await;
                    }
                });
            }
        });

        // 1. Direct TCP relay.
        let sd = Arc::new(Notify::new());
        let (relay_addr, h) = start_relay("127.0.0.1:0", "127.0.0.1".into(), echo_addr.port(), None, sd.clone()).await.unwrap();
        let mut c = TcpStream::connect(relay_addr).await.unwrap();
        c.write_all(b"hello-relay").await.unwrap();
        let mut out = [0u8; 11];
        c.read_exact(&mut out).await.unwrap();
        assert_eq!(&out, b"hello-relay");
        sd.notify_waiters();
        let _ = h.await;

        // 2. Minimal SOCKS5 server forwarding DOMAINNAME CONNECT to echo_addr.
        let socks_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let socks_addr = socks_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut s, _) = socks_listener.accept().await.unwrap();
            let mut g = [0u8; 3];
            s.read_exact(&mut g).await.unwrap();
            assert_eq!(g, [0x05, 0x01, 0x00]);
            s.write_all(&[0x05, 0x00]).await.unwrap();
            let mut hdr = [0u8; 5];
            s.read_exact(&mut hdr).await.unwrap();
            assert_eq!(&hdr[..4], &[0x05, 0x01, 0x00, 0x03]);
            let mut domain = vec![0u8; hdr[4] as usize];
            s.read_exact(&mut domain).await.unwrap();
            assert_eq!(domain, b"studio.tail.ts.net");
            let mut port_b = [0u8; 2];
            s.read_exact(&mut port_b).await.unwrap();
            assert_eq!(u16::from_be_bytes(port_b), echo_addr.port());
            let mut up = TcpStream::connect(echo_addr).await.unwrap();
            s.write_all(&[0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0, 0]).await.unwrap();
            let _ = tokio::io::copy_bidirectional(&mut s, &mut up).await;
        });

        let sd2 = Arc::new(Notify::new());
        let (relay2, h2) = start_relay("127.0.0.1:0", "studio.tail.ts.net".into(), echo_addr.port(), Some(socks_addr.to_string()), sd2.clone()).await.unwrap();
        let mut c2 = TcpStream::connect(relay2).await.unwrap();
        c2.write_all(b"socks-magic").await.unwrap();
        let mut out2 = [0u8; 11];
        c2.read_exact(&mut out2).await.unwrap();
        assert_eq!(&out2, b"socks-magic");
        sd2.notify_waiters();
        let _ = h2.await;
    }
}
