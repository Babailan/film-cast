# film-cast architecture

film-cast casts local video files to Google Cast devices (Chromecast, Google TV,
Android TV, TVs with Cast built in). It converts the file on the fly into an
HLS stream and serves it from a small HTTP server on your computer; the TV
pulls the stream from there.

## Pipeline at a glance

```
            mDNS _googlecast._tcp
 [discovery] ───────────────────────────────► Google TV
      │                                          ▲   │
      ▼                                          │   │ GET master.m3u8,
 [media probe] ─► [stream plan] ─► [HLS session] │   │ video.m3u8, audio.m3u8,
   GStreamer        copy or          GStreamer   │   │ *.m4s, s{k}.m3u8 + .vtt
   Discoverer       transcode        pipeline    │   ▼
                                         │     [HTTP server :42080]
                                         ▼           ▲
                                    memory ──────────┘
 [cast client] ── TLS :8009, Cast v2 (protobuf frames) ──► LAUNCH CC1AD845,
                                                           LOAD, SEEK, PAUSE…
```

1. **Discovery** (`src/discovery.rs`): browses mDNS for `_googlecast._tcp.local.`
   and reads the device's friendly name (`fn`) and model (`md`) from its TXT record.
2. **Media probe** (`src/media.rs`): GStreamer `Discoverer` reads the container,
   video codec, profile, bit depth, size, frame rate, interlacing, audio tracks
   and duration.
3. **Stream plan** (`src/plan.rs`): decides per stream whether to **copy**
   (remux only) or **transcode**, using Google's published Cast media support.
   - Video is copied for 8-bit H.264 up to the device's resolution, and for HEVC
     (including 10-bit) when the device supports it. Everything else (VP9,
     AV1, MPEG-2, VC-1, interlaced, over 60 fps, 10-bit H.264) is transcoded
     to H.264 **at the source resolution** (scaled down only past what the device can
     display), with the first working encoder of `nvh264enc`, `amfh264enc`,
     `qsvh264enc`, `x264enc`, at about 0.15 bit/pixel/frame.
   - Audio is copied when it is AAC. AC-3, E-AC-3, DTS, TrueHD, FLAC, Opus and so on
     are transcoded to stereo AAC, 192 kbit/s.
