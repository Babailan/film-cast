# film-cast

Cast local video files to Chromecast, Google TV, Android TV and TVs with
Google Cast built in, from Windows (Linux/macOS should work too).

![Film Cast: the video library, the selected video's audio and subtitles, and the player bar, casting to a TV](docs/screenshot.png)

- **Plays almost anything.** Formats the TV can't play are converted on the fly;
  formats it can play are only repackaged, so 4K HEVC/HDR stays bit-for-bit.
- **Instant start.** Playback begins after the first ~12 seconds are ready.
- **Full quality.** Video the TV can play is remuxed bit-for-bit; video that must be
  converted keeps its source resolution (GPU encoder: NVIDIA, AMD or Intel; x264 otherwise).
- **Subtitles:** embedded text tracks (SRT, ASS/SSA, WebVTT, mov_text), sidecar
  `.srt` / `.vtt` files, and any subtitle files you add, switchable during playback. Image subtitles (PGS, VobSub, DVB)
  are burned into the picture, which converts the video to H.264 while they are on
  (on a 4K file that needs a fast GPU encoder, and starting and skipping get slower).
- **Picks up where you left off:** the app reopens on the last video and offers to
  resume each one from where it stopped.
- **Seeking** anywhere, also with the TV's own remote, landing on the exact second;
  pause, volume, audio track switching.
- **Desktop app and CLI.** A library of your videos with thumbnails, a TV picker,
  and a player bar; or `film-cast cast` from a terminal.
- No accounts, no cloud: your computer serves the stream to the TV over your LAN.
- **Nothing written to disk.** Each piece is converted just before the TV asks for it,
  held in memory for a few seconds and dropped once sent.

How it works is described in [ARCHITECTURE.md](ARCHITECTURE.md).

## Install

Download **`film-cast-setup-<version>.exe`** from
[Releases](https://github.com/Babailan/film-cast/releases) and run it. That's all:
GStreamer, FFmpeg and the Visual C++ runtime are bundled, so nothing else needs to be
installed. The installer adds film-cast to the Start Menu, optionally to the desktop,
allows it through Windows Firewall, and can be removed from
Settings > Apps.

No admin rights? Download `film-cast-win64.zip` instead, unzip it anywhere and run
`film-cast-gui.exe`.

You need Windows 10 or 11 (64-bit), and the computer and the TV on the same network.

## Build from source

Only needed if you want to change film-cast. Building needs:

- [Rust](https://rustup.rs) (stable, MSVC toolchain on Windows)
- [GStreamer](https://gstreamer.freedesktop.org/download/) 1.24 or newer,
  **MSVC x86_64, complete install including development files**.
  `winget install gstreamerproject.gstreamer` works.
- [Node.js](https://nodejs.org) 20 or newer, for the desktop app's front end.

```powershell
cd app; npm install; npm run build; cd ..   # desktop app UI (Svelte) -> app\dist
. .\env.ps1                                  # finds GStreamer, sets PKG_CONFIG_PATH / PATH
cargo build --release --workspace
```

Binaries: `target\release\film-cast.exe` (CLI) and `target\release\film-cast-gui.exe`.
These development builds use the installed GStreamer (default install folders,
`GSTREAMER_1_0_ROOT_MSVC_X86_64`, or `PATH`). `film-cast.bat` also starts the app.

The desktop app is [Tauri](https://tauri.app) 2 with a [Svelte](https://svelte.dev) 5,
Tailwind CSS and [shadcn-svelte](https://shadcn-svelte.com) front end in `app\`; its Rust side,
`app\src-tauri`, calls the same library as the CLI. The built UI is embedded in
the exe, so after changing `app\src` run `npm run build` in `app\` and rebuild.
The theme is the `filmcast` block in `app\src\app.css`.

### Package and installer

```powershell
.\package.ps1        # builds, then writes the installer, the zip and dist\film-cast\
```

Outputs in `dist\`:

| File | What it is |
|---|---|
| `film-cast-setup-<version>.exe` | installer (needs [NSIS](https://nsis.sourceforge.io) 3: `winget install NSIS.NSIS`) |
| `film-cast-win64.zip` | portable version |
| `film-cast\` | the packaged folder both are made from |

The package carries its own GStreamer, FFmpeg and Visual C++ runtime DLLs in
`gstreamer\` (about 83 MB; 23 MB installer, 32 MB zip), with only the plugins
film-cast uses. A bundled copy ignores any installed GStreamer. Licences of the
bundled parts are in `THIRD-PARTY.txt` (x264 is GPL; delete `gstx264.dll` to ship
without it). The installer script is `installer\film-cast.nsi`.

To add a plugin, add its name to `$Plugins` in `package.ps1`. Its DLL
dependencies are found automatically.
## Use

The desktop app is the Start Menu entry. The command-line tool is `film-cast.exe` in the install folder
(`C:\Program Files\film-cast`):

```powershell
film-cast devices                                  # list Cast devices
film-cast probe "Movie.mkv"                        # show streams and the conversion plan
film-cast cast "Movie.mkv" -d "Living Room"        # keys: p, s 1:02:30, +30, -10, v 40, t 2, a 1, q
film-cast cast "Movie.mkv" --start 45:00 --audio 1 # start position and audio track
film-cast subs "Movie.mkv"                         # list subtitle tracks
film-cast subs "Movie.mkv" 2 > movie.vtt           # export embedded track 2 as WebVTT
film-cast cast "Movie.mkv" --subs 2                # cast with embedded subtitle track 2 (or off, file)
film-cast-gui "Movie.mkv"                          # desktop app, with files in its library
```

The installer already allows film-cast through Windows Firewall. With the zip or a
source build, Windows asks the first time whether film-cast may accept incoming
connections: allow it on **private networks**; the TV fetches the stream from
port 42080.

Subtitles: embedded text tracks appear in the desktop app’s side panel and in
`film-cast subs`. A sidecar `Movie.srt` (or `Movie.en.srt`, `Movie.vtt`) next to
`Movie.mkv` is picked up automatically; other files can be added per video with
**Add subtitle file…** in the side panel, or by dropping them on the window. Subtitles are streamed in 6-second chunks
alongside the video, so casting starts right away (nothing is read in advance) and
switching tracks is instant, from film-cast or from the TV's own menu.

### What gets converted

| Source | Sent to the TV |
|---|---|
| H.264 8-bit, ≤ device resolution | copied |
| HEVC 8/10-bit (device with HEVC) | copied |
| HEVC on an older Chromecast, VP9, AV1, MPEG-2, VC-1, 10-bit H.264, interlaced, > 60 fps | H.264 at the source resolution (GPU or x264) |
| AAC | copied |
| AC-3, E-AC-3, DTS, TrueHD, FLAC, Opus, … | AAC stereo |

If the TV rejects a copied HEVC stream, film-cast automatically retries with H.264.

## Updates and announcements

At start-up (at most every 12 hours) the desktop app reads two things from GitHub,
and shows a banner under the top bar for what applies:

- the [latest release](https://github.com/Babailan/film-cast/releases/latest): if its
  tag (`v0.2.0`) is newer than the app, "Film Cast 0.2.0 is out" with a Download button;
- [`announcements.json`](announcements.json) on `master`, for any other news.

An installed copy (not the zip) updates itself: it downloads the new installer in the
background, checks its signature, and **Restart and update** installs it (Windows asks
for permission once) and starts the new version.

Each notice can be dismissed and does not come back. No server of our own is involved,
but GitHub sees the request (your IP address); turn it off in the app menu (click
**Film Cast**, top left) → **Check for updates**. **About Film Cast** in the same menu
shows the version and checks for a new one on request.

To post an announcement, edit `announcements.json` on `master`:

```json
{
  "announcements": [
    {
      "id": "2026-12-hevc-fix",
      "message": "HEVC on some Sony TVs stutters in 0.1.0; 0.1.1 fixes it.",
      "level": "warning",
      "link": "https://github.com/Babailan/film-cast/releases/latest",
      "link_text": "Get 0.1.1",
      "until": "2027-01-31",
      "max_version": "0.1.0"
    }
  ]
}
```

`id` and `message` are required; a new `id` shows again to everyone who dismissed an
older one. `level` is `info` (default) or `warning`. `link` must start with
`https://github.com/Babailan/film-cast/` (the app opens nothing else). `from` / `until`
(dates, `YYYY-MM-DD`) and `min_version` / `max_version` limit who sees it. Raw GitHub
files are cached for a few minutes, and the app checks at most every 12 hours.

### Signing releases

The app installs only an installer signed with the project's update key.
`package.ps1` signs `film-cast-setup-<version>.exe` (writing `.exe.sig`) with the
private key in `%USERPROFILE%\.film-cast\update-signing-key.pem` (or
`FILM_CAST_UPDATE_KEY`); upload both files to the release. Keep the key secret and
backed up: without it, installed copies can't update themselves and users have to
download the next version by hand. The public key is in `app/src-tauri/src/update.rs`;
`node scripts/update-signing.mjs keygen` makes a new pair. To try an update without
publishing, serve `v<version>/film-cast-setup-<version>.exe` and its `.sig` over HTTP
and start the app with `FILM_CAST_UPDATE_URL=http://127.0.0.1:<port>`.

## Troubleshooting

- **Log files:** every run writes to `%LOCALAPPDATA%\film-cast\logs`
  (`app.YYYY-MM-DD.log` for the desktop app, `cli.YYYY-MM-DD.log` for the command line;
  the last 14 days are kept). The log button in the app's top bar opens the folder.
  While casting, a heartbeat line every minute records the TV's state and position,
  how far conversion is ahead, the data rate and memory use; stalls, long buffering,
  lost connections, TV errors and GStreamer warnings are logged as they happen.
  Attach the log when reporting a problem.
- `FILM_CAST_LOG=film_cast=trace` writes every request and Cast message to the log file;
  `RUST_LOG=film_cast=debug` shows more on the console; `GST_DEBUG=3` gives GStreamer's
  own output instead of routing it to the log.
- `FILM_CAST_STREAM=event` streams the older growing playlist instead of the full-length one.
- `film-cast serve Movie.mkv` serves the stream the TV would get, for a browser player
  (`--subs N` burns in image track N, as `cast` would).
- `FILM_CAST_ENCODER=x264enc` forces the CPU encoder if a GPU encoder misbehaves.
- `film-cast test-stream Movie.mkv --keep out` converts without a TV and keeps
  the HLS output for inspection.
- "TV did not request any data": check the firewall rule for port 42080.

## License

MIT. film-cast uses GStreamer (LGPL); the x264 plugin is GPL.
Google Cast is a trademark of Google LLC; this project is not affiliated with Google.
