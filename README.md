<p align="center">
  <img src="apps/odins-mirror/assets/odins_mirror_128.png" width="112" alt="Odin's Mirror icon">
</p>

<h1 align="center">Odin's Mirror</h1>

<p align="center">
  <strong>Low-latency remote desktop and game streaming, written in Rust.</strong><br>
  Share one computer's screen, sound, mouse and keyboard with another, at high frame rates and bitrates.
</p>

<p align="center">
  <a href="LICENSE"><img alt="License: GPL-3.0-or-later" src="https://img.shields.io/badge/license-GPL--3.0-blue"></a>
  <img alt="Written in Rust" src="https://img.shields.io/badge/rust-2021-orange?logo=rust">
  <img alt="Platforms: Windows, macOS, Linux" src="https://img.shields.io/badge/platform-Windows%20%7C%20macOS%20%7C%20Linux%20%7C%20Android%20app-lightgrey">
  <img alt="Transport: QUIC" src="https://img.shields.io/badge/transport-QUIC-7b42bc">
</p>

<p align="center">
  <img src="docs/screenshots/viewer.png" width="860" alt="A viewer window with the Ctrl+Alt+O overlay open: frame rate, bitrate, round trip and latency, video hitches and repair, and how the mouse is reaching the host; under it the menu with screens, volume, game mode, picture, power and displays">
  <br><sub>A viewer window with its overlay open (Ctrl+Alt+O). The streamed picture is replaced with a placeholder here.</sub>
</p>

## Highlights

- **Your mouse always wins.** While the person at the shared computer moves, clicks or scrolls their own mouse,
  viewers' mouse input is paused, until they've been still for a moment (500 ms by default). Buttons a viewer
  was holding are released, so nothing gets stuck.
- **Holds up over the internet.** Movement travels as running totals in datagrams, so a lost packet
  never freezes the mouse and then makes it jump; game mode reads the mouse straight from the device. The host's
  pointer is drawn by the viewer, so it moves the instant your hand does, and game mode switches itself on when
  a game takes the mouse. Video frames carry repair data, so a lost packet doesn't stall the picture, and random
  loss no longer drags the bitrate down. The overlay shows how your mouse and video are getting through.
- **GPU end to end on Windows.** DXGI capture, NVENC/AMF encoding straight from the captured texture, D3D11VA
  decoding shown in place by a DX12 renderer. About 12 ms from the host's screen updating to the viewer
  showing it (1440p, 60 fps, RTX 4080 SUPER).
- **Nobody gets in without asking.** Every connection, friend or not, needs the host to click Allow, in the app
  or in a notification in the corner of the screen.
- **Except devices you trust.** Trust your own devices once and they connect without asking, until you revoke them.
  Only the host decides, and a device is known by a key it has to prove it holds, not by a name or address.
- **An Android app.** See and control a computer from your phone: the screen is a trackpad you can pinch to zoom
  and hold to right-click, with a floating button for the keyboard, sound and every monitor, and a text box for
  pasting into fields that don't allow it. Or just put it to sleep, turn it off, wake it or switch its displays, without
  connecting to its screen. The desktop app can do the same to computers that trust it, on your network or anywhere
  through your account or a friend's.
- **Your phone's controller plays the PC's games.** Connect a controller to your phone, and games on the computer you're
  watching see an Xbox one: sticks, triggers, buttons and, on a Windows PC, vibration.
- **Phones can be shared too.** Watch and control an Android phone from another phone, or from the desktop app: touch
  it directly, type, hear its sound. Its user starts it each time, and their own touches come first.
- **Per-app audio.** Choose which apps are streamed, so voice chat stays private and callers don't hear
  themselves.
- **Friends without IP addresses** (optional). Sign in to an identity server, add friends, and open their computers
  and phones, from a computer or a phone. The list is live: friends' computers appear and go within a moment of being
  turned on or off. Devices find each other through UDP hole punching and video never passes through the server.
  A recovery code gets you back in if you forget your password, with no email address needed.
- **Full control when you allow it.** System shortcuts, admin windows, UAC prompts, the lock screen and
  Ctrl+Alt+Del, each of which the host can turn off. Each viewer's keyboard, mouse and controller can be switched off on
  their own, at any time, from the viewer's menu.
- **One list of computers.** Yours, your friends' and this one (sign in to the same account and your devices list each other), each with everything it can do in its right-click
  menu. Anything dangerous or permanent asks "Are you sure?" first.
- **Know when you're being watched** (optional). A coloured border around each screen someone is watching,
  that viewers don't see.
- **Runs in the tray.** Close the window and the computer stays shared; right-click the tray icon to quit.
- **Shared clipboard and file transfer.** Copy on one computer or phone and paste on the other: text, images and files.
  Copied files can be pasted in Explorer or saved from the app, with progress, on Windows, macOS and Linux
  alike. Both ways by default; the host can limit it to one way or turn it off.

Windows is the main platform and the only one tested so far. macOS and Linux (X11 and Wayland) build and have
their own capture, input and audio backends, but haven't been run on real machines yet.

## Screenshots

