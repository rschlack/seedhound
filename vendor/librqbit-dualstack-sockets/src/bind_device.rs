// Modified for Seedhound: adds a Windows implementation. Upstream returned
// `BindDeviceNotSupported` on Windows. See vendor/README.md.
#[cfg(test)]
pub(crate) mod tests;

use crate::Error;
use std::{ffi::CString, num::NonZeroU32, str::FromStr};

#[derive(Debug, Clone)]
pub struct BindDevice {
    #[allow(unused)]
    index: NonZeroU32,
    #[allow(unused)]
    name: CString,
    /// The interface's IPv4 address when the device was looked up. Sockets are bound to
    /// it, so they stop working (rather than moving elsewhere) if the interface goes away.
    #[cfg(windows)]
    ipv4: std::net::Ipv4Addr,
}

impl BindDevice {
    #[cfg(not(windows))]
    pub fn new_from_name(name: &str) -> crate::Result<Self> {
        let name = CString::new(name).map_err(|_| Error::BindDeviceInvalid)?;

        let index = unsafe { libc::if_nametoindex(name.as_ptr()) };
        let index = NonZeroU32::new(index)
            .ok_or_else(|| Error::BindDeviceInvalidError(std::io::Error::last_os_error()))?;
        Ok(Self { index, name })
    }

    /// `name` is the adapter's friendly name, e.g. "Ethernet" or "ProtonVPN".
    #[cfg(windows)]
    pub fn new_from_name(name: &str) -> crate::Result<Self> {
        use network_interface::{Addr, NetworkInterface, NetworkInterfaceConfig};
        let nic = NetworkInterface::show()
            .map_err(|e| Error::BindDeviceInvalidError(std::io::Error::other(e.to_string())))?
            .into_iter()
            .find(|n| n.name == name)
            .ok_or(Error::BindDeviceInvalid)?;
        let ipv4 = nic
            .addr
            .iter()
            .find_map(|a| match a {
                Addr::V4(v4) if !v4.ip.is_link_local() && !v4.ip.is_unspecified() => Some(v4.ip),
                _ => None,
            })
            .ok_or(Error::BindDeviceInvalid)?;
        Ok(Self {
            index: NonZeroU32::new(nic.index).ok_or(Error::BindDeviceInvalid)?,
            name: CString::new(name).map_err(|_| Error::BindDeviceInvalid)?,
            ipv4,
        })
    }

    pub fn index(&self) -> NonZeroU32 {
        self.index
    }

    pub fn name(&self) -> &str {
        // We constructed from a string so this can't fail
        unsafe { std::str::from_utf8_unchecked(self.name.to_bytes()) }
    }

    #[cfg(windows)]
    pub fn ipv4(&self) -> std::net::Ipv4Addr {
        self.ipv4
    }

    /// Replace a wildcard address with this device's own IPv4 address, and refuse
    /// anything that is not on this device.
    #[cfg(windows)]
    pub(crate) fn pin_addr(
        &self,
        addr: std::net::SocketAddr,
    ) -> crate::Result<std::net::SocketAddr> {
        if addr.ip().is_unspecified() || addr.ip() == std::net::IpAddr::V4(self.ipv4) {
            Ok((self.ipv4, addr.port()).into())
        } else {
            Err(Error::BindDeviceInvalid)
        }
    }

    #[cfg(target_os = "macos")]
    pub fn bind_sref(&self, sref: &socket2::Socket, is_v6: bool) -> crate::Result<()> {
        if is_v6 {
            sref.bind_device_by_index_v6(Some(self.index))
                .map_err(Error::BindDeviceSetDeviceError)
        } else {
            sref.bind_device_by_index_v4(Some(self.index))
                .map_err(Error::BindDeviceSetDeviceError)
        }
    }

    #[cfg(not(any(target_os = "macos", windows)))]
    pub fn bind_sref(&self, sref: &socket2::Socket, _is_v6: bool) -> crate::Result<()> {
        let name = self.name.as_bytes_with_nul();
        sref.bind_device(Some(name))
            .map_err(Error::BindDeviceSetDeviceError)
    }

    /// Sets IP_UNICAST_IF. Callers must also bind the socket to [`Self::ipv4`]. IPv6 is
    /// refused: many VPNs do not carry it, which makes it the classic leak.
    #[cfg(windows)]
    pub fn bind_sref(&self, sref: &socket2::Socket, is_v6: bool) -> crate::Result<()> {
        use std::os::windows::io::AsRawSocket;
        use windows_sys::Win32::Networking::WinSock::{IP_UNICAST_IF, IPPROTO_IP, setsockopt};
        if is_v6 {
            return Err(Error::BindDeviceNotSupported);
        }
        // For IPv4 the option takes the interface index in network byte order.
        let index = self.index.get().to_be_bytes();
        let rc = unsafe {
            setsockopt(
                sref.as_raw_socket() as _,
                IPPROTO_IP as i32,
                IP_UNICAST_IF as i32,
                index.as_ptr(),
                index.len() as i32,
            )
        };
        if rc != 0 {
            return Err(Error::BindDeviceSetDeviceError(
                std::io::Error::last_os_error(),
            ));
        }
        Ok(())
    }
}

impl FromStr for BindDevice {
    type Err = crate::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new_from_name(s)
    }
}
