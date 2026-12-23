//! Finds network adapters, decides which one is the VPN, and makes HTTP requests that can
//! only leave through it.

use std::{net::Ipv4Addr, time::Duration};

use anyhow::{Context, Result, bail};
use librqbit_dualstack_sockets::{BindDevice, dns};
use reqwest::header::{HeaderMap, LOCATION};
use url::Url;

const MAX_BODY: usize = 24 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Adapter {
    pub name: String,
    pub description: String,
    pub index: u32,
    pub ipv4: Option<Ipv4Addr>,
    pub dns: Vec<Ipv4Addr>,
    pub up: bool,
    pub is_vpn: bool,
}

impl Adapter {
    pub fn connected(&self) -> bool {
        self.up && self.ipv4.is_some()
    }
}

/// Decide from the adapter type and driver name whether this is a VPN tunnel. Mesh
/// networks such as Tailscale are left out because they normally do not hide your IP.
fn looks_like_vpn(if_type: u32, name: &str, description: &str) -> bool {
    const NOT_VPN: &[&str] = &[
        "hyper-v",
        "virtualbox",
        "vmware",
        "wsl",
        "bluetooth",
        "loopback",
        "npcap",
        "teredo",
        "isatap",
        "6to4",
        "wi-fi direct",
        "tailscale",
        "zerotier",
        "hamachi",
        "radmin",
        "wan miniport",
    ];
    const VPN: &[&str] = &[
        "vpn",
        "tap-windows",
        "tap-win32",
        "wintun",
        "wireguard",
        "openvpn",
        "nordlynx",
        "mullvad",
        "proton",
        "surfshark",
        "expressvpn",
        "lightway",
        "windscribe",
        "cyberghost",
        "ivpn",
        "airvpn",
        "private internet access",
        "torguard",
        "warp",
        "anyconnect",
        "tunnel",
    ];
    const IF_PPP: u32 = 23;
    const IF_PROP_VIRTUAL: u32 = 53;
    const IF_TUNNEL: u32 = 131;
    let text = format!("{name} {description}").to_lowercase();
    if NOT_VPN.iter().any(|w| text.contains(w)) {
        return false;
    }
    matches!(if_type, IF_PPP | IF_PROP_VIRTUAL | IF_TUNNEL) || VPN.iter().any(|w| text.contains(w))
}

#[cfg(windows)]
pub fn adapters() -> Result<Vec<Adapter>> {
    use windows_sys::Win32::{
        Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_SUCCESS},
        NetworkManagement::{
            IpHelper::{GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_MULTICAST, GetAdaptersAddresses, IP_ADAPTER_ADDRESSES_LH},
            Ndis::IfOperStatusUp,
        },
        Networking::WinSock::{AF_INET, SOCKADDR, SOCKADDR_IN},
    };

    unsafe fn text(p: *const u16) -> String {
        if p.is_null() {
            return String::new();
        }
        let len = (0..).take_while(|&i| unsafe { *p.add(i) } != 0).count();
        String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(p, len) })
    }
    unsafe fn ipv4(sa: *const SOCKADDR) -> Option<Ipv4Addr> {
        if sa.is_null() || unsafe { (*sa).sa_family } != AF_INET {
            return None;
        }
        let raw = unsafe { (*(sa as *const SOCKADDR_IN)).sin_addr.S_un.S_addr };
        Some(Ipv4Addr::from(raw.to_ne_bytes()))
    }

    // u64 storage keeps the buffer aligned for the structures Windows writes into it.
    let mut buf: Vec<u64> = vec![0; 4096];
    let mut size = (buf.len() * 8) as u32;
    let mut rc = ERROR_BUFFER_OVERFLOW;
    for _ in 0..5 {
        rc = unsafe {
            GetAdaptersAddresses(
                AF_INET as u32,
                GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST,
                std::ptr::null(),
                buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH,
                &mut size,
            )
        };
        if rc != ERROR_BUFFER_OVERFLOW {
            break;
        }
        buf.resize(size as usize / 8 + 512, 0);
        size = (buf.len() * 8) as u32;
    }
    if rc != ERROR_SUCCESS {
        bail!("Windows could not list network adapters (error {rc})");
    }

    let mut out = Vec::new();
    let mut cur = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
    while !cur.is_null() {
        // SAFETY: the list was just filled in by GetAdaptersAddresses and `buf` is alive.
        unsafe {
            let a = &*cur;
            let mut addrs = Vec::new();
            let mut u = a.FirstUnicastAddress;
            while !u.is_null() {
                addrs.extend(ipv4((*u).Address.lpSockaddr));
                u = (*u).Next;
            }
            let mut servers = Vec::new();
            let mut d = a.FirstDnsServerAddress;
            while !d.is_null() {
                servers.extend(ipv4((*d).Address.lpSockaddr));
                d = (*d).Next;
            }
            let (name, description) = (text(a.FriendlyName), text(a.Description));
            out.push(Adapter {
                is_vpn: looks_like_vpn(a.IfType, &name, &description),
                index: a.Anonymous1.Anonymous.IfIndex,
                // 169.254.x.x means the adapter exists but the VPN is not connected.
                ipv4: addrs.into_iter().find(|ip| !ip.is_link_local() && !ip.is_unspecified()),
                dns: servers,
                up: a.OperStatus == IfOperStatusUp,
                name,
                description,
            });
            cur = a.Next;
        }
    }
    Ok(out)
}

