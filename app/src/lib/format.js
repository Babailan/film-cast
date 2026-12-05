/** 5025.4 → "1:23:45", 83 → "1:23". */
export function time(secs) {
  if (secs == null || !isFinite(secs)) return "--:--";
  const s = Math.max(0, Math.floor(secs));
  const h = Math.floor(s / 3600);
  const m = Math.floor((s % 3600) / 60);
  const ss = String(s % 60).padStart(2, "0");
  return h ? `${h}:${String(m).padStart(2, "0")}:${ss}` : `${m}:${ss}`;
}

/** "1h 40m" for long videos, "42:07" / "0:42" for short ones. */
export function length(secs) {
  if (!secs) return "";
  if (secs < 3600) return time(secs);
  const m = Math.round(secs / 60);
  return `${Math.floor(m / 60)}h ${m % 60}m`;
}

export function size(bytes) {
  if (!bytes) return "";
  const gb = bytes / 1024 ** 3;
  return gb >= 1 ? `${gb.toFixed(1)} GB` : `${Math.round(bytes / 1024 ** 2)} MB`;
}

/** "4K", "1080p", "720p", "480p". */
export function resolution(v) {
  if (!v) return "";
  if (v.width >= 3200 || v.height >= 2000) return "4K";
  if (v.width >= 1800 || v.height >= 1000) return "1080p";
  if (v.width >= 1200 || v.height >= 700) return "720p";
  return `${v.height}p`;
}

export function fileName(path) {
  return path.split(/[\\/]/).pop();
}
