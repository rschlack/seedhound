# Seedhound

Torrent search and download for Windows. It finds well-shared films, TV, ebooks, audiobooks and
music that fit your limits, gets whole TV seasons, and reaches the internet only through your VPN.

![Movie search with demo data: A Trip to the Moon (1902), a public-domain film](assets/screenshot.png)

## Install

Download **Seedhound-Setup** from the Releases page and run it. It does not need administrator
rights. There is also a portable `.exe` that needs no installation.

Windows may warn that the publisher is unknown, because the program is not code-signed. Choose
**More info**, then **Run anyway**, or compare the file with `SHA256SUMS.txt` first.

## Use

1. Connect your VPN. The top right corner turns green and names the adapter in use.
2. Choose **Movie**, **TV season**, **Ebook**, **Audiobook**, **Music** or **Anything**, and set
   the largest size, the resolutions or file formats, and the fewest seeders you accept.
3. Press **Download best match** or **Download season**.

For a season, Seedhound looks for one torrent with every episode. If none fits, it builds the
season from single episodes and keeps the total under your limit. It compares the result with
the list of aired episodes and tells you what is missing. For films and TV it downloads only
video and subtitle files, so a program disguised as a film is never saved as one.

If a torrent contains files that Windows can run, such as `.exe`, `.msi`, `.bat` or `.lnk`,
Seedhound pauses it before it starts, lists those files and asks whether to continue. This
includes films, TV, books and music, where such files are never wanted and are left out. If you
answer no, the torrent and its files are deleted. Until you agree to a program, anything stored
for it has a name ending in `.blocked`, which Windows does not run. The check goes by file name.
It does not look inside archives such as `.zip` or `.iso`, and it is not a virus scanner.

For books and music, type the title, the author or artist, or both. **Download best match** appears
when a result is exactly that title. Seedhound downloads only book files, or audio files with their
covers, and takes one copy when a track comes in several formats. If you choose formats, results
that do not name one of them are hidden. Books and music often have few seeders, so lower that
limit if you see nothing.

### Search sources

The Internet Archive works without any setup. To search other sites, install
[Prowlarr](https://prowlarr.com) or [Jackett](https://github.com/Jackett/Jackett), add the sites
you want there, then press **Settings > Find Prowlarr or Jackett on this PC**. Any other Torznab
address also works. Seedhound does not come with a list of torrent sites.

## How the VPN protection works

- **Bound sockets.** Every peer, tracker, DHT, DNS and internet search connection is bound to
  the VPN adapter. Windows will not send it through another one.
- **Kill switch.** The adapter is checked every second. If it disconnects or changes address,
  the torrent session stops. It resumes when the VPN is back.
- **Blocked by default.** With no VPN connected, nothing is sent.
- **One exception.** A Prowlarr or Jackett on this PC or your own network is reached directly.
- **No side doors.** IPv6, UPnP and local peer discovery are off. Tracker names are looked up
  through the VPN, not by Windows.

`tests/protection.rs` checks this with real sockets. With a VPN connected,
`cargo test --test live real_vpn -- --ignored` downloads part of a Debian image and asks Windows
which address every socket uses.

What it cannot do:

- It recognises a VPN by its adapter. Use **Settings > Check my public address** to confirm that
  the address others see belongs to your VPN.
- A VPN that runs only as a browser extension or proxy has no adapter, so it will not work.
- Prowlarr and Jackett connect to sites by themselves. Your VPN has to cover them too.
- Mesh networks such as Tailscale are not treated as a VPN unless you select them.

## What it connects to

Peers and trackers of your torrents and public DHT nodes; archive.org for searches; api.tvmaze.com
with the show title, for episode lists; ifconfig.co, only when you press the check button; and the
sources you add. If your VPN's DNS server does not answer, 9.9.9.9 and 1.1.1.1 are used through the
VPN. There is no telemetry. Settings, including API keys in plain text, are in
`%APPDATA%\Seedhound`.

## Build

Install [Rust](https://rustup.rs) with the Visual Studio C++ build tools, then:

    cargo build --release
    cargo test

To publish a release, push a tag such as `v0.1.0`. GitHub Actions builds the installer.

## Legal

**Seedhound is not for copyright infringement.** It is a general-purpose tool for content you have
the right to download and share, such as public-domain works, freely licensed media and Linux
images. Torrents also upload what you download to other people, and you alone are responsible for
what you download and share. The VPN protection is there for privacy and does not make
infringement legal.

Seedhound shows a short version of this notice and the disclaimer the first time it starts, and
continues only if you agree.

### Disclaimer

- **No warranty.** Seedhound is provided "as is", without warranty of any kind. To the extent the
  law allows, its authors and contributors are not liable for any claim, damage, data loss or legal
  consequence that comes from using it. See [LICENSE](LICENSE).
- **No guarantee of anonymity.** The VPN protection lowers the risk of exposing your address, but no
  software can rule it out. Your VPN provider and your settings matter too.
- **Third-party search.** The only search source built into Seedhound is the Internet Archive.
  Seedhound does not include, install or operate any other torrent search engine or index. To search
  other sites, you must obtain and configure compatible third-party software, such as Prowlarr or
  Jackett, yourself. Seedhound does not control or endorse those services or the content they make
  available.
- **No control over content.** Seedhound hosts no files. Search results come from third parties,
  and their legality, safety and accuracy are not checked. Scan what you download.
- **Not affiliated.** Seedhound is not connected to or endorsed by the Internet Archive, Prowlarr,
  Jackett, TVmaze or any VPN provider.
- **Not legal advice.** Laws differ between countries. Knowing and following yours is up to you.

MIT licensed. The torrent engine is [rqbit](https://github.com/ikatson/rqbit) by Igor Katson
(Apache-2.0), with the changes listed in [vendor/README.md](vendor/README.md).
