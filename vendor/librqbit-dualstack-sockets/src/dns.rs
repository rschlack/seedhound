//! Added for Seedhound. Hostname lookups that stay on the chosen network interface.
//!
//! The OS resolver may send queries through any adapter, so it can reveal tracker names
//! outside a VPN. Once [`set_policy`] is given `Policy::Device`, lookups are plain DNS
//! queries over a socket bound to that device. `Policy::Blocked` refuses all lookups.

use std::{
    io,
    net::{Ipv4Addr, SocketAddr},
    sync::RwLock,
    time::Duration,
};

use crate::{BindDevice, BindOpts, UdpSocket};

#[derive(Clone, Debug)]
pub enum Policy {
    /// Use the operating system resolver (upstream behaviour).
    System,
    /// Refuse every lookup.
    Blocked,
    /// Query these servers through this device only.
    Device {
        device: BindDevice,
        servers: Vec<Ipv4Addr>,
    },
}

static POLICY: RwLock<Policy> = RwLock::new(Policy::System);

pub fn set_policy(policy: Policy) {
    *POLICY.write().unwrap_or_else(|e| e.into_inner()) = policy;
}

/// Drop-in for `tokio::net::lookup_host` that honours the policy.
pub async fn lookup_host(host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return Ok(vec![(ip, port).into()]);
    }
    let policy = POLICY.read().unwrap_or_else(|e| e.into_inner()).clone();
    match policy {
        Policy::System => Ok(tokio::net::lookup_host((host, port)).await?.collect()),
        Policy::Blocked => Err(io::Error::other("network is blocked: VPN is not connected")),
        Policy::Device { device, servers } => {
            let mut last = io::Error::other("no DNS servers configured");
            for server in servers {
                match query(&device, server, host).await {
                    Ok(ips) => return Ok(ips.into_iter().map(|ip| (ip, port).into()).collect()),
                    Err(e) => last = e,
                }
            }
            Err(last)
        }
    }
}

/// Same as [`lookup_host`] for a "host:port" string.
pub async fn lookup_host_port(hostport: &str) -> io::Result<Vec<SocketAddr>> {
    let (host, port) = hostport
        .rsplit_once(':')
        .and_then(|(h, p)| Some((h, p.parse().ok()?)))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "expected host:port"))?;
    lookup_host(host.trim_start_matches('[').trim_end_matches(']'), port).await
}

async fn query(device: &BindDevice, server: Ipv4Addr, host: &str) -> io::Result<Vec<Ipv4Addr>> {
    let id = random_id();
    let packet = encode_query(id, host)?;
    let sock = UdpSocket::bind_udp(
        (Ipv4Addr::UNSPECIFIED, 0).into(),
        BindOpts {
            request_dualstack: false,
            reuseport: false,
            device: Some(device),
        },
    )
    .map_err(io::Error::other)?;
    let server: SocketAddr = (server, 53).into();
    // Only accept datagrams from the server we asked.
    sock.socket().connect(server).await?;
    let mut buf = [0u8; 1500];
    for _ in 0..2 {
        sock.socket().send(&packet).await?;
        let reply = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let n = sock.socket().recv(&mut buf).await?;
                if n >= 12 && buf[..2] == id.to_be_bytes() {
                    return io::Result::Ok(n);
                }
            }
        })
        .await;
        if let Ok(n) = reply {
            return decode_reply(&buf[..n?]);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        format!("DNS server {server} did not answer over the VPN"),
    ))
}

fn random_id() -> u16 {
    use std::hash::{BuildHasher, Hasher};
    // RandomState is seeded from the OS random source.
    std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish() as u16
}

fn encode_query(id: u16, host: &str) -> io::Result<Vec<u8>> {
    let bad = || io::Error::new(io::ErrorKind::InvalidInput, "invalid hostname");
    let host = host.trim_end_matches('.');
    if host.is_empty() || host.len() > 253 || !host.is_ascii() {
        return Err(bad());
    }
    let mut out = Vec::with_capacity(host.len() + 18);
    out.extend_from_slice(&id.to_be_bytes());
    out.extend_from_slice(&[1, 0, 0, 1, 0, 0, 0, 0, 0, 0]);
    for label in host.split('.') {
        if label.is_empty() || label.len() > 63 {
            return Err(bad());
        }
        out.push(label.len() as u8);
        out.extend_from_slice(label.as_bytes());
    }
    out.extend_from_slice(&[0, 0, 1, 0, 1]);
    Ok(out)
}

fn decode_reply(b: &[u8]) -> io::Result<Vec<Ipv4Addr>> {
    parse_reply(b)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "malformed DNS reply"))?
}

fn parse_reply(b: &[u8]) -> Option<io::Result<Vec<Ipv4Addr>>> {
    let u16_at = |i: usize| Some(u16::from_be_bytes([*b.get(i)?, *b.get(i + 1)?]));
    if b.get(2)? & 0x80 == 0 {
        return None;
    }
    let rcode = b.get(3)? & 0x0f;
    if rcode != 0 {
        return Some(Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("DNS lookup failed (code {rcode})"),
        )));
    }
    let skip_name = |mut i: usize| -> Option<usize> {
        loop {
            match *b.get(i)? {
                0 => return Some(i + 1),
                n if n & 0xc0 == 0xc0 => return Some(i + 2),
                n => i += n as usize + 1,
            }
        }
    };
    let mut i = 12;
    for _ in 0..u16_at(4)? {
        i = skip_name(i)? + 4;
    }
    let mut ips = Vec::new();
    for _ in 0..u16_at(6)? {
        i = skip_name(i)?;
        let (kind, len) = (u16_at(i)?, u16_at(i + 8)? as usize);
        let data = b.get(i + 10..i + 10 + len)?;
        if kind == 1 && len == 4 {
            ips.push(Ipv4Addr::new(data[0], data[1], data[2], data[3]));
        }
        i += 10 + len;
    }
    if ips.is_empty() {
        return Some(Err(io::Error::new(
            io::ErrorKind::NotFound,
            "hostname has no IPv4 address",
        )));
    }
    Some(Ok(ips))
}

#[cfg(test)]
mod dns_tests {
    use super::*;

    #[test]
    fn decodes_compressed_cname_and_a() {
        let mut p = encode_query(7, "a.example.com").unwrap();
        p[2] = 0x81;
        p[7] = 2;
        p.extend_from_slice(&[0xc0, 12, 0, 5, 0, 1, 0, 0, 0, 9, 0, 2, 0xc0, 14]);
        p.extend_from_slice(&[0xc0, 14, 0, 1, 0, 1, 0, 0, 0, 9, 0, 4, 1, 2, 3, 4]);
        assert_eq!(decode_reply(&p).unwrap(), vec![Ipv4Addr::new(1, 2, 3, 4)]);
        for cut in 0..p.len() {
            let _ = decode_reply(&p[..cut]); // must never panic
        }
    }

    #[test]
    fn rejects_bad_names() {
        assert!(encode_query(1, "").is_err());
        assert!(encode_query(1, "a..b").is_err());
        assert!(encode_query(1, &"x".repeat(64)).is_err());
    }
}
