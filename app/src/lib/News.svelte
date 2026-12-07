<script>
  import { openUrl } from "@tauri-apps/plugin-opener";
  import { news, dismiss, update, installUpdate } from "./news.svelte.js";
  import { logProblem } from "./store.svelte.js";
  import Icon from "./Icon.svelte";
  import { Button } from "$lib/components/ui/button/index.js";

  // One notice at a time: updates first, then announcements in file order.
  const item = $derived(news.items[0]);
  // The update this notice is about, when it is being fetched or is ready.
  const upd = $derived(item?.kind === "update" && update.version === item.version && update.state !== "failed" && update.state !== "idle" ? update : null);
  const percent = $derived(upd?.total ? Math.floor((upd.done / upd.total) * 100) : 0);
  const message = $derived.by(() => {
    if (!upd) return item?.message;
    if (upd.state === "downloading") return `Downloading Film Cast ${upd.version}… ${percent}%`;
    if (upd.state === "installing") return `Installing Film Cast ${upd.version}…`;
    if (upd.error) return `Film Cast ${upd.version} is ready, but was not installed: ${upd.error}`;
    return `Film Cast ${upd.version} is ready. Restart to update; your library and settings stay.`;
  });

  const tone = {
    update: "border-primary/30 bg-primary/10",
    info: "border-border bg-muted/50",
    warning: "border-amber-500/40 bg-amber-500/10 text-amber-200",
  };

  function open(url) {
    openUrl(url).catch((e) => logProblem("error", `open ${url}: ${e}`));
  }
</script>

{#if item}
  <div class="flex items-center gap-3 border-b px-5 py-2 text-sm {tone[item.kind]}" role="status">
    <Icon name={item.kind === "warning" ? "alert" : item.kind === "update" ? "upload" : "flag"} class="size-4 shrink-0" />
    <p class="min-w-0 flex-1 truncate" title={message}>{message}</p>
    {#if upd?.state === "downloading"}
      <div class="h-1.5 w-32 shrink-0 overflow-hidden rounded-full bg-muted">
        <div class="h-full bg-primary transition-[width]" style:width="{percent}%"></div>
      </div>
    {/if}
    {#if news.items.length > 1}
      <span class="shrink-0 text-xs text-muted-foreground">1 of {news.items.length}</span>
    {/if}
    {#if upd}
      {#if upd.state !== "downloading"}
        <Button size="sm" class="h-7" disabled={upd.state === "installing"} onclick={installUpdate}>
          {upd.state === "installing" ? "Updating…" : "Restart and update"}
        </Button>
      {/if}
    {:else if item.link}
      <Button size="sm" variant={item.kind === "update" ? "default" : "secondary"} class="h-7" onclick={() => open(item.link)}>
        {item.linkText}
      </Button>
    {/if}
    <Button variant="ghost" size="icon" class="size-7" title="Dismiss" onclick={() => dismiss(item.id)}>
      <Icon name="x" class="size-3.5" />
    </Button>
  </div>
{/if}
