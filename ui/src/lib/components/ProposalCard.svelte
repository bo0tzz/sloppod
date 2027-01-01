<script lang="ts">
  import { Badge, Button, Icon, LoadingSpinner, Select } from '@immich/ui';
  import { onMount } from 'svelte';
  import { api, type Proposal } from '#lib/api.ts';
  import { forgeName } from '#lib/forge.ts';
  import { actingAs, proposalStatus, proposalSummary } from '#lib/presentation.ts';
  import { timeWithDay } from '#lib/format.ts';
  import { userTimezone } from '#lib/user-timezone.svelte.ts';

  let {
    proposal,
    onOpen,
    onChange,
  }: { proposal: Proposal; onOpen: () => void; onChange: (proposal: Proposal) => void } = $props();

  const status = $derived(proposalStatus(proposal));
  const summary = $derived(proposalSummary(proposal));
  const as = $derived(actingAs(proposal));
  const pending = $derived(proposal.status === 'pending');
  // What carrying it out waits on, while it does.
  const progress = $derived(proposal.status === 'approved' ? proposal.progress : undefined);
  const until = $derived(progress?.until ? timeWithDay(progress.until, userTimezone.value) : null);
  // Everything there is to review fits on the card; only pull requests need the full review.
  const actAsOwner = $derived(proposal.kind === 'sloppod.repo.act_as_owner');
  const grantRequest = $derived(proposal.kind === 'sloppod.grant.request');
  const inline = $derived(pending && (proposal.kind === 'sloppod.repo.grant' || actAsOwner || grantRequest));
  const payload = $derived(
    proposal.payload as {
      repo?: string;
      branch?: string;
      reason?: string;
      credential?: string;
      login?: string;
      description?: string;
      expires_at?: string | null;
      capability?: string;
      params?: { host?: string; writes?: boolean };
    },
  );
  /** For a request for a `host`: whether it's for all the user's sessions rather than this one. */
  const hostRequest = $derived(grantRequest && payload.capability === 'host');
  /** A `kube` grant that writes always runs out (ADR 2): its expiry can't be dropped. */
  const expiryRequired = $derived(grantRequest && payload.capability === 'kube' && payload.params?.writes !== false);
  let everywhere = $state(false);
  /** For a grant request: whether it's granted for good, rather than until the expiry the session asked for. */
  let forGood = $state(false);
  /** The forge the repository it's about is on. */
  const forge = $derived(forgeName(payload.repo ?? ''));
  /** For acting as the user: the tokens to pick from, and the one picked (the agent's suggestion at first). */
  let tokens = $state<{ id: string; name: string; login: string }[]>([]);
  // svelte-ignore state_referenced_locally
  let credential = $state(payload.credential);
  const picked = $derived(tokens.find((token) => token.id === credential));
  const title = $derived(actAsOwner && picked ? `Act as ${picked.login} on ${payload.repo}` : summary.title);

  onMount(async () => {
    if (!actAsOwner || !pending) return;
    try {
      const detail = (await api.getProposal(proposal.id)) as { tokens?: { id: string; name: string; login: string }[] };
      tokens = detail.tokens ?? [];
    } catch {
      // Without the list, the suggested token is what's approved.
    }
  });

  let busy = $state<'approve' | 'reject' | null>(null);
  let error = $state<string | null>(null);

  async function decide(verdict: 'approve' | 'reject') {
    busy = verdict;
    error = null;
    try {
      const edits =
        actAsOwner && credential !== payload.credential
          ? { credential }
          : hostRequest && everywhere
            ? { scope: 'owner' as const }
            : grantRequest && forGood && payload.expires_at
              ? { expires_at: null }
              : {};
      onChange(verdict === 'approve' ? await api.approveProposal(proposal.id, edits, proposal.version) : await api.rejectProposal(proposal.id));
    } catch (cause) {
      error = cause instanceof Error ? cause.message : String(cause);
    } finally {
      busy = null;
    }
  }
</script>

<section
  class="flex flex-col gap-2 rounded-2xl border p-3 {pending ? 'border-primary/40 bg-primary/5' : 'border-light-200'}"
  data-testid="proposal-card"
  data-kind={proposal.kind}
  data-status={proposal.status}
