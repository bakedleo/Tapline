# Video (experiment, branch `video-experiment`)

One receiver takes music, the screen of an iPhone and the videos of apps (YouTube). This is how it works in the
test program (`TaplineService --video-test`), and how it is meant to be split up in a real version.

## The three kinds

| What | Stream | Who plays it |
| --- | --- | --- |
| Music | 103, 96 | the engine, as in 0.3.0 |
| Screen | 110: H.264 over TCP; its sound 96: AAC over UDP, each packet three times | `tapline-screen` (`Screen`); the sound is a session of the engine (`video/sound.rs`) |
| Video of an app | 130: commands only | `tapline-screen` (`Player`): the player of Windows |

A new one ends the one before: sound by the session of the receiver, pictures by the turn for the one window
(`Stage`), videos of apps by both.

**Screen.** The time of the pictures and of the sound is the phone's (NTP, `video/ntp.rs`). A picture is shown at
once. The sound is played as early as the output allows, but not before the picture: about a tenth of a second
after it on the usual shared output.

**Videos of apps.** The phone has the playlists, the parts are in the internet. The player of Windows never
gets an address of either: `video/hls.rs` reads the playlists, keeps H.264 and AAC, and writes new ones with
addresses of ours (`http://tapline.invalid/…`). Every request of the player comes to us (`IHttpFilter`):
playlists are asked for on the event channel of the phone (`video/queue.rs`), parts are fetched by
`video/fetch.rs`: https only, public addresses only, checked after DNS, after connecting and after each
redirect, without cookies, sign-ins or a proxy. The player would load the
whole video at once, so a part that is more than a minute ahead waits, but at most 20 seconds: in a pause the
player slowly loads on, into memory. Nothing is written to the disk. Videos with copy protection
(`EXT-X-KEY`) are refused, and so is a single file (mp4).

## Which process does what

What a phone or a server in the internet sends as media is never decoded in the service, which runs as
LocalSystem. The two traits `ScreenHost` (`video/screen.rs`) and `VideoHost` (`video/stream.rs`) are the border:

- The service keeps the connection to the phone: pairing, decryption, the queue, the clock, the sound.
- A process of the signed-in user, started by the tray app, has the window, `Stage`, `Screen`, `Player`, and for
  the videos of apps also `Stream`, `hls` and `Fetcher`: playlists are read and parts are fetched with the
  rights of the user, not with those of the service.
- Between them a named pipe, open to this user only (the service checks who connects, as with the pipe of the
  app). To the user's process: format, frames with their arrival time, open (address of the first playlist,
  position, rate, volume, languages), rate, jump, volume, close, answers of the phone. Back: "I need the
  playlist X", the status ten times a second, closed. Every message has a limit for its size, and the service
  treats what comes back as untrusted: a playlist address goes only to the phone, numbers are limited.
- When the user's process is missing or ends, the queue tells the phone that the video can't be played. Music
  isn't affected.
- AAC of a mirrored screen is decoded by the engine as the AAC of music is today, in Rust.

In the test program everything is in one process.
