# Tapline

**AirPlay into Windows.** Play music from an iPhone, iPad or Mac on your PC, mirror the screen of a phone, or send
it the video of an app such as YouTube. Everything can also go to OBS Studio as sources of its own, for streaming
and recording.

Tapline is a Windows service that does the receiving, with an app in the notification area for settings and
controls, and a plugin for OBS Studio.

![The "Now Playing" card that Tapline can show in OBS](docs/images/overlay-dark.png)

## What it does

**Music**

- Receives AirPlay 1 and AirPlay 2 and plays on any output device of the PC, or on none.
- Runs up to 10 receivers at once, each with its own name, output device and OBS feed.
- Each receiver can require a password, and can be added to Apple Home as a speaker.
- Optional exclusive (bit-perfect) speaker mode and adjustable buffering.

**Screen mirroring and video**

- Shows a mirrored screen, or the video of an app, in a window without borders. It can open on a chosen monitor and
  corner, stay on top, or go full screen.
- "OBS Only" keeps the window hidden and sends the picture to OBS alone.
- Can be switched off, so that Tapline is a speaker only.

**OBS Studio**

- **Tapline AirPlay**: the sound, with its own level, independent of the volume on the phone. A limiter, following
  mute and pause, and letting the OBS fader move the phone's volume can each be switched on or off.
- **Tapline Video**: mirrored screens and app videos, with their sound.
- **Tapline Now Playing**: a card with cover art, title, artist and progress, with adjustable colours, fonts and
  animations.

**Controls**

- Tray popup with the song, playback controls, the speaker and stream volume, and a pause for the stream feed.
- Mini player that stays on screen, with its own colours and transparency.
- Media keys, the Windows media controls and headset buttons reach the phone. Ctrl+Alt+M shows the mini player,
  Ctrl+Alt+Up and Down change the AirPlay volume.
- An optional popup or Windows notification when the song changes.

**Song sharing**

- Looks up the Apple Music link of the current track.
- Answers chat bots over HTTP or UDP, for a `!song` command, and can start a Streamer.bot action on each new
  track. See [docs/SONG-API.md](docs/SONG-API.md).

## Screenshots

### The app

<img src="docs/screenshots/app-overview-dark.png" width="760" alt="Overview page: the song that is playing, the speaker and OBS levels and the service">

<p>
<img src="docs/screenshots/app-flyout-dark.png" width="360" alt="Tray popup with playback controls and volumes">
<img src="docs/screenshots/app-mini-dark.png" width="380" alt="Mini player">
</p>

<img src="docs/screenshots/app-routing-dark.png" width="760" alt="Audio Routing page">

<img src="docs/screenshots/app-video-dark.png" width="760" alt="Video page">

<img src="docs/screenshots/app-obs-dark.png" width="760" alt="OBS Studio page">

### In OBS Studio

| Tapline AirPlay | Tapline Video | Tapline Now Playing |
|---|---|---|
| ![Settings of the Tapline AirPlay source](docs/screenshots/obs-airplay.png) | ![Settings of the Tapline Video source, showing a mirrored phone](docs/screenshots/obs-video.png) | ![Settings of the Tapline Now Playing source](docs/screenshots/obs-now-playing.png) |

## Requirements

- Windows 10 version 1809 or later, 64-bit.
- The PC and the Apple device on the same network, which Windows must treat as **private**. Tapline's Overview page
  says so and offers a button if it doesn't.
- For the sources in OBS: OBS Studio 30 or later. A portable OBS can be added in the app.

## Install

1. Download `Tapline-<version>-x64-setup.exe` from the releases page of this project.
2. Run it (it needs administrator rights). Leave "OBS Studio Plugin" ticked if you use OBS.
3. On the phone, open the AirPlay list and pick the PC. In OBS: **Sources → + → Tapline AirPlay**.

The installer is not signed with a publicly trusted certificate, so Windows may warn before it runs. It sets up the
service and a firewall rule for private networks. Uninstalling asks whether to keep your settings.

## Updates

