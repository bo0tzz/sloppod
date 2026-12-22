<script lang="ts">
  import { Alert, Badge, Button, Checkbox, Field, Input, ModalBody, Select, Text, type MenuItems } from '@immich/ui';
  import MenuButton from './MenuButton.svelte';
  import Dialog from './Dialog.svelte';
  import Markdown from './Markdown.svelte';
  import { mdiClockOutline, mdiEyeOutline, mdiShieldKeyOutline, mdiSourceRepository } from '@mdi/js';
  import { onMount, untrack } from 'svelte';
  import {
    api,
    type Credential,
    type Grant,
    type GrantChange,
    type KubeCheck,
    type KubeOffer,
    type KubeParams,
    type NamespaceOffer,
    type NamespaceQuota,
    type Session,
    type WorkGraph,
    type WorkLevel,
  } from '#lib/api.ts';
  import { absoluteTime, clockTime } from '#lib/format.ts';
  import { grantableOffers, type GrantableOffer } from '#lib/offered.ts';

  /** A session's grants, each changeable on its line, and new ones; a repository is added through `onAddRepo`. */
  let {
    session,
    onChange,
    onAddRepo,
    onClose,
  }: { session: Session; onChange: (session: Session) => void; onAddRepo?: () => void; onClose: () => void } = $props();

  /** What can be granted while a session runs; repositories are added on their own. */
  const builtIn = ['model', 'github', 'packages', 'web:read', 'host', 'docs', 'codex', 'work', 'subsessions', 'history'];
  /** The user's own capabilities, offered by name after the built-ins; without them, only the built-ins. */
  let own = $state<string[]>([]);
  /** Servers the cluster offers that need no credential and aren't the user's yet: granting one adds it as theirs. */
  let offers = $state<GrantableOffer[]>([]);
  /** The user's work graphs (ADR 30), for a `work` grant: one per graph. */
  let graphs = $state<WorkGraph[]>([]);
  /** The user's credentials, for the accounts a model grant names (ADR 29). */
  let credentials = $state<Credential[]>([]);
  let credentialsLoaded = $state(false);
  /** What the deployment offers of `kube` (ADR 2); `null` where it doesn't, which leaves it out of the picker. */
  let kubeOffer = $state<KubeOffer | null>(null);
  /** Bumped to check the grant again: after the runtime refused it as changed since its check. */
  let kubeRecheck = $state(0);
  /** Why reading the offer failed (listing a selector's namespaces can), till it's read again. */
  let kubeOfferError = $state<string | null>(null);
  const loadKubeOffer = () =>
    api.getKubeOffer().then(
      (offer) => {
        kubeOffer = offer;
        kubeOfferError = null;
      },
      (e) => (kubeOfferError = e instanceof Error ? e.message : String(e)),
    );
  /** What the deployment offers of `namespace` (ADR 13); `null` where it doesn't, which leaves it out of the picker. */
  let namespaceOffer = $state<NamespaceOffer | null>(null);
  /** For a `namespace` grant: its quota, from the one held or the deployment's default. */
  let quota = $state<NamespaceQuota>({ cpu: '', memory: '', storage: '', pods: '' });
  const heldNamespace = $derived(session.grants.find((grant) => grant.capability === 'namespace'));
  const quotaParts = [
    { key: 'cpu', label: 'CPU' },
    { key: 'memory', label: 'Memory' },
    { key: 'storage', label: 'Storage' },
    { key: 'pods', label: 'Pods' },
  ] as const;
  const resetQuota = () => {
    const from = (heldNamespace?.params.quota as NamespaceQuota | undefined) ?? namespaceOffer?.default;
    if (from) quota = { ...from };
  };
  // Each time `namespace` is chosen, its fields start from the quota held now, or the default.
  $effect(() => {
    if (capability === 'namespace' && namespaceOffer) untrack(resetQuota);
  });
  onMount(() => {
    Promise.all([api.listCapabilities(), api.listOfferedServers().catch(() => [])]).then(
      ([definitions, offered]) => {
        own = definitions.map((definition) => definition.name);
        offers = grantableOffers(offered, definitions);
      },
      () => {},
    );
    void loadKubeOffer();
    api.getNamespaceOffer().then(
      (offer) => (namespaceOffer = offer),
      () => {},
    );
    api.listWorkGraphs().then(
      (listed) => (graphs = listed),
      () => {},
    );
    api.listCredentials().then(
      (listed) => {
        credentials = listed;
        credentialsLoaded = true;
      },
      () => {},
    );
  });
  const ungranted = $derived(
    graphs.filter((g) => !session.grants.some((grant) => grant.capability === 'work' && grant.params.graph === g.id)),
  );
  const levels = [
    { value: 'read', label: 'Read' },
    { value: 'track', label: 'Track' },
    { value: 'plan', label: 'Plan' },
  ];
  let graph = $state<string>();
  /** For a `host` grant: the one host it reaches directly. */
  let host = $state('');
  let level = $state<WorkLevel>('track');
  let capability = $state<string>();
  let lasts = $state('never');
  const grantable = $derived([...builtIn, ...(kubeOffer ? ['kube'] : []), ...(namespaceOffer ? ['namespace'] : []), ...own]);
  const durations: Record<string, number> = { hour: 3600_000, day: 24 * 3600_000, week: 7 * 24 * 3600_000 };
  const runsOut = [
    { value: 'never', label: 'Never' },
    { value: 'hour', label: 'In an hour' },
    { value: 'day', label: 'In a day' },
    { value: 'week', label: 'In a week' },
  ];
  /** The longest a `kube` grant that writes may run at a time (`kube.maxWriteHours`), in milliseconds. */
  const maxWrite = $derived((kubeOffer?.max_write_hours ?? 0) * 3600_000);
  const expiry = (choice: string) =>
    choice === 'max'
      ? new Date(Date.now() + maxWrite).toISOString()
      : choice in durations
        ? new Date(Date.now() + durations[choice]).toISOString()
        : null;

  /** For a `kube` grant: its level, and the namespaces it's in or the whole cluster. */
  let kubeLevel = $state<string>();
  let kubeNamespaces = $state<string[]>([]);
  let kubeCluster = $state(false);
  /** The grant as the runtime checked it, unmade, or why it would refuse it. */
  let kubeCheck = $state<KubeCheck | null>(null);
  let kubeRefusal = $state<string | null>(null);
  const kubeLevels = $derived((kubeOffer?.levels ?? []).filter((l) => !l.unavailable));
  const kubeParams = $derived<KubeParams | null>(
    !kubeLevel
      ? null
      : kubeCluster
        ? { level: kubeLevel, cluster: true }
        : kubeNamespaces.length > 0
          ? { level: kubeLevel, namespaces: kubeNamespaces }
          : null,
  );
  $effect(() => {
    const params = capability === 'kube' ? kubeParams : null;
    void kubeRecheck;
    kubeCheck = null;
    kubeRefusal = null;
    if (!params) return;
    let current = true;
    api.checkKube(params).then(
      (checked) => current && (kubeCheck = checked),
      (e) => current && (kubeRefusal = e instanceof Error ? e.message : String(e)),
    );
    return () => (current = false);
  });
  /** A `kube` grant that writes runs out within `kube.maxWriteHours` (ADR 2), by its check or else by its level. */
  const writesKube = $derived(
    capability === 'kube' && (kubeCheck?.writes ?? kubeLevels.find((l) => l.name === kubeLevel)?.writes ?? true),
  );
  /** When a `kube` grant that writes may run out: never later than `kube.maxWriteHours` from now, by default at that.
   * Until the deployment's offer has loaded, the usual choices but never, which the runtime bounds. */
  const writeChoices = $derived.by(() => {
    if (!kubeOffer) return runsOut.filter((choice) => choice.value !== 'never');
    const hours = kubeOffer.max_write_hours;
    const within = runsOut.filter((choice) => choice.value in durations && durations[choice.value] < maxWrite);
    return [...within, { value: 'max', label: hours === 1 ? 'In an hour' : `In ${hours} hours` }];
  });
  /** When a new grant may run out. */
  const lastsOptions = $derived(writesKube ? writeChoices : runsOut);
  $effect(() => {
    if (!lastsOptions.some((choice) => choice.value === lasts)) lasts = writesKube ? lastsOptions[lastsOptions.length - 1].value : 'never';
  });

  const changeable = $derived(session.phase !== 'stopped' && session.kind === 'work');
  const missing = $derived(
    grantable.filter((capability) =>
      capability === 'work'
        ? ungranted.length > 0
        : capability === 'host' || capability === 'kube' || capability === 'namespace' || !session.grants.some((grant) => grant.capability === capability),
    ),
  );
  /** What the picker offers: the capabilities by name, then the offered servers, by a value no capability's name has. */
  const options = $derived([
    ...missing.map((name) => ({ value: name, label: name })),
    ...offers.map((offer) => ({ value: `offered:${offer.reference}`, label: `${offer.name} (offered)` })),
  ]);
  let busy = $state(false);
  /** Bumped after every change, so the expiry pickers, which only act, show no choice again. */
  let settled = $state(0);
  let error = $state<string | null>(null);

  const narrowable = (grant: Grant) => grant.capability === 'repo' && grant.params.access === 'rw';
  /** A `kube` grant that writes always runs out (ADR 2). */
  const expiryRequired = (grant: Grant) => grant.capability === 'kube' && grant.params.writes !== false;
  /** The changes a grant's menu offers: when it runs out (for a `kube` grant that writes, within its longest), and for a
   * repository that can push, to read only. */
  const changes = (grant: Grant): MenuItems => [
    ...(expiryRequired(grant) ? writeChoices : runsOut)
      .filter((choice) => choice.value !== 'never' || (grant.expires_at && !expiryRequired(grant)))
      .map((choice) => ({
        title: choice.value === 'never' ? 'Never runs out' : `Runs out ${choice.label.toLowerCase()}`,
        icon: mdiClockOutline,
        onAction: () => void change(grant, { expires_at: expiry(choice.value) }),
      })),
    ...(narrowable(grant) ? [{ title: 'Make read only', icon: mdiEyeOutline, onAction: () => void change(grant, { narrow: true }) }] : []),
  ];
  /** What a grant is of, beside its capability: a repository, a graph, a host or where it reaches the Kubernetes API. */
  const target = (grant: Grant) =>
    grant.capability === 'repo'
      ? String(grant.params.repo ?? '')
      : grant.capability === 'work'
        ? String(grant.params.name ?? '')
        : grant.capability === 'host'
          ? String(grant.params.host ?? '')
          : grant.capability === 'namespace'
            ? String(grant.params.namespace ?? '')
            : grant.capability === 'kube'
            ? grant.params.cluster === true && !Array.isArray(grant.params.namespaces)
              ? 'the cluster'
              : ((grant.params.namespaces as string[] | undefined) ?? []).join(', ')
            : '';

  /** The kind of account a model grant names (`capabilities::account_kind`). */
  const accountKinds: Record<string, string> = { model: 'claude', codex: 'chatgpt' };
  /** The accounts a model grant names, in order: the first is the one it uses. */
  const accountsOf = (grant: Grant) =>
    Array.isArray(grant.params.credentials) ? (grant.params.credentials as string[]) : [];
  const accountName = (id: string) => credentials.find((c) => c.id === id)?.name;
  /** Those still there: a change is made of these, since the runtime refuses a deleted one. Until the user's credentials
   * have loaded, every one counts as there. */
  const liveAccounts = (grant: Grant) =>
    accountsOf(grant).filter((id) => !credentialsLoaded || accountName(id) !== undefined);
  /** The user's accounts of the grant's kind that it doesn't name yet. */
  const addable = (grant: Grant) =>
    credentials.filter((c) => c.kind === accountKinds[grant.capability] && !accountsOf(grant).includes(c.id));
  const setAccounts = (grant: Grant, ids: string[]) => change(grant, { credentials: ids });
  const useFirst = (grant: Grant, id: string) => setAccounts(grant, [id, ...liveAccounts(grant).filter((other) => other !== id)]);
  const remove = (grant: Grant, id: string) => setAccounts(grant, liveAccounts(grant).filter((other) => other !== id));

  async function act(call: () => Promise<Session>): Promise<boolean> {
    if (busy) return false;
    busy = true;
    error = null;
    try {
      onChange(await call());
      return true;
    } catch (e) {
      error = e instanceof Error ? e.message : String(e);
      return false;
    } finally {
      busy = false;
      settled++;
    }
  }

  const change = (grant: Grant, change: GrantChange) => act(() => api.changeGrant(session.id, grant.id!, change));
  const revoke = (grant: Grant) => act(() => api.revokeGrant(session.id, grant.id!));
  /** Whether the chosen capability has what it needs: a graph, a host, or a `kube` grant the runtime checked. */
  const ready = $derived(
    !!capability &&
      !(capability === 'work' && !graph) &&
      !(capability === 'host' && !host.trim()) &&
      !(capability === 'kube' && !kubeCheck) &&
      !(capability === 'namespace' && quotaParts.some(({ key }) => !String(quota[key]).trim())),
  );
  async function add() {
    const chosen = capability;
    if (!chosen || !ready) return;
    const offer = offers.find((o) => `offered:${o.reference}` === chosen);
    const name = offer?.name ?? chosen;
    const params =
      chosen === 'work' && graph
        ? { graph, level }
        : chosen === 'host'
          ? { host: host.trim() }
          : chosen === 'namespace'
            ? { quota: Object.fromEntries(quotaParts.map(({ key }) => [key, String(quota[key]).trim()])) }
            : chosen === 'kube' && kubeParams && kubeCheck
            ? { ...kubeParams, checked: kubeCheck.checked }
            : offer
              ? { offered: offer.reference }
              : undefined;
    // The longest a `kube` grant that writes may run is left to the runtime, which bounds it by its own clock.
    const expires = chosen === 'kube' && lasts === 'max' ? undefined : (expiry(lasts) ?? undefined);
    if (!(await act(() => api.grantSession(session.id, name, expires, params)))) {
      if (chosen === 'kube') kubeRecheck++;
    } else {
      if (offer) {
        offers = offers.filter((o) => o !== offer);
        own = [...own, name];
      }
      capability = undefined;
      graph = undefined;
      host = '';
      kubeLevel = undefined;
      kubeNamespaces = [];
      kubeCluster = false;
    }
  }
