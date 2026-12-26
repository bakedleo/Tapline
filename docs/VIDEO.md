# Video

One receiver takes music, the screen of an iPhone and the videos of apps (YouTube). The branch
`video-experiment` has the test program from before (`TaplineService --video-test`), where everything is in one
process.

## The three kinds

| What | Stream | Who plays it |
| --- | --- | --- |
| Music | 103, 96 | the engine, as in 0.3.1 |
| Screen | 110: H.264 over TCP; its sound 96: AAC over UDP, each packet three times | `tapline-screen` (`Screen`); the sound is a session of the engine (`video/sound.rs`) |
| Video of an app | 130: commands only | `tapline-screen` (`Player`): the player of Windows |

A new one ends the one before: sound by the session of the receiver, pictures by the turn for the one window
(`Stage`), videos of apps by both.

**Screen.** The time of the pictures and of the sound is the phone's (NTP, `video/ntp.rs`). A picture is shown at
once. The sound is played as early as the output allows, but not before the picture: about a tenth of a second
after it on the usual shared output.
Every second the phone tells which sample is due when. A signal that is off by more than 10 ms isn't followed until
the third that agrees with it: following is a gap in the sound (`Schedule` in `video/sound.rs`). The log says why the
sound began again: the first five times, then once in ten minutes. `tools/sender.mjs` can send wrong signals:
`--wrong-time`, `--time-jump`, `--late-time`.

**Videos of apps.** The phone has the playlists, the parts are in the internet. The player of Windows never
gets an address of either: `video/hls.rs` reads the playlists, keeps H.264 and AAC, and writes new ones with
addresses of ours (`http://tapline.invalid/…`). Every request of the player comes to us (`IHttpFilter`):
playlists are asked for on the event channel of the phone (`video/queue.rs`), parts are fetched by
`video/fetch.rs`: https only, public addresses only, checked after DNS, after connecting and after each
redirect, without cookies, sign-ins or a proxy. The player would load the
whole video at once, so a part that is more than a minute ahead waits, but at most 20 seconds: in a pause the
player slowly loads on, into memory. Nothing is written to the disk. Videos with copy protection
(`EXT-X-KEY`) are refused, and so is a single file (mp4).

The player of Windows now and then hangs for good if it's told to jump while it opens. So a video that doesn't
begin at its beginning first opens, then jumps, then plays. If the player still doesn't go on though it has everything
it asked for, it's begun again at its place after 5 seconds, three times at most.

**The size of an app's video** is chosen by us (`video/sizes.rs`), not by the player: `Stream` tells it the one size
it may take (`DesiredMinBitrate` = `DesiredMaxBitrate`). Left alone it begins with the smallest one, and its idea of the
speed counts the time we let it wait: at 50 Mbit/s it falls to the bitrate of the video within half a minute.

- We measure while a part comes, without any waiting. The speed is remembered for 15 minutes, for the next video, too.
- Nothing known: the largest size of H.264, else the largest that needs 1/1.3 of the speed.
- A part that would take too long is given up, and the same seconds are fetched in a size that fits. If the player has
  asked for the old size already, it gets the same seconds of the other one: each part can be decoded by itself.
- Down when there is less than what is needed, at once with little in store; up with half as much again as needed.
- The size of the window, or of the source in OBS, plays no part.
- The log has the list of the phone in its order, each change with the speed, the seconds in store and the reason,
  and the moment when it's seen.

**What the phone asks** (`property` requests, `video/queue.rs`): `playbackAccessLog` has one entry for each size that
was played, with the field names of an Apple TV (playlist address as the phone gave it, bytes, seconds, measured speed, bitrate,
stalls), `playbackErrorLog` is empty, `selectedMediaArray` is what the phone has set. Others are answered without a
value. Whether an app shows any of this is up to the app.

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

In its corner it stands in one stack with Porchlight's camera windows, or those of any app that follows
[popup-stack.md](popup-stack.md) (`stack.rs`): nobody covers anybody, and when one closes, the others move up. There is
no connection between the apps: each window carries its place in properties of its own, and each app moves only its own windows.
Dragged out, the window stays where it is dropped; near the stack an outline (`mark.rs`) shows where it would go
in. In the centre, in full screen and with "OBS only" it takes no part in the layout. `tools/popup-stack-check.ps1` tries all that
with a second program in the part of Porchlight.

The mini player of the app stands in the same stack, on the screen and in the corner of the video window (at the bottom
right if that is the centre). It is another process and another kind of window, but the same code: `stacked.rs` has what a
window in a stack does, `hold.rs` whether somebody holds it (from the press on: then nothing else moves it), and `app/src/mini.rs`
joins both to the window of Slint. Dragged out, it stays there also the next time (`miniPlayerInStack`, `miniPlayerX`, `miniPlayerY`
in `app.json`), until somebody drops it in the stack or takes "Back to Stack" in its menu (right mouse button). A place that an
earlier version saved stays, unless it is the one where that version put it by itself.