>
  <div class="flex items-center gap-3">
    <Icon icon={summary.icon} class="text-primary shrink-0" size="1.5em" aria-hidden />
    <div class="flex min-w-0 grow flex-col gap-0.5">
      <div class="flex items-center gap-2">
        <span class="text-muted min-w-0 truncate text-xs">{summary.label}</span>
        <!-- A pending card's Review button already says it's waiting on the user. -->
        {#if !pending}
          <Badge size="tiny" shape="round" color={status.color} class="shrink-0 whitespace-nowrap">{status.label}</Badge>
        {/if}
        {#if as}
          <Badge size="tiny" shape="round" color="warning" class="shrink-0 whitespace-nowrap" data-testid="proposal-acts-as">as {as}</Badge>
        {/if}
        {#if proposal.unreviewed}
          <Badge size="tiny" shape="round" color="danger" class="shrink-0 whitespace-nowrap" title={proposal.unreviewed} data-testid="proposal-unreviewed-badge">
            Unreviewed
          </Badge>
        {/if}
      </div>
      <span class="truncate text-sm font-medium" {title} data-testid="proposal-card-title">{title}</span>
      {#if summary.detail && !inline}
        <span class="text-muted truncate text-xs {proposal.kind === 'github.pr.create' ? 'font-mono' : ''}" title={summary.detail}>
          {summary.detail}
        </span>
      {/if}
    </div>
    {#if proposal.status === 'approved'}
      <span class="text-muted flex shrink-0 items-center gap-2 text-xs" data-testid="proposal-working">
        <LoadingSpinner size="small" />
        {#if until}
          <time datetime={progress?.until} title="Gives up at about {until.title}">Waiting, until about {until.label}</time>
        {:else if progress}
          Waiting…
        {:else}
          Carrying it out…
        {/if}
      </span>
    {:else if !inline}
      <Button size="small" shape="round" variant={pending ? 'filled' : 'outline'} color={pending ? 'primary' : 'secondary'} onclick={onOpen}>
        {pending ? 'Review' : 'View'}
      </Button>
    {/if}
  </div>
  {#if progress}
    <p class="text-muted text-xs" data-testid="proposal-progress">{progress.note}</p>
  {/if}
  {#if proposal.unreviewed}
    <p class="text-warning text-xs" data-testid="proposal-unreviewed">Not reviewed: {proposal.unreviewed}</p>
  {/if}
  {#if proposal.status === 'failed' && proposal.error}
    <p class="text-danger text-xs" data-testid="proposal-error">{proposal.error}</p>
  {/if}
  {#if inline}
    {#if payload.reason}
      <p class="text-sm whitespace-pre-wrap" data-testid="proposal-reason">{payload.reason}</p>
    {/if}
    {#if actAsOwner}
      {#if tokens.length > 1}
        <div class="w-64" data-testid="proposal-token">
          <Select
            size="small"
            title="Which of your {forge} tokens"
            options={tokens.map((token) => ({ value: token.id, label: `${token.login} (${token.name})` }))}
            bind:value={credential}
          />
        </div>
      {/if}
      <p class="text-muted text-xs">
        Approving lets the session act on {payload.repo} as {picked?.login ?? payload.login ?? 'you'}, with your own {forge}
        token: git, {forge}'s API and its proposals there go out in your name. It also gets write access to its branch
        <span class="font-mono">{payload.branch}</span> there.
      </p>
    {:else if grantRequest}
      {#if payload.description}
        <p class="text-muted text-xs" data-testid="proposal-grant-description">{payload.description}</p>
      {/if}
      {#if hostRequest}
        <label class="text-muted flex items-center gap-2 text-xs" data-testid="proposal-host-scope">
          <input type="checkbox" bind:checked={everywhere} />
          For all your sessions, not just this one: listed under Hosts in Settings, and it doesn't run out
        </label>
      {/if}
      {#if payload.expires_at && expiryRequired}
        <p class="text-muted text-xs" data-testid="proposal-grant-expiry">
          Runs out {new Date(payload.expires_at).toLocaleString()}: a Kubernetes grant that writes always does
        </p>
      {:else if payload.expires_at && !everywhere}
        <label class="text-muted flex items-center gap-2 text-xs" data-testid="proposal-grant-expiry">
          <input type="checkbox" bind:checked={forGood} />
          Without the expiry it asked for ({new Date(payload.expires_at).toLocaleString()})
        </label>
      {/if}
      <p class="text-muted text-xs">
        {#if everywhere}
          Approving lets all your sessions reach it at once; you can remove it under Hosts in Settings.
        {:else}
          Approving grants it to the session at once; you can revoke it from its grants list.
        {/if}
      </p>
    {:else}
      <p class="text-muted text-xs">
        Approving lets the session push <span class="font-mono">{payload.branch}</span> to {payload.repo}{payload.login ? ` as your bot ${payload.login}` : ''} and propose pull
        requests from it. Merging stays with you.
      </p>
    {/if}
    {#if error}
      <p class="text-danger text-xs">{error}</p>
    {/if}
    <div class="flex justify-end gap-2">
      <Button size="small" shape="round" color="danger" variant="outline" loading={busy === 'reject'} disabled={busy !== null} onclick={() => decide('reject')}>
        Reject
      </Button>
      <Button size="small" shape="round" color="success" loading={busy === 'approve'} disabled={busy !== null} onclick={() => decide('approve')}>
        {summary.approve}
      </Button>
    </div>
  {/if}
</section>
