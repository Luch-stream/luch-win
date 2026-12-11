# Notes for contributors and coding agents

Luch for Windows, in Rust: one program, `luch-win.exe`, that sends this PC's screen and sound and receives other
devices' (tray app and CLI), and its NSIS installer. The wire protocol is
[PROTOCOL.md](https://github.com/Luch-stream/luch-android/blob/main/PROTOCOL.md) in luch-android, with its JSON
Schemas: a change to the protocol goes there first, then to luch-linux, then to luch-mac and here. User
documentation: https://luch-stream.github.io/ (and `/llms.txt` there).

## Layout

- `src/`: the program (capture, encoding through Media Foundation, the tray, the receiver, TVs without Luch under
  `src/tvs/`). `tests/`: integration tests. `installer/`: the NSIS script. `ffmpeg/`: the script that cross-builds the
  static FFmpeg, dav1d and OpenH264 the receiver links.
- `docs/`: [building.md](docs/building.md), [design.md](docs/design.md) (why each part is the way it is),
  [parity.md](docs/parity.md) (feature by feature against the Mac app and luchd), [other-tvs.md](docs/other-tvs.md).

## Build and test

- [docs/building.md](docs/building.md): `ffmpeg/build.sh` once, then `cargo build --release --target
  x86_64-pc-windows-gnu` with mingw-w64 (from Linux or macOS, or MSYS2 on Windows). The shared parts also build and
  test with `cargo test` on Linux and macOS; CI runs the Windows test binaries on Windows.
- Tests first: a failing test that shows the bug or the feature, then the code. TVs without Luch are tested against
  fakes that speak their real protocols; every feature also gets a
  [parity scenario](https://luch-stream.github.io/integrate/parity/).

## Things that are easy to get wrong

- A test against a fake, or a build that cross-compiles, is not a test on Windows: say what you ran, and where.
- Never put real host names, IP addresses or user names in docs, tests or logs you post: use `Living room TV`,
  `192.168.1.x`.
- Crash reports are sent automatically: never log a pairing key, a token or a password.

## Parked work that needs hardware

Some Luch work is parked until someone with the device does it and verifies it live: game consoles as a source on a
receiver (Xbox, PlayStation, Switch), and features built but never checked on real TVs, GPUs and phones. See
https://luch-stream.github.io/integrate/needs-hardware/. Don't start it unless the person you work for has the
device; never claim it works without the live checks listed there.
