#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Checks an app's copies of Luch's icons (luch-linux assets/transports; its sync.py put this file here).

    python3 check-icons.py                         # every copy icons.copies lists is unchanged
    python3 check-icons.py --against DIR           # and the list is DIR's (assets/transports at the commit named)

Standard library only. Exits 1 with what differs.
"""
import hashlib
import pathlib
import sys


def main():
    args = sys.argv[1:]
    root = pathlib.Path(__file__).resolve().parent
    if pathlib.Path(__file__).resolve().parent.name == "transports" and "--app" not in args:
        root = root.parent.parent  # luch-linux: assets/transports/check-copies.py
    if "--app" in args:
        root = pathlib.Path(args[args.index("--app") + 1]).resolve()
    against = pathlib.Path(args[args.index("--against") + 1]) if "--against" in args else None
    listing = root / "icons.copies"
    bad, n, source = [], 0, None
    if against is not None:
        # The outputs there are what their SHA256SUMS says (build.py was run and its result committed).
        for line in (against / "SHA256SUMS").read_text().splitlines():
            want, name = line.split("  ", 1)
            if not (against / name).exists() or hashlib.sha256((against / name).read_bytes()).hexdigest() != want:
                bad.append(f"{against / name}: not what SHA256SUMS says: run build.py")
    for line in listing.read_text().splitlines():
        if line.startswith("#") or not line.strip():
            continue
        if line.startswith("source "):
            source = line.split()[2]
            continue
        want, src, dest = line.split()
        n += 1
        path = root / dest
        if not path.exists():
            bad.append(f"{dest}: missing (copy of {src})")
        elif hashlib.sha256(path.read_bytes()).hexdigest() != want:
            bad.append(f"{dest}: changed; it is a copy of luch-linux assets/transports/{src}: run its sync.py")
        if against is not None:
            sums = dict(reversed(l.split("  ", 1)) for l in (against / "SHA256SUMS").read_text().splitlines())
            if sums.get(src) != want:
                bad.append(f"{src}: luch-linux {source} has another (or none)")
    if source is None:
        bad.append("icons.copies names no source commit")
    if bad:
        sys.exit("\n".join(bad))
    print(f"{n} icon copies are luch-linux {source}'s")


if __name__ == "__main__":
    main()
