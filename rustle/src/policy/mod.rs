//! Access policy: every allow/refuse decision of the proxy, as two gates
//! made of ordered rules. Protocol code never tests a filter itself: it
//! calls a gate and logs the [`Refusal`] it gets back.
//!
//! - [`ClientGate`], at accept on every listener, before any byte is read:
//!   [`AllowlistRule`] (`auth.allow_clients`, typically the VPN range),
//!   then [`BanRule`] (IPs banned by the [`AuthLimiter`] after repeated
//!   wrong keys).
//! - [`DestPolicy`], on every outbound destination (HTTP, CONNECT,
//!   WebSocket, h2, SOCKS5 TCP and UDP), in two stages:
//!   - [`DestPolicy::check_target`], on the requested name and port before
//!     DNS: [`HostRule`] (`filter.allowed_hosts` / `denied_hosts`), then
//!     [`PortRule`] (`filter.allowed_ports`);
//!   - [`DestPolicy::check_addr`], on every *resolved* address right before
//!     connect (a public name resolving to a private address is refused
//!     too, DNS rebinding included): [`PrivateRule`]
//!     (`filter.block_private`), then [`DenyRule`] (`filter.deny`).
//!
//! The resolution between the two stages lives in
//! `proxy::destination::resolve`, the one entry point the transports use.
//!
//! Adding a rule: a struct implementing [`DestRule`] (one or both stages)
//! or [`ClientRule`], a field built in `from_config` / `new`, one entry in
//! the gate's `rules()` (its position is its precedence), a [`Refusal`]
//! variant with its access-log reason, the config key in
//! `documentation/config.json`, and its reload classification (rules are
//! rebuilt on every reload: reloadable by default).

mod cidr;
mod hosts;
mod limiter;

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use anyhow::Context;

use crate::config::Config;

pub(crate) use cidr::canonical;
use cidr::{Cidr, is_non_public};
use hosts::HostRule;
pub use limiter::AuthLimiter;

/// Why a gate refused a client or a destination.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// Client outside `auth.allow_clients`.
    Allowlist,
    /// Client banned after repeated wrong keys.
    Banned,
    /// Requested name denied or outside `filter.allowed_hosts`.
    Hostname,
    /// Port outside `filter.allowed_ports`.
    Port,
    /// Non-public address while `filter.block_private` is on.
    Private,
    /// Address inside `filter.deny`.
    Deny,
}

impl Refusal {
    /// Every variant, in declaration order (`ALL[r as usize] == r`).
    pub const ALL: [Refusal; 6] = [
        Refusal::Allowlist,
        Refusal::Banned,
        Refusal::Hostname,
        Refusal::Port,
        Refusal::Private,
        Refusal::Deny,
    ];

    /// The access-log `reason` value.
    pub fn reason(self) -> &'static str {
        match self {
            Refusal::Allowlist => "allowlist",
            Refusal::Banned => "banned",
            Refusal::Hostname => "hostname",
            Refusal::Port => "port",
            Refusal::Private => "private",
            Refusal::Deny => "deny",
        }
    }
}

/// A destination filter. Each stage allows by default: a rule implements
/// the ones it cares about.
pub(crate) trait DestRule {
    /// Before DNS, on the requested name (or literal IP) and port.
    fn check_target(&self, _host: &str, _port: u16) -> Result<(), Refusal> {
        Ok(())
    }
    /// On each resolved (or literal) address, right before connect.
    fn check_addr(&self, _addr: SocketAddr) -> Result<(), Refusal> {
        Ok(())
    }
}

/// A client filter, applied at accept.
pub(crate) trait ClientRule {
    fn check(&self, ip: IpAddr) -> Result<(), Refusal>;
}

/// Checks every policy setting of `cfg` (`rustle check`), without building
/// the gates' shared state.
pub fn validate(cfg: &Config) -> anyhow::Result<()> {
    DestPolicy::from_config(cfg).context("[filter]")?;
    AllowlistRule::from_config(cfg).context("[auth] allow_clients")?;
    Ok(())
}

fn parse_cidrs(list: &[String]) -> anyhow::Result<Vec<Cidr>> {
    list.iter().map(|s| Cidr::parse(s)).collect()
}

// ---- destination rules --------------------------------------------------

