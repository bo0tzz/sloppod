<script module lang="ts">
  /** A repository the new session gets write access to, and who it acts as there: the GitHub App, or one of the user's tokens. */
  /** A repository the session starts with; `named`: it names its own branches there, each approved, and pushes no
   * `sloppod/*` branch (ADR 2, 2026-12-10). */
  export type RepoRow = { id: number; repo: string; credential: string | null; named?: boolean };
  /** One of the user's tokens, with the repositories it reaches (`more`: it reaches others it doesn't list) and which of
   * them it can push to (`writable`, absent on a credential added before the runtime kept it). A Forgejo's has the
   * `host` it's for, the only one it's used on, and whose `account` it is; without them it's a person's on GitHub. */
  export type TokenChoice = {
    id: string;
    label: string;
    host?: string;
    account?: 'bot' | 'personal';
    repositories: string[];
    writable?: string[];
    more: boolean;
  };
  /** One of the user's capabilities, or a server the cluster offers (`offered`, its reference), added as theirs once granted. */
  export type OwnCapability = { name: string; description: string; offered?: string };
  export type GraphChoice = { id: string; name: string };
</script>

<script lang="ts">
  import { Checkbox, Field, Input, LoadingSpinner, Text } from '@immich/ui';
  import ModelField from './ModelField.svelte';
  import RepoGrantRows from './RepoGrantRows.svelte';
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
    graphLevels = {},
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
    models,
    model = $bindable(''),
    tags = $bindable(''),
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
    /** A chosen graph's level where it isn't `plan`: a preset's. */
    graphLevels?: Record<string, 'read' | 'track' | 'plan'>;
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
    /** The models the session can run on; without them, the card offers no model or tags. */
    models?: { value: string; name: string }[];
    /** The model chosen, empty for the user's default. */
    model?: string;
    /** The tags it's given, typed separated by commas. */
    tags?: string;
  } = $props();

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
  {#if models}
    <ModelField label="Model" bind:value={model} {models} unset="Your default" testid="starting-model" />
    <Field label="Tags">
      <Input bind:value={tags} placeholder="Separated by commas" autocomplete="off" data-testid="starting-tags" />
    </Field>
  {/if}

  <RepoGrantRows
    {rows}
    {tokens}
    {repos}
    onAdd={onAddRepo}
    onRemove={onRemoveRepo}
    {onRepo}
    {onIdentity}
    {onNamed}
  />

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
          {@const level = graphsChosen.includes(graph.id) ? (graphLevels[graph.id] ?? 'plan') : 'plan'}
          {@const description = level === 'read' ? `Read the work graph ${graph.name}` : level === 'track' ? `Read the work graph ${graph.name} and track work in it` : `Read the work graph ${graph.name}, track work in it, and propose plan changes`}
          <label class="flex items-center gap-2 text-sm" data-testid="starting-graph" title={description}>
            <Checkbox
              size="tiny"
              checked={graphsChosen.includes(graph.id)}
              aria-label="work: {graph.name}"
              onCheckedChange={(on) => onGraph(graph.id, on)}
            />
            <span class="flex flex-col">
              work: {graph.name}{level === 'plan' ? '' : ` (${level})`}
              <span class="text-muted text-xs" data-testid="capability-description">{description}</span>
            </span>
          </label>
        {/each}
      </div>
    </div>
  {/if}
</div>
