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
| Watch the TV's heat and battery | ✅ | ✅ | ✅ | |
| Show on TV from the file manager | ✅ | ✅ | ✅ | Explorer's menu and Send To |
| Command line | ✅ | ✅ | ✅ | `list`, `mirror`, `cast`, `diag` |
| The PC's sound on the TV | ✅ | ✅ | ✅ | WASAPI loopback, Opus 5 ms, sealed; silence sent as zeros in 5 ms steps |
| Sound only (TV as a speaker) | ✅ | ✅ | ✅ | tray: the TV's submenu; `sound --to IP` |
| TV volume: louder, quieter, level | ✅ | ✅ | ✅ | tray; `volume up/down/mute/N --to IP` |
| Turn the TV off | ✅ | ✅ | ✅ | tray; `sleep --to IP` |
| Turn the TV on | ✅ | ✅ | ✅ | every TV seen is kept in `known.json` with its MAC (GetIpNetTable2); one that is off is listed as "· off" with Turn On: Wake-on-LAN, and the remote's Bluetooth signal through a paired Luch device that is on (PROTOCOL 4l) when one was learned (by luchd or the Mac app; `wake TV set ble HEX`); `wake [TV]`. Learning the remote here: not yet |
| Which monitor | ✅ | ✅ | ✅ | tray: Screen (with more than one monitor); `--output N` |
| Quality, bitrate, codec | ✅ | ✅ | ✅ | tray: Quality (Auto · the TV's screen, 720p, 1080p, 2K, 4K, in the TV's aspect), Bitrate (automatic or 10–80 Mbit/s), Codec; `--quality`, `--bitrate`, `--codec`, `--size` |
| Show a file from the menu | ✅ | ✅ | ✅ | the TV's submenu: Show File… |
| Add a TV by address or QR link | ✅ | ✅ | ✅ | tray: Add TV by Address or Link… (a link on the clipboard comes filled in); `add LINK\|IP`; its id and token checked against the TV's welcome |
| What plays: title, artist, album, cover, position | ✅ | ✅ | ✅ | Windows' system media controls, sent on change |
| The TV's remote: media keys on the PC | ✅ | ✅ | ✅ | to the player itself; the keyboard's media keys otherwise |
| The TV controls the PC (touch, mouse, keys) | ✅ | ✅ | ✅ | tray: Allow TV to Control This PC (also during a session); `--input`. SendInput onto the monitor shown: the first finger or the stylus is the pointer, mouse, wheel and touchpad scrolling, keys by scan code; no gamepad (needs a driver) |
| Mirror when Luch starts | ✅ | ✅ | ✅ | tray: to the TV last shown on, once it is found (90 s), or the only TV found |
| Problem reports from the TV | ✅ | ✅ | — | |
| Browser extension (native host) | ✅ | ✅ | ◐ | `browser install` (HKCU keys of Chrome, Edge, Brave, Vivaldi, Chromium, Firefox that have run here); luch-win is the host: TVs, cast (the TV fetches the link; YouTube in its app), state, play/pause/seek, stop. Passing a stream on through the PC (`via: sender`): not yet |
| One window | ✅ | ✅ | ✅ | Windows.Graphics.Capture: the TV's submenu, One Window (the windows Alt+Tab lists); `--window TITLE\|HWND`, `windows`. At its own size, fitted into the quality chosen; resized, it is scaled into the session's frame; closing it ends the session. Windows 10 draws a yellow border around it (Windows 11 lets it go) |
| Latency lab | ✅ | ✅ | ✅ | the TV's submenu while showing: Latency Lab; `--latency`. luchd's page (Gray-code vsync counter and the QR code of how the stream is set up, luch-latency's pattern and its golden QR test) served on 127.0.0.1 and opened in the browser; the receiver draws its own pattern (PROTOCOL 4j). `sender_stats` now go to the receiver once a second |
| Present (presenter view, ink, black screen) | ✅ | ✅ | ✅ | the TV's submenu: Present…; `present --to IP FILE...`. A PDF (PROTOCOL 4g) or photos (4a) on the TV; luchd's presenter view (current and next slide, notes, timer, clock, laser, pens, undo, clear, B for black; clickers' keys) in the browser on 127.0.0.1 under a token, over a websocket; the slides drawn by Windows.Data.Pdf. Notes from a `.pdfpc` beside the PDF; the notes of `.pptx`/`.odp` and the PDF's own text annotations: not yet (luchd reads them) |
| Several TVs at once (groups) | ✅ | ✅ | ✅ | tray: Play on Several TVs… (the Mac's three choices: This Screen on All TVs, Music in Every Room, Screen Here, Sound There; the TVs ticked, the picture's TV); `group IP[=role]...`. One capture and encoder, each member its own socket and key; D from the members' stats (luchd's policy and test vectors), the clock answered on each member's media socket; a member that leaves is dropped, the last one out or Stop ends it on all. Adding or removing a member while it plays, the offset slider and saved per-route offsets: not yet (route presets are sent) |
| Extend the desktop to the TV | ✅ | ✅ | — | needs an indirect display driver (IddCx) |
| Connect directly (Wi-Fi Direct) | ✅ | ✅ | — | |
| A browser as the receiver (web receiver) | ✅ | ✅ | — | |
| Calibrate the sound delay with the microphone | ✅ | ✅ | — | |
