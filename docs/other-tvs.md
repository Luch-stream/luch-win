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
| Show the screen | Luch, Google Cast, Miracast, AirPlay |
| This PC's sound alone | Luch, Google Cast, AirPlay |
| A file, photos or a link | Luch, Google Cast, AirPlay, DLNA, then an AirPlay of the old way (XGIMI's: its unpaired `/play` tells nothing of what plays or when it ends, which DLNA does). The same order as luchd and the Mac |

Rows come in the same order: Luch receivers first, then TVs whose best way is Cast, then Miracast, then AirPlay,
then speakers (AirPlay devices with no screen). A way found at a Luch receiver's address is one of that row's
*Other ways…*. A DLNA renderer has no screen to mirror: its row plays files, photos and links only.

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
- AirPlay 2 with the HomeKit pairing only: transient pairing where the device takes it, else the 4-digit code it
  shows (asked in the code window) or its AirPlay password, the pairing kept in `%APPDATA%\Luch\airplay.json`. A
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

## What is still Windows-only and needs a real PC and TV

The tests play a whole session from the tray's code path (`tvs/show.rs`) against luchd's fake Chromecast, fake
Apple TV and fake Miracast sink, with a made-up H.264 stream and a tone. They do not run the Media Foundation
encoders (H.264 baseline, AAC), WASAPI at the TV's rate, Windows' notifications and code window, or real TVs.

For trying them on a real PC there is a command not listed in the usage: `luch-win other` lists the TVs without
Luch heard on the LAN (the `luch-win tvs` list, a line per TV, then each of its ways: name, address, model, id, what
it does; DLNA renderers too), and `luch-win other NAME|ADDRESS|ID
[--way cast|airplay|miracast] [--seconds N] [--sound-only] [--no-sound] [--bitrate KBPS]` shows to one of them as its
row in the tray's menu does (its best way unless `--way`), stopped after `--seconds` (0: until the TV ends it). Its
steps go to the console, and a code the TV asks for is read from it.
