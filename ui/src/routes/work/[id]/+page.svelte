<script lang="ts">
  import { Alert, Button, Checkbox, Field, Heading, IconButton, Input, LoadingSpinner, modalManager, Select, Text } from '@immich/ui';
  import { mdiDeleteOutline, mdiPencilOutline } from '@mdi/js';
  import { goto } from '$app/navigation';
  import { page } from '$app/state';
  import { api, type AutopilotRun, type WorkCosts, type WorkGraph, type WorkItem } from '#lib/api.ts';
  import { clockTime } from '#lib/format.ts';
  import AutopilotSection from '#lib/components/AutopilotSection.svelte';
  import ChatHeader from '#lib/components/ChatHeader.svelte';
  import DeleteWorkGraphModal from '#lib/components/DeleteWorkGraphModal.svelte';
  import RenameWorkGraphModal from '#lib/components/RenameWorkGraphModal.svelte';
  import WorkItemModal from '#lib/components/WorkItemModal.svelte';
  import WorkItemRow from '#lib/components/WorkItemRow.svelte';
  import { readStored, writeStored } from '#lib/storage.ts';
  import { settled, siblings, visibleTree } from '#lib/work.ts';

  const graphId = $derived(page.params.id ?? '');
  /** The graph's items, or its autopilot (ADR 32), each a view of its own. */
  const view = $derived(page.url.searchParams.get('view') === 'autopilot' ? 'autopilot' : 'items');
  let graph = $state<(WorkGraph & { items: WorkItem[] }) | null>(null);
  let ready = $state<WorkItem[]>([]);
  /** What items cost and are likely to cost (ADR 37); none when they can't be read. */
  let costs = $state<WorkCosts | null>(null);
  let error = $state<string | null>(null);
  let opened = $state<string | null>(null);
  let title = $state('');
  let parent = $state('');
  let busy = $state(false);
  /** The item being dragged to a new rank. */
  let dragging = $state<string | null>(null);

  /** The autopilot run going, as its view last looked (it does every 15 seconds, hidden or not), said on the items view too. */
  let run = $state<AutopilotRun | null>(null);

  async function load() {
    try {
      [graph, ready] = await Promise.all([api.getWorkGraph(graphId), api.workFrontier(graphId)]);
      costs = await api.workCosts(graphId).catch(() => null);
      error = null;
    } catch (e) {
      // `/work/<item id>`, as messages link an item, opens the item in its graph.
      const item = await api.getWorkItem(graphId).catch(() => null);
      if (item) {
        await goto(`/work/${encodeURIComponent(item.graph_id)}?item=${encodeURIComponent(item.id)}`, { replaceState: true });
        return;
      }
      error = e instanceof Error ? e.message : String(e);
    }
  }

  $effect(() => {
    if (graphId) void load();
  });

  const items = $derived(graph?.items ?? []);
  // A link to one item ('?item=<id>', as the home page's ready list has) opens it.
  $effect(() => {
    const linked = page.url.searchParams.get('item');
    if (linked) opened = linked;
  });
  const open = (item: WorkItem) => (opened = item.id);

  /** How many of the ready items show before "Show all". */
  const READY_SHOWN = 8;
  let allReady = $state(false);

  /** Done and dropped items are left out of the tree unless asked for; most of a graph that's been worked on is. */
  let finished = $state(false);
  let filter = $state('');
  const finishedCount = $derived(items.filter(settled).length);

  /** The items whose parts are folded away, kept per graph in the browser. */
  let collapsed = $state(new Set<string>());
  const collapsedKey = $derived(`sloppod.work.collapsed.${graphId}`);
  $effect(() => {
    try {
      collapsed = new Set(JSON.parse(readStored(collapsedKey) ?? '[]') as string[]);
    } catch {
      collapsed = new Set();
    }
  });
  function toggle(item: WorkItem) {
    const next = new Set(collapsed);
    if (!next.delete(item.id)) next.add(item.id);
    collapsed = next;
    writeStored(collapsedKey, next.size > 0 ? JSON.stringify([...next]) : null);
  }

  const rows = $derived(visibleTree(items, { finished, collapsed, filter }));
  const parentOptions = $derived([
    { value: '', label: 'Top level' },
    ...items.filter((i) => !settled(i)).map((i) => ({ value: i.id, label: i.title })),
  ]);

  function addPart(item: WorkItem) {
    parent = item.id;
    document.querySelector<HTMLInputElement>('[data-testid="work-new-title"] input')?.focus();
  }

  async function act(change: () => Promise<unknown>) {
    busy = true;
    error = null;
    try {
      await change();
      await load();
    } catch (e) {
      error = e instanceof Error ? e.message : String(e);
    } finally {
      busy = false;
    }
  }

  async function add() {
    const asked = title.trim();
    await act(() => api.addWorkItem(graphId, { title: asked, parent_id: parent || null }));
    if (!error) title = '';
  }

  /** Dropping one item on a sibling takes that sibling's place: after it when coming from above, before it otherwise. */
  function drop(target: WorkItem) {
    const moving = items.find((i) => i.id === dragging);
    dragging = null;
    if (!moving || moving.id === target.id || moving.parent_id !== target.parent_id) return;
    const row = siblings(items, moving);
    const from = row.findIndex((i) => i.id === moving.id);
    const to = row.findIndex((i) => i.id === target.id);
    const without = row.filter((i) => i.id !== moving.id);
    const at = without.findIndex((i) => i.id === target.id) + (from < to ? 1 : 0);
    void act(() => api.moveWorkItem(moving.id, { after: at === 0 ? null : without[at - 1].id }));
  }

  /** The graph loaded, if it is the one the address names: moving to another graph keeps the last one until the next loads. */
  const current = $derived(graph?.id === graphId ? graph : null);

  async function rename() {
    if (!current) return;
    const renamed = await modalManager.show(RenameWorkGraphModal, { graph: current });
    if (renamed && graph?.id === renamed.id) graph = { ...graph, name: renamed.name };
  }

  async function remove() {
    if (!current) return;
    if (await modalManager.show(DeleteWorkGraphModal, { graph: current, items: current.items.length })) await goto('/work');
  }

  const views = [
    { id: 'items', label: 'Items', href: '?' },
    { id: 'autopilot', label: 'Autopilot', href: '?view=autopilot' },
  ];
