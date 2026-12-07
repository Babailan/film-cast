<script>
  import {
    app,
    choice,
    setAudio,
    setSubtitle,
    setBurn,
    castFile,
    isPlaying,
    planFor,
    persist,
    addSubtitleFiles,
    removeSubtitleFile,
    resumeAt,
  } from "./store.svelte.js";
  import { open } from "@tauri-apps/plugin-dialog";
  import { length, resolution, size, fileName, time } from "./format.js";
  import Icon from "./Icon.svelte";
  import { Button } from "$lib/components/ui/button/index.js";
  import { Spinner } from "$lib/components/ui/spinner/index.js";
  import { Switch } from "$lib/components/ui/switch/index.js";
  import * as Alert from "$lib/components/ui/alert/index.js";
  import * as Select from "$lib/components/ui/select/index.js";
  import * as Collapsible from "$lib/components/ui/collapsible/index.js";
  import { checkNews } from "./news.svelte.js";

  const path = $derived(app.selected);
  const m = $derived(path ? app.media[path] : null);
  const thumb = $derived(path ? app.thumbs[path] : null);
  const picked = $derived(path && m && !m.error ? choice(path) : null);
  const playing = $derived(path ? isPlaying(path) : false);

  // While playing, show what the TV is actually using.
  const audioShown = $derived(playing ? app.status.audio_index : picked?.audio);

  async function pickSubtitles() {
    const p = path;
    const picked = await open({
      multiple: true,
      title: "Add subtitle files",
      filters: [{ name: "Subtitles", extensions: ["srt", "vtt"] }],
    });
    if (picked?.length) await addSubtitleFiles(p, picked);
  }

  const subtitleShown = $derived.by(() => {
    if (!playing) return picked?.subtitle;
    const s = app.status.subtitle;
    return s === "auto" ? (m?.default_subtitle ?? "off") : s;
  });

  let plan = $state(null);
  $effect(() => {
    // Re-plan when the file, TV, audio or subtitle track (an image track is
    // burned in) or options change.
    const p = path;
    void app.deviceId, picked?.audio, picked?.subtitle, picked?.burn, app.options.forceTranscode, app.options.noHevc;
    plan = null;
    if (p && m && !m.error) planFor(p).then((r) => p === app.selected && (plan = r));
  });

  const audioLabel = $derived(m?.audio?.find((a) => a.index === audioShown)?.label ?? "");
  const subtitleOption = $derived(m?.subtitles?.find((s) => s.key === subtitleShown));
  const subtitleLabel = $derived(subtitleOption?.label ?? "");
  // Picture tracks (PGS, VobSub, DVB) are read as text unless burned in.
  const burnShown = $derived(subtitleOption?.burn_only || (playing ? app.status.subtitle_burned : picked?.burn));
  let advancedOpen = $state(false);

  function option(name, value) {
    app.options[name] = value;
    persist();
  }
</script>

