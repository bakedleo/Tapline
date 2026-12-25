# Video (experiment, branch `video`)

One receiver takes music, the screen of an iPhone and the videos of apps (YouTube). The branch
`video-experiment` has the test program from before (`TaplineService --video-test`), where everything is in one
process.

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

What a phone or a server in the internet sends as a picture is never decoded in the service. The two traits
`ScreenHost` (`video/screen.rs`) and `VideoHost` (`video/stream.rs`) are the border:

- The **service** (account `NT SERVICE\Tapline`) keeps the connection to the phone: pairing, decryption, the queue,
  the clock, and the sound of a mirrored screen, whose AAC the engine decodes in Rust as that of music.
- The **video program** (`Tapline.exe --video`, crates `video` and `screen`) runs as the signed-in user. It has the
  window, the decoder and the player, and for the videos of apps also `Stream`, `hls` and `Fetcher`: playlists are
  read and parts are fetched with the rights of the user, not with those of the service. All receivers have
  one program and one window together: the last one who wants it gets it.
- The **tray app** starts it when the service asks for it (`video.start`), in a job which ends it with the app.
  It has no other part in it. A minute after the last picture the service lets the program end.

Between the service and the program is a named pipe with a random name, for one client, open to this user only;
the service checks the account and the session of who connects, the program the process of the service. The messages
are in `ipc/src/video.rs`. To the program: format, frames with their arrival time, open (address of the
first playlist, position, rate, volume, languages), rate, jump, volume, close, answers of the phone. Back: "I need
the playlist X", the status ten times a second, closed, the volume somebody has given to the sound of a screen, lines
for the log. Every message has a limit for its size, and the service treats what comes back as untrusted: a
playlist address goes only to the phone, numbers are limited.

When the app doesn't run, the phone is told at once: mirroring is refused, a video ends with an error. When
the program ends in the middle, the phone is told so, too, and the next video starts a new one. After four such ends in a
minute it isn't started for a while. Music isn't affected by any of this. With the switch "Video" off a receiver
announces exactly what 0.3.1 announces.

## The window

`screen/src/window.rs`. It looks and works like the camera windows of Porchlight, and parts of it come from there
(`src/app/camview.rs`, `src/app/overlay.rs`, `src/core/layout.rs`; MIT License, Copyright (c) 2026 Porchlight
contributors): only the picture, round corners, 12 units (1/96 inch) from the edges of the work area, controls that come with the
mouse and go 2.6 seconds after it rests. It never takes the focus by itself. Screen, corner, size and "always on
top" come from the settings; what somebody changes at the window lasts until it closes. A video that ends and
begins again within four seconds, as with another quality, is the same window for that.

The thread of the window only says what the controls look like (`controls.rs`, a list of shapes). Whoever draws
the picture draws them over it, with the same `Present`: the shapes become a texture only when they change
(`overlay.rs`, Direct2D), and the renderer blends it. If the picture stands still, the drawing thread looks every 15 ms whether
something has changed. So the controls cost a mirrored picture nothing when they aren't there.

The volume and "sound off" of the window belong to the window: they don't change the volume of the receiver, and the
next window begins with the sound on. As with the volume of the phone, what OBS gets of a mirrored screen isn't changed.

## Video in OBS (design, not built)

Wanted: a source per receiver in the plugin that exists, with the picture of a mirrored screen or of an app video,
in step with the sound, also when no window is open.

### How the picture gets there

| | (a) the compressed stream goes to the plugin | (b) finished pictures as shared textures |
| --- | --- | --- |
| Mirrored screen | yes | yes |
| Videos of apps | no: the player of Windows gives pictures, not the stream | yes |
| Decoding | once more, inside OBS | once, where it is done today |
| A damaged stream | reaches a decoder in OBS: a crash ends the recording | stays in the video program |
| The picture and OBS | a decoder and colours in C in the plugin | OBS draws a texture |
| Two graphics cards | doesn't matter | the textures have to be on the card of OBS |
| Without a card, or if sharing fails | works | needs a slower way, through memory |

