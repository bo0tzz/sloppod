<script module lang="ts">
  /** A repository the new session gets write access to, and who it acts as there: the GitHub App, or one of the user's tokens. */
  /** A repository the session starts with; `named`: it names its own branches there, each approved, and pushes no
   * `sloppod/*` branch (ADR 2, 2026-12-10). */
  export type RepoRow = { id: number; repo: string; credential: string | null; named?: boolean };
  /** One of the user's GitHub tokens, with the repositories it reaches (`more`: it reaches others it doesn't list) and
   * which of them it can push to (`writable`, absent on a credential added before the runtime kept it). */
  export type TokenChoice = { id: string; label: string; repositories: string[]; writable?: string[]; more: boolean };
  /** One of the user's capabilities, or a server the cluster offers (`offered`, its reference), added as theirs once granted. */
  export type OwnCapability = { name: string; description: string; offered?: string };
  export type GraphChoice = { id: string; name: string };
</script>

<script lang="ts">
  import { Button, Checkbox, Field, IconButton, Input, LoadingSpinner, Select, Text } from '@immich/ui';
  import { mdiClose, mdiPlus } from '@mdi/js';
  import RepoPicker, { type RepoOption } from './RepoPicker.svelte';
  import { offeredRepositories } from '#lib/repos.ts';
  import { capabilityDescriptions } from '#lib/presentation.ts';

  let {
    title,
    rows,
    capabilities,
    offered,
    own,
    ownChosen,
    graphs = [],
    graphsChosen = [],
    tokens,
    repos,
    pending,
    added,
    onTitle,
    onAddRepo,
    onRemoveRepo,
    onRepo,
    onIdentity,
    onNamed = () => {},
    onCapability,
    onOwn,
    onGraph = () => {},
  }: {
    title: string;
    rows: RepoRow[];
    /** The built-ins the new session starts with. */
    capabilities: string[];
    /** The built-ins that can be chosen: what the runtime suggests for an empty message. */
    offered: string[];
    own: OwnCapability[];
    ownChosen: string[];
    /** The user's work graphs; the session plans in those chosen (ADR 30). */
    graphs?: GraphChoice[];
    graphsChosen?: string[];
    tokens: TokenChoice[];
    /** What the GitHub App reaches. */
    repos: string[];
    pending: boolean;
    /** Why the suggestion added the repository shown, e.g. the message names it. */
    added: string | null;
    onTitle: (title: string) => void;
    onAddRepo: () => void;
    onRemoveRepo: (id: number) => void;
    onRepo: (id: number, repo: string) => void;
    onIdentity: (id: number, credential: string | null) => void;
    onNamed?: (id: number, named: boolean) => void;
    onCapability: (capability: string, on: boolean) => void;
    onOwn: (name: string, on: boolean) => void;
    onGraph?: (id: string, on: boolean) => void;
  } = $props();

  const APP = 'app';
  const identities = $derived([
    { value: APP, label: 'The GitHub App' },
    ...tokens.map((token) => ({ value: token.id, label: token.label })),
  ]);
  const tokenOf = (row: RepoRow) => tokens.find((token) => token.id === row.credential);
  /** What a row can choose from: what its identity reaches, less what the other rows already have, the token's
   * writable repositories first and the rest marked (#352). */
  function choices(row: RepoRow): RepoOption[] {
    const taken = new Set(rows.filter((other) => other.id !== row.id).map((other) => other.repo));
    const token = tokenOf(row);
    return offeredRepositories(
      (token?.repositories ?? repos).filter((name) => !taken.has(name)),
      token?.writable,
    );
  }
  const listed = (row: RepoRow) => (tokenOf(row)?.repositories ?? repos).includes(row.repo);
</script>

