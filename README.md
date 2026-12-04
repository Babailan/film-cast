# film-cast

Cast local video files to Chromecast, Google TV, Android TV and TVs with
Google Cast built in, from Windows (Linux/macOS should work too).

- **Plays almost anything.** Formats the TV can't play are converted on the fly;
  formats it can play are only repackaged, so 4K HEVC/HDR stays bit-for-bit.
- **Instant start.** Playback begins after the first ~12 seconds are ready.
- **Seeking**, pause, volume, sidecar subtitles (`.srt` / `.vtt`).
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
They need GStreamer's `bin` folder on `PATH` at run time (`env.ps1` does that).

## Use

```powershell
film-cast devices                                  # list Cast devices
film-cast probe "Movie.mkv"                        # show streams and the conversion plan
film-cast cast "Movie.mkv" -d "Living Room"        # cast; keys: p, s 1:02:30, +30, -10, v 40, q
film-cast cast "Movie.mkv" --start 45:00 --audio 1 # start position and audio track
film-cast-gui                                      # desktop app (drag files in)
```

The first time, Windows Firewall asks whether film-cast may accept incoming
connections. Allow it on **private networks**; the TV fetches the stream from
port 42080.

Subtitles: put `Movie.srt` (or `Movie.en.srt`, `Movie.vtt`) next to `Movie.mkv`.

### What gets converted

| Source | Sent to the TV |
|---|---|
| H.264 8-bit, ≤ device resolution | copied |
| HEVC 8/10-bit (device with HEVC) | copied |
| HEVC on an older Chromecast, VP9, AV1, MPEG-2, VC-1, 10-bit H.264, interlaced, > 60 fps | H.264 (x264) |
| AAC | copied |
| AC-3, E-AC-3, DTS, TrueHD, FLAC, Opus, … | AAC stereo |

If the TV rejects a copied HEVC stream, film-cast automatically retries with H.264.

## Troubleshooting

- `RUST_LOG=film_cast=debug` for detailed logs; `GST_DEBUG=3` for GStreamer.
- `film-cast test-stream Movie.mkv --keep out` converts without a TV and keeps
  the HLS output for inspection.
- "TV did not request any data": check the firewall rule for port 42080.

## License

MIT. film-cast uses GStreamer (LGPL); the x264 plugin is GPL.
Google Cast is a trademark of Google LLC; this project is not affiliated with Google.
