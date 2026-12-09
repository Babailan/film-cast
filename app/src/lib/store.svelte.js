// App state and every call into the Rust side.

import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";

const saved = JSON.parse(localStorage.getItem("film-cast") ?? "{}");

export const app = $state({
  /** Set when GStreamer or the stream server could not start. */
  fatal: null,
  devices: [],
  deviceId: saved.deviceId ?? null,
  scanning: false,
  /** Paths in the library, in order. */
  files: saved.files ?? [],
  /** path → MediaDto | { error } */
  media: {},
  /** path → data URL | null (no frame) */
  thumbs: {},
  selected: saved.selected ?? null,
  /** Library shown as "list" (rows) or "grid" (thumbnail cards). */
  view: saved.view === "grid" ? "grid" : "list",
  /** path → { audio, subtitle, burn } picked by the user. */
  choices: saved.choices ?? {},
  /** path → subtitle files (.srt / .vtt) the user added for that video. */
  subFiles: saved.subFiles ?? {},
  /** path → seconds watched, to resume from; the last video played is `lastPlayed`. */
  resume: saved.resume ?? {},
  lastPlayed: saved.lastPlayed ?? null,
  options: { forceTranscode: false, noHevc: false, checkNews: true, ...(saved.options ?? {}) },
  /** StatusDto from the controller. */
  status: null,
  toasts: [],
});

/** Remember library, picks and options between runs. */
export function persist() {
  localStorage.setItem(
    "film-cast",
    JSON.stringify({
      deviceId: app.deviceId,
      files: app.files,
      selected: app.selected,
      view: app.view,
      choices: app.choices,
      subFiles: app.subFiles,
      resume: app.resume,
      lastPlayed: app.lastPlayed,
      options: app.options,
    }),
  );
}

let toastId = 0;
export function toast(message, kind = "error") {
  const id = ++toastId;
  app.toasts.push({ id, message, kind });
  setTimeout(() => {
    app.toasts = app.toasts.filter((t) => t.id !== id);
  }, 6000);
}

/** Write a problem seen in the window to film-cast's log file. */
export function logProblem(level, message) {
  invoke("log_ui", { level, message: String(message) }).catch(() => {});
}

export async function openLogs() {
  await call("open_logs");
}

/** invoke() that shows failures as a toast and returns null. */
async function call(cmd, args) {
  try {
    return await invoke(cmd, args);
  } catch (e) {
    toast(String(e));
    return null;
  }
}

export async function init() {
  app.fatal = await invoke("startup_error");
  if (app.fatal) return;
  app.status = await invoke("current_status");
  await listen("status", (e) => {
    app.status = e.payload;
    remember(e.payload);
  });
  for (const f of app.files) loadMedia(f);
  // Open on the video played last.
  if (app.lastPlayed && app.files.includes(app.lastPlayed)) app.selected = app.lastPlayed;
  const opened = await invoke("startup_files");
  if (opened.length) {
    await addFiles(opened);
    app.selected = opened[0];
  }
  keepScanning();
}

/** Seconds between looks for TVs: often until one is found, then now and then. */
const SCAN_EVERY_NONE = 10;
const SCAN_EVERY_FOUND = 60;

/** Look for TVs now and then by itself; there is no refresh button. */
async function keepScanning() {
  for (;;) {
    await scan();
    const wait = app.devices.length ? SCAN_EVERY_FOUND : SCAN_EVERY_NONE;
    await new Promise((r) => setTimeout(r, wait * 1000));
  }
}

async function scan() {
  if (app.scanning) return;
  app.scanning = true;
  try {
    const found = (await invoke("discover")) ?? [];
    app.devices = found;
    if (!found.some((d) => d.id === app.deviceId)) {
      app.deviceId = found[0]?.id ?? null;
    }
    persist();
  } catch (e) {
    logProblem("warn", `looking for TVs: ${e}`);
  } finally {
    app.scanning = false;
  }
}

export function device() {
  return app.devices.find((d) => d.id === app.deviceId) ?? null;
}

export async function addFiles(paths) {
  const videos = (await call("filter_videos", { paths })) ?? [];
  let added = 0;
  for (const p of videos) {
    if (!app.files.includes(p)) {
      app.files.push(p);
      loadMedia(p);
      added++;
    }
  }
  if (videos.length < paths.length) {
    toast(`${paths.length - videos.length} file(s) skipped: not a video`, "warning");
  }
  if (added && !app.selected) app.selected = app.files[0];
  persist();
}

export function removeFile(path) {
  app.files = app.files.filter((f) => f !== path);
  delete app.choices[path];
  delete app.subFiles[path];
  delete app.resume[path];
  if (app.selected === path) app.selected = app.files[0] ?? null;
  persist();
}

export function clearFiles() {
  app.files = [];
  app.choices = {};
  app.subFiles = {};
  app.resume = {};
  app.selected = null;
  persist();
}

async function loadMedia(path) {
  try {
    app.media[path] = await invoke("probe", { path, subtitleFiles: app.subFiles[path] ?? [] });
  } catch (e) {
    app.media[path] = { error: String(e) };
    return;
  }
  try {
    app.thumbs[path] = await invoke("thumbnail", { path });
  } catch {
    app.thumbs[path] = null;
  }
}

/** Less than this far in, or this close to the end, a video starts from the beginning. */
const RESUME_MIN = 30;
const RESUME_END = 60;
let savedAt = 0;

