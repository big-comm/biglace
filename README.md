<div align="center">

<img src="usr/share/icons/hicolor/scalable/apps/org.communitybig.biglace.svg" width="128" height="128" alt="BigLace icon">

# BigLace

See, reach and talk to all your computers, phones and people on one private network.

[![Latest release](https://img.shields.io/github/v/release/big-comm/biglace?label=release&color=brightgreen)](https://github.com/big-comm/biglace/releases)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)

[Install](#install) · [Use](#use) · [Features](#features) · [Privacy](#privacy) · [Help](#help) · [Contributing](#contributing)

</div>

<picture>
  <source media="(prefers-color-scheme: light)" srcset="docs/screenshots/devices-light.png">
  <img src="docs/screenshots/devices-dark.png" alt="BigLace main window: this computer, the devices on the network with their address and status, and buttons to send files, open files, open a terminal and see the screen">
</picture>

<p align="center"><sub>The people and devices in the screenshots are made up.</sub></p>

- Open the files, the terminal or the screen of any of your computers, wherever it is.
- Chat, call and meet in rooms with cameras and shared screens, straight between the devices
  whenever the network allows it.
- Help someone from a distance: they see who has access and end it whenever they want.
- Stream a room live on YouTube, with your own opening, intermission and ending videos.
- Keep your phone and your computer in step: notifications, clipboard, files and webcam.

BigLace connects through [Tailscale](https://tailscale.com). The network can be one this
computer is already signed in to, or one run by a server with BigScale or Headscale, the
programs that let devices in. Two devices on the same local network need no server at all.

## Install

### BigLinux and BigCommunity

BigLace is in the BigCommunity repositories. With them enabled, install it with:

```sh
sudo pacman -S biglace
```

### Other distributions based on Arch Linux

Take the package from the [Releases page](https://github.com/big-comm/biglace/releases)
and install it with `sudo pacman -U`. It needs GTK 4.24, libadwaita 1.10, GStreamer and
the `tailscaled` service, which BigLace offers to start.

### Android

Get the app, for Android 8 or later, at [biglace.org](https://biglace.org/).

### Windows and macOS

The current version runs on Linux only. The Windows installer on the Releases page is from
an older version, without the chat, the rooms and the remote screen.

## Use

Open BigLace and choose how to get in:

| You have | Choose |
|---|---|
| A link or a QR code someone sent you | **I have an invite** |
| A phone already on the network | **Sign in with my phone** |
| A key from the administrator | **I have an access key** |
| The panel's administrator account | **I'm the administrator** |
| Tailscale already signed in on this computer | **Use this computer's network** |
| Your own Linux server and no network yet | **Create my network** |

**Create my network** installs the BigScale server over SSH and makes you its
administrator. The [guide at biglace.org](https://biglace.org/guide/) shows how to get
a server.

On a BigScale network, **Invite** creates a link for the next person, and **Connect a
phone** in the menu shows a code for your phone to scan.

Two shortcuts work while another program has the focus. On Wayland you can change them in
the desktop's settings:

| Keys | Action |
|---|---|
| <kbd>Ctrl</kbd> + <kbd>Alt</kbd> + <kbd>M</kbd> | Mute or unmute the microphone in a room |
| <kbd>Ctrl</kbd> + <kbd>Alt</kbd> + <kbd>X</kbd> | End everyone's remote access to this computer |

## Features

### Your devices

Each device shows its status and address, with buttons for what it offers. Open it to
see its names, its owner and the login used for SSH.

- Browse its files or open a terminal in the programs you already use. A terminal can
  rejoin a session AshyTerm kept open there.
- Send files to it. They arrive in `~/Downloads/BigLace`, or a folder the receiver picks,
  checked against their SHA-256.
- Turn it on over the network, when it has Wake-on-LAN enabled, a network cable, and this or
  another BigLace computer on its local network.
- Route your internet traffic through a device that offers itself as an exit node.

### Remote screen and support

<img src="docs/screenshots/remote-access.webp" alt="The question BigLace shows before a remote access: who is asking, from which device, what they can do, and the buttons to deny or allow">

- See and control another screen, on X11 or Wayland, with its sound.
- Restart the computer and reconnect by itself, or shut it down.
- Choose for each person whether BigLace asks, always allows or never allows. A
  history lists who came in and what they did.
- Send a support invite when you only need to help for a while: the access goes one way
  and ends on its own.

### Chat and calls

<img src="docs/screenshots/chat.webp" alt="A conversation with a photo, a voice message, a file, reactions, a reply and a pinned message">

- Talk to one person or a group. The network's server can't read the messages, and the
  history stays on the devices.
- Send photos, files and voice messages. Reply, react, edit, forward, pin and mention.
- Call one person with voice or video.

### Rooms

<img src="docs/screenshots/room.webp" alt="A room with four people: three cameras, a shared screen with its owner's camera over it, a raised hand and the room's controls">

- Each group has a room with voices and cameras, and a chat of its own for who is in it.
- Share your screen and the computer's sound, and hand the control to someone in the room.
- Raise a hand, pin a picture or follow whoever is speaking.

### Live on YouTube

<img src="docs/screenshots/live.webp" alt="The dialog to stream on YouTube, with the picture size, the frames per second, the stream key and the opening, intermission and ending videos">

- Stream the room from **More**, **Stream on YouTube**. The stream key stays in the
  system's keyring.
- Pick Full HD, or 2K and 4K when the graphics card encodes video through VA-API.
- Choose the opening, intermission and ending videos: your own files or one of the three
  sets that come with BigLace.
- Pause the stream whenever the room is showing. People watching see the intermission and
  don't hear the room.

### Phone and computer

- See the phone's notifications and battery on the computer.
- Copy text or a picture on one and paste it on the other.
- Use the phone as the computer's webcam and microphone.

### Local network, without a server

Two devices on the same network pair once by comparing a six-digit code. The
connection is encrypted with TLS, and each device proves the key it showed when pairing.

## Privacy

- Traffic between devices goes through Tailscale's encrypted tunnel. On the local network
  without a server it uses TLS, and SSH for the terminal and files.
- Access keys, panel passwords and the YouTube key live in the system's keyring, never
  in the settings file.
- Conversations, favorites and permissions are kept apart for each network you join.

## Help

Report a problem or suggest something in the
[issues](https://github.com/big-comm/biglace/issues). **View tailscaled logs** in the
menu shows what the connection is doing; read it before you paste it, since it names
your devices.

Settings are in `~/.config/biglace/config.toml`. Change them in the app, under
**Preferences** in the menu.

BigLace speaks 29 languages. To fix a translation, see
[Translations](CONTRIBUTING.md#translations).

## Contributing

[CONTRIBUTING.md](CONTRIBUTING.md) covers the build, the checks and the layout of the
code. To build and run it:

```sh
cargo build --release --locked
./target/release/biglace
```

## License

[MIT](LICENSE)
