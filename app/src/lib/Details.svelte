<script>
  import { app, choice, setAudio, setSubtitle, castFile, isPlaying, planFor, persist } from "./store.svelte.js";
  import { length, resolution, size, fileName } from "./format.js";
  import Icon from "./Icon.svelte";

  const path = $derived(app.selected);
  const m = $derived(path ? app.media[path] : null);
  const thumb = $derived(path ? app.thumbs[path] : null);
  const picked = $derived(path && m && !m.error ? choice(path) : null);
  const playing = $derived(path ? isPlaying(path) : false);

  // While playing, show what the TV is actually using.
  const audioShown = $derived(playing ? app.status.audio_index : picked?.audio);
  const subtitleShown = $derived.by(() => {
    if (!playing) return picked?.subtitle;
    const s = app.status.subtitle;
    return s === "auto" ? (m?.default_subtitle ?? "off") : s;
  });

  let plan = $state(null);
  $effect(() => {
    // Re-plan when the file, TV, audio track or options change.
    const p = path;
    void app.deviceId, picked?.audio, app.options.forceTranscode, app.options.noHevc;
    plan = null;
    if (p && m && !m.error) planFor(p).then((r) => p === app.selected && (plan = r));
  });

  function option(name, value) {
    app.options[name] = value;
    persist();
  }
</script>

<aside class="flex w-80 shrink-0 flex-col overflow-y-auto border-l border-base-300 bg-base-100 xl:w-96">
  {#if !path}
    <div class="flex flex-1 flex-col items-center justify-center gap-2 p-8 text-center text-base-content/50">
      <Icon name="film" class="size-10" stroke={1.5} />
      <p class="text-sm">Pick a video to see its audio, subtitles and how it will play on your TV.</p>
    </div>
  {:else}
    <div class="relative aspect-video shrink-0 bg-base-300">
      {#if thumb}
        <img src={thumb} alt="" class="size-full object-cover" draggable="false" />
      {:else}
        <div class="grid size-full place-items-center text-base-content/30">
          <Icon name="film" class="size-12" stroke={1.5} />
        </div>
      {/if}
      <div class="absolute inset-0 bg-gradient-to-t from-base-100 via-base-100/10 to-transparent"></div>
    </div>

    <div class="-mt-10 flex flex-col gap-5 p-5 pt-0">
      <div class="relative">
        <h3 class="line-clamp-3 text-lg leading-snug font-semibold break-words" title={m?.title || fileName(path)}>
          {m?.title || fileName(path)}
        </h3>
        {#if m && !m.error}
          <p class="mt-1 text-sm text-base-content/60">
            {[length(m.duration), m.video && `${m.video.width}×${m.video.height}`, size(m.size_bytes)]
              .filter(Boolean)
              .join(" · ")}
          </p>
        {/if}
      </div>

      {#if m?.error}
        <div role="alert" class="alert alert-error alert-soft text-sm">{m.error}</div>
      {:else if !m}
        <div class="flex items-center gap-2 text-sm text-base-content/60">
          <span class="loading loading-spinner loading-sm"></span> Reading the file…
        </div>
      {:else}
        <button class="btn btn-primary btn-lg w-full rounded-xl" onclick={() => castFile(path)} disabled={app.status?.busy}>
          <Icon name="cast" />
          {playing ? "Cast again from the start" : "Cast to TV"}
        </button>

        {#if plan}
          <div class="rounded-box border border-base-300 p-3 text-sm">
            <div class="flex items-center gap-2 font-medium">
              {#if plan.direct}
                <span class="grid size-6 place-items-center rounded-full bg-success/15 text-success">
                  <Icon name="check" class="size-3.5" stroke={3} />
                </span>
                Plays in original quality
              {:else if plan.video_direct}
                <span class="grid size-6 place-items-center rounded-full bg-success/15 text-success">
                  <Icon name="check" class="size-3.5" stroke={3} />
                </span>
                Original picture, audio converted
              {:else}
                <span class="grid size-6 place-items-center rounded-full bg-warning/15 text-warning">
                  <Icon name="zap" class="size-3.5" />
                </span>
                Converted while it plays
              {/if}
            </div>
            <ul class="mt-2 space-y-1 text-xs text-base-content/60">
              <li>Video: {plan.video}</li>
              <li>Audio: {plan.audio}</li>
            </ul>
            {#if plan.reasons.length}
              <p class="mt-2 text-xs text-base-content/50">{plan.reasons.join("; ")}</p>
            {/if}
          </div>
        {/if}

        <label class="flex flex-col gap-1.5">
          <span class="flex items-center gap-2 text-sm font-medium">
            <Icon name="audio" class="size-4 text-secondary" /> Audio
          </span>
          {#if m.audio.length}
            <select
              class="select w-full"
              value={audioShown}
              onchange={(e) => setAudio(path, Number(e.currentTarget.value))}
            >
              {#each m.audio as a (a.index)}
                <option value={a.index}>{a.label}</option>
              {/each}
            </select>
          {:else}
            <span class="text-sm text-base-content/50">No audio</span>
          {/if}
        </label>

        <label class="flex flex-col gap-1.5">
          <span class="flex items-center gap-2 text-sm font-medium">
            <Icon name="subtitles" class="size-4 text-secondary" /> Subtitles
          </span>
          <select
            class="select w-full"
            value={subtitleShown}
            onchange={(e) => setSubtitle(path, e.currentTarget.value)}
          >
            {#each m.subtitles as s (s.key)}
              <option value={s.key} disabled={!s.available}>{s.label}</option>
            {/each}
          </select>
          {#if m.subtitles.length === 1}
            <span class="text-xs text-base-content/50">No subtitles in this file. A .srt next to it is picked up automatically.</span>
          {/if}
        </label>

        {#if playing}
          <p class="-mt-2 text-xs text-base-content/50">Changes switch on the TV right away.</p>
        {/if}
      {/if}

      <div class="collapse collapse-arrow rounded-box border border-base-300">
        <input type="checkbox" />
        <div class="collapse-title flex items-center gap-2 text-sm font-medium">
          <Icon name="settings" class="size-4" /> Advanced
        </div>
        <div class="collapse-content flex flex-col gap-3 text-sm">
          <label class="flex cursor-pointer items-start gap-3">
            <input
              type="checkbox"
              class="toggle toggle-primary toggle-sm mt-0.5"
              checked={app.options.forceTranscode}
              onchange={(e) => option("forceTranscode", e.currentTarget.checked)}
            />
            <span>
              Always convert
              <span class="block text-xs text-base-content/50">Use if a video plays with no picture or stutters.</span>
            </span>
          </label>
          <label class="flex cursor-pointer items-start gap-3">
            <input
              type="checkbox"
              class="toggle toggle-primary toggle-sm mt-0.5"
              checked={app.options.noHevc}
              onchange={(e) => option("noHevc", e.currentTarget.checked)}
            />
            <span>
              My TV can't play HEVC
              <span class="block text-xs text-base-content/50">Converts HEVC (H.265) videos to H.264.</span>
            </span>
          </label>
        </div>
      </div>
    </div>
  {/if}
</aside>