/** Note how far the playing video got, so it can be resumed next time. */
function remember(st) {
  const path = st?.file;
  if (!path || !app.files.includes(path) || st.busy) return;
  const playing = st.player_state === "PLAYING" || st.player_state === "PAUSED";
  const finished = st.phase === "Finished";
  if (!playing && !finished) return;
  const nearEnd = st.duration && st.position > st.duration - RESUME_END;
  if (finished || nearEnd || st.position < RESUME_MIN) {
    if (!(path in app.resume) && app.lastPlayed === path) return;
    delete app.resume[path];
  } else {
    app.resume[path] = Math.floor(st.position);
  }
  const changed = app.lastPlayed !== path;
  app.lastPlayed = path;
  // Saved every few seconds, and at once when something else starts.
  if (changed || finished || Date.now() - savedAt > 5000) {
    savedAt = Date.now();
    persist();
  }
}

/** Where `path` would resume, in seconds, or 0 to start from the beginning. */
export function resumeAt(path) {
  return app.resume[path] ?? 0;
}

/** The user's audio/subtitle pick for `path`, with the file's defaults. */
export function choice(path) {
  const m = app.media[path];
  const c = app.choices[path] ?? {};
  // Before several files could be added, the one subtitle file was "file".
  const subtitle = c.subtitle === "file" ? "file:0" : c.subtitle;
  return {
    audio: c.audio ?? m?.default_audio ?? 0,
    subtitle: subtitle ?? m?.default_subtitle ?? "off",
    /** Draw a picture subtitle track into the picture instead of reading it as text. */
    burn: c.burn ?? false,
  };
}

export function isPlaying(path) {
  return app.status?.file === path && !!app.status?.title;
}

export async function setAudio(path, index) {
  app.choices[path] = { ...choice(path), audio: index };
  persist();
  if (isPlaying(path)) await call("set_audio", { index });
}

export async function setSubtitle(path, key) {
  app.choices[path] = { ...choice(path), subtitle: key };
  persist();
  if (isPlaying(path)) await call("set_subtitle", { key, burn: choice(path).burn });
}

/** Burn the picture subtitle track into the picture (or read it as text). */
export async function setBurn(path, burn) {
  app.choices[path] = { ...choice(path), burn };
  persist();
  if (isPlaying(path)) await call("set_subtitle", { key: choice(path).subtitle, burn });
}

/** Cast `path`, from `start` seconds; by default where it was left off. */
export async function castFile(path, start = resumeAt(path)) {
  if (!app.deviceId) {
    toast("No TV found yet. Turn the TV on; it shows up here within a few seconds.", "warning");
    return;
  }
  app.selected = path;
  persist();
  const c = choice(path);
  await call("cast", {
    deviceId: app.deviceId,
    path,
    start,
    audio: c.audio,
    subtitle: c.subtitle,
    burnSubtitles: c.burn,
    forceTranscode: app.options.forceTranscode,
    noHevc: app.options.noHevc,
    subtitleFiles: app.subFiles[path] ?? [],
  });
}

/** Subtitle keys ("file:N") of `path`'s files, in menu order, mapped to their paths. */
function fileKeys(path) {
  const keys = {};
  for (const s of app.media[path]?.subtitles ?? []) if (s.file) keys[s.key] = s.file;
  return keys;
}

/** Re-read `path`'s subtitle menu after its files changed, keeping the pick on the same file. */
async function subFilesChanged(path, show) {
  const before = fileKeys(path);
  const pickedFile = before[choice(path).subtitle];
  const files = app.subFiles[path] ?? [];
  persist();
  if (isPlaying(path)) await call("set_subtitle_files", { path, subtitleFiles: files });
  try {
    app.media[path] = await invoke("probe", { path, subtitleFiles: files });
  } catch (e) {
    toast(String(e));
    return;
  }
  const after = Object.entries(fileKeys(path));
  const keyOf = (file) => after.find(([, f]) => f === file)?.[0];
  const wanted = (show && keyOf(show)) ?? (pickedFile && keyOf(pickedFile)) ?? null;
  if (wanted) {
    if (wanted !== choice(path).subtitle || show) await setSubtitle(path, wanted);
  } else if (pickedFile) {
    await setSubtitle(path, "off");
  }
}

/** Add subtitle files for `path` and show the first one. */
export async function addSubtitleFiles(path, files) {
  const list = app.subFiles[path] ?? [];
  for (const f of files) if (!list.includes(f)) list.push(f);
  app.subFiles[path] = list;
  await subFilesChanged(path, files[0]);
}

export async function removeSubtitleFile(path, file) {
  app.subFiles[path] = (app.subFiles[path] ?? []).filter((f) => f !== file);
  if (!app.subFiles[path].length) delete app.subFiles[path];
  await subFilesChanged(path, null);
}

export async function planFor(path) {
  try {
    return await invoke("plan_for", {
      path,
      deviceId: app.deviceId,
      audio: choice(path).audio,
      subtitle: choice(path).subtitle,
      burnSubtitles: choice(path).burn,
      forceTranscode: app.options.forceTranscode,
      noHevc: app.options.noHevc,
      subtitleFiles: app.subFiles[path] ?? [],
    });
  } catch {
    return null;
  }
}

export const togglePause = () => call("toggle_pause");
export const stop = () => call("stop");
export const seek = (position) => call("seek", { position });
export const setVolume = (level) => call("set_volume", { level });

export function playNext() {
  const cur = app.status?.file ?? app.selected;
  const i = app.files.indexOf(cur);
  const next = app.files[i + 1];
  if (next) castFile(next);
  else toast("That was the last video in the library.", "info");
}