4. **HLS session** (`src/hls.rs`): one GStreamer pipeline per playback:
   `filesrc → parsebin → (copy: h264parse/h265parse | transcode: decodebin →
   videoconvert → videoscale → x264enc) → hlscmafsink` for video and a matching
   AAC branch to a second `hlscmafsink` for audio. Output is CMAF/fMP4.
   The TV gets a **full-length VOD playlist** (`src/vod.rs`): the whole file in 2 s
   segments from the start, `#EXT-X-PLAYLIST-TYPE:VOD` and `#EXT-X-ENDLIST`, so it
   can seek anywhere with its own remote. Behind it runs one conversion ("run") at
   a time, converting just in time and writing nothing to disk: each rendition's
   `cmafmux` output goes to a `fakesink` whose pad probe splits it into boxes in
   memory (`MemTrack`: `ftyp`+`moov` is the init segment, `moof`+`mdat` a chunk).
   The run is paced by the TV's requests, held a few seconds past the segment it
   last asked for (5 s for copied video, 10 s when transcoding), and chunks are
   dropped once the segment that holds them is sent. The run cuts video and audio
   into ~1 s chunks whose decode times are
   positions in the file (each segment event is rebased so running time equals
   stream time); a segment is the chunks that start inside its 2 s. When the TV
   asks for a segment out of order (it jumped past its buffer), that segment
   carries everything from the keyframe before it, so playback starts at exactly
   the requested time. The run restarts at that keyframe only when it cannot
   produce the segment: before its start, more than 8 s past what it has
   converted, or already dropped, unless the rendition is just continuing its buffer. (After a seek
   a Google TV asks for audio and video at different places, keeping what it
   still has of one; restarting for each made them chase each other.) Shaka reads
   segment 0 when it loads a stream, only for its timestamp; that is answered
   with a bare `moof` instead of a restart. Transcoded runs seek to the exact time
   (`ACCURATE`) and start with a keyframe. `FILM_CAST_STREAM=event` (or an unknown
   duration) uses the older mode instead: growing `EVENT` playlists, 4 s target. A copy can only start a
   segment at the source's keyframes, often 10 s apart, which makes 30-50 MB
   segments of 4K video; a Google TV stalls while it takes one in, and its
   subtitles freeze and skip. Copied video is therefore cut into ~2 s CMAF
   chunks (`chunk-duration` on the sink's muxer), each its own segment, most of
   them starting between keyframes; the master playlist then leaves out
   `EXT-X-INDEPENDENT-SEGMENTS`. film-cast writes `master.m3u8`
   itself, with an `EXT-X-MEDIA` audio group and the real `CODECS` string read
   from the negotiated caps.
5. **HTTP server** (`src/server.rs`): axum on `0.0.0.0:42080`, routes
   `/s/{session}/{file}`, permissive CORS. The Cast receiver fetches playlists,
   segments and subtitles through XHR, so CORS is required.
6. **Cast client** (`src/cast.rs`): Cast v2 over TLS on port 8009, with
   length-prefixed protobuf `CastMessage` frames and JSON payloads.
   CONNECT → heartbeat PING/PONG → `LAUNCH` Default Media Receiver →
   CONNECT to its `transportId` → `LOAD` with `contentType:
   application/x-mpegURL`, `hlsSegmentFormat: fmp4`, `hlsVideoSegmentFormat:
   fmp4`, `streamType: BUFFERED`. The device lists the subtitle renditions it found in
   `media.tracks` and assigns their ids; `EDIT_TRACKS_INFO` selects one.
7. **Controller** (`src/controller.rs`) ties it together:
   - **Pacing:** everything is converted on the fly. A pad probe on each demuxer
     output holds buffers past a limit. With the VOD playlist the limit follows the
     TV's requests (see above); in `EVENT` mode it is 90 s past the TV's position
     (`AHEAD_SECS` in `hls.rs`), moved as the TV reports it, and segments go to a
     temp directory. The file is read and converted at playback speed, never all at once.
   - **Seeking:** inside the range the TV can seek in, it sends a Cast `SEEK`.
     Otherwise it starts a new session at the target time and LOADs it again.
     The TV's player treats the growing `EVENT` playlist as live, and its live
     edge advances in real time from LOAD, not with conversion. So it clamps
     forward seeks even when the segments exist (observed on a Google TV device).
     film-cast uses the receiver's `liveSeekableRange` when it reports one, and
     otherwise checks where the seek landed. With the VOD playlist (the default)
     a seek is a plain Cast `SEEK`; the restart is only needed in `EVENT` mode.
     A far seek costs the TV decoding from the keyframe before the target: on a
     Google TV about real time, so a few seconds for files with 10 s GOPs.
   - **Fallback:** if the TV rejects the LOAD of an HEVC copy, it retries with an H.264 transcode.
8. **Subtitles** (`src/subtitles.rs`, `src/textstream.rs`): sidecar `.srt` / `.vtt`
   files and embedded text tracks (SRT/pango markup, ASS/SSA, WebVTT, tx3g), converted
   to WebVTT and streamed as HLS subtitle renditions (`#EXT-X-MEDIA:TYPE=SUBTITLES`).
   Embedded tracks come from the same demuxer pass as the video: pad probes collect
   the samples, and a writer thread emits 6 s WebVTT chunks (`s{k}_NNNNN.vtt`) and a
   growing `EVENT` playlist (`s{k}.m3u8`) once the demuxer is past a chunk's end.
   Each cue is written once, in the chunk where it starts (as ffmpeg does), not
   repeated in every chunk it overlaps.
   Cue times are relative to the session's first frame, with `X-TIMESTAMP-MAP`
   set from the first segment's `tfdt`. Nothing is read in advance, every text track
   is in the stream, so switching is an `EDIT_TRACKS_INFO`, including from the TV's
   own menu. (`film-cast subs FILE N` still exports a whole track in one pass.)
   The Default Media Receiver renders only text tracks, so an **image track** (PGS,
   VobSub, DVB) is burned into the picture: picking one sets `StreamPlan::burn`, which
   forces the H.264 transcode, and the track's pad feeds `dvdspu` (PGS, VobSub) or
   `dvbsuboverlay` (DVB) placed between the scaler and the encoder. The overlay scales
   the subtitle canvas (1080p for UHD Blu-ray PGS) to the output frame. Transcoded
   runs seek `ACCURATE`, which still delivers the subtitle packet shown at the target,
   so a cue that started before a seek is on screen right away. Switching to or from a
   burned-in track restarts the stream at the current position, like an audio
   switch; with no image track picked, the video is still copied.

**Logging** (`src/logging.rs`): `tracing` to the console and to a daily file in
`%LOCALAPPDATA%\film-cast\logs` (14 kept), written synchronously so nothing is lost on
exit or crash. GStreamer's warnings and errors are routed into it (repeats thinned out),
panics are logged with a backtrace, and the window's script errors arrive through the
`log_ui` command. The controller's monitor (`PlaybackWatch`) logs TV state changes, a
heartbeat every 60 s (position, conversion lead, data served, memory), positions that
stop moving while the TV says PLAYING, and long buffering: the clues for problems that
appear only after a long playback.

Front ends: `film-cast` (CLI, `src/bin/film-cast.rs`) and `film-cast-gui`, the desktop
app (`app/`). Both drive the same `Controller`.

The desktop app is Tauri 2. `app/src-tauri/src/main.rs` wraps the library in
commands (`discover`, `probe`, `plan_for`, `thumbnail`, `cast`, `seek`,
`set_subtitle`, ...) and pushes the controller's `AppStatus` to the window as a
`status` event on every change. The window (`app/src`, Svelte 5 + shadcn-svelte) only
sends commands and renders state; video never passes through it, so the web view
adds no streaming cost. Thumbnails are one frame decoded by `playbin` and
`convert-sample` (`app/src-tauri/src/thumbnail.rs`), sent as a BMP data URL. The
library, picks and options are kept in the web view's `localStorage`.

## How this relates to Airflow

The design was informed by observing how the commercial Airflow app behaves:
its module layout, log output and public protocol strings. No Airflow code,
receiver app IDs, private namespaces, names or assets are used. Differences:

| | Airflow | film-cast |
|---|---|---|
| Processes | UI, server, transcoder and analyzer as separate processes over named-pipe IPC | one process; tokio tasks plus GStreamer threads |
| Receiver | private custom receiver (hls.js) | Google's public Default Media Receiver |
| Playlist | full VOD playlist up front; each segment transcoded on demand | full VOD playlist up front; converted just in time in memory, restarting at the keyframe before an out-of-order request |
| Segments | MPEG-TS or fMP4 | fMP4/CMAF only |
| HW encode | Intel Quick Sync | NVENC, AMF or Quick Sync; x264 fallback |

## Roadmap

- Fall back to x264 automatically when a GPU encoder fails at run time.
- E-AC-3/AC-3 passthrough for TVs and receivers that support it.
- Probe-based device capability detection instead of model-name heuristics.
