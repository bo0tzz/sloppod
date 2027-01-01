<script lang="ts">
  import { Alert, Badge, Button, Checkbox, Field, IconButton, Input, ModalBody, Select, Text, Textarea } from '@immich/ui';
  import { mdiArrowDown, mdiArrowUp, mdiCalendarClock, mdiClose, mdiFileTreeOutline, mdiPencilOutline, mdiPlayCircleOutline, mdiPlus } from '@mdi/js';
  import { untrack } from 'svelte';
  import { api, type WorkCosts, type WorkEvent, type WorkItem, type WorkLink, type WorkLinkKind, type WorkState } from '#lib/api.ts';
  import { clockTime } from '#lib/format.ts';
  import { boardHref } from '#lib/repos.ts';
  import { ancestors, costSentence, delayLabel, describeEvent, itemRepositories, linkHref, linkKinds, linkLabel, settled, siblings, stateColor } from '#lib/work.ts';
  import AimedRunOffer from './AimedRunOffer.svelte';
  import Dialog from './Dialog.svelte';
  import Markdown from './Markdown.svelte';

  /**
   * An item of a work graph (ADR 30): what it is, what it links to and waits on, and its history, all changeable. The
   * items it names (what it's part of, its parts, blockers and what it blocks) open in its place (`onOpen`).
   */
  let {
    itemId,
    items,
    costs = null,
    onChanged,
    onOpen,
    onClose,
  }: {
    itemId: string;
    items: WorkItem[];
    /** What the graph's items cost and are likely to cost (ADR 37). */
    costs?: WorkCosts | null;
    onChanged: () => Promise<void>;
    onOpen: (id: string) => void;
    onClose: () => void;
  } = $props();

  const item = $derived(items.find((i) => i.id === itemId));
  const byId = $derived(new Map(items.map((i) => [i.id, i])));
  const titleOf = (id: unknown) => byId.get(id as string)?.title ?? String(id).slice(0, 8);
  const others = $derived(items.filter((i) => i.id !== itemId));
  const parts = $derived(items.filter((i) => i.parent_id === itemId).sort((a, b) => a.rank - b.rank));
  const path = $derived(item ? ancestors(item, items) : []);
  /** The repositories it names, each with a board (ADR 33). */
  const repos = $derived(item ? itemRepositories(item, items) : []);

  let history = $state<WorkEvent[]>([]);
  let busy = $state(false);
  let error = $state<string | null>(null);
  let editing = $state(false);
  let title = $state('');
  let description = $state('');
  let unattended = $state(false);
  let addingLink = $state(false);
  let addingBlocker = $state(false);
  let blocker = $state<string>();
  /** Days the item waits after the blocker being added is done; empty for none. */
  let blockerDays = $state('');
  let addingDate = $state(false);
  let until = $state('');
  let linkKind = $state<WorkLinkKind>('issue');
  let linkTarget = $state('');
  let linkRole = $state<'completes' | 'related'>('completes');

  /** Loads the history of the item shown; an answer for an item no longer shown is dropped. */
  async function loadHistory() {
    const asked = itemId;
    let loaded: WorkEvent[] = [];
    try {
      loaded = await api.workItemHistory(asked);
    } catch {
      // Shown as empty.
    }
    if (asked === itemId) history = loaded;
  }
  // Again for another item opened in this one's place, which starts afresh.
  $effect(() => {
    void itemId;
    untrack(() => {
      editing = addingLink = addingBlocker = addingDate = false;
      error = null;
      history = [];
      void loadHistory();
    });
  });

  /** Runs a change, then reloads the graph and the history; a refusal is shown, not thrown. */
  async function act(change: () => Promise<unknown>): Promise<boolean> {
    if (busy) return false;
    busy = true;
    error = null;
    try {
      await change();
      await onChanged();
      await loadHistory();
      return true;
    } catch (e) {
      error = e instanceof Error ? e.message : String(e);
      return false;
    } finally {
      busy = false;
    }
  }

  function startEditing() {
    if (!item) return;
    title = item.title;
    description = item.description;
    unattended = item.unattended;
    editing = true;
  }

  async function save() {
    if (await act(() => api.editWorkItem(itemId, { title, description, unattended }))) editing = false;
  }

  // Where what a link points at stands; set here until the runtime follows it (ADR 30, stage 3).
  const linkStatuses = ['open', 'finished', 'abandoned'].map((s) => ({ value: s, label: s }));
  const stateOptions = ['open', 'active', 'done', 'dropped'].map((s) => ({ value: s, label: s }));
  const parentOptions = $derived([
    { value: '', label: 'Top level' },
    ...others.map((i) => ({ value: i.id, label: i.title })),
  ]);

  /** Moves it one place among its siblings. */
  function shift(by: -1 | 1) {
    if (!item) return;
    const row = siblings(items, item);
    const at = row.findIndex((i) => i.id === itemId);
    const without = row.filter((i) => i.id !== itemId);
    const index = Math.max(0, Math.min(without.length, at + by));
    const after = index === 0 ? null : without[index - 1].id;
    void act(() => api.moveWorkItem(itemId, { after }));
  }

  async function addLink() {
    if (await act(() => api.addWorkLink(itemId, { kind: linkKind, target: linkTarget.trim(), role: linkRole }))) {
      linkTarget = '';
      addingLink = false;
    }
  }

  async function addBlocker() {
    const chosen = blocker;
    const days = Number(blockerDays);
    const delay = days > 0 ? Math.round(days * 86_400) : null;
    if (chosen && (await act(() => api.addWorkBlock(chosen, itemId, delay)))) {
      blocker = undefined;
      blockerDays = '';
      addingBlocker = false;
    }
  }

  async function waitUntil() {
    if (until && (await act(() => api.blockWorkItemUntil(itemId, new Date(until).toISOString())))) {
      until = '';
      addingDate = false;
    }
  }

  /** When a delayed blocker that's done lets the item go, if it's done. */
  function heldUntil(id: string, delay: number): string | null {
    const settledAt = byId.get(id)?.state === 'done' ? byId.get(id)?.settled_at : null;
    return settledAt ? new Date(Date.parse(settledAt) + delay * 1000).toISOString() : null;
  }

  const undone = $derived(new Set(history.map((e) => e.undoes).filter(Boolean)));