The thread of the window only says what the controls look like (`controls.rs`, a list of shapes). Whoever draws
the picture draws them over it, with the same `Present`: the shapes become a texture only when they change
(`overlay.rs`, Direct2D), and the renderer blends it. If the picture stands still, the drawing thread looks every 15 ms whether
something has changed. So the controls cost a mirrored picture nothing when they aren't there.

The volume and "sound off" of the window belong to the window: they don't change the volume of the receiver, and the
next window begins with the sound on. As with the volume of the phone, what OBS gets of a mirrored screen isn't changed.

**Closing it** (button, menu, Ctrl+W, Alt+F4) ends what is shown, unless a source in OBS takes the pictures: then the window
only goes away, and the button says so. It stays away for this session, which is one mirrored screen or one play queue of an app with
all its videos and changes of quality; the next one has its window again. Ten seconds after the last look
of OBS a session without a window that somebody has closed ends. The popup of the tray icon has "Show Video" and "Stop Video" meanwhile
(`video.show` and `video.stop` of the service): right under the song, or in its place if there is none, also with
"OBS only".

**The phone** has to notice it, too. A mirrored screen that somebody ends here (the window, "Stop Video", or OBS as
above) ends with its whole connection: the receiver closes picture, sound, event channel and control connection, as
if it had been switched off (`engine/src/video/ending.rs`). A video of an app is told as stopped, and its connection
stays; but if the phone mirrors its screen as well, that ends, too: else it would go back to it, and the
window would open again. What takes the window from something else, or a video program that fails, ends nothing more
than before. The log says who ended it (`MIRRORING: ended here`), and if the phone is back within 5 seconds.
For this the program sends two messages: `Gone` and a status with `Closed` mean that somebody has closed it, one of them
alone that it isn't shown any more.

## Video in OBS

The plugin has a third source, "Tapline Video" (`tapline_airplay_video`, `obs-plugin/src/tapline-video.cpp`): the
picture of a mirrored screen or of an app video, without the controls of the window, and its sound (since 0.1.29).

### The picture

The video program gives out finished pictures (`screen/src/share.rs`), so nothing that comes from the network is
decoded in OBS. `shared/include/tapline/video_ring.h` is the contract:

- `Local\TaplineVideo`, a small shared memory, says what is there: version, receiver, size, number of the ring, and for
  each picture its number and the time at which it is due. The source writes there that somebody looks (only while OBS
  shows it somewhere, and for a second after that), and which graphics card OBS uses. Pictures are only made while somebody looks.
- The pictures are BGRA textures with a keyed mutex (`Local\TaplineVideoTexture.<process>.<ring>.<slot>`). If OBS uses
  another graphics card, or not Direct3D 11, they go through the memory (`Local\TaplineVideoPixels.<process>.<ring>`):
  slower, the same picture, and the source says so in its properties and in the log of OBS.
- A new size makes a new ring with a new number. The plugin checks every number it reads.
- Only the sign-in session of the user may open these objects, and nothing below medium integrity. Another program
  that this user runs can read them, as it can the screen.

The source has a steady size (1920 × 1080 unless chosen otherwise) and keeps the picture's own shape inside it, so a
turned phone doesn't move the scene. When nothing plays it is transparent; for a second the last picture stays, as a
phone ends its video and begins another one to change the quality.

### Without a window

"OBS only" on the page "Video" (`videoObsOnly`): the window stays hidden and nothing is drawn into it. The video is
accepted and played as always, whether OBS looks or not. It can be switched while something plays.

### Sound

Mirrored screens: through the ring of the receiver, as music. Videos of apps: the player of Windows plays them in the
video program, and doesn't give its samples out. So the sound is decoded a second time from the parts that pass
through our hands anyway (`screen/src/parts.rs`, `sound.rs`; the AAC decoder of Windows), and handed out a little before
the position of the player reaches it. The service puts it into the ring of the receiver. It isn't a recording of what
the program plays, which was the first plan: this way the volume of the phone and "sound off" of the window don't
change what OBS gets, as with music, and it needs no output device to work.

"Tapline Video" reads the same ring with the same code as "Tapline AirPlay" (`tapline-source.c`). Its setting "Sound":
"Automatic" gives sound while it shows a picture, unless a "Tapline AirPlay" source of the same receiver is active in OBS, or an older
"Tapline Video" which shows the same;
"Always" and "Never". The sources of the plugin know of each other (a list with a lock), and it's decided for each block of
10 ms, so nothing is heard twice or missing when a source comes or goes. It has a fader of its own, which never sets the volume of the phone.

### One clock

The performance counter of the PC, as in the ring of the sound and in OBS. Each picture has the time at which it is
due, and the source draws the newest one that is due at the time of OBS's frame. For a mirrored screen that is the time
the ring has for the sound of the same moment; with "Low latency" in the settings for OBS both go at once.

### How it's tested

The PC where this is built has no OBS, no graphics card and no speakers. A real OBS and a real graphics card were tried
elsewhere; two graphics cards in one PC were not.
`tools/obs-live` runs the real plugin in a stand-in for OBS with real textures (`obs-live-video.exe`), and measures how
far flashes and tones of `tools/sender.mjs --flash` are apart.
