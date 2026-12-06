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
  await listen("status", (e) => (app.status = e.payload));
  for (const f of app.files) loadMedia(f);
  const opened = await invoke("startup_files");
  if (opened.length) {
    await addFiles(opened);
    app.selected = opened[0];
  }
  await scan();
}

export async function scan() {
  app.scanning = true;
  const found = (await call("discover")) ?? [];
  app.devices = found;
  if (!found.some((d) => d.id === app.deviceId)) {
    app.deviceId = found[0]?.id ?? null;
  }
  app.scanning = false;
  persist();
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
  if (app.selected === path) app.selected = app.files[0] ?? null;
  persist();
}

export function clearFiles() {
  app.files = [];
  app.choices = {};
  app.selected = null;
  persist();
}

async function loadMedia(path) {
  try {
    app.media[path] = await invoke("probe", { path });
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

/** The user's audio/subtitle pick for `path`, with the file's defaults. */
export function choice(path) {
  const m = app.media[path];
  const c = app.choices[path] ?? {};
  return {
    audio: c.audio ?? m?.default_audio ?? 0,
    subtitle: c.subtitle ?? m?.default_subtitle ?? "off",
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

export async function castFile(path) {
  if (!app.deviceId) {
    toast("No TV selected. Turn the TV on and press refresh.", "warning");
    return;
  }
  app.selected = path;
  persist();
  const c = choice(path);
  await call("cast", {
    deviceId: app.deviceId,
    path,
    audio: c.audio,
    subtitle: c.subtitle,
    burnSubtitles: c.burn,
    forceTranscode: app.options.forceTranscode,
    noHevc: app.options.noHevc,
  });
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
