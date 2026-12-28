# Architecture

```
 iPhone / iPad / Mac ── AirPlay 1 (RAOP) or 2 ──▶ TaplineService.exe (account NT SERVICE\Tapline)
                                                    ├─ engine     announcement, pairing, clocks, decoding ──▶ speakers (WASAPI)
                                                    ├─ service    receivers, settings, song API, updates
                                                    └─ OBS feed   gain, mute, limiter ──▶ shared memory ──┐
 Tapline.exe (tray, settings, per user) ◀── pipe ──┘                                                      │
  └─ Tapline.exe --video (screens and videos) ◀── pipe of its own ── service                              │
 OBS Studio ── tapline-airplay.dll ◀─────────────────────────────────────────────────────────────────────┘
```

The programs are in [rust](../rust/README.md), the plugin in `obs-plugin`. How screens and videos of apps work is in
[VIDEO.md](VIDEO.md), the song API in [SONG-API.md](SONG-API.md). Each module says at its top what it is for; this
page is about what lies between them.

## Receivers

The service runs 1 to 10 receivers, each with its own name, identity, port (from 5000 up), speakers and OBS feed. They
share one PTP clock, as only one can listen on the ports 319 and 320. The settings are in
`%ProgramData%\Tapline\config.json`, one section per feature. The receivers are in the section `receivers`, which only
the `receivers.*` methods change.

## The OBS feed

`shared/include/tapline/audio_ring.h` is the contract between the service and the plugin. The service writes it in
`rust/service/src/shared_memory.rs`.

- `Global\TaplineAudio.<id>`, one for each receiver: 512 blocks of up to 480 frames of float samples, each with the time
  at which it is due (the performance counter of the PC), its rate and a sequence number. The plugin hands a block to OBS
  when it is due, or at once with "Low Latency", with that time, so OBS lines it up with its video. Pausing, skipping and seeking
  start a new epoch: blocks of the one before are dropped.
- `Global\TaplineReceivers`: the list of the receivers, for the choice in the settings of a source.
- `Global\TaplineMeta.<id>`: track, cover and progress, for the source "Tapline Now Playing". A chat bot that asks for the song
  raises a counter there, on which the card can show.

A service in a console without the right to make global objects uses `Local\` names; the plugin tries both. The
signed-in user may write to the audio rings (how many sources read, the fader, whether OBS is live), so the service trusts
nothing that it reads there. The other two are read-only for others.

The next song of a sender can begin before its title comes. The card waits up to 3 seconds for one then, and doesn't show the old
title. It is drawn with GDI+ (`obs-plugin/src/overlay-card.cpp`).

`obs-plugin\tests\run.cmd` runs the plugin in a stand-in for OBS without the service: choosing, switching and removing
a receiver, following the volume, and when the card shows. It also saves pictures of the card. `rust/tools/obs-live` runs it on a
service that is running.

## The app and the service

They talk JSON-RPC over the pipe `\\.\pipe\Tapline`, one message per line (`rust/ipc`). `TaplineService.exe --call
METHOD [JSON]` tries a method:

- `service.info`, `service.status`, `service.health`, `service.busy`
- `settings.get`, `settings.set`
- `receivers.list`, `receivers.get`, `receivers.set`, `receivers.add`, `receivers.remove`
- `airplay.status`, `airplay.artwork`, `airplay.remote`, `airplay.setVolume`, `airplay.disconnect`, `airplay.restart`
- `share.song`, `share.lookup`, `share.testAnnounce`, `obs.testChime`
- `video.show`, `video.stop`
- `audio.devices`, `network.adapters`
- `update.status`, `update.check`, `update.install`, `update.rollback`

## Updates

The service looks for releases, and downloads the installer with `SHA256SUMS` and its signature (minisign, Ed25519). It may not
install anything itself: for that it starts the service `TaplineUpdate` (LocalSystem), which copies the files to where only
administrators can write, checks them again there and runs the installer. How a release is made is in
[rust/README.md](../rust/README.md#updates).

## The version before

Up to 0.1.27 Tapline was written in C++ (service and engine) and C# (app). That code is under the tag
[`v0.1.27`](https://github.com/bakedleo/Tapline/tree/v0.1.27), with its own `docs/ARCHITECTURE.md`. The engine there is a copy of
SonoraPlay with small changes, and the Rust engine is a port of it. Service name, pipe, settings and shared memory are still the
same, so that each version can replace the other.
