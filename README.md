<p align="center"><img src="assets/luch.svg" width="128" alt="Luch"></p>

# Luch — Windows sender (and receiver)

Receiver: [luch-android](https://github.com/Luch-stream/luch-android) · Other senders: [Linux](https://github.com/Luch-stream/luch-linux) · [macOS](https://github.com/Luch-stream/luch-linux/tree/main/macos)

**A *To TV* button on every web video:** the Luch extension for Chrome, Edge, Brave and other Chromium browsers (Luch must be installed here too).

<a href="https://chromewebstore.google.com/detail/luch-%E2%80%94-send-videos-to-a-t/ekjbcgaelnobmdedabnbedpflgphhdfk"><img src="https://img.shields.io/chrome-web-store/v/ekjbcgaelnobmdedabnbedpflgphhdfk?style=for-the-badge&logo=googlechrome&logoColor=white&label=Add%20to%20Chrome&color=4285F4" height="28" alt="Luch for Chrome: send a page's video to a TV (Chrome Web Store)"></a>

## Install

1. **Download [luch-win-setup.exe](https://github.com/Luch-stream/luch-win/releases/latest/download/luch-win-setup.exe).**
   If the browser says the file is not commonly downloaded: Edge: *…* → *Keep* → *Show more* → *Keep anyway*;
   Chrome: *Keep*.
2. **Open it.** Windows may say *Windows protected your PC*: click *More info*, then *Run anyway*. Then *Do you want
   to allow this app from an unknown publisher to make changes to your device?*: *Yes*. Then *Next*, *Install*,
   *Finish*.

   <img src="docs/img/setup-welcome.png" width="420" alt="Luch Setup: Welcome">
3. **Click Luch's icon next to the clock and pick your TV.** (Windows may hide it under the **^** arrow.) The TV needs
   [Luch for Android](https://github.com/Luch-stream/luch-android); the first time it shows a code to type in here.

   <img src="docs/img/tray-menu.png" width="300" alt="Luch's menu: the TVs found, then the settings">

That is all: Windows does not ask about the firewall, and Luch starts with Windows.

**Updates come by themselves.** Once a day Luch asks GitHub whether there is a newer Luch (nothing about this PC is
sent), downloads it and checks it. A notification says so; a click on it, or on *Update to …* at the top of the menu,
installs it (Windows asks once more: *Yes*) and Luch starts again. Never in the middle of a showing: asked during
one, it waits until the showing ends and asks again. *Check for Updates Automatically* in the menu turns this off;
*Check for Updates* asks now.

<img src="docs/img/tray-update.png" width="300" alt="Update to 0.5.1 at the top of the menu">

Luch («ray» in Russian) shows this PC's screen on an Android TV or projector with the latency of game streaming:
Desktop Duplication takes the picture on the GPU, the D3D11 video processor turns it into NV12 and the card's own
hardware encoder (NVIDIA, AMD, Intel, through Media Foundation) makes AV1, HEVC or H.264, sent the moment it is out.
Nothing else is to be installed: the encoders come with the graphics driver, the decoders are built into
`luch-win.exe`.

## Use

From the [releases](https://github.com/Luch-stream/luch-win/releases) (or the latest build of `main` in Actions):

- **`luch-win-…-setup.exe` installs Luch for every user of this PC**: Program Files, a Start menu shortcut, the
  firewall rule for Luch on every network type (nobody is asked about it: a home network Windows calls Public has
  TVs too), the browser extension's link for every user and browser, and, if chosen, starting with Windows for
  everyone. Run again over an installed Luch (or by the update) it keeps its folder and whether it starts with
  Windows. It is removed in *Apps & features*; each user's settings, pairings and list of TVs stay in their own
  `%APPDATA%\Luch` (unless the person removing it says to delete theirs), and Explorer's *Show on TV* goes when it
  starts the installed copy. `/S` installs or removes it without a question.
- **`luch-win.exe` alone runs from anywhere** (portable): it asks the firewall once, and *Start with Windows* is per
  user. It does not replace itself: when there is a newer Luch, its menu has *Download Luch …*, which opens the
  release's page.

Started, Luch goes into the notification area.

- **Its menu lists the TVs on this network**, found with mDNS over every network interface, IPv4 and IPv6, or by
  asking every address of the LAN when mDNS finds nobody. A TV is reached at its IPv4 address when it has one, else
  (an IPv6-only network) at its global IPv6 address, else its link-local one; Luch listens on both families too. The portable copy's first start asks the firewall to let Luch hear the
  TVs' answers (*Private networks* is enough); the installed one has its rule already.
- **A click on a TV shows the screen there**, with the pointer and this PC's sound (*Send This PC's Sound*); the
  same click, or *Stop Showing*, ends it. *Sound Format* sends the sound as Opus or as raw PCM (uncompressed: about
  1.5 Mbit/s instead of 0.1, no codec in the way); *Automatic* takes what the TV lists first, PCM for a receiver
  without Opus (the iPad app). A TV that does not play the chosen one gets the other; several TVs agree on one.
- **The first time, the TV shows a code**, typed into the small window that comes up: the PC and the TV are paired,
  and from then on the TV lets this PC in by itself, over TLS, with every frame sealed. *Forget Pairing* undoes it.
- **TVs without Luch are in the menu too**: Chromecasts and Google TVs (Google Cast), Apple TVs, AirPlay 2 TVs and
  AirPlay speakers, and Miracast sinks on the network. Each row has its way's icon; *Show Screen* takes the best way
  (Luch, Google Cast, Miracast, then AirPlay) and *Other ways…* another. An AirPlay device may show a 4-digit code
  and a Miracast sink an 8-digit PIN: they are typed in the same small window. A Miracast TV reached only over Wi-Fi
  Direct opens Windows' own *Connect* panel (Win+K), where the TV is picked: Windows lets no app do that part
  ([docs/other-tvs.md](docs/other-tvs.md)).
- **_One Window_ in a TV's submenu shows one window alone** (Windows.Graphics.Capture), at its own size and shape,
  wherever it is on the desktop and whatever covers it; made bigger or smaller, it stays fitted on the TV, and
  closing it ends the showing. Windows 10 draws a yellow frame around a window being shown; Windows 11 does not.
- **_Play on Several TVs…_ plays to a group of TVs in step** (PROTOCOL 4k), as the Mac app: *This Screen on All
  TVs* (the picture and sound everywhere, at one delay), *Music in Every Room* (this PC's sound only, the TVs as
  speakers) or *Screen Here, Sound There* (the picture on one TV at once, its sound on the others, waiting for it).
  Receivers that keep time (Luch for Android) play together to a few milliseconds; older ones play as soon as they
  can. *Stop Showing* stops them all; a TV that leaves by itself is dropped and the others play on.
  *This PC's speakers too* plays the PC's own sound in step with the TVs (one TV is then enough), with nothing to
  install (Windows 10 2004 or later): every app is turned down while it plays and Luch plays their sound itself, D
  later, as a receiver would; the apps are put back as they were when it stops, even after a crash. The PC's own
  screen stays ahead: it is the source (docs/design.md, 6a).
  While they play, *Calibrate the Sound with the Microphone* has each TV that plays sound chirp a few times in turn,
  hears them with this PC's microphone, and sets each one's delay so that all are heard together (a soundbar's or a
  projector's own processing included); keep the room quiet for the few seconds it takes.
- **_Latency Lab_** (the TV's submenu while it shows the screen; `--latency`) opens a page in the browser that counts
  this screen's refreshes in Gray code under a QR code of how the stream is set up, while the TV draws its own
  pattern over the picture: film both with a phone at 240 fps and luch-linux's `luch-latency` reads glass-to-glass
  latency off the video (luch-linux `docs/latency-lab.md`).
- **_Present…_ in a TV's submenu shows a PDF or photos as slides** with a presenter view in the browser here: the
  current and next slide, the notes (from a `.pdfpc` file beside the PDF), a timer; the arrow keys, Page Up/Down or
  a clicker turn the slides, the mouse over the slide is the TV's laser pointer, dragging draws on it, B blacks the
  TV out. The TV draws the pointer and the ink itself, sharp at its own resolution.
- Each TV's submenu also has *Sound Only* (the TV as this PC's speaker), *Show File…*, *Louder*, *Quieter*, *Mute*,
  *Turn Off the TV* and *Forget Pairing*. *Add TV by Address or Link…* lists a TV that mDNS does not reach, by its address or the link of the QR code its
  Luch shows (`luch://connect?…`, filled in from the clipboard); *Screen* (with
  more than one monitor), *Codec* (*Automatic*: the best codec both this PC and the TV do in hardware, AV1 first,
  then HEVC, then H.264, unless the TV measured one of them slower to decode), *Quality* (720p to 4K in the TV's aspect, or the TV's own screen) and *Bitrate*
  choose what the next session takes.
- **A TV seen before that is off now is listed as *· off*, with *Turn On***: Wake-on-LAN (its MAC is noted while it
  is on), or its remote's Bluetooth signal, sent by another Luch device that is on, for a TV that leaves the network
  in standby (XGIMI). What is known is kept in `%APPDATA%\Luch\known.json`, the same fields as the Mac app's.
- **With *Allow TV to Control This PC*, the TV's touch screen, keyboard and mouse work this PC** while it shows the
  screen (a TV or tablet that offers it): a touch is the pointer, a keyboard types as one plugged in here, a stylus
  is a real pen (pressure, tilt, rotation, its button and eraser, hovering; Windows 10 1809 or later). From a paired
  TV that can seal it, what is typed there comes sealed with the session's key. Turned off during a session, the
  control is taken back at once.
- *Problem Reports from the TVs*: the crash and error reports a paired TV keeps come over with each session, or when
  asked; each opens as text with a link that files it as an issue (nothing is sent by itself).
  *Save the TVs' Logs* there asks each paired TV for its own Luch log and opens it as a text file, addresses and
  names replaced (`luch-win reports --log`; `--keep-names` keeps them), for a problem report made by hand.
- *Report a Problem…* (in a build with a report address): what went wrong, Attach Files… and Send. The report is
  one event in the developers' GlitchTip with this PC's facts and, in a zip, the paired TVs' logs (addresses and
  names replaced) and kept reports; small files go in the event, the others to luch-files next to it, as every Luch
  device sends them (luch-android PROTOCOL.md 6b). The number (`LUCH-` and 8 letters and digits) is shown at the
  end, with the files that did not go. Without a report address it only saves the zip. When a paired TV's person
  starts a report there, a notification here ("The TV ... is reporting a problem") opens the form joined to it:
  one number for both (6d; the TV reaches this PC on its ask port, TLS on 47804 or any free one, announced as
  `_luchsrc._tcp` with `ask=` and `asks=report`). `luch-win report [--file F]... [--join ID] TEXT` does the same.
- *Send Crash Reports Automatically* (on by default, in a build with a report address): when luch-win crashes (a
  panic, a fatal exception) or a session or feature fails (the screen could not be shown, receiving or the web
  receiver did not start), one short report goes to the developers' GlitchTip by itself: what failed, where in the
  code, luch-win's version, the Windows version and the CPU architecture. Never logs, files, the user's, the PC's or
  the TVs' names, home folders, IP, MAC or e-mail addresses; the same failure at most once an hour, 30 a day. A
  crash is written to `%APPDATA%\Luch\crashes` first and sent then or at the next start. Unticked, nothing is kept
  or sent (`%APPDATA%\Luch\auto-reports` holds `off`). Only a build given `LUCH_REPORT_DSN=<DSN>` (at build time,
  or in the environment) sends anything; the release builds take it from CI.
- **The Luch browser extension** ([Chrome Web Store](https://chromewebstore.google.com/detail/luch-%E2%80%94-send-videos-to-a-t/ekjbcgaelnobmdedabnbedpflgphhdfk); source in luch-linux `browser-extension`) casts a page's video to a TV
  through luch-win, which lets the browsers reach it each time the tray starts (the installer registers it for everyone;
  `luch-win browser install` by hand): the TV plays the link itself, the page's controls follow it. A link the TV
  cannot reach (a private address, a VPN, the page's login) is passed on through this PC, playlists (HLS, DASH) and
  all: by default the browser fetches it (its VPN or proxy extension and its cookies apply) and luch-win hands the
  bytes to the TV; chosen in the extension's popup, or when the browser's way fails, luch-win fetches it itself with
  the page's headers.
- **_Web Receiver_ lets any browser on the LAN show this screen** (a TV's or a phone's browser, another computer's),
  as luchd and the Mac app do: turned on, its submenu gives the address (`https://<this PC>:47801/`, also as a QR
  code), and the page there, with *Watch* pressed, shows this PC's screen and plays its sound (WebCodecs, H.264).
  The certificate is this PC's own, so the browser asks once to go on; a browser not seen before shows a code and
  this PC asks, with the same code, whether to let it in. Allowed, it is not asked again (*Forget* in the submenu).
- *Mirror When Luch Starts* shows the screen on the TV it was last shown on as soon as that TV is found (or on the only
  TV there is).
- *Watch the TV's Heat*, *Start with Windows*, and *"Show on TV" in Explorer's menu* (photos, videos,
  sounds and PDFs, also in *Send To*).
- **_Receive on This PC_ makes the PC a receiver too**, as the TV is: another computer (a Mac, a Linux laptop,
  another PC) finds it, shows its screen and plays its sound here, in a full-screen window (F11, a double click or
  Esc for a window; closing it ends the showing). An unknown sender pairs with a code this PC shows, or, without
  encryption, is let in with *Allow*. The picture is decoded by the graphics card, H.264, HEVC and AV1 alike, with
  the FFmpeg built into luch-win (D3D11VA, on the card's own video decoder; nothing to install, no Store extension);
  a codec the card does not decode is decoded by the processor (FFmpeg, dav1d for AV1). The PC tells senders what
  its card decodes, so they choose what it decodes fastest. The installer's firewall rule lets senders reach it; the portable `luch-win.exe` asks the
  firewall first. A sender that can be driven (the Mac, luchd, luch-win with *Allow TV to Control*) is driven from
  the window once its person allows it: this PC's keyboard, mouse and gamepads (XInput) go to it, sealed over a
  paired connection; the title says so, **Right Ctrl** takes the control back here and gives it again, and leaving
  the window lets every key and button go. The sound comes as Opus or raw PCM, whichever the sender sends; *Receive
  Sound Uncompressed (PCM)* asks senders that follow the receiver's order for PCM (a lost PCM frame fades out and
  back in rather than clicks). When the sound comes and no picture, the window says why in plain words (the sender's
  shared app or window hidden, its screen off, no picture made there, or lost on the way) until the picture comes.

From a console:

```
luch-win list [--scan]                 the TVs on this network
luch-win add LINK|IP[:PORT]            add a TV by its QR code's link (luch://connect?...) or its address
                                       (IPv4, or IPv6 as 2001:db8::20 or [2001:db8::20]:47800)
luch-win mirror --to IP [--guest] [--no-sound] [--input]   show the screen (--guest: no pairing, Allow each
        time; --input: the TV may control this PC)
        [--sound-format auto|opus|pcm] the sound compressed or not (auto: the TV's own order)
        [--quality auto|720p|1080p|2k|4k] [--bitrate 20M] [--codec avc|hevc|av1] [--size WxH] [--output N]
        [--window TITLE|HWND]          one window alone (its title, a part of it, or its handle)
luch-win windows                       the windows --window can show
luch-win group IP[=video|audio|both] IP[=ROLE]... [--music] [--mode watch|interactive] [--calibrate] [--here] [mirror options]
                                       several TVs in step (the first: picture and sound; the others its speakers;
                                       --here: this PC's speakers in step too)
luch-win cast --to IP FILE...          show photos, a video, a sound or a PDF
luch-win present --to IP FILE...       a PDF or photos as slides, the presenter view in the browser here
luch-win sound --to IP                 the TV as this PC's speaker
luch-win volume up|down|mute|unmute|0..100 --to IP
luch-win sleep --to IP                 turn the TV off
luch-win reports [--log [--keep-names]]   the paired TVs' problem reports, asked for and listed; --log: their
                                       own logs too, saved as text (addresses and names replaced)
luch-win report [--file F]... [--join ID] TEXT   a problem report to the developers, with these files; --join:
                                       a TV's report (its id); without a report address only the zip is saved
luch-win browser install|uninstall [--all-users]   the Luch browser extension's link to luch-win (Chrome, Edge,
                                       Firefox...); --all-users (as an administrator) for every user, as the installer
luch-win update [--check]              install the newest release (the installed copy), or only say if there is one
luch-win wake [TV [set mac|ble VALUE]] turn a TV on (name, id or last address); alone: the TVs known
luch-win diag                          what the graphics cards and monitors allow
luch-win receive [--name NAME] [--port N] [--tls-port N] [--media-port N] [--prefer-pcm]   this PC as a receiver (TCP 47800 and 47802; UDP N and N+1; --prefer-pcm: PCM sound asked for first)
luch-win web [--port N] [--bind IP] [mirror options]   a browser as the receiver: https://THIS-PC:47801/ in any
                                       browser on the LAN shows this screen (a new browser is allowed here first)
```

## Build

```
ffmpeg/build.sh                        once: FFmpeg's decoders and dav1d for the receiver, into ffmpeg/out
cargo build --release --target x86_64-pc-windows-gnu   with mingw-w64 (from Linux or macOS, or MSYS2 on Windows)
cargo test                             the shared parts also build and test on Linux and macOS
makensis -INPUTCHARSET UTF8 -DVERSION=0.5.0 -DEXE=target/x86_64-pc-windows-gnu/release/luch-win.exe installer/luch-win.nsi   the installer
```

`ffmpeg/build.sh` downloads FFmpeg, dav1d and OpenH264 (checksums pinned), cross-builds them with mingw-w64 (gcc and
g++), nasm, meson and ninja, and leaves static libraries that `build.rs` links into `luch-win.exe` (LGPL FFmpeg, BSD
dav1d and OpenH264, the last for converting to H.264 on a PC whose graphics card has no encoder: no DLLs, no FFmpeg
program). `luch-win diag` says what the graphics cards decode and encode.

The update is tested against a release served from the PC itself: `LUCH_UPDATE_URL=http://127.0.0.1:8765/latest.json`
(in the tray's or `luch-win update`'s environment) replaces GitHub's API; the JSON has GitHub's shape (`tag_name`,
`html_url`, `assets[]` with `name`, `size`, `browser_download_url`) and lists `luch-win-vX.Y.Z-setup.exe` and
`SHA256SUMS`, which may then be on plain http. A release is made by CI from a `v*` tag, `SHA256SUMS` included.

[docs/parity.md](docs/parity.md) compares it with the Mac app and luchd, feature by feature. [docs/design.md](docs/design.md) says why each part is the way it is, from reading Sunshine, ALVR and Moonlight.
The protocol is [PROTOCOL.md](https://github.com/Luch-stream/luch-android/blob/main/PROTOCOL.md) in luch-android.

## License

GPL-3.0-or-later.
