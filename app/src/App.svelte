<script>
  import { onMount } from "svelte";
  import { getCurrentWebview } from "@tauri-apps/api/webview";
  import { app, init, addFiles, addSubtitleFiles } from "./lib/store.svelte.js";
  import Header from "./lib/Header.svelte";
  import Library from "./lib/Library.svelte";
  import Details from "./lib/Details.svelte";
  import PlayerBar from "./lib/PlayerBar.svelte";
  import News from "./lib/News.svelte";
  import { checkNews } from "./lib/news.svelte.js";
  import Icon from "./lib/Icon.svelte";
  import * as Card from "$lib/components/ui/card/index.js";
  import * as Alert from "$lib/components/ui/alert/index.js";

  let dragging = $state(false);

  onMount(() => {
    init();
    checkNews().catch(() => {});
    let unlisten;
    getCurrentWebview()
      .onDragDropEvent((e) => {
        const t = e.payload.type;
        if (t === "enter" || t === "over") dragging = true;
        else if (t === "leave") dragging = false;
        else if (t === "drop") {
          dragging = false;
          const paths = e.payload.paths ?? [];
          // Subtitle files go to the selected video, the rest to the library.
          const isSub = (p) => /.(srt|vtt)$/i.test(p);
          const subs = paths.filter(isSub);
          const videos = paths.filter((p) => !isSub(p));
          if (subs.length && app.selected) addSubtitleFiles(app.selected, subs);
          if (videos.length) addFiles(videos);
        }
      })
      .then((u) => (unlisten = u));
    return () => unlisten?.();
  });
</script>

{#if app.fatal}
  <main class="grid h-full place-items-center p-8">
    <Card.Root class="max-w-xl">
      <Card.Header>
        <Card.Title class="flex items-center gap-3 text-destructive">
          <Icon name="alert" class="size-6" />
          film-cast can&#39;t start
        </Card.Title>
      </Card.Header>
      <Card.Content>
        <p class="whitespace-pre-line text-muted-foreground">{app.fatal}</p>
      </Card.Content>
    </Card.Root>
  </main>
{:else}
  <div class="flex h-full flex-col">
    <Header />
    <News />
    <div class="flex min-h-0 flex-1">
      <Library />
      <Details />
    </div>
    <PlayerBar />
  </div>

  {#if dragging}
    <div
      class="pointer-events-none fixed inset-3 z-40 grid place-items-center rounded-xl border-2 border-dashed border-foreground/40 bg-background/70 backdrop-blur-sm"
    >
      <div class="flex flex-col items-center gap-3 text-foreground">
        <Icon name="upload" class="size-12" />
        <p class="text-lg font-semibold">Drop to add to your library</p>
        {#if app.selected}
          <p class="text-sm text-muted-foreground">Subtitle files (.srt, .vtt) are added to the selected video</p>
        {/if}
      </div>
    </div>
  {/if}
{/if}

<div class="pointer-events-none fixed top-16 right-4 z-50 flex w-full max-w-md flex-col items-end gap-2">
  {#each app.toasts as t (t.id)}
    <Alert.Root
      variant={t.kind === "error" ? "destructive" : "default"}
      class="pointer-events-auto bg-popover shadow-lg {t.kind === 'warning' ? 'border-amber-500/40 text-amber-400' : ''}"
    >
      <Icon name={t.kind === "info" ? "check" : "alert"} class="size-4" />
      <Alert.Description class="text-sm {t.kind === 'warning' ? 'text-amber-200/90' : ''}">{t.message}</Alert.Description>
    </Alert.Root>
  {/each}
</div>
