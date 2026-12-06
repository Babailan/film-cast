<script>
  import { openUrl } from "@tauri-apps/plugin-opener";
  import { news, dismiss } from "./news.svelte.js";
  import { logProblem } from "./store.svelte.js";
  import Icon from "./Icon.svelte";
  import { Button } from "$lib/components/ui/button/index.js";

  // One notice at a time: updates first, then announcements in file order.
  const item = $derived(news.items[0]);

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
    <p class="min-w-0 flex-1 truncate" title={item.message}>{item.message}</p>
    {#if news.items.length > 1}
      <span class="shrink-0 text-xs text-muted-foreground">1 of {news.items.length}</span>
    {/if}
    {#if item.link}
      <Button size="sm" variant={item.kind === "update" ? "default" : "secondary"} class="h-7" onclick={() => open(item.link)}>
        {item.linkText}
      </Button>
    {/if}
    <Button variant="ghost" size="icon" class="size-7" title="Dismiss" onclick={() => dismiss(item.id)}>
      <Icon name="x" class="size-3.5" />
    </Button>
  </div>
{/if}
