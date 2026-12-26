# What the Windows sender does, next to the Mac app and luchd

✅ done · ◐ partly · — not yet. The order of the "not yet" rows is the order they are being made in.

| Feature | macOS | Linux | Windows | Notes for Windows |
|---|---|---|---|---|
| Show the screen (main monitor) | ✅ | ✅ | ✅ | Desktop Duplication, NVIDIA/AMD/Intel encoder through Media Foundation |
| The pointer in the picture | ✅ | ✅ | ✅ | drawn into the copy of each frame |
| Find TVs: mDNS | ✅ | ✅ | ✅ | over every network interface |
| Find TVs: ask every address | ✅ | ✅ | ✅ | when mDNS finds nobody; `list --scan` |
| Pairing, TLS, sealed media | ✅ | ✅ | ✅ | code window in the tray; Forget Pairing |
| Guest mode (Allow each time) | ✅ | ✅ | ✅ | `--guest` |
| Notification-area / menu-bar app | ✅ | ✅ (GNOME) | ✅ | |
| Start at login | ✅ | ✅ | ✅ | |
| Watch the TV's heat | ✅ | ✅ | ✅ | |
| Show on TV from the file manager | ✅ | ✅ | ✅ | Explorer's menu and Send To |
| Command line | ✅ | ✅ | ✅ | `list`, `mirror`, `cast`, `diag` |
| The PC's sound on the TV | ✅ | ✅ | ✅ | WASAPI loopback, Opus 5 ms, sealed; silence sent as zeros in 5 ms steps |
| Sound as raw PCM (no Opus) | ✅ | ✅ | ✅ | tray: Sound Format (Automatic, Opus, PCM); `--sound-format`. 16-bit 48 kHz stereo in 5 ms frames of 960 bytes, no head; Automatic follows the receiver's `hw.audio` (PCM to a receiver without Opus); a group agrees on one. Receive on This PC plays both and lists Opus first, PCM first with Receive Sound Uncompressed (`receive --prefer-pcm`); a lost PCM frame is a 3 ms fade, not a click |
| Sound only (TV as a speaker) | ✅ | ✅ | ✅ | tray: the TV's submenu; `sound --to IP` |
| TV volume: louder, quieter, level | ✅ | ✅ | ✅ | tray; `volume up/down/mute/N --to IP` |
| The TV's volume and battery next to its name | ✅ | ✅ | ✅ | tray rows and the browser popup: "🔊 35% · 🔋 80%", the battery only below 100% (PROTOCOL.md 4e, `src/levels.rs`). Asked in the background with a probe hello as the pointer comes over the tray icon and when the menu opens (at most every 3 s, 1.5 s each, all at once); the menu shows what is known and never waits. Kept live during a show from `volume`, `device` and `stats`. Cast TVs: `GET_STATUS`'s volume; DLNA: `GetVolume`/`GetMute` |
| Turn the TV off | ✅ | ✅ | ✅ | tray; `sleep --to IP` |
| Turn the TV on | ✅ | ✅ | ✅ | every TV seen is kept in `known.json` with its MAC (GetIpNetTable2); one that is off is listed as "· off" with Turn On: Wake-on-LAN, and the remote's Bluetooth signal through a paired Luch device that is on (PROTOCOL 4l) when one was learned (by luchd or the Mac app; `wake TV set ble HEX`); `wake [TV]`. Learning the remote here: not yet |
| Which monitor | ✅ | ✅ | ✅ | tray: Screen (with more than one monitor); `--output N` |
| Quality, bitrate, codec | ✅ | ✅ | ✅ | tray: Quality (Auto · the TV's screen, 720p, 1080p, 2K, 4K, in the TV's aspect), Bitrate (automatic or 10–80 Mbit/s), Codec; `--quality`, `--bitrate`, `--codec`, `--size` |
| Show a file from the menu | ✅ | ✅ | ✅ | the TV's submenu: Show File… |
| Add a TV by address or QR link | ✅ | ✅ | ✅ | tray: Add TV by Address or Link… (a link on the clipboard comes filled in); `add LINK\|IP`; its id and token checked against the TV's welcome |
| What plays: title, artist, album, cover, position | ✅ | ✅ | ✅ | Windows' system media controls, sent on change |
| The TV's remote: media keys on the PC | ✅ | ✅ | ✅ | to the player itself; the keyboard's media keys otherwise |
| The TV controls the PC (touch, mouse, keys) | ✅ | ✅ | ✅ | tray: Allow TV to Control This PC (also during a session); `--input`. SendInput onto the monitor shown: the first finger is the pointer, a stylus a synthetic pen (InjectSyntheticPointerInput: pressure, tilt, rotation, barrel, eraser, hover; the pointer before 1809), mouse, wheel and touchpad scrolling, keys by scan code; sealed input (version 1) when the TV offers it; no gamepad (needs a driver) |
| Mirror when Luch starts | ✅ | ✅ | ✅ | tray: to the TV last shown on, once it is found (90 s), or the only TV found |
| Problem reports from the TV | ✅ | ✅ | ✅ | collected with every session; tray: Problem Reports from the TVs; `luch-win reports`. The TV's own log (6a): tray: Save the TVs' Logs, `reports --log [--keep-names]`: asked of each paired TV found over a connection that wants only the log and the reports (nothing shows on the TV), the gzip slices joined, kept in `%APPDATA%\Luch\reports` as a text file and opened; addresses and names replaced with luchd's stand-ins (192.0.2.N, Computer, Receiver N) unless kept |
| Report a problem, its files (6b) and joining a TV's (6d) | ✅ | ✅ | ✅ | tray: Report a Problem…, `luch-win report`: `src/report.rs` with luch_proto::report_files (plan, names, retries, `describe`); the event and luch-files' OPTIONS and PUT through WinHTTP; this PC's facts, the paired TVs' logs and kept reports in a zip. `src/ask.rs`: the ask port (TLS, the TV's pinned certificate, 16/4 connections, 5 s) takes `report_started` only (`asks=report`; a `screen_request` is `unavailable`), a notification opens the form joined to the TV's report. luch-parity `report_files`, `report_started` |
| Automatic crash reports (panics, fatal exceptions, failed sessions) | ✅ | ✅ | ✅ | `src/crash.rs`, the design of luch-linux's `luch_proto::crash`: a spool in `%APPDATA%\Luch\crashes`, a Sentry event through WinHTTP, scrubbed of names and addresses, once an hour per failure and 30 a day; tray: Send Crash Reports Automatically |
| Browser extension (native host) | ✅ | ✅ | ✅ | `browser install` (HKCU keys of Chrome, Edge, Brave, Vivaldi, Chromium, Firefox that have run here); luch-win is the host: TVs, cast (the TV fetches the link; YouTube in its app), state, play/pause/seek, stop. A link the TV cannot fetch (`via: sender`: a private address, a VPN, the page's login) is passed on through this PC as luchd's relay does: fetched with WinHTTP (the system's proxy and certificates) with the page's headers, Range passed, HLS playlists and DASH manifests rewritten to point back here, each link under a token and for that TV only, on a free port of the address the TV knows; the relay goes with the cast. `via: browser`: the same relay, the browser fetching each request (`fetch` messages on the host's pipe, credit and cancel). Episodes (PROTOCOL.md 4b): the page's `nav` goes into `media` and as `media_nav` (`op: nav`), the TV's `media_go` comes to the page as a `go` event, its answer a new cast on the same connection or `nav_failed`, which the host also sends itself after 30 s |
| A game's picture straight from the game | — | ✅ | ✅ | luchd: a Vulkan layer on a Steam Deck (luch-vkcap). Here a DLL in the game (DirectX 11 and 12), and the loader's per-game settings for Vulkan; games with an anti-cheat by screen capture; `LUCH_GAME=off` (docs/design.md, 3a) |
| HDR screen in HDR | ✅ | ✅ | ✅ | the Mac's is off by default (`LUCH_HDR=1`). Here not yet seen on a real HDR TV: an HDR monitor or game, HEVC Main10 or AV1 10-bit in BT.2020 PQ, when the TV's `display.hdr` has `hdr10` |
| One window | ✅ | ✅ | ✅ | Windows.Graphics.Capture: the TV's submenu, One Window (the windows Alt+Tab lists); `--window TITLE\|HWND`, `windows`. At its own size, fitted into the quality chosen; resized, it is scaled into the session's frame; closing it ends the session. Windows 10 draws a yellow border around it (Windows 11 lets it go) |
| Latency lab | ✅ | ✅ | ✅ | the TV's submenu while showing: Latency Lab; `--latency`. luchd's page (Gray-code vsync counter and the QR code of how the stream is set up, luch-latency's pattern and its golden QR test) served on 127.0.0.1 and opened in the browser; the receiver draws its own pattern (PROTOCOL 4j). `sender_stats` now go to the receiver once a second |
| Present (presenter view, ink, black screen) | ✅ | ✅ | ✅ | the TV's submenu: Present…; `present --to IP FILE...`. A PDF (PROTOCOL 4g) or photos (4a) on the TV; luchd's presenter view (current and next slide, notes, timer, clock, laser, pens, undo, clear, B for black; clickers' keys) in the browser on 127.0.0.1 under a token, over a websocket; the slides drawn by Windows.Data.Pdf. Notes from a `.pdfpc` beside the PDF; the notes of `.pptx`/`.odp` and the PDF's own text annotations: not yet (luchd reads them) |
| Several TVs at once (groups) | ✅ | ✅ | ✅ | tray: Play on Several TVs… (the Mac's three choices: This Screen on All TVs, Music in Every Room, Screen Here, Sound There; the TVs ticked, the picture's TV); `group IP[=role]...`. One capture and encoder, each member its own socket and key; D from the members' stats (luchd's policy and test vectors), the clock answered on each member's media socket; a member that leaves is dropped, the last one out or Stop ends it on all. Adding or removing a member while it plays, the offset slider and saved per-route offsets: not yet (route presets are sent) |
| This PC's own speakers in step with a group | — | — | ✅ | the group window's *This PC's speakers too*; `group ... --here`. No driver: each app's session turned down to −140 dB, each app captured by process loopback (after its session volume, in float) and multiplied back, played here at pts + D + this output's offset, a member of the calibration; put back on stop, by a guard process after a crash, and when an app Windows kept turned down comes back (docs/design.md, 6a). Windows 10 2004 or later |
| Extend the desktop to the TV | ✅ | ✅ | — | needs an indirect display driver (IddCx): not made, see below |
| Connect directly (Wi-Fi Direct) | ✅ | ✅ | — | Windows gives apps no Bluetooth LE L2CAP channel, which the request goes over: see below |
| A browser as the receiver (web receiver) | ✅ | ✅ | ✅ | tray: Web Receiver (on or off, the address, Copy Address, Show QR Code, the browsers in, the ones allowed to forget); `web [--port N] [--bind IP]`. luchd's page on `https://<this PC>:47801/` (plain HTTP there is sent to HTTPS), a self-signed certificate kept in `%APPDATA%\Luch` for every address a browser came to; a new browser shows a code and this PC asks with the same code (Allow/Deny, 60 s; three refusals and an address waits an hour), an allowed one keeps an HttpOnly cookie. The session is a mirror over its websocket: control lines as text, each frame whole as a binary message, H.264 (WebCodecs) and this PC's sound; a browser that lags skips to the next keyframe |
| Google Cast TVs (Cast Streaming) | — | ✅ | ✅ | luchd's code (`src/tvs/`, docs/other-tvs.md): H.264 and Opus, AAC from Media Foundation for a TV without Opus; `LUCH_CAST_DELAY_MS` |
| AirPlay TVs and speakers | — | ✅ | ✅ | the screen and sound to an Apple TV or AirPlay 2 TV, the sound alone to a speaker; the code it shows (4 to 8 digits) or the password asked in the code window, the pairing kept in `airplay.json`; the old way, keyed by FairPlay, for devices that pair only that way |
| Miracast on the network (MS-MICE) | — | ✅ | ✅ | the PIN asked in the code window; Constrained Baseline when the sink takes only that |
| Miracast over Wi-Fi Direct | — | ✅ | ◐ | found here while the menu is open (luchd's schedule and IE reader; a sink with MS-MICE details goes over MICE), shown through Windows' own Connect panel (Win+K): Windows gives apps no Wi-Fi Direct Miracast source (docs/other-tvs.md) |
| Calibrate the sound delay with the microphone | ✅ | ✅ | ✅ | tray, while several TVs play: Calibrate the Sound with the Microphone; `group ... --calibrate`. Each member that plays sound and probes (`sync.probe`) plays four 2–6 kHz log sweeps in its turn (PROTOCOL.md 4k `probe`), the default microphone records them through WASAPI with each buffer's capture time on the pts clock, the Mac's detector (the receiver's Probe.java: analytic correlation in 1.5–7 kHz, the earliest strong peak, 12 dB over the noise, sweeps agreeing within 0.5 ms) finds each arrival, a member not heard well is asked once more louder, and luchd's `offsets_from_heard` sets each one's `offset`. The outcome in a notification. The offsets are not kept per output route yet |

## What is left, and what each would take

**Extend the desktop (a second monitor that only the TV shows).** Windows adds a monitor only through a display
driver: since Windows 10 an *indirect display driver*, a user-mode UMDF 2 driver on the IddCx class extension
(`IddCxAdapterInitAsync`, `IddCxMonitorCreate`/`Arrival` with an EDID or a mode list of our own, a swap chain per
monitor whose frames the driver takes with `IddCxSwapChainReleaseAndAcquireBuffer`). luch-win cannot do it from user
code: there is no API for a process to add a monitor (`ChangeDisplaySettingsEx` only changes the modes of monitors
that exist, and a "dummy plug" is hardware). What it would take:

- the driver itself (C/C++ against the WDK; Microsoft's IddSampleDriver is the starting point; the open
  virtual-display drivers that Sunshine's forks bundle show the same shape), with modes up to the TV's (4K, 120 Hz);
- **signing**: a driver loads on a normal Windows only when signed through Microsoft's attestation (an EV
  code-signing certificate and a Partner Center account) or with test signing turned on (`bcdedit /set testsigning
  on`, a watermark, Secure Boot off): this is why it is not done here;
- an installer step (`pnputil /add-driver`, a device node made with `SwDeviceCreate` or devcon) and an uninstall;
- luch-win's side is small once a monitor appears: it is an output like any other, so DDA or WGC captures it, the
  tray adds Extend to each TV's submenu, and the driver is told over a private IOCTL to add a monitor of the TV's
  size when the session starts and remove it when it ends (as luchd's `niri-virtual` and the Mac's CGVirtualDisplay).
  docs/design.md, section 7, has what Sunshine does instead (no driver of its own).

**Connect directly (Wi-Fi Direct, PROTOCOL 4m).** The sender finds the TV's card over Bluetooth LE, opens an LE
L2CAP connection-oriented channel on the PSM the card gives, runs the usual TLS control channel over it and asks for
a Wi-Fi Direct group (`{"t":"direct"}`); the TV answers with the group's name and passphrase, and the sender joins it
as a plain Wi-Fi network. luchd does the channel with the kernel's L2CAP socket, the Mac with
`CBPeripheral.openL2CAPChannel`.

Windows stops at the second step: it has no public API for an LE L2CAP channel. WinRT's `Windows.Devices.Bluetooth`
covers advertisements (the card could be read with `BluetoothLEAdvertisementWatcher`) and GATT, Winsock's `AF_BTH`
sockets are RFCOMM only, and L2CAP is open only to a kernel-mode profile driver. `Windows.Devices.WiFiDirect` does not
help either: the TV's group is made on request and never advertised for Wi-Fi Direct discovery, so there is nothing
to find before the request. The other half is easy and is what luch-win would use: the WLAN API (`WlanSetProfile`
with a WPA2-PSK profile of the group, `WlanConnect`, the old profile back afterwards), then a session to
`addr:tls_port` with the pin, as to any TV.

What it would take: either a transport Windows has on the receiver's side, a GATT service carrying the same TLS bytes
(a characteristic written and one notified, about 180 bytes a write at the usual MTU: slow, but only the few lines of
the request go over it), which is a change to the protocol and to luch-android first; or a signed kernel-mode driver
for the channel, which is out of proportion. The `direct` request also works over TLS on the LAN, but a sender that
has the LAN has no need of it.

## TVs without Luch: what luchd does, next to this program

luchd (luch-linux `luchd/src/tv/`, `luchd/src/airplay/`, luch-linux main 16b4dfa2) next to `src/tvs/` here, which was
vendored from a8a7e338 and has since had luchd's media and group code ported. ✅ here too · ◐ partly · — not here.

| Feature | luchd | Windows | Notes |
|---|---|---|---|
| Find DLNA renderers (SSDP `MediaRenderer:1`, out of every LAN interface) | ✅ | ✅ | plain UDP from each LAN address (`tvs/ssdp.rs`) |
| DLNA: play a link or a file (SetAVTransportURI, Play, state polled, seek, pause, end) | ✅ | ✅ | SOAP over a small HTTP client bound to the LAN address (`tvs/http.rs`) |
| DLNA: photos, an album, a slideshow | ✅ | ✅ | |
| DLNA: volume (RenderingControl) | ✅ | ✅ | |
| DLNA: the screen (the last resort: a live MPEG-TS "video", seconds late) | — (not yet) | ✅ | `tvs/live_ts.rs`, `show.rs` `dlna`; 2.5-2.9 s on an XGIMI MoGo 4 (its ExoPlayer waits for 2.5 s of buffer). What luchd and the Mac must do the same way: docs/other-tvs.md, "The screen over DLNA" |
| Google Cast: play a link or a file (Default Media Receiver: LOAD, PLAY, PAUSE, SEEK, rate, subtitles) | ✅ | ✅ | |
| Google Cast: photos, an album, a slideshow | ✅ | ✅ | |
| Google Cast: the screen and sound (Cast Streaming) | ✅ | ✅ | |
| Google Cast: sound alone through the mirroring receiver when the TV lacks the audio one (XGIMI) | ✅ | ✅ | luchd 6d5ce98f |
| AirPlay: play a link (the play queue, `/play`), its state and commands | ✅ | ✅ | over the pairing kept from its screen or sound; `unhandledURL` fetched through `relay::Fetch` (WinHTTP) |
| AirPlay: a photo (`PUT /photo`) | ✅ | ✅ | one JPEG at a time |
| AirPlay: photos mirrored as stills (a device without `/photo`, an album, one keyed by FairPlay) | ✅ | ✅ | the photo decoded by WIC, turned upright by its EXIF, fitted, and encoded as one IDR by Microsoft's software H.264 encoder (luchd: GStreamer and FFmpeg); I_PCM when that fails or with `LUCH_STILLS=pcm` |
| AirPlay: the old way keyed by FairPlay (Apple TV 3, projectors' receivers such as XGIMI's) | ✅ | ✅ | luchd's fairplay.rs (pure Rust, from doubletake, LGPL-3.0-or-later), with its fake receiver and tests (luchd af200b7d) |
| AirPlay: videos and links to a device of the old way (XGIMI's) | — | ✅ | AirPlay 1's `/play` (a binary plist) on its `_airplay._tcp` port (7000), unpaired; XGIMI's `/playback-info` says only `readyToPlay` 0, so the state, position, pause and seek are told from what was asked, and its end is not seen. Shown live on a MoGo 4, 2026-12-06 (luchd offers no links there) |
| AirPlay pictures woken through the TV's Cast way before they start | ✅ (87d891b3) | ✅ | stills and the screen; a still goes three times in a row (XGIMI's decoder shows a picture once two more have come); SEI left out so the IDR leads (XGIMI's receiver takes only such a picture as a key frame) |
| AirPlay: a TV that ends the picture at once woken through its Cast way and shown it again | ✅ | ✅ | luchd 86f854e9, 7297da89 |
| AirPlay: the TV's timing requests answered during the setup (LG) | ✅ | ✅ | luchd d5c9a427, 93cfc1c5 |
| AirPlay: RAOP `Transport` with a port range; an `_airplay._tcp` announcement without `deviceid`; a TV heard by RAOP alone keeps its screen | ✅ | ✅ | luchd cde8df1f, cdb3e5f3, 3e72fbc9 |
| AirPlay speakers in step with a group (PROTOCOL.md 4k) | ✅ | ✅ | `tvs/airplay/group.rs`: the group's sound before its encoder, each block at pts + D and its own offset; D at least 300 ms. The tray's Play on Several TVs and `group --airplay` |
| A presentation on a TV without Luch (pages as pictures) | ✅ | ✅ | a PDF from the tray's Show File…, `play` or the browser: its pages drawn by Windows.Data.Pdf at 1920 px as they are about to be shown (the one asked and the next), an album to DLNA and Cast, stills to AirPlay |
| A second screen at the TV's size | ✅ | — | no: needs an indirect display driver (see above) |
| Miracast over Wi-Fi Direct | ✅ (wpa_supplicant P2P) | ◐ found by luch-win, shown by Windows' Connect | no: Windows lets no app be a Wi-Fi Direct Miracast source (docs/other-tvs.md) |
| The browser extension's links on Cast, AirPlay and DLNA TVs | ✅ (luchctl native host lists every row) | ✅ | the native host lists these rows too and plays their links |
| Command line: list, play, control and stop on TVs without Luch | ✅ (`luchctl devices`, `cast`, `pause`...) | ✅ | `luch-win tvs` lists them; `luch-win play` plays until it ends or Ctrl-C; `luch-win playing [TV] pause|seek S|next|stop|volume N|...` tells a running play from another console (127.0.0.1, a token in a file of this user's) |
| Tray: files, pause, stop and volume of a TV without Luch | ✅ | ✅ | *Show File…*, then *Pause / Play*, *Stop Playing*, louder, quieter, mute while it plays |