</script>

{#snippet expiryLine(grant: Grant)}
  {#if grant.expires_at && grant.idle_for}
    <span title={absoluteTime(grant.expires_at)}>Runs out {clockTime(grant.expires_at)} unless used</span>
  {:else if grant.expires_at}
    <span title={absoluteTime(grant.expires_at)}>Runs out {clockTime(grant.expires_at)}</span>
  {:else}
    <span>Doesn't run out</span>
  {/if}
{/snippet}

<Dialog title="Grants" icon={mdiShieldKeyOutline} size="medium" {onClose}>
  <ModalBody>
    <div class="flex flex-col gap-4 pb-4" data-testid="grants">
      <Text color="muted" size="small">What this session can reach and change. Anything else is refused.</Text>
      {#if error}
        <Alert color="danger" size="small">{error}</Alert>
      {/if}
      <ul class="flex flex-col divide-y divide-light-200 rounded-lg border border-light-200">
        {#each session.grants as grant, index (grant.id ?? index)}
          <li class="flex flex-col gap-1 px-3 py-2.5" data-testid="grant-{grant.capability}">
            <div class="flex flex-wrap items-center gap-x-2 gap-y-1">
              <span class="font-mono text-sm font-semibold">{grant.capability}</span>
              {#if target(grant)}<span class="text-sm">{target(grant)}</span>{/if}
              {#if grant.capability === 'repo'}
                <Badge size="tiny" shape="round" color={grant.params.access === 'rw' ? 'primary' : 'secondary'}>
                  {grant.params.access === 'rw' ? 'read and push' : 'read only'}
                </Badge>
              {:else if grant.capability === 'work' && grant.params.level}
                <Badge size="tiny" shape="round" color="secondary">{grant.params.level}</Badge>
              {:else if grant.capability === 'kube' && grant.params.level}
                <Badge size="tiny" shape="round" color={grant.params.writes === false ? 'secondary' : 'primary'}>{grant.params.level}</Badge>
              {/if}
              <span class="text-muted text-xs">{@render expiryLine(grant)}</span>
              {#if changeable && grant.id}
                <div class="ms-auto flex shrink-0 items-center">
                  <Button size="tiny" variant="ghost" color="danger" shape="round" disabled={busy} onclick={() => revoke(grant)}>Revoke</Button>
                  <MenuButton aria-label="Change {grant.capability}" items={changes(grant)} />
                </div>
              {/if}
            </div>
            <!-- The runtime writes it as Markdown, with code in backticks (#292). -->
            <Markdown text={grant.description ?? ''} class="text-muted text-xs" />
            {#if accountKinds[grant.capability]}
              <div class="flex flex-wrap items-center gap-2">
                <ol class="flex flex-wrap items-center gap-1 text-sm" data-testid="grant-accounts">
                  {#each accountsOf(grant) as id, index (id)}
                    {@const live = liveAccounts(grant)}
                    <li
                      class="flex items-center gap-1 rounded-full border border-light-200 py-0.5 ps-2.5 pe-1 {live[0] === id ? 'border-primary/40 bg-primary/5' : ''}"
                      data-testid="grant-account"
                    >
                      {#if live.includes(id)}
                        <span class="text-xs">{accountName(id) ?? ''}</span>
                        {#if live[0] === id}
                          <span class="text-muted text-xs" title="The next is used while it's at its limit">used first</span>
                        {/if}
                      {:else}
                        <Text color="danger" size="tiny">A deleted account</Text>
                      {/if}
                      {#if changeable && grant.id}
                        {#if live.includes(id) && live[0] !== id}
                          <Button size="tiny" variant="ghost" shape="round" disabled={busy} onclick={() => useFirst(grant, id)}>Use first</Button>
                        {/if}
                        <!-- A grant keeps at least one account; a deleted one goes whenever another is left. -->
                        {#if live.filter((other) => other !== id).length > 0}
                          <Button size="tiny" variant="ghost" shape="round" color="secondary" disabled={busy} onclick={() => remove(grant, id)}>
                            Remove
                          </Button>
                        {/if}
                      {/if}
                    </li>
                  {:else}
                    <li data-testid="grant-account-default"><Text color="muted" size="tiny">Your default account</Text></li>
                  {/each}
                </ol>
                {#if changeable && grant.id && addable(grant).length > 0}
                  <div class="w-44">
                    {#key settled}
                      <Field disabled={busy}>
                        <Select
                          size="tiny"
                          options={addable(grant).map((c) => ({ value: c.id, label: c.name }))}
                          placeholder="Add an account"
                          title="Add an account to {grant.capability}"
                          onChange={(value) => void setAccounts(grant, [...liveAccounts(grant), value as string])}
                        />
                      </Field>
                    {/key}
                  </div>
                {/if}
              </div>
            {/if}
          </li>
        {/each}
      </ul>
      {#if changeable && (options.length > 0 || onAddRepo)}
        <div class="flex flex-col gap-2 rounded-lg bg-light-50 p-3" data-testid="add-grant">
          <div class="flex items-center gap-2">
            <Text size="small" class="grow font-semibold">Add a grant</Text>
            {#if onAddRepo}
              <Button size="tiny" shape="round" variant="ghost" leadingIcon={mdiSourceRepository} onclick={onAddRepo}>Add a repository…</Button>
            {/if}
          </div>
          {#if kubeOfferError}
            <div class="flex items-center gap-2" data-testid="kube-offer-error">
              <Text color="danger" size="tiny">Couldn't read what Kubernetes access is offered: {kubeOfferError}</Text>
              <Button size="tiny" variant="ghost" shape="round" onclick={() => void loadKubeOffer()}>Retry</Button>
            </div>
          {/if}
          {#if options.length > 0}
            <div class="flex flex-wrap items-end gap-2">
              <div class="min-w-40 grow">
                <Field label="Grant">
                  <Select size="small" {options} bind:value={capability} placeholder="Capability" />
                </Field>
              </div>
              {#if capability === 'work'}
                <div class="w-40">
                  <Field label="Graph">
                    <Select size="small" options={ungranted.map((g) => ({ value: g.id, label: g.name }))} bind:value={graph} placeholder="Work graph" />
                  </Field>
                </div>
                <div class="w-28">
                  <Field label="Level">
                    <Select size="small" options={levels} bind:value={level} />
                  </Field>
                </div>
              {/if}
              {#if capability === 'host'}
                <div class="w-48">
                  <Field label="Host">
                    <Input size="small" bind:value={host} autocomplete="off" placeholder="git.example.com" class="font-mono" />
                  </Field>
                </div>
              {/if}
              {#if capability === 'kube'}
                <div class="w-36">
                  <Field label="Level">
                    <Select size="small" options={kubeLevels.map((l) => ({ value: l.name, label: l.name }))} bind:value={kubeLevel} placeholder="Level" />
                  </Field>
                </div>
                <fieldset class="flex w-full flex-wrap items-center gap-x-4 gap-y-1 text-sm" data-testid="kube-scope">
                  <legend class="mb-1 text-xs font-medium">Where</legend>
                  {#each kubeOffer?.namespaces ?? [] as ns (ns)}
                    <label class="flex items-center gap-1.5 font-mono">
                      <Checkbox
                        size="tiny"
                        aria-label={ns}
                        disabled={kubeCluster}
                        checked={kubeNamespaces.includes(ns)}
                        onCheckedChange={(on) => (kubeNamespaces = on ? [...kubeNamespaces, ns] : kubeNamespaces.filter((n) => n !== ns))}
                      />
                      {ns}
                    </label>
                  {:else}
                    {#if !kubeOffer?.cluster}<Text color="muted" size="tiny">No namespace can be granted now.</Text>{/if}
                  {/each}
                  {#if kubeOffer?.cluster}
                    <label class="flex items-center gap-1.5">
                      <Checkbox size="tiny" aria-label="The whole cluster" bind:checked={kubeCluster} />
                      The whole cluster
                    </label>
                  {/if}
                </fieldset>
                {#if kubeRefusal}
                  <Alert color="danger" size="small" class="w-full">{kubeRefusal}</Alert>
                {:else if kubeCheck}
                  <div class="flex w-full flex-col gap-1.5" data-testid="kube-check">
                    <Markdown text={kubeCheck.description} class="text-muted text-xs" />
                    {#if kubeCheck.warnings.length > 0}
                      <Alert color="warning" size="small" title="Beware: it">
                        <ul class="list-disc ps-4">
                          {#each kubeCheck.warnings as warning, index (index)}<li>{warning}</li>{/each}
                        </ul>
                      </Alert>
                    {:else if kubeCheck.sensitive}
                      <Alert color="warning" size="small">It reaches into a namespace sloppod or the servers it runs work in.</Alert>
                    {/if}
                    {#if kubeCheck.writes}
                      <Text size="tiny" color="muted">
                        It writes, so it runs out within {kubeOffer?.max_write_hours} hours; you can extend it from its line here.
                      </Text>
                    {/if}
                  </div>
                {/if}
              {/if}
              {#if capability === 'namespace' && namespaceOffer}
                {#each quotaParts as part (part.key)}
                  <div class="w-24">
                    <Field label={part.label}>
                      <Input size="small" bind:value={quota[part.key]} autocomplete="off" class="font-mono" />
                    </Field>
                  </div>
                {/each}
                <Text size="tiny" color="muted" class="w-full" data-testid="namespace-quota">
                  {heldNamespace
                    ? `It has ${heldNamespace.params.namespace} already: granting it again changes its quota in place.`
                    : 'A namespace of its own for workloads such as a throwaway database, with this quota in all.'}
                  At most {namespaceOffer.max.cpu} CPU, {namespaceOffer.max.memory} of memory, {namespaceOffer.max.storage} of storage and
                  {namespaceOffer.max.pods} pods.
                </Text>
              {/if}
              <div class="w-36">
                <Field label="Runs out">
                  <Select size="small" options={lastsOptions} bind:value={lasts} />
                </Field>
              </div>
              <Button size="small" shape="round" disabled={!ready || busy} onclick={add}>Grant</Button>
            </div>
          {/if}
        </div>
      {/if}
    </div>
  </ModalBody>
</Dialog>
