<script>
  import { app, scan, persist, device, openLogs } from "./store.svelte.js";
  import Icon from "./Icon.svelte";

  const current = $derived(device());

  function pick(id) {
    app.deviceId = id;
    persist();
    document.activeElement?.blur();
  }
</script>

<header class="flex items-center gap-4 border-b border-base-300 bg-base-100 px-5 py-3">
  <div class="flex items-center gap-2.5">
    <div class="grid size-9 place-items-center rounded-xl bg-gradient-to-br from-primary to-secondary text-primary-content shadow-md">
      <Icon name="cast" class="size-5" />
    </div>
    <span class="text-lg font-semibold tracking-tight">film-cast</span>
  </div>

  <div class="flex-1"></div>

  <div class="dropdown dropdown-end">
    <div
      tabindex="0"
      role="button"
      class="btn btn-ghost h-auto min-h-11 gap-3 rounded-xl border border-base-300 px-3 py-1.5 font-normal normal-case"
    >
      <Icon name="tv" class="size-5 text-secondary" />
      <div class="text-left leading-tight">
        {#if current}
          <div class="text-sm font-medium">{current.name}</div>
          <div class="text-xs text-base-content/50">
            {current.model || current.address.split(":")[0]}
          </div>
        {:else if app.scanning}
          <div class="text-sm">Looking for TVs…</div>
        {:else}
          <div class="text-sm">No TV found</div>
          <div class="text-xs text-base-content/50">Turn it on, then refresh</div>
        {/if}
      </div>
      <svg class="size-4 opacity-50" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2"><path d="m6 9 6 6 6-6" /></svg>
    </div>
    <ul
      tabindex="-1"
      class="menu dropdown-content z-30 mt-2 w-72 rounded-box border border-base-300 bg-base-100 p-2 shadow-xl"
    >
      {#each app.devices as d (d.id)}
        <li>
          <button class:menu-active={d.id === app.deviceId} onclick={() => pick(d.id)}>
            <Icon name="tv" class="size-4" />
            <div class="flex-1 text-left">
              <div>{d.name}</div>
              <div class="text-xs opacity-60">
                {d.address.split(":")[0]} · {d.hevc ? `up to ${d.max_height === 2160 ? "4K" : "1080p"}, HEVC` : "H.264 only"}
              </div>
            </div>
          </button>
        </li>
      {:else}
        <li class="menu-disabled"><span>{app.scanning ? "Searching…" : "No TVs on this network"}</span></li>
      {/each}
    </ul>
  </div>

  <button
    class="btn btn-square btn-ghost rounded-xl"
    title="Open the log files (to report a problem)"
    onclick={openLogs}
  >
    <Icon name="log" />
  </button>

  <button
    class="btn btn-square btn-ghost rounded-xl"
    title="Look for TVs again"
    disabled={app.scanning}
    onclick={scan}
  >
    {#if app.scanning}
      <span class="loading loading-spinner loading-sm"></span>
    {:else}
      <Icon name="refresh" />
    {/if}
  </button>
</header>
