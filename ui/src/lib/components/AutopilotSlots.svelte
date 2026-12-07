<script lang="ts">
  /**
   * A run's slots (ADR 32) as a strip: those its sessions hold, those up to its target, and the rest. `compact` puts the
   * figures before it, held / target / slots, for a card.
   */
  let { taken, target, slots, compact = false }: { taken: number; target: number | null; slots: number; compact?: boolean } = $props();
</script>

{#snippet strip(cls: string)}
  <span class="flex {cls}" aria-hidden="true" data-testid="autopilot-slots-strip">
    {#each Array.from({ length: slots }, (_, i) => i) as i (i)}
      <span class="h-1.5 flex-1 rounded-full {i < taken ? 'bg-primary' : target !== null && i < target ? 'bg-primary/30' : 'bg-light-200'}"></span>
    {/each}
  </span>
{/snippet}

{#if compact}
  <span class="flex items-center gap-1.5 text-xs" title="Sessions holding slots / its target / slots">
    <span class="tabular-nums" data-testid="autopilot-slots-figure">{taken} / {target ?? '—'} / {slots}</span>
    {#if slots > 0}{@render strip('w-12 gap-0.5')}{/if}
  </span>
{:else if slots > 0}
  {@render strip('col-span-full gap-1')}
{/if}