<table>
  <tr>
    <td align="center" width="50%"><img src="docs/screenshots/computers.png" alt="The Computers tab: this PC, computers added by address, a phone on the same account, and a friend's computer, each with its state"><br><sub><b>Computers</b>: this PC, your computers and your friends', in one list</sub></td>
    <td align="center" width="50%"><img src="docs/screenshots/thispc.png" alt="This PC with someone watching, and their menu: keyboard, mouse, controller and disconnect"><br><sub><b>Who's watching</b>: turn off their keyboard or mouse, or disconnect them</sub></td>
  </tr>
  <tr>
    <td align="center"><img src="docs/screenshots/stream.png" alt="Stream settings: frame rate, bitrate, codec and encoder"><br><sub><b>Settings › Sharing</b>: changes apply while people watch</sub></td>
    <td align="center"><img src="docs/screenshots/audio.png" alt="Audio settings: a tick for each app that's streamed"><br><sub><b>Audio</b>: choose which apps are streamed</sub></td>
  </tr>
  <tr>
    <td align="center"><img src="docs/screenshots/access.png" alt="Access settings, trusted devices, the system helper and the clipboard"><br><sub><b>Settings › Access</b>: what viewers can reach, trusted devices, and the shared clipboard</sub></td>
    <td align="center"><img src="docs/screenshots/border.png" alt="The sharing border settings: colour, thickness, opacity and a preview"><br><sub><b>Sharing border</b>: a frame around screens people are watching</sub></td>
  </tr>
  <tr>
    <td align="center" valign="middle"><img src="docs/screenshots/request.png" alt="A connection request notification with Allow and Deny"><br><sub><b>Connection request</b>: appears in the corner of the screen, above games</sub></td>
    <td align="center" valign="middle"><img src="docs/screenshots/tray.png" alt="The setting that keeps the app running in the notification area"><br><sub><b>Settings › This app</b>: keep sharing from the tray when the window is closed</sub></td>
  </tr>
  <tr>
    <td align="center" valign="middle"><img src="docs/screenshots/input.png" alt="Input settings: when the host's mouse takes over, and smoothing viewers' mouse movement"><br><sub><b>Mouse and keyboard</b>: your mouse wins, and viewers' movement can be smoothed</sub></td>
    <td align="center" valign="middle"><img src="docs/screenshots/files.png" alt="A card offering files a viewer copied, with Save to Downloads"><br><sub><b>Files from a viewer</b>: save what the other computer copied, with progress</sub></td>
  </tr>
  <tr>
    <td align="center" valign="middle"><img src="docs/screenshots/controllers.png" alt="The Controllers settings, saying that a driver is needed, with a button to get it"><br><sub><b>Settings › Sharing</b>: whether viewers' controllers work on this PC</sub></td>
    <td align="center" valign="middle"><img src="docs/screenshots/phone-controller.png" width="300" alt="A computer's menu on the phone, saying that the phone's controller is connected to it as an Xbox controller"><br><sub><b>Android app</b>: the phone's controller, connected to the computer</sub></td>
  </tr>
  <tr>
    <td align="center" valign="middle"><img src="docs/screenshots/trust.png" alt="A phone asking to be trusted, with the code to compare"><br><sub><b>Trusting a device</b>: compare the code with the one on its screen</sub></td>
    <td align="center" valign="middle"><img src="docs/screenshots/phone-pair.png" width="300" alt="The Android app showing the same code"><br><sub><b>Android app</b>: the same code, on the phone</sub></td>
  </tr>
  <tr>
    <td align="center" valign="middle"><img src="docs/screenshots/phone-view.png" width="300" alt="A computer's screen on the phone, with a floating button and its open menu: each screen, keyboard, keys, sending files, volume, game mode, picture, power and displays"><br><sub><b>Android app</b>: a computer's screen, with the floating button's menu open (a test picture here)</sub></td>
    <td align="center" valign="middle"><img src="docs/screenshots/phone-typing.png" width="300" alt="Typing on a computer with the phone's keyboard, under its screen"><br><sub><b>Android app</b>: typing with the phone's own keyboard</sub></td>
  </tr>
  <tr>
    <td align="center" valign="middle"><img src="docs/screenshots/phone-text-box.png" width="300" alt="A text box above the phone's keyboard with buttons to paste and send, under the computer's screen"><br><sub><b>Android app</b>: write or paste first, then send it all</sub></td>
    <td align="center" valign="middle"><img src="docs/screenshots/phone-friends.png" width="300" alt="The phone's list: this phone, a computer added by address, another on the same account, and a friend's computer"><br><sub><b>Android app</b>: the same list, with your other devices and what your friends share</sub></td>
  </tr>
  <tr>
    <td align="center" valign="middle"><img src="docs/screenshots/phone-account.png" width="300" alt="The Account page: server, username, password, Sign in, Create account and Forgot password"><br><sub><b>Android app › Settings › Account</b>: signing in to an identity server</sub></td>
    <td align="center" valign="middle"><img src="docs/screenshots/phone-request.png" width="300" alt="A friend asking to connect to this phone, with Allow, Always trust and Deny"><br><sub><b>A friend asks</b>: the phone says who they are, and its user decides</sub></td>
  </tr>
  <tr>
    <td align="center" valign="middle"><img src="docs/screenshots/account.png" alt="A new recovery code, with buttons to copy it, save it, or say it's been kept"><br><sub><b>Settings › Account</b>: a recovery code, shown once, for if you forget your password</sub></td>
    <td align="center" valign="middle"><img src="docs/screenshots/phone-control.png" width="300" alt="The steps to let viewers control the phone, and what to do when Android denies access"><br><sub><b>Sharing a phone</b>: how to let viewers touch and type</sub></td>
  </tr>
  <tr>
    <td align="center" valign="middle"><img src="docs/screenshots/phone-share.png" width="300" alt="This phone, shared, with its address, someone watching and a Stop sharing button"><br><sub><b>Sharing a phone</b>: its address, and who's watching</sub></td>
    <td align="center" valign="middle"><img src="docs/screenshots/phone-on-phone.png" width="300" alt="A phone's screen on another phone, with the menu open: Back, Home, Recent apps, Notifications, keyboard, sound and lock"><br><sub><b>A phone on a phone</b>: only what a phone can do is in the menu</sub></td>
  </tr>
  <tr>
    <td align="center" valign="middle"><img src="docs/screenshots/phone-files.png" width="300" alt="Files copied on a computer, offered on the phone with Save to Downloads"><br><sub><b>Android app</b>: files copied on the computer, to save on the phone</sub></td>
    <td align="center" valign="middle"><img src="docs/screenshots/phone-readings.png" width="300" alt="Speed readings over a computer's screen on the phone: frame rate, bitrate, round trip, latency and repairs"><br><sub><b>Android app</b>: the speed readings</sub></td>
  </tr>
  <tr>
    <td align="center" valign="middle"><img src="docs/screenshots/phone-settings.png" width="300" alt="Settings for sharing a phone: frame rate, picture quality, video format, when viewers' touches wait, what they can copy to it and sound"><br><sub><b>Android app › Settings</b>: how this phone is shared</sub></td>
    <td align="center" valign="middle"><img src="docs/screenshots/phone-app.png" width="300" alt="The This app page: the phone's name, viewing settings and updates"><br><sub><b>Android app › Settings › This app</b>: its name, viewing, and updates</sub></td>
  </tr>
  <tr>
    <td align="center" valign="middle"><img src="docs/screenshots/phone-paste.png" width="300" alt="The menu of the password box, with Cut, Copy, Paste and Select all"><br><sub><b>Android app</b>: hold a finger on any text box to paste</sub></td>
    <td align="center" valign="middle"><img src="docs/screenshots/phone-password.png" width="300" alt="A password shown in plain text while the eye at the end of its box is held"><br><sub><b>Any password box</b>: hold the eye to see what's in it</sub></td>
  </tr>
  <tr>
    <td align="center" valign="middle"><img src="docs/screenshots/phone-update.png" width="300" alt="A card saying that a new version is ready to install, with Update, What's new and Later"><br><sub><b>Android app</b>: updating itself</sub></td>
    <td align="center" valign="middle"><img src="docs/screenshots/phone-offline.png" width="300" alt="The phone's list with a note on top that there's no internet connection"><br><sub><b>Android app</b>: without a connection, it says so and carries on by itself</sub></td>
  </tr>
  <tr>
    <td align="center" valign="middle" colspan="2"><img src="docs/screenshots/phone-on-pc.png" alt="A phone's screen in a viewer window on a PC, with the menu open"><br><sub><b>A phone on a PC</b>: the same viewer window</sub></td>
  </tr>
  <tr>
    <td align="center" valign="middle"><img src="docs/screenshots/controls.png" alt="A computer's right-click menu with Power open, and turning it off"><br><sub><b>A computer's menu</b>: power and displays of one of yours that trusts this PC</sub></td>
    <td align="center" valign="middle"><img src="docs/screenshots/phone-confirm.png" width="300" alt="The Android app asking whether to restart a computer, with Yes and No"><br><sub><b>Android app</b>: every action asks first</sub></td>
  </tr>
  <tr>
    <td align="center" valign="middle"><img src="docs/screenshots/friend-power.png" alt="A friend's computer's menu with Power open, and putting it to sleep"><br><sub><b>A friend's computer</b>: the same menu, through the identity server</sub></td>
    <td align="center" valign="middle"><img src="docs/screenshots/phone-friend-power.png" width="300" alt="The Power menu of a friend's computer on the phone: sleep, lock, restart and turn off"><br><sub><b>Android app</b>: a friend's computer that trusts this phone</sub></td>
  </tr>
  <tr>
    <td align="center" valign="middle"><img src="docs/screenshots/confirm.png" alt="Are you sure? Turn off Office laptop, with Yes and No"><br><sub><b>Are you sure?</b>: dangerous and permanent actions ask first</sub></td>
    <td align="center" valign="middle"><img src="docs/screenshots/phone.png" width="300" alt="A computer's menu on the phone with Power open: sleep, lock, restart, turn off and wake up"><br><sub><b>Android app</b>: power and displays, without connecting to the screen</sub></td>
  </tr>
</table>

## Contents

