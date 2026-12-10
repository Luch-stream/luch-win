# Installing and updating Luch for Windows

Back to the [README](../README.md). Using it: [usage.md](usage.md).

1. **Download [luch-win-setup.exe](https://github.com/Luch-stream/luch-win/releases/latest/download/luch-win-setup.exe).**
   If the browser says the file is not commonly downloaded: Edge: *…* → *Keep* → *Show more* → *Keep anyway*;
   Chrome: *Keep*.
2. **Open it.** Windows may say *Windows protected your PC*: click *More info*, then *Run anyway*. Then *Do you want
   to allow this app from an unknown publisher to make changes to your device?*: *Yes*. Then *Next*, *Install*,
   *Finish*.

   <img src="img/setup-welcome.png" width="420" alt="Luch Setup: Welcome">
3. **Click Luch's icon next to the clock and pick your TV.** (Windows may hide it under the **^** arrow.) The TV needs
   [Luch for Android](https://github.com/Luch-stream/luch-android); the first time it shows a code to type in here.

   <img src="img/tray-menu.png" width="300" alt="Luch's menu: the TVs found, then the settings">

That is all: Windows does not ask about the firewall, and Luch starts with Windows.

**Updates come by themselves.** Once a day Luch asks GitHub whether there is a newer Luch (nothing about this PC is
sent), downloads it and checks it. A notification says so; a click on it, or on *Update to …* at the top of the menu,
installs it (Windows asks once more: *Yes*) and Luch starts again. Never in the middle of a showing: asked during
one, it waits until the showing ends and asks again. *Check for Updates Automatically* in the menu turns this off;
*Check for Updates* asks now.

<img src="img/tray-update.png" width="300" alt="Update to 0.5.1 at the top of the menu">

## The installer and the portable copy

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

