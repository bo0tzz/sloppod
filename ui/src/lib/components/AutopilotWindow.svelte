<script lang="ts">
  import { onMount } from 'svelte';
  import { absoluteTime, clockTime } from '#lib/format.ts';
  import { quotas } from '#lib/quotas.svelte.ts';

  /**
   * The five-hour window of the account a run is on (ADR 32), from its quota, as a meter of used and left with when it
   * resets. `compact` is a small meter with what's used, on a line, for a card. Nothing shows while the account has no such window.
   */
  let { account, compact = false }: { account: string; compact?: boolean } = $props();

  onMount(() => quotas.subscribe());

  const window = $derived(quotas.list.find((q) => q.credential_id === account)?.windows.find((w) => w.window === 'five_hour') ?? null);
  const used = $derived(Math.min(1, window?.utilization ?? 0));
</script>

{#if window}
  {@const resets = window.resets_at ? `Resets ${absoluteTime(window.resets_at)}` : undefined}
  {#if compact}
    <span class="flex items-center gap-1.5 text-xs" data-testid="autopilot-window" title={resets}>
      <span class="text-muted">5-hour window</span>
      <span class="bg-light-200 h-1.5 w-16 overflow-hidden rounded-full" aria-hidden="true">
        <span class="bg-primary block h-full rounded-full" style:width="{used * 100}%"></span>
      </span>
      <span class="tabular-nums" data-testid="autopilot-window-used">{Math.round(used * 100)}%</span>
    </span>
  {:else}
    <div class="flex flex-col gap-1 text-sm" data-testid="autopilot-window" title={resets}>
      <div class="flex flex-wrap items-baseline justify-between gap-x-4">
        <span class="text-muted text-xs">Five-hour window</span>
        <span class="flex gap-3 text-xs">
          <span><span class="text-muted">Used</span> <span data-testid="autopilot-window-used">{Math.round(used * 100)}%</span></span>
          <span><span class="text-muted">Left</span> <span data-testid="autopilot-window-left">{Math.round((1 - used) * 100)}%</span></span>
          {#if window.resets_at}
            <span><span class="text-muted">Resets</span> <span data-testid="autopilot-window-resets">{clockTime(window.resets_at)}</span></span>
          {/if}
        </span>
      </div>
      <div class="bg-light-200 h-1.5 overflow-hidden rounded-full">
        <div class="bg-primary h-full rounded-full" style:width="{used * 100}%"></div>
      </div>
    </div>
  {/if}
{/if}