<aside class="flex w-80 shrink-0 flex-col overflow-y-auto border-l bg-background xl:w-96">
  {#if !path}
    <div class="flex flex-1 flex-col items-center justify-center gap-2 p-8 text-center text-muted-foreground">
      <Icon name="film" class="size-10" stroke={1.5} />
      <p class="text-sm">Pick a video to see its audio, subtitles and how it will play on your TV.</p>
    </div>
  {:else}
    <div class="relative aspect-video shrink-0 bg-muted">
      {#if thumb}
        <img src={thumb} alt="" class="size-full object-cover" draggable="false" />
      {:else}
        <div class="grid size-full place-items-center text-muted-foreground/50">
          <Icon name="film" class="size-12" stroke={1.5} />
        </div>
      {/if}
      <div class="absolute inset-0 bg-gradient-to-t from-background via-background/10 to-transparent"></div>
    </div>

    <div class="-mt-10 flex flex-col gap-5 p-5 pt-0">
      <div class="relative">
        <h3 class="line-clamp-3 text-lg leading-snug font-semibold break-words" title={m?.title || fileName(path)}>
          {m?.title || fileName(path)}
        </h3>
        {#if m && !m.error}
          <p class="mt-1 text-sm text-muted-foreground">
            {[length(m.duration), m.video && `${m.video.width}×${m.video.height}`, size(m.size_bytes)]
              .filter(Boolean)
              .join(" · ")}
          </p>
        {/if}
      </div>

      {#if m?.error}
        <Alert.Root variant="destructive">
          <Icon name="alert" class="size-4" />
          <Alert.Description>{m.error}</Alert.Description>
        </Alert.Root>
      {:else if !m}
        <div class="flex items-center gap-2 text-sm text-muted-foreground">
          <Spinner /> Reading the file…
        </div>
      {:else}
        {#if !playing}
          {@const resume = resumeAt(path)}
          {#if resume > 0}
            <div class="flex flex-col gap-2">
              <Button class="h-10 w-full" onclick={() => castFile(path, resume)} disabled={app.status?.busy}>
                <Icon name="cast" class="size-4" />
                Resume from {time(resume)}
              </Button>
              <Button variant="outline" class="w-full" onclick={() => castFile(path, 0)} disabled={app.status?.busy}>
                Start from the beginning
              </Button>
              {#if m.duration}
                <div class="h-1 overflow-hidden rounded-full bg-muted" title="{time(resume)} of {time(m.duration)} watched">
                  <div class="h-full bg-primary" style:width="{Math.min(100, (resume / m.duration) * 100)}%"></div>
                </div>
              {/if}
            </div>
          {:else}
            <Button class="h-10 w-full" onclick={() => castFile(path)} disabled={app.status?.busy}>
              <Icon name="cast" class="size-4" />
              Cast to TV
            </Button>
          {/if}
        {/if}

        {#if plan}
          <div class="rounded-lg border bg-card p-3 text-sm">
            <div class="flex items-center gap-2 font-medium">
              {#if plan.direct}
                <span class="grid size-6 place-items-center rounded-full bg-emerald-500/15 text-emerald-400">
                  <Icon name="check" class="size-3.5" stroke={3} />
                </span>
                Plays in original quality
              {:else if plan.video_direct}
                <span class="grid size-6 place-items-center rounded-full bg-emerald-500/15 text-emerald-400">
                  <Icon name="check" class="size-3.5" stroke={3} />
                </span>
                Original picture, audio converted
              {:else}
                <span class="grid size-6 place-items-center rounded-full bg-amber-500/15 text-amber-400">
                  <Icon name="zap" class="size-3.5" />
                </span>
                Converted while it plays
              {/if}
            </div>
            <ul class="mt-2 space-y-1 text-xs text-muted-foreground">
              <li>Video: {plan.video}</li>
              <li>Audio: {plan.audio}</li>
              {#if plan.subtitles}
                <li>Subtitles: {plan.subtitles}</li>
              {/if}
            </ul>
            {#if plan.reasons.length}
              <p class="mt-2 text-xs text-muted-foreground/80">{plan.reasons.join("; ")}</p>
            {/if}
          </div>
        {/if}

        <div class="flex flex-col gap-1.5">
          <span class="flex items-center gap-2 text-sm font-medium">
            <Icon name="audio" class="size-4 text-muted-foreground" /> Audio
          </span>
          {#if m.audio.length}
            <Select.Root
              type="single"
              value={String(audioShown)}
              onValueChange={(v) => setAudio(path, Number(v))}
            >
              <Select.Trigger class="w-full"><span class="truncate">{audioLabel}</span></Select.Trigger>
              <Select.Content>
                {#each m.audio as a (a.index)}
                  <Select.Item value={String(a.index)} label={a.label}>{a.label}</Select.Item>
                {/each}
              </Select.Content>
            </Select.Root>
          {:else}
            <span class="text-sm text-muted-foreground">No audio</span>
          {/if}
        </div>

        <div class="flex flex-col gap-1.5">
          <span class="flex items-center gap-2 text-sm font-medium">
            <Icon name="subtitles" class="size-4 text-muted-foreground" /> Subtitles
          </span>
          <Select.Root type="single" value={subtitleShown} onValueChange={(v) => setSubtitle(path, v)}>
            <Select.Trigger class="w-full"><span class="truncate">{subtitleLabel}</span></Select.Trigger>
            <Select.Content>
              {#each m.subtitles as s (s.key)}
                <Select.Item value={s.key} label={s.label} disabled={!s.available}>{s.label}</Select.Item>
              {/each}
            </Select.Content>
          </Select.Root>
          {#each m.subtitles.filter((s) => s.added) as s (s.file)}
            <div class="flex items-center gap-2 rounded-md bg-muted/50 py-1 pr-1 pl-2.5 text-xs">
              <span class="min-w-0 flex-1 truncate" title={s.file}>{fileName(s.file)}</span>
              <Button
                variant="ghost"
                size="icon"
                class="size-6"
                aria-label="Remove subtitle file"
                title="Remove"
                onclick={() => removeSubtitleFile(path, s.file)}
              >
                <Icon name="x" class="size-3.5" />
              </Button>
            </div>
          {/each}
          <Button variant="outline" size="sm" class="w-full" onclick={pickSubtitles}>
            <Icon name="plus" class="size-4" /> Add subtitle file…
          </Button>
          {#if m.subtitles.length === 1}
            <span class="text-xs text-muted-foreground">
              No subtitles in this video. Add a .srt or .vtt file; one named like the video, next to it, is picked up by itself.
            </span>
          {/if}
          {#if subtitleOption?.image}
            <label class="mt-1 flex cursor-pointer items-start justify-between gap-3 text-sm" class:cursor-default={subtitleOption.burn_only}>
              <span class="flex flex-col gap-0.5">
                <span>Burn into the picture</span>
                <span class="text-xs text-muted-foreground">
                  {#if subtitleOption.burn_only}
                    This track can't be read as text, so it is drawn in. Converts the video.
                  {:else}
                    Exact look, but converts the video. Off: read as text, video untouched.
                  {/if}
                </span>
              </span>
              <Switch
                class="mt-0.5"
                checked={burnShown}
                disabled={subtitleOption.burn_only}
                onCheckedChange={(v) => setBurn(path, v)}
              />
            </label>
          {/if}
        </div>

        {#if playing}
          <p class="-mt-2 text-xs text-muted-foreground">Changes switch on the TV right away.</p>
        {/if}
      {/if}

      <Collapsible.Root bind:open={advancedOpen} class="rounded-lg border">
        <Collapsible.Trigger
          class="flex w-full items-center gap-2 rounded-lg px-3 py-2.5 text-sm font-medium outline-none hover:bg-muted/50 focus-visible:ring-3 focus-visible:ring-ring/50"
        >
          <Icon name="settings" class="size-4" /> Advanced
          <svg class="ml-auto size-4 text-muted-foreground transition-transform" class:rotate-180={advancedOpen} viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="m6 9 6 6 6-6" /></svg>
        </Collapsible.Trigger>
        <Collapsible.Content class="flex flex-col gap-4 px-3 pt-1 pb-3 text-sm">
          <label class="flex cursor-pointer items-start justify-between gap-3">
            <span>
              Always convert
              <span class="block text-xs text-muted-foreground">Use if a video plays with no picture or stutters.</span>
            </span>
            <Switch
              class="mt-0.5"
              checked={app.options.forceTranscode}
              onCheckedChange={(v) => option("forceTranscode", v)}
            />
          </label>
          <label class="flex cursor-pointer items-start justify-between gap-3">
            <span>
              My TV can&#39;t play HEVC
              <span class="block text-xs text-muted-foreground">Converts HEVC (H.265) videos to H.264.</span>
            </span>
            <Switch
              class="mt-0.5"
              checked={app.options.noHevc}
              onCheckedChange={(v) => option("noHevc", v)}
            />
          </label>
          <label class="flex cursor-pointer items-start justify-between gap-3">
            <span>
              Check for updates and news
              <span class="block text-xs text-muted-foreground">Reads the latest release and announcements from GitHub at start-up.</span>
            </span>
            <Switch
              class="mt-0.5"
              checked={app.options.checkNews !== false}
              onCheckedChange={(v) => {
                option("checkNews", v);
                checkNews().catch(() => {});
              }}
            />
          </label>
        </Collapsible.Content>
      </Collapsible.Root>
    </div>
  {/if}
</aside>
