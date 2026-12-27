<script lang="ts">
  import { Button } from '@immich/ui';
  import { onMount } from 'svelte';
  import { api, type Credential, type Grant, type Session } from '#lib/api.ts';
  import { absoluteTime, bytes, timeAgo, tokens } from '#lib/format.ts';
  import { grantLabel, phases } from '#lib/presentation.ts';
  import { branchUrl } from '#lib/forge.ts';
  import { boardHref } from '#lib/repos.ts';

  let {
    session,
    autoApproval,
    onManageGrants,
    onToggleReview,
    onSetAutoApproval,
  }: {
    session: Session;
    /** Whether a standing approval approves its pull requests. */
    autoApproval: boolean;
    onManageGrants: () => void;
    onToggleReview: () => void;
    onSetAutoApproval: (on: boolean) => void;
  } = $props();

  /** The user's credentials, for naming the account the session's model runs on (ADR 29). */
  let credentials = $state<Credential[]>([]);
  onMount(() => {
    api.listCredentials().then(
      (listed) => (credentials = listed),
      () => {},
    );
  });

  let now = $state(Date.now());
  $effect(() => {
    const timer = setInterval(() => (now = Date.now()), 30_000);
    return () => clearInterval(timer);
  });

  const accountsOf = (grant: Grant | undefined) =>
    Array.isArray(grant?.params.credentials) ? (grant.params.credentials as string[]) : [];
  const credentialName = (id: string) =>
    credentials.find((credential) => credential.id === id)?.name ?? (credentials.length ? 'A deleted account' : '');
  /**
   * The account its model runs on. An endpoint's model (#461) is the endpoint's: one of the user's, which its grant
   * names, or the operator's LiteLLM proxy at its grant's location, which no account of theirs pays for. Otherwise it's
   * the first account its agent's grant names, or the user's default of that kind.
   */
  const account = $derived.by(() => {
    const endpoint = session.grants.find((grant) => grant.capability === 'endpoint');
    if (endpoint) {
      const named = accountsOf(endpoint)[0];
      if (named) return credentialName(named);
      return typeof endpoint.params.location === 'string' ? `The proxy at ${endpoint.params.location}` : 'An endpoint';
    }
    const [kind, capability] = session.agent === 'codex' ? ['chatgpt', 'codex'] : ['claude', 'model'];
    const named = accountsOf(session.grants.find((grant) => grant.capability === capability))[0];
    if (named) return credentialName(named);
    const fallback = credentials.find((credential) => credential.kind === kind && credential.default);
    return fallback ? `${fallback.name} (your default)` : 'Your default account';
  });
  /** An endpoint's model is named `endpoint:<credential>:<model>`; its endpoint is the account. */
  const modelName = (model: string) => (model.startsWith('endpoint:') ? model.split(':').slice(2).join(':') : model);
  const pod = $derived(session.archived_at ? 'Archived' : (phases[session.phase]?.label ?? session.phase));
  const podDetail = $derived(session.unschedulable ?? session.agent_status ?? session.agent_error);
  // The repository and its branch are shown on their own; the other grants are listed under them.
  const grants = $derived(
    session.grants.filter((grant) => !(grant.capability === 'repo' && grant.params.repo === session.repo)).map(grantLabel),
  );
</script>

<section class="flex flex-col gap-2 border-t pt-3" aria-label="Details" data-testid="session-info">
  <h2 class="text-sm font-semibold">Details</h2>
  <dl class="grid grid-cols-[auto_minmax(0,1fr)] gap-x-3 gap-y-1.5 text-sm">
    <dt class="text-muted">Repository</dt>
    <dd class="flex min-w-0 flex-col" data-testid="info-repo">
      {#if session.repo}
        <a href={boardHref(session.repo)} class="truncate font-mono text-xs hover:underline">{session.repo}</a>
        {#if session.branch}
          <a
            href={branchUrl(session.repo, session.branch)}
            target="_blank"
            rel="noreferrer"
            class="text-muted truncate font-mono text-xs hover:underline"
            data-testid="info-branch">{session.branch}</a
          >
        {/if}
      {:else}
        <span class="text-muted">None</span>
      {/if}
    </dd>

    <dt class="text-muted">Grants</dt>
    <dd class="flex min-w-0 flex-col items-start gap-1" data-testid="info-grants">
      {#if grants.length > 0}
        <span class="text-xs">{grants.join(', ')}</span>
      {:else}
        <span class="text-muted">None</span>
      {/if}
      <Button size="tiny" variant="ghost" shape="round" onclick={onManageGrants}>Manage grants</Button>
    </dd>

    <dt class="text-muted">Model</dt>
    <dd class="flex min-w-0 flex-col" data-testid="info-model">
      <span class="truncate">{session.model ? modelName(session.model) : "The agent's default"}</span>
      {#if session.pending_model}
        <span class="text-muted text-xs">{modelName(session.pending_model)} from its next message</span>
      {/if}
      {#if account}
        <span class="text-muted truncate text-xs" data-testid="info-account">{account}</span>
      {/if}
    </dd>

    <dt class="text-muted">Agent</dt>
    <dd data-testid="info-agent">{session.agent}</dd>

    {#if session.kind === 'work'}
      <dt class="text-muted">Review</dt>
      <dd class="flex min-w-0 flex-col items-start gap-1" data-testid="info-review">
        <span>{session.review === 'required' ? 'Codex reviews its pull requests first' : 'Off'}</span>
        <Button size="tiny" variant="ghost" shape="round" onclick={onToggleReview}>
          {session.review === 'required' ? 'Stop requiring review' : 'Require review by Codex'}
        </Button>
        <span data-testid="info-auto-approval">{autoApproval ? 'Its pull requests are approved automatically' : 'You approve its pull requests'}</span>
        <Button size="tiny" variant="ghost" shape="round" onclick={() => onSetAutoApproval(!autoApproval)}>
          {autoApproval ? 'Stop approving its pull requests' : 'Approve its pull requests automatically'}
        </Button>
      </dd>
    {/if}

    <dt class="text-muted">Pod</dt>
    <dd class="flex min-w-0 flex-col" data-testid="info-pod">
      <span>{pod}</span>
      {#if podDetail}
        <span class="text-muted text-xs break-words">{podDetail}</span>
      {/if}
      {#if session.disk}
        <span class="text-muted text-xs" title="As of {absoluteTime(session.disk.seen_at)}">{bytes(session.disk.used)} of {bytes(session.disk.size)} of disk</span>
      {/if}
      {#if session.context}
        <span class="text-muted text-xs">{tokens(session.context.used)} of {tokens(session.context.size)} tokens of context</span>
      {/if}
    </dd>

    <dt class="text-muted">Created</dt>
    <dd><time datetime={session.created_at} title={absoluteTime(session.created_at)} data-testid="info-created">{timeAgo(session.created_at, now)}</time></dd>

    <dt class="text-muted">Last active</dt>
    <dd><time datetime={session.active_at} title={absoluteTime(session.active_at)} data-testid="info-active">{timeAgo(session.active_at, now)}</time></dd>
  </dl>
</section>
