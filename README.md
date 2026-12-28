# NeoTorrent

Native macOS torrent client. SwiftUI on top of a Rust core. Apple Silicon only.

Built as a replacement for WebTorrent Desktop — no Electron, no Node, native
everything.

This is a fork of [lodev09/neotorrent](https://github.com/lodev09/neotorrent)
that adds a built-in video player with AirPlay, DLNA casting, and a DLNA
media server. See [Playback](#playback).

<img alt="NeoTorrent" src="preview.png" height="500" />

## Install

```sh
brew install --cask GravyPouch/tap/neotorrent
```

This installs the signed, notarized release along with ffmpeg. Or grab the
DMG from [Releases](https://github.com/GravyPouch/neotorrent/releases). Both
are available from v0.2.0, the fork's first release.

To build from source and install into `/Applications` instead:

```sh
curl -fsSL https://raw.githubusercontent.com/GravyPouch/neotorrent/main/scripts/install.sh | bash
```

or, from a checkout, `./scripts/install.sh`.

The script needs macOS 15+ on Apple Silicon, Xcode, and
[Homebrew](https://brew.sh). It installs the remaining build tools and
ffmpeg, builds a Release app, and copies it into place. `INSTALL_DIR`,
`CONFIGURATION=Debug` and `SKIP_FFMPEG=1` change the defaults.

The upstream cask (`lodev09/tap/neotorrent`) doesn't include the playback
features in this fork.

## Features

- Add torrents via magnet URI, `.torrent` file, drag-and-drop, or paste
- Card-based torrent list with inline file picker and progress
- Duplicate magnet detection (no accidental re-adds)
- Pause / resume / remove (with optional file deletion)
- Per-file selection (skip files you don't want)
- Built-in video player with AirPlay; plays while still downloading
- Play on DLNA devices (TVs, consoles, receivers) from the player window
- DLNA media server: shares your media files with the local network,
  announced over SSDP and Bonjour (toggleable)
- Plays any format ffmpeg can read: files AVPlayer and AirPlay can't take
  as is (MKV, AVI, WMV, VP9, AV1, DTS, …) are repackaged or re-encoded on
  the fly to H.264/HEVC + AAC/AC-3 HLS
- Resumes torrents on app launch
- Session-wide bandwidth limits (live-updatable)
- Seed ratio limit (auto-pause completed torrents)
- Accepts incoming peer connections (UPnP port forwarding)
- Keeps the Mac awake while downloading (toggleable)
- Downloads to `~/Movies`, filed by year, first letter and title
  (`Movies/2019/P/Parasite/`); folder customizable and filing
  toggleable, both without restart
- macOS default handler for `magnet:` links and `.torrent` files
- Completion notifications + action/chime sound effects (toggleable)

## Architecture

```
SwiftUI app  ──UniFFI──>  Rust core
                          ├── librqbit  (TCP/uTP/HTTP/UDP trackers, DHT,
                          │              piece picker, disk I/O, streaming
                          │              HTTP API)
                          ├── neotorrent-core/media  (playback server:
                          │              direct play or ffmpeg → HLS for
                          │              AVPlayer and AirPlay; DLNA
                          │              renderer control and media server)
                          └── neotorrent-core/{tracker,peer,wire,extension,
                              engine}  (WSS tracker + WebRTC peer transport
                              + BT wire protocol + ut_metadata — built from
                              scratch, currently parallel to librqbit)
```

- `crates/neotorrent-core` — engine, librqbit wrapper, playback server,
  custom WebRTC stack
- `crates/neotorrent-ffi` — UniFFI exports (`NeoTorrentSession`, `parseMagnet`, …)
- `apps/NeoTorrent` — SwiftUI app (XcodeGen-managed project)

The WebRTC modules (`peer.rs`, `tracker.rs`, `wire.rs`, `extension.rs`,
`engine.rs`) are end-to-end working against real WebTorrent peers but not yet
wired into the librqbit-backed download path. They're kept in tree for a future
hybrid client that also speaks WebRTC, behind the off-by-default `webrtc` cargo
feature so the app build doesn't compile them.

## Playback

The built-in player is an AVPlayer window with an AirPlay picker. MP4/MOV
files with H.264 or HEVC video play directly. Everything else is converted
by [ffmpeg](https://ffmpeg.org) while it plays: compatible streams are copied
into HLS untouched, the rest are re-encoded (hardware H.264, or 10-bit HEVC
for HDR). ffmpeg isn't bundled; install it with `brew install ffmpeg`.

The stream is served from this Mac under a random per-playback URL, because
an AirPlay receiver fetches the video itself rather than having it pushed.
The URL uses the Mac's Bonjour name (`your-mac.local`) when that resolves,
and its LAN address otherwise. To use VLC, IINA, mpv, or another app instead,
pick it in Settings → Playback.

### DLNA

The TV button in the player window lists the DLNA renderers found on the
network. Picking one sends it the file and turns the window into its remote
(play/pause, seek). Renderers get the original file when they're likely to
play it, and an H.264 + AC-3/AAC MPEG transport stream converted on the fly
otherwise (or if they refuse the original).

NeoTorrent is also a DLNA media server (Settings → Playback → "Share on
local network", on by default): every media file in your torrents is listed
to devices that browse for one, with the same converted fallback. It's
announced over SSDP (for DLNA clients) and Bonjour (as a web page listing the
files). Like any DLNA server it has no access control, so everyone on the
network can see and fetch those files while it's on.

## Contributing

Build, layout, tests, and release workflow are documented in
[CONTRIBUTING.md](CONTRIBUTING.md).

## Built on

- [librqbit](https://github.com/ikatson/rqbit) — pure-Rust BitTorrent client
- [webrtc-rs](https://github.com/webrtc-rs/webrtc) — pure-Rust WebRTC
- [UniFFI](https://github.com/mozilla/uniffi-rs) — Rust ↔ Swift bridge
- [ffmpeg](https://ffmpeg.org) — converts what the player and receivers
  can't take as is (installed separately)

## Inspiration

Heavily inspired by [WebTorrent Desktop](https://github.com/webtorrent/webtorrent-desktop)
— same drag-a-magnet-and-go UX, but rebuilt as a native macOS app. Goals that
drove the rewrite:

- Drop Electron/Node — ship a single Apple-Silicon binary instead of a 200 MB
  Chromium bundle
- Use the modern Rust BitTorrent stack (`librqbit`) for the wire protocol
- Keep WebTorrent-flavored WebRTC peer support on the roadmap (the
  `neotorrent-core` crates already speak it end-to-end against real WebTorrent
  peers)

## License

[MIT](LICENSE)

---

Made with ❤️ by [@lodev09](http://linkedin.com/in/lodev09/). Playback,
AirPlay and DLNA added in this fork by [@GravyPouch](https://github.com/GravyPouch).
