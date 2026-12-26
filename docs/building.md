# Building Luch for Windows

Back to the [README](../README.md).

```
ffmpeg/build.sh                        once: FFmpeg's decoders and dav1d for the receiver, into ffmpeg/out
cargo build --release --target x86_64-pc-windows-gnu   with mingw-w64 (from Linux or macOS, or MSYS2 on Windows)
cargo test                             the shared parts also build and test on Linux and macOS
makensis -INPUTCHARSET UTF8 -DVERSION=0.5.0 -DEXE=target/x86_64-pc-windows-gnu/release/luch-win.exe installer/luch-win.nsi   the installer
```

`build.rs` also builds the DLL that takes a game's picture (`src/win/game/hook.cpp`) with mingw-w64's g++ and puts it
inside `luch-win.exe`; it needs Vulkan's headers (`libvulkan-dev`; `VULKAN_HEADERS` names another place than
`/usr/include`).

`ffmpeg/build.sh` downloads FFmpeg, dav1d and OpenH264 (checksums pinned), cross-builds them with mingw-w64 (gcc and
g++), nasm, meson and ninja, and leaves static libraries that `build.rs` links into `luch-win.exe` (LGPL FFmpeg, BSD
dav1d and OpenH264, the last for converting to H.264 on a PC whose graphics card has no encoder: no DLLs, no FFmpeg
program). `luch-win diag` says what the graphics cards decode and encode.

The update is tested against a release served from the PC itself: `LUCH_UPDATE_URL=http://127.0.0.1:8765/latest.json`
(in the tray's or `luch-win update`'s environment) replaces GitHub's API; the JSON has GitHub's shape (`tag_name`,
`html_url`, `assets[]` with `name`, `size`, `browser_download_url`) and lists `luch-win-vX.Y.Z-setup.exe` and
`SHA256SUMS`, which may then be on plain http. A release is made by CI from a `v*` tag, `SHA256SUMS` included.

[parity.md](parity.md) compares it with the Mac app and luchd, feature by feature. [design.md](design.md) says why each part is the way it is, from reading Sunshine, ALVR and Moonlight.
The protocol is [PROTOCOL.md](https://github.com/Luch-stream/luch-android/blob/main/PROTOCOL.md) in luch-android.