Installed copies check the [releases on GitHub](https://github.com/bakedleo/Tapline/releases) at the start and every 6 hours. Each update is
verified against Tapline's release
signature and installed only while nothing is playing and OBS isn't streaming or recording. An update you find with
"Check Now" waits for your click. On the Updates page you can be asked first, never check, get beta
versions, or go back to the previous version.

## Privacy

- To find the Apple Music link, the track's title and artist and a country code are sent to Apple's catalogue
  search. This can be switched off.
- The song API answers only this PC unless you allow other computers.
- The update check asks the server above for the list of releases.
- Videos of apps are fetched from the internet by your PC, as the phone asks for them.

## Limits

- Videos with copy protection are not played, and neither are videos that come as a single MP4 file.
- Tapline only receives. It does not send the PC's sound or screen to other devices.
- Tapline is not made or endorsed by Apple. AirPlay, Apple Music, iPhone and the other Apple names are trademarks of
  Apple Inc.

## Reporting problems

Open an issue on [GitHub](https://github.com/bakedleo/Tapline/issues). Say which version of Tapline and Windows you use,
which Apple device and app, and what happened. The log folder can be opened from **About → Logs**; look through a
log before you attach it, as it can contain names from your network.

## How it is built

| Folder | What it is |
|---|---|
| `rust` | The AirPlay engine, the service, the app and the video window. See [rust/README.md](rust/README.md). |
| `obs-plugin` | The OBS plugin (C and C++). |
| `shared` | The shared-memory layouts between the service and the plugin. |
| `docs` | [Video](docs/VIDEO.md), [song API](docs/SONG-API.md), [popup stack](docs/popup-stack.md), [architecture](docs/ARCHITECTURE.md). |
| `assets` | The drawing of the icon. |

Up to 0.1.27 Tapline was written in C++ and C#. That version is under the tag
[`v0.1.27`](https://github.com/bakedleo/Tapline/tree/v0.1.27).

### Building from source

You need Windows, [Rust](https://rustup.rs) with the MSVC toolchain, and the Visual Studio 2022 Build Tools (C++).

```powershell
cd rust
cargo test
cargo build --release
```

The OBS plugin is built by `rust\tools\build-plugin.cmd` against the libobs headers that `rust\tools\fetch-obs.ps1`
downloads, and tested by `obs-plugin\tests\run.cmd`. The installer is made by `rust/tools/package.sh` (Git Bash, Inno
Setup 6). The scripts describe their arguments at the top; [rust/README.md](rust/README.md) has more on testing and
releases.

## Licence

GPL-3.0 (see [LICENSE](LICENSE)). The OBS plugin and `shared/` are GPL-2.0-or-later so they suit OBS.

Tapline builds on the work of others:

- [SonoraPlay](https://github.com/nrksu1tan/SonoraPlay) by Nursultan (GPL-3.0): Tapline's AirPlay engine is a Rust port
  of it. It continues [ShairportQt](https://github.com/Frank-Friemel/ShairportQt) by Frank Friemel, based on
  [Shairport](https://github.com/abrasive/shairport) by James Laird, with the AirPlay 2 receiver by Adrien Toubiana.
- [Shairport Sync](https://github.com/mikebrady/shairport-sync) by Mike Brady and contributors: the FairPlay setup
  replies (MIT).
- [RustPlay](https://github.com/alvarilloo/rustplay) and [UxPlay](https://github.com/FDH2/UxPlay) (GPL-3.0): the key of
  the older screen mirroring, and how app videos are requested.
- [doubletake](https://github.com/omarroth/doubletake) (LGPL-3.0-or-later): the format of the mirrored screen.
- Porchlight (MIT, [licence](rust/screen/LICENSE-Porchlight.txt)): parts of the video window and the popup stack.
- [Slint](https://slint.dev) (used under GPL-3.0) for the app's windows,
  [Symphonia](https://github.com/pdeljanov/Symphonia) (MPL-2.0) for decoding AAC and ALAC, and the other Rust crates
  listed in `rust/Cargo.lock`.
- [OBS Studio](https://obsproject.com) (GPL-2.0-or-later), whose plugin interface the OBS plugin uses.