</script>

{#snippet itemButton(id: string)}
  {@const other = byId.get(id)}
  <button type="button" class="hover:underline text-start" onclick={() => onOpen(id)}>{other?.title ?? id.slice(0, 8)}</button>
  {#if other}<Badge size="tiny" shape="round" color={stateColor[other.state]}>{other.state}</Badge>{/if}
{/snippet}

{#snippet heading(text: string, action?: { label: string; icon: string; onclick: () => void })}
  <div class="flex items-center gap-2">
    <Text size="small" class="font-semibold">{text}</Text>
    {#if action}
      <Button size="tiny" shape="round" variant="ghost" leadingIcon={action.icon} disabled={busy} onclick={action.onclick}>{action.label}</Button>
    {/if}
  </div>
{/snippet}

<Dialog title={item?.title ?? 'Item'} icon={mdiFileTreeOutline} size="medium" {onClose}>
  <ModalBody>
    {#if item}
      <div class="flex flex-col gap-5 pb-4" data-testid="work-item-detail">
        {#if path.length > 0}
          <nav class="text-muted -mt-2 flex flex-wrap items-center gap-1 text-xs" aria-label="Part of" data-testid="work-item-path">
            {#each path as above, index (above.id)}
              {#if index > 0}<span>›</span>{/if}
              <button type="button" class="hover:underline" onclick={() => onOpen(above.id)}>{above.title}</button>
            {/each}
          </nav>
        {/if}

        <section class="flex flex-wrap items-end gap-2">
          <div class="w-32">
            <Field label="State">
              <Select
                size="small"
                options={stateOptions}
                value={item.state}
                onChange={(value) => void act(() => api.setWorkState(itemId, value as WorkState))}
              />
            </Field>
          </div>
          <div class="min-w-48 grow">
            <Field label="Part of">
              <Select
                size="small"
                options={parentOptions}
                value={item.parent_id ?? ''}
                onChange={(value) => void act(() => api.moveWorkItem(itemId, { parent_id: (value as string) || null }))}
              />
            </Field>
          </div>
          <div class="flex items-center">
            <IconButton icon={mdiArrowUp} aria-label="Move up" title="Move up among its siblings" size="small" variant="ghost" shape="round" disabled={busy} onclick={() => shift(-1)} />
            <IconButton icon={mdiArrowDown} aria-label="Move down" title="Move down among its siblings" size="small" variant="ghost" shape="round" disabled={busy} onclick={() => shift(1)} />
          </div>
          {#if item.state === 'open'}
            <Button href="/new?item={encodeURIComponent(itemId)}" leadingIcon={mdiPlayCircleOutline} size="small" shape="round">
              Start a session
            </Button>
          {/if}
        </section>
        {#if item.state === 'active'}
          <AimedRunOffer {item} onStarted={onClose} />
        {/if}

        {#if error}
          <Alert color="danger" size="small">{error}</Alert>
        {/if}

        <section class="flex flex-col gap-2">
          {#if editing}
            <Field label="Title"><Input bind:value={title} /></Field>
            <Field label="Description"><Textarea bind:value={description} class="min-h-40" /></Field>
            <label class="flex items-center gap-2 text-sm">
              <Checkbox bind:checked={unattended} aria-label="Ready to run unattended" size="tiny" />
              Ready to run unattended: the description says what done looks like, and nothing in it waits on you
            </label>
            <div class="flex gap-2">
              <Button size="small" shape="round" disabled={busy || !title.trim()} onclick={save}>Save</Button>
              <Button size="small" shape="round" variant="ghost" onclick={() => (editing = false)}>Cancel</Button>
            </div>
          {:else}
            {@render heading('Description', { label: 'Edit', icon: mdiPencilOutline, onclick: startEditing })}
            {#if item.description}
              <Markdown text={item.description} class="text-sm" />
            {:else}
              <Text size="small" color="muted">No description.</Text>
            {/if}
            <label class="flex items-center gap-2 text-sm">
              <Checkbox
                checked={item.unattended}
                disabled={busy}
                aria-label="Ready to run unattended"
                size="tiny"
                onCheckedChange={(on) => void act(() => api.editWorkItem(itemId, { unattended: on }))}
              />
              Ready to run unattended
            </label>
          {/if}
        </section>

        {#if item.wrapped_up}
          {@const wrap = item.wrapped_up}
          <section class="flex flex-col gap-1 rounded-lg border border-light-200 p-3" data-testid="work-wrapped-up">
            <Text size="small" class="font-semibold">Wrapped up</Text>
            <Text size="small" color="muted">
              {clockTime(wrap.at)} by <a class="underline" href="/sessions/{wrap.session_id}">a session</a>{#if wrap.branch}, its work on
                <code>{wrap.branch}</code>{#if wrap.repo}&nbsp;in {wrap.repo}{/if}{/if}. The next session for it carries on from there.
            </Text>
            <Text size="small" class="whitespace-pre-wrap">{wrap.note}</Text>
          </section>
        {/if}

        {#if costs?.available}
          {@const cost = costs.items[item.id]}
          {@const said = cost ? costSentence(cost, costs, items) : null}
          {#if said}
            <Text size="small" data-testid="work-item-cost">{said}.</Text>
          {:else if !costs.enough && (item.state === 'open' || item.state === 'active')}
            <Text size="small" color="muted" data-testid="work-item-cost">No estimate yet.</Text>
          {/if}
        {/if}

        {#if repos.length > 0}
          <Text size="small" data-testid="work-item-boards">
            <span class="text-muted">{repos.length === 1 ? 'Repository' : 'Repositories'}:</span>
            {#each repos as repo, index (repo)}{#if index > 0},
              {/if}<a class="underline" href={boardHref(repo)} title="What your sessions are doing on {repo}">{repo}</a>{/each}
          </Text>
        {/if}

        {#if parts.length > 0}
          <section class="flex flex-col gap-1" data-testid="work-parts">
            {@render heading('Parts')}
            {#each parts as part (part.id)}
              <div class="flex items-center gap-2 text-sm">{@render itemButton(part.id)}</div>
            {/each}
          </section>
        {/if}

        <section class="flex flex-col gap-2" data-testid="work-links">
          {@render heading('Links', addingLink ? undefined : { label: 'Add a link', icon: mdiPlus, onclick: () => (addingLink = true) })}
          {#each item.links as link (link.id)}
            {@const href = linkHref(link)}
            <div class="flex flex-wrap items-center gap-2 text-sm">
              {#if href}
                <a class="underline" {href} target={href.startsWith('http') ? '_blank' : undefined} rel="noreferrer">{linkLabel(link)}</a>
              {:else}
                <span>{linkLabel(link)}</span>
              {/if}
              <Badge size="tiny" shape="round" color="secondary">{link.role}</Badge>
              <div class="w-32">
                <Select
                  size="tiny"
                  title="Status of {linkLabel(link)}"
                  options={linkStatuses}
                  value={link.status}
                  onChange={(value) => void act(() => api.setWorkLinkStatus(link.id, value as WorkLink['status']))}
                />
              </div>
              <IconButton
                icon={mdiClose}
                aria-label="Remove link {linkLabel(link)}"
                size="tiny"
                variant="ghost"
                shape="round"
                color="danger"
                disabled={busy}
                onclick={() => void act(() => api.removeWorkLink(link.id))}
              />
              {#if link.unfollowed}
                <Text size="small" color="warning" class="w-full" data-testid="link-unfollowed">{link.unfollowed}</Text>
              {/if}
            </div>
          {:else}
            {#if !addingLink}<Text size="small" color="muted">None yet.</Text>{/if}
          {/each}
          {#if addingLink}
            <form
              class="flex flex-wrap items-end gap-2 rounded-lg bg-light-50 p-2"
              onsubmit={(event) => {
                event.preventDefault();
                void addLink();
              }}
            >
              <div class="w-36"><Field label="Link"><Select size="small" options={[...linkKinds]} bind:value={linkKind} /></Field></div>
              <div class="min-w-40 grow"><Field label="Target"><Input size="small" bind:value={linkTarget} placeholder="owner/repo#12 or an id" /></Field></div>
              <div class="w-32">
                <Field label="Role">
                  <Select size="small" options={[{ value: 'completes', label: 'completes' }, { value: 'related', label: 'related' }]} bind:value={linkRole} />
                </Field>
              </div>
              <Button type="submit" size="small" shape="round" disabled={busy || !linkTarget.trim()}>Add link</Button>
              <Button size="small" shape="round" variant="ghost" onclick={() => (addingLink = false)}>Cancel</Button>
            </form>
          {/if}
        </section>

        <section class="flex flex-col gap-2" data-testid="work-blockers">
          {@render heading('Blocked by', addingBlocker ? undefined : { label: 'Add a blocker', icon: mdiPlus, onclick: () => (addingBlocker = true) })}
          {#each item.blocked_by as id (id)}
            {@const delay = item.delays[id]}
            {@const releases = delay ? heldUntil(id, delay) : null}
            <div class="flex flex-wrap items-center gap-2 text-sm">
              {@render itemButton(id)}
              {#if delay}
                <span class="text-muted text-xs" data-testid="work-blocker-delay">
                  and {delayLabel(delay)} after it's done{#if releases}, until {clockTime(releases)}{/if}
                </span>
              {/if}
              <IconButton
                icon={mdiClose}
                aria-label="Unblock from {titleOf(id)}"
                size="tiny"
                variant="ghost"
                shape="round"
                color="danger"
                disabled={busy}
                onclick={() => void act(() => api.removeWorkBlock(id, itemId))}
              />
            </div>
          {:else}
            {#if !addingBlocker && !item.blocked_until}<Text size="small" color="muted">Nothing.</Text>{/if}
          {/each}
          {#if item.blocked_until}
            <div class="flex items-center gap-2 text-sm" data-testid="work-blocked-until">
              <span>The date: {clockTime(item.blocked_until)}</span>
              <IconButton
                icon={mdiClose}
                aria-label="Stop waiting for the date"
                size="tiny"
                variant="ghost"
                shape="round"
                color="danger"
                disabled={busy}
                onclick={() => void act(() => api.blockWorkItemUntil(itemId, null))}
              />
            </div>
          {/if}
          {#if item.waits_until && item.state === 'open'}
            <Text size="small" color="muted" data-testid="work-item-waits-until">
              Time blockers keep it off the ready list until {clockTime(item.waits_until)}.
            </Text>
          {/if}
          {#if addingBlocker}
            <div class="flex flex-wrap items-end gap-2 rounded-lg bg-light-50 p-2">
              <div class="min-w-56 grow">
                <Field label="Blocker">
                  <Select
                    size="small"
                    options={others.filter((i) => !item.blocked_by.includes(i.id)).map((i) => ({ value: i.id, label: i.title }))}
                    bind:value={blocker}
                  />
                </Field>
              </div>
              <div class="w-36">
                <Field label="Then wait (days)">
                  <Input size="small" type="number" min="0" step="any" bind:value={blockerDays} placeholder="0" data-testid="work-blocker-days" />
                </Field>
              </div>
              <Button size="small" shape="round" disabled={busy || !blocker} onclick={addBlocker}>Block</Button>
              <Button size="small" shape="round" variant="ghost" onclick={() => (addingBlocker = false)}>Cancel</Button>
            </div>
          {/if}
          {#if addingDate}
            <form
              class="flex flex-wrap items-end gap-2 rounded-lg bg-light-50 p-2"
              onsubmit={(event) => {
                event.preventDefault();
                void waitUntil();
              }}
            >
              <div class="min-w-56 grow">
                <Field label="Wait until">
                  <Input size="small" type="datetime-local" bind:value={until} data-testid="work-until" />
                </Field>
              </div>
              <Button type="submit" size="small" shape="round" disabled={busy || !until}>Wait</Button>
              <Button size="small" shape="round" variant="ghost" onclick={() => (addingDate = false)}>Cancel</Button>
            </form>
          {:else if !item.blocked_until && !settled(item)}
            <div>
              <Button size="tiny" shape="round" variant="ghost" leadingIcon={mdiCalendarClock} disabled={busy} onclick={() => (addingDate = true)}>
                Wait until a date
              </Button>
            </div>
          {/if}
          {#if item.blocks.length > 0}
            <Text size="small" class="font-semibold">Blocks</Text>
            {#each item.blocks as id (id)}
              <div class="flex items-center gap-2 text-sm">{@render itemButton(id)}</div>
            {/each}
          {/if}
        </section>

        {#key itemId}
          <details class="group" data-testid="work-history">
            <summary class="cursor-pointer text-sm font-semibold">History ({history.length})</summary>
            <div class="mt-2 flex flex-col gap-1">
              {#each [...history].reverse() as event (event.id)}
                <div class="flex flex-wrap items-center gap-x-2 text-sm" data-testid="work-event">
                  <span class="text-muted text-xs">{clockTime(event.at)}</span>
                  <span>{event.actor}{event.automatic ? ' (by the rules)' : ''}: {describeEvent(event, titleOf)}</span>
                  {#if !event.automatic && !undone.has(event.id)}
                    <Button size="tiny" shape="round" variant="ghost" disabled={busy} onclick={() => void act(() => api.undoWorkEvent(event.id))}>
                      Undo
                    </Button>
                  {/if}
                </div>
              {/each}
            </div>
          </details>
        {/key}
      </div>
    {:else}
      <Text color="muted">This item is gone.</Text>
    {/if}
  </ModalBody>
</Dialog>
