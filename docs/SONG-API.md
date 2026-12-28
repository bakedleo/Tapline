# Song API and the Apple Music link

Tapline knows what each AirPlay receiver is playing. It can look up the track's Apple Music link and answer chat bots such as Streamer.bot, so a `!song` command can post the title, artist and link.

All of this is under **Song sharing** in the Tapline app.

## The Apple Music link

When a track with a title starts, Tapline looks it up in **Apple's catalogue** (iTunes Search API). It only accepts a result whose title and artist match. Remaster, live and "feat." tags are ignored, and "&" matches "and". If the normal search misses the track, Tapline searches by the title alone, then through the artist's whole catalogue.

The link is the short song address, `https://music.apple.com/song/<id>`. Apple sends each visitor to their own country's store.

Results are cached for the last 500 tracks. Failed lookups are retried after two minutes. Tracks Apple doesn't know (DJ mixes, podcasts, local files) get no `link`, and the chat text switches to the "without a link" version.

Turn **Look up the Apple Music link** off to keep everything local. Only the title, artist and country are sent, never anything about you or your PC.

## Asking for the song

There are three ways in. All of them listen on this PC only (127.0.0.1), unless **Allow other computers** is on.

### HTTP (best for Streamer.bot)

Default port **8765**.

| Address | Answer |
|---|---|
| `http://127.0.0.1:8765/song.txt` | The chat text, e.g. `Now playing: I Like My People Weird by Haute & Freddy · https://music.apple.com/song/1862829998` |
| `http://127.0.0.1:8765/song` | The song as JSON (below) |
| `http://127.0.0.1:8765/receivers` | The receivers: `[{"id":"vf6vswly","name":"Studio","playing":true}]` |

Add `?receiver=Studio` (a name or an id) to pick a receiver. Without it you get the receiver that is playing (if none is, one with a paused song, else the first). `/song?format=text` is the same as `/song.txt`.

JSON answer:

```json
{
  "receiver": "Studio",
  "receiverId": "vf6vswly",
  "playing": true,
  "title": "I Like My People Weird",
  "artist": "Haute & Freddy",
  "album": "Dangerous Summer",
  "lookup": "found",
  "link": "https://music.apple.com/song/1862829998",
  "text": "Now playing: I Like My People Weird by Haute & Freddy · https://music.apple.com/song/1862829998"
}
```

* `lookup` is `found`, `pending` (still looking, ask again in a second), `notFound`, `error` or `off`.
* `text` is the chat message from your templates.

### UDP

Default port **8766**. Send one datagram; the answer goes back to the address and port it came from.

| Send | Answer |
|---|---|
| `!song` or `song` | The chat text |
| `song Studio` | The chat text for that receiver |
| `{"request":"song","receiver":"Studio","format":"json"}` | The JSON above (`"format":"text"` for the chat text) |
| `receivers` or `{"request":"receivers"}` | The receivers list |

Unknown receiver: `{"error":"unknown receiver"}`.

### Push to Streamer.bot on each new track

Turn on **Run a Streamer.bot action on each new track**. Tapline then sends Streamer.bot's own UDP request to its UDP server (default 127.0.0.1:4242) once per track, after the link is found or after 5 seconds without them:

```json
{"request":"DoAction","action":{"name":"Tapline song"},"args":{"title":"...","artist":"...","album":"...","link":"...","text":"...","receiver":"...","playing":true}}
```

In Streamer.bot, turn on **Servers/Clients > UDP Server** and create an action with the same name. Its arguments are `%title%`, `%artist%`, `%link%`, `%text%` and so on. **Test** in the app sends the current song once.

### Why HTTP as well as UDP

Streamer.bot can't send a UDP packet and wait for the reply without a C# script. Its own UDP server only *receives* actions. Its built-in **Fetch URL** sub-action does an HTTP GET and stores the answer in a variable, optionally parsed as JSON. So HTTP is the no-code way to pull the song for `!song`, and UDP stays available for other tools and for the push above.

## Streamer.bot `!song`, ready to use

1. **Commands** tab: right-click > **Add**. Name `Song`, command `!song`, enabled. Pick the action below.
2. **Actions** tab: right-click > **Add**, name it `Song`. Add these sub-actions:
   1. **Core > Network > Fetch URL**
      * URL: `http://127.0.0.1:8765/song.txt` (add `?receiver=Studio` to always ask the same receiver)
      * Variable Name: `song`
      * Parse result as JSON: off
   2. **Twitch > Chat > Send Message to Channel** (or YouTube / Kick): `%song%`

That's it: `!song` answers with your chat text.

To build the message in Streamer.bot instead, use `http://127.0.0.1:8765/song` with **Parse result as JSON** on, and send for example:

```
🎵 %song.title% by %song.artist% | Apple Music: %song.link%
```

The Now Playing overlay in OBS can also pop up whenever someone asks: set its **Show** to *When a chat bot asks, !song*, or to *When the track changes or a chat bot asks* for both.

### C# (UDP), if you prefer an Execute C# Code sub-action

```csharp
using System.Net;
using System.Net.Sockets;
using System.Text;

public class CPHInline
{
    public bool Execute()
    {
        using var udp = new UdpClient();
        udp.Client.ReceiveTimeout = 2000;
        var ask = Encoding.UTF8.GetBytes("!song");
        udp.Send(ask, ask.Length, "127.0.0.1", 8766);
        IPEndPoint from = null;
        var text = Encoding.UTF8.GetString(udp.Receive(ref from));
        CPH.SendMessage(text);
        return true;
    }
}
```

## Chat text templates

Placeholders: `{title}`, `{artist}`, `{album}`, `{link}` (Apple Music) and `{receiver}`. There are three templates: with a link, without a link, and nothing playing.

## Settings

`%ProgramData%\Tapline\config.json`, section `share`:

| Key | Default |
|---|---|
| `lookup` | `true` |
| `country` | `""` (this PC's region) |
| `chatText` | `Now playing: {title} by {artist} · {link}` |
| `chatTextNoLink` | `Now playing: {title} by {artist}` |
| `notPlayingText` | `Nothing is playing right now.` |
| `lan` | `false` |
| `http` | `{"enabled": true, "port": 8765}` |
| `udp` | `{"enabled": true, "port": 8766}` |
| `announce` | `{"enabled": false, "host": "127.0.0.1", "port": 4242, "action": "Tapline song"}` |

**Advanced > Health** shows whether each port is listening. A port already in use shows up there.
