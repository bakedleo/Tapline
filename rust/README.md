# Tapline in Rust

The AirPlay engine, the Windows service and the app, rewritten in Rust: Tapline since 0.3.0. 0.1.x is the
C++ version in the rest of this repository. The OBS plugin stays in C++.

| Crate | What it is |
| --- | --- |
| `engine` | AirPlay 1 and 2 receiver: announcement, pairing, sessions, clocks, decoders, audio output |
| `ipc` | The pipe between the service and the app (`\\.\pipe\Tapline`), with its access rules |
| `service` | The Windows service: receivers, settings, the OBS feed, song links and the song API, updates |
| `app` | Settings, tray popup and mini player (Slint) |

It installs over 0.1.x and shares its settings, service name, pipe and OBS feed. So settings may be added, but
never change their meaning or type: uninstalling and the installer of 0.1.x are the way back.

## Working on it

- `cargo test` and `cargo clippy --all-targets`. A few tests check the timing of the playback and can fail if the
  PC pauses for more than about 40 ms.
- Everything that comes from the network has tests with random data (`fuzz_tests.rs` and the tests named `any_…`).
  `TAPLINE_FUZZ_SECONDS=60` runs each of them that long with new data each time, `TAPLINE_FUZZ_SEED=…` repeats
  the attempt named in a failure.
- `TaplineService.exe --console 60` runs the service for a minute without installing it. Set `ProgramData` to
  another folder first to keep away from the settings of an installed Tapline.
- `node tools/sender.mjs --port …` plays to it like an iPhone; its first lines list the options.
- `Tapline.exe --pictures FOLDER` (debug builds) saves pictures of all windows, light and dark.
- `tools/package.sh OBS_PLUGIN_FOLDER` makes the installer (Inno Setup 6; `installer/Tapline.iss` says how to try it
  without administrator rights). It signs Tapline's programs and the installers as "Zehner Software"
  (`tools/codesign.sh`); on a PC without that certificate they stay unsigned, and it says so.

## Updates

Test builds are built without the updater. The feature `updates` (of `tapline-service` and `tapline-app`) and
`tools/package.sh … updates` add it. Never put a test build on the releases page: the installed copies would take
it as an update.

A release: `tools/package.sh OBS_PLUGIN_FOLDER updates`, then `tools/sign-release.sh` (needs the release key of this
Windows user, and refuses files that aren't signed as "Zehner Software"), then a release with the tag `v<version>` and the files in `target/release-<version>`:
`Tapline-<version>-x64-setup.exe`, `Tapline-<version>-x64.msi`, `SHA256SUMS` and `SHA256SUMS.minisig`.

The MSI (`installer/Bridge.wxs`) is for the updater of 0.1.18 to 0.1.27, which takes nothing else. It is the same
version as an ordinary MSI update; the Setup.exe of the next release then replaces it. That updater looks at the
newest 20 releases, so one of them needs an MSI. Older versions have no updater: their users run the Setup.exe
once. The way back to 0.1.x: uninstall Tapline (the settings stay), then run its MSI.

Unsafe code is limited to calls of Windows and to shared memory. Each block says why it is sound.