/// `filter.allowed_ports` (empty = every port).
#[derive(Debug, Clone, Default)]
pub(crate) struct PortRule {
    allowed: Vec<u16>,
}

impl DestRule for PortRule {
    #[inline]
    fn check_target(&self, _host: &str, port: u16) -> Result<(), Refusal> {
        if self.allowed.is_empty() || self.allowed.contains(&port) {
            Ok(())
        } else {
            Err(Refusal::Port)
        }
    }
}

/// `filter.block_private`: loopback, private, link-local, CGNAT… refused.
#[derive(Debug, Clone, Default)]
pub(crate) struct PrivateRule {
    block: bool,
}

impl DestRule for PrivateRule {
    #[inline]
    fn check_addr(&self, addr: SocketAddr) -> Result<(), Refusal> {
        if self.block && is_non_public(addr.ip()) {
            Err(Refusal::Private)
        } else {
            Ok(())
        }
    }
}

/// `filter.deny`: refused networks.
#[derive(Debug, Clone, Default)]
pub(crate) struct DenyRule {
    networks: Vec<Cidr>,
}

impl DestRule for DenyRule {
    #[inline]
    fn check_addr(&self, addr: SocketAddr) -> Result<(), Refusal> {
        if self.networks.iter().any(|c| c.contains(addr.ip())) {
            Err(Refusal::Deny)
        } else {
            Ok(())
        }
    }
}

/// Where the proxy may connect to.
#[derive(Debug, Clone, Default)]
pub struct DestPolicy {
    hosts: HostRule,
    ports: PortRule,
    private: PrivateRule,
    deny: DenyRule,
}

impl DestPolicy {
    pub fn from_config(cfg: &Config) -> anyhow::Result<Self> {
        let f = &cfg.filter;
        Ok(Self {
            hosts: HostRule::new(&f.allowed_hosts, &f.denied_hosts)?,
            ports: PortRule {
                allowed: f.allowed_ports.clone(),
            },
            private: PrivateRule {
                block: f.block_private,
            },
            deny: DenyRule {
                networks: parse_cidrs(&f.deny)?,
            },
        })
    }

    /// Every destination rule, in precedence order (the first refusal wins).
    fn rules(&self) -> [&dyn DestRule; 4] {
        [&self.hosts, &self.ports, &self.private, &self.deny]
    }

    /// First stage, before DNS: the requested name (or literal IP) and port.
    pub fn check_target(&self, host: &str, port: u16) -> Result<(), Refusal> {
        self.rules()
            .iter()
            .try_for_each(|r| r.check_target(host, port))
    }

    /// Second stage: one resolved (or literal) address, before connect.
    pub fn check_addr(&self, addr: SocketAddr) -> Result<(), Refusal> {
        self.rules().iter().try_for_each(|r| r.check_addr(addr))
    }
}

// ---- client rules -------------------------------------------------------

/// `auth.allow_clients` (empty = everyone).
#[derive(Debug, Clone, Default)]
struct AllowlistRule {
    allow: Vec<Cidr>,
}

impl AllowlistRule {
    fn from_config(cfg: &Config) -> anyhow::Result<Self> {
        Ok(Self {
            allow: parse_cidrs(&cfg.auth.allow_clients)?,
        })
    }
}

impl ClientRule for AllowlistRule {
    #[inline]
    fn check(&self, ip: IpAddr) -> Result<(), Refusal> {
        if self.allow.is_empty() || self.allow.iter().any(|c| c.contains(ip)) {
            Ok(())
        } else {
            Err(Refusal::Allowlist)
        }
    }
}

/// IPs banned by the shared [`AuthLimiter`] (lock-free while nobody failed).
pub(crate) struct BanRule {
    limiter: Arc<AuthLimiter>,
}

impl ClientRule for BanRule {
    #[inline]
    fn check(&self, ip: IpAddr) -> Result<(), Refusal> {
        if self.limiter.banned(ip) {
            Err(Refusal::Banned)
        } else {
            Ok(())
        }
    }
}

/// Which clients may connect at all, checked at accept.
pub struct ClientGate {
    allowlist: AllowlistRule,
    bans: BanRule,
}

impl ClientGate {
    /// `limiter` is shared with the connections (they record failures) and
    /// survives reloads that keep its settings.
    pub fn new(cfg: &Config, limiter: Arc<AuthLimiter>) -> anyhow::Result<Self> {
        Ok(Self {
            allowlist: AllowlistRule::from_config(cfg)?,
            bans: BanRule { limiter },
        })
    }

