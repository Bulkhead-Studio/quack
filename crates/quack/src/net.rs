// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Parses address-or-network entries from legacy configuration (`"192.0.2.10"`, `"192.0.2.0/24"`,
//! `"2001:db8::/32"`).

use std::net::IpAddr;

/// An IP address (prefix = full length) or a CIDR network.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Net {
    addr: IpAddr,
    prefix: u8,
}

impl Net {
    /// Parses `"a.b.c.d"`, `"a.b.c.d/len"`, an IPv6 address or `"v6/len"`. Host bits set in a CIDR
    /// are accepted.
    pub fn parse(s: &str) -> Result<Net, String> {
        let s = s.trim();
        let (a, p) = match s.split_once('/') {
            Some((a, p)) => (a, Some(p)),
            None => (s, None),
        };
        let addr: IpAddr = a
            .parse()
            .map_err(|_| format!("{s:?} is not an IP address or network"))?;
        let max = if addr.is_ipv4() { 32 } else { 128 };
        let prefix = match p {
            None => max,
            Some(p) => {
                if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(format!("{s:?}: bad prefix length"));
                }
                let n: u8 = p.parse().map_err(|_| format!("{s:?}: bad prefix length"))?;
                if n > max {
                    return Err(format!("{s:?}: prefix length over {max}"));
                }
                n
            }
        };
        Ok(Net { addr, prefix })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_host_addresses_and_prefixes() {
        for (raw, addr, prefix) in [
            (" 192.0.2.1 ", "192.0.2.1", 32),
            ("192.0.2.77/24", "192.0.2.77", 24),
            ("0.0.0.0/0", "0.0.0.0", 0),
            ("2001:db8::/32", "2001:db8::", 32),
            ("::1", "::1", 128),
            ("::ffff:192.0.2.1/120", "::ffff:192.0.2.1", 120),
        ] {
            let net = Net::parse(raw).unwrap();
            assert_eq!(net.addr, addr.parse::<IpAddr>().unwrap(), "{raw}");
            assert_eq!(net.prefix, prefix, "{raw}");
        }
    }

    #[test]
    fn garbage() {
        for s in [
            "",
            "/",
            "192.0.2.0/",
            "192.0.2.0/33",
            "192.0.2.0/-1",
            "192.0.2.0/+8",
            "192.0.2.0/a",
            "host.example.home",
            "192.0.2",
            "256.0.0.1",
            "::1/129",
            "192.0.2.10/24/1",
            "192.0.2.1 /24",
        ] {
            assert!(Net::parse(s).is_err(), "{s:?} accepted");
        }
    }
}
