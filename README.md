# film-cast

Cast local video files to Chromecast, Google TV, Android TV and TVs with
Google Cast built in, from Windows (Linux/macOS should work too).

- **Plays almost anything.** Formats the TV can't play are converted on the fly;
  formats it can play are only repackaged, so 4K HEVC/HDR stays bit-for-bit.
- **Instant start.** Playback begins after the first ~12 seconds are ready.
- **Full quality.** Video the TV can play is remuxed bit-for-bit; video that must be
  converted keeps its source resolution (GPU encoder: NVIDIA, AMD or Intel; x264 otherwise).
- **Subtitles:** embedded text tracks (SRT, ASS/SSA, WebVTT, mov_text) and sidecar
  `.srt` / `.vtt` files, switchable during playback. Image subtitles (PGS, VobSub) are
  listed but not shown yet.
- **Seeking**, pause, volume, audio track switching.
- **CLI and desktop app.**
- No accounts, no cloud: your computer serves the stream to the TV over your LAN.

How it works is described in [ARCHITECTURE.md](ARCHITECTURE.md).

## Requirements

- [Rust](https://rustup.rs) (stable, MSVC toolchain on Windows)
- [GStreamer](https://gstreamer.freedesktop.org/download/) 1.24 or newer,
  **MSVC x86_64, complete install including development files**.
  `winget install gstreamerproject.gstreamer` works.
- The computer and the TV on the same network.

## Build

```powershell
. .\env.ps1          # finds GStreamer and sets PKG_CONFIG_PATH / PATH
cargo build --release
```

Binaries: `target\release\film-cast.exe` (CLI) and `target\release\film-cast-gui.exe`.
They find GStreamer on their own (default install folders, `GSTREAMER_1_0_ROOT_MSVC_X86_64`, or `PATH`), so you can double-click them. `film-cast.bat` also starts the app.

## Package (runs without GStreamer installed)

```powershell
.\package.ps1        # builds, then writes dist\film-cast\ and dist\film-cast-win64.zip
```

The package carries its own GStreamer, FFmpeg and Visual C++ runtime DLLs in
`gstreamer\` (about 83 MB, 32 MB zipped), with only the plugins film-cast uses.
Unzip it anywhere and run `film-cast-gui.exe`. A bundled copy ignores any
installed GStreamer. Licences of the bundled parts are in `THIRD-PARTY.txt`
(x264 is GPL; delete `gstx264.dll` to ship without it).

To add a plugin, add its name to `$Plugins` in `package.ps1`. Its DLL
dependencies are found automatically.

## Use

```powershell
film-cast devices                                  # list Cast devices
film-cast probe "Movie.mkv"                        # show streams and the conversion plan
film-cast cast "Movie.mkv" -d "Living Room"        # keys: p, s 1:02:30, +30, -10, v 40, t 2, a 1, q
film-cast cast "Movie.mkv" --start 45:00 --audio 1 # start position and audio track
film-cast subs "Movie.mkv"                         # list subtitle tracks
film-cast subs "Movie.mkv" 2 > movie.vtt           # export embedded track 2 as WebVTT
film-cast cast "Movie.mkv" --subs 2                # cast with embedded subtitle track 2 (or off, file)
film-cast-gui                                      # desktop app (drag files in)
```

The first time, Windows Firewall asks whether film-cast may accept incoming
connections. Allow it on **private networks**; the TV fetches the stream from
port 42080.

Subtitles: embedded text tracks appear in the desktop appâ€™s **Tracks** panel and in
`film-cast subs`. A sidecar `Movie.srt` (or `Movie.en.srt`, `Movie.vtt`) next to
`Movie.mkv` is picked up automatically. Subtitles are streamed in 6-second chunks
alongside the video, so casting starts right away (nothing is read in advance) and
switching tracks is instant, from film-cast or from the TV's own menu.

### What gets converted

| Source | Sent to the TV |
|---|---|
| H.264 8-bit, â‰¤ device resolution | copied |
| HEVC 8/10-bit (device with HEVC) | copied |
| HEVC on an older Chromecast, VP9, AV1, MPEG-2, VC-1, 10-bit H.264, interlaced, > 60 fps | H.264 at the source resolution (GPU or x264) |
| AAC | copied |
| AC-3, E-AC-3, DTS, TrueHD, FLAC, Opus, â€¦ | AAC stereo |

If the TV rejects a copied HEVC stream, film-cast automatically retries with H.264.

## Troubleshooting

- `RUST_LOG=film_cast=debug` for detailed logs; `GST_DEBUG=3` for GStreamer.
- `FILM_CAST_ENCODER=x264enc` forces the CPU encoder if a GPU encoder misbehaves.
- `film-cast test-stream Movie.mkv --keep out` converts without a TV and keeps
  the HLS output for inspection.
- "TV did not request any data": check the firewall rule for port 42080.

## License

MIT. film-cast uses GStreamer (LGPL); the x264 plugin is GPL.
Google Cast is a trademark of Google LLC; this project is not affiliated with Google.
