<script lang="ts">
  import { goto } from '$app/navigation';
  import { page } from '$app/state';
  import { Button, IconButton, Text } from '@immich/ui';
  import MenuButton from '#lib/components/MenuButton.svelte';
  import { mdiClose, mdiCogOutline, mdiSend } from '@mdi/js';
  import { onMount, tick } from 'svelte';
  import { api, ApiError, type Preset, type PresetChange, type StartingGrant, type StartingSet, type WorkCosts, type WorkGraph, type WorkItem } from '#lib/api.ts';
  import PresetModal from '#lib/components/PresetModal.svelte';
  import { firstMessage, pageGrants, parseTags, type GraphLevel } from '#lib/presets.ts';
  import { capabilityDescriptions } from '#lib/presentation.ts';
  import AimedRunOffer from '#lib/components/AimedRunOffer.svelte';
  import ChatHeader from '#lib/components/ChatHeader.svelte';
  import AttachmentList from '#lib/components/AttachmentList.svelte';
  import Composer from '#lib/components/Composer.svelte';
  import FilePicker from '#lib/components/FilePicker.svelte';
  import { app } from '#lib/app-connection.svelte.ts';
  import { Attachments } from '#lib/attachments.svelte.ts';
  import StartingCard, { type OwnCapability, type RepoRow, type TokenChoice } from '#lib/components/StartingCard.svelte';
  import { loadDraft, saveDraft } from '#lib/drafts.ts';
  import { grantableOffers } from '#lib/offered.ts';
  import { reachedAs, refreshedToken, tokenChoice, withToken } from '#lib/repos.ts';
  import { sessions } from '#lib/sessions.svelte.ts';
  import { costSentence, costShort, linkedRepositories } from '#lib/work.ts';

  /** The message being written is kept while the user is elsewhere in the UI, as a session's is. */
  const DRAFT = 'new';
  let text = $state(loadDraft(DRAFT));
  /** The line picking an item wrote: it isn't the user's draft, so it isn't kept, or it would stay behind for the next
   * item opened here. Once they edit it, it is theirs. */
  let filled = $state('');
  $effect(() => saveDraft(DRAFT, text === filled ? '' : text));
  let sending = $state(false);
  // Not kept as part of the draft: they're only in the box until sent.
  const attachments = new Attachments(
    (file, onProgress, signal) => api.uploadFile(null, file, onProgress, signal),
    () => app.imagesSupported,
  );
  const canSend = $derived(
    !sending && attachments.ready && (text.trim().length > 0 || !attachments.empty),
  );
  let error = $state<{ message: string; noAccount: boolean } | null>(null);
  /** The item and message sending stopped once for want of the App's repositories: sent again, it starts without a repository. */
  let warnedFor: string | null = null;
  /** The GitHub App's repositories couldn't be listed: said, so the card offering none isn't taken for an App that reaches none. */
  let listFailed = $state(false);
  /** Why the suggestion for the draft as it is now has no repository: the App's repositories couldn't be listed. */
  let reposError = $state<string | null>(null);
  let repos = $state<string[]>([]);
  let textarea = $state<HTMLTextAreaElement | null>(null);

  // The starting set (#232): suggested while the message is written, shown as a card the user edits. A suggestion
  // is the defaults plus a repository the message or the item names; it never takes anything away. A field the user
  // changed keeps their value when a later suggestion arrives; the others follow it.
  const SUGGEST_AFTER = 300;
  /** What can be chosen at all, from whichever answer came last. */
  let offered = $state<string[]>([]);
  let suggested = $state(false);
  /** The suggestion shown was made for the draft as it is now. */
  let fresh = $state(false);
  let pending = $state(false);
  /** Why the card's repository is there, while it's the suggestion's. */
  let added = $state<string | null>(null);
  let title = $state('');
  // The starting set is a list of grants: repositories, each with who it acts as, and the capabilities chosen. A
  // suggestion fills in the repository and the built-ins; the user's own capabilities and the identity a repository
  // acts as are only ever theirs to choose.
  let rows = $state<RepoRow[]>([]);
  let capabilities = $state<string[]>([]);
  let own = $state<OwnCapability[]>([]);
  let ownChosen = $state<string[]>([]);
  let tokens = $state<TokenChoice[]>([]);
  /** The user's work graphs, and those the session starts with a grant of. With only one, a session plans in it unless
   * the user leaves it out, so a fresh session can pick up from the work graph (#510). */
  let graphs = $state<WorkGraph[]>([]);
  let graphsChosen = $state<string[]>([]);
  /** The level a chosen graph is granted at, where a preset said; `plan` otherwise. */
  let graphLevels = $state<Record<string, GraphLevel>>({});
  let models = $state<{ value: string; name: string }[] | undefined>(undefined);
  let model = $state('');
  let tagsText = $state('');
  let presets = $state<Preset[]>([]);
  /** The preset the page was filled from, which saving it again updates. */
  let preset = $state<Preset | null>(null);
  let saving = $state(false);
  let ownLoaded = $state(false);
  let graphsLoaded = $state(false);
  // What's chosen but no longer listed (a preset's capability or graph since deleted, a built-in no longer offered)
  // still shows, checked, so the user sees it and can uncheck it rather than have the start refused for it.
  const gone = 'Not available any more: uncheck it to start without it';
  const shownOffered = $derived([...offered, ...capabilities.filter((capability) => !offered.includes(capability))]);
  const shownOwn = $derived([
    ...own,
    ...ownChosen.filter((name) => !own.some((o) => o.name === name)).map((name) => ({ name, description: ownLoaded ? gone : '' })),
  ]);
  const shownGraphs = $derived([
    ...graphs,
    ...graphsChosen
      .filter((id) => !graphs.some((graph) => graph.id === id))
      .map((id) => ({ id, name: graphsLoaded ? `${id} (not available any more)` : id })),
  ]);
  /** The message the preset wrote or was last saved from: while the box still says it, saving starts from the preset's template. */
  let rendered = $state('');
  /** The offered servers a preset grants, by name, so they're granted by their reference even before the offers load. */
  let presetOffers: Record<string, string> = {};
  /** The user or a preset chose the graphs: the default for a single graph doesn't overwrite them. */
  let graphsTouched = false;
  /** What's ready to start in the user's graphs, the first few of each, offered as what the session is for. */
  let ready = $state<WorkItem[]>([]);
  /** The work item the session is for, if one was picked: the session is linked to it from the start (ADR 30). */
  let item = $state<WorkItem | null>(null);
  /** The repository of the issue or pull request the item links, which the card shows until the suggestion for the
   * draft arrives. It's the item's, not the user's: another item, or none, gives it up again. */
  let itemRepo: string | null = null;
  /** Each graph's costs (ADR 37) with its items, which the sentence names an estimate's ancestor from. */
  let graphCosts = $state<Record<string, { costs: WorkCosts; items: WorkItem[] }>>({});
  const loadingCosts = new Set<string>();
  function loadCosts(graph: string) {
    if (loadingCosts.has(graph)) return;
    loadingCosts.add(graph);
    Promise.all([api.workCosts(graph), api.getWorkGraph(graph)]).then(
      ([costs, { items }]) => (graphCosts[graph] = { costs, items }),
      () => loadingCosts.delete(graph),
    );
  }
  /** An item's estimate as its graph shows it: the short figure, and the sentence saying where it comes from. */
  function estimateOf(of: WorkItem): { short: string; sentence: string | null } | null {
    const known = graphCosts[of.graph_id];
    const cost = known?.costs.available ? known.costs.items[of.id] : undefined;
    const short = cost ? costShort(cost, known.costs) : null;
    return cost && short ? { short, sentence: costSentence(cost, known.costs, known.items) } : null;
  }
  const itemCost = $derived(item ? estimateOf(item) : null);
  const READY_PER_GRAPH = 3;
  let nextRow = 0;
  const touched = { repos: false, capabilities: false };
  /** The suggestion's repository as a row: through the App, or with the token the item's graph's autopilot settings grant it with. */
  const suggestedRows = (set: Pick<StartingSet, 'repo' | 'credential' | 'branches'> | null): RepoRow[] =>
    set?.repo
      ? [{ id: nextRow++, repo: set.repo, credential: set.credential ?? null, ...(set.branches === 'named' ? { named: true } : {}) }]
      : [];
  /** Fills the card's repository in from the suggestion, unless the user changed it. Until the one for the draft as it
   * is now arrives, the item's stands in; the suggestion has the last word, since a repository the message names comes
   * before the item's. */
  function suggestRepo(set: StartingSet | null) {
    if (touched.repos) return;
    const chosen = set ? set.repo : itemRepo;
    rows = suggestedRows(set ?? { repo: itemRepo });
    added = !chosen
      ? null
      : (set ? set.repo_from === 'work_item' : true)
        ? `Added ${chosen}, from the work item`
        : `Added ${chosen}, named in your message`;
  }
  /** The user changed the repositories: they're theirs from now on, and no longer the suggestion's. */
  function touchRepos() {
    touched.repos = true;
    added = null;
  }
  /** Advances with every change to the draft, so an answer to an earlier one is dropped, debounce or not. */
  let generation = 0;
  let timer: ReturnType<typeof setTimeout> | undefined;

  /** The suggestion shown, for the draft it was made for. */
  let shown: StartingSet | null = null;

  /** Asks for the suggestion for `prompt`, and shows it if the draft hasn't changed since. Resolves with it either
   * way, or null if it didn't come, so a caller keeps what it asked for whatever the card shows by then. */
  function suggest(prompt: string): Promise<StartingSet | null> {
    const mine = generation;
    pending = true;
    return api.suggestSession(prompt, item?.id).then(
      (set) => {
        offered = set.offered;
        if (mine !== generation && !suggested) {
          // An answer for an earlier draft still brings up the card, so the user can edit it while the one for
          // theirs is on its way.
          suggested = true;
          suggestRepo(null);
          if (!touched.capabilities) capabilities = set.capabilities;
        }
        if (mine === generation) {
          pending = false;
          fresh = true;
          reposError = set.repos_error ?? null;
          suggested = true;
          shown = set;
          suggestRepo(set);
          if (!touched.capabilities) capabilities = set.capabilities;
        }
        return set;
      },
      () => {
        if (mine === generation) pending = false;
        return null;
      },
    );
  }

  onMount(() => {
    if (!matchMedia('(pointer: coarse)').matches) textarea?.focus();
    const listed = api.listRepos().then(
      (list) => {
        repos = list;
        listFailed = false;
      },
      () => {
        listFailed = true;
      },
    );
    // Opened for an item from its graph: it's picked as a ready one would be, once the repositories it may link are known.
    const wanted = page.url.searchParams.get('item');
    if (wanted) {
      void Promise.all([api.getWorkItem(wanted), listed]).then(
        ([found]) => {
          if (found.state === 'open' && !item) pick(found, text.trim() === '');
        },
        () => {},
      );
    }
    // What the card can add beyond the suggestion; without them it offers the App's repositories and built-ins alone.
    Promise.all([api.listCapabilities(), api.listOfferedServers().catch(() => [])]).then(
      ([list, offered]) => {
        ownLoaded = true;
        own = [
          ...list.map((definition) => ({ name: definition.name, description: definition.description })),
          ...grantableOffers(offered, list).map((offer) => ({ name: offer.name, description: offer.description, offered: offer.reference })),
        ];
      },
      () => {},
    );
    api.listCredentials().then(
      (list) =>
        (tokens = list.filter((credential) => credential.kind === 'github-user').map(tokenChoice)),
      () => {},
    );
    api.listWorkGraphs().then(
      (list) => {
        graphs = list;
        graphsLoaded = true;
        if (list.length === 1 && !graphsTouched) graphsChosen = [list[0].id];
        void Promise.all(list.map((graph) => api.workFrontier(graph.id).catch(() => []))).then(
          (frontiers) => {
            ready = frontiers.flatMap((frontier) => frontier.slice(0, READY_PER_GRAPH));
            for (const graph of new Set(ready.map((r) => r.graph_id))) loadCosts(graph);
          },
        );
      },
      () => {},
    );
    api.listPresets().then(
      (list) => (presets = list),
      () => {},
    );
    api.getSettings().then(
      (settings) => (models = settings.models),
      () => (models = []),
    );
    // Once with the empty draft, for what can be chosen.
    void suggest('');
    return () => clearTimeout(timer);
  });

  let previous = '';
  $effect(() => {
    const prompt = text.trim();
    // A different item asks again too, since what's suggested follows it.
    const draft = `${item?.id ?? ''} ${prompt}`;
    if (draft === previous) return;
    previous = draft;
    generation++;
    fresh = false;
    pending = true;
    clearTimeout(timer);
    timer = setTimeout(() => void suggest(prompt), SUGGEST_AFTER);
  });

  function toggle(capability: string, on: boolean) {
    touched.capabilities = true;
    capabilities = on ? [...new Set([...capabilities, capability])] : capabilities.filter((c) => c !== capability);
  }

  /** Unchecked, a capability forgets the offer a preset granted it as: checked again, it's whatever the page lists now. */
  function toggleOwn(name: string, on: boolean) {
    if (!on) delete presetOffers[name];
    ownChosen = on ? [...new Set([...ownChosen, name])] : ownChosen.filter((chosen) => chosen !== name);
  }

  /** Unchecked, a graph forgets a preset's level: checked again, the session plans in it, as the page offers. */
  function toggleGraph(id: string, on: boolean) {
    graphsTouched = true;
    if (!on) delete graphLevels[id];
    graphsChosen = on ? [...new Set([...graphsChosen, id])] : graphsChosen.filter((chosen) => chosen !== id);
  }

  /** Starts the draft for a ready item: a line asking for it (the agent reads the item itself), its graph, and the
   * repository of the issue or pull request it links, where the GitHub App reaches it. Without `draft`, a draft the user already wrote stays in place of the line. */
  function pick(picked: WorkItem, draft = true) {
    item = picked;
    loadCosts(picked.graph_id);
    if (draft) text = filled = `Work on "${picked.title}".`;
    toggleGraph(picked.graph_id, true);
    itemRepo = linkedRepositories(picked).map((wanted) => repos.find((r) => r.toLowerCase() === wanted)).find(Boolean) ?? null;
    suggestRepo(null);
    textarea?.focus();
  }

  /** A ready item offered on the page starts its session at once: picking one says all the draft would. */
  async function start(picked: WorkItem) {
    pick(picked);
    // The draft's effect runs first, so the suggestion for the empty draft isn't taken for this one.
    await tick();
    await send();
  }

  /** The session isn't for an item after all: the repository follows the suggestion again. */
  function unpick() {
    item = null;
    itemRepo = null;
    suggestRepo(null);
  }

  /** Fills the page from a preset: its grants, model, tags and first message, all still the user's to change. The
   * suggestion no longer moves the repositories or built-ins, which are the preset's now. */
  function applyPreset(picked: Preset) {
    preset = picked;
    touched.repos = touched.capabilities = true;
    added = null;
    // The built-ins are known before the first suggestion says which are offered, so a preset picked first sorts them right.
    const grants = pageGrants(picked.grants, [...new Set([...offered, ...Object.keys(capabilityDescriptions)])]);
    rows = grants.repos.map((row) => ({ id: nextRow++, repo: row.repo, credential: row.credential, ...(row.named ? { named: true } : {}) }));
    capabilities = grants.builtIns;
    ownChosen = grants.own;
    presetOffers = Object.fromEntries(picked.grants.flatMap((g) => (g.params?.offered ? [[g.capability, g.params.offered]] : [])));
    graphsTouched = true;
    graphsChosen = grants.graphs.map((graph) => graph.id);
    graphLevels = Object.fromEntries(grants.graphs.map((graph) => [graph.id, graph.level]));
    model = picked.model ?? '';
    tagsText = picked.tags.join(', ');
    const draft = text === filled ? '' : text;
    text = rendered = firstMessage(picked.template, draft);
    // A message with the user's own draft in it stays their draft; one that's only the preset's isn't kept.
    if (!draft.trim()) filled = text;
    suggested = true;
    textarea?.focus();
  }

  /** The preset the page shows, as it stands: what saving it keeps. */
  const presetDraft = (): Omit<PresetChange, 'name' | 'template'> => ({
    grants: startingGrants(rows, capabilities),
    model: model.trim() || undefined,
    tags: parseTags(tagsText),
  });

  /** A token read again: a repository picked with it before is spelled as it lists it, or unpicked if it no longer
   * reaches it, rather than kept out of sight and asked for. */
  function applyRefreshed(fresh: TokenChoice | null) {
    if (!fresh) return;
    tokens = withToken(tokens, fresh);
    rows = rows.map((row) =>
      row.credential === fresh.id && row.repo ? { ...row, repo: reachedAs(fresh, row.repo) ?? '' } : row,
    );
  }

  function changeRow(id: number, change: Partial<RepoRow>) {
    touchRepos();
    rows = rows.map((row) => (row.id === id ? { ...row, ...change } : row));
  }

  /** The grants a starting set comes to: its repositories, then the built-ins, own capabilities and work graphs chosen. */
  function startingGrants(repoRows: RepoRow[], builtIns: string[]): StartingGrant[] {
    return [
      ...repoRows
        .filter((row) => row.repo)
        .map((row): StartingGrant => ({
          capability: 'repo',
          params: { repo: row.repo },
          ...(row.credential ? { credential: row.credential } : {}),
          ...(row.named ? { params: { repo: row.repo, branches: 'named' as const } } : {}),
        })),
      ...builtIns.map((capability) => ({ capability })),
      ...ownChosen.map((capability): StartingGrant => {
        const offered = presetOffers[capability] ?? own.find((o) => o.name === capability)?.offered;
        return offered ? { capability, params: { offered } } : { capability };
      }),
      ...graphsChosen.map((graph): StartingGrant => ({ capability: 'work', params: { graph, level: graphLevels[graph] ?? 'plan' } })),
    ];
  }

  async function send() {
    const prompt = text.trim();
    if (!canSend) return;
    sending = true;
    // What's sent is what's in the box now: nothing attached comes or goes until it's through, or has failed.
    attachments.locked = true;
    error = null;
    try {
      const attached = attachments.images;
      const uploads = attachments.uploads.map((upload) => upload.id);
      const embedded = attached.length || uploads.length || !app.imagesSupported ? [] : await attachments.embedLink(prompt);
      const images = embedded.length ? embedded : attached;
      // A suggestion for an earlier draft isn't sent for this one: the suggestion for it is waited for, so what the
      // user didn't change follows their message.
      // What's sent comes from the suggestion for this prompt, not from the card, which the user may have kept typing
      // into meanwhile and which then shows the suggestion for a later one.
      // Making it takes no longer than creating the session, which looks up the same repositories.
      let set = fresh ? shown : null;
      if (!fresh) {
        clearTimeout(timer);
        set = await suggest(prompt);
      }
      // Without the App's repositories nothing says which one this is about. The user is told once for this message;
      // sending it again starts it without one, or with those they chose.
      const warning = `${item?.id ?? ''}\n${prompt}`;
      if (set?.repos_error && !set.repo && !touched.repos && warnedFor !== warning) {
        warnedFor = warning;
        throw new Error(`${set.repos_error}. Send again to start without a repository.`);
      }
      // What the user set is sent as they set it, the rest from the suggestion for this prompt. With nothing set and no
      // suggestion, no grants are sent and the runtime derives the starting set itself, the same way.
      const anything = set || touched.repos || touched.capabilities || ownChosen.length > 0 || graphsChosen.length > 0;
      const repoRows = touched.repos || !set ? rows : suggestedRows(set);
      const builtIns = touched.capabilities || !set ? capabilities : set.capabilities;
      const session = await api.createSession({
        // A link sent as its image is sent as only that; the suggestion above was still for it.
        prompt: embedded.length ? '' : prompt,
        title: title.trim() || undefined,
        grants: anything ? startingGrants(repoRows, builtIns) : undefined,
        work_item: item?.id,
        ...(model.trim() ? { model: model.trim() } : {}),
        ...(parseTags(tagsText).length ? { tags: parseTags(tagsText) } : {}),
        ...(images.length ? { images } : {}),
        ...(uploads.length ? { uploads } : {}),
      });
      sessions.upsert(session);
      attachments.images = [];
      attachments.files = [];
      attachments.locked = false;
      saveDraft(DRAFT, '');
      await goto(`/sessions/${session.id}`);
    } catch (e) {
      // The App's repositories failed to list after the suggestion was made: the next send asks again.
      if (e instanceof ApiError && e.status === 502) fresh = false;
      error = {
        message: e instanceof Error ? e.message : String(e),
        noAccount: e instanceof ApiError && e.status === 409,
      };
      sending = false;
      attachments.locked = false;
    }
  }
