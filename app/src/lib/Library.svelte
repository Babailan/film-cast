<script>
  import { open } from "@tauri-apps/plugin-dialog";
  import { app, addFiles, removeFile, clearFiles, castFile, isPlaying, persist } from "./store.svelte.js";
  import { length, resolution, size, fileName, time } from "./format.js";
  import Icon from "./Icon.svelte";
  import { Button } from "$lib/components/ui/button/index.js";
  import { Badge } from "$lib/components/ui/badge/index.js";
  import { Skeleton } from "$lib/components/ui/skeleton/index.js";

  const EXTENSIONS = ["mkv", "mp4", "m4v", "mov", "avi", "wmv", "ts", "m2ts", "webm", "mpg", "mpeg"];

  async function browse() {
    const picked = await open({
      multiple: true,
      title: "Add videos",
      filters: [{ name: "Videos", extensions: EXTENSIONS }],
    });
    if (picked?.length) addFiles(picked);
  }

  function select(path) {
    app.selected = path;
    persist();
  }

  function setView(view) {
    app.view = view;
    persist();
  }
</script>

{#snippet thumbnail(path, iconSize)}
  {@const thumb = app.thumbs[path]}
  {#if thumb}
    <img src={thumb} alt="" class="size-full object-cover" draggable="false" />
  {:else if thumb === null || app.media[path]?.error}
    <div class="grid size-full place-items-center text-muted-foreground/50">
      <Icon name="film" class={iconSize} stroke={1.5} />
    </div>
  {:else}
    <Skeleton class="size-full rounded-none" />
  {/if}
  {@const watched = app.resume[path]}
  {@const total = app.media[path]?.duration}
  {#if watched && total}
    <div class="absolute inset-x-0 bottom-0 h-1 bg-black/50" title="Left off at {time(watched)}">
      <div class="h-full bg-primary" style:width="{Math.min(100, (watched / total) * 100)}%"></div>
    </div>
  {/if}
{/snippet}

{#snippet badges(m)}
  {#if m.video}
    <Badge variant="outline" class="h-4 px-1.5 text-[10px]">{resolution(m.video)}</Badge>
    <Badge variant="outline" class="h-4 px-1.5 text-[10px]">{m.video.codec}</Badge>
    {#if m.video.bit_depth > 8}
      <Badge variant="outline" class="h-4 px-1.5 text-[10px]">{m.video.bit_depth}-bit</Badge>
    {/if}
  {/if}
{/snippet}

{#snippet onTv()}
  <Badge class="gap-1.5">
    <span class="size-1.5 animate-pulse rounded-full bg-emerald-500"></span> On TV
  </Badge>
{/snippet}

<section class="flex min-w-0 flex-1 flex-col">
  <div class="flex items-center gap-3 px-6 pt-5 pb-1">
    <h2 class="text-xl font-semibold">Library</h2>
    {#if app.files.length}
      <Badge variant="secondary">{app.files.length}</Badge>
    {/if}
    <div class="flex-1"></div>
    {#if app.files.length}
      <div class="flex items-center rounded-md border p-0.5" role="group" aria-label="Library view">
        {#each [["list", "List"], ["grid", "Thumbnails"]] as [view, label] (view)}
          <Button
            variant={app.view === view ? "secondary" : "ghost"}
            size="icon"
            class="size-7"
            title={label}
            aria-pressed={app.view === view}
            onclick={() => setView(view)}
          >
            <Icon name={view} class="size-4" />
          </Button>
        {/each}
      </div>
      <Button variant="ghost" size="sm" onclick={clearFiles}>
        <Icon name="trash" class="size-3.5" /> Clear
      </Button>
    {/if}
    <Button size="sm" onclick={browse}>
      <Icon name="plus" class="size-3.5" /> Add videos
    </Button>
  </div>

  {#if !app.files.length}
    <div class="flex flex-1 items-center justify-center p-6">
      <button
        class="flex w-full max-w-lg flex-col items-center gap-4 rounded-xl border-2 border-dashed px-8 py-14 text-center transition hover:border-foreground/30 hover:bg-muted/30"
        onclick={browse}
      >
        <div class="grid size-16 place-items-center rounded-2xl bg-muted text-foreground">
          <Icon name="film" class="size-8" />
        </div>
        <div>
          <p class="text-lg font-semibold">Drop videos here</p>
          <p class="mt-1 text-sm text-muted-foreground">
            or click to browse. MKV, MP4, AVI, WebM and more: anything your TV can't play is converted on the fly.
          </p>
        </div>
      </button>
    </div>
  {:else if app.view === "list"}
    <div class="flex-1 overflow-y-auto px-6 pt-2 pb-6">
      <div class="flex flex-col gap-1">
        {#each app.files as path (path)}
          {@const m = app.media[path]}
          {@const playing = isPlaying(path)}
          <div
            role="button"
            tabindex="0"
            class="group flex cursor-pointer items-center gap-4 rounded-lg border p-2 pr-3 text-left transition hover:bg-muted/50"
            class:border-ring={app.selected === path}
            class:bg-muted={app.selected === path}
            class:border-transparent={app.selected !== path}
            onclick={() => select(path)}
            ondblclick={() => castFile(path)}
            onkeydown={(e) => e.key === "Enter" && castFile(path)}
          >
            <div class="relative aspect-video w-28 shrink-0 overflow-hidden rounded-md bg-muted">
              {@render thumbnail(path, "size-6")}
            </div>

            <div class="flex min-w-0 flex-1 flex-col gap-1">
              <p class="truncate text-sm font-medium" title={path}>{m?.title || fileName(path)}</p>
              {#if m?.error}
                <p class="truncate text-xs text-destructive">{m.error}</p>
              {:else if m}
                <div class="flex flex-wrap items-center gap-1.5">
                  {#if playing}{@render onTv()}{/if}
                  {@render badges(m)}
                </div>
              {:else}
                <Skeleton class="h-4 w-1/3" />
              {/if}
            </div>

            <span class="w-16 shrink-0 text-right text-xs text-muted-foreground tabular">
              {m?.duration ? length(m.duration) : ""}
            </span>
            <span class="w-16 shrink-0 text-right text-xs text-muted-foreground tabular">
              {m ? size(m.size_bytes) : ""}
            </span>

            <div class="flex shrink-0 items-center gap-1 opacity-0 transition group-hover:opacity-100 group-focus-within:opacity-100">
              <Button
                size="icon"
                class="size-8 rounded-full"
                title="Cast to TV"
                onclick={(e) => {
                  e.stopPropagation();
                  castFile(path);
                }}
              >
                <Icon name="play" class="size-3.5 translate-x-px" />
              </Button>
              <Button
                variant="ghost"
                size="icon"
                class="size-8 rounded-full hover:bg-destructive hover:text-white"
                title="Remove from library"
                onclick={(e) => {
                  e.stopPropagation();
                  removeFile(path);
                }}
              >
                <Icon name="x" class="size-3.5" />
              </Button>
            </div>
          </div>
        {/each}
      </div>
    </div>
  {:else}
    <!-- pt-2: room for the selected card's ring and hover lift, which a scroll box clips. -->
    <div class="flex-1 overflow-y-auto px-6 pt-2 pb-6">
      <div class="grid grid-cols-[repeat(auto-fill,minmax(220px,1fr))] gap-5">
        {#each app.files as path (path)}
          {@const m = app.media[path]}
          {@const playing = isPlaying(path)}
          <div
            role="button"
            tabindex="0"
            class="group relative flex cursor-pointer flex-col overflow-hidden rounded-xl border bg-card text-left ring-2 transition hover:-translate-y-0.5 hover:shadow-lg"
            class:ring-ring={app.selected === path}
            class:ring-transparent={app.selected !== path}
            onclick={() => select(path)}
            ondblclick={() => castFile(path)}
            onkeydown={(e) => e.key === "Enter" && castFile(path)}
          >
            <div class="relative aspect-video overflow-hidden bg-muted">
              {@render thumbnail(path, "size-10")}

              <div class="absolute inset-0 bg-gradient-to-t from-black/70 via-transparent to-transparent"></div>

              {#if m?.duration}
                <Badge class="absolute right-2 bottom-2 bg-black/60 text-white tabular">
                  {length(m.duration)}
                </Badge>
              {/if}
              {#if playing}
                <div class="absolute top-2 left-2">{@render onTv()}</div>
              {/if}

              <Button
                size="icon-lg"
                class="absolute top-1/2 left-1/2 -translate-x-1/2 -translate-y-1/2 scale-90 rounded-full opacity-0 shadow-lg transition group-hover:scale-100 group-hover:opacity-100 hover:bg-primary"
                title="Cast to TV"
                onclick={(e) => {
                  e.stopPropagation();
                  castFile(path);
                }}
              >
                <Icon name="play" class="size-4 translate-x-px" />
              </Button>
              <button
                class="absolute top-2 right-2 grid size-6 place-items-center rounded-full bg-black/60 text-white opacity-0 transition group-hover:opacity-100 hover:bg-destructive"
                title="Remove from library"
                onclick={(e) => {
                  e.stopPropagation();
                  removeFile(path);
                }}
              >
                <Icon name="x" class="size-3.5" />
              </button>
            </div>

            <div class="flex flex-col gap-1.5 p-3">
              <p class="line-clamp-2 text-sm leading-snug font-medium" title={path}>
                {m?.title || fileName(path)}
              </p>
              {#if m?.error}
                <p class="text-xs text-destructive line-clamp-2">{m.error}</p>
              {:else if m}
                <div class="flex flex-wrap items-center gap-1.5 text-xs text-muted-foreground">
                  {@render badges(m)}
                  <span class="ml-auto">{size(m.size_bytes)}</span>
                </div>
              {:else}
                <Skeleton class="h-4 w-2/3" />
              {/if}
            </div>
          </div>
        {/each}
      </div>
    </div>
  {/if}
</section>
