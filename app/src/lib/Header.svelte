<script>
  import { app, persist, device, openLogs, logProblem } from "./store.svelte.js";
  import { checkNews } from "./news.svelte.js";
  import About from "./About.svelte";
  import Icon from "./Icon.svelte";
  import Logo from "./Logo.svelte";
  import { openUrl } from "@tauri-apps/plugin-opener";
  import { Button } from "$lib/components/ui/button/index.js";
  import * as DropdownMenu from "$lib/components/ui/dropdown-menu/index.js";
  import { getCurrentWindow } from "@tauri-apps/api/window";
  import { onMount } from "svelte";

  // The window has no system title bar: this bar is it (drag to move,
  // double-click to maximize) and carries the window buttons.
  const win = getCurrentWindow();
  let maximized = $state(false);
  onMount(() => {
    let unlisten;
    const sync = async () => (maximized = await win.isMaximized());
    sync();
    win.onResized(sync).then((u) => (unlisten = u));
    return () => unlisten?.();
  });

  const current = $derived(device());
  // The dot in the picker: green when the TV is there, pulsing while it plays.
  const casting = $derived(!!app.status?.title && current && app.status?.device === current.name);

  function pick(id) {
    app.deviceId = id;
    persist();
  }

  // Opens in the default browser, not in this window.
  const REPORT_URL = "https://github.com/Babailan/film-cast/issues/new";
  function report() {
    openUrl(REPORT_URL).catch((e) => logProblem("error", `open report page: ${e}`));
  }

  let aboutOpen = $state(false);

  function setCheckUpdates(on) {
    app.options.checkNews = on;
    persist();
    checkNews();
  }

  function quality(d) {
    return d.hevc ? `${d.max_height === 2160 ? "4K" : "1080p"} · HEVC` : "H.264 only";
  }
</script>

