# Song API and share links

Tapline knows what each AirPlay receiver is playing. It can look up share links for the track and answer chat bots such as Streamer.bot, so a `!song` command can post the title, artist and a link.

All of this is under **Song sharing** in the Tapline app.

## Share links

When a track with a title starts, Tapline looks it up online:

1. **Apple's catalogue search** (iTunes Search API) finds the track. Tapline only accepts a result whose title and artist match. Remaster, live and "feat." tags are ignored when it compares names.
2. **song.link** lists the same track on other services, using its public page for the Apple Music track. That usually covers Apple Music, iTunes, Amazon Music, Amazon, Deezer, TIDAL, Pandora, Napster, Yandex, Audius, Boomplay, Anghami and more. Its free API was retired in July 2026, so Spotify, YouTube, YouTube Music and SoundCloud only get direct links if you enter a **song.link API key** (song.link hands these out on request).
3. **Deezer's open search** fills in Deezer if song.link didn't have it.

When a service has no direct link, the song API gives a **search link** on that service instead (Spotify, Apple Music, YouTube, YouTube Music, Amazon Music, Deezer, TIDAL, SoundCloud), so `{spotify}` always leads somewhere useful.

Results are cached for the last 500 tracks. Failed lookups are retried after two minutes. Tracks Apple doesn't know (DJ mixes, podcasts, local files) get no `link`, and the chat text switches to the "without a link" version.

Turn **Look up share links online** off to keep everything local. Only the title, artist and country are sent, never anything about you or your PC.

## Asking for the song

There are three ways in. All of them listen on this PC only (127.0.0.1), unless **Allow other computers** is on.

### HTTP (best for Streamer.bot)

Default port **8765**.

| Address | Answer |
|---|---|
| `http://127.0.0.1:8765/song.txt` | The chat text, e.g. `Now playing: Fields of Versailles by Haute & Freddy · https://song.link/i/1862829996` |
| `http://127.0.0.1:8765/song` | The song as JSON (below) |
| `http://127.0.0.1:8765/receivers` | The receivers: `[{"id":"vf6vswly","name":"Studio","playing":true}]` |

Add `?receiver=Studio` (a name or an id) to pick a receiver. Without it you get the first receiver. `/song?format=text` is the same as `/song.txt`.

JSON answer:

```json
{
  "receiver": "Studio",
  "receiverId": "vf6vswly",
  "playing": true,
  "title": "Fields of Versailles",
  "artist": "Haute & Freddy",
  "album": "Dangerous Summer",
  "lookup": "found",
  "link": "https://song.link/i/1862829996",
  "links": { "appleMusic": "https://music.apple.com/...", "deezer": "https://www.deezer.com/track/3903223791", "tidal": "...", "amazonMusic": "..." },
  "search": { "spotify": "https://open.spotify.com/search/...", "youtube": "https://www.youtube.com/results?search_query=..." },
  "appleMusic": "https://music.apple.com/...",
  "spotify": "https://open.spotify.com/search/...",
  "youtube": "https://www.youtube.com/results?search_query=...",
  "deezer": "https://www.deezer.com/track/3903223791",
  "text": "Now playing: Fields of Versailles by Haute & Freddy · https://song.link/i/1862829996"
}
```

* `lookup` is `found`, `pending` (still looking, ask again in a second), `notFound`, `error` or `off`.
* Each service is also a top-level key (`spotify`, `youtube`, `deezer`, ...). That gives the direct link if there is one, or else a search link. Streamer.bot can then use `%song.spotify%` without walking into `links`.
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

Turn on **Run a Streamer.bot action on each new track**. Tapline then sends Streamer.bot's own UDP request to its UDP server (default 127.0.0.1:4242) once per track, after the links are found or after 5 seconds without them:

```json
{"request":"DoAction","action":{"name":"Tapline song"},"args":{"title":"...","artist":"...","album":"...","link":"...","text":"...","spotify":"...", "...": "..."}}
```

In Streamer.bot, turn on **Servers/Clients > UDP Server** and create an action with the same name. Its arguments are `%title%`, `%artist%`, `%link%`, `%text%` and so on. **Test** in the app sends the current song once.

### Why HTTP as well as UDP

Streamer.bot can't send a UDP packet and wait for the reply without a C# script. Its own UDP server only *receives* actions. Its built-in **Fetch URL** sub-action does an HTTP GET and stores the answer in a variable, optionally parsed as JSON. So HTTP is the no-code way to pull the song for `!song`, and UDP stays available for other tools and for the push above.

## Streamer.bot `!song`, ready to use

1. **Commands** tab: right-click > **Add**. Name `Song`, command `!song`, enabled. Pick the action below.
2. **Actions** tab: right-click > **Add**, name it `Song`. Add these sub-actions:
   1. **Core > Network > Fetch URL**
      * URL: `http://127.0.0.1:8765/song.txt` (add `?receiver=Studio` if you have several receivers)
      * Variable Name: `song`
      * Parse result as JSON: off
   2. **Twitch > Chat > Send Message to Channel** (or YouTube / Kick): `%song%`

That's it: `!song` answers with your chat text.

To build the message in Streamer.bot instead, use `http://127.0.0.1:8765/song` with **Parse result as JSON** on, and send for example:

```
🎵 %song.title% by %song.artist% | Spotify: %song.spotify% | Apple Music: %song.appleMusic% | All: %song.link%
```

The Now Playing overlay in OBS can also pop up whenever someone asks: set its **Show** to *Only when a chat bot asks (!song)*, or tick *Also when a chat bot asks for the song* with *When the track changes*.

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

Placeholders: `{title}`, `{artist}`, `{album}`, `{link}`, `{receiver}` and any service key (`{spotify}`, `{appleMusic}`, `{youtube}`, `{youtubeMusic}`, `{deezer}`, `{tidal}`, `{amazonMusic}`, `{soundcloud}`, ...). There are three templates: with a link, without a link, and nothing playing.

## Settings

`%ProgramData%\Tapline\config.json`, section `share`:

| Key | Default |
|---|---|
| `lookup` | `true` |
| `country` | `""` (this PC's region) |
| `songLinkKey` | `""` |
| `chatText` | `Now playing: {title} by {artist} · {link}` |
| `chatTextNoLink` | `Now playing: {title} by {artist}` |
| `notPlayingText` | `Nothing is playing right now.` |
| `lan` | `false` |
| `http` | `{"enabled": true, "port": 8765}` |
| `udp` | `{"enabled": true, "port": 8766}` |
| `announce` | `{"enabled": false, "host": "127.0.0.1", "port": 4242, "action": "Tapline song"}` |

**Advanced > Health** shows whether each port is listening. A port already in use shows up there.
