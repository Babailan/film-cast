<script>
  import { onMount } from "svelte";
  import { getCurrentWebview } from "@tauri-apps/api/webview";
  import { app, init, addFiles } from "./lib/store.svelte.js";
  import Header from "./lib/Header.svelte";
  import Library from "./lib/Library.svelte";
  import Details from "./lib/Details.svelte";
  import PlayerBar from "./lib/PlayerBar.svelte";
  import Icon from "./lib/Icon.svelte";

  let dragging = $state(false);

  onMount(() => {
    init();
    let unlisten;
    getCurrentWebview()
      .onDragDropEvent((e) => {
        const t = e.payload.type;
        if (t === "enter" || t === "over") dragging = true;
        else if (t === "leave") dragging = false;
        else if (t === "drop") {
          dragging = false;
          if (e.payload.paths?.length) addFiles(e.payload.paths);
        }
      })
      .then((u) => (unlisten = u));
    return () => unlisten?.();
  });
</script>

{#if app.fatal}
  <main class="grid h-full place-items-center p-8">
    <div class="card bg-base-100 max-w-xl shadow-xl">
      <div class="card-body gap-4">
        <div class="flex items-center gap-3 text-error">
          <Icon name="alert" class="size-7" />
          <h1 class="card-title">film-cast can't start</h1>
        </div>
        <p class="text-base-content/80 whitespace-pre-line">{app.fatal}</p>
      </div>
    </div>
  </main>
{:else}
  <div class="flex h-full flex-col">
    <Header />
    <div class="flex min-h-0 flex-1">
      <Library />
      <Details />
    </div>
    <PlayerBar />
  </div>

  {#if dragging}
    <div
      class="pointer-events-none fixed inset-3 z-40 grid place-items-center rounded-box border-2 border-dashed border-primary bg-primary/10 backdrop-blur-sm"
    >
      <div class="flex flex-col items-center gap-3 text-primary">
        <Icon name="upload" class="size-12" />
        <p class="text-lg font-semibold">Drop to add to your library</p>
      </div>
    </div>
  {/if}
{/if}

<div class="toast toast-end toast-top z-50 mt-14">
  {#each app.toasts as t (t.id)}
    <div
      class="alert max-w-md shadow-lg"
      class:alert-error={t.kind === "error"}
      class:alert-warning={t.kind === "warning"}
      class:alert-info={t.kind === "info"}
    >
      <span class="text-sm">{t.message}</span>
    </div>
  {/each}
</div>
