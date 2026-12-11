# The ways to a TV and Luch's other icons

Drawn and built in luch-linux `assets/transports/` (`build.py`, `icons.json`, `ways.json`), where their sources and
the brand decisions are explained. Licence: GPL-3.0-or-later, drawn for Luch; no other company's logo or glyph.

- `way-<way>-<16|20|24|32>.png`: the coloured icons, drawn next to the TVs in the tray menu at the size Windows uses
  for small icons at the screen's scale (`src/ways.rs`).
- `../icons/tray-<state>-<light|dark>.ico`: the tray's mark in each state (luch-parity spec/icons.json `tray`), black
  for a light taskbar, white for a dark one, 16 to 48 px (`src/icons.rs`, `src/win/tray.rs`).
- `../icons/<kind-*|state-*>-<template|white>-<size>.png`: a device's kind and a row's state in the menu, black and
  white.
- `ways.json`: each way's name and one line on what it is and why to pick it (English, Russian, Ukrainian), what it can do, the
  badges and why something is greyed out. `src/ways.rs` reads it; its tests check that every way has its icons. This
  copy is ahead of luch-linux's main (DLNA's screen, the `slow` badge), so it is not yet in `icons.copies`.

The PNGs and .ico files are listed in `icons.copies` (at the root) with their SHA-256 and the luch-linux commit they
came from. After a change there: `python3 ../luch-linux/assets/transports/sync.py .` (copies them, rewrites the list
and `check-icons.py`), then `python3 check-icons.py` and `cargo test icons ways`. CI checks the copies against that
commit.