</script>

<svelte:head>
  <title>{graph?.name ?? 'Work'} · sloppod</title>
</svelte:head>

<div class="flex h-full min-h-0 flex-col">
  <ChatHeader title={graph?.name ?? 'Work graph'} subtitle="Work graph" mono={false}>
    {#snippet actions()}
      {#if current}
        <IconButton icon={mdiPencilOutline} aria-label="Rename graph" variant="ghost" shape="round" color="secondary" onclick={() => void rename()} />
        <IconButton icon={mdiDeleteOutline} aria-label="Delete graph" variant="ghost" shape="round" color="danger" onclick={() => void remove()} />
      {/if}
    {/snippet}
  </ChatHeader>
  <div class="min-h-0 grow overflow-y-auto">
    <div class="mx-auto flex w-full max-w-3xl flex-col gap-6 px-4 py-4">
      <div class="flex gap-1 border-b border-light-200" role="tablist" aria-label="Graph views">
        {#each views as tab (tab.id)}
          <a
            href={tab.href}
            role="tab"
            aria-selected={view === tab.id}
            class="-mb-px border-b-2 px-3 py-2 text-sm font-medium {view === tab.id
              ? 'border-primary text-primary'
              : 'text-muted border-transparent hover:text-current'}"
            data-sveltekit-replacestate
            data-sveltekit-noscroll>{tab.label}</a
          >
        {/each}
      </div>

      {#if error}
        <Alert color="danger" size="small">{error}</Alert>
      {/if}
      <!-- Kept while the items show, so a run being set up there keeps its choices. -->
      <div class={view === 'autopilot' ? '' : 'hidden'}>
        <AutopilotSection {graphId} {items} shown={view === 'autopilot'} onRun={(now) => (run = now)} />
      </div>
      {#if view === 'items' && !graph}
        {#if !error}<div class="flex justify-center py-12"><LoadingSpinner size="large" /></div>{/if}
      {:else if view === 'items'}
        {#if run}
          <a href="?view=autopilot" class="rounded-lg border border-primary/40 bg-primary/5 px-3 py-2 text-sm hover:underline" data-testid="work-autopilot-running">
            Autopilot is running{run.target ? `, aimed at ${items.find((i) => i.id === run!.target)?.title ?? 'an item'}` : ` until ${clockTime(run.ends_at)}`}, with
            {run.sessions.filter((s) => s.current).length} sessions.
          </a>
        {/if}
        <section class="flex flex-col gap-1" data-testid="work-ready">
          <div class="flex items-baseline gap-2">
            <Heading tag="h2" size="tiny">Up next</Heading>
            <Text size="tiny" color="muted">{ready.length} ready, by rank</Text>
          </div>
          {#each allReady ? ready : ready.slice(0, READY_SHOWN) as item (item.id)}
            <WorkItemRow {item} {items} {costs} ready path onOpen={open} />
          {:else}
            <Text size="small" color="muted">Nothing is ready to start.</Text>
          {/each}
          {#if ready.length > READY_SHOWN}
            <div>
              <Button size="tiny" shape="round" variant="ghost" onclick={() => (allReady = !allReady)}>
                {allReady ? 'Show fewer' : `Show all ${ready.length}`}
              </Button>
            </div>
          {/if}
        </section>

        <section class="flex flex-col gap-2" data-testid="work-tree">
          <div class="flex flex-wrap items-center gap-x-4 gap-y-2">
            <Heading tag="h2" size="tiny" class="grow">All items</Heading>
            <div class="w-56"><Input bind:value={filter} size="small" placeholder="Filter by title" aria-label="Filter items" /></div>
            <label class="flex items-center gap-2 text-sm">
              <Checkbox bind:checked={finished} size="tiny" aria-label="Show done and dropped items" />
              Done and dropped ({finishedCount})
            </label>
          </div>
          <ol class="flex flex-col">
            {#each rows as { item, depth, parts } (item.id)}
              <li
                draggable="true"
                class="rounded {dragging === item.id ? 'opacity-50' : ''}"
                data-testid="work-tree-item"
                ondragstart={(event) => {
                  dragging = item.id;
                  event.dataTransfer?.setData('text/plain', item.id);
                }}
                ondragend={() => (dragging = null)}
                ondragover={(event) => event.preventDefault()}
                ondrop={(event) => {
                  event.preventDefault();
                  drop(item);
                }}
              >
                <WorkItemRow
                  {item}
                  {items}
                  {depth}
                  {costs}
                  {parts}
                  collapsed={collapsed.has(item.id) && !filter.trim()}
                  onToggle={toggle}
                  onAddPart={addPart}
                  onOpen={open}
                />
              </li>
            {:else}
              <Text size="small" color="muted">{filter.trim() ? 'Nothing matches.' : 'No items yet.'}</Text>
            {/each}
          </ol>
          <Text size="tiny" color="muted">Drag an item onto a sibling to rerank it, or open it to move it.</Text>
          {#if costs?.available && !costs.enough}
            <Text size="tiny" color="muted" data-testid="work-no-estimates">
              No cost estimates yet: {costs.costed} of the {costs.least} finished items they need are costed.
            </Text>
          {/if}
          <form
            class="flex flex-wrap items-end gap-2 border-t border-light-200 pt-3"
            onsubmit={(event) => {
              event.preventDefault();
              void add();
            }}
          >
            <div class="min-w-56 grow" data-testid="work-new-title">
              <Field label="New item"><Input bind:value={title} size="small" placeholder="What to get done" /></Field>
            </div>
            <div class="w-56">
              <Field label="Part of">
                <Select size="small" options={parentOptions} bind:value={parent} />
              </Field>
            </div>
            <Button type="submit" size="small" shape="round" disabled={busy || !title.trim()}>Add</Button>
          </form>
        </section>
      {/if}
    </div>
  </div>
</div>

{#if opened && graph}
  <WorkItemModal itemId={opened} {items} {costs} onChanged={load} onOpen={(id) => (opened = id)} onClose={() => (opened = null)} />
{/if}