<div class="bg-subtle flex w-full flex-col gap-3 rounded-2xl p-4 text-left" data-testid="starting-card">
  <div class="flex items-center justify-between gap-2">
    <Text size="small" class="font-medium">Starting set</Text>
    <Text color="muted" size="tiny" data-testid="starting-source">
      {#if pending}
        <span class="inline-flex items-center gap-1"><LoadingSpinner size="tiny" /> Suggesting…</span>
      {:else if added}
        {added}
      {/if}
    </Text>
  </div>
  <Field label="Title">
    <Input value={title} placeholder="Named by the agent once it knows the task" autocomplete="off" oninput={(event) => onTitle(event.currentTarget.value)} />
  </Field>

  <div class="flex flex-col gap-2" data-testid="starting-repos">
    {#each rows as row (row.id)}
      {@const token = tokenOf(row)}
      <div class="flex flex-wrap items-end gap-2" data-testid="starting-repo">
        {#if tokens.length > 0}
          <div class="w-44">
            <Field label="Act as">
              <Select
                options={identities}
                value={row.credential ?? APP}
                onChange={(value) => onIdentity(row.id, value === APP ? null : value)}
              />
            </Field>
          </div>
        {/if}
        <div class="min-w-48 grow">
          <RepoPicker
            label="Repository"
            options={choices(row)}
            value={listed(row) ? row.repo : undefined}
            onChange={(value) => onRepo(row.id, value)}
          />
        </div>
        {#if token?.more}
          <div class="min-w-40 grow">
            <Field label="Or another">
              <Input
                value={listed(row) ? '' : row.repo}
                placeholder="owner/name"
                autocomplete="off"
                data-testid="starting-unlisted-repo"
                oninput={(event) => onRepo(row.id, event.currentTarget.value.trim())}
              />
            </Field>
          </div>
        {/if}
        <IconButton
          icon={mdiClose}
          aria-label="Remove repository"
          variant="ghost"
          color="secondary"
          shape="round"
          size="small"
          onclick={() => onRemoveRepo(row.id)}
        />
      </div>
      {#if token}
        <Text color="muted" size="tiny">What the session pushes there is attributed to that person.</Text>
      {/if}
      {#if row.repo}
        <label
          class="flex items-center gap-2 text-xs"
          data-testid="starting-repo-named"
          title="For a repository where no sloppod/* branch may appear: the session asks for each branch it pushes, and you approve each one."
        >
          <Checkbox
            size="tiny"
            checked={row.named ?? false}
            aria-label="Name branches on {row.repo}"
            onCheckedChange={(on) => onNamed(row.id, on)}
          />
          The session names its own branches here, each approved by you (no <span class="font-mono">sloppod/*</span>)
        </label>
      {/if}
    {/each}
    <div>
      <Button size="tiny" shape="round" variant="ghost" leadingIcon={mdiPlus} onclick={onAddRepo}>Add repository</Button>
    </div>
  </div>

  {#if offered.length > 0 || own.length > 0 || graphs.length > 0}
    <div class="flex flex-col gap-1">
      <Text size="small" class="font-medium">Access</Text>
      <div class="flex flex-col gap-2">
        {#each offered as capability (capability)}
          <label class="flex items-center gap-2 text-sm" data-testid="capability-{capability}" title={capabilityDescriptions[capability]}>
            <Checkbox
              size="tiny"
              checked={capabilities.includes(capability)}
              aria-label={capability}
              onCheckedChange={(on) => onCapability(capability, on)}
            />
            <span class="flex flex-col">
              {capability}
              {#if capabilityDescriptions[capability]}
                <span class="text-muted text-xs" data-testid="capability-description">{capabilityDescriptions[capability]}</span>
              {/if}
            </span>
          </label>
        {/each}
        {#each own as definition (definition.name)}
          <label class="flex items-center gap-2 text-sm" data-testid="capability-{definition.name}" title={definition.description}>
            <Checkbox
              size="tiny"
              checked={ownChosen.includes(definition.name)}
              aria-label={definition.name}
              onCheckedChange={(on) => onOwn(definition.name, on)}
            />
            <span class="flex flex-col">
              {definition.name}
              {#if definition.description}
                <span class="text-muted text-xs" data-testid="capability-description">{definition.description}</span>
              {/if}
            </span>
          </label>
        {/each}
        {#each graphs as graph (graph.id)}
          {@const description = `Read the work graph ${graph.name}, track work in it, and propose plan changes`}
          <label class="flex items-center gap-2 text-sm" data-testid="starting-graph" title={description}>
            <Checkbox
              size="tiny"
              checked={graphsChosen.includes(graph.id)}
              aria-label="work: {graph.name}"
              onCheckedChange={(on) => onGraph(graph.id, on)}
            />
            <span class="flex flex-col">
              work: {graph.name}
              <span class="text-muted text-xs" data-testid="capability-description">{description}</span>
            </span>
          </label>
        {/each}
      </div>
    </div>
  {/if}
</div>