    /// Every client rule, in precedence order (the first refusal wins).
    fn rules(&self) -> [&dyn ClientRule; 2] {
        [&self.allowlist, &self.bans]
    }

    pub fn check(&self, ip: IpAddr) -> Result<(), Refusal> {
        self.rules().iter().try_for_each(|r| r.check(ip))
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    fn addr(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    #[test]
    fn refusal_reasons_are_the_access_log_values() {
        let all = [
            (Refusal::Allowlist, "allowlist"),
            (Refusal::Banned, "banned"),
            (Refusal::Hostname, "hostname"),
            (Refusal::Port, "port"),
            (Refusal::Private, "private"),
            (Refusal::Deny, "deny"),
        ];
        for (r, reason) in all {
            assert_eq!(r.reason(), reason);
        }
        for (i, r) in Refusal::ALL.into_iter().enumerate() {
            assert_eq!(r as usize, i);
        }
    }

    #[test]
    fn dest_policy() {
        let mut cfg = Config::default();
        cfg.filter.block_private = true;
        cfg.filter.deny = vec!["203.0.113.0/24".into()];
        cfg.filter.allowed_ports = vec![443];
        let p = DestPolicy::from_config(&cfg).unwrap();
        assert_eq!(p.check_target("example.com", 443), Ok(()));
        assert_eq!(p.check_target("example.com", 22), Err(Refusal::Port));
        assert_eq!(p.check_addr(addr("10.0.0.1:443")), Err(Refusal::Private));
        assert_eq!(p.check_addr(addr("203.0.113.5:443")), Err(Refusal::Deny));
        assert_eq!(p.check_addr(addr("1.1.1.1:443")), Ok(()));
        cfg.filter.deny = vec!["nope".into()];
        assert!(DestPolicy::from_config(&cfg).is_err());
    }

    #[test]
    fn dest_rules_keep_their_precedence() {
        let mut cfg = Config::default();
        cfg.filter.block_private = true;
        cfg.filter.deny = vec!["10.0.0.0/8".into()];
        cfg.filter.allowed_ports = vec![443];
        cfg.filter.denied_hosts = vec!["blocked.test".into()];
        let p = DestPolicy::from_config(&cfg).unwrap();
        // Hostname before port, private before deny.
        assert_eq!(p.check_target("blocked.test", 22), Err(Refusal::Hostname));
        assert_eq!(p.check_addr(addr("10.0.0.1:443")), Err(Refusal::Private));
        // Each stage only runs its own rules.
        assert_eq!(p.check_target("10.0.0.1", 443), Ok(()));
        assert_eq!(p.check_addr(addr("1.1.1.1:22")), Ok(()));
    }

    #[test]
    fn client_gate() {
        let limiter = Arc::new(AuthLimiter::new(
            1,
            Duration::from_secs(60),
            Duration::from_secs(60),
        ));
        let mut cfg = Config::default();
        let open = ClientGate::new(&cfg, limiter.clone()).unwrap();
        assert_eq!(open.check(ip("203.0.113.1")), Ok(()));
        cfg.auth.allow_clients = vec!["100.64.0.0/10".into(), "::1".into()];
        let g = ClientGate::new(&cfg, limiter.clone()).unwrap();
        assert_eq!(g.check(ip("100.101.102.103")), Ok(()));
        assert_eq!(g.check(ip("::ffff:100.64.0.1")), Ok(())); // dual-stack listener
        assert_eq!(g.check(ip("::1")), Ok(()));
        assert_eq!(g.check(ip("203.0.113.1")), Err(Refusal::Allowlist));
        assert_eq!(g.check(ip("127.0.0.1")), Err(Refusal::Allowlist));
        // A ban applies to allowed clients; the allowlist refusal comes first.
        assert!(limiter.fail(ip("100.64.0.9")));
        assert!(limiter.fail(ip("203.0.113.9")));
        assert_eq!(g.check(ip("100.64.0.9")), Err(Refusal::Banned));
        assert_eq!(g.check(ip("203.0.113.9")), Err(Refusal::Allowlist));
        cfg.auth.allow_clients = vec!["nope".into()];
        assert!(ClientGate::new(&cfg, limiter).is_err());
    }
}