#[cfg(not(windows))]
pub fn adapters() -> Result<Vec<Adapter>> {
    bail!("Seedhound's VPN protection is only implemented for Windows")
}

/// The adapter to use: the pinned one if the user chose one, otherwise the connected VPN.
/// `None` means there is no safe path and nothing may be sent.
pub fn choose<'a>(adapters: &'a [Adapter], pinned: Option<&str>) -> Option<&'a Adapter> {
    adapters.iter().filter(|a| a.connected()).find(|a| match pinned {
        Some(name) => a.name == name,
        None => a.is_vpn,
    })
}

/// Point every hostname lookup at the VPN adapter, or refuse lookups when there is none.
pub fn apply_dns_policy(adapter: Option<&Adapter>) -> Result<()> {
    dns::set_policy(dns::Policy::Blocked);
    if let Some(a) = adapter {
        let device = BindDevice::new_from_name(&a.name).context("VPN adapter disappeared")?;
        let mut servers = a.dns.clone();
        // Used through the tunnel if the VPN did not hand out its own DNS server.
        servers.extend([Ipv4Addr::new(9, 9, 9, 9), Ipv4Addr::new(1, 1, 1, 1)]);
        servers.dedup();
        dns::set_policy(dns::Policy::Device { device, servers });
    }
    Ok(())
}

struct VpnResolver;

