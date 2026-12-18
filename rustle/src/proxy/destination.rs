//! The outbound path shared by every transport (HTTP, CONNECT, WebSocket,
//! h2, SOCKS5 TCP and UDP): destination policy before DNS, resolution
//! (DNS cache, literal-IP fast path), policy on each address, connect.
//! A new destination filter goes into [`crate::policy::DestPolicy`]; this
//! module applies it everywhere.

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use tokio::net::TcpStream;
use tokio::time::timeout;

use crate::dns::DnsCache;
use crate::policy::{DestPolicy, Refusal};

pub(crate) enum UpstreamError {
    Timeout,
    /// Refused by the destination policy.
    Forbidden(Refusal),
    Other(std::io::Error),
}

/// Policy on `host:port`, resolution, then policy on each address: the
/// allowed addresses, in resolver order. `key` (`host:port`) is the DNS
/// cache key. A literal IP skips the resolver; a lookup is bounded by
/// `connect_timeout`. When no address is allowed the refusal of the first
/// one is returned.
pub(crate) async fn resolve(
    host: &str,
    port: u16,
    key: &str,
    connect_timeout: Duration,
    dns: &DnsCache,
    dest: &DestPolicy,
) -> Result<Vec<SocketAddr>, UpstreamError> {
    dest.check_target(host, port)
        .map_err(UpstreamError::Forbidden)?;
    let mut addrs = match host.parse::<IpAddr>() {
        Ok(ip) => vec![SocketAddr::new(ip, port)],
        Err(_) => lookup(host, port, key, connect_timeout, dns).await?,
    };
    let mut first_refusal = None;
    addrs.retain(|&a| match dest.check_addr(a) {
        Ok(()) => true,
        Err(r) => {
            first_refusal.get_or_insert(r);
            false
        }
    });
    if addrs.is_empty() {
        return Err(UpstreamError::Forbidden(
            first_refusal.unwrap_or(Refusal::Private),
        ));
    }
    Ok(addrs)
}

/// Builds the upstream connection to `host:port`: [`resolve`], then the
/// allowed addresses tried in order (a host's first A/AAAA record is not
/// guaranteed to answer). The lookup and the connection attempts are each
/// bounded by `connect_timeout`.
pub(crate) async fn connect(
    host: &str,
    port: u16,
    connect_timeout: Duration,
    dns: &DnsCache,
    key: &str,
    dest: &DestPolicy,
) -> Result<TcpStream, UpstreamError> {
    let addrs = resolve(host, port, key, connect_timeout, dns, dest).await?;
    match timeout(connect_timeout, connect_first(&addrs)).await {
        Ok(Ok(s)) => {
            // One MB of kernel socket buffer on the upstream socket too
            // (the response->proxy leg benefits as much as the
            // proxy->client one).
            crate::server::widen_buffers(&s);
            Ok(s)
        }
        Ok(Err(e)) => Err(UpstreamError::Other(e)),
        Err(_) => Err(UpstreamError::Timeout),
    }
}

/// DNS cache, else resolve once and cache: without the cache every request
/// to a hostname pays a getaddrinfo in the 512-thread blocking pool, and
/// bursts overflow it and blow the connect timeout.
async fn lookup(
    host: &str,
    port: u16,
    key: &str,
    connect_timeout: Duration,
    dns: &DnsCache,
) -> Result<Vec<SocketAddr>, UpstreamError> {
    if let Some(addrs) = dns.get(key) {
        return Ok(addrs);
    }
    match timeout(connect_timeout, tokio::net::lookup_host((host, port))).await {
        Ok(Ok(iter)) => {
            let addrs: Vec<SocketAddr> = iter.collect();
            if addrs.is_empty() {
                return Err(UpstreamError::Other(std::io::Error::new(
                    std::io::ErrorKind::AddrNotAvailable,
                    "no address for host",
                )));
            }
            dns.put(key.to_string(), addrs.clone());
            Ok(addrs)
        }
        Ok(Err(e)) => Err(UpstreamError::Other(e)),
        Err(_) => Err(UpstreamError::Timeout),
    }
}

/// Tries each address in order until one connects (sequential, same as
/// tokio's `TcpStream::connect((host, port))`).
async fn connect_first(addrs: &[SocketAddr]) -> std::io::Result<TcpStream> {
    let mut last = None;
    for &addr in addrs {
        match TcpStream::connect(addr).await {
            Ok(s) => return Ok(s),
            Err(e) => last = Some(e),
        }
    }
    Err(last.unwrap_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::AddrNotAvailable, "no address to try")
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    fn policy(f: impl FnOnce(&mut Config)) -> DestPolicy {
        let mut cfg = Config::default();
        f(&mut cfg);
        DestPolicy::from_config(&cfg).unwrap()
    }

    async fn run(host: &str, port: u16, dest: &DestPolicy) -> Result<Vec<SocketAddr>, Refusal> {
        let dns = DnsCache::new(Duration::from_secs(60), 16);
        let key = format!("{host}:{port}");
        match resolve(host, port, &key, Duration::from_secs(1), &dns, dest).await {
            Ok(a) => Ok(a),
            Err(UpstreamError::Forbidden(r)) => Err(r),
            Err(_) => panic!("unexpected resolution error"),
        }
    }

    #[tokio::test]
    async fn literal_ips_go_through_both_stages() {
        let open = policy(|c| c.filter.block_private = false);
        assert_eq!(
            run("127.0.0.1", 80, &open).await,
            Ok(vec!["127.0.0.1:80".parse().unwrap()])
        );
        let strict = policy(|c| {
            c.filter.block_private = true;
            c.filter.allowed_ports = vec![443];
        });
        assert_eq!(run("127.0.0.1", 80, &strict).await, Err(Refusal::Port));
        assert_eq!(run("127.0.0.1", 443, &strict).await, Err(Refusal::Private));
        let denied = policy(|c| c.filter.denied_hosts = vec!["blocked.test".into()]);
        // Refused before any DNS lookup (the name does not resolve).
        assert_eq!(
            run("blocked.test", 80, &denied).await,
            Err(Refusal::Hostname)
        );
    }
}
