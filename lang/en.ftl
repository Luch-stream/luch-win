# luch-win's own words in English: the tray's menu, its windows and notifications. Every other language has the
# same ids with the same { $arguments }; what one lacks is said in English.

## The tray: its menu and notifications (words/tray.rs)

tray-showing-on = Showing on
tray-none-yet = No TVs found yet
tray-stop = Stop Showing
tray-search = Search Again
tray-watch = Watch the TV's Heat
tray-miracast-search = Look for Miracast TVs While This Menu Is Open
tray-maybe-screen = maybe a screen
tray-no-wifi-direct = This PC does not search over Wi-Fi Direct
tray-autostart = Start with Windows
tray-explorer = Add "Show on TV" to Explorer's Menu
tray-quit = Quit Luch
tray-allow = Allow this PC on the TV
tray-ended = Showing ended
tray-failed = Could not show the screen
tray-explorer-done = "Show on TV" is in Explorer's menu and in Send To for
tray-started = Luch is in the notification area: click it to pick a TV
tray-paired = Paired: from now on it lets this PC in by itself
tray-sound = Send This PC's Sound
tray-show-screen = Show the Screen
tray-sound-only = Sound Only (as a Speaker)
tray-speakers = Speakers
tray-play-sound-late = Play This PC's Sound (about { $seconds } s behind)
tray-louder = Louder
tray-quieter = Quieter
tray-mute = Mute
tray-turn-off = Turn Off the TV
tray-show-file = Show File…
tray-add-tv = Add TV by Address or Link…
tray-add-title = Add a TV
tray-add-text = The TV's address, or the link of its QR code:
tray-added = Added: it is in the menu now
tray-screen = Screen
tray-codec = Codec
tray-codec-auto = Automatic
tray-quality = Quality
tray-preset-auto = Auto · the TV's Screen
tray-preset-low = Low · 720p
tray-preset-balanced = Balanced · 1080p
tray-preset-high = High · 2K
tray-preset-max = Max · 4K
tray-bitrate = Bitrate
tray-sound-format = Sound Format
tray-sound-format-auto = Automatic
tray-sound-format-opus = Opus
tray-sound-format-pcm = PCM (Uncompressed)
tray-receive-pcm = Receive Sound Uncompressed (PCM)
tray-turned-off = Turned off
tray-volume = Volume
tray-muted = , muted
tray-forget = Forget Pairing
tray-forgotten = Forgotten: the next time it shows a code again
tray-receive = Receive on This PC
tray-receive-failed = Could not receive on this PC
tray-sound-lost = No sound on the TV
tray-sound-lost-text = The show goes on without it, and Luch keeps trying.
tray-sound-blocked = Windows does not let Luch record this PC's sound. Usually an antivirus blocks it, Kaspersky for one: allow Luch access to sound recording devices in its settings.
tray-off = off
tray-turn-on = Turn On
tray-turning-on = Turning on
tray-by = By
tray-wol = Wake-on-LAN
tray-ble = the remote's Bluetooth signal, sent by another Luch device
tray-no-way = No way to wake it known yet: show something on it once while it is on
tray-no-way-xgimi = Leaves the network in standby: only its remote's Bluetooth signal wakes it
tray-forget-tv = Forget This TV
tray-at-start = Mirror When Luch Starts
tray-allow-input = Allow TV to Control This PC
tray-reports = Problem Reports from the TVs
tray-reports-check = Ask the TVs Now
tray-reports-folder = Open the Folder
tray-reports-none = None kept
tray-reports-new = New problem reports
tray-reports-log = Save the TVs' Logs (Addresses and Names Hidden)
tray-auto-reports = Send Crash Reports Automatically
tray-update-to = Update to { $version }
tray-update-page = Download Luch { $version }…
tray-update-after = Update to { $version } When the Showing Ends
tray-updating = Updating to { $version }…
tray-update-check = Check for Updates
tray-update-auto = Check for Updates Automatically
tray-update-ready = Luch { $version } is ready
tray-update-ready-text = Click here to update. Windows asks once whether Luch may make changes: click Yes.
tray-update-out-text = Click here to open its page and download it.
tray-update-none = This Luch ({ $version }) is the latest
tray-update-waits = Luch updates when the showing ends
tray-update-now-text = The showing has ended: click here to update. Windows asks whether Luch may make changes: click Yes.
tray-update-failed = Could not update Luch
tray-updated = Luch is updated to { $version }
tray-calibrate = Calibrate the Sound with the Microphone
tray-one-window = One Window
tray-no-windows = No windows to show
tray-several = Play on Several TVs…
tray-latency = Latency Lab
tray-present = Present…
tray-present-filter = PDF or photos
several-title = Play on Several TVs
several-all = This Screen on All TVs
several-all-detail = Picture and sound everywhere, all in step
several-music = Music in Every Room
several-music-detail = Only this PC's sound, the TVs as speakers
several-split = Screen Here, Sound There
several-split-detail = The picture on one TV at once, its sound on the others, matched to it
several-tvs = TVs:
several-picture-on = The picture on:
several-here = This PC's speakers too, in step with the TVs
several-here-detail = Its sound waits with theirs; this screen itself stays ahead
several-play = Play
several-cancel = Cancel
tray-tick-two = Tick two TVs or more (or one, with this PC's speakers)

## The web receiver (words/web.rs)

web-title = Web Receiver
web-on = Let Browsers Watch This Screen
web-open-on-tv = Open in a browser on the TV:
web-no-network = No network
web-copy = Copy Address
web-qr = Show QR Code
web-show-on = Show the Screen on
web-allowed = Allowed browsers:
web-forget = Forget
web-ask-title = Let a browser watch this screen?
web-ask-text = wants to show this screen. Allow it only if it shows this code:
web-allow = Allow
web-deny = Deny
web-failed = The web receiver is off
web-came = A browser is in

## This PC as a receiver (words/receive.rs): after the sender's name

receive-allow = Allow
receive-deny = Deny
receive-wants-show = wants to show its screen on this PC. The connection is not encrypted.
receive-wants-pair = wants to show its screen on this PC. Type this code on it:
receive-allowed = allowed on this PC
receive-paired = paired: from now on it is let in by itself
receive-refused = refused
receive-showing = shows its screen here
receive-playing = plays its sound here
receive-ended = stopped showing
receive-control-on = takes this PC's keyboard, mouse and gamepads in its window now. Right Ctrl stops (and starts) it
receive-control-off = no longer takes this PC's keyboard and mouse
receive-title-control = controlled from here (Right Ctrl: let go)
receive-title-paused = Right Ctrl: control it from here

## A paired TV asking for this PC's screen (words/screen_ask.rs)

screen-ask-question = { $tv } asks to show this computer's screen.
screen-ask-question-always = { $tv } asks to show this computer's screen. Allow always lets it in from now on without asking.
screen-ask-allow = Allow
screen-ask-allow-always = Allow always
screen-ask-deny = Deny
screen-ask-menu = When a TV Asks for This Screen
screen-ask-first = Ask, then allow always
screen-ask-first-allowed = Allow (allowed always)
screen-ask-every = Ask every time
screen-ask-never = Never
screen-ask-showing = { $tv } is showing this screen (it asked)

## This PC asking another device for its screen (ask_for.rs)

ask-for-menu = Ask for the Screen
ask-for-looking = Looking for devices…
ask-for-none = No devices to ask found
ask-for-pair-first = { $name }: Show something from that device here once first
ask-for-cancel = Cancel the Request
ask-for-connecting = Asking { $name }…
ask-for-waiting = Waiting for the answer on { $name }
ask-for-starting = { $name } is starting
ask-for-shown = { $name } shows its screen here
ask-for-not-started = { $name } did not start. Try again, or start it there.
ask-for-denied = { $name } said no.
ask-for-denied-retry = { $name } said no. Ask again in { $wait }.
ask-for-never = { $name } is set never to show its screen here.
ask-for-not-paired = Not paired with { $name }. Show something from that device here once first.
ask-for-busy = { $name } is answering another request.
ask-for-busy-retry = { $name } is busy with other requests. Ask again in { $wait }.
ask-for-timeout = Nobody answered on { $name }.
ask-for-dismissed = The question was closed on { $name }.
ask-for-unavailable = { $name } cannot show its screen now.
ask-for-failed = Could not reach { $name }.
ask-for-seconds = { $n } s
ask-for-minutes = { $n } min

## The code window (words/code.rs)

code-allow-first = asks its person first: press Allow on the TV, then type here the code it shows.
code-allow-only = asks its person: press Allow on the TV.
code-the-tv = The TV
code-title = Pair with
code-prompt = Type the 6-digit code the TV shows:
code-hint = The code is in a corner of the TV's screen (or in its notifications); the TV may ask Allow first. OK lights up once all six digits are in.
code-cancel = Cancel

## TVs without Luch (tvs/words.rs)

tv-connecting = Connecting to { $tv }…
tv-allow-on-tv = { $tv } may ask its person first: press Allow on the TV.
tv-showing = The screen is on { $tv } over { $way }.
tv-sound-over = This PC's sound plays on { $tv } over { $way }.
tv-code-prompt = Type the { $n }-digit code { $tv } shows:
tv-code-hint = It is on the TV's screen now. OK lights up once all { $n } digits are in.
tv-airplay-prompt = Type the code on the TV ({ $tv } shows it now):
tv-airplay-hint = It is on the TV's screen now, likely { $n } digits. OK lights up once the code is in.
tv-airplay-hint-unknown = It is on the TV's screen now. OK lights up once the code is in.
tv-airplay-wait = The TV takes the code in { $n } s.
tv-airplay-early = { $tv } refuses tries for { $n } s: then type the code on its screen again.
tv-password-prompt = Type the AirPlay password of { $tv }:
tv-pair-title = Pair with { $tv }
tv-native = Windows' Connect (Win+K)…
tv-native-note = A Miracast TV that is not on the network is reached over Wi-Fi Direct, which Windows keeps to its own Connect panel: pick { $tv } there.
tv-forget-pairing = Forget AirPlay Pairing
tv-toggle = Pause / Play
tv-stop-playing = Stop Playing
tv-plays = { $tv } plays it over { $way }.
tv-ended = { $tv } is done playing.
tv-show-screen-slow = Screen (DLNA): several seconds late
tv-showing-slow = The screen goes to { $tv } over DLNA as a live video: it shows several seconds late, after the TV has filled its buffer. Slides and pictures are fine; a mouse or a video is not.
tv-not-shown = The TV did not open the player. Open Luch on the TV and the show opens (it waits a minute). To have it open by itself: Luch's settings on the TV, "Open shows by itself".
tv-nobody-opened = Nobody opened the show on the TV

## Report a Problem (report_words.rs)

report-menu = Report a Problem…
report-title = Report a problem
report-what = What went wrong?
report-tv = The TV { $tv } is reporting a problem: describe it here
report-attach = Attach Files…
report-send = Send
report-save = Save
report-cancel = Cancel
report-no-files = No files attached. The TVs' logs go with it.
report-sending = Sending the report…
report-failed = The report was not sent
report-thanks = Thanks for the feedback!
report-thanks-number = Report number: { $number }
report-cannot-send = This build can't send reports. Save the file and send it to us yourself.
report-files-not-sent = These files did not go with it:
report-thanks-later = It will be sent by itself as soon as the server can be reached.
report-close = Close
report-delivered = Report { $number } delivered
report-given-up = Report { $number } could not be delivered: { $why }
report-refused = Not sent: { $why }. The report is saved in this folder: send the file to us yourself.

## Move to (handover.rs): a TV greyed out, why a move failed, what is said of it

move-to = Move to
move-moving-already = This show is being moved already
move-no-video = does not play videos
move-no-screen = cannot show this screen
move-no-sound = cannot play this sound
move-why-not-started = it did not start
move-why-not-started-30 = it did not start within 30 s
move-why-not-allowed = it was not allowed on the TV
move-why-busy = the TV is busy
move-why-could-not-start = the TV could not start it
move-why-picture = the TV cannot play this picture
move-why-refused = the TV refused it
move-why-nobody = nobody answered on the TV
move-why-no-answer = the TV does not answer
move-why-no-code = no code was entered
move-why-screen = the TV cannot show this screen
move-moved = Moved to { $to }
move-failed = Could not move to { $to }: { $why }.
move-failed-still-on = Could not move to { $to }: { $why }. Still on { $on }.

## A show's end and its buttons (show.rs)

show-stopped-elsewhere = Another device stopped the show
show-stopped-by = { $who } stopped the show
show-button-previous = Previous
show-button-play = Play
show-button-pause = Pause
show-button-back = Back 10 s
show-button-forward = Forward 10 s
show-button-next = Next
show-button-stop = Stop the show

## One shared window minimized (monitor.rs)

hidden-window = Only one window is shown on “{ $tv }”, and it is minimized now: the TV gets its sound alone. Open that window again, or share the whole screen next time.

## The TV cannot control this PC now (input/): a notification's title and text

input-elevated-title = { $tv } cannot control a program here
input-elevated-text = A program with higher rights than Luch (run as administrator, for example) is in front or under the pointer, and Windows does not let Luch control it. Use this PC's own keyboard and mouse there; for a program run as administrator, starting Luch as administrator helps too.
input-elevated-app-title = { $tv } cannot control { $app }
input-elevated-app-text = { $app } runs as administrator, and Windows lets only a program that runs as administrator too control it. Use this PC's own keyboard and mouse there, or start Luch as administrator.
input-secure-title = { $tv } cannot control this PC now
input-secure-text = Windows shows a UAC prompt or the lock screen (the secure desktop), which only this PC's own keyboard and mouse can answer. Answer it at the PC: control from the TV comes back after.

## An AirPlay pairing that failed at a step (tvs/words.rs): { $step } is the step

pair-step-no-code = The TV did not show a code ({ $step }). Try again.
pair-step-busy = The TV is connecting another device now ({ $step }). Wait a moment and try again.
pair-step-not-now = The TV does not take new connections now ({ $step }). Try again later.
pair-step-not-started = The TV did not start connecting ({ $step }). Try again.
pair-step-code-unconfirmed = The TV did not confirm the code ({ $step }). Try again: it will show a new code.
pair-step-tv-unconfirmed = The TV did not confirm itself at the last step ({ $step }). Try again: it will show a new code.
pair-step-unknown-pc = The TV no longer recognises this computer ({ $step }). Connect again: it will show a new code.
pair-step-other = The TV ended the connection at step { $step }. Try again: it will show a new code.
