<script>
  import { app, togglePause, stop, seek, setVolume, playNext, castFile } from "./store.svelte.js";
  import { time } from "./format.js";
  import Icon from "./Icon.svelte";

  const st = $derived(app.status);
  const active = $derived(!!st?.title);
  const playingNow = $derived(st?.player_state === "PLAYING" || st?.player_state === "BUFFERING");
  const duration = $derived(st?.duration ?? 0);
  const thumb = $derived(st?.file ? app.thumbs[st.file] : null);

  // Slider values while the user drags; null = follow the TV.
  let seekDrag = $state(null);
  let volumeDrag = $state(null);
  let lastVolume = 0.5;

  const position = $derived(seekDrag ?? st?.position ?? 0);
  const volume = $derived(volumeDrag ?? st?.volume ?? 0.5);
  const bufferedPct = $derived(duration ? Math.min(100, (st.buffered_until / duration) * 100) : 0);

  const stateLabel = $derived.by(() => {
    if (!st) return "";
    if (st.busy) return st.phase;
    switch (st.player_state) {
      case "PLAYING": return "Playing";
      case "PAUSED": return "Paused";
      case "BUFFERING": return "Buffering";
      case "IDLE": return "Stopped";
      default: return st.phase;
    }
  });

  function playPause() {
    if (active) togglePause();
    else if (app.selected) castFile(app.selected);
  }

  async function commitSeek() {
    if (seekDrag == null) return;
    const t = seekDrag;
    await seek(t);
    seekDrag = null;
  }

  async function commitVolume() {
    if (volumeDrag == null) return;
    const v = volumeDrag;
    if (v > 0) lastVolume = v;
    await setVolume(v);
    volumeDrag = null;
  }

  function toggleMute() {
    const target = volume > 0 ? 0 : lastVolume || 0.5;
    if (volume > 0) lastVolume = volume;
    setVolume(target);
  }
</script>

<footer class="border-t border-base-300 bg-base-100 px-5 py-3">
  <div class="flex items-center gap-5">
    <!-- Now playing -->
    <div class="flex w-72 min-w-0 shrink-0 items-center gap-3">
      <div class="aspect-video w-24 shrink-0 overflow-hidden rounded-lg bg-base-300">
        {#if active && thumb}
          <img src={thumb} alt="" class="size-full object-cover" draggable="false" />
        {:else}
          <div class="grid size-full place-items-center text-base-content/30">
            <Icon name="cast" class="size-6" stroke={1.5} />
          </div>
        {/if}
      </div>
      <div class="min-w-0">
        {#if active}
          <p class="truncate text-sm font-medium" title={st.title}>{st.title}</p>
          <p class="truncate text-xs text-base-content/60">
            {stateLabel}{st.device ? ` on ${st.device}` : ""}
          </p>
        {:else}
          <p class="text-sm font-medium text-base-content/70">Nothing playing</p>
          <p class="truncate text-xs text-base-content/50">Pick a video and press Cast</p>
        {/if}
      </div>
    </div>

    <!-- Transport + seek -->
    <div class="flex min-w-0 flex-1 flex-col items-center gap-1.5">
      <div class="flex items-center gap-2">
        <button class="btn btn-circle btn-ghost btn-sm" title="Stop" disabled={!active || st?.busy} onclick={stop}>
          <Icon name="stop" class="size-4" />
        </button>
        <button
          class="btn btn-circle btn-primary"
          title={playingNow ? "Pause" : "Play"}
          disabled={st?.busy || (!active && !app.selected)}
          onclick={playPause}
        >
          {#if st?.busy}
            <span class="loading loading-spinner loading-sm"></span>
          {:else if playingNow}
            <Icon name="pause" class="size-5" stroke={2.5} />
          {:else}
            <Icon name="play" class="size-5 translate-x-px" />
          {/if}
        </button>
        <button class="btn btn-circle btn-ghost btn-sm" title="Next video" disabled={!app.files.length || st?.busy} onclick={playNext}>
          <Icon name="next" class="size-4" />
        </button>
      </div>

      <div class="flex w-full max-w-2xl items-center gap-3 text-xs text-base-content/60 tabular">
        <span class="w-14 text-right">{active ? time(position) : "--:--"}</span>
        <div class="relative flex-1">
          <!-- How far ahead the video has been prepared. -->
          <div
            class="pointer-events-none absolute top-1/2 left-0 h-1.5 -translate-y-1/2 rounded-full bg-base-content/15"
            style="width: {bufferedPct}%"
          ></div>
          <input
            type="range"
            class="range range-primary range-xs relative w-full"
            min="0"
            max={Math.max(1, duration)}
            step="1"
            value={position}
            disabled={!active || !st?.duration || st?.busy}
            oninput={(e) => (seekDrag = Number(e.currentTarget.value))}
            onchange={commitSeek}
          />
        </div>
        <span class="w-14">{active ? time(duration) : "--:--"}</span>
      </div>
    </div>

    <!-- Volume -->
    <div class="flex w-48 shrink-0 items-center justify-end gap-2">
      <button class="btn btn-circle btn-ghost btn-sm" title={volume > 0 ? "Mute" : "Unmute"} disabled={!active} onclick={toggleMute}>
        <Icon name={volume > 0 ? "volume" : "mute"} class="size-4" />
      </button>
      <input
        type="range"
        class="range range-xs w-28"
        min="0"
        max="1"
        step="0.01"
        value={volume}
        disabled={!active}
        oninput={(e) => (volumeDrag = Number(e.currentTarget.value))}
        onchange={commitVolume}
      />
    </div>
  </div>

  {#if st && (st.busy || st.message)}
    <div
      class="mt-2 flex items-center justify-center gap-2 text-xs"
      class:text-error={st.phase === "Error"}
      class:text-base-content={st.phase !== "Error"}
      class:opacity-70={st.phase !== "Error"}
    >
      {#if st.busy}<span class="loading loading-dots loading-xs"></span>{/if}
      <span class="truncate">{st.message}</span>
    </div>
  {/if}
</footer>