<header data-tauri-drag-region class="grid h-12 shrink-0 grid-cols-[1fr_auto_1fr] items-center gap-4 border-b bg-background pl-3">
  <!-- Brand: also the app menu -->
  <div data-tauri-drag-region class="flex items-center">
    <DropdownMenu.Root>
      <DropdownMenu.Trigger>
        {#snippet child({ props })}
          <button
            {...props}
            class="group flex h-8 items-center gap-2.5 rounded-md pr-2 pl-1 outline-none hover:bg-muted focus-visible:ring-3 focus-visible:ring-ring/50 aria-expanded:bg-muted"
            title="Film Cast menu"
          >
            <Logo class="size-7" />
            <span class="text-sm font-semibold tracking-tight">Film Cast</span>
            <svg class="size-3.5 text-muted-foreground transition-transform group-aria-expanded:rotate-180" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="m6 9 6 6 6-6" /></svg>
          </button>
        {/snippet}
      </DropdownMenu.Trigger>
      <DropdownMenu.Content class="w-56" align="start" sideOffset={6}>
        <DropdownMenu.Item onSelect={() => (aboutOpen = true)}>About Film Cast</DropdownMenu.Item>
        <DropdownMenu.Separator />
        <DropdownMenu.CheckboxItem checked={app.options.checkNews !== false} onCheckedChange={setCheckUpdates}>
          Check for updates
        </DropdownMenu.CheckboxItem>
      </DropdownMenu.Content>
    </DropdownMenu.Root>
  </div>

  <!-- TV picker, centered -->
  <DropdownMenu.Root>
    <DropdownMenu.Trigger>
      {#snippet child({ props })}
        <button
          {...props}
          class="group flex h-8 w-80 items-center gap-2.5 rounded-full border bg-muted/40 pr-3 pl-3.5 text-left text-sm transition-colors outline-none hover:bg-muted focus-visible:ring-3 focus-visible:ring-ring/50 aria-expanded:bg-muted"
        >
          <span class="relative flex size-2 shrink-0">
            {#if casting}
              <span class="absolute inline-flex size-full animate-ping rounded-full bg-emerald-400 opacity-60"></span>
            {/if}
            <span
              class="relative inline-flex size-2 rounded-full"
              class:bg-emerald-400={current}
              class:bg-muted-foreground={!current && !app.scanning}
              class:bg-amber-400={!current && app.scanning}
              class:animate-pulse={!current && app.scanning}
            ></span>
          </span>
          <Icon name="tv" class="size-4 shrink-0 text-muted-foreground" />
          <span class="min-w-0 flex-1 truncate">
            {#if current}
              <span class="font-medium">{current.name}</span>
              <span class="text-muted-foreground"> · {quality(current)}</span>
            {:else if app.scanning}
              <span class="text-muted-foreground">Looking for TVs…</span>
            {:else}
              <span class="text-muted-foreground">No TV found yet. Turn it on; it shows up by itself</span>
            {/if}
          </span>
          <svg class="size-4 shrink-0 text-muted-foreground transition-transform group-aria-expanded:rotate-180" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="m6 9 6 6 6-6" /></svg>
        </button>
      {/snippet}
    </DropdownMenu.Trigger>
    <DropdownMenu.Content class="w-80" align="center" sideOffset={6}>
      <DropdownMenu.Group>
        <DropdownMenu.Label>TVs on this network</DropdownMenu.Label>
        {#each app.devices as d (d.id)}
          <DropdownMenu.Item class="gap-3 py-2" onSelect={() => pick(d.id)}>
            <Icon name="tv" class="size-4 text-muted-foreground" />
            <div class="min-w-0 flex-1">
              <div class="truncate">{d.name}</div>
              <div class="text-xs text-muted-foreground">{d.address.split(":")[0]} · {quality(d)}</div>
            </div>
            {#if d.id === app.deviceId}
              <Icon name="check" class="size-4" />
            {/if}
          </DropdownMenu.Item>
        {:else}
          <DropdownMenu.Item disabled>{app.scanning ? "Searching…" : "No TVs on this network"}</DropdownMenu.Item>
        {/each}
      </DropdownMenu.Group>
    </DropdownMenu.Content>
  </DropdownMenu.Root>

  <!-- Actions + window buttons -->
  <div data-tauri-drag-region class="flex h-full items-center justify-end gap-1">
    <Button variant="ghost" size="sm" title="Report a problem on GitHub (opens your browser)" onclick={report}>
      <Icon name="flag" class="size-3.5" /> Report
    </Button>
    <Button variant="ghost" size="icon" title="Open the log files (to report a problem)" onclick={openLogs}>
      <Icon name="log" class="size-4" />
    </Button>

    <div class="mx-1 h-5 w-px bg-border"></div>

    <div class="flex h-full">
      <button class="winbtn" title="Minimize" aria-label="Minimize" onclick={() => win.minimize()}>
        <svg viewBox="0 0 10 10" class="size-2.5"><path d="M0 5h10" stroke="currentColor" stroke-width="1" /></svg>
      </button>
      <button
        class="winbtn"
        title={maximized ? "Restore" : "Maximize"}
        aria-label={maximized ? "Restore" : "Maximize"}
        onclick={() => win.toggleMaximize()}
      >
        {#if maximized}
          <svg viewBox="0 0 10 10" class="size-2.5" fill="none" stroke="currentColor" stroke-width="1"><path d="M2.5 2.5V.5h7v7h-2M.5 2.5h7v7h-7z" /></svg>
        {:else}
          <svg viewBox="0 0 10 10" class="size-2.5" fill="none" stroke="currentColor" stroke-width="1"><rect x=".5" y=".5" width="9" height="9" /></svg>
        {/if}
      </button>
      <button class="winbtn winbtn-close" title="Close" aria-label="Close" onclick={() => win.close()}>
        <svg viewBox="0 0 10 10" class="size-2.5" stroke="currentColor" stroke-width="1"><path d="M.5.5l9 9M9.5.5l-9 9" /></svg>
      </button>
    </div>
  </div>
</header>

<About bind:open={aboutOpen} />

<style>
  .winbtn {
    display: grid;
    place-items: center;
    width: 2.875rem;
    height: 100%;
    color: var(--muted-foreground);
    transition: background-color 0.1s, color 0.1s;
  }
  .winbtn:hover {
    background: var(--muted);
    color: var(--foreground);
  }
  .winbtn-close:hover {
    background: #c42b1c;
    color: #fff;
  }
</style>
