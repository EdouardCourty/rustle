//! Hostname rules (`filter.allowed_hosts` / `filter.denied_hosts`): exact
//! names or `*.domain` wildcards, matched on the requested name before DNS.

use std::net::IpAddr;

use super::{DestRule, Refusal};

/// A hostname rule: an exact name or a `*.domain` wildcard (subdomains
/// only, not the domain itself). Stored lowercase, without trailing dot.
#[derive(Debug, Clone)]
enum HostPattern {
    Exact(String),
    Suffix(String),
}

impl HostPattern {
    fn parse(pattern: &str) -> anyhow::Result<Self> {
        let trimmed = pattern.strip_suffix('.').unwrap_or(pattern);
        let (wildcard, name) = match trimmed.strip_prefix("*.") {
            Some(name) => (true, name),
            None => (false, trimmed),
        };
        anyhow::ensure!(valid_dns_name(name), "invalid hostname pattern {pattern}");
        anyhow::ensure!(
            name.parse::<IpAddr>().is_err(),
            "hostname pattern must not be an IP: {pattern}"
        );
        let name = name.to_ascii_lowercase();
        Ok(if wildcard {
            Self::Suffix(name)
        } else {
            Self::Exact(name)
        })
    }

    /// `host` has no trailing dot; compared case-insensitively.
    fn matches(&self, host: &str) -> bool {
        match self {
            Self::Exact(name) => host.eq_ignore_ascii_case(name),
            Self::Suffix(suffix) => {
                let host = host.as_bytes();
                let Some(dot) = host.len().checked_sub(suffix.len() + 1) else {
                    return false;
                };
                dot > 0
                    && host[dot] == b'.'
                    && host[dot + 1..].eq_ignore_ascii_case(suffix.as_bytes())
            }
        }
    }
}

/// ASCII DNS name: 1–253 bytes, labels of 1–63 alphanumerics or `-`, no
/// label starting or ending with `-`.
fn valid_dns_name(name: &str) -> bool {
    let valid_label = |label: &str| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    };
    !name.is_empty() && name.len() <= 253 && name.split('.').all(valid_label)
}

fn parse_all(patterns: &[String]) -> anyhow::Result<Vec<HostPattern>> {
    patterns.iter().map(|p| HostPattern::parse(p)).collect()
}

/// Refuses a denied name, or a name outside a non-empty allowlist; a denied
/// name wins over an allowed one. Literal IPs are left to the address rules.
#[derive(Debug, Clone, Default)]
pub(super) struct HostRule {
    allowed: Vec<HostPattern>,
    denied: Vec<HostPattern>,
}

impl HostRule {
    pub(super) fn new(allowed: &[String], denied: &[String]) -> anyhow::Result<Self> {
        Ok(Self {
            allowed: parse_all(allowed)?,
            denied: parse_all(denied)?,
        })
    }

    fn allows(&self, host: &str) -> bool {
        if self.allowed.is_empty() && self.denied.is_empty() {
            return true;
        }
        if host.parse::<IpAddr>().is_ok() {
            return true;
        }
        let host = host.strip_suffix('.').unwrap_or(host);
        let matches = |p: &HostPattern| p.matches(host);
        !self.denied.iter().any(matches)
            && (self.allowed.is_empty() || self.allowed.iter().any(matches))
    }
}

impl DestRule for HostRule {
    fn check_target(&self, host: &str, _port: u16) -> Result<(), Refusal> {
        if self.allows(host) {
            Ok(())
        } else {
            Err(Refusal::Hostname)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(allowed: &[&str], denied: &[&str]) -> anyhow::Result<HostRule> {
        let owned = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        HostRule::new(&owned(allowed), &owned(denied))
    }

    #[test]
    fn hostname_rules() {
        assert!(rule(&[], &[]).unwrap().allows("unrestricted.test"));
        let r = rule(&["EXAMPLE.com.", "*.example.com"], &["blocked.example.com"]).unwrap();
        for host in [
            "example.com",
            "EXAMPLE.COM.",
            "a.example.com",
            "deep.a.example.com",
            "127.0.0.1",
            "::1",
        ] {
            assert!(r.allows(host), "{host}");
        }
        for host in ["blocked.example.com", "other.com", "badexample.com"] {
            assert!(!r.allows(host), "{host}");
        }
        assert!(!rule(&["*.example.com"], &[]).unwrap().allows("example.com"));
        for pattern in [
            "*",
            "a..com",
            "-a.com",
            "127.0.0.1",
            "a/b",
            "é.com",
            "example.com..",
        ] {
            assert!(rule(&[pattern], &[]).is_err(), "{pattern}");
        }
    }
}
