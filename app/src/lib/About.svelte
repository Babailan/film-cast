<script>
  // About Film Cast: the version, whether it is the newest, and a button to
  // check again. Opened from the app menu (the Film Cast name, top left).
  import { openUrl } from "@tauri-apps/plugin-opener";
  import { about, checkNews, compareVersions, update, installUpdate } from "./news.svelte.js";
  import { logProblem } from "./store.svelte.js";
  import Logo from "./Logo.svelte";
  import { Button } from "$lib/components/ui/button/index.js";
  import { Spinner } from "$lib/components/ui/spinner/index.js";
  import * as Dialog from "$lib/components/ui/dialog/index.js";

  let { open = $bindable(false) } = $props();

  const REPO = "https://github.com/Babailan/film-cast";

  const newer = $derived(about.latest && about.version && compareVersions(about.latest, about.version) > 0);
  const downloading = $derived(newer && update.version === about.latest ? update : null);
  const percent = $derived(downloading?.total ? Math.floor((downloading.done / downloading.total) * 100) : 0);

  function ago(t) {
    if (!t) return "";
    const min = Math.round((Date.now() - t) / 60000);
    if (min < 1) return "just now";
    if (min < 60) return `${min} min ago`;
    const h = Math.round(min / 60);
    return h < 24 ? `${h} h ago` : `${Math.round(h / 24)} days ago`;
  }

  function visit(url) {
    openUrl(url).catch((e) => logProblem("error", `open ${url}: ${e}`));
  }
</script>

<Dialog.Root bind:open>
  <Dialog.Content class="sm:max-w-sm">
    <div class="flex flex-col items-center gap-2 pt-2 text-center">
      <Logo class="size-14" />
      <Dialog.Title class="text-lg">Film Cast</Dialog.Title>
      <Dialog.Description>Version {about.version ?? "…"}</Dialog.Description>
    </div>

    <div class="rounded-lg border bg-muted/40 p-3 text-center text-sm">
      {#if about.checking}
        <span class="inline-flex items-center gap-2 text-muted-foreground"><Spinner /> Checking for updates…</span>
      {:else if about.error}
        <span class="text-muted-foreground">{about.error}</span>
      {:else if newer}
        <div class="flex flex-col items-center gap-2">
          <span>Version {about.latest} is available.</span>
          {#if downloading?.state === "downloading"}
            <div class="h-1.5 w-40 overflow-hidden rounded-full bg-muted">
              <div class="h-full bg-primary" style:width="{percent}%"></div>
            </div>
            <span class="text-xs text-muted-foreground">Downloading… {percent}%</span>
          {:else if downloading?.state === "ready" || downloading?.state === "installing"}
            <Button size="sm" disabled={downloading.state === "installing"} onclick={installUpdate}>
              {downloading.state === "installing" ? "Updating…" : "Restart and update"}
            </Button>
          {:else}
            <Button size="sm" variant="secondary" onclick={() => visit(`${REPO}/releases/latest`)}>Download</Button>
          {/if}
        </div>
      {:else if about.latest}
        <span>You have the latest version.</span>
        <span class="block text-xs text-muted-foreground">Checked {ago(about.checkedAt)}</span>
      {:else}
        <span class="text-muted-foreground">Not checked for updates yet.</span>
      {/if}
    </div>

    <div class="flex justify-center gap-2">
      <Button variant="outline" size="sm" disabled={about.checking} onclick={() => checkNews({ force: true })}>
        Check now
      </Button>
      <Button variant="outline" size="sm" onclick={() => visit(`${REPO}/releases`)}>What's new</Button>
    </div>

    <p class="text-center text-xs text-muted-foreground">
      Casts videos from this PC to Google Cast TVs.<br />
      MIT licence · uses GStreamer (LGPL) ·
      <button class="underline underline-offset-2 hover:text-foreground" onclick={() => visit(REPO)}>GitHub</button>
    </p>
  </Dialog.Content>
</Dialog.Root>
