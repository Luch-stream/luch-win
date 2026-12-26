# Luch on Windows

## Using it

Start `luch-win.exe` (a double click): Luch goes into the notification area. Its menu lists the TVs on this network,
found with mDNS over every network interface (IPv4 and IPv6: A and AAAA records, the address taken by PROTOCOL.md 2's
rule, src/addr.rs), or by asking every address of the LAN when mDNS finds nobody (IPv4). A click
on a TV shows this PC's screen there, with the pointer; the same click, or Stop Showing, ends it. The menu also turns
on the TV's heat badge, starting with Windows, and "Show on TV" in Explorer's menu for the TVs found. The first start
asks the firewall to let Luch hear the TVs' answers (Private networks is enough). The first time a TV is picked it
shows a code, typed into the small window that comes up: the PC and the TV are then paired, and the TV lets this PC in
by itself, over TLS, with the picture sealed (Forget Pairing in the menu undoes it). `--guest` on the command line
skips pairing: the TV asks its person to Allow the PC each time.

From a console: `luch-win list [--scan]` lists the TVs, `luch-win mirror --to IP` shows the screen,
`luch-win cast --to IP FILE...` shows files, `luch-win diag` says what the graphics cards and monitors allow.

Not yet: the PC's sound on the TV (captured, not yet encoded), extending the desktop, turning the TV on.

This document plans a Windows sender that is as fast as `luchd`'s KMS mode. On Linux that mode reads the scanout
buffer, converts it to NV12 on the GPU and encodes with VA-API, in about 5–6 ms from flip to packet. The document
also plans a Windows receiver.

It is based on reading the source of the projects that already do this well. Citations are `path:line` at these
commits:

- Sunshine `224c6bed` (LizardByte/Sunshine)
- ALVR `66ffca36` (alvr-org/ALVR)
- moonlight-qt `8886485`

Sunshine's Windows files are under `src/platform/windows/`, written `win/` below.

## 1. The shape: same as luch-kms

luch-kms uses one thread for the whole path: the newest picture is converted on the GPU, encoded with one frame in
flight, and every access unit is sent as soon as it exists. Windows has a counterpart for each stage:

| Stage | Linux (luch-kms) | Windows (luch-win) |
|---|---|---|
| Capture | KMS scanout FB (`drmModeGetFB2`), needs `CAP_SYS_ADMIN` | DXGI Desktop Duplication (`IDXGIOutput5::DuplicateOutput1`), any user. Windows.Graphics.Capture as the second choice. |
| Timestamp | flip time, `CLOCK_MONOTONIC` | `DXGI_OUTDUPL_FRAME_INFO::LastPresentTime`, QPC ticks |
| Colour conversion | two GLES passes into a VA surface | `ID3D11VideoContext::VideoProcessorBlt`, BGRA to NV12 (Sunshine does this with two pixel shaders, `win/display_vram.cpp:513-556`) |
| Encoder | `h264_vaapi` / `hevc_vaapi`, `async_depth=1` | Media Foundation hardware MFT first; then NVENC SDK, AMF and oneVPL directly |
| Cursor | the hardware cursor plane, blended in the shader | DDA: the pointer shape, blended by us. WGC: drawn by the system. |
| Privilege | file capability on one small binary | none for the user's desktop; SYSTEM for the UAC and lock screens (section 7) |

Sunshine and ALVR differ from this in one way: they use separate capture and encode threads with two D3D11 devices
and a keyed mutex (`win/display_vram.cpp:1968-2006`, `:985-1027`). luch-win uses one device on one thread instead,
which needs no keyed mutex and adds no hand-off. If an encoder blocks the capture for too long, the pipeline can
still be split later.

## 2. Desktop Duplication or Windows.Graphics.Capture

**How Sunshine chooses.** With no `capture` setting it tries DDA first and WGC second (`win/display_base.cpp:1030`,
`:1046`, default empty at `src/config.cpp:777`). It takes the VRAM variant of each when a hardware encoder is used
(`:1031-1059`).