</script>

<svelte:head>
  <title>New session · sloppod</title>
</svelte:head>

<div class="flex h-full min-h-0 flex-col" data-testid="new-session">
  <ChatHeader title="New session">
    {#snippet actions()}
      <MenuButton aria-label="More" items={[{ title: 'Settings', icon: mdiCogOutline, href: '/settings' }]} />
    {/snippet}
  </ChatHeader>

  <div class="min-h-0 grow overflow-y-auto">
    <div class="mx-auto flex w-full max-w-3xl flex-col items-center gap-2 px-4 py-16 text-center">
      <Text color="muted" size="large">What do you want to work on?</Text>
      {#if repos.length > 0}
        <Text color="muted" size="small">
          Mention a repository to check it out, e.g. <span class="font-mono">{repos[0]}</span>.
        </Text>
      {/if}
      {#if preset}
        <div class="mt-4 flex items-center gap-2 text-sm" data-testid="new-preset">
          <Text color="muted" size="small">From the preset</Text>
          <span class="font-medium">{preset.name}</span>
          <IconButton
            icon={mdiClose}
            size="small"
            shape="round"
            color="secondary"
            variant="ghost"
            aria-label="Not from this preset"
            onclick={() => (preset = null)}
          />
        </div>
      {:else if presets.length > 0}
        <div class="mt-6 flex w-full flex-col items-center gap-2" data-testid="new-presets">
          <Text color="muted" size="small">Start from a preset:</Text>
          <div class="flex flex-wrap justify-center gap-2">
            {#each presets as candidate (candidate.id)}
              <Button size="small" shape="round" color="secondary" variant="outline" disabled={sending}
                onclick={() => applyPreset(candidate)}
              >
                {candidate.name}
              </Button>
            {/each}
          </div>
        </div>
      {/if}
      {#if item}
        <div class="mt-4 flex items-center gap-2 text-sm" data-testid="new-work-item">
          <Text color="muted" size="small">For the work item</Text>
          <span class="font-medium">{item.title}</span>
          {#if itemCost}
            <span class="text-muted text-xs tabular-nums" title={itemCost.sentence} data-testid="new-work-item-cost">{itemCost.short}</span>
          {/if}
          <IconButton
            icon={mdiClose}
            size="small"
            shape="round"
            color="secondary"
            variant="ghost"
            aria-label="Not for this item"
            onclick={unpick}
          />
        </div>
        <AimedRunOffer {item} disabled={sending} />
      {:else if ready.length > 0}
        <div class="mt-6 flex w-full flex-col items-center gap-2" data-testid="new-ready">
          <Text color="muted" size="small">Or pick up what's ready:</Text>
          <div class="flex flex-wrap justify-center gap-2">
            {#each ready as candidate (candidate.id)}
              {@const estimate = estimateOf(candidate)}
              <Button size="small" shape="round" color="secondary" variant="outline" disabled={sending}
                onclick={() => start(candidate)}
              >
                {candidate.title}
                {#if estimate}
                  <span class="text-muted ms-1 text-xs tabular-nums" title={estimate.sentence} data-testid="new-ready-cost">{estimate.short}</span>
                {/if}
              </Button>
            {/each}
          </div>
        </div>
      {/if}
      {#if suggested}
        <div class="mt-6 w-full">
          <StartingCard
            {title}
            {rows}
            {capabilities}
            offered={shownOffered}
            own={shownOwn}
            {ownChosen}
            graphs={shownGraphs}
            {graphsChosen}
            {graphLevels}
            {tokens}
            {repos}
            {pending}
            {added}
            onTitle={(value) => (title = value)}
            onAddRepo={() => {
              touchRepos();
              rows = [...rows, { id: nextRow++, repo: '', credential: null }];
            }}
            onRemoveRepo={(id) => {
              touchRepos();
              rows = rows.filter((row) => row.id !== id);
            }}
            onRepo={(id, repo) => changeRow(id, { repo })}
            onIdentity={(id, credential) => {
              changeRow(id, { credential, repo: '' });
              // It may reach repositories now that it didn't when it was last read.
              if (credential) void refreshedToken(credential).then(applyRefreshed);
            }}
            onNamed={(id, named) => changeRow(id, { named })}
            onCapability={toggle}
            onOwn={toggleOwn}
            onGraph={toggleGraph}
            {models}
            bind:model
            bind:tags={tagsText}
          />
          <div class="mt-2 flex justify-end">
            <Button size="small" shape="round" variant="ghost" color="secondary" disabled={sending}
              onclick={() => (saving = true)} data-testid="save-preset"
            >
              Save as preset
            </Button>
          </div>
        </div>
      {/if}
    </div>
  </div>

  <Composer
    bind:text
    bind:ref={textarea}
    label="Prompt"
    placeholder="Message the agent…"
    sendLabel="Send"
    sendIcon={mdiSend}
    {canSend}
    {sending}
    onSend={send}
    onFiles={(files) => attachments.add(files)}
    attachments={attachments.empty ? undefined : attachmentList}
    notice={error || listFailed || reposError ? notice : undefined}
  >
    {#snippet leading()}
      <FilePicker {attachments} onPicked={() => textarea?.focus()} />
    {/snippet}
  </Composer>
</div>

{#if saving}
  <PresetModal
    {preset}
    initial={{ ...presetDraft(), template: preset && text === rendered ? preset.template : text.trim() }}
    offerNew
    onClose={() => (saving = false)}
    onSaved={(saved) => {
      saving = false;
      preset = saved;
      // Saving it again starts from the template just saved, until the message changes.
      rendered = text;
      presets = [...presets.filter((p) => p.id !== saved.id), saved].sort((a, b) => a.name.localeCompare(b.name));
    }}
  />
{/if}

{#snippet attachmentList()}
  <AttachmentList {attachments} />
{/snippet}

{#snippet notice()}
  {#if error?.noAccount}
    <span class="text-danger" data-testid="composer-error">
      No Claude account is configured. <a href="/settings" class="underline">Add one in settings</a> to start a session.
    </span>
  {:else if error}
    <span class="text-danger" data-testid="composer-error">Couldn't start the session: {error.message}</span>
  {:else if listFailed}
    <span class="text-danger" data-testid="composer-error">Couldn't list your GitHub App's repositories, so none are offered. Reload to try again.</span>
  {:else if reposError}
    <span class="text-danger" data-testid="composer-error">{reposError}</span>
  {/if}
{/snippet}
