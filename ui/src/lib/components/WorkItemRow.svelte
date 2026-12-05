<script lang="ts">
  import { Badge, IconButton } from '@immich/ui';
  import { mdiPlayCircleOutline } from '@mdi/js';
  import type { WorkItem } from '#lib/api.ts';
  import { linkHref, linkLabel, stateColor, waitingOn } from '#lib/work.ts';

  /**
   * One item in a list: its title (which opens it), its state, whether it may run unattended or was wrapped up (with the
   * branch its work is on), what it waits on now and what
   * it links to, and while it's open, a way to start a session for it. In the ready list (`ready`), an item not marked to
   * run unattended is one to look at first.
   */
  let {
    item,
    items,
    depth = 0,
    ready = false,
    onOpen,
  }: { item: WorkItem; items: WorkItem[]; depth?: number; ready?: boolean; onOpen: (item: WorkItem) => void } = $props();

  const waiting = $derived(
    waitingOn(item, items).map(({ blocker, through }) => (through ? `${blocker.title} (through ${through.title})` : blocker.title)),
  );
</script>

<div class="flex min-w-0 flex-col gap-1 py-1" style:padding-inline-start="{depth * 1.25}rem" data-testid="work-item" data-title={item.title}>
  <div class="flex min-w-0 items-center gap-2">
    <button type="button" class="min-w-0 truncate text-start font-medium hover:underline" onclick={() => onOpen(item)}>
      {item.title}
    </button>
    <Badge color={stateColor[item.state]} size="tiny" shape="round" class="shrink-0" data-testid="work-state">{item.state}</Badge>
    {#if item.unattended}
      <Badge color="success" size="tiny" shape="round" class="shrink-0" data-testid="work-unattended">unattended</Badge>
    {:else if ready}
      <Badge color="warning" size="tiny" shape="round" class="shrink-0" data-testid="work-to-look-at">to look at</Badge>
    {/if}
    {#if item.wrapped_up}
      <Badge
        color="info"
        size="tiny"
        shape="round"
        class="shrink-0"
        title={item.wrapped_up.branch ? `Its work so far is on ${item.wrapped_up.branch}` : undefined}
        data-testid="work-wrapped-up">wrapped up</Badge
      >
    {/if}
    {#if item.state === 'open'}
      <IconButton
        href="/new?item={encodeURIComponent(item.id)}"
        icon={mdiPlayCircleOutline}
        aria-label="Start a session for {item.title}"
        title="Start a session for it"
        size="tiny"
        shape="round"
        variant="ghost"
        color="secondary"
        class="shrink-0"
        data-testid="work-start"
      />
    {/if}
  </div>
  {#if waiting.length > 0 || item.links.length > 0 || item.wrapped_up?.branch}
    <div class="text-muted flex flex-wrap gap-x-3 gap-y-1 text-xs">
      {#if waiting.length > 0}
        <span data-testid="blocked-by">Blocked by {waiting.join(', ')}</span>
      {/if}
      {#if item.wrapped_up?.branch}
        <span>on <code>{item.wrapped_up.branch}</code></span>
      {/if}
      {#each item.links as link (link.id)}
        {@const href = linkHref(link)}
        {#if href}
          <a class="underline" {href} target={href.startsWith('http') ? '_blank' : undefined} rel="noreferrer">{linkLabel(link)}</a>
        {:else}
          <span>{linkLabel(link)}</span>
        {/if}
      {/each}
    </div>
  {/if}
</div>
