// Update notices and announcements, read from GitHub: the latest release,
// and announcements.json in the repository. No server of our own; GitHub
// sees the request (the user's IP address), so it can be turned off in
// Advanced. Checked at start-up, at most every CHECK_HOURS.

import { getVersion } from "@tauri-apps/api/app";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { app } from "./store.svelte.js";

const REPO = "Babailan/film-cast";
const RELEASE_URL = `https://api.github.com/repos/${REPO}/releases/latest`;
const ANNOUNCEMENTS_URL = `https://raw.githubusercontent.com/${REPO}/master/announcements.json`;
/** Links the app may open (the opener permission allows only these). */
const LINK_PREFIX = `https://github.com/${REPO}/`;
const CHECK_HOURS = 12;
const STORE = "film-cast-news";

/** Installing a newer release by itself (installed copies only). */
export const update = $state({
  /** "idle" | "downloading" | "ready" | "installing" | "failed" */
  state: "idle",
  version: null,
  done: 0,
  total: 0,
  error: null,
});

/** What the About window shows. */
export const about = $state({
  version: null,
  /** Newest release on GitHub ("0.3.1"), once known. */
  latest: null,
  checkedAt: null,
  checking: false,
  error: null,
});

export const news = $state({
  /** Notices not dismissed: { id, kind: "update"|"info"|"warning", message, link?, linkText? } */
  items: [],
});

function load() {
  try {
    return JSON.parse(localStorage.getItem(STORE) ?? "{}");
  } catch {
    return {};
  }
}

function save(data) {
  localStorage.setItem(STORE, JSON.stringify(data));
}

/** "v1.2.3" / "1.2" → [1, 2, 3]. */
function parseVersion(v) {
  return String(v ?? "")
    .replace(/^v/i, "")
    .split(/[.+-]/)
    .slice(0, 3)
    .map((n) => parseInt(n, 10) || 0);
}

/** <0, 0 or >0 as a is older than, the same as, or newer than b. */
export function compareVersions(a, b) {
  const x = parseVersion(a);
  const y = parseVersion(b);
  for (let i = 0; i < 3; i++) {
    const d = (x[i] ?? 0) - (y[i] ?? 0);
    if (d) return d;
  }
  return 0;
}

function safeLink(url) {
  return typeof url === "string" && url.startsWith(LINK_PREFIX) ? url : undefined;
}

/** The notices that apply to this version today, not dismissed. */
function pick(data, version) {
  const dismissed = new Set(data.dismissed ?? []);
  const items = [];
  const r = data.release;
  if (r?.tag && compareVersions(r.tag, version) > 0) {
    items.push({
      id: `release:${r.tag}`,
      kind: "update",
      version: r.tag.replace(/^v/i, ""),
      message: `Film Cast ${r.tag.replace(/^v/i, "")} is out (you have ${version}).`,
      link: safeLink(r.url),
      linkText: "Download",
    });
  }
  const today = new Date().toISOString().slice(0, 10);
  for (const a of data.announcements ?? []) {
    if (!a?.id || !a.message) continue;
    if (a.until && today > a.until) continue;
    if (a.from && today < a.from) continue;
    if (a.min_version && compareVersions(version, a.min_version) < 0) continue;
    if (a.max_version && compareVersions(version, a.max_version) > 0) continue;
    items.push({
      id: `note:${a.id}`,
      kind: a.level === "warning" ? "warning" : "info",
      message: String(a.message),
      link: safeLink(a.link),
      linkText: a.link_text ? String(a.link_text) : "Read more",
    });
  }
  return items.filter((i) => !dismissed.has(i.id));
}

async function fetchJson(url) {
  const r = await fetch(url, { cache: "no-store" });
  if (!r.ok) throw new Error(`${url}: HTTP ${r.status}`);
  return r.json();
}

/** Check GitHub (unless turned off or checked recently) and show what
 * applies. `force`: check now even if turned off or checked recently (the
 * About window's button). */
export async function checkNews({ force = false } = {}) {
  let version = "0.0.0";
  try {
    version = await getVersion();
  } catch {}
  about.version = version;
  const data = load();
  showRelease(data);
  if (app.options.checkNews === false && !force) {
    news.items = [];
    return;
  }
  const fresh = data.checkedAt && Date.now() - data.checkedAt < CHECK_HOURS * 3600 * 1000;
  if (!fresh || force) {
    about.checking = true;
    about.error = null;
    // Each part on its own: a missing file must not hide the other.
    const [release, notes] = await Promise.allSettled([fetchJson(RELEASE_URL), fetchJson(ANNOUNCEMENTS_URL)]);
    if (release.status === "fulfilled") {
      data.release = { tag: release.value.tag_name, url: release.value.html_url };
    } else {
      about.error = "Could not reach GitHub. Check your internet connection.";
    }
    if (notes.status === "fulfilled") {
      data.announcements = Array.isArray(notes.value?.announcements) ? notes.value.announcements : [];
    }
    data.checkedAt = Date.now();
    save(data);
    about.checking = false;
    showRelease(data);
  }
  news.items = pick(data, version);
  const next = news.items.find((i) => i.kind === "update");
  if (next) downloadUpdate(next.version);
}

function showRelease(data) {
  about.latest = data.release?.tag ? data.release.tag.replace(/^v/i, "") : null;
  about.checkedAt = data.checkedAt ?? null;
}

let progressListening = false;

/** Fetch and check the new installer in the background, Discord-style. */
async function downloadUpdate(version) {
  if (update.version === version && ["downloading", "ready", "installing"].includes(update.state)) return;
  if (!(await invoke("update_supported").catch(() => false))) return;
  if (!progressListening) {
    progressListening = true;
    await listen("update-progress", (e) => {
      if (e.payload.version !== update.version) return;
      update.done = e.payload.done;
      update.total = e.payload.total;
    });
  }
  Object.assign(update, { state: "downloading", version, done: 0, total: 0, error: null });
  try {
    await invoke("download_update", { version });
    update.state = "ready";
  } catch (e) {
    Object.assign(update, { state: "failed", error: String(e) });
  }
}

/** Close the app, install the downloaded update and start the new version. */
export async function installUpdate() {
  update.state = "installing";
  try {
    await invoke("install_update");
  } catch (e) {
    // Most often: the Windows permission prompt was declined. Try again later.
    Object.assign(update, { state: "ready", error: String(e) });
  }
}

export function dismiss(id) {
  const data = load();
  data.dismissed = [...new Set([...(data.dismissed ?? []), id])].slice(-100);
  save(data);
  news.items = news.items.filter((i) => i.id !== id);
}