- [Screenshots](#screenshots)
- [Install](#install)
- [Using the app](#using-the-app)
- [Viewer windows](#viewer-windows)
- [Over the internet: mouse and video](#over-the-internet-mouse-and-video)
- [Audio](#audio)
- [Access: shortcuts, admin windows, UAC prompts, lock screen](#access-shortcuts-admin-windows-uac-prompts-lock-screen)
- [Trusted devices](#trusted-devices)
- [Power and displays](#power-and-displays)
- [Android app](#android-app)
- [Controllers](#controllers)
- [Sharing a phone](#sharing-a-phone)
- [Clipboard](#clipboard)
- [Friends and the identity server](#friends-and-the-identity-server)
- [Command line](#command-line)
- [Scripting the app window](#scripting-the-app-window)
- [How it works](#how-it-works)
- [Building](#building)
- [Project layout](#project-layout)
- [Status](#status)
- [License](#license)

## Install

Download the latest release from the
[Releases page](https://github.com/KieranDevvs/Odins-Mirror/releases/latest).

**Windows:** run `Odins-Mirror-Setup-windows-x86_64.exe`. It installs for your user only, into
`%LOCALAPPDATA%\Programs\Odin's Mirror`, with no administrator rights needed. You choose Start menu and
desktop shortcuts, starting when you sign in, and the [system helper](#access-shortcuts-admin-windows-uac-prompts-lock-screen),
which asks for administrator permission once. The program isn't code-signed yet, so SmartScreen may warn about an
unrecognised app: choose **More info**, then **Run anyway**.

**Linux and macOS** (built automatically, not yet tested on real machines): download
`odins-mirror-linux-x86_64` or `odins-mirror-macos-aarch64`, then run it with `install`:

```sh
chmod +x odins-mirror-linux-x86_64 && ./odins-mirror-linux-x86_64 install
```

On Linux this installs to `~/.local/share/odins-mirror`, links `~/.local/bin/odins-mirror` and adds a menu
entry; on macOS it creates `~/Applications/Odin's Mirror.app`.

**Android** (8.0 or later, arm64): download `Odins-Mirror-Android.apk` on the phone and open it. It isn't from a store,
so Android asks you to allow installing from your browser first. The app says when there's a new version and opens its
page; install that over the old one. See [Android app](#android-app).

**Updates.** The installed app checks for a new release when it starts and every few hours (Settings > This app
turns this off, or checks now). When there's one, a card offers **Update and restart**: it downloads the new
version, checks it against the SHA-256 published with the release, replaces itself and restarts. Anyone
watching has to reconnect. Copies that aren't installed (for example a build of your own) never update
themselves. After an update, the app offers to update the system helper too, since it only works with the
same version.

**Uninstall** from Windows' Settings > Apps > Installed apps, or Settings > This app > Uninstall in the app. It
removes the program, shortcuts and the system helper, and can delete your settings too. From a terminal:
`odins-mirror uninstall`.

## Using the app

Double-click `odins-mirror.exe` (or run it with no arguments). It's a single file with nothing to install. The
computer is shared for as long as the app is running: there's no start button and no password, because nobody
gets in unless you let them.

Closing the window leaves the app running in the notification area (tray), still shared, with viewers still
connected and connection requests still popping up in the corner. Click the tray icon to open the window again,
or right-click it and choose **Quit** to stop. Starting the app again also opens the running one. With nobody
connected, it does next to nothing there: it only checks on your other computers while the window is open. To have closing
the window quit instead, untick Settings › This app › **Keep running in the notification area**.

| Tab | What it's for |
|---|---|
| **Computers** | Every computer in one list: this PC with who's watching it, the ones you've added, and each friend's. Double-click one to open it, and right-click it for everything else. |
| **Settings** | **Sharing** (frame rate, bitrate, codec, encoder, audio, when your mouse takes over, smoothing viewers' mouse, the sharing border), **Access** (what viewers can reach, trusted devices, the system helper, the clipboard, port and router forwarding), **This app** (your name, tearing, smooth video, shortcuts, the tray, updates) and **Account** (signing in to an identity server, your password and recovery code). |

- **Adding a computer.** Type its address, or a friend's username, and choose from **Add**: connect to it, ask it to
  [trust this PC](#trusted-devices), or send a friend request. Computers you've connected to stay in the list.
- **Menus.** Right-click a row for its menu (Shift+F10 works too, and the arrow keys, Enter and Esc inside it). This
  PC's has its addresses, **Copy invite** to send to someone, and its trusted devices. A computer's opens or closes
  its viewer, controls its [power and displays](#power-and-displays), renames or forgets it. A friend's is on the
  heading with their name. Turning off, restarting, forgetting, revoking and the like ask **Yes** or **No** first.
- **The same computer twice.** A friend's computer you've also added by address becomes one row, once both ways in
  have shown the same fingerprint.
- **Keyboard, mouse and controller per viewer.** People watching are listed under this PC. Each one's menu has **Keyboard**,
  **Mouse** and **Controller**, all ticked when they connect, and **Disconnect**. Untick one to take that away from them; anything they
  were holding down is let go, and their overlay says what you've turned off. Ctrl+Alt+Del goes with the
  keyboard. Mouse movement made while it's off is ignored, so the pointer doesn't jump when you give it back.
- **Connection requests** appear at the top of the app and, when it isn't in front, as a notification in the
  bottom-right corner of the screen, above games and other windows, without taking focus. It stays on top of other
  always-on-top windows too, on whichever virtual desktop you're using. Only what Windows itself keeps above every
  app covers it: the lock screen, UAC prompts, the Start menu, and games in exclusive fullscreen (borderless is fine). Requests that aren't
  answered are declined after 60 seconds.
- **Settings apply straight away**, even while people watch. A bitrate change is instant; frame rate, encoder
  and codec changes restart the stream, which shows as a brief pause. Only a new port waits until nobody is
  watching.
- **Known computers.** The first connection to a host remembers its fingerprint. From then on, a different
  machine answering at that address is refused until you choose **Trust new identity**.
- **Over the internet.** The app asks your router to forward its UDP port (UPnP, or PCP and NAT-PMP) while it runs, and shows the
  public address to share. If your router is behind your ISP's own NAT, it warns you; friends can still connect
  through the identity server.

Settings live in the config folder (`%APPDATA%\odins-mirror` on Windows): `host.toml` for sharing, `client.toml`
for viewing and recent computers. Logs are in `logs\` there when the app runs without a terminal.

If the app ever crashes, the reason is in that log and in the Windows event log: Event Viewer, **Windows Logs ›
Application**, source **Odin's Mirror** (or **Application Error**, for crashes Windows catches itself). Installing the
[system helper](#access-shortcuts-admin-windows-uac-prompts-lock-screen) registers that source; without it, Event
Viewer says it can't find a description and shows the reason below that.

If the graphics driver restarts, the app's window closes and opens again, and viewer windows stay open and connected,
with the picture back a moment later.

## Viewer windows

Each connection opens its own window and process, so one crashing never affects sharing or other viewers.

| Shortcut | Does |
|---|---|
| **Ctrl+Alt+O** | Overlay: a panel with the frame rate, bitrate, round trip and latency, video hitches and how your mouse is reaching the host, and its [menu](#viewer-menu). Drag the panel by its title bar. |
| **Ctrl+Alt+1…9** | Watch that monitor. Each viewer can watch a different one, and stays on it if the host's monitors change. |
| **Ctrl+Alt+G** | Game mode: captures the cursor and sends relative mouse movement, for first-person games. It switches on by itself when a game on the host takes the mouse, and off when the game shows its pointer again; Ctrl+Alt+G turns it off (or on) yourself. |
| **Ctrl+Alt+End** | Ctrl+Alt+Del on the host (if allowed). |

<a id="viewer-menu"></a>
**The menu** opens with the overlay; right-click the panel to get it back. It has each **Screen**, the volume and
**Mute**, **Game mode**, **Picture** (smooth video, tearing), the computer's [**Power** and **Displays**](#power-and-displays)
if it trusts this PC, **Send Ctrl+Alt+Del** and **Disconnect**. Keys you press while it's open aren't sent to the
host.

**Allow tearing** (Settings › This app, or the overlay's menu) shows each frame the moment it arrives instead of at the
next screen refresh: the lowest latency, at the cost of a visible seam in fast motion.

**Smooth video** (Settings › This app, or the overlay's menu) does the opposite trade: frames are shown evenly spaced, at
the stream's frame rate, instead of the moment each arrives, so an uneven internet connection doesn't make
motion judder. It holds at most a frame or two (older ones are skipped if more pile up), for about one frame of
extra delay.

**It remembers how you left each computer.** Mute one, disconnect, and it's still muted when you come back; the
same goes for the volume, which screen you were on, and smooth video and tearing if you changed them in the viewer.
It goes by the computer's own identity, so it's the same whether you connect by address or through a friend. Forgetting
a computer forgets this too. To start afresh every time, untick **Remember how I leave each computer's viewer** in
Settings › This app (`--no-remember` on the command line).

<p align="center"><img src="docs/screenshots/viewer-settings.png" alt="Viewer window settings: your name, system shortcuts, tearing, smooth video, and remembering how each computer's viewer was left"></p>

**Copy-protected video** (Netflix, ITVX and other DRM streams played with hardware decoding) shows as a black box
to viewers, as it does in every screen-capture app: Windows keeps protected video out of all capture paths.

## Over the internet: mouse and video

On a home network almost nothing is lost or delayed, so any way of sending the mouse and picture feels fine.
Over the internet packets get lost and arrive unevenly, and that is what makes a remote mouse feel heavy,
sticky or jumpy, and the picture stutter. Odin's Mirror is built for that.

### Mouse

- **Movement never waits for a lost packet.** The viewer sends where the mouse is as running totals (relative
  counts in game mode, the position otherwise) in QUIC datagrams, at most once a millisecond. A lost update
  costs nothing: the next one carries everything, and the host moves by the difference. When the mouse stops,
  the last update is sent again a few times, so the host always ends up where your mouse did. (Before, every
  movement went on one ordered stream, and one lost packet held all of the movement behind it until it was
  resent, a round trip or more, then delivered it at once.)
- **The pointer is drawn on your side** (Windows hosts). A pointer drawn into the video trails your hand by the
  whole round trip: to the host, captured, encoded, back, decoded, shown. Instead the host sends its pointer's
  image (each one once) and the viewer's own cursor takes it, at the size the stream is drawn, so it moves the
  moment your mouse does. The video leaves the pointer out, except while the person at the host is using their
  own mouse, so you can watch them.
- **Game mode switches itself on.** When a game on the host takes the mouse (its pointer is hidden and confined,
  or the game fills the screen), the viewer goes into game mode while your mouse is over its window, and back
  out when the game shows its pointer again, with your cursor where the host's pointer is. Clicking into the
  window takes the mouse again after you've switched away. Ctrl+Alt+G overrides it until the game next shows
  its pointer. (Windows hiding the pointer while you type doesn't count.)
- **Clicks land where you clicked.** Clicks and wheel turns go reliably and carry where the mouse was; any
  movement sent after a click waits on the host until the click has arrived.
- **Game mode reads the mouse straight from the device** (Windows Raw Input on a thread of its own), so movement
  goes out the moment it happens instead of when the window next draws a frame.
- **The host doesn't slow its own mouse down to watch it.** On Windows it tells its user's mouse apart from
  viewers' with Raw Input rather than a low-level hook, which every mouse event on the host would otherwise
  pass through. With the system helper, the agent no longer looks up the active desktop for every event.
- **Smoothing, if you want it** (Settings › Sharing, off by default). The network delivers updates in bunches when
  it's uneven, so a game sees the aim jump and pause. With **Smooth viewers' mouse movement** the host replays
  each update at the time it was sent plus a small, fixed delay (the quickest delivery lately, plus about twice
  the jitter, between 1 and 12 ms), so movement comes out as evenly as you made it. Clicks still go at once, after
  the movement before them.

### Video

- **Repair data instead of waiting for resends.** Each frame still goes whole on its own QUIC stream, and with it
  the host sends Reed-Solomon recovery data as datagrams (a tenth more, at least two pieces a frame). The
  viewer reads the stream out of order and rebuilds the frame as soon as what has arrived plus the recovery
  data is enough, instead of waiting a round trip or more for lost packets to be resent while every later frame
  waits behind it. It then tells the host it has the frame, which stops the resends. Repair data is only sent
  while datagrams aren't queueing, and is left off frames over 4 MB.
- **Random loss isn't mistaken for a slow link.** Standard congestion control (Cubic) halves its sending rate for
  every lost packet, as if a router queue had overflowed. Across the internet and on Wi-Fi packets are also
  lost at random, with no queue anywhere: 1-3% random loss on a fast link used to push the host's bitrate down
  to its 1.5 Mbit/s floor. A loss now only counts when the round trip has risen too (data really is queueing).
- **Queueing is caught sooner.** The host skips frames once they're 80 ms past the connection's normal delay
  (was 120 ms), so a congested link shows a brief skip instead of building up lag.
- **Smooth video, if you want it.** Off by default (it costs about a frame of delay): the viewer shows frames
  evenly spaced instead of as they arrive, so jitter doesn't show as uneven motion (see
  [Viewer windows](#viewer-windows)).

Over a test link with a 40 ms round trip, 6 ms of jitter and 1% loss each way (30 fps), video hitches went from
about 22 to under 4 every 5 seconds, and capture-to-display latency from 85 to 69 ms (64 ms with no loss).

### Seeing it, and trying it

The overlay (Ctrl+Alt+O) shows, over the last few seconds:

- how long your mouse movements take to reach the host, and **mouse hold-ups**: movements that arrived 25 ms or
  more later than their spacing when sent (lost packets, a queue), with the worst one;
- **video hitches**: frames that arrived 40 ms or more later than their spacing when captured, and how many
  frames were rebuilt from repair data.

To try a bad connection on purpose, `crates/om-net/examples/throttle.rs` relays a viewer's traffic with a
bandwidth limit, delay, jitter (`--jitter <ms>`) and random loss (`--loss <percent>`), in both directions
(`--up <kbit/s>` limits the viewer's upload too). `ODINS_MIRROR_NO_FEC=1` on the host leaves out the repair
data, to compare.

## Audio

Settings › Sharing picks what audio is streamed: **New apps are Streamed** (everything except the apps you make private,
for example voice chat) or **New apps are Private** (only the apps you choose). Each app making sound is listed
with a Streamed / Private switch; apps that aren't running can be added by name. Odin's Mirror never captures
itself, including a viewer on the same PC, so the stream can't echo.

Audio is 48 kHz Opus in 10 ms packets over QUIC datagrams, with a jitter buffer of about 30 ms on the viewer and
Opus concealment for lost packets. The quality slider sets the Opus bitrate (64–320 kbit/s).

| OS | How individual apps are captured |
|---|---|
| Windows 10 2004+ | WASAPI process loopback, one stream per app, mixed |
| Linux (PipeWire) | `pw-dump` to find app streams, one `pw-record` each, mixed (needs PipeWire's tools) |
| macOS 13+ | ScreenCaptureKit with an app filter (needs Screen Recording permission) |

## Access: shortcuts, admin windows, UAC prompts, lock screen

Settings › Access decides what people you let in can do beyond ordinary windows. **Everything** is allowed by
default; untick it to choose:

- **System shortcuts**: the Windows key, Alt+Tab, Alt+Esc, Ctrl+Esc, Ctrl+Shift+Esc, Alt+F4 and Windows-key
  combinations pressed in a viewer go to the host. The viewer takes them with a keyboard hook while it's in
  front; the host drops them when this is off. Viewers can keep them local in Settings › This app.
  No key stays held by mistake: when the viewer stops being in front (or a UAC prompt or the lock screen takes
  the keyboard), everything it had down is let go, and the host lets go again if Windows ignored a release.
- **Programs running as administrator** (Task Manager, installers).
- **UAC prompts and the lock screen.**
- **Ctrl+Alt+Del**, which no program can catch, so viewers press Ctrl+Alt+End or use the overlay's menu.

Windows only lets SYSTEM reach the last three, so they need the **system helper**: Settings › Access › Install
(one administrator prompt), or `odins-mirror service install` in an elevated terminal. It copies the program to
`Program Files\Odins Mirror` and installs a service that keeps a small agent running as SYSTEM in your session.
The agent injects input on whichever desktop is active and captures the UAC prompt or lock screen for the
stream; the service sends Ctrl+Alt+Del. Only Odin's Mirror itself can talk to the helper: releases are signed
(see [Releasing](#releasing)) and the helper accepts any signed release, so updating the app keeps it working.
It only asks to be reinstalled when the helper itself changes, or for development builds, which must be the
exact same file. `odins-mirror service check` shows whether it's reachable and answering, and
`odins-mirror service uninstall` removes it.

### Trusted devices

A trusted device connects without anyone being asked, with full access, and can put this PC to sleep, turn it off
or switch its displays at any time. It's meant for your own devices, and for friends' computers whose owners
trust you with them.

**To trust one**, pair from the [Android app](#android-app), or from another computer with **Ask it to trust this PC** in
its **Add** menu (or just connect from it as usual). For a friend's computer, or another of your own on your
account, it's **Ask to be trusted** in the computer's menu, with no address needed. The
request in the app window has **Always trust...**, which shows a code. Check that the device shows the same one,
then choose **Codes match, trust it**. **To stop**, use **Revoke** in Settings › Access › Trusted devices, or in
this PC's menu: it
takes effect at once, and cuts the device off if it's connected.

How it's kept safe:

- **Only the host decides.** The list is on the host (`trusted.toml` in the config folder), and nothing a device
  sends can add to it. A device can only ask. Devices hold no password or token, so there's none to steal from a
  message or guess.
- **A device is its key.** Each one makes its own private key, which never leaves it, and signs every connection's
  TLS 1.3 handshake with it. The host knows it by its certificate's SHA-256 fingerprint. The fingerprint is
  public, but copying it, or the certificate, is no use without the key. Names and addresses count for nothing.
- **The code catches interception.** It's made from that one connection's secrets, so someone relaying between
  the two devices would show a different code on each side.
- **A viewer can't trust themselves.** Trust can't be given while any viewer has the keyboard or mouse, nor from
  the corner notification, only in the app window (or the terminal, for `host --headless`).
- **Checked every time**, including again before each command. If the list is damaged, nobody is trusted.
- **The device checks the host too.** Commands only ever go to the computer it paired with, whatever answers at
  that address. For a friend's computer that isn't saved on your list, the identity server says which key to expect.

What it can't protect against: someone using your unlocked phone, or who has copied its key off it, is you until
you revoke it. And anyone you give full keyboard and mouse control can do whatever you can on the PC, including
editing its files. Trust devices you control, and revoke the ones you lose.

### Power and displays

A device you've [trusted](#trusted-devices) can do these to the computer without opening its screen, so it's quick and
nobody there sees a viewer. In the desktop app they're in the computer's right-click menu, under **Power** and **Displays**, and in a
[viewer's menu](#viewer-menu);
in the Android app, in the menu you get by holding a finger on the computer:

- **Sleep**, **Lock**, **Turn off** and **Restart**. The last two can force programs with unsaved work to close.
- **Displays**: first only, second only, extend or duplicate (as Win+P does), or **Screens off**.
- **Wake up** when it doesn't answer, by Wake-on-LAN. That works on the same network, if it's turned on in the
  computer's firmware and network adapter settings.

Everything but waking asks you to confirm first, and a double click or tap doesn't count as a yes.

**Through the identity server** these work as well, for [friends' computers and your own](#friends-and-the-identity-server)
that say **On**: no address or port forwarding needed. The computer has to trust your device first: choose **Ask to be
trusted** in its menu (on a phone, **Ask it to trust this phone**), and someone there compares the codes and says yes,
once. Being friends, or on the same account, isn't enough by itself. A computer you've saved with an address that
doesn't work from where you are is reached this way too.
Only the device you command from needs 1.8.0 or later. Once a computer sleeps or is off it can't be reached
through the server, so waking it still takes a device on its own network.

### Android app

For your computers and [phones](#sharing-a-phone), and your friends', in Rust like the rest, with the same look and
the same list as the desktop app. Tap one to open it; if it doesn't trust your phone, someone there is asked to let
you in. Hold a finger on it for its menu: its [power and displays](#power-and-displays) (without connecting to
its screen), renaming, and forgetting it. Tapping one that's off opens the menu too, for **Wake up**.

**Friends.** Sign in to an [identity server](#friends-and-the-identity-server) on Settings › Account, or create an
account there; **Forgot password?**, changing it and the [recovery code](#forgotten-passwords) are there too. What your friends share is then in the list, under their names, and they can ask to connect to
your phone while you [share it](#sharing-a-phone). Type a username in the box on top and choose
**Send a friend request** from **Add**; requests to you appear in the list. Hold a finger on a friend's name to
remove them.

**Without a connection** the app opens as usual and says so on top of the list: that the phone has no internet
connection, or that the identity server can't be reached. It connects again by itself. To save the battery it only stays
connected to the identity server while it's on screen or the phone is shared.

**Text boxes.** Hold a finger on one for **Cut**, **Copy**, **Paste** and **Select all**; tapping an empty one a second
time opens the same menu. Passwords can be pasted, but not copied. On the desktop it's a right-click.

**Passwords** show as dots. Hold the eye at the end of the box to see what's in it; let go and it's hidden again. The
desktop app has it too.

**Opening a computer** shows the computer's screen and works its mouse and keyboard, decoding the video with the
phone's own hardware:

| Do this | On the computer |
|---|---|
| Drag a finger | Moves the pointer, as on a trackpad |
| Tap | Clicks |
| Tap, then drag | Drags |
| Hold a finger still, or tap with two | Right-clicks; the phone buzzes when a hold does. In games only the two-finger tap does, as a finger rests there between moves |
| Drag two fingers | Scrolls |
| Pinch | Zooms the picture, up to 8 times; it follows the pointer. Works from the middle of a scroll too |

Everything else is behind a round button floating over the picture. Drag it anywhere out of the way (it's remembered),
and tap it to open its menu: each **Screen**; the phone's **Keyboard**; **Keyboard with a text box** (below); **Keys** it doesn't have (Esc, Ctrl, Alt, Win,
arrows, F1 to F12), which stay up to use along with the picture; **Send files** ([copying](#clipboard)); **Sound** and its volume, up to 150%;
**Game mode**; **Picture**, with **Whole screen** to undo zooming, **Speed readings** and **Smooth video**;
the computer's **Power** and **Displays**; **Send Ctrl+Alt+Del**; and **Disconnect**. Android's back
gesture opens and closes the menu too, so a swipe near the edge doesn't end the session. Ctrl, Alt, Shift and Win stay
down for the next key, so Ctrl and then C copies; the button has a green ring meanwhile, and an amber one when
someone at the computer is using it or has switched your keyboard or mouse off.

**Keyboard with a text box** puts a box above the phone's keyboard to write in first, or to paste into with the
clipboard button. Nothing goes to the computer until you press send; then it's all typed there key by key, about 300
characters a second. So it works in fields that don't let you paste, such as some password boxes. New lines and tabs
arrive as Enter and Tab, so check what a form does with them. The square stops it halfway and gives you back what
wasn't typed. It takes up to 20,000 characters at a time. The two buttons above the box swap to the plain
keyboard, which sends each key as you press it, and close the box.

Whoever is at the computer still has priority with the mouse, and can switch the phone's keyboard and mouse off, as
for any viewer. **Speed readings** shows the frame rate, bitrate, round trip, latency, hitches and repairs, as the
desktop viewer's overlay does. **Smooth video** is the [desktop's](#over-the-internet-mouse-and-video) too, and Settings › This app has it for every computer.
**Game mode** makes your finger turn the view in games. It comes on by itself when a game hides the pointer; switch it
on for one that doesn't. Tearing can't be allowed: Android always shows whole frames. The app remembers, for each
computer, its sound and volume, which screen you were watching, smooth video and whether the readings were up
(Settings has a switch for that). If a phone's
decoder gives no picture, the app tries another way of decoding by itself. The video stops while the app is in the
background, and comes back with it. The on-screen keyboard can only type what's on a US keyboard: letters like é and
signs like £ don't arrive. Pasted into the text box they do, except on a Linux host, which only takes what's on a US
keyboard.

[Install it](#install) from the Releases page, or [build it](#building). Type the
address shown under This PC on the computer's Computers tab and press **Add**: **Connect to it** asks someone there each
time, and **Ask it to trust this phone** compares codes once, as [above](#trusted-devices). The phone's own name is in Settings › This app. Both
need this version or later. From outside your home network, connect through a friend's account, use the computer's
public address with its port forwarded, or a VPN. Some mobile networks block the direct connection that
friends' devices make; Wi-Fi usually works then.

**Updates.** The app looks for a new release when it starts and every few hours, as the desktop app does (Settings ›
This app turns this off, or checks now). When there's one, a card offers **Update**: it downloads the new version,
checks it against the release's checksum and has Android install it, which also makes sure it's signed with the same
key. The first time, Android wants you to turn on **Allow from this source** for the app. From Android 12 on it then
usually installs without asking; older versions ask each time. The app has to close for it, and a notification opens
it again. Versions before 1.6.3 can't do this yet: install 1.6.3 or later over them by hand, once.

The phone's key is in the app's private storage, and left out of backups and phone-to-phone copies: a new phone has
to be paired itself.

### Controllers

Connect a controller to your phone, by Bluetooth or USB, and open a computer in the app: games there see an Xbox 360
controller. There's nothing to turn on. Both sticks, the triggers (as far as they're pulled), the D-pad and every
button go across, and up to four controllers at once. The menu behind the floating button says whether it's working,
and why if it isn't; the button gets an amber ring then.

| The computer | What it needs |
|---|---|
| Windows | [ViGEmBus](https://github.com/nefarius/ViGEmBus/releases/latest), a free driver, installed once. Settings › Sharing says whether it's there and has a button to get it. Vibration works |
| Linux | Nothing more than viewers' mouse and keyboard do (`packaging/linux/install.sh`). No vibration |
| macOS | Not possible: macOS only takes drivers approved by Apple |

Both ends need 1.7.0 or later. ViGEmBus works, but its makers no longer update it, and some online games'
anti-cheat may turn virtual controllers away.

The computer's own user can take the controller away from any viewer, in that viewer's menu. Unlike the mouse it isn't
paused while they use theirs, as the two don't get in each other's way. If the connection stalls, everything is let go
of after a second, and the controller is unplugged after five. While the app isn't in front, its buttons go to whatever is.

It only goes this way: a controller on a PC isn't passed on, and phones can't be given one, as Android doesn't let apps
do that.

### Sharing a phone

A phone can be watched and controlled as a computer can, from another phone or from the desktop app. On the phone,
tap **Share this phone**. Android asks each time whether to share the screen; nobody can start it from elsewhere.
Then add the address under **This phone** on the other device, as for a computer. Whoever isn't
[trusted](#trusted-devices) has to be let in on the phone, which shows a notification if you're in another app
(Android hides what it says while the screen is shared). Sharing carries on while you use other apps, until you
press **Stop sharing** in the app or its notification, or close the app.

**To let viewers touch and type**, press **Let viewers control it** once you're sharing. Android only lets you turn
this on yourself, so it takes you through the steps; until then viewers can only watch.

1. Open **Accessibility settings**, tap Odin's Mirror, turn it on and tap **Allow**.
2. If Android says **App was denied access** (it does that to apps from outside a store, and may grey it out: tap it
   anyway), close that and go back to the app. Choose **Android said access was denied**, then **App info**, tap the three dots in the
   top corner and choose **Allow restricted settings**. Then do step 1 again. The choice is only there once Android has
   denied access; on some phones it's at the bottom of that page.
3. If your phone has no such choice at all, a PC with Android's `adb` can allow it:
   `adb shell appops set io.github.kierandevvs.odinsmirror ACCESS_RESTRICTED_SETTINGS allow`

This is needed once, unless you uninstall the app. Your own touches come first: viewers' are paused until you've stopped for a moment. Tap someone watching to
switch their keyboard or mouse off, or to disconnect them.

| | On a shared phone |
|---|---|
| A finger, from another phone | Touches what's under it: tap, hold, swipe and drag. Two fingers still scroll and pinch to zoom, and a two-finger tap is Back |
| The mouse, from a PC | Click and drag as a finger. Right-click is Back, middle-click Home, the wheel scrolls |
| Keyboard | Types into the field that has the cursor, in your own keyboard's layout. Esc is Back, Win is Home, Alt+Tab is Recent apps |
| Menu | **Back**, **Home**, **Recent apps** and **Notifications**, in place of game mode |
| Sound | Every app that allows it, but those you leave out (Android 10 or later) |
| Clipboard | Text and pictures copied on a device that's watching go on the phone's clipboard, and files can be saved to Downloads (Android 10 or later). Not the other way: Android doesn't let apps in the background read what's copied |
| Lock | From the menu, for devices it trusts. Newer versions of Android then stop sharing |

What Android lets no app do isn't in a phone's menus: sleep, restart, turn off, wake up, displays, Ctrl+Alt+Del and
game mode. Password screens and apps that forbid screenshots show up black. On Android 12 and older, typing can
only change a field's text, without arrow keys or shortcuts.

**From another network**, your friends can ask to connect while the phone is shared and you're
[signed in](#friends-and-the-identity-server); the phone says which friend is asking. On Wi-Fi the app also asks the
router to forward its port (UPnP, or PCP and NAT-PMP). Hold a finger on This phone's name for its addresses, **Copy invite** and
**Sharing details**, which says whether friends can see it and how it's reached.

**Settings › Sharing** has the frame rate, picture quality, H.264 or H.265 video (H.265 looks better in the same data, but
not every phone can make it; those use H.264), how long after your own touches viewers' count again and whether their
typing waits too, whether viewers can copy text, pictures and files to it, sound, its quality and
which apps it comes from, the port, and router forwarding.

### Clipboard

Copy on one computer and paste on the other. Settings › Access › Clipboard decides which way it goes: **Both
ways** (the default), **This PC to viewers**, **Viewers to this PC** or **Off**, and whether copied files are
included. Changes reach people already watching straight away. Only new copies are shared, so connecting never
replaces anyone's clipboard.

- **Text** is sent as soon as it's copied (up to 1 MB).
- **Images** travel as PNG. Windows fetches them when something pastes them; macOS and Linux fetch them straight
  away and put them on the clipboard.
- **Files and folders** are listed when copied (folders with everything in them) and only sent when wanted, in
  either of two ways:
  - **Save from the app**, on every system: a window says who copied what, with **Save to Downloads**. It shows
    progress (speed and time left) and can be cancelled; folders keep their structure, and nothing is ever
    overwritten (a second copy becomes "name (2)"). The host sees it in the app window, a viewer in a framed
    window in the corner of the stream. On macOS and Linux this is how files arrive.
  - **Paste in Explorer** (Windows): the files arrive as a normal copy with Windows' own progress window,
    straight from the other computer, however big they are.

  The last few copies stay available, so copying something new doesn't break a save that's under way.

**On a phone** that's [viewing a computer](#android-app), text and pictures go both ways as you copy them. What you copy in other
apps is sent when you come back to the computer's screen, because Android only shows it to the app in front (and says
that Odin's Mirror read it). What was copied before you opened the computer stays on the phone. Files copied there appear as a card
under the picture, with **Save to Downloads** (Android 10 or later). To send files, use **Send files** in the floating button's menu and
choose them: on the computer they're pasted or saved as any others, while the phone stays connected.

Each fetch uses its own QUIC stream, so a big file never holds up the picture or input. The host refuses fetches
its settings don't allow, paths from the other computer can't reach outside the folder they're saved to, and
anything pasted from the other side isn't sent back. On macOS and Linux the clipboard is checked twice a second
for copies (X11, Wayland with the data-control protocol, and the macOS pasteboard); those builds compile in CI
but haven't been tried on real machines yet.

### Sharing border

Turn on **Show a border around screens people are watching** (Settings › Sharing, off by default) to get a
coloured frame around each monitor someone is watching, as a reminder that it can be seen. It appears when the
first person starts watching that screen and goes when the last one leaves; with nobody watching there's none.
Pick the colour (or type `#rrggbb`), thickness and opacity; changes show at once. The frame ignores clicks, never
takes focus and is left out of screen capture (Windows 10 2004 or later), so viewers don't see it in the stream.
It may not show over a game running in true exclusive fullscreen; most games today use borderless or
flip-model fullscreen, where it does.

## Friends and the identity server

Connecting by address always works on its own. Signing in to an identity server adds two things: your own devices
find each other, and you can add friends.

**Your own devices.** Sign in to the same account on each, and they're listed under **My computers** on all of them, with no
address needed: those you can connect to say **On**, and those that are on but not being shared (a phone, until you share it)
say **Not shared**. One you've also added by its address stays a single row, and is reached through your account when
that address doesn't work. Being on your account doesn't let a device in: the one you connect to still asks, saying **Your
account**, unless you've had it [trust](#trusted-devices) the other. The identity server has to be 1.6.3 or later for this; the
list says so if it isn't.

**Power and displays.** Once a computer on your account or a friend's [trusts](#trusted-devices) your device, you can also
put it to sleep, turn it off or switch its displays [from its menu](#power-and-displays).

**Friends.** Add people by
username (up to 100), and once they accept, each of you sees which of the other's computers and phones are shared and can connect
from the Computers tab, in the desktop app and the [Android app](#android-app) alike. Sign in on Settings › Account. You still approve every request; the prompt marks them as a verified friend.

**The list keeps itself up to date.** Computers appear when they're shared, and go when they're turned off, closed or put to
sleep. One that disappears without a word (its power or network cut) can stay listed for up to about a minute and a half; if
you open it before then, the app says within about 5 seconds that it went offline, and it goes from everyone's list. If the app
can't reach the server, it says that the list may be out of date, and it checks its connection when you come back to
it, when the PC wakes and when someone connects.

The server only introduces computers to each other:

1. Apps reach it over a WebSocket (`wss://<host>/v1`), so it can sit behind Cloudflare and never expose its own
   address. They try its IPv6 and IPv4 addresses side by side, so a network where one of the two is broken doesn't matter.
   Each app keeps one connection open, silent but for a tiny check every minute: a computer behind a home router can't be
   told that someone's connecting without one. News only goes to friends, and only when something they can see changes.
2. While signed in, each computer learns its public UDP address by asking a STUN server from its streaming
   socket (Cloudflare's, with Google's as a fallback).
3. When a friend or another device of yours connects, the server gives each side the other's addresses (public, IPv6
   and on the local network) and a one-time ticket. Addresses only ever go to friends who connect, and your own devices.
4. Both sides send packets to all of them at once, which opens both routers (UDP hole punching), and the first that
   answers is used. This works through most home routers, and IPv6 needs no address translation at all. If both are
   strict (symmetric NAT), router forwarding on either side fixes it: the app asks for it by itself with UPnP, PCP or
   NAT-PMP, whichever the router has turned on. There's no relay, so a few pairs of strict networks can't connect.

### Forgotten passwords

There's no email involved, so nothing to sign up for or pay for. Instead there are two ways back in, both under
**Forgot password?** on the sign-in page:

- **Your recovery code.** You get one when you create an account: 20 letters and digits, shown once, to copy, save to
  Downloads or write down. It works once, and you get a new one after using it. Accounts from before this can make
  one on Settings › Account, and the Computers tab reminds you until you do.
- **A reset code from whoever runs the server** (`odins-mirror-identity reset <username>`), for when the recovery
  code is gone too. It works once, for an hour. They never see your password.

Setting a new password either way signs out every other device and tells them why; your friends stay. **Change password**
on Settings › Account asks for the current one and signs out the others as well. Getting into your account doesn't get
anyone into your computers: those go by [trusted devices](#trusted-devices), and everyone else has to be let in.

The server only keeps hashes of the codes, limits wrong tries per IP address, and doesn't say whether a username exists.
Both the server and the app need a version with this: older apps still work with a newer server, without it.

### Running a server

`apps/om-identity` (binary `odins-mirror-identity`) is built for a tiny VM: one thread, everything in memory, one
database file, a 2.6 MB static Linux binary. Idle it uses about 1 MB of memory; with 2,000 connections, one for each
running app, about 29 MB and 0.4% of a CPU core. Passwords are hashed with Argon2id, only hashes of sign-in tokens are stored,
and sign-ins and new accounts are rate-limited per IP address.

```powershell
.\scripts\build-identity-linux.ps1      # static x86_64 Linux binary, built on Windows (needs LLVM)
```

Install it with [deploy/odins-mirror-identity.service](deploy/odins-mirror-identity.service) (the steps are at
the top of that file). It listens on `127.0.0.1:47900`; publish it with a Cloudflare Tunnel (free) pointing a
hostname at `http://localhost:47900`, and the VM needs no open inbound ports. Apps sign in with just the
hostname.

When someone has lost both their password and their recovery code, make sure it's really them, then run this on the
server and give them the code. It works while the server runs:

```sh
sudo odins-mirror-identity reset <username>      # add --data <folder> if it isn't /var/lib/odins-mirror-identity
```

To update, replace the binary and restart the service; the apps come back by themselves within a minute, not all at once. Older apps
work with a newer server and the other way round, but saying at once that a computer went offline, finding one that
reconnected, and trying several addresses need the server to be 1.9.0 or later. The first version with recovery codes changes the database's
format, and keeps the old one beside it as `identity.v1.db` in case you want to go back.

| Flag | Default | Meaning |
|---|---|---|
| `--bind` | `127.0.0.1:47900` | Address to listen on (plain `ws://`, behind the tunnel or a reverse proxy) |
| `--data` | `identity-data` | Database folder |
| `--trust-proxy` | off | Take client IPs from `CF-Connecting-IP` / `X-Forwarded-For` |
| `--no-register` | off | Stop new accounts being created |
| `--max-connections` | 5000 | Total connections |
| `--max-per-ip` | 20 | Connections from one IP address |
| `--min-cpu` | 0 (off) | Keep the machine at least this % busy with lowest-priority work, so cloud free tiers that stop idle VMs (Oracle: under 20%) don't stop it |

## Command line

The same exe works from a terminal:

```sh
odins-mirror                              # the app
odins-mirror host --headless              # share without a window; asks in the terminal before letting anyone in
odins-mirror connect 192.168.1.20:47800 --fingerprint <fingerprint>
odins-mirror connect --friend bob         # through the identity server
odins-mirror monitors                     # list monitors
odins-mirror account login <server> <user>   # also: register, recover, logout, friends, add, remove
odins-mirror service install              # system helper (see Access); also uninstall, status, check
```

`host` options override the saved settings for that run: `--encoder auto|nvenc|amf|qsv|vaapi|videotoolbox|software`,
`--codec h264|h265|av1`, `--fps`, `--bitrate` (kbit/s), `--capture auto|dxgi|xcap`, `--bind <ip:port>`,
`--cooldown-ms`, `--block-keyboard`. `connect` takes `--monitor N`, `--show-overlay`, `--no-remember`, `--allow-tearing`,
`--smooth-video` and
`--keep-system-keys`.

On Windows the exe is a GUI program: run from a terminal it prints there, but the prompt returns straight away.

## Scripting the app window

For testing, the app window can be driven by scripts. Start the app with `ODINS_MIRROR_AUTOMATION=1`; it then
listens on 127.0.0.1 for commands, guarded by a random token it writes to `<config dir>/automation.txt`. It's off
by default, since anything that can control the window can also let people in.

```sh
odins-mirror ui list                           # every widget: window, kind, label, value, position
odins-mirror ui click "Office laptop" --right   # its menu; --double opens it
odins-mirror ui hover Power                    # opens a submenu
odins-mirror ui click Settings --kind tab
odins-mirror ui wait-for Allow --in popup      # the connection-request notification
odins-mirror ui lose-gpu 2                     # in 2 s, as if the graphics driver restarted (`crash`: panic)
odins-mirror ui click Allow --in popup
odins-mirror ui type 192.168.1.20
odins-mirror ui key Enter
odins-mirror ui screenshot app.png
odins-mirror ui help
```

A viewer's overlay can be driven too, while it's open: use `<config dir>/viewer` as the config folder. Screenshots of
it have to be taken another way.

Commands become ordinary egui input for the window (never the real mouse or keyboard), so this works with the
window in the background, though not while it's minimised. In PowerShell, use `scripts\ui.ps1 <command>`, since
PowerShell doesn't wait for GUI programs. Set `ODINS_MIRROR_CONFIG_DIR` to run a separate test copy with its own
settings; the scripts use the same variable to find it. `ODINS_MIRROR_TEST_ADDRESS` shows another address in place of
the PC's own, for screenshots. `ODINS_MIRROR_TEST_OFFSCREEN=1` opens the copy's windows far off the desktop, without
taking the focus, so tests don't get in your way; they can still be driven and captured.
`ODINS_MIRROR_TEST_CLIPBOARD=<folder>` has the copy use a folder instead of your clipboard: what's put in its `copy`
folder counts as copied, and what the other side copies appears in `paste`.

## How it works

**Transport.** QUIC (quinn) with TLS 1.3 and a pinned, self-signed host certificate, Cubic congestion control that
ignores random loss,
one QUIC stream per video frame and per clipboard fetch, audio, mouse movement and video repair data in
datagrams. Both sides exchange a fixed-layout version frame first, so
any two versions can tell each other they're incompatible and say which side needs updating.

**Slow connections.** The bitrate setting is a maximum. For each viewer the host tracks which frames have been
acknowledged; when frames start queueing beyond the connection's normal delay, it skips frames rather than
building up lag, resumes from a keyframe and lowers the bitrate, then climbs back as the connection keeps up.
On an 8 Mbit/s link with a 30 Mbit/s setting (`crates/om-net/examples/throttle.rs`) that gives about 59 fps at
7 Mbit/s with no added delay.

**Video.** One capture-and-encode pipeline per monitor that someone is watching, shared by everyone watching it,
started on demand and stopped when the last viewer leaves. The host tells viewers the encoder's colour matrix,
since encoders don't label it reliably (NVENC uses BT.601, AMF BT.709); `crates/om-video/tests/color_roundtrip.rs`
checks this against every GPU encoder present.

**Input.** The host watches its own physical mouse and keyboard and tells them apart from injected input:

| OS | Watching the host's input | Injecting viewers' input | Telling them apart |
|---|---|---|---|
| Windows | Raw Input (`WH_MOUSE_LL` / `WH_KEYBOARD_LL` if that fails) | `SendInput` (or the SYSTEM agent) | injected input has no device (`dwExtraInfo` marker for hooks) |
| macOS | `CGEventTap` (listen-only) | `CGEventPost` | event source user data |
| Linux | evdev `/dev/input/event*` | uinput virtual devices | skip our own devices |

**Controllers.** Each update is a datagram with everything about one controller, sent when it changes and repeated a few
times, so a lost one is soon made up for. The host plugs in a virtual Xbox 360 controller: through ViGEmBus on Windows,
uinput on Linux. On Android, controllers' events are taken out of the window's input queue before the UI library reads
it (it would take the sticks for fingers).

**Look.** Both windows use a custom skinned control library, drawing
code on egui's painter (`crates/om-ui`, shared with the Android app): near-black surfaces, glossy controls with black
outlines, nested context menus, and a title bar with angled corner tabs, cut to shape with a window region on Windows. Text uses the
pixel font *EXE Pixel Perfect* by Gazbriel at 16 px, where each font pixel is exactly one screen pixel, so it
stays sharp.

## Building

The Windows build is a **single self-contained exe**: FFmpeg and the C runtime are linked in statically, so it
needs nothing but Windows (no DLLs, no Visual C++ redistributable).

FFmpeg is built once from source into `third_party/ffmpeg-static` (git-ignored); after that `cargo build` only
links it, so rebuilds take seconds (debug) to under a minute (release). One-time setup on Windows (Visual Studio
with the C++ tools, git and CMake):

1. Put these in `third_party/`:
   - `msys64`: portable [MSYS2](https://repo.msys2.org/distrib/x86_64/), then
     `msys64\usr\bin\bash -lc "pacman -Sy --needed make diffutils nasm pkgconf"`, and rename
     `msys64\usr\bin\link.exe` (it shadows MSVC's linker).
   - `src\ffmpeg-9.1` (the [release tarball](https://ffmpeg.org/releases/)), `src\nv-codec-headers`,
     `src\libvpl`, and `src\AMF` (only `amf/public/include` is needed).
   - `deps`: `make install PREFIX=…/deps` from nv-codec-headers, and the AMF headers copied to
     `deps\include\AMF`.
2. Run `scripts\build-ffmpeg-static.ps1` (a few minutes). It builds the oneVPL dispatcher and a trimmed,
   LGPL-only FFmpeg: NVENC, AMF and Quick Sync encoders and D3D11VA/DXVA2 decoders for H.264, HEVC and AV1, plus
   swscale.
3. `cargo build --release`

Other ways to build:
- **Shared FFmpeg DLLs:** point `FFMPEG_DIR` at an FFmpeg 9.x dev package and build with
  `--no-default-features --features ffmpeg`.
- **Linux:** install FFmpeg 9 dev packages (`libavcodec-dev libavformat-dev libavutil-dev libswscale-dev`), set
  `FFMPEG_DIR` (or remove the `[env]` line in `.cargo/config.toml` to use pkg-config), and build with
  `--no-default-features --features ffmpeg`. `packaging/linux/install.sh` installs the binary, desktop entry,
  icons and a udev rule, and adds you to the `input` group (log out and in afterwards).
- **macOS:** `brew install ffmpeg`, set `FFMPEG_DIR=$(brew --prefix ffmpeg)`, and build the same way. Grant
  *Accessibility* and *Screen Recording* permissions.

**The Android app** doesn't need FFmpeg or Gradle. With the Android SDK (build-tools, a platform, the NDK and its
CMake, which brings Ninja) and a JDK installed, from Git Bash, Linux or macOS:

```sh
rustup target add aarch64-linux-android
scripts/build-android.sh                  # dist/Odins-Mirror-Android.apk
```

It's signed with a throwaway key unless `ANDROID_KEYSTORE` and `ANDROID_KEYSTORE_PASSWORD` are set; Android only
updates an app with one signed by the same key. To work on it without a phone, run it in a window:
`ODINS_MIRROR_CONFIG_DIR=<scratch folder> cargo run -p odins-mirror-android`. Set
`ODINS_MIRROR_POWER_DRY_RUN=1` on a test host to log commands instead of carrying them out, and
`ODINS_MIRROR_TEST_SCREEN=1` to have it share two made-up monitors and log viewers' input, instead of your own
screen, mouse and keyboard (`still` instead of `1`: a screen where nothing moves).

FFmpeg is LGPL. Linking it statically is fine as long as this app's source is available, so users can relink
against a modified FFmpeg; the build uses no GPL or non-free FFmpeg parts.

### Releasing

```powershell
scripts\release.ps1 -Version 0.2.0              # draft release, to review on GitHub
scripts\release.ps1 -Version 0.2.0 -Publish     # straight out to everyone
```

The script sets the version, builds and tests, writes `dist\Odins-Mirror-Setup-windows-x86_64.exe`, commits
and pushes, and creates draft release `v0.2.0` with that file. It then runs the **Sign release** workflow
(`.github/workflows/sign-release.yml`), which signs the file and adds its `.sha256`, checks the result, and
with `-Publish` publishes the release.

**Signing.** Each release carries an Ed25519 signature appended to the program; the public key is built in
(`crates/om-sign`). The system helper trusts signed releases, and a signed copy only updates to another signed
one. The private key exists only as the repo's `ODINS_MIRROR_SIGNING_KEY` secret (and the maintainer's password
manager), so signing happens on GitHub; the workflows sign the Windows and Linux files with it.
`cargo run -p om-sign -- verify <file>` checks a file. Once the release is published,
installed apps offer it, and the **Release builds** workflow (`.github/workflows/release.yml`) adds the Linux,
macOS and Android files with their checksums. The setup file and the update are the same file: run under a name
containing "setup", the program shows the installer.

**The Android app's key.** Phones only update an app with one signed by the same key, so every release's APK is signed
with the keystore in the repo's `ANDROID_KEYSTORE_BASE64` and `ANDROID_KEYSTORE_PASSWORD` secrets (key alias
`odins-mirror`). Without them the workflow stops rather than sign with another. Keep a copy of the keystore somewhere
safe: GitHub doesn't give secrets back, and with it lost, everyone has to uninstall the app before the next version.

## Project layout

| Path | What it is |
|---|---|
| `apps/odins-mirror` | The app: host (settings window, per-monitor pipelines, approvals, system helper) and viewer (winit + wgpu, egui overlay) |
| `apps/odins-mirror-android` | The Android app (egui on `NativeActivity`; also runs in a desktop window). `java/` has what only Java can do: capturing the screen and sound, and touching for viewers |
| `apps/om-identity` | Identity server: accounts, friends, presence, introductions |
| `crates/om-proto` | Wire messages (postcard), input events with HID key codes |
| `crates/om-net` | QUIC transport, device keys and pairing codes, NAT helpers (STUN, hole punching over IPv4 and IPv6) |
| `crates/om-friends` | Accounts, friends, and reaching their devices through the identity server; router forwarding |
| `crates/om-remote` | A connecting device's side: pairing, commands, Wake-on-LAN, and receiving video, sound and the pointer |
| `crates/om-host` | The sharing side, for PCs and phones: letting people in, trust, sending video, input priority, congestion control |
| `crates/om-ui` | The skinned egui controls, with a touch mode for phones |
| `crates/om-video` | Capture, encode and decode traits and backends (DXGI, xcap, FFmpeg) |
| `crates/om-audio` | Per-app audio capture, Opus, playback with a jitter buffer |
| `crates/om-input` | Host-priority arbiter, per-OS input monitors and injectors, key maps, system-shortcut filter |
| `deploy/` | systemd unit for the identity server |
| `packaging/linux` | Desktop entry, uinput udev rule, install script |
| `scripts/` | FFmpeg, identity-server and Android builds, `ui.ps1` |

```sh
cargo test --workspace
```

## Status

Working and tested on Windows (over loopback and a throttled link): streaming with the GPU path, adaptive
bitrate, host mouse priority, game mode, per-app audio, monitor switching, live settings, approvals and the
corner notification (also staying above other always-on-top windows), the app's and viewers' windows recovering
from a lost graphics device (simulated; not yet with a real driver restart), crashes in the event log, the Android app updating itself (on an emulator), friends and your own devices through the identity server, the access settings, the sharing border, the
tray icon, the shared clipboard (text, images, files pasted in Explorer or saved from the app), and switching
each viewer's keyboard and mouse off and on (tested over loopback, and with unit tests). The system helper's SYSTEM
paths (UAC prompts, lock screen, Ctrl+Alt+Del) need a real install to test. Mouse movement over datagrams, with
its overlay figures, is new: tested over a throttled loopback link with loss and jitter, and with unit tests;
it still needs trying over a real internet connection, as do the viewer-drawn pointer and automatic game mode
with real games. Video repair data and the loss-tolerant congestion control were measured over the same
throttled link (figures above).

Trusted devices, power and display controls and the Android app are new. Pairing, refusing untrusted and impostor devices, revoking (also while
connected), and the sleep, turn off, display and screens off commands were tested against a real host over loopback
from an Android 15 emulator and from a second copy of the desktop app, but with the commands logged rather than carried out: really sleeping, turning
off, restarting, locking, switching displays and waking still need trying. The phone's viewer (video, touch, typing,
switching screens, rotating, going to the background, and being revoked while watching) was tested from the same
emulator with a test picture and logged input; its sound was received but not listened to. The text box was tested
there too, with 2,141 characters arriving complete and in order, but not yet typing into real programs. Its video also
works on a real Snapdragon phone; the floating button and the better pinch were only tried on the emulator. The macOS
and Linux versions of the commands still need trying.

Commanding friends' computers and your own through the identity server is new: asking for trust, sleep, screens off, a
saved address that no longer works, revoking and the computer going offline were tested on the desktop app, and asking and
screens off on the Android app, between test copies with a local identity server on one network (one friend's copy was
version 1.5.0), again with the commands only logged.

Sharing a phone is new. It was tested between two Android 15 emulators and from the desktop app to one: pairing, asking,
revoking while watched, touches, swipes, holding, typing, the text box, the phone's own user taking over, turning the
phone, locking and stopping. It hasn't been on a real phone yet, nor on older versions of Android; its sound arrived but
wasn't listened to.

Controllers are new: one made up on an Android 15 emulator was played through to a PC, both ways (vibration too), with
the PC's end logged; and a virtual one is plugged into a real Windows 11 and a real Linux on every push, and read back the
way games do. A real controller on a real phone, and real games, still need trying.

Holding a finger to right-click, and its buzz, were tried on the emulator with a test host, not yet on a real phone.
The phone viewer's volume, game mode, smooth video and readings were tried on the emulator; smooth video still needs
trying over an uneven connection. H.265 from a phone was only tried on the emulator, in a small size, as was falling back to H.264.

Copying to and from phones is new as well: text, pictures, files and folders were tried between an emulator and a PC
in both directions, and files from one emulator to another, all arriving intact. Pictures in other formats than PNG weren't tried.

Accounts and friends on phones are new too: signing up, requests both ways, opening a friend's PC and phone, and sharing
a phone with friends were tested between those emulators and a PC through a local identity server, on one network. Real
mobile networks, where the direct connection may be blocked, still need trying.

Recovery codes, reset codes and changing the password are new: tested on both apps through a local identity server,
including older apps with the new server, the new app with an older server, and an older database. The steps for letting
viewers control a phone were tried on an Android 15 emulator with the app installed as a downloaded one, which Android
restricts; other makers' settings may name things differently.

The live friend list is new: a friend's computer appearing, crashing, freezing while someone opens it and reconnecting, and
the server going down and coming back, were tested between test copies on one PC with a local identity server, also
with version 1.8.0 of the app and of the server. Sleeping and waking a real PC, and a server behind Cloudflare, still need
trying. IPv6 was tested over loopback, and PCP and NAT-PMP against a made-up router; real routers still need trying.
Opening the Android app offline, and again right after it was closed, were tested on an Android 15 emulator.

The single list of computers, the menus, the Yes/No box and remembering how each viewer was left are new. They were tested with scripted clicks in
test copies, with friends through a local identity server, and on an Android 15 emulator.

Next:
1. HDR and 10-bit (P010) end to end.
2. Native capture on macOS (ScreenCaptureKit) and Linux (PipeWire via xdg-desktop-portal); both use the slow
   `xcap` for now. VAAPI encoding on Linux.
3. Run the macOS and Linux backends on real machines, and package a macOS app bundle.
4. Recover from skipped frames without a keyframe (reference-frame invalidation or intra refresh), once it can
   be checked by eye.

## License

Odin's Mirror is free software: you can redistribute it and/or modify it under the terms of the
[GNU General Public License](LICENSE) as published by the Free Software Foundation, version 3 or (at your option)
any later version.

The identity server in `apps/om-identity` is under the [GNU Affero General Public License](apps/om-identity/LICENSE),
version 3 or later: if you run a modified copy as a service for others, you must offer them its source.

Both are distributed without any warranty; see the license files for details. The Windows build links
FFmpeg (LGPL 2.1 or later) statically; FFmpeg's own licence applies to that part. The interface font,
*EXE Pixel Perfect* by Gazbriel, is free for personal and commercial use; see
[its notice](crates/om-ui/assets/fonts/EXEPixelPerfect-LICENSE.txt).
