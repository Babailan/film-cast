<script>
  import { app, togglePause, stop, seek, setVolume, playNext, castFile } from "./store.svelte.js";
  import { time } from "./format.js";
  import Icon from "./Icon.svelte";
  import { Button } from "$lib/components/ui/button/index.js";
  import { Slider } from "$lib/components/ui/slider/index.js";
  import { Spinner } from "$lib/components/ui/spinner/index.js";

  const st = $derived(app.status);
  const active = $derived(!!st?.title);
  const playingNow = $derived(st?.player_state === "PLAYING" || st?.player_state === "BUFFERING");
  const duration = $derived(st?.duration ?? 0);
  const thumb = $derived(st?.file ? app.thumbs[st.file] : null);

  // Slider values while the user drags; null = follow the TV.
  let seekDrag = $state(null);
  let volumeDrag = $state(null);
  // The slider also reports changes it makes itself (when the stream
  // loads and its range changes); only a pointer or key on it is the user.
  let seekTouched = false;
  let volumeTouched = false;
  let lastVolume = 0.5;

  // The TV reports its position every ~2 s. In between, while it plays, move
  // on with the clock from the last report so the time runs smoothly.
  const reportedAt = new WeakMap(); // status object -> when it arrived
  let now = $state(performance.now());
  let lastShown = 0;
  const running = $derived(st?.player_state === "PLAYING" && !st?.busy);
  $effect(() => {
    if (!running) return;
    const id = setInterval(() => (now = performance.now()), 250);
    return () => clearInterval(id);
  });
  const livePosition = $derived.by(() => {
    const t = now;
    if (!st) return 0;
    if (!reportedAt.has(st)) reportedAt.set(st, performance.now());
    const base = st.position ?? 0;
    if (!running) return (lastShown = base);
    // At most 3 s past the last report: if the TV stops answering, stop too.
    const ahead = Math.min(3, Math.max(0, (t - reportedAt.get(st)) / 1000));
    let p = Math.min(base + ahead, duration || Infinity);
    // A report slightly behind the clock would step the time back; hold
    // instead and let playback catch up.
    if (p < lastShown && lastShown - p < 1) p = lastShown;
    return (lastShown = p);
  });

  // A seek sent to the TV: shown until the TV reports a position near it.
  let seekTarget = $state(null);
  let seekSentAt = 0;
  $effect(() => {
    if (seekTarget == null || !st) return;
    const landed = Math.abs((st.position ?? 0) - seekTarget) < 3;
    if (landed || performance.now() - seekSentAt > 8000) {
      lastShown = st.position ?? 0;
      seekTarget = null;
    }
  });

  const position = $derived(seekDrag ?? seekTarget ?? livePosition);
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

  // Seeks wait until the input settles: holding an arrow key or clicking
  // along the bar sends one seek, to where it ended up.
  const SEEK_STEP = 5;
  const SEEK_SETTLE_MS = 500;
  let seekTimer = null;
  $effect(() => () => clearTimeout(seekTimer));

  function queueSeek() {
    clearTimeout(seekTimer);
    seekTimer = setTimeout(sendSeek, SEEK_SETTLE_MS);
  }

  // A press on the bar ends on any release, even one the slider does not
  // report (a click on the knob without moving it): otherwise the bar
  // would hold that time and stop following the TV.
  $effect(() => {
    const release = () => seekTouched && queueSeek();
    window.addEventListener("pointerup", release);
    window.addEventListener("pointercancel", release);
    return () => {
      window.removeEventListener("pointerup", release);
      window.removeEventListener("pointercancel", release);
    };
  });

  async function sendSeek() {
    seekTimer = null;
    seekTouched = false;
    if (seekDrag == null) return;
    const t = seekDrag;
    seekDrag = null;
    // Not moved (a click on the knob): nothing to seek, follow the TV.
    if (Math.abs(t - livePosition) < 1.5) return;
    seekTarget = t;
    seekSentAt = performance.now();
    try {
      await seek(t);
    } catch {
      seekTarget = null;
    }
  }

  // Arrow keys move 5 s at a time.
  function seekKey(e) {
    const dir = { ArrowRight: 1, ArrowUp: 1, ArrowLeft: -1, ArrowDown: -1 }[e.key];
    if (!dir) {
      // Home, End, Page Up/Down: the slider's own steps. Other keys (Tab,
      // Space…) do not move it.
      if (["Home", "End", "PageUp", "PageDown"].includes(e.key)) seekTouched = true;
      return;
    }
    e.preventDefault();
    e.stopPropagation();
    if (!active || !duration || st?.busy) return;
    const from = seekDrag ?? seekTarget ?? livePosition;
    seekDrag = Math.min(Math.max(from + dir * SEEK_STEP, 0), duration);
    queueSeek();
  }

  async function commitVolume() {
    volumeTouched = false;
    if (volumeDrag == null) return;
    const v = volumeDrag;
    if (v > 0) lastVolume = v;
    try {
      await setVolume(v);
    } finally {
      volumeDrag = null;
    }
  }

  function toggleMute() {
    const target = volume > 0 ? 0 : lastVolume || 0.5;
    if (volume > 0) lastVolume = volume;
    setVolume(target);
  }
