# Tapline in Rust

The AirPlay engine, the Windows service and the app: Tapline since 0.3.0. The OBS plugin is in C and C++
(`../obs-plugin`). 0.1.x was the C++ version; its code is under the tag `v0.1.27`.

| Crate | What it is |
| --- | --- |
| `engine` | AirPlay 1 and 2 receiver: announcement, pairing, sessions, clocks, decoders, audio output |
| `ipc` | The pipe between the service and the app (`\\.\pipe\Tapline`), with its access rules |
| `service` | The Windows service: receivers, settings, the OBS feed, song links and the song API, updates |
| `app` | Settings, tray popup and mini player (Slint) |
| `screen` | The window for mirrored screens and videos, their decoding, and the pictures for OBS |
| `video` | The program that has this window (`Tapline.exe --video`): see [docs/VIDEO.md](../docs/VIDEO.md) |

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
- `tools\fetch-obs.ps1` gets the headers for the OBS plugin, `tools\build-plugin.cmd` builds it,
  `..\obs-plugin\tests\run.cmd` tests it.
- `tools/package.sh OBS_PLUGIN_FOLDER` makes the installer (Inno Setup 6; `installer/Tapline.iss` says how to try it
  without administrator rights). It signs Tapline's programs and the installers as "Zehner Software"
  (`tools/codesign.sh`); on a PC without that certificate they stay unsigned, and it says so.

## Updates

Test builds are built without the updater. The feature `updates` (of `tapline-service` and `tapline-app`) and
`tools/package.sh … updates` add it. Never put a test build on the releases page: the installed copies would take
it as an update.

A release: `tools/package.sh OBS_PLUGIN_FOLDER updates`, then `tools/sign-release.sh` (needs the release key of this
Windows user, of which `tools/export-release-key.ps1` makes a backup, and refuses files that aren't signed as "Zehner Software"), then a release with the tag `v<version>` and the files in `target/release-<version>`:
`Tapline-<version>-x64-setup.exe`, `Tapline-<version>-x64.msi`, `SHA256SUMS` and `SHA256SUMS.minisig`.

From 0.4.0 on a release isn't marked as a prerelease on the page, else copies with the old channel "stable" don't get
it.

A beta before that: its version in `Cargo.toml` ends with `-beta.3`, and the release is marked as a prerelease. It is
signed like a release, but **never has an MSI**: 0.1.x reads the number as 0.4.0.3 and would install it, whatever the
settings. Copies with "Also Offer Beta Versions" (`updates.betas`, off by default) get it as an update; the others,
and 0.3.x and the first two betas, which don't know such numbers, leave it alone. Everybody gets the final version.

The Setup.exe tries both programs before it changes anything, and again when they are installed. If an antivirus
program blocks one of them, the version from before stays, or the updater puts it back.

The MSI (`installer/Bridge.wxs`) is for the updater of 0.1.18 to 0.1.27, which takes nothing else. It is the same
version as an ordinary MSI update; the Setup.exe of the next release then replaces it. That updater looks at the
newest 20 releases, so one of them needs an MSI. Only 0.3.1 has the one that
leads here: **it has to stay among the newest 20 releases** (betas count, too). 0.4.0 has none; when 0.3.1 comes near the
end of the 20, the next release needs its own (`tools/package.sh … updates msi`), or betas have to go. Older versions have no updater: their users run the Setup.exe
once. The way back to 0.1.x: uninstall Tapline (the settings stay), then run its MSI.

GitHub: from 1.0.0 on the installed copies look for updates **only on GitHub** (github.com/bakedleo/Tapline), and
0.1.18 to 0.4.1 only on Forgejo. So a release goes to both: 1.0.0 or a later one has to be on Forgejo for the older
copies, and what isn't on GitHub reaches nobody who has 1.0.0. A release needs the Setup.exe, `SHA256SUMS` and
`SHA256SUMS.minisig` there, under exactly these names.

Forgejo's mirror brings the code and the tags to GitHub, but not the releases. `pwsh tools/github.ps1 -SetToken`
asks once for the address and the token. After a release, `pwsh tools/github.ps1 -Tag v1.0.0` waits for the mirror and
puts the notes and the unchanged files there (`-Show` only shows what it would do). On the dev PC a copy is kept at
`C:\dev\Tapline\github.ps1`, whichever branch the clones are on: after a change here, copy it there again.

Notices: `tools/licenses.mjs` (run by `tools/package.sh`) writes the copyright notices and licences of everything in
the programs next to them; the page "About" opens them. It stops if a package has no licence text. Code that is
taken over from elsewhere goes into its list, and into the credits of that page.

Unsafe code is limited to calls of Windows and to shared memory. Each block says why it is sound.
