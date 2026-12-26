# Tapline architecture

```
 iPhone / iPad / Mac ──AirPlay 1 (RAOP) / AirPlay 2──▶ TaplineService.exe (NT SERVICE\Tapline)
                                                         ├─ AppleCore      mDNS (Windows DnsService API), pairing, crypto, plists, PTP
                                                         ├─ TaplineCore    settings, logs, \\.\pipe\Tapline (JSON-RPC), OBS feed ring
                                                         └─ modules
                                                              └─ airplay   SonoraEngine ──PCM tap (unity gain)──┬─▶ speakers: sender volume → WASAPI
                                                                                                             └─▶ OBS feed: gain → limiter → ring
 Tapline.exe (tray + settings, per user) ◀──── pipe ────┘
 OBS Studio ── Tapline AirPlay source (tapline-airplay.dll) ◀── Global\TaplineAudio (shared memory) ──┘
```

## Modules and the shared core

Everything Apple-protocol that is not specific to receiving audio sits in **AppleCore** (built from the engine fork's
generic files: `dnssd`, `crypto`, `airplay2/{Pairing,Srp,Tlv8,Plist,Ap2Crypto,SecureChannel,PtpClock}`, `LayerCake`).
**TaplineCore** adds what every feature needs on Windows: settings (`Settings`, one JSON section per module,
defaults merged and type-checked), logging, the RPC pipe, the OBS feed ring and the `IFeatureModule` interface.

A feature is an `IFeatureModule` (`core/include/tapline/core/Module.h`): `Configure` (register settings defaults
and RPC methods), `Start`, `Stop`, `Status`, `Health`. The service creates the modules in
`service/src/ServiceHost.cpp`. A later feature (AirDrop receive, AirPlay sending from the PC) is a new folder under
`modules/`, a new settings section and a new page in the app; it gets the shared DNS-SD instance and the pairing code
from AppleCore through `ModuleContext`.

## The engine fork

`engine/sonoraplay` is a git subtree of SonoraPlay 1.3.0 (remote `sonoraplay`). Take upstream fixes with
`git subtree pull --prefix=engine/sonoraplay sonoraplay main`. Tapline's changes are small and marked `Tapline`:

* `inc/tap/PcmTap.h`, `lib/tap/PcmTap.cpp`: the tap interface.
* `lib/airplay2/Ap2AudioSession.cpp`, `lib/HairTunes.cpp`: hand every decoded block to the tap before the sender's
  volume (the engine applies volume as the output's gain, never to the samples), with the time it is due at the
  speakers (now + audio queued in the output pipe); tell the tap about flushes; ask the tap for the speakers' gain
  (so "Use AirPlay volume" off and "Off" work).

## The OBS feed

`shared/include/tapline/audio_ring.h` is the contract between the service and the plugin: 512 blocks of up to 480
frames of float PCM, each with the QPC time it is due, its rate, a flush epoch and a seqlock sequence number. The
plugin hands a block to OBS when it is due (or at once in "Low latency" mode) with that timestamp, so OBS lines it
up with video and with the PC's speakers (minus the speaker device's own latency). A flush (pause, skip, seek) bumps
the epoch so queued audio is dropped. OBS resamples 44.1 kHz streams itself.

## Several receivers (0.1.7)

