# Patched dependencies

These are copies of four crates by Igor Katson, licensed under Apache-2.0 (see `LICENSE` in
each folder). Upstream: <https://github.com/ikatson/rqbit> and
<https://github.com/ikatson/librqbit-dualstack-sockets>.

Upstream cannot tie its traffic to one network adapter on Windows. Seedhound needs that to
keep traffic inside a VPN, so these changes were made:

| Crate | Version | Change |
| --- | --- | --- |
| `librqbit-dualstack-sockets` | 0.7.0 | `BindDevice` works on Windows: sockets are bound to the adapter's IPv4 address and set `IP_UNICAST_IF`. Wildcard binds are replaced with that address. IPv6 is refused. New `dns` module looks up names through the adapter. |
| `librqbit` | 9.1.0 | HTTP trackers use the adapter on Windows (upstream left them unbound), ignore system proxies, and use the `dns` module. TLS uses Windows' own implementation. `webui` and `examples` removed. `ManagedTorrentShared::output_folder` is public, for `src/storage.rs`. |
| `librqbit-dht` | 9.1.0 | Bootstrap names are looked up with the `dns` module. |
| `librqbit-tracker-comms` | 9.1.0 | UDP tracker names are looked up with the `dns` module. |

Search for `Seedhound` in these folders to find each change. When updating a crate, check
again for new places that open sockets or look up names:

    grep -rnE "UdpSocket::|TcpStream::|TcpSocket::|reqwest::|lookup_host|to_socket_addrs" vendor