impl reqwest::dns::Resolve for VpnResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        Box::pin(async move {
            let addrs = dns::lookup_host(name.as_str(), 0).await?;
            Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

pub enum Fetched {
    Body(Vec<u8>),
    Magnet(String),
}

/// HTTP client pair: `vpn` for the internet, `local` for a Jackett or Prowlarr running on
/// this PC or LAN. Internet requests fail when there is no VPN client.
#[derive(Clone)]
pub struct Http {
    vpn: Option<reqwest::Client>,
    local: reqwest::Client,
}

impl Http {
    pub fn new(adapter: Option<&Adapter>) -> Result<Self> {
        let base = || {
            reqwest::Client::builder()
                .no_proxy()
                // Redirects are followed by hand so each hop is routed correctly.
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(45))
                .user_agent(concat!("Seedhound/", env!("CARGO_PKG_VERSION")))
        };
        let vpn = match adapter.and_then(|a| a.ipv4) {
            Some(ip) => Some(base().local_address(std::net::IpAddr::V4(ip)).dns_resolver(VpnResolver).build()?),
            None => None,
        };
        Ok(Self { vpn, local: base().build()? })
    }

    pub async fn get(&self, url: &str, headers: HeaderMap, allow_local: bool) -> Result<Fetched> {
        let mut url = Url::parse(url).context("invalid address")?;
        let mut headers = headers;
        for _ in 0..6 {
            if url.scheme() == "magnet" {
                return Ok(Fetched::Magnet(url.into()));
            }
            if !matches!(url.scheme(), "http" | "https") {
                bail!("unsupported link type \"{}\"", url.scheme());
            }
            let client = if is_local(&url) {
                if !allow_local {
                    bail!("a website tried to send Seedhound to an address on your own network");
                }
                &self.local
            } else {
                self.vpn.as_ref().context("VPN is not connected, so the request was blocked")?
            };
            // Errors are stripped of the URL because it can contain an API key.
            let mut resp = client
                .get(url.clone())
                .headers(headers.clone())
                .send()
                .await
                .map_err(|e| e.without_url())
                .with_context(|| format!("could not reach {}", url.host_str().unwrap_or("?")))?;
            if resp.status().is_redirection() {
                let to = resp.headers().get(LOCATION).context("redirect without a target")?;
                let next = url.join(&String::from_utf8_lossy(to.as_bytes())).context("bad redirect")?;
                if next.origin() != url.origin() {
                    headers.clear(); // never forward an API key to another site
                }
                url = next;
                continue;
            }
            if !resp.status().is_success() {
                bail!("{} answered {}", url.host_str().unwrap_or("?"), resp.status());
            }
            let mut body = Vec::new();
            while let Some(chunk) = resp.chunk().await.map_err(|e| e.without_url())? {
                if body.len() + chunk.len() > MAX_BODY {
                    bail!("response was too large");
                }
                body.extend_from_slice(&chunk);
            }
            return Ok(Fetched::Body(body));
        }
        bail!("too many redirects")
    }

    pub async fn body(&self, url: &str, headers: HeaderMap, allow_local: bool) -> Result<Vec<u8>> {
        match self.get(url, headers, allow_local).await? {
            Fetched::Body(b) => Ok(b),
            Fetched::Magnet(_) => bail!("unexpected magnet link"),
        }
    }
}

/// True for this PC and private network addresses. Other names always use the VPN.
pub fn is_local(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback() || ip.is_private() || ip.is_link_local(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn adapter(name: &str, ip: Option<[u8; 4]>, is_vpn: bool) -> Adapter {
        Adapter {
            name: name.into(),
            description: String::new(),
            index: 1,
            ipv4: ip.map(Into::into),
            dns: vec![],
            up: true,
            is_vpn,
        }
    }

    #[test]
    fn recognises_vpn_adapters() {
        for (ty, name, desc) in [
            (6, "Local Area Connection", "TAP-Windows Adapter V9"),
            (53, "NordLynx", "NordLynx Tunnel"),
            (53, "wg0", "WireGuard Tunnel"),
            (6, "ProtonVPN TUN", "Wintun Userspace Tunnel"),
            (23, "Work", "Work"),
        ] {
            assert!(looks_like_vpn(ty, name, desc), "{desc}");
        }
        for (ty, name, desc) in [
            (6, "Ethernet 3", "Realtek PCIe 5GbE Family Controller"),
            (71, "Wi-Fi", "Intel(R) Wi-Fi 6 AX200"),
            (6, "vEthernet (WSL)", "Hyper-V Virtual Ethernet Adapter"),
            (53, "Tailscale", "Tailscale Tunnel"),
            (131, "Teredo", "Teredo Tunneling Pseudo-Interface"),
        ] {
            assert!(!looks_like_vpn(ty, name, desc), "{desc}");
        }
    }

    #[test]
    fn never_falls_back_to_a_normal_adapter() {
        let eth = adapter("Ethernet", Some([192, 168, 1, 2]), false);
        let vpn_down = adapter("VPN", None, true);
        let vpn_up = adapter("VPN", Some([10, 2, 0, 2]), true);
        assert!(choose(&[eth.clone(), vpn_down.clone()], None).is_none());
        assert!(choose(&[eth.clone(), vpn_down], Some("VPN")).is_none());
        assert_eq!(choose(&[eth.clone(), vpn_up.clone()], None), Some(&vpn_up));
        assert!(choose(&[eth, vpn_up], Some("Other VPN")).is_none());
    }

    #[test]
    fn local_addresses() {
        for (u, want) in [
            ("http://localhost:9117/x", true),
            ("http://192.168.1.5:9696", true),
            ("http://127.0.0.1", true),
            ("http://localhost.example.com", false),
            ("https://1.1.1.1", false),
            ("https://example.com", false),
        ] {
            assert_eq!(is_local(&Url::parse(u).unwrap()), want, "{u}");
        }
    }

    #[tokio::test]
    async fn internet_is_blocked_without_vpn() {
        let http = Http::new(None).unwrap();
        let err = http.body("http://example.com/", HeaderMap::new(), true).await.unwrap_err();
        assert!(err.to_string().contains("VPN is not connected"), "{err}");
    }
}