The service runs 1 to 10 receivers, each its own engine instance (RaopServer on its own RTSP port from 5000 up,
own name, identity, speakers and OBS feed); they share one PTP clock (ports 319/320). Settings: the section
`receivers` = `{ "list": [ ... ] }`, managed only by the receivers.* RPC (settings.get leaves it out). The single
receiver of 0.1.x (sections `receiver`, `speakers`, `obs`, `airplayIdentity`) becomes the first entry.
The engine taps PCM per receiver (`Tap::Install(id, tap)`, the engine config's `TapId`), and the speaker output
options come from the engine config (`OutputExclusive`, `OutputBufferMs`).

Each receiver has its own ring `Global\TaplineAudio.<id>`; `Global\TaplineReceivers` lists the receivers (id,
name, seqlock `change` counter, heartbeat). The OBS source reads the list for its "AirPlay receiver" choice
(empty = the first one) and opens that receiver's ring. A console run without the privilege for global objects
falls back to `Local\` names; the plugin tries both. Interactively signed-in users can map the audio
rings read/write (reader count, fader, "OBS is live"); the directory and the now-playing block are read-only for them. The
writer keeps its own position and never relies on what it reads back from a ring.
`tests/obs-harness` runs the plugin against a stand-in obs.dll (picking, switching, removing, following the volume).

Senders pick the audio format (AAC or ALAC); Apple Music on iOS sends AAC in buffered mode even for lossless tracks.

## Now Playing overlay (0.1.8)

The plugin has a second source, "Tapline Now Playing" (`tapline_now_playing`, obs-plugin/src/tapline-overlay.cpp): a card
with cover, title, artist (and album), and a progress line when the sender reports its position. The service writes
each receiver's track, cover and progress to `Global\TaplineMeta.<id>` (audio_ring.h, `tapline_meta`; seqlock,
cover after a 4 KB header). The card is drawn with GDI+ (overlay-card.cpp) into a texture and redrawn when the content
or the progress line changes. A sender's next song can start (position, audio) before its title arrives: the card shows
at once only for a new title; a restart, seek or resume waits 3 s for one, and with another length the known title counts
as outdated until the next one comes. The show rules (while playing, for N seconds on a track change, always), appear/disappear
animations and opacity are applied when it is drawn (data/overlay.effect). `tests/obs-harness` also checks the show
rules and writes preview images (previews\overlay-*.png; copies in docs/images).

![Now Playing card](images/overlay-dark.png)

## Song sharing and the song API (0.1.9)

modules/airplay-receiver/src/SongShare.cpp: LinkResolver (one worker thread, a cache of 500 tracks) finds a track's Apple Music link with the iTunes Search API (artist + title, then title alone, then the artist's catalogue) and shares https://music.apple.com/song/<trackId>. We dropped song.link and other services (13 Dec). SongServer serves the song on HTTP (127.0.0.1:8765) and UDP (127.0.0.1:8766), or on all adapters with "lan", and can push each new track to Streamer.bot's UDP server as a DoAction. Settings section "share"; RPC share.song, share.lookup, share.testAnnounce; airplay.status carries "share". A song request bumps tapline_meta.show_count, which the Now Playing overlay can show the card on. Protocol and Streamer.bot setup: docs/SONG-API.md. Without a receiver in the request, the one that plays answers (else one with a paused song, else the first). A catalogue result must have the same title (versions, features and punctuation aside).

## Player controls (0.1.18)

The service sends commands back to the sender. AirPlay 1: DACP (`/ctrl-int/1/...`, `setproperty?dacp.playingtime=<ms>`
for seeking, `setproperty?dmcp.device-volume=<dB>` for the volume). AirPlay 2: MediaRemote commands on the session's
encrypted event channel, sent as shairport-sync 5.6 sends them (`{type: sendMediaRemoteCommand, modernMediaRemoteCommand:
"<n>", params: {command id, redirecting, destination = NSKeyedArchiver array of the group UUID}}`): 0 play, 1 pause,
2 toggle, 3 stop, 4 next, 5 previous, 12/13 back/forward 15 s, 24 seek (`kMRMediaRemoteOptionPlaybackPosition`, seconds).
Volume: a `dvlc` notification (0..1 = -30..0 dB) in 0.09 steps. Seeking to a position isn't known to work with every
sender: the receiver checks whether the position arrives within 3 s; if not, that sender gets 15 s skips from then on
(`airplay.status` `seek`: unknown | yes | no). `airplay.remote {command: seek, positionMs}`, `skipforward`,
`skipbackward`; `airplay.setVolume {db, sync: true}` moves the sender's slider too.

The app: `MiniPlayerWindow` (a toggle, never opens by itself; steps behind full-screen apps), `SongPopupWindow` (no
focus; also the on-screen volume), `Services/NowPlaying.cs` (the receiver that plays, progress interpolated between
`airplay.status` updates), `Services/MediaKeys.cs` (Windows media session through
`SystemMediaTransportControlsInterop.GetForWindow`, RegisterHotKey for Ctrl+Alt+M/Up/Down, an opt-in WH_KEYBOARD_LL hook
for the volume keys while receiving). Per-user settings in `%LOCALAPPDATA%\Tapline\app.json` (`Services/AppSettings.cs`).

## Updates (0.1.18)

modules/updater. The "update" module in the Tapline service (NT SERVICE\Tapline) checks
`https://git.szehner.com/api/v1/repos/claude/tapline/releases` daily (random delay up to an hour), takes the newest
release that carries `Tapline-<v>-x64.msi`, `SHA256SUMS` and `SHA256SUMS.minisig`, downloads them to
`%ProgramData%\Tapline\updates\pending` and verifies them: an Ed25519 minisign signature (prehashed, "ED") over
SHA256SUMS by the release key built into Minisign.cpp, a trusted comment naming the same version, and the MSI's
SHA-256. When nothing plays (no receiver received in the last 30 s, no OBS with a Tapline source streams or records:
the plugin writes `obs_live_s` in the ring header) it writes `updates\request.json` and starts the **TaplineUpdate**
service (LocalSystem, demand start; the installer lets NT SERVICE\Tapline start it and nothing more). That service
copies the files into `%ProgramData%\TaplineUpdate` (SYSTEM and administrators only), verifies them again there, copies
itself as `apply.exe` and starts it: apply.exe renames a plugin DLL that OBS has loaded (OBS keeps the old one until
it restarts), runs `msiexec /i ... /qn /norestart` (log: `logs\update-msi.log`), keeps the installer as
`current` and the one before as `previous` (for "Reinstall previous version"; the MSI allows downgrades), writes
`updates\result.json` and starts the tray app again for the console user. Log: `logs\update.log`. A version that failed (`failedVersion` in the result) is not tried again by itself for a day; "Install now" still tries it. The plugin's DLL is moved aside first and put back if the installation fails.
Settings section "updates": check daily | weekly | never, mode install | ask | notify, channel prerelease | stable.
RPC `update.status`, `update.check`, `update.install`, `update.rollback`; notification `update.status`.

Releasing: `tools/sign-release.ps1 -Version X` writes `dist\SHA256SUMS` and signs it with the key in
`%USERPROFILE%\.tapline\release-key.dpapi` (DPAPI, this Windows user on this PC; public half in `release.pub`
and Minisign.cpp; `-ExportKey FILE` writes a password-protected backup). Upload SHA256SUMS and SHA256SUMS.minisig
with the MSI and the plugin zip. A release without them is never offered. Standard `minisign -Vm SHA256SUMS -P <key>`
verifies them too.

## The app

WinUI 3, unpackaged, self-contained (no runtime to install). `Services/ServiceClient.cs` talks to the pipe and
receives `meters` (20 Hz), `airplay.status` and `settings.changed`. `Services/ObsManager.cs` finds OBS and manages the
plugin: the shared folder through an elevated copy of the app (`Tapline.exe --obs-plugin install|remove`, one UAC
prompt), portable OBS folders directly (list in `%ProgramData%\Tapline\obs-portable.json`).
Plugin layout follows OBS 33's plugin loader: `C:\ProgramData\obs-studio\plugins\tapline-airplay\tapline-airplay.dll`
with `data\` (locale, `manifest.json`) beside it. The installer also puts a copy in the legacy `bin\64bit\` subfolder
for OBS 30-32; OBS 33 loads the new copy first and skips that one. Portable OBS 33 gets
`<OBS>\plugins\tapline-airplay\`, older portable OBS the legacy `obs-plugins\64bit` + `data\obs-plugins`.
`Tapline.exe --page obs` / `--flyout` / `--tray` open a page, the tray flyout, or the tray only.

## Video (experiment)

Screen mirroring and the videos of apps, the window, and the design for video in OBS: see [VIDEO.md](VIDEO.md).

## RPC methods

`service.info`, `service.status`, `service.health`, `settings.get {section?}`, `settings.set {section, values}`,
`receivers.list`, `receivers.get {receiver}`, `receivers.set {receiver, values}`, `receivers.add {name}`,
`receivers.remove {receiver}`, `airplay.status`, `airplay.artwork`, `airplay.remote {command}`, `airplay.setVolume {db}`, `airplay.disconnect`,
`airplay.restart`, `update.status`, `update.check`, `update.install`, `update.rollback`, `audio.devices`, `network.adapters`, `obs.testChime` (the airplay.* and obs.* calls take
`receiver`, an id; without it, the first one), `events.subscribe`, `rpc.ping`.
Each client has its own outgoing queue and writer thread; one that stops reading is disconnected (4096 messages or 32 MB).
`receivers.set` restarts a receiver only for its name, look, protocols and password; speaker device, exclusive mode and
buffer reach a running session (`OutputOptions::current`), the network buffer applies from the next connection. With
AirPlay 1 off, `_raop` stays advertised (AirPlay 2 senders look for it) and ANNOUNCE is answered 403.
Try them with `TaplineService.exe --call METHOD [JSON]`.

## Status (13 Dec 2026, first build)

Works and tested here: the native build, unit tests (settings, RPC, ring, OBS feed gain/mute/limiter), the service
in a console (advertises over mDNS, answers the pipe), every app page against it, the MSI build.

Not yet done or not yet tested:

* Playing from a real iPhone/Mac to this PC, and the OBS plugin inside a real OBS (no Apple device or OBS on the
  build VM).
* Installing the MSI (needs admin) and running as the real service account.
* Multi-room sync (PTP is passive in the engine; SETPEERS, drift correction and the speaker delay offset are
  Phase 2), "advertise on one adapter", "new sender is refused".
* The tray speaker slider sets the receiver's own volume; sending it back to the iPhone is not done yet.
* setup.exe (Burn bundle) and winget manifest: the MSI is self-contained, so the bundle is optional.

## Remote control and long playback (0.1.27)

The remote control (event channel) and the group belong to the AirPlay 2 connection that set up the last audio stream,
until it ends. Another device that only connects (a sleeping Apple TV checking in) gets neither before it plays.
RTP timestamps can only be compared within 2^31 frames (13.5 hours at 44.1 kHz): an anchor that is more than 2^30 frames
behind moves up along its own timeline (`Anchor::Follow`), so one anchor lasts for any length of playback.
