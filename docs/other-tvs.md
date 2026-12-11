# TVs without Luch: Google Cast, AirPlay, DLNA, Miracast

The tray lists TVs that do not run Luch next to the Luch ones, shows this PC's screen and sound on them, and has
them play files, photos and links themselves. The
code is luchd's (luch-linux `luchd/src/tv/` and `luchd/src/airplay/`), vendored into `src/tvs/` from luch-linux
commit `a8a7e3388582da635ff8802cd2d745faf4c37ef1` and kept as close to it as Windows allows, so a fix there can be
carried here. luch-linux `docs/other-tvs.md`, `airplay.md`, `miracast.md` and `wifi-direct.md` describe the
protocols; this page says what is different on Windows and why.

## Which way is used

Each TV gets one row. Its ways are ranked as luchd ranks them (`tvs::RANKING`); the first one that does what is
asked is used, and *Other ways…* lets the person pick another:

| Asked | Order |
|---|---|
| Show the screen | Luch, Google Cast, Miracast, AirPlay, then DLNA (a live video, seconds late: the last resort, below) |
| This PC's sound alone | Luch, Google Cast, AirPlay, then DLNA (a live stream of sound, seconds late: *Speakers* below) |
| A file, photos or a link | Luch, Google Cast, AirPlay, DLNA, then an AirPlay of the old way (XGIMI's: its unpaired `/play` tells nothing of what plays or when it ends, which DLNA does). The same order as luchd and the Mac |

Rows come in the same order: Luch receivers first, then TVs whose best way is Cast, then Miracast, then AirPlay,
then speakers (AirPlay devices, Google Cast speakers and speaker groups, and DLNA renderers of sound alone: every
row with no screen), under a *Speakers* heading. A way found at a Luch receiver's address is one of that row's
*Other ways…*. A TV with DLNA alone shows the screen too, several seconds late, and says so wherever it is offered:
its item is *Screen (DLNA): several seconds late* («Экран (DLNA): задержка несколько секунд», «Екран (DLNA): затримка
кілька секунд»), its row carries the *Seconds late* badge, and `luch-win tvs` lists its `mirror` as `mirror(slow)`. A TV
that has DLNA and any other way that mirrors mirrors over that other way; DLNA stays in its *Other ways…*.

## Files, photos and links (`src/tvs/media.rs`)

The TV fetches the file itself, as luchd has it do: this PC serves it (cast.rs `FileServer`, to that TV's address
only, with DLNA's `contentFeatures.dlna.org` and `transferMode.dlna.org`, CORS for a Chromecast's page, SubRip
served as WebVTT). A link that needs the page's headers (cookies, a referrer) goes through the relay here, fetched
by WinHTTP. Every state comes back as Luch's `media_state`.

- **Google Cast**: the Default Media Receiver (`CC1AD845`): LOAD, PLAY, PAUSE, SEEK, rate, subtitles; photos one
  LOAD each, an album turned by this PC, a slideshow by a timer.
- **DLNA**: found with SSDP (`urn:schemas-upnp-org:device:MediaRenderer:1`) sent out of every LAN address; its
  description read; AVTransport (`SetAVTransportURI` with DIDL-Lite, Play, Pause, Seek, Stop, state polled) and
  RenderingControl for the volume.
- **AirPlay**: by the play queue (AirPlay "video v2") or `/play` on older devices, through the pairing made when its
  screen or sound was first played here (one that wants its code is told to be paired that way first); a photo by
  `PUT /photo`. The TV's `unhandledURL` requests are fetched for it, from the media's own places only. An album, a
  device without `/photo` and one keyed by FairPlay get the photos mirrored as stills (`tvs/airplay/still.rs`, as
  luchd's): the photo decoded by WIC, turned upright by its EXIF and fitted, encoded as one IDR by Microsoft's
  software H.264 encoder (`win/still.rs`), sent three times in a row and kept up between turns; a TV with Google
  Cast too is woken through it first, and again if it ends the picture at once (XGIMI under its screensaver).
  A device of the old way (XGIMI's projectors) plays videos and links by AirPlay 1's `/play` on its `_airplay._tcp`
  port, unpaired; it tells nothing of what it plays, so the state and position are those asked, and its end is not
  seen (the row plays until stopped).
- **A PDF** goes as pictures of its pages (Windows.Data.Pdf, 1920 px wide, made as they are about to be shown: the
  one asked and the next), an album to DLNA and Cast, stills to AirPlay.

The command line's `luch-win playing [TV] pause|play|toggle|seek S|next|prev|stop|state|volume 0..100|louder|quieter|mute|unmute`
tells a running `luch-win play` what to do from another console: the play answers on 127.0.0.1 under a token kept
in `playing\` in this user's Luch folder, one file per TV.

Where: the tray (a row's *Show File…*, then *Pause / Play*, *Stop Playing* and its volume while it plays), the
command line (`luch-win tvs`, `luch-win play TV FILE...|LINK`, `luch-win playing ...`; a TV that has Luch too is
listed with `luch` first among its ways and plays by its other ways, as its submenu in the tray has them), and the browser extension (its list has these rows
too, and their links play there).

## Google Cast (Cast Streaming)

- Found as `_googlecast._tcp`. Speakers and speaker groups (no video bit in `ca`) are left out.
- The mirroring receiver `0F5096E8` is launched over CASTV2 (TLS on 8009), as Chrome does; `85CDB22F` for the
  sound alone. The OFFER lists H.264 and the sound, Opus first, then AAC.
- H.264 comes from the usual capture and Media Foundation encoder; each frame carries its capture time, and the TV
  plays it the playout delay after that. The delay starts at 100 ms; `LUCH_CAST_DELAY_MS` sets another, as for
  luchd.
- Opus is the same encoder as the Luch sound (5 ms frames). A TV without Opus gets AAC-LC from Media Foundation's
  AAC encoder (`win/aac.rs`), each frame with an ADTS header. luchd uses FFmpeg's; this program links no FFmpeg
  encoder, and the system's is in every Windows since 7.
- Every socket is bound to this PC's address on the TV's network, as every socket to a Luch receiver is: a
  full-tunnel VPN must not carry the stream. luchd binds to the interface (SO_BINDTODEVICE), which Windows does not
  have.

## AirPlay

- Found as `_airplay._tcp` and `_raop._tcp`, the two made one device.
- AirPlay 2 with the HomeKit pairing only: transient pairing where the device takes it, else the code it
  shows (as many digits as it makes, 4 to 8 taken; hinted at 4 for an Apple TV and other makers' AirPlay TVs) (asked in the code window) or its AirPlay password, the pairing kept in `%APPDATA%\Luch\airplay.json`. A
  pairing the device has forgotten is dropped and asked for again once.
- A TV or an Apple TV gets the screen in H.264 and the sound (the session encodes it, AAC or ALAC as the device
  takes). The sound is captured at 48 kHz and resampled to 44.1 kHz here (cubic interpolation: what it folds lies
  above 20 kHz).
- A speaker (a HomePod, an AirPlay speaker, an AirPort) gets the sound alone.
- Devices that pair only the old way and announce FairPlay SAP (an Apple TV 3, a projector's AirPlay receiver such
  as XGIMI's, UxPlay-like receivers) get the screen and sound the old way, keyed by FairPlay (`tvs/airplay/fairplay.rs`,
  luchd's, ported from doubletake under LGPL-3.0-or-later): `/fp-setup`, the raw pairing where it has one, our AES key
  wrapped in `ekey`, the picture under AES-CTR and the sound (ALAC, verbatim) under AES-CBC. luch-linux
  docs/airplay.md, "FairPlay: the old way", has the protocol. One with a password, or without FairPlay in its `et`,
  is told so in words.
- A TV that ends the picture at once (an Android TV behind its screensaver) is woken through its Google Cast way, when
  it has one, and shown the picture again once.
- Over Wi-Fi the session plays further ahead, as luchd's does. Whether this PC's address is on Wi-Fi comes from
  the adapter's type (IF_TYPE_IEEE80211) instead of `/sys/class/net`.

## Miracast

### On the network: MS-MICE

A TV or a PC that announces `_display._tcp` is told over TCP 7250 to connect to our RTSP port, as luchd does. A sink
set to ask for a PIN refuses the plain invitation; the secure way follows (DTLS on the same connection), the sink
shows an 8-digit PIN, and the person types it in the code window. The stream is MPEG-TS over RTP: H.264 (Constrained
Baseline when that is what the sink took: `MF_MT_MPEG2_PROFILE` on the Media Foundation encoder) and 48 kHz LPCM.

### Over Wi-Fi Direct: Windows' own Connect

Most Miracast TVs are not on the network as sinks: they wait for a Wi-Fi Direct source. luchd makes the Wi-Fi Direct
group itself (wpa_supplicant's P2P, with the WFD information element). On Windows that cannot be done from an app:

- `Windows.Devices.WiFiDirect` makes a connection to a device, but it cannot put the WFD information element into
  the probe and the negotiation, so a TV does not see a Miracast source, and it cannot be group owner with the TV's
  wanted settings.
- `Windows.Media.Miracast` is the sink's side (this PC as a receiver), not the source's.
- `ProjectionManager` projects an app's own view onto a screen that Windows already projects to; it does not start
  Miracast to a TV.
- The source Windows has (Win+K, *Connect*, *Project to a wireless display*) is not exposed to apps, and its panel
  cannot be opened with a TV chosen.

So a Miracast TV's row has *Windows' Connect (Win+K)…*: it opens that panel
(`ms-settings-connectabledevices:devicediscovery`) and says in a notification to pick the TV there. Windows then
mirrors by itself, without Luch's encoder settings, and *Stop Showing* does not reach it.

### Over Wi-Fi Direct: found here, shown by Windows

What an app may do is find the TVs: Windows lists Wi-Fi Direct peers (`WiFiDirectDevice.GetDeviceSelector` for
association endpoints, a `DeviceWatcher` with `System.Devices.WiFiDirect.InformationElements`), each with the vendor
IEs it sent. `src/win/p2p.rs` is that watcher; `src/tvs/p2p.rs` reads the IEs with luchd's own reader
(`luch_proto::wfd`) and makes the rows:

- a **sink** (its WFD IE says so) is a Miracast row of its own, or a way of the TV's LAN row when its WFD IE gives its
  LAN address (subelement 8);
- one that also says where it is as an **MS-MICE** sink (Windows' Wireless Display, a Surface Hub: host name and
  addresses in the WSC vendor extension, MS-MICE 2.2.8) is mirrored over MICE at that address with luch-win's own
  encoder, as if found over mDNS (and not twice when mDNS found it too);
- a peer that answered **without a WFD IE** but may be a screen (its WSC category a display or a multimedia device;
  without a category, anything that does not name itself a printer) is listed too, marked "maybe a screen": the
  Wi-Fi Display spec lets a sink leave its IE out of the answer to a probe without one, and Windows' probes may carry
  none (whether they do is not documented);
- sources (phones, PCs casting), printers and phones by their category are not listed.

*Show Screen* on a Wi-Fi Direct-only row opens Windows' Connect as above, with the TV's name in the notification.

**When it searches** (luchd's rule, `luch_proto::scout`, the same numbers): only while the tray's menu is open, and
after *Search Again* (one burst, though the menu has closed); a 12 s burst when the menu opens, then 8 s every 42 s,
every 75 s after 2 minutes, none after 5 minutes without anything done; the watcher stopped when the menu closes,
and never started while something is shown from this PC. A search takes the Wi-Fi off its network's channel for
moments (luchd's docs/wifi-direct.md has the costs); Windows decides how its radio searches (no "social channels
only" as in wpa_supplicant), so the bursts are the only control. A tray menu is drawn when it opens and not after:
TVs heard while it is open are in the next one; a sighting is kept 5 minutes. *Look for Miracast TVs While This Menu
Is Open* switches it off (`miracast_search` in the settings file). A PC without Wi-Fi Direct (no such adapter, or
the class missing) says why once, under that item, and is not asked again until Luch restarts.

Not checked on hardware yet: whether an unpackaged program gets the watcher's results (the capability `proximity`
is needed only by packaged apps, by the documentation), what Windows' probes carry, and which TVs show up. That needs
a Windows PC with Wi-Fi and a Miracast TV with Screen Mirroring open.

## The screen over DLNA (the last resort)

DLNA has no mirroring. A TV that has nothing else is given this PC's screen as an endless live "video": the screen is
encoded as for every other way, muxed into MPEG-TS, served from this PC over HTTP, and the TV is told to play that
link. Its player buffers what it fetches before it shows it, so the picture comes seconds late whatever is sent:
2.5-2.9 s on an XGIMI MoGo 4 (measured 2026-12-07 against a clock with milliseconds on the PC's screen, its renderer an
ExoPlayer 2.16 that starts after 2.5 s of buffer), and 2-5 s is what other TVs' players are known to wait. Fit for
slides and pictures, not for a mouse, games or video (a video goes better as a file: *Show File…*).

What is done for the least delay (`src/tvs/live_ts.rs`, `src/tvs/show.rs` `dlna`):

- **The picture**: H.264 from the usual capture and Media Foundation encoder (low-latency mode: CBR, no B-frames, a
  keyframe only when asked), at 30 frames a second, 8000 kbit/s unless `--bitrate` says otherwise, at most 1920x1080
  with the screen's shape. A keyframe is asked every second (`GOP`) and at once when the TV connects, so a TV that
  probes the link and then connects again starts on a picture.
- **The sound**: AAC-LC in ADTS frames from Media Foundation's encoder (`win/aac.rs`), when the sound is on.
- **The stream**: MPEG-TS by the Miracast muxer (`wfd/ts.rs`: PMT 0x0100, PCR 0x1000, video 0x1011 as stream type
  0x1B, audio 0x1100 as 0x0F, PSI at version 1, an access unit delimiter in front of each picture). The PCR runs on the
  capture's clock (it never goes back) and every PTS is 200 ms ahead of it; the stream's clock starts at 1 s. PAT and
  PMT come at least every 100 ms and right before every keyframe.
- **Each connection** starts at the next keyframe, its first bytes PAT, PMT, a PCR and the keyframe with its SPS and
  PPS; nothing before it is sent to it. A connection more than about 2 s behind (128 muxed pieces waiting) waits for
  the next keyframe, which is asked for. Each access unit and AAC frame is written the moment it is muxed, as whole
  188-byte packets, with Nagle off.
- **The link**: `http://<this PC's address on the TV's network>:<free port>/<random token>/screen.ts`, answered only
  to the TV's address. The answer is `200 OK`, `Content-Type: video/mp2t`, no `Content-Length` (it ends with the
  connection), `Accept-Ranges: none`, no caching, `transferMode.dlna.org: Streaming`, and when asked
  `contentFeatures.dlna.org: DLNA.ORG_OP=00;DLNA.ORG_CI=0;DLNA.ORG_FLAGS=01700000000000000000000000000000` (no
  seeking by time or bytes; streaming, background transfer, connection stall, DLNA 1.5; no `DLNA.ORG_PN`, which a strict
  TV checks against its own list). A `Range` asked is answered with the stream from now, as 200. HEAD gets the head.
- **The TV**: `Stop` (its answer ignored), `SetAVTransportURI` with a DIDL-Lite `object.item.videoItem` whose `res`
  has `protocolInfo="http-get:*:video/mp2t:<the features above>"` and no size or duration, then `Play`. The picture
  and the sound run before the TV is told, so its first fetch finds a stream.
- **Followed**: `GetTransportInfo` and `GetPositionInfo` every 2 s. STOPPED after PLAYING: stopped on the TV.
  Another link: something else plays there. ERROR, no fetch within 30 s, or no PLAYING within 30 s: told in words.
  Stopped here: `Stop` to the TV.
- **A refusal** (the TV will not take an endless MPEG-TS: UPnP 714 and the like) is said in words, "<TV> will not play
  this PC's screen as a live video (SetAVTransportURI: UPnP error 714 ...)", as a person's answer: no error report.

What luchd and the Mac must do the same way, for the parity scenario `dlna_mirror` (luch-parity):

1. The rank: DLNA last in the mirror order (after AirPlay and the TV's browser), used only when the TV has no other
   way that mirrors, or when picked by hand; `"mirror"` in its `can`; no sound alone over it.
2. The words: `ways.json`'s DLNA line and the `slow` badge (copied here from this repository: luch-linux
   `assets/transports/ways.json` should take them), and the item "Screen (DLNA): several seconds late" / «Экран
   (DLNA): задержка несколько секунд» / «Екран (DLNA): затримка кілька секунд».
3. The stream as above: the same PIDs and stream types, tables before every keyframe, every connection from a keyframe,
   a keyframe every second and on connect, H.264 without B-frames at CBR, AAC in ADTS, 30 fps. luchd has the muxer
   (`wfd/ts.rs`) and the encoders' `MediaSink`; its `cast::Server` needs a live item like `live_ts::Server` (or one
   of its own on another port). The Mac: VideoToolbox H.264 with `kVTCompressionPropertyKey_AllowFrameReordering`
   false and `MaxKeyFrameIntervalDuration` 1 s (plus a keyframe forced on connect), AudioToolbox AAC, the TS muxer
   ported from `wfd/ts.rs`.
4. The HTTP answer and the DIDL-Lite byte for byte as above (the tests here check them: `live_ts::tests`,
   `dlna::tests::the_screen_is_a_live_mpeg_ts_item`, `show::tests::a_dlna_tv_*` against the fake renderer).
5. The end and the errors as above, in words.

## Speakers: this PC's sound to Google Cast speakers, groups and DLNA renderers (`src/tvs/live_sound.rs`)

luchd's `tv/live.rs` (luch-linux commit `245a6acd`), with the same choices:

- **Which rows.** A `_googlecast._tcp` entry without the video bit in `ca` is a speaker (`Control::CastSpeaker`);
  one whose model is `Google Cast Group` is a speaker group, announced at its leader's address on a port of its own,
  and is always a row of its own (never a way of the speaker or TV at that address). A DLNA renderer whose
  `GetProtocolInfo` Sink lists sound and no video or pictures is a speaker too (it plays music files and this PC's
  sound). A renderer that stops answering `GetProtocolInfo` keeps the Sink it gave before.
- **How.** A Cast speaker plays through Cast Streaming's audio app first (about 0.3 s behind). Only when that app is
  missing (`NOT_FOUND`) or takes none of the streams does it fall back, as a group always does, to the Default Media
  Receiver given a `LIVE` LOAD (metadataType 3) of a live HTTP stream from this PC: AAC in ADTS (Media Foundation's
  encoder), or WAV where there is none. A speaker that fell back is said to be about 3 s behind from then on. A DLNA
  renderer gets the same kind of stream through `SetAVTransportURI` and `Play`, as a `musicTrack` whose
  protocolInfo names the format: LPCM (`audio/L16;rate=48000;channels=2`, `DLNA.ORG_PN=LPCM`) first, then WAV
  (`audio/wav`, `x-wav`, `wave`), then AAC ADTS. A renderer that lists only MP3 is told this PC sends none of its
  formats; one that says nothing, `*` or `audio/*` gets LPCM.
- **The stream.** `http://<this PC on the speaker's network>:<port>/<token>/sound.{pcm,wav,aac}`, answered only to
  the speaker's address: no length, `Accept-Ranges: none`, `transferMode.dlna.org: Streaming`, its
  `contentFeatures.dlna.org` when asked, CORS for a Cast receiver's page, 416 for a range that does not start at 0.
  Each fetch gets the sound from when it connected; one that falls about 2.5 s behind skips what it missed, and one
  that stops reading (a paused speaker) is waited for and plays from now when it reads again, until one piece
  has waited 60 s, when it is let go. The socket does not block once the stream starts: a send that would block
  sent nothing and one that sent part says how much (unlike a send that timed out on Windows), so pieces go whole and
  in step; between tries the writer looks whether the stream ended or a stop was asked, and returns by itself. A
  WAV header says 0xFFFFFFFF for both sizes: unknown, endless. When the session ends, the stream ends and every fetch of it is closed.
- **The end.** Stopped while the speaker is still being told, it gets 3 s to answer and is then stopped through its
  session; one that does not answer (a receiver may never load a stream with no more bytes) is let go of and
  stopped on a connection of its own (Cast's Default Media Receiver closed, DLNA's Stop). A LOAD that fails, or is
  answered as already over, closes the receiver too, unless another sender's LOAD took it. A speaker that fails while it plays (Cast IDLE/ERROR, DLNA ERROR, never started) ends the
  session as an error in its own words and is stopped; one that goes away is an error; one stopped on the speaker
  is a stop. A DLNA speaker is never sent the screen's video: asked for the screen, it plays the sound.
- **The tray.** Speaker rows come last under *Speakers*. A way that plays seconds behind says so in its item: *Play
  This PC's Sound (about 3 s behind)*. While the sound plays, the row has *Louder*, *Quieter* and *Mute*, which go to
  the speaker's own volume (Cast's receiver volume, DLNA's RenderingControl).
- **Several speakers at once.** A Cast speaker group is one row and plays in step on its own. Several DLNA renderers
  are not grouped: each would fetch the same stream with its own buffer, so they would not play in step, and the
  menu plays to one row at a time.

## What is still Windows-only and needs a real PC and TV

The tests play a whole session from the tray's code path (`tvs/show.rs`) against luchd's fake Chromecast, fake
Apple TV and fake Miracast sink, with a made-up H.264 stream and a tone. They do not run the Media Foundation
encoders (H.264 baseline, AAC), WASAPI at the TV's rate, Windows' notifications and code window, or real TVs.

For trying them on a real PC there is a command not listed in the usage: `luch-win other` lists the TVs without
Luch heard on the LAN (the `luch-win tvs` list, a line per TV, then each of its ways: name, address, model, id, what
it does; DLNA renderers too), and `luch-win other NAME|ADDRESS|ID
[--way cast|airplay|miracast|dlna] [--seconds N] [--sound-only] [--no-sound] [--bitrate KBPS]` shows to one of them as its
row in the tray's menu does (its best way unless `--way`), stopped after `--seconds` (0: until the TV ends it). Its
steps go to the console, and a code the TV asks for is read from it.
