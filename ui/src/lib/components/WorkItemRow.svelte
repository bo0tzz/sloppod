<script lang="ts">
  import { Badge, Icon, IconButton } from '@immich/ui';
  import { mdiChevronDown, mdiChevronRight, mdiPlayCircleOutline, mdiPlus } from '@mdi/js';
  import type { WorkCosts, WorkItem } from '#lib/api.ts';
  import { absoluteTime, clockTime } from '#lib/format.ts';
  import { ancestors, costSentence, costShort, linkHref, linkLabel, linkShort, progress, settled, stateColor, waitingOn } from '#lib/work.ts';

  /**
   * One item in a list, on a line: its state, its title (which opens it), what it's part of when it's listed out of its
   * tree (`path`), how far along its parts are, what it links to and waits on, whether it may run unattended or was
   * wrapped up, what it cost or is likely to cost (`costs`, ADR 37), and while it's open, a way to start a session for it. In the ready list (`ready`), an item not marked to
   * run unattended is one to look at first. In the tree, an item with parts folds them away (`onToggle`) and takes a
   * new one (`onAddPart`).
   */
  let {
    item,
    items,
    depth = 0,
    ready = false,
    path = false,
    parts = 0,
    collapsed = false,
    costs = null,
    onToggle,
    onAddPart,
    onOpen,
  }: {
    item: WorkItem;
    items: WorkItem[];
    depth?: number;
    ready?: boolean;
    path?: boolean;
    parts?: number;
    collapsed?: boolean;
    costs?: WorkCosts | null;
    onToggle?: (item: WorkItem) => void;
    onAddPart?: (item: WorkItem) => void;
    onOpen: (item: WorkItem) => void;
  } = $props();

  const waiting = $derived(
    waitingOn(item, items).map(({ blocker, through }) => (through ? `${blocker.title} (through ${through.title})` : blocker.title)),
  );
  const above = $derived(path ? ancestors(item, items) : []);
  const done = $derived(parts > 0 ? progress(item, items) : null);
  const cost = $derived(costs?.items[item.id]);
  const costText = $derived(cost && costs ? costShort(cost, costs) : null);
  const dots: Record<WorkItem['state'], string> = {
    open: 'border-2 border-current text-primary/60',
    active: 'bg-primary',
    done: 'bg-success',
    dropped: 'bg-light-400',
  };
</script>

<div
  class="group flex min-w-0 items-center gap-2 rounded-md px-1 py-1 hover:bg-light-100"
  style:padding-inline-start={depth > 0 ? `${depth * 1.25}rem` : undefined}
  data-testid="work-item"
  data-title={item.title}
>
  {#if onToggle && parts > 0}
    <button
      type="button"
      class="text-muted -ms-1 flex size-5 shrink-0 items-center justify-center rounded hover:text-current"
      aria-label="{collapsed ? 'Show' : 'Hide'} the parts of {item.title}"
      aria-expanded={!collapsed}
      onclick={() => onToggle(item)}
    >
      <Icon icon={collapsed ? mdiChevronRight : mdiChevronDown} size="1.1em" aria-hidden />
    </button>
  {:else if onToggle}
    <span class="-ms-1 size-5 shrink-0"></span>
  {/if}
  <span class="size-2.5 shrink-0 rounded-full {dots[item.state]}" title={item.state} data-testid="work-state" data-state={item.state}></span>
  <div class="flex min-w-0 grow flex-wrap items-center gap-x-2 gap-y-0.5">
    <button
      type="button"
      class="min-w-0 max-w-full truncate text-start text-sm hover:underline {parts > 0 && depth === 0 && !path ? 'font-semibold' : ''} {settled(item)
        ? 'text-muted'
        : ''} {item.state === 'dropped' ? 'line-through' : ''}"
      title={above.length > 0 ? `${above.map((a) => a.title).join(' › ')} › ${item.title}` : item.title}
      onclick={() => onOpen(item)}
    >
      {#if above.length > 0}<span class="text-muted hidden font-normal sm:inline">{above.at(-1)!.title}&nbsp;›&nbsp;</span>{/if}{item.title}
    </button>
    {#if done && done.total > 0}
      <span class="text-muted shrink-0 text-xs tabular-nums" title="{done.settled} of its {done.total} parts are done or dropped" data-testid="work-progress">
        {done.settled}/{done.total}
      </span>
    {/if}
    {#if item.state === 'active'}
      <Badge color={stateColor.active} size="tiny" shape="round" class="shrink-0">active</Badge>
    {/if}
    {#if item.unattended && !settled(item)}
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
      {#if item.wrapped_up.branch}
        <span class="text-muted max-w-full truncate text-xs">on <code>{item.wrapped_up.branch}</code></span>
      {/if}
    {/if}
    {#if costText && cost && costs}
      <span class="text-muted shrink-0 text-xs tabular-nums" title={costSentence(cost, costs, items)} data-testid="work-cost">{costText}</span>
    {/if}
    {#if waiting.length > 0}
      <span class="text-muted max-w-full truncate text-xs" title="Blocked by {waiting.join(', ')}" data-testid="blocked-by">
        Blocked by {waiting.join(', ')}
      </span>
    {/if}
    {#if item.waits_until && !settled(item)}
      <span class="text-muted shrink-0 text-xs" title="A time blocker holds it until {absoluteTime(item.waits_until)}" data-testid="work-waits-until">
        Waits until {clockTime(item.waits_until)}
      </span>
    {/if}
    {#each item.links as link (link.id)}
      {@const href = linkHref(link)}
      {#if href}
        <a
          class="text-muted shrink-0 text-xs hover:underline"
          {href}
          title={linkLabel(link)}
          target={href.startsWith('http') ? '_blank' : undefined}
          rel="noreferrer">{linkShort(link)}</a
        >
      {:else}
        <span class="text-muted shrink-0 text-xs" title={linkLabel(link)}>{linkShort(link)}</span>
      {/if}
    {/each}
  </div>
  <div class="flex shrink-0 items-center opacity-100 group-hover:opacity-100 focus-within:opacity-100 md:opacity-0">
    {#if onAddPart && !settled(item)}
      <IconButton
        icon={mdiPlus}
        aria-label="Add a part to {item.title}"
        title="Add a part"
        size="tiny"
        shape="round"
        variant="ghost"
        color="secondary"
        onclick={() => onAddPart(item)}
      />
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
        data-testid="work-start"
      />
    {/if}
  </div>
</div>
