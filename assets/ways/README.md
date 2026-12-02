# The ways to a TV: icons and words

Copied from luch-linux `assets/transports/` (commit eb8e27e), where they are drawn and built (`build.py`) and where
their sources and the brand decisions are explained. Licence: GPL-3.0-or-later, drawn for Luch; no other company's
logo or glyph.

- `ways.json`: each way's name and one line on what it is and why to pick it (English, Russian), what it can do, the
  badges and why something is greyed out. `src/ways.rs` reads it; its tests check that every way has its icons.
- `way-<way>-<16|20|24|32>.png`: the coloured icons, drawn next to the TVs in the tray menu at the size Windows uses
  for small icons at the screen's scale.

After a change there: copy `ways.json` and `png/way-*-{16,20,24,32}.png` here and run `cargo test ways`.
