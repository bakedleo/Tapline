# Tapline

AirPlay into Windows: music (AirPlay 1 and 2), mirrored screens and the videos of apps such as YouTube. A
background service plays the sound on the PC's speakers and feeds a **Tapline AirPlay** source in OBS Studio at
its own level, independent of the sender's volume; pictures come in a window and in the source **Tapline Video**.

Design: see [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

**Since 0.3.0 Tapline is written in Rust: see [rust/README.md](rust/README.md).** Only the OBS plugin (`obs-plugin`, `shared`)
is still C++. Everything below describes the C++ version up to 0.1.27, which stays here to look things up.

## Layout

| Folder | What it is |
|---|---|
| `engine/sonoraplay` | Fork of [SonoraPlay](https://github.com/nrksu1tan/SonoraPlay) (git subtree, GPL-3.0): the AirPlay 1/2 receiver. Tapline's changes are marked `Tapline` (the PCM tap in `lib/tap`). |
| `engine/CMakeLists.txt` | Builds **AppleCore** (mDNS, pairing, crypto, plists, PTP) and **SonoraEngine** (receiver) from the fork. |
| `core` | **TaplineCore**: settings, logging, the app pipe (JSON-RPC), the OBS feed ring, the feature-module interface. |
| `modules/airplay-receiver` | The AirPlay receive feature (engine + OBS feed). Future features (AirDrop, AirPlay sending) go next to it. |
| `service` | `TaplineService.exe`, the Windows service hosting the modules. |
| `obs-plugin` | `tapline-airplay.dll`, the OBS source (C, GPL-2.0-or-later). |
| `shared` | The shared-memory layout used by the service and the plugin. |
| `app` | `Tapline.exe`, the WinUI 3 tray and settings app. |
| `installer` | WiX setup. |

## Building

Needs Visual Studio 2022 Build Tools (C++ and .NET desktop), .NET SDK 10 or later, and vcpkg cloned next to the repo
(`..\vcpkg`, bootstrapped).

```powershell
tools/build.ps1 -Test          # engine, core, service, OBS plugin, tests
dotnet build app/Tapline.App -p:Platform=x64
```

Run the service in a console for development: `out\build\x64-release\service\TaplineService.exe --console`.
Query it: `TaplineService.exe --call service.status`.

## Licence

GPL-3.0 (the engine fork is GPL-3.0). The OBS plugin and `shared/` are GPL-2.0-or-later so they suit OBS.
The key of old mirroring (`rust/engine/src/video/fairplay`) comes from RustPlay and UxPlay (GPL-3.0), parts of the video window from Porchlight (MIT, `rust/screen/LICENSE-Porchlight.txt`).
