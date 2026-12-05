<script>
  import { open } from "@tauri-apps/plugin-dialog";
  import { app, addFiles, removeFile, clearFiles, castFile, isPlaying, persist } from "./store.svelte.js";
  import { length, resolution, size, fileName } from "./format.js";
  import Icon from "./Icon.svelte";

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
</script>

<section class="flex min-w-0 flex-1 flex-col">
  <div class="flex items-center gap-3 px-6 pt-5 pb-3">
    <h2 class="text-xl font-semibold">Library</h2>
    {#if app.files.length}
      <span class="badge badge-ghost badge-sm">{app.files.length}</span>
    {/if}
    <div class="flex-1"></div>
    {#if app.files.length}
      <button class="btn btn-ghost btn-sm" onclick={clearFiles}>
        <Icon name="trash" class="size-4" /> Clear
      </button>
    {/if}
    <button class="btn btn-primary btn-sm" onclick={browse}>
      <Icon name="plus" class="size-4" /> Add videos
    </button>
  </div>

  {#if !app.files.length}
    <div class="flex flex-1 items-center justify-center p-6">
      <button
        class="flex w-full max-w-lg flex-col items-center gap-4 rounded-box border-2 border-dashed border-base-300 px-8 py-14 text-center transition hover:border-primary/60 hover:bg-base-100/50"
        onclick={browse}
      >
        <div class="grid size-16 place-items-center rounded-2xl bg-primary/15 text-primary">
          <Icon name="film" class="size-8" />
        </div>
        <div>
          <p class="text-lg font-semibold">Drop videos here</p>
          <p class="mt-1 text-sm text-base-content/60">
            or click to browse. MKV, MP4, AVI, WebM and more: anything your TV can't play is converted on the fly.
          </p>
        </div>
      </button>
    </div>
  {:else}
    <div class="flex-1 overflow-y-auto px-6 pb-6">
      <div class="grid grid-cols-[repeat(auto-fill,minmax(220px,1fr))] gap-5">
        {#each app.files as path (path)}
          {@const m = app.media[path]}
          {@const thumb = app.thumbs[path]}
          {@const playing = isPlaying(path)}
          <div
            role="button"
            tabindex="0"
            class="group relative flex cursor-pointer flex-col overflow-hidden rounded-box bg-base-100 text-left shadow-sm ring-2 transition hover:-translate-y-0.5 hover:shadow-lg"
            class:ring-primary={app.selected === path}
            class:ring-transparent={app.selected !== path}
            onclick={() => select(path)}
            ondblclick={() => castFile(path)}
            onkeydown={(e) => e.key === "Enter" && castFile(path)}
          >
            <div class="relative aspect-video overflow-hidden bg-base-300">
              {#if thumb}
                <img src={thumb} alt="" class="size-full object-cover" draggable="false" />
              {:else if thumb === null || m?.error}
                <div class="grid size-full place-items-center text-base-content/30">
                  <Icon name="film" class="size-10" stroke={1.5} />
                </div>
              {:else}
                <div class="skeleton size-full rounded-none"></div>
              {/if}

              <div class="absolute inset-0 bg-gradient-to-t from-black/70 via-transparent to-transparent"></div>

              {#if m?.duration}
                <span class="badge badge-sm absolute right-2 bottom-2 border-0 bg-black/60 text-white tabular">
                  {length(m.duration)}
                </span>
              {/if}
              {#if playing}
                <span class="badge badge-primary badge-sm absolute top-2 left-2 gap-1.5 font-medium">
                  <span class="size-1.5 animate-pulse rounded-full bg-current"></span> On TV
                </span>
              {/if}

              <button
                class="btn btn-circle btn-primary absolute top-1/2 left-1/2 -translate-x-1/2 -translate-y-1/2 scale-90 opacity-0 shadow-lg transition group-hover:scale-100 group-hover:opacity-100"
                title="Cast to TV"
                onclick={(e) => {
                  e.stopPropagation();
                  castFile(path);
                }}
              >
                <Icon name="play" class="size-5 translate-x-px" />
              </button>
              <button
                class="btn btn-circle btn-xs absolute top-2 right-2 border-0 bg-black/60 text-white opacity-0 transition group-hover:opacity-100 hover:bg-error"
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
                <p class="text-xs text-error line-clamp-2">{m.error}</p>
              {:else if m}
                <div class="flex flex-wrap items-center gap-1.5 text-xs text-base-content/60">
                  {#if m.video}
                    <span class="badge badge-outline badge-xs">{resolution(m.video)}</span>
                    <span class="badge badge-outline badge-xs">{m.video.codec}</span>
                    {#if m.video.bit_depth > 8}
                      <span class="badge badge-outline badge-xs">{m.video.bit_depth}-bit</span>
                    {/if}
                  {/if}
                  <span class="ml-auto">{size(m.size_bytes)}</span>
                </div>
              {:else}
                <div class="skeleton h-4 w-2/3"></div>
              {/if}
            </div>
          </div>
        {/each}
      </div>
    </div>
  {/if}
</section>