</script>

<footer class="border-t bg-background px-5 py-3">
  <div class="flex items-center gap-5">
    <!-- Now playing -->
    <div class="flex w-72 min-w-0 shrink-0 items-center gap-3">
      <div class="aspect-video w-24 shrink-0 overflow-hidden rounded-md bg-muted">
        {#if active && thumb}
          <img src={thumb} alt="" class="size-full object-cover" draggable="false" />
        {:else}
          <div class="grid size-full place-items-center text-muted-foreground/50">
            <Icon name="cast" class="size-6" stroke={1.5} />
          </div>
        {/if}
      </div>
      <div class="min-w-0">
        {#if active}
          <p class="truncate text-sm font-medium" title={st.title}>{st.title}</p>
          <p class="truncate text-xs text-muted-foreground">
            {stateLabel}{st.device ? ` on ${st.device}` : ""}
          </p>
        {:else}
          <p class="text-sm font-medium text-muted-foreground">Nothing playing</p>
          <p class="truncate text-xs text-muted-foreground/70">Pick a video and press Cast</p>
        {/if}
      </div>
    </div>

    <!-- Transport + seek -->
    <div class="flex min-w-0 flex-1 flex-col items-center gap-1.5">
      <div class="flex items-center gap-2">
        <Button variant="ghost" size="icon" class="rounded-full" title="Stop" disabled={!active || st?.busy} onclick={stop}>
          <Icon name="stop" class="size-4" />
        </Button>
        <Button
          size="icon-lg"
          class="rounded-full"
          title={playingNow ? "Pause" : "Play"}
          disabled={st?.busy || (!active && !app.selected)}
          onclick={playPause}
        >
          {#if st?.busy}
            <Spinner />
          {:else if playingNow}
            <Icon name="pause" class="size-4" stroke={2.5} />
          {:else}
            <Icon name="play" class="size-4 translate-x-px" />
          {/if}
        </Button>
        <Button variant="ghost" size="icon" class="rounded-full" title="Next video" disabled={!app.files.length || st?.busy} onclick={playNext}>
          <Icon name="next" class="size-4" />
        </Button>
      </div>

      <div class="flex w-full max-w-2xl items-center gap-3 text-xs text-muted-foreground tabular">
        <span class="w-14 text-right">{active ? time(position) : "--:--"}</span>
        <Slider
          type="single"
          class="flex-1"
          min={0}
          max={Math.max(1, duration)}
          step={1}
          value={position}
          buffered={bufferedPct}
          disabled={!active || !st?.duration || st?.busy}
          onpointerdown={() => (seekTouched = true)}
          onkeydowncapture={seekKey}
          onValueChange={(v) => seekTouched && (seekDrag = v)}
          onValueCommit={queueSeek}
        />
        <span class="w-14">{active ? time(duration) : "--:--"}</span>
      </div>
    </div>

    <!-- Volume -->
    <div class="flex w-48 shrink-0 items-center justify-end gap-2">
      <Button variant="ghost" size="icon" class="rounded-full" title={volume > 0 ? "Mute" : "Unmute"} disabled={!active} onclick={toggleMute}>
        <Icon name={volume > 0 ? "volume" : "mute"} class="size-4" />
      </Button>
      <Slider
        type="single"
        class="w-28"
        min={0}
        max={1}
        step={0.01}
        value={volume}
        disabled={!active}
        onpointerdown={() => (volumeTouched = true)}
        onkeydown={() => (volumeTouched = true)}
        onValueChange={(v) => volumeTouched && (volumeDrag = v)}
        onValueCommit={commitVolume}
      />
    </div>
  </div>

  {#if st && (st.busy || st.message)}
    <div
      class="mt-2 flex items-center justify-center gap-2 text-xs"
      class:text-destructive={st.phase === "Error"}
      class:text-muted-foreground={st.phase !== "Error"}
    >
      {#if st.busy}<Spinner class="size-3" />{/if}
      <span class="truncate">{st.message}</span>
    </div>
  {/if}
</footer>
