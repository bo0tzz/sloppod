<script lang="ts">
  import { Icon } from '@immich/ui';
  import { mdiChevronDown, mdiChevronRight, mdiTagOutline } from '@mdi/js';
  import type { Session } from '#lib/api.ts';
  import { UNTAGGED, tagFilter, tagsInUse } from '#lib/tags.svelte.ts';

  /** Narrows the session list to one or more tags, or to the untagged sessions (ADR 31). */
  let { sessions, compact = false }: { sessions: Session[]; compact?: boolean } = $props();

  // One tag per repository adds up: the most used show, the rest behind "more". In the sidebar only what's chosen
  // shows until it's opened.
  const SHOWN = 8;
  let expanded = $state(false);

  const tags = $derived([
    ...tagsInUse(sessions),
    ...(sessions.some((session) => session.tags.length === 0)
      ? [{ id: UNTAGGED, name: 'Untagged', count: sessions.filter((session) => session.tags.length === 0).length }]
      : []),
  ]);
  const active = $derived(tagFilter.active(sessions));
  const shown = $derived(
    expanded ? tags : tags.filter((tag, index) => active.includes(tag.id) || (!compact && index < SHOWN)),
  );
  const hidden = $derived(tags.length - shown.length);
</script>

{#if tags.length > 1 || active.length > 0}
  <div class="flex flex-wrap items-center gap-1.5 {compact ? 'px-3 pt-2' : ''}" role="group" aria-label="Narrow to tags" data-testid="tag-filter">
    {#if compact}
      <button
        type="button"
        class="text-muted flex items-center gap-0.5 text-xs font-semibold"
        aria-expanded={expanded}
        onclick={() => (expanded = !expanded)}
      >
        <Icon icon={expanded ? mdiChevronDown : mdiChevronRight} size="1.2em" aria-hidden />
        Tags
      </button>
    {:else}
      <Icon icon={mdiTagOutline} size="1.1em" class="text-muted" aria-label="Tags" />
    {/if}
    {#each shown as tag (tag.id)}
      {@const on = active.includes(tag.id)}
      <button
        type="button"
        aria-pressed={on}
        title="{tag.count} session{tag.count === 1 ? '' : 's'}"
        class="max-w-48 truncate rounded-full border px-2 py-0.5 text-xs transition-colors {on
          ? 'border-primary bg-primary/10 text-primary'
          : 'border-light-300 hover:bg-light-100'} {tag.id === UNTAGGED ? 'italic' : ''}"
        data-testid="tag-filter-option"
        onclick={() => tagFilter.toggle(tag.id)}
      >
        {tag.name}
      </button>
    {/each}
    {#if hidden > 0 && !compact}
      <button type="button" class="text-muted text-xs underline" onclick={() => (expanded = true)}>{hidden} more</button>
    {:else if expanded && !compact && tags.length > SHOWN}
      <button type="button" class="text-muted text-xs underline" onclick={() => (expanded = false)}>fewer</button>
    {/if}
    {#if active.length > 0}
      <button type="button" class="text-muted text-xs underline" onclick={() => tagFilter.clear()}>Show all</button>
    {/if}
  </div>
{/if}