| | DDA (`IDXGIOutputDuplication`) | WGC (`Direct3D11CaptureFramePool`) |
|---|---|---|
| **Latency** | Hands over DWM's own surface for the frame. `AcquireNextFrame(timeout)` wakes when DWM presents. Sunshine uses a 0 ms timeout inside a pacing group (`win/display_base.cpp:156`, `:295`, `:308`). | A frame pool of 2 (`win/display_wgc.cpp:142`). `FrameArrived` runs on the pool's thread, and Sunshine keeps only the newest frame (`:181-198`). Without `MinUpdateInterval` it is capped at 60 fps ("Screen capture may be capped to 60fps", `:159-165`). |
| **Timestamp** | `LastPresentTime` (QPC). It is 0 when only the mouse moved (`win/display_vram.cpp:1378-1390`). | `SystemRelativeTime()` (QPC, `win/display_wgc.cpp:232`) |
| **Cursor** | Not in the picture. Sunshine reads `GetFramePointerShape`, builds alpha and XOR textures and blends them (`win/display_vram.cpp:280-426`, `:1663-1693`). On a pointer-only update it re-blends onto the last frame (`:1495-1519`). On HDR the cursor's white is set to 300 nits because "there is no API that provides that information" (`:1815-1833`). | `IsCursorCaptureEnabled(x)` (`win/display_wgc.cpp:244-248`): the system draws it. |
| **HDR** | `DuplicateOutput1` with `R16G16B16A16_FLOAT` first, the scRGB "ideal format for Wide Color Gamut" (`win/display_vram.cpp:2025-2046`). `R10G10B10A2` "seems to actually just clamp" and is avoided. | The format is fixed at creation: FP16 if the client wants HDR, else BGRA8 (`win/display_wgc.cpp:135-139`). |
| **Protected content** | Masked black. Sunshine only logs `ProtectedContentMaskedOut`, which "seems to semi-randomly be TRUE or FALSE" (`win/display_base.cpp:160-166`). | Black as well (from Microsoft's docs; Sunshine has no WGC code for it). |
| **Multi-GPU** | The device must be made on the adapter that owns the output. Sunshine also hooks `NtGdiDdDDIGetCachedHybridQueryValue` so DXGI does not "reparent" outputs to the render GPU, "which breaks DDA" (`win/display_base.cpp:449-485`). It only picks outputs where a test duplication works (`:527`). | Works across adapters; the system copies. |
| **Secure desktop** | Works when the thread is on the input desktop (`OpenInputDesktop` + `SetThreadDesktop` before every `DuplicateOutput`, `win/misc.cpp:247-263`, `win/display_base.cpp:86`, `:423`) and the process is SYSTEM (section 7). `ACCESS_LOST`/`ACCESS_DENIED` mean reopen (`:170-175`). | No. |
| **Border, prompts** | None | `IsBorderRequired(false)` where the property exists (`win/display_wgc.cpp:150-151`) |
| **One window** | No, monitors only | Yes (`CreateForWindow`) |

**luch-win's choice.** DDA is the default. It has the shortest path, it carries the flip time, and it works on the
secure desktop. Two settings follow Sunshine:

- `DuplicateOutput1` gets no silent fallback to `DuplicateOutput`. Sunshine's reason: "we can hit this codepath when
  we're racing with mode changes and we don't want to accidentally fall back to suboptimal capture"
  (`win/display_base.cpp:95-97`).
- `factory->IsCurrent()` is checked for mode and HDR changes (`:266-271`).

WGC shows one window (`--window`, the tray's One Window; `src/win/wgc.rs`). The session's frame is the window's size
when it began (fitted into the quality chosen, its aspect kept); a window resized later is scaled into that frame by
the video processor, black around it, so the encoder never restarts. A minimized window starts at its restored size
and sends nothing until it comes back. The session ends when the window closes (`IsWindow`: the item's `Closed` does
not come for a window whose process was killed). Outputs where DDA fails are not taken over by WGC yet.

## 3. Keeping the frame on the GPU

The path, after Sunshine:

1. DDA's texture is copied into our own texture with `CopyResource`. Sunshine uses `display_vram.cpp:1643` for DDA
   and `:1897` for WGC. The frame must be released before the next acquire, and a still screen is encoded again from
   our copy.
2. The NV12 conversion goes into the encoder's input texture: `D3D11_BIND_RENDER_TARGET`, R8 + R8G8 render target
   views (`win/display_vram.cpp:759-767`).
3. The encoder gets that texture:
   - NVENC registers it once with `nvEncRegisterResource` and maps it per frame (`src/nvenc/nvenc_d3d11_native.cpp:37-67`,
     `src/nvenc/nvenc_base.cpp:728-739`).
   - FFmpeg's D3D11 frames context uses `initial_pool_size = 1` (`win/display_vram.cpp:1152-1164`).
   - QSV needs `SetMultithreadProtected(TRUE)` (`:1172-1184`).
4. Each vendor uses only its own encoder (`win/display_vram.cpp:2059-2131`): AMD only `_amf`, Intel only `_qsv`,
   NVIDIA only `_nvenc`, Qualcomm only `_mf`.

ALVR gets its frames from the SteamVR compositor as shared textures, opened with `OpenSharedResource`
(`alvr/server_openvr/cpp/platform/win32/shared/d3drender.cpp:233-238`). It holds them with
`IDXGIKeyedMutex::AcquireSync(0, 10)` and drops the frame on a timeout (`OvrDirectModeComponent.cpp:238-256`). Before
copying, it waits for the encoder, because "encoder thread ... uses our shared d3d context (which is not thread
safe)" (`:334-358`).

### 3a. A game's picture from the game itself

A game that keeps the GPU full makes everybody else wait: a copy and an NV12 conversion of ours stand in the queue
behind its frame. NVIDIA's realtime class goes round that, AMD's GPU has nothing that does. What the game's own
process submits on the game's own queue follows its frame at once, on every GPU and without an administrator. So:

- `src/win/game/mod.rs` looks (every 200 ms) whether a game is all that is shown and puts `luch-game-<hash>.dll`
  (`hook.cpp`, carried in `luch-win.exe`) into it with a remote `LoadLibraryW`. `src/game.rs` says what a game is and
  which ones are never touched: by name, by what an anti-cheat leaves beside them, by the modules loaded.
- The DLL replaces the entries of `IDXGISwapChain::Present`, `Present1` and `ID3D12CommandQueue::ExecuteCommandLists` in
  the tables of methods. At Present it copies the back buffer and draws it as NV12 (P010 for HDR) at the stream's
  size, the pointer included (`shader.hlsl`), into one of six textures shared with Luch. A shared fence goes to 2n-1
  when the game's frame is drawn and to 2n when ours is. It never waits: no free texture, no picture.
- Nothing has a name: the section, the textures and the fence are handles duplicated into the game's process. The DLL
  puts the tables back when the show stops or Luch's process ends. It stays loaded, for another program (an overlay)
  may call through it.
- The encoder takes those textures as they are (`Capture::fit`, `Encoder::want`). The picture's time is when the
  game's GPU had drawn it, not its Present: a game that loads the GPU presents two or three frames ahead of it.
- Vulkan has no table to change. The loader takes the same DLL in as a layer at the game's start, and only into games
  listed in its settings by their whole path (`vulkan.rs`, `vk_loader_settings.json`); an ordinary implicit layer would
  be in every Vulkan program, games with anti-cheats too. The layer copies the picture (`vulkan.h`), Luch draws it
  (`pq.rs`). Settings of another program (the Vulkan Configurator) are left alone, and the screen is captured.
- HDR: a 10-bit swap chain on an HDR monitor is PQ, a 16-bit one linear scRGB; both go out as BT.2020 PQ. On an SDR
  stream what is brighter than SDR's white rolls off.
- An encoder of the PC's other GPU gets its pictures through memory (`bridge.rs`, 0.5-0.9 ms at 1080p). It stands behind
  the own GPU's encoders on the ladder and before the software one.

`LUCH_GAME=off` leaves every game alone; `LUCH_GAME=game.exe` counts that program as a game, for a test.

## 4. Encoders

The common rules (also in `luch-win/src/settings.rs`):

- no B-frames
- one reference frame
- an infinite GOP, with an IDR only when asked
- parameter sets in every IDR
- CBR with a VBV of one frame
- one frame in flight

### NVENC: Sunshine uses the SDK directly

All of these are in `src/nvenc/nvenc_base.cpp` unless noted.

- Preset P1 (`nvenc_config.h:32`, `:641`). Tuning `NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY`, `enablePTD = 1` (`:642-643`).
- `gopLength = NVENC_INFINITE_GOPLENGTH`, `frameIntervalP = 1`, `NV_ENC_PARAMS_RC_CBR`, `zeroReorderDelay = 1`,
  `enableLookahead = 0`, `lowDelayKeyFrameScale = 1` (`:258-263`).
- **VBV = one frame**: `vbvBufferSize = bitrate*1000/framerate` (`:276-280`).
- Multipass defaults to quarter resolution (`nvenc_config.h:35`, `:266-272`). It costs a little encode time; measure
  before keeping it.
- `idrPeriod = INFINITE`, `repeatSPSPPS = 1`, `sliceMode = 3` with the client's slice count (`:361-364`, `:392-395`).
- The DPB is 5, but `numRefL0 = 1`: "Limit each frame to one reference while keeping a larger DPB for RFI fallback"
  (`:291-298`). Reference frame invalidation uses `nvEncInvalidateRefFrames` (`:799-833`).
- Intra refresh is off unless the client asks (`:329-347`).
- Async is set but waited on at once (`wait_for_async_event(100)` before `nvEncLockBitstream`, `:752-769`), so in
  effect there is one frame in flight. The bitstream buffer is in system memory (`:501`).
- GPU scheduling priority is REALTIME, except HIGH on NVIDIA with HAGS: "NVIDIA driver has unfixed bug(s) where
  'realtime' can cause unrecoverable encoding freeze or outright driver crash" (`win/display_base.cpp:689-700`).

ALVR (`alvr/server_openvr/cpp/platform/win32/VideoEncoderNVENC.cpp`) differs in a few places:

- Tuning is LowLatency, not UltraLowLatency (`alvr/session/src/settings.rs:1820-1823`).
- VBV is one frame plus 10% (`:390-393`).
- `maxNumRefFrames = 0`: 16 "has caused bad visual quality" (`:231-233`).
- CAVLC by default (`:256-263`).
- The IDR is `NV_ENC_PIC_FLAG_FORCEIDR` (`:125-128`).

### AMF: Sunshine uses FFmpeg `*_amf`

All of these are in `src/video.cpp`.

- `usage=ultralowlatency`, `rc=vbr_latency`, `quality=balanced` (defaults at `src/config.cpp:742-751`).
- `latency=1`, `async_depth=1`, `filler_data=false`, `forced_idr=1`, `frame_skipping=0`, `preencode=0`, and for HEVC
  `header_insertion_mode=idr` (`:1112-1223`).
- The H.264 fallback is `usage=2` (LOW_LATENCY), a workaround for AMF issue 410 (`:1215`).
- AMF version gates (`win/display_vram.cpp:2078-2098`):
  - AV1 ultra-low latency needs 1.4.30.
  - P010 needs 1.4.23; older runtimes "can crash when fed P010 surfaces".

ALVR uses the AMF SDK directly (`VideoEncoderAMF.cpp`):

- `ULTRA_LOW_LATENCY` usage (`:154`), `B_PIC_PATTERN 0` (`:199`), CBR with `FILLER_DATA_ENABLE` ("Required for CBR to
  work correctly", `:168-183`).
- VBV is one frame plus 10% (`:305`).
- Pre-analysis is marked "higher latency" (`:233-238`).
- The IDR is `FORCE_PICTURE_TYPE_IDR` with SPS/PPS inserted (`:814-849`).

### Intel QSV: Sunshine uses FFmpeg `*_qsv`

All of these are in `src/video.cpp`.

- `async_depth=1`, `low_delay_brc=1`, `low_power=1`, `forced_idr=1`, no `look_ahead` (`:977-1107`).
- For H.264 also `vcm=1` and `max_dec_frame_buffering=1`.
- It falls back to `low_power=0`, because "Some old/low-end Intel GPUs don't support low power encoding" (`:1080`).
- QSV gets `bit_rate - 1` (CBR_WITH_VBR) and no rate-control buffer limit (`:2503-2527`).

ALVR uses oneVPL (`VideoEncoderVPL.cpp`): `LowPower=ON`, `AsyncDepth=1`, video memory (`:181-183`). It forces H.264
to HEVC, because a forced IDR on H.264 "Results in error -15 (MFX_ERR_INVALID_VIDEO_PARAM)" (`:243-255`).

### Media Foundation

Sunshine uses `h264_mf` only for Qualcomm (`hw_encoding=1`, `rate_control=cbr`, `scenario=display_remoting`,
`src/video.cpp:1228-1288`). Through FFmpeg, MF cannot make an IDR on demand, so Sunshine gives it a fixed GOP of 120
(`:2341-2345`).

luch-win drives the MFT directly instead (`luch-win/src/win/mf.rs`):

- `CODECAPI_AVLowLatencyMode`
- CBR
- B-frames 0
- GOP 0
- `CODECAPI_AVEncVideoForceKeyFrame` for an IDR on request

This works on all four vendors without an SDK, which is why it comes first. The vendor SDKs come next, because MFTs
lack some of the knobs (VBV, slices, intra refresh). AV1 goes the same way: NVIDIA's driver registers an "NVIDIA AV1
Encoder MFT" (RTX 40 and later; section 13), with the same knobs and the IDR on request.

**Common FFmpeg settings** (Sunshine `src/video.cpp`):

- `max_b_frames = 0`, because "B-frames delay decoder output" (`:2334-2335`)
- `gop_size = keyint_min = INT_MAX` (`:2346-2351`)
- `CLOSED_GOP | LOW_DELAY`, `FLAG2_FAST` (`:2365-2367`)
- `rc_min_rate = rc_max_rate = bit_rate` (`:2503-2511`)
- `rc_buffer_size = bitrate/framerate` (`:2517-2527`)

`LowLatency::ffmpeg()` in `settings.rs` holds the per-vendor options for an FFmpeg path like luch-kms's.

## 5. Timing and pacing

- **Pacing groups.** The first frame waits up to 200 ms. Each later frame is due at `start + n/fps` (rational
  maths), with a sleep and then a 0 ms acquire. A missed slot starts a new group (`win/display_base.cpp:276-339`).
  The rate may only go down to match fractional refresh rates: "otherwise client may start accumulating frames"
  (`:231-245`). `luch-win/src/pace.rs` uses the same grid.
- **Timers.** Sunshine uses `CreateWaitableTimerEx(CREATE_WAITABLE_TIMER_HIGH_RESOLUTION)` on Windows 10 1809 and
  later (`win/misc.cpp:1827-1833`). It also calls `NtSetTimerResolution(max)` (0.5 ms), with `timeBeginPeriod(1)` as
  the fallback (`:1218-1225`).
- **Priorities.**
  - Process: `HIGH_PRIORITY_CLASS` (`win/misc.cpp:1228`) and `DwmEnableMMCSS(true)` (`:1216`).
  - Threads: capture `THREAD_PRIORITY_HIGHEST` (`src/video.cpp:1919`), encoder `ABOVE_NORMAL` (`:3159`).
  - GPU: `SetGPUThreadPriority(7)` (`win/display_base.cpp:718`), `SetMaximumFrameLatency(1)` (`:733`).
  - GPU class: `D3DKMTSetProcessSchedulingPriorityClass`, realtime (`win/display_base.cpp:697-711`). luch-win asks for
    it on NVIDIA only (`src/gpu_class.rs`). Copy and conversion beside The Witcher 3, RTX 4070 Ti at 98 %: 4.0 ms
    (p95 14) in the normal and high classes, 0.34 ms (p95 0.5) in the realtime one, no administrator needed. On AMD
    (Ryzen 9700X's own GPU) every class waits for the game's frame. NVIDIA's encoder is known to freeze in it at
    times: after a stall, a call that does not come back (`src/hang.rs`) or a GPU that went away the class goes back to
    normal until Luch is started again, and the automatic report says the class, hardware scheduling, the driver's
    version and the GPU's memory. `LUCH_GPU_CLASS=normal` or `realtime` sets it for a measurement;
    `LUCH_ENCODER=stall-after:NVIDIA:100` makes the stall.
  - MMCSS is used for audio only ("Pro Audio", `win/audio.cpp:701`). luch-win also puts the video thread in
    "Capture"; this needs measuring.
- **Still screen.** The last frame is encoded again at `minimum_fps_target`, which defaults to half the frame rate.
  The reason is "to avoid image quality issues with static content" (`src/video.cpp:2741-2743`, `:2781-2790`). For
  Luch, this also lets the receiver notice a lost frame.
- **AcquireNextFrame holds the device lock.** A 200 ms DDA timeout adds a 10 ms sleep, because the D3D11 device's
  "unfair lock ... held the entire time that AcquireNextFrame() is running" starves the encoder
  (`win/display_base.cpp:320-337`). luch-win uses one thread, so its wait is the timeout itself: half the frame
  interval of the repeat.
- **Display sleep.** `SetThreadExecutionState(ES_CONTINUOUS|ES_DISPLAY_REQUIRED)` is held during capture
  (`win/display_base.cpp:254-258`).
- **Latency measurement.**
  - The capture time is `max(LastPresentTime, LastMouseUpdateTime)` (`win/display_vram.cpp:1387-1390`).
  - `frame_processing_latency` is send time minus that, sent in the packet header (`src/stream.cpp:1672-1680`).
  - Luch's `host latency` field (PROTOCOL.md section 4) is the same thing, so the numbers compare directly with
    luch-kms.
- **DSCP.** Windows ignores `IP_TOS` from applications. Sunshine uses qWAVE `QOSAddSocketToFlow`, with
  `QOSTrafficTypeAudioVideo` for video and `QOSTrafficTypeVoice` for audio. qWAVE is loaded dynamically because it is
  "not installed by default on Windows Server" (`win/misc.cpp:1683-1777`).

## 6. Audio: WASAPI loopback

- Shared mode, `LOOPBACK | EVENTCALLBACK | AUTOCONVERTPCM | SRC_DEFAULT_QUALITY`, buffer 0 (the engine default),
  float32 at the session's channel count (`win/audio.cpp:373-403`). There is no exclusive mode.
- The wait uses `default_latency / 1000` from `GetDevicePeriod` as a timeout (`:668-670`, `:778`). That is in 100 µs
  units, not ms, so a 10 ms period gives a 100 ms timeout. This is harmless but worth knowing when you read their
  numbers.
- Opus is multistream, `OPUS_APPLICATION_RESTRICTED_LOWDELAY`, CBR (`src/audio.cpp:121-132`), with 5 ms frames by
  default (`src/rtsp.cpp:1092`). This matches Luch's `frame_ms: 5`.
- **Local speakers.** There is no `SetMute`. Sunshine switches the default endpoint to a virtual sink ("Steam
  Streaming Speakers") with the undocumented `IPolicyConfig::SetDefaultEndpoint` (`win/audio.cpp:1131`,
  `:1173-1179`). It installs that driver if it is missing, which needs admin (`:1343-1391`). It switches back on stop
  (`src/audio.cpp:337-349`). luch-win needs no driver to keep the local speakers in step with a group instead of
  silent: section 6a.
- **Device changes.** Only `OnDefaultDeviceChanged` for `eRender` is acted on, and it causes a reinit
  (`win/audio.cpp:496-501`, `:726-736`).

`luch-win/src/win/audio.rs` captures this way; libopus is built in from audiopus_sys's bundled source (`opus.rs`).
Each 5 ms frame carries the QPC time of its first sample, anchored again on every buffer (`frames.rs`), so the pts
stay on the picture's clock whatever the card's crystal does. A buffer after lost samples (`DATA_DISCONTINUITY`, or
the device position skipping) or after a gap is mended with silence between 3 ms fades and the times go on; a buffer
that starts before the last ended (the silence filler run into real sound) is not sent twice. The filler stays 15 ms
behind the clock. OpusHead's pre-skip is the encoder's own lookahead (120 at restricted low delay).

## 6a. This PC's speakers in step with a group

When several TVs play in step (PROTOCOL.md 4k), the PC's own speakers play everything at once and the TVs D later:
the PC is the one running ahead. Delaying the PC's sound means taking it from the apps before the speakers play it,
and the rule is that nothing is installed: no virtual audio device.

**What Windows allows (measured on Windows 10 22H2, `examples/loopmute.rs`).** A child process played a 1 kHz tone;
four captures listened at once: the default output's loopback, process loopback of the tone's process (Windows 10
2004+, `ActivateAudioInterfaceAsync` with `AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK`, include tree), process
loopback of everything but the listener (exclude tree), and the microphone. The tone's level in each:

| | endpoint loopback | process loopback (include) | heard on the speakers |
|---|---|---|---|
| as it plays | −13 dBFS | −13 dBFS | yes |
| its session muted (`ISimpleAudioVolume::SetMute`) | silent (packets flagged silent) | silent | no |
| its session volume 0 (`SetMasterVolume(0)`) | silent | silent | no |
| the endpoint muted (`IAudioEndpointVolume::SetMute`) | −13 dBFS | −13 dBFS | no, nor anything Luch plays |
| the endpoint volume 0 | −13 dBFS | −13 dBFS | no, nor anything Luch plays |

The captures are taken after the session's volume and mute and before the endpoint's (that output had hardware
volume; on one with software volume the endpoint loopback is after it too). So no single switch gives "silent on
the speakers, still in the capture": the endpoint's own mute silences Luch's playback with the apps. (The exclude
capture heard nothing at all: excluding the listener's tree excluded its child, the tone.)

But the session volume is a multiplication in float, before both loopbacks, and exact to the end:

| session volume | 1 | 10⁻² | 10⁻³ | 10⁻⁴ | 10⁻⁵ | 10⁻⁶ | 10⁻⁷ |
|---|---|---|---|---|---|---|---|
| tone in either loopback, dBFS | −13.0 | −53.0 | −73.0 | −93.0 | −113.0 | −133.0 | −153.0 |
| everything else in it, dBFS | — | −189 | −188 | −187 | −187 | −187 | −187 |

At 10⁻⁷ an app is 140 dB down, below the last bit of any output (16-bit ends at −96 dB, a 24-bit DAC's own noise is
about −110), and its capture multiplied by 10⁷ is the sound as it was. The whole idea, tried in the same run (the
tone at 10⁻⁵, process loopback × 10⁵, played back by the listener): −13.0 dBFS on the output again, everything else
−158 dBFS.

Two more things the experiments showed:

- Process loopback hears a process whatever output it plays to (a tone on the second output was −13 dBFS in both
  process captures and absent from the default output's loopback). So one capture of "everything but Luch" would mix
  in apps on other outputs, unturned: luch-win captures each app on the default output on its own (include tree).
- Windows keeps each app's volume across its runs (by its session identifier): an app set to 0.25 that ends starts
  at 0.25 the next time, 10⁻⁷ as well. Setting the volume on the session left behind once its process has ended does
  not change what is kept.

**How it works (`src/speakers.rs`, `src/win/speakers.rs`).** With *This PC's speakers too* (`group --here`):

- Every app's session on the default output (not Luch's own, not the system sounds, which have no process) is turned
  down to 10⁻⁷ of its volume, after its capture is open: the moment of the turn reaches the TVs as it was heard. New
  sessions are turned down at once (`IAudioSessionNotification`), every session again every 50 ms; an app turned up
  meanwhile (its slider, or the app itself) is turned down from its new level, which is the one put back.
- Each app is captured by process loopback of its process tree (a child of a process already captured is in its
  parent's capture). The captures go onto one timeline by their QPC stamps, multiplied by 10⁷; a block louder than an
  app turned down can be (8 × 10⁻⁷) played before it was turned down and goes on as it is, for the TVs only. A time
  is handed on once every capture has delivered past it, at most 40 ms after.
- That sound goes to the TVs as before, and into a delay line played here on the default output at pts + D + this
  output's offset, D the group's sound D: the player reckons when each frame it writes is played from the stream's own
  clock (`IAudioClock::GetPosition`), as a receiver does from its track's timestamps, and keeps to it by the
  receivers' rules (a jump beyond 20 ms, else a frame in a thousand; beyond 1 ms for the first half second, while the
  position starts to move). Its `need_ms` (the mixer's wait, the buffer, the stream latency, 3 ms) goes into the
  group's D like a receiver's.
- It is a member of the calibration: it plays the sweeps of a `probe` in its own sound as a receiver does, answers
  `probe_done` with when each played, and takes its `offset`, kept per output (`%APPDATA%\Luch\speakers.json`): a
  Bluetooth speaker's delay, which no position reports, is what the calibration finds.
- What is turned down is written to `%APPDATA%\Luch\speakers-turned-down` first (the volume it had, the one set, the
  session identifier) and put back on stop, or when the default output changes (the apps then go over to the new
  one). If Luch ends without that (a crash, Task Manager), `luch-win speakers-guard PID`, started with the capture and
  waiting for Luch to end, puts back what is still at the level Luch set. An app that ended while turned down may
  come back at 10⁻⁷ (Windows kept it): from the next start of Luch on, its session is put back as soon as it shows
  (every 2 s while anything is left).

**Measured (`examples/insteptest.rs`, D = 150 ms, bursts at −100 dBFS so that nothing is heard here or on a TV the
screen is mirrored to).** The app's session went to 10⁻⁷ and back to 1.0, the journal empty after. The TVs' stream
had the bursts at the level they were played (7.1 × 10⁻⁶ RMS, as the app's own process loopback heard them before).
On the output's loopback each burst came 150.7 ms after it was captured, every one of them, with no drift; the
calibration's sweeps came where the player said they played (+3.4 ms, the detector's bias on their 5 ms fade in).
`need_ms` was 65 (22 ms buffer). An app's slider moved to 0.5 while it played: turned down to 5 × 10⁻⁸, put back at
0.5. Luch ended by `TerminateProcess` mid-play: the guard put back the three apps it had turned down. An app kept at
10⁻⁷ by Windows, with its line in the journal: put back to 1.0 within 2.5 s of its start.

**Limits.**

- Windows 10 2004 (build 19041) and later: older ones have no process loopback, and the box says so.
- The picture on this PC's own screen is not delayed: it is the source. This is for listening around the house; with
  the picture here, its sound is D late.
- The Volume Mixer shows the apps at zero while it plays. An app that sets its own session volume is turned down
  again at its new level.
- Not in step: exclusive-mode apps, the system sounds, apps on another output, and an app another program already
  captures by process loopback (a second capture of the same process was refused, `E_UNEXPECTED`; such an app is
  not turned down, so it plays at once as before rather than not at all).
- Effects that act on the level after the session volume (loudness equalization) were not tried.
- Not measured yet: the sound in the room with the microphone (the PC's volume was kept at 4 %, at which the
  microphone did not hear even a −10 dBFS tone), and a group on real receivers (none was reachable while this was
  made); what lies after the DAC is the calibration's to find, as for a TV's soundbar.

## 7. Virtual displays and display modes

- Sunshine itself creates **no** virtual display: there is no IddCx in the repo. Display changes go through the
  external LizardByte/libdisplaydevice (`src/display_device.cpp:742-749`, `:985`). The `dd_*` options are
  resolution, refresh rate, HDR, "ensure only display", and revert on disconnect (`src/config.cpp:1776-1794`). The
  docs mention a VDD only as an HDR workaround (`docs/configuration.md:1347`).
- For Luch, the counterpart of luchd's `niri-virtual` is an IddCx driver: a user-mode indirect display driver that
  adds a monitor of any mode. Open-source IddCx samples and community virtual-display drivers exist; Sunshine forks
  ship one, though that was not checked in code here. It needs driver signing. Until then, Luch on Windows mirrors a
  real monitor, and the 16:9 switch luchd does on niri becomes `ChangeDisplaySettingsEx` with a restore guard.

## 8. Privileges, UAC and the secure desktop

- An ordinary user process can duplicate the user's desktop. The UAC prompt and the lock screen run on the secure
  desktop (Winlogon), which only SYSTEM can open. In the user's process DDA then returns `ACCESS_LOST`/`DENIED`
  until the user's desktop is back. luch-win then reopens the capture (`CaptureError::Reinit`) and the receiver gets
  an IDR.
- Sunshine's answer is a service (`tools/sunshinesvc.cpp`). It duplicates its LocalSystem token, sets
  `TokenSessionId` to the console session (`:107-127`), and launches the streamer with `CreateProcessAsUserW` in a
  kill-on-close job (`:66-82`, `:288-298`). It restarts the streamer on session change (`:308-317`).
- The streamer then runs as SYSTEM in the user's session. It follows the input desktop before each duplication
  (`win/misc.cpp:247-263`), and impersonates the user for anything user-specific (`:592-610`, `:1060-1084`).
- Plan for Luch: the user-mode `luch-win` first (no UAC prompts visible: the receiver keeps the last picture), then
  an optional `luch-win-svc` doing what sunshinesvc does. This is the counterpart of luch-kms's `--serve` root
  helper.

## 9. Gotchas collected from comments

- `// FIXME: Duplicate output on RX580 in combination with DOOM (2016) --> BSOD` (`win/display_base.cpp:70`).
- The capture format is unknown until the first frame; until then Sunshine encodes black (`win/display_vram.cpp:1441-1474`).
- If no output is found, Sunshine wakes the display with `ES_DISPLAY_REQUIRED` and retries after 500 ms
  (`win/display_base.cpp:563-567`).
- `nvEncGetLastErrorString` "gives broken strings more often than not" (`src/nvenc/nvenc_base.cpp:839`).
- HDR metadata primaries are reported as Rec.2020 although DXGI says scRGB (`win/display_base.cpp:802-809`).
- 10-bit 4:4:4 on NVIDIA goes through CUDA interop (`src/nvenc/nvenc_d3d11_native.cpp:32-34`).
- QSV has no 4:4:4 for H.264 or AV1 (`win/display_vram.cpp:2114-2118`).
- ALVR's `m_minIDRFrameInterval` is assigned but never read (`alvr/server_openvr/cpp/alvr_server/IDRScheduler.cpp:11`).
- AMF `INSERT_AUD=false` depends on the driver version (`VideoEncoderAMF.cpp:301-303`).

## 10. What is in the tree now

Code moved out of `luchd` and `luch-recv` into `luch-proto`, so Linux and Windows share one copy. Linux behaviour is
unchanged and its tests still pass.

- `wire`: the datagram header, cutting frames into shards, the receiver's `Assembler`, and `opus_head`.
- `session`: frame size, bitrate, and the codec choice from the welcome's bench.
- `control`: line framing, `hello`, `start`, and `ready` ports.

`luch-win` is a member of the same workspace. It shares `luch-proto` and the lock file, and its Windows API code sits
behind `cfg(windows)`, so a Linux `cargo test` runs its platform-independent half:

| Module | What | Tested on Linux |
|---|---|---|
| `pipeline` | `Capture`/`Encoder`/`Clock` traits and `pump`. `pump` covers IDR on start and on request, repeat on a still screen, reopen after `ACCESS_LOST`, and the end on a new screen size. | yes, with fake capture and encoder |
| `pace` | Sunshine-style frame grid; repeat at half rate | yes |
| `addr` | addresses of both families (PROTOCOL.md 1e, 2): a link's host read and written (`[v6]`, no zone), which of a receiver's addresses is taken (where its mDNS answer came from first, only addresses on this PC's LANs), /64 limits, dual-stack listeners (IPV6_V6ONLY off), sockets bound to the interface (IPV6_UNICAST_IF; a global receiver by the interface it was found on), the interface a zoneless link-local receiver answered on kept | yes, spec/addresses.json's rows and loopback `::1` |
| `tx` | Luch datagrams with 16-shard bursts, bound to the control connection's own address (either family) | yes, loopback UDP through `Assembler`, `127.0.0.1` and `::1` |
| `control` | blocking control channel: hello/welcome, start/ready, keyframe/stop/ping thread | yes, against a scripted receiver |
| `settings` | per-vendor low-latency settings, VBV of one frame | yes |
| `win::dda` | adapter/output pairing, device, `DuplicateOutput1`, acquire/copy, error mapping | `cargo check`/`clippy` for `x86_64-pc-windows-gnu`, links with mingw |
| `win::convert` | D3D11 video processor BGRA to NV12 BT.709 limited, scaled; without one, the same on the processor (`nv12`) | same |
| `nv12` | BGRA/RGBA to NV12 BT.709 limited range, scaled bilinearly, in bands on several threads | yes, against BT.709's values |
| `win::mf` | async hardware MFT, low-latency CODECAPI, IDR on request | same |
| `win::audio` | WASAPI loopback, event-driven, MMCSS Pro Audio; lost samples (`DATA_DISCONTINUITY`, the device position skipping) reported | same |
| `frames` | the captured sound in 5 ms frames, each with the QPC time of its first sample; gaps mended with silence between 3 ms fades, overlaps not sent twice | yes |
| `receiver::playout` | the receiver's sound: delay from arrival, one PI regulator through a resampler, concealment, frames repaired from redundant copies (`red`, the delay covering the nearest copy for 30 s after a gap), hard resync with fades, counters | yes, a 997 Hz tone through a simulated sender, network and card, checked for clicks and THD+N, against the old way |
| `win::play` | the receiver's speakers: `IAudioClient3` at the engine's least period (else `IAudioClient`), a period and a half queued, event-driven, MMCSS Pro Audio | `cargo check`/`clippy` |
| `win::sys` | QPC clock, timer resolution, priority, display awake, MMCSS, input desktop, high-res timer, qWAVE | same |
| `win::wgc` | `IsSupported` and the plan | same |
| `cast` | photos, a video, a sound or a PDF handed to the receiver (PROTOCOL.md 4a, 4b, 4g); the HTTP file server with `Range`, to the receiver's address only; sent again until Allow is pressed on the TV | yes, against a scripted receiver that fetches the file |
| `gather` | one slideshow from the processes Explorer starts for a selection | yes, on loopback |
| `shell` | the registry keys and Send To shortcuts of `install-shell` | yes, as data |
| `win::shell` | writing them under HKCU, `IShellLinkW`, `SHChangeNotify`; no console and a message box when started from Explorer | `cargo check`/`clippy` |

Not yet: the DDA cursor blend, Opus and the audio stream, NVENC/AMF/oneVPL direct, WGC capture, mDNS discovery
(`DnsServiceBrowse` on Windows 10+), the service for the secure desktop, and HDR.

Cross-check, from the repository root:

```sh
docker run --rm -v "$PWD":/src -w /src -v luch-cargo:/root/.cargo/registry -v luch-target-win:/target \
  -e CARGO_TARGET_DIR=/target luch-linux-dev bash -c \
  'rustup target add x86_64-pc-windows-gnu && cargo clippy -p luch-win --target x86_64-pc-windows-gnu'
```

The `.exe` link also needs `gcc-mingw-w64-x86-64`.

## 10a. Showing files: `cast` and Explorer's menu

```bat
luch-win cast --to 192.168.1.20 film.mkv            :: the TV plays it itself, in the file's own quality
luch-win cast --to 192.168.1.20 a.jpg b.jpg c.jpg   :: photos, left and right on the remote
luch-win cast --to 192.168.1.20 talk.pdf            :: page by page
luch-win install-shell --to 192.168.1.20 --name "Living room"
luch-win install-shell                              :: the menus written again, after luch-win.exe was moved
luch-win uninstall-shell
```

`cast` connects as mirroring does: over TLS to a receiver that offers it, paired the first time with the code the TV
shows (typed in the console, or in a small window from Explorer's Show on TV and the browser extension), nothing asked
afterwards. Only an older receiver without TLS gets the plain control port, where the TV asks its person to Allow
this PC each time; luch-win sends the cast again every 1.5 s for a minute until they do, as the Mac does. The files are served from this PC on a free port to the receiver's address only, under a random token, until
the receiver is done: Back on the remote, the end of the video, another show taking the screen, or 35 s without a
line from it. Office files are refused with a hint to save them as PDF (there is no LibreOffice to count on).
Windows Defender Firewall asks once to let luch-win.exe accept connections: allow it on private networks, or the TV
cannot fetch the files.

`install-shell` needs no administrator: it writes only HKCU keys and the user's Send To folder.

- **Context menu** of photos, videos, sounds and PDFs (`HKCU\Software\Classes\SystemFileAssociations\{image,video,
  audio,.pdf}\shell\LuchShow`): with one receiver the item is *Show on Living room*; with several, *Show on TV*
  opens a submenu of their names (`SubCommands` and the item's own `shell` key). On Windows 11 it is under *Show
  more options*: the new menu only takes handlers of packaged apps (an `IExplorerCommand` in an MSIX), which is for
  later. Explorer starts the command once per selected file; the first process listens on 127.0.0.1:47819 for a
  moment and the others hand it their files, so ten photos are one slideshow in name order.
- **Send To**: a shortcut per receiver (*Living room (Luch TV)*), which gets every selected file in one process.

The receivers are kept in `%APPDATA%\Luch\receivers`, a line per receiver (name, a tab, address:port). With mDNS
discovery (`DnsServiceBrowse`) the list can later come from the network, as on Linux and the Mac.

## 11. Real-device test plan (sender)

**Hardware matrix.** Use one machine per row, Windows 11 24H2 and Windows 10 22H2 where possible:

| GPU | Encoder through MF | Then directly | Notes |
|---|---|---|---|
| NVIDIA RTX 30/40 desktop | NVIDIA H.264/HEVC Encoder MFT | NVENC SDK | HAGS on and off (the REALTIME priority bug) |
| AMD RDNA2/3 | AMDh264Encoder MFT | AMF | AMF runtime version in the log |
| Intel Xe iGPU (12th gen+) | Intel Quick Sync MFT | oneVPL | `low_power` H.264 vs HEVC |
| Hybrid laptop (Intel iGPU + NVIDIA dGPU) | both | | internal panel (iGPU) and HDMI (often dGPU): DDA must use the owning adapter |
| Qualcomm Snapdragon X | Qualcomm MFT | none | ARM64 build |

**Steps on each.**

1. Run `luch-win --to <TV address>` with a receiver on the same LAN, such as an Android TV with the Luch receiver, or
   `luch-recv` on a Linux laptop.
2. The log line names the encoder MFT and the vendor. Confirm that it is the GPU's own encoder, not "Microsoft H264
   Encoder" (software).
3. Measure 60 s each:
   - a still desktop
   - a moving window
   - a 60 fps video
   - a game at 144 Hz with the session at 60 fps
4. Read from the receiver's `stats` and from luch-win's counts:
   - `host_ms` (capture to send)
   - receiver `decode_ms`
   - `fps`
   - `lost`
   - encoded/repeated/skipped/reopened
5. Open a UAC prompt, lock the screen, change resolution, and plug in a second monitor. Expect a reopen and a fresh
   IDR within about 300 ms for UAC and lock. A new resolution ends the session with a clear message.
6. Glass to glass: put a millisecond clock on the PC screen and film it next to the TV at 240 fps. Compare with
   luchd's KMS mode on the same TV and network.

**Expected numbers.** DDA plus video processor plus a hardware MFT should give `host_ms` of about 4–8 ms at 1080p60.
The NVENC SDK with P1 and ultra-low latency should reach about 3–5 ms, comparable to luch-kms (5–6 ms).
Significantly more points at the MFT's queue: check that there is one `METransformHaveOutput` per input, or at
`AcquireNextFrame` timing.

**Compared with Linux.** Use the same receiver, codec, size and bitrate, and the same scenes. Compare `host_ms`
median and p99, the receiver's `decode_ms`, and glass to glass.

## 12. The receiver on Windows (plan)

Moonlight's Windows client is the model.

**Decode.**

- FFmpeg with D3D11VA. D3D11VA wins over DXVA2 (`app/streaming/video/ffmpeg.cpp:997-1001`).
- Decoder flags (`:509-542`):
  - `AV_CODEC_FLAG_LOW_DELAY`
  - `OUTPUT_CORRUPT` + `SHOW_ALL`
  - `err_recognition = AV_EF_EXPLODE`, because HEVC hwaccel "can fail silently" and with an infinite GOP the
    artifacts would stay
  - `thread_count = 1` for hardware
  - `extra_hw_frames = 5`
- For H.264, the SPS gets `max_dec_frame_buffering = 1`, and bitstream restrictions are added when missing ("NVENC
  doesn't seem to add bitstream restrictions anymore (591.59)", `:1782-1804`). Luch senders could write that VUI
  themselves.
- At start it decodes a built-in test frame per codec (`:588-708`).
- After 20 failed decodes in a row it resets the device (`:60`, `:2086-2096`). Each error asks for an IDR (`:2100`).
  This is the same as Luch's keyframe request.
- Blacklists, the hybrid-decode list (`ffmpeg-renderers/dxutil.h:8-59`):
  - Haswell, Broadwell and Cherry Trail HEVC
  - Skylake HEVC Main10
  - NVIDIA Kepler/Maxwell HEVC

**Present.**

- `DXGI_SWAP_EFFECT_FLIP_DISCARD` with 5 buffers. 3 "causes performance issues (buffer starvation) on AMD GPUs"
  (`ffmpeg-renderers/d3d11va.cpp:561-577`).
- **No `SetMaximumFrameLatency(1)`**: "counter-intuitively we must avoid it to reduce latency ... our SyncInterval 0
  Present() calls will block on DWM" (`:569-573`).
- No waitable swap chain object.
- `Present(0, ALLOW_TEARING)` when V-sync is off and tearing is supported (`:592-604`, `:827`). Otherwise it presents
  as fast as frames come and DWM keeps the newest (`:785-799`).
- Borderless window only (`:632-633`).
- Decoder output is bound directly as an SRV per texture-array slice, with no copy, on Intel or with separate devices
  (`:426-433`, `:1897-1937`). Other GPUs copy with `CopySubresourceRegion1`.
- The adapter is the one driving the window's monitor, to avoid a cross-GPU copy. The renderer is recreated when the
  window moves to another GPU (`:526-549`, `:1244-1254`).

**Pacing.** Moonlight's pacer is off by default (`app/settings/streamingpreferences.cpp:140`). When on, it waits on
`D3DKMTWaitForVerticalBlankEvent` (`pacer/dxvsyncsource.cpp:40-42`, `:154`) and drops down to one queued frame
(`pacer.cpp:241-275`). For Luch, use the protocol's rule, "of the frames decoded at once only the newest is drawn":
no pacer, `Present(0)` with tearing in full screen, and FLIP_DISCARD windowed.

**Audio.** Moonlight goes through SDL with about 15 ms of buffer at 5 ms frames (`audio/renderers/sdlaud.cpp:24-33`).
It drops when more than 30 ms are pending (`:103-106`). Receive on This PC uses WASAPI shared event-driven output
with the smallest period (`IAudioClient3::InitializeSharedAudioStream`) and the playout of `receiver/playout.rs`,
luch-recv's design (luch-linux, docs/audio.md) on a resampler: packets decoded when due, a delay from their arrival
over the floor (the lag of the fastest packets): the larger of the p95 of the last 2 s's jitter and, as WebRTC's
NetEq keeps it, the p95 of each half second's latest arrival over 30 s, never more than 30 ms; it rises at once and
falls by 1 % a second. Drift is taken up by a ±0.1 % resampler; later than wanted by a period of the sound or more,
one period (10 to 15 ms) is left out, cross-faded (NetEq's accelerate), beyond 120 ms a skip, cross-faded. With
nothing here (a Wi-Fi stall) the sound is stretched a period at a time and what comes is played, caught up after; a
lost packet with later ones here is concealed as luch-recv conceals it, for Opus and PCM alike: the stretch 10 to
15 ms back that best matches the last 5 ms (the newest samples weighted most, the lag to a twentieth of a sample),
whole for 30 ms, silent by 90 ms (then the sound stops and starts again at the delay), faded into the next real
frame; Opus is given its last packet again meanwhile, its output unused. libopus's own concealment fell to near
silence on two losses close together. The gain moves by 1/240 a sample at most: no step anywhere. Until December
2026 a late packet's lag and a stall's length were held for a minute instead: on a Mac's Wi-Fi that kept the sound
250 to 300 ms behind; now its simulated stalls (40 to 80 ms every 0.3 to 1.2 s, 150 to 250 ms every 10 to 20 s)
play at 55 to 68 ms from arrival to ear (p50, the card's 10 ms period and its buffer in it), the long stalls as soft
gaps. Its welcome says `hw.audio_red`: the sender then puts copies of frames n−2 and n−4 into each Opus packet
(PROTOCOL.md 4, redundancy; `src/red.rs`, as the Android app's AudioRed), and a frame lost on the way is played from
the packet after next, before its time comes, counted as `repaired` in the stats' `audio` block. For 30 s after a
gap in the sequence the delay also covers the nearest copy's wait (10 ms with 5 ms frames), as the other receivers
do. luch-win sends copies to a receiver that lists `hw.audio_red`, to a group only when every member with sound
does, and never with raw PCM (a 960-byte frame leaves no room in the datagram). In its tests, ten minutes of
netem's `delay 5ms 10ms distribution pareto loss 1%` with the sender 200 ppm fast give, at a 10 ms card period,
1 click without copies (3321 frames concealed: the 1 to 2.5 % of Pareto's tail past the 30 ms cap, and the losses)
and none with them (9 concealed, 1211 repaired), at a p50 of 69 ms (79 with copies); at a 128-frame period the same
(1 click, 3644; none, 10 with 1212 repaired; 53 and 63 ms). With libopus's concealment it was 71 and 1.1 clicks a
minute; the old queue, cut at 40 ms without a fade, 650 (its model in the tests now puts silence where libopus
concealed, the codecs no longer conceal).

**Building it.** Write the receiver in Rust next to `luch-recv`. It would reuse `luch_proto::wire::Assembler` (as
`luch-recv` does now) and `control`. For decoding there were two choices:

- FFmpeg D3D11VA.
- Media Foundation's hardware H.264/HEVC decoder MFT with `CODECAPI_AVLowLatencyMode`, a DXGI device manager, and
  output sampled straight from the decoder's texture array. This needed no extra DLLs, so it came first; but
  Windows ships only the H.264 MFT: HEVC and AV1 come from Store extensions the person has to install. FFmpeg
  replaced it (section 13).

The receiver must hold to the protocol's rules: decode a frame the moment its last shard arrives; after a loss, drop
everything until an IDR; ask for an IDR once and again after RTT + 100 ms.

**Receiver test.** Use the same matrix: decode on NVIDIA, AMD and Intel. Compare `decode_ms` with Moonlight on the
same PC, and glass to glass with luchd sending.

## 13. Codecs: AV1, and nothing to install

Luch on Windows decodes and encodes on the graphics card with nothing the person installs: the encoders come with
the graphics driver, the decoders are built into `luch-win.exe`.

**Decoding (the receiver, `src/win/decode.rs`, `src/win/ffdec.c`).** FFmpeg's H.264, HEVC and AV1 decoders with the
D3D11VA hwaccel, on the presenter's own D3D11 device, as Moonlight does (section 12). The picture comes out as a
slice of the decoder's texture array and the video processor draws it, as it did from Media Foundation. FFmpeg and
dav1d are built by `ffmpeg/build.sh` (FFmpeg 8.1, only `avcodec` and `avutil`, only these decoders and hwaccels, LGPL;
dav1d 8-bit) and linked in statically: about 6 MB more in the exe, no DLLs. The settings are for the lowest latency:

- `AV_CODEC_FLAG_LOW_DELAY`, one thread for the card (frame threads hold pictures back), `extra_hw_frames = 3` for
  the picture the presenter holds;
- every picture the decoder has is taken at once, and of those only the newest drawn (PROTOCOL.md 4);
- a stream whose parameter sets allow reordering would make FFmpeg's HEVC decoder hold pictures back; the log says
  so once (`the decoder holds N picture(s) back`). Streams from luch-win, the Mac and luchd do not.

What the card decodes is read from it, not assumed: the D3D11 video decoder profiles (H.264 VLD, HEVC Main, AV1
Profile 0), each checked for NV12 output and for the largest size it takes. Only those go into the welcome's
`hw.video`; `decoders` also lists what the processor decodes (FFmpeg's H.264 and HEVC, dav1d for AV1, slice threads
only; the picture is then copied into a texture of the decoder's kind). `luch-win diag` prints both, and
`LUCH_DECODE=processor` keeps the card out (a driver whose decoder misbehaves). AV1 is `video/av01`, Android's name.
A device without the video interfaces (no graphics driver, WARP: FFmpeg's D3D11VA device and the video processor
both need `ID3D11VideoDevice`) decodes on the processor and keeps the picture in memory; the window then draws it on
the processor too (BT.709 limited to full-range BGRA, not scaled, in the middle of a frame of the window's aspect that
the swap chain stretches over the window, `nv12::cover`). `LUCH_CONVERT=cpu` takes that path on any PC, as it does on
the sender.

Measured on an RTX 4070 Ti (Windows 10 22H2), the same 1080p60 clips (20 Mbit/s) replayed from the Mac
(`examples/replay.rs`), the receiver's `decode_ms` (the calls, the card working on behind them):

| | Before (Media Foundation) | After (FFmpeg D3D11VA) | On the processor |
|---|---|---|---|
| H.264 | 0.38–0.40 ms | 0.35–0.39 ms | 1.2 ms |
| HEVC | not decoded (no Store extension) | 0.35–0.38 ms | 2.9 ms |
| AV1 | not decoded | 0.44–0.47 ms | 5.4 ms (dav1d) |

Waiting for the card's own completion (an event query after the decode) gave about 1 ms for H.264 with either
decoder, and HEVC and AV1 in the same range, but the numbers were dominated by the presentation queue while the
monitor was off; glass-to-glass with the latency lab is still to be filmed.

**Encoding (the sender, `src/win/mf.rs`).** The driver's Media Foundation encoders, as before, now also for AV1:
NVIDIA's driver ships an AV1 MFT for RTX 40 and later (the AMD iGPU of the same PC has none); other vendors' drivers
may register theirs, and `luch-win diag` lists what each GPU's MFTs encode. `mf::encoders` takes only the capturing
GPU's own. Through Media Foundation AV1 takes the same
knobs as HEVC (low latency, CBR, a VBV of one frame, no B-frames, the IDR on request), and the stream is OBUs, a
temporal unit per frame (a temporal delimiter, then the sequence header in a keyframe). The sender's own time (capture to sent), WGC of a
moving window, 1080p60 at 20 Mbit/s:

| | Before | After |
|---|---|---|
| H.264 (NVIDIA MFT) | 1.1 ms | 0.8–1.2 ms |
| HEVC (NVIDIA MFT) | 0.8–0.9 ms | 0.9 ms |
| AV1 (NVIDIA MFT) | — | 1.3 ms |

With Media Foundation doing AV1 at the same latency, NVENC and AMF directly are not needed for it; they stay the
plan for the knobs MFTs lack (section 4).

**The encoder ladder (`src/ladder.rs`, `MfEncoder::first_of`).** An encoder may refuse at the start of a show: it does
not activate, takes no media type at the session's size, no D3D manager, or gives no first picture. The show then
goes down a ladder until one starts: the codec chosen for the receiver on every hardware MFT that makes it (the
capturing GPU's own first, then another GPU's: a PC with an NVIDIA card and the processor's AMD or Intel graphics
tries both), then the receiver's other codecs (AV1, HEVC, H.264) the same way, and only when no hardware encoder
started, Microsoft's software H.264 encoder. Each rung is set up at the session's size and given one picture before
the receiver is told the codec, so a refusal costs no `start`; an encoder that still fails on the show's first
picture is passed over the same way, with a new `start` on the same connection when the codec changes. A refused
(MFT, codec) is not tried again for the rest of the process; each refusal is said once in the log and sent as a
warning report (the MFT, the codec, the HRESULT, what took over). Only when every rung failed does the show end, with
an error naming them all.

**An encoder that breaks mid-show (`pipeline::climb`).** An encoder that worked may still break later: an error from
the MFT, the GPU removed or reset under it (DXGI_ERROR_DEVICE_REMOVED and its kin), or no picture out of it for 3 s
after one went in (its events are awaited with BeginGetEvent and a time limit, never for ever). The show goes on with
the next rung: another encoder of the same codec in the same stream from a keyframe, the receiver told nothing;
another codec after a new `start`, as for a refusal at the start. A lost GPU is opened anew first (a new device and
capture). A rung that broke is left out for the rest of that session, so a show never goes round in circles; with none
left it ends, naming each break. A group's picture, a web page's and another make of TV's keep their codec (their
receivers take no new start): only that codec's encoders take over there. The log says each step:

```
[luch-win] encoder video/hevc NVIDIA HEVC Encoder MFT broke mid-show: ProcessInput: … (0x887A0005); next video/avc NVIDIA H.264 Encoder MFT
[luch-win] start again with video/avc 1920x1080: NVIDIA HEVC Encoder MFT broke mid-show
[luch-win] encoder video/avc NVIDIA H.264 Encoder MFT broke mid-show: GetEvent: nothing out of the encoder for 3 s; next video/avc Microsoft H.264 encoder (software)
[luch-win] video/avc goes on with Microsoft H.264 encoder (software): no new start, a keyframe first
```

**Sound and no picture (luch-android PROTOCOL.md 4, "When sound comes and no picture").** The sender: a show that
has no first picture out of its encoder 3 s after the encoder was given its first, with the screen on and the shared
window not minimized (`Capture::shown`: Desktop Duplication and Windows.Graphics.Capture ask `sys::capture_now`), asks
for a keyframe; again every 2 s; after 3 nudges it breaks with `no first picture in 9 s …`, which the ladder takes as
the encoder's (`ladder::FirstPicture`). Before anything is captured nothing counts against the encoder. An access unit of parameter sets
alone is no picture (`ladder::has_picture`). Every `sender_stats` carries `capture`: `screen`, `app_hidden` (the one
shared window minimized, `IsIconic`) or `screen_off` (the display off, from GUID_CONSOLE_DISPLAY_STATE, or the input
desktop not this session's: locked, another user); while no frame goes for 1.5 s a `sender_stats` of `fps` 0 with the
capture goes once a second, and a shared window still minimized after a second is told in the tray's notification
(`CaptureWatch`). The receiver (`receiver::no_picture`, luch-parity's spec/no_picture.json): sound or `sender_stats`
and no video datagram in the first 5 s of a session says why over the middle of the picture (en, ru, uk, it), in the
log and in `%APPDATA%\Luch\receiver-last-session.txt` (begun at each start with its UTC time and no sender's name,
dropped when the receiver starts), which a problem report's about.txt carries; the words go when the picture comes:

```
[luch-win] no picture 5 s after the start: not_made; sound packets 250, video datagrams 0, sender says fps 0, capture screen
[luch-win] video from 192.168.1.5:50000, 7210 ms after the start: the picture came late, after the TV said it had none
[luch-win] session: 412 pictures in 14 s (…), … datagrams=5120 sound=2800
```

A refusal at the start is said as `encoder video/av01 … refused at start: …; next …`. This PC's receiver says a later
`start` of a session as `start again in this session: video/hevc 1920x1080 -> video/avc 1920x1080; decoder reopened`.

`LUCH_ENCODER=software` (in the environment of the tray or of `luch-win`) skips the hardware encoders and shows with
Microsoft's software H.264 encoder alone, for testing a PC as one without a graphics driver would be.
`LUCH_CONVERT=cpu` draws the encoder's NV12 picture on the processor instead of the GPU's video processor. That is
what a device without a video processor gets anyway (no graphics driver: "Microsoft Basic Display Adapter", a virtual
machine, Windows' WARP renderer, GitHub's runners; their `ID3D11VideoDevice` is refused): the capture copied to a
staging texture, read back, converted to BT.709 limited range and scaled (`src/nv12.rs`, bilinear, in bands on up to 8
threads) and given to the encoder from memory, which Microsoft's software encoder reads anyway. The log says once which
converter draws the picture; a refused video processor is also sent as a warning report.
`LUCH_ENCODER=fail-first:PART`, also for a test, makes the encoder whose name has PART in it fail on the show's first
picture, as a driver that refuses only then would: the show goes on in the next codec, with a new `start` to the
receiver.
`LUCH_ENCODER=fail-after:PART:N` makes that encoder fail after N pictures of the show, and `stall-after:PART:N` stop
taking pictures after N (none comes out, the 3 s run out): a break mid-show, without a GPU reset.

**Which codec (`src/codec.rs`).** `--codec`/the *Codec* menu, if the receiver decodes it and this PC encodes it. Else
only what the receiver decodes in hardware (`hw.video`) and this PC encodes in hardware; of those the fastest by the
receiver's `bench`, decode times within 1 ms counting as the same, then AV1, HEVC, H.264. A receiver that says
nothing of its hardware gets its bench's `prefer`, as luch-proto's `choose_codec`. A group takes the best codec every
TV of the picture takes. The MoGo's MStar AV1 decoder benches 15.7 ms (p95 87) against HEVC's 9: HEVC there; a Pixel
or a PC with an RTX 40 gets AV1.

## 14. Installing and updating

**The installer** (`installer/luch-win.nsi`, NSIS) installs for every user into Program Files. That needs an
administrator once, and it is what lets the installer add the firewall rule: Luch listens (mDNS answers on UDP 5353,
the receiver, files and links served to a TV), and a program without a rule makes Windows ask, an *Allow access* that
itself needs an administrator. A per-user install would skip one Yes at install time only to have Windows ask about the
firewall instead. The rule is for every network type: Windows 11 calls a new network Public, and a home network with
the TVs on it is often left so; Windows' own mDNS rule is open on Public networks as well. The pages are as few as
there can be (Welcome, the one *Start with Windows* box, Finish with *Run Luch*). Over an installed Luch it keeps the
folder and the *Start with Windows* choice; `/S` asks nothing; it closes only the Luch running from its own folder
(found through WMI: the 32-bit installer's PowerShell cannot read a 64-bit process's path) and fails rather than leave
the old program in place. It registers the browser extension's host for every user (HKLM, manifests beside the
program). Uninstalling removes all of that, Explorer's menu only when it starts the installed copy, and keeps each
user's `%APPDATA%\Luch` (the person uninstalling is asked about theirs).

What a person sees with an unsigned installer: Edge may call the download uncommon (*…*, *Keep*, *Show more*, *Keep
anyway*); opening it, SmartScreen says *Windows protected your PC* (*More info*, *Run anyway*), and UAC asks about an
app from an unknown publisher (*Yes*). Signing the installer and the program with a code-signing certificate would
turn the publisher into a name and, once the certificate has a reputation, remove the SmartScreen step.

**The update** (`update.rs`, `win/update.rs`, the tray): once at the start (20 s after, for the network) and then once
a day, one GET of `api.github.com/repos/Luch-stream/luch-win/releases/latest` through WinHTTP, User-Agent `Luch`,
nothing else sent. A newer `vX.Y.Z` (not a draft or pre-release) with `luch-win-vX.Y.Z-setup.exe` and `SHA256SUMS`
is downloaded into `%TEMP%\Luch-update`, checked against the size GitHub gives and the SHA-256 in `SHA256SUMS`,
read back from the disk and checked again before it is started, and its Authenticode signature checked with
WinVerifyTrust: a signed installer must verify, and a signed luch-win never takes an unsigned one. Then one
notification, once per version; the menu has *Update to X.Y.Z* at the top. The installer is started (`/S /restart`)
only from the person's click, on the menu's thread right after it: UAC's question then comes to the front. Started
from the background it only blinks in the taskbar, where nobody would see it. During a showing (a session, a file or
a presentation being served, or a sender showing on this PC) the click waits; when the showing ends the notification
comes again. The installer closes the tray, replaces the program, and starts the tray again as the person through
Explorer. The new tray says once that it was updated (`ran` in `tray.json`). The portable copy is never replaced:
its item opens the release's page.

The checksum comes from the same release as the installer, so it guards against a broken or swapped download on
the way, not against the release itself; that is what a signature is for.

Tested on Windows 10 22H2 with the real installer against a release served from the PC (`LUCH_UPDATE_URL`, a
0.5.0 and a 0.5.1 build): a tampered `SHA256SUMS` is downloaded, refused and nothing is offered; the good one is
offered once, a click during a showing waits, *Stop Showing* brings the notification again, its click installs 0.5.1
(the program's hash is the release's), the old tray is closed and Explorer starts the new one; *Start with Windows*
left off stays off through an update, and uninstalling leaves the user's own files, autostart entry and another copy
alone. A test tray runs beside the person's own with another `APPDATA`: one tray runs per settings folder.