**Recommended: (b).** One source has to show both kinds, and only (b) can. It also keeps everything that comes from the
network out of OBS.

- The video program draws each picture once more, in its own size and without controls, into a ring of shared BGRA textures
  (named NT handles with a keyed mutex; about 8 of them, fewer above 2560 × 1440, because of the memory). It does so only while a source of
  this receiver exists in OBS. The window draws first: OBS mustn't cost the window time.
- A small shared memory of the user says what is there: a version, the size, the number of the ring, and per texture its number and its
  time. The service adds its name to the list of receivers which the plugin reads already. The plugin checks every
  number in it, as OBS may run as administrator and the program doesn't.
- The plugin writes there which graphics card OBS uses, and that somebody looks. If it isn't the card of the
  program, the pictures go through the memory: slower, but the same picture. A new size makes a new ring with a
  new number.
- The source is `tapline_airplay_video`, "Tapline AirPlay Video": receiver, and what it shows when nothing plays
  (nothing, or the last picture). It draws the texture in its own size; everything else is OBS's own.

### Without a window

The settings get the third way "Only in OBS": the program draws only into the ring. With the window on, closing it
goes on as today (it ends the mirroring), unless a source in OBS shows the same receiver: then only the
window goes.

### Sound

Mirrored screens: their sound reaches OBS today, through the ring of the receiver. Videos of apps: the player of Windows
plays it in the video program, and OBS gets none of it. Ways to get it:

1. **The program records itself** (WASAPI, loopback of one process) and sends the samples to the service, which puts them into
   the ring of the receiver as if they were music. Nothing in the plugin changes, and the source "Tapline AirPlay" that
   people have in their scenes plays them. Recorded is what is heard: with the sound off in the window, OBS has none
   either, and the volume of the phone counts. (A factor can undo the volume, but not silence.) Needs Windows 10 2004 or later.
2. An audio effect in the player: gets the samples before the volume, but Windows wants a registered class for it, and
   its timing isn't told.
3. Our own AAC decoder and our own player instead of the one of Windows: full control, by far the most work, and jumps, other
   qualities and staying in step would be ours, too.

**Recommended: 1**, and it can come before the picture. Until then OBS's own "Application Audio Capture" for
Tapline should do the same; not tried.

The samples cross the border to the service: a new message with a limit for its size (at most 100 ms of 48 kHz
stereo), a time that has to be near the present one, and numbers that have to be finite.

### One clock

The performance counter of the PC, as in the ring of the sound and in OBS. Each picture gets the time at which it is due,
and the source draws the newest one that is due at the time of OBS's frame.

- Mirrored screen: the window shows a picture at once, and the sound comes about a tenth of a second later. For OBS both are known on the
  clock of the phone, so a picture is due when its sound is; the service tells the program the present delay
  of the sound. That is what the ring is for: a tenth of a second is six pictures at 60 per second. With "Low latency"
  in the settings for OBS both go at once.
- Videos of apps: the player shows a picture when its sound is heard; the picture is due at that moment, and the recorded
  sound has the time of the recording plus the delay of the output, which Windows tells.

### In which order

1. The sound of the videos of apps (way 1). Useful by itself, without a new plugin.
2. The ring of textures and a test program that reads it: delay, load of the card, change of size, two cards.
3. The source in the plugin, with `tests/obs-harness`; then a real OBS with a real card.
4. "Only in OBS", and closing the window while OBS shows it.

Open until step 2: whether the functions of OBS for shared textures (`gs_texture_open_nt_shared`,
`gs_texture_acquire_sync`) are there in every OBS from 30 on, and what a recording card does to them. Neither OBS nor a real graphics
card is on the PC where this is built.

To decide first: whether the volume and "sound off" of the window may count for OBS with videos of apps (way 1 brings that along), and
whether the new source should be able to bring the sound along itself, for scenes without the source "Tapline AirPlay".
