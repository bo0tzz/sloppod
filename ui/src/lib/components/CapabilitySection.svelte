<script lang="ts">
  import { Alert, Badge, Button, Field, Heading, IconButton, Input, LoadingSpinner, Select, Text, modalManager, toastManager } from '@immich/ui';
  import { mdiLoginVariant, mdiPencilOutline, mdiPlus, mdiTrashCanOutline } from '@mdi/js';
  import { replaceState } from '$app/navigation';
  import { onMount, tick } from 'svelte';
  import { page } from '$app/state';
  import { api, type Credential, type Definition, type OAuthDiscovery, type OfferedServer } from '#lib/api.ts';
  import { opensForAdding } from '#lib/forms.ts';

  /** The user's `token` credentials, which a definition can attach to its requests, and their `oauth` sign-ins, each to one
   * definition's server (ADR 21); `version` changes when they do, which can detach one from a definition (deleting a
   * token does). `onSignedIn` is called when a sign-in comes back, to load the new credential. */
  let {
    tokens,
    signIns = [],
    version,
    onSignedIn,
  }: { tokens: Credential[]; signIns?: Credential[]; version: number; onSignedIn?: () => void } = $props();

  /** What the form is for: a new definition, changing one, adding a server a source offers, or signing in to a
   * definition's server. Only one is open. */
  type Form =
    | { kind: 'new' }
    | { kind: 'edit'; definition: Definition }
    | { kind: 'offered'; server: OfferedServer }
    | { kind: 'sign-in'; definition: Definition };
  type EditorForm = Exclude<Form, { kind: 'sign-in' }>;

  const NONE = '';
  let definitions = $state<Definition[] | null>(null);
  let offered = $state<OfferedServer[]>([]);
  let loadError = $state<string | null>(null);
  let offeredError = $state<string | null>(null);
  let form = $state<Form | null>(null);
  let saving = $state(false);
  let error = $state<string | null>(null);
  let name = $state('');
  let description = $state('');
  let url = $state('');
  let credential = $state(NONE);
  /** Signing in: what discovery found, and what the user asks for. */
  let discovery = $state<OAuthDiscovery | null>(null);
  let discovering = $state(false);
  let scopes = $state('');
  let ownClient = $state(false);
  let clientId = $state('');
  let clientSecret = $state('');
  /** How the last sign-in came back, when it failed: kept on the page rather than in a toast that goes. */
  let signInFailure = $state<string | null>(null);

  /** A sourced definition's URL is its source's, so the form only asks for one for a definition of the user's own. */
  const asksUrl = $derived(form?.kind === 'new' || (form?.kind === 'edit' && !form.definition.source));
  const complete = $derived(
    (form?.kind === 'edit' || name.trim() !== '') && description.trim() !== '' && (!asksUrl || url.trim() !== ''),
  );
  /** A definition's own sign-in, if it has been signed in to. */
  const signInOf = (definition: Definition) => signIns.find((signIn) => signIn.config.definition === definition.id);
  const issuerOf = (signIn: Credential) => String(signIn.config.issuer ?? '');
  const signedOut = (signIn: Credential) =>
    (signIn.config.signed_out as { at: string; reason: string } | undefined) ?? null;
  const credentialOptions = $derived.by(() => {
    const own = form?.kind === 'edit' ? signInOf(form.definition) : undefined;
    return [
      { value: NONE, label: 'None' },
      ...tokens.map((token) => ({ value: token.id, label: token.name })),
      ...(own ? [{ value: own.id, label: `Its sign-in at ${issuerOf(own)}` }] : []),
    ];
  });
  const credentialName = (id: string) => tokens.find((token) => token.id === id)?.name ?? 'a credential that no longer exists';
  const canSignIn = $derived(!discovering && !!discovery?.issuer && (!ownClient || clientId.trim() !== ''));
  /** How it would sign in, in words. */
  const registrationText: Record<OAuthDiscovery['registration'], string> = {
    cimd: "as sloppod: it reads sloppod's client metadata document, so nothing is registered",
    dcr: 'registering sloppod with it',
    'pre-registered': 'with the client you gave before',
    none: 'with a client you register with it',
  };
  const errorMessage = (e: unknown) => (e instanceof Error ? e.message : String(e));
  /** Offered servers the user hasn't added yet: one they have shows in their list above, following it. */
  const unadded = $derived(
    offered.filter((server) => !(definitions ?? []).some((definition) => definition.source?.reference === server.reference)),
  );

  async function refresh() {
    try {
      definitions = await api.listCapabilities();
      loadError = null;
    } catch (e) {
      loadError = errorMessage(e);
    }
  }

  async function refreshOffered() {
    try {
      offered = await api.listOfferedServers();
      offeredError = null;
    } catch (e) {
      offeredError = errorMessage(e);
    }
  }

  $effect(() => {
    void version;
    void refresh();
  });

  $effect(() => {
    void refreshOffered();
  });

  /** A sign-in comes back to Settings saying how it went (`?oauth=<definition>&result=signed-in`, or `&error=`). Read
   * when this mounts, which is once credentials have loaded, so the router is ready to take them off the URL. */
  onMount(() => {
    const params = page.url.searchParams;
    if (!params.has('oauth')) return;
    const failure = params.get('error');
    if (params.get('result') === 'signed-in') {
      signInFailure = null;
      toastManager.success('Signed in');
      onSignedIn?.();
    } else if (failure) {
      signInFailure = failure;
    }
    // Off the URL, so a reload doesn't say it again; after this tick, once the navigation that brought it is done.
    void tick().then(() => replaceState('/settings', {}));
  });

  function reset() {
    form = null;
    error = null;
    name = '';
    description = '';
    url = '';
    credential = NONE;
    discovery = null;
    discovering = false;
    scopes = '';
    ownClient = false;
    clientId = '';
    clientSecret = '';
  }

  /** Opens the sign-in form for a definition's server, with what discovery finds now. */
  async function openSignIn(definition: Definition) {
    open({ kind: 'sign-in', definition });
    signInFailure = null;
    discovering = true;
    try {
      const found = await api.getOAuth(definition.id);
      if (form?.kind !== 'sign-in' || form.definition.id !== definition.id) return;
      discovery = found;
      scopes = found.scopes.join(' ');
      ownClient = found.registration === 'none';
    } catch (e) {
      error = errorMessage(e);
    } finally {
      discovering = false;
    }
  }

  /** Starts the sign-in: the browser goes to the authorization server, which sends it back to Settings. */
  async function signIn(event: SubmitEvent) {
    event.preventDefault();
    if (form?.kind !== 'sign-in' || !canSignIn || saving) return;
    saving = true;
    error = null;
    const client =
      ownClient && clientId.trim()
        ? {
            client_id: clientId.trim(),
            ...(clientSecret.trim() ? { client_secret: clientSecret.trim() } : {}),
            issuer: discovery?.issuer ?? '',
          }
        : undefined;
    try {
      const { authorize_url } = await api.startOAuth(form.definition.id, {
        scopes: scopes.split(/\s+/).filter(Boolean),
        ...(client ? { client } : {}),
      });
      window.location.assign(authorize_url);
    } catch (e) {
      error = errorMessage(e);
      saving = false;
    }
  }

  function open(next: Form) {
    reset();
    form = next;
    if (next.kind === 'edit') {
      description = next.definition.description;
      url = next.definition.mcp_url;
      credential = next.definition.credential_id ?? NONE;
    } else if (next.kind === 'offered') {
      name = next.server.grant_as ?? '';
    }
  }

  async function save(event: SubmitEvent) {
    event.preventDefault();
    if (!form || form.kind === 'sign-in' || !complete || saving) return;
    saving = true;
    error = null;
    const credentialId = credential === NONE ? undefined : credential;
    try {
      if (form.kind === 'new') {
        await api.createCapability({
          name: name.trim(),
          description: description.trim(),
          mcp_url: url.trim(),
          credential_id: credentialId,
        });
        toastManager.success(`Added ${name.trim()}`);
      } else if (form.kind === 'offered') {
        await api.addOfferedServer({
          reference: form.server.reference,
          name: name.trim(),
          description: description.trim(),
          credential_id: credentialId,
        });
        toastManager.success(`Added ${name.trim()}`);
      } else {
        const { definition } = form;
        await api.updateCapability(definition.id, {
          description: description.trim(),
          ...(definition.source ? {} : { mcp_url: url.trim() }),
          credential_id: credentialId ?? null,
        });
        toastManager.success(`Saved ${definition.name}`);
      }
      reset();
      await refresh();
    } catch (e) {
      error = errorMessage(e);
    } finally {
      saving = false;
    }
  }

  async function remove(definition: Definition) {
    const confirmed = await modalManager.showDialog({
      title: `Delete ${definition.name}?`,
      prompt: 'Sessions that were granted it keep the grant, but it stops working.',
      confirmText: 'Delete',
      icon: mdiTrashCanOutline,
    });
    if (!confirmed) return;
    try {
      await api.deleteCapability(definition.id);
      if (form?.kind === 'edit' && form.definition.id === definition.id) reset();
      await refresh();
    } catch (e) {
      toastManager.danger({ title: `Couldn't delete ${definition.name}`, description: errorMessage(e) });
    }
  }
</script>

{#snippet editor(current: EditorForm)}
  <form use:opensForAdding={reset} class="border-light-200 bg-light-50 flex flex-col gap-3 rounded-2xl border p-4" onsubmit={save}>
    <Heading tag="h3" size="tiny">
      {#if current.kind === 'new'}
        New capability
      {:else if current.kind === 'edit'}
        Edit {current.definition.name}
      {:else}
        Add {current.server.name}
      {/if}
    </Heading>
    {#if current.kind !== 'edit'}
      <Field
        label="Name"
        description="Lowercase letters, digits and dashes, starting with a letter; up to 32. It's what you grant it by."
        required="indicator"
      >
        <Input bind:value={name} autocomplete="off" placeholder="victorialogs" />
      </Field>
    {/if}
    <Field label="Description" description="What it's for; the agent sees it with the grant." required="indicator">
      <Input bind:value={description} autocomplete="off" placeholder="Search the cluster's logs" />
    </Field>
    {#if asksUrl}
      <Field label="MCP server URL" description="An http or https URL, without credentials in it." required="indicator">
        <Input bind:value={url} type="url" autocomplete="off" placeholder="https://logs.example.com/mcp" />
      </Field>
    {/if}
    {#if current.kind === 'offered' && current.server.headers.length > 0}
      <Field
        label="Token"
        description="It takes {current.server.headers.join(', ')} from a Secret sloppod doesn't read: pick a token credential with that header, holding the same value."
        required="indicator"
      >
        <Select options={credentialOptions} bind:value={credential} />
      </Field>
    {:else}
      <Field label="Token" description="One of your token credentials, sent with every request. Add one above.">
        <Select options={credentialOptions} bind:value={credential} />
      </Field>
    {/if}
    {#if error}
      <Alert color="danger" size="small">{error}</Alert>
    {/if}
    <div class="flex justify-end gap-2">
      <Button variant="ghost" color="secondary" shape="round" onclick={reset}>Cancel</Button>
      <Button type="submit" shape="round" loading={saving} disabled={!complete}>Save</Button>
    </div>
  </form>
{/snippet}

{#snippet signInForm(definition: Definition)}
  <form class="border-light-200 bg-light-50 flex flex-col gap-3 rounded-2xl border p-4" onsubmit={signIn} data-testid="sign-in-form">
    <Heading tag="h3" size="tiny">Sign in to {definition.name}</Heading>
    <Text color="muted" size="small">
      For a server that takes only OAuth. sloppod keeps what you sign in with and attaches a fresh token to sessions'
      requests to it, so no token enters a pod.
    </Text>
    {#if discovering}
      <div class="flex justify-center py-2"><LoadingSpinner /></div>
    {:else if discovery}
      {#if discovery.issuer}
        <Text size="small" data-testid="sign-in-issuer">
          At {discovery.issuer}, {registrationText[discovery.registration]}.
        </Text>
      {/if}
      {#if discovery.why}
        <div data-testid="sign-in-why"><Alert color={discovery.issuer ? "warning" : "danger"} size="small">{discovery.why}</Alert></div>
      {/if}
      {#if discovery.issuer}
        <Field label="Scopes" description="What to ask for, separated by spaces. Sessions get what you grant here.">
          <Input bind:value={scopes} autocomplete="off" />
        </Field>
        {#if ownClient}
          <Text color="muted" size="small">
            Register a client with {discovery.issuer}, with the redirect URI <code class="font-mono">{discovery.redirect_uri}</code>,
            and give it here.
          </Text>
          <Field label="Client ID" required="indicator">
            <Input bind:value={clientId} autocomplete="off" />
          </Field>
          <Field label="Client secret" description="Only for a confidential client; it's kept like a credential.">
            <Input bind:value={clientSecret} type="password" autocomplete="off" />
          </Field>
        {:else}
          <div>
            <Button size="tiny" shape="round" variant="ghost" color="secondary" onclick={() => (ownClient = true)}>
              Use a client I registered
            </Button>
          </div>
        {/if}
      {/if}
    {/if}
    {#if error}
      <Alert color="danger" size="small">{error}</Alert>
    {/if}
    <div class="flex justify-end gap-2">
      <Button variant="ghost" color="secondary" shape="round" onclick={reset}>Cancel</Button>
      <Button type="submit" shape="round" loading={saving} disabled={!canSignIn}>Sign in</Button>
    </div>
  </form>
{/snippet}

<div class="flex flex-col gap-3" data-testid="capabilities">
  <Text color="muted" size="small">
    Your own MCP servers, e.g. your logs or metrics. A session gets one when you grant it by its name from the session's
    Grants; sloppod serves it to the session, so its token never enters the pod. One that takes only OAuth, you sign in
    to here, and sloppod keeps that sign-in for it.
  </Text>

  {#if signInFailure}
    <div data-testid="sign-in-failure"><Alert color="danger" size="small" title="Couldn't sign in">{signInFailure}</Alert></div>
  {/if}

  {#if loadError}
    <Alert color="danger" size="small" title="Couldn't load your capabilities">{loadError}</Alert>
  {:else if definitions && definitions.length > 0}
    <ul class="border-light-200 divide-light-200 divide-y rounded-2xl border">
      {#each definitions as definition (definition.id)}
        <li class="flex flex-col gap-3 px-4 py-3" data-testid="capability">
          <div class="flex flex-wrap items-center gap-x-3 gap-y-2">
            <div class="flex min-w-0 grow flex-col gap-0.5">
              <span class="flex items-center gap-2">
                <span class="truncate font-mono text-sm font-medium">{definition.name}</span>
                {#if definition.available === false}
                  <Badge size="tiny" shape="round" color="warning" data-testid="capability-unavailable">Unavailable</Badge>
                {/if}
              </span>
              <span class="text-sm">{definition.description}</span>
              <span class="text-muted truncate font-mono text-xs">{definition.mcp_url}</span>
              {#if definition.source}
                <span class="text-muted truncate text-xs" data-testid="capability-source">
                  Follows {definition.source.kind} {definition.source.object}{definition.available === false
                    ? ": sessions can't reach it until it's available again"
                    : ''}
                </span>
              {/if}
              {#if definition.credential_id && signInOf(definition)?.id === definition.credential_id}
                {@const own = signInOf(definition)!}
                {@const out = signedOut(own)}
                {#if out}
                  <span class="text-warning text-xs" data-testid="capability-signed-out">
                    Signed out: {out.reason}. Sessions can't reach it until you sign in again.
                  </span>
                {:else}
                  <span class="text-muted truncate text-xs" data-testid="capability-signed-in">Signed in at {issuerOf(own)}</span>
                {/if}
              {:else if definition.credential_id}
                <span class="text-muted truncate text-xs">Token: {credentialName(definition.credential_id)}</span>
              {/if}
            </div>
            <div class="flex gap-1">
              <IconButton
                icon={mdiLoginVariant}
                aria-label="Sign in to {definition.name}"
                title="Sign in, for a server that takes only OAuth"
                color="secondary"
                variant="ghost"
                shape="round"
                size="small"
                onclick={() => openSignIn(definition)}
              />
              <IconButton
                icon={mdiPencilOutline}
                aria-label="Edit {definition.name}"
                color="secondary"
                variant="ghost"
                shape="round"
                size="small"
                onclick={() => open({ kind: 'edit', definition })}
              />
              <IconButton
                icon={mdiTrashCanOutline}
                aria-label="Delete {definition.name}"
                color="danger"
                variant="ghost"
                shape="round"
                size="small"
                onclick={() => remove(definition)}
              />
            </div>
          </div>
          {#if form?.kind === 'edit' && form.definition.id === definition.id}
            {@render editor(form)}
          {/if}
          {#if form?.kind === 'sign-in' && form.definition.id === definition.id}
            {@render signInForm(form.definition)}
          {/if}
        </li>
      {/each}
    </ul>
  {:else if definitions}
    <Text color="muted" size="small" class="border-light-300 rounded-2xl border border-dashed px-4 py-3">
      No capability of your own yet.
    </Text>
  {/if}

  {#if form?.kind === 'new'}
    {@render editor(form)}
  {:else}
    <div>
      <Button size="small" shape="round" variant="outline" leadingIcon={mdiPlus} onclick={() => open({ kind: 'new' })}>
        Add capability
      </Button>
    </div>
  {/if}

  {#if offeredError}
    <Alert color="danger" size="small" title="Couldn't load the offered servers">{offeredError}</Alert>
  {:else if unadded.length > 0}
    <div class="flex flex-col gap-3 pt-2" data-testid="offered-servers">
      <div class="flex flex-col gap-1">
        <Heading tag="h3" size="tiny">Offered servers</Heading>
        <Text color="muted" size="small">
          MCP servers run in the cluster, offered to everyone, that you haven't added yet. One that needs no credential
          can be granted to a session as it is, and is added as yours then. Add one here to name or describe it yourself,
          or to give it a credential; it follows the server wherever it moves.
        </Text>
      </div>
      <ul class="border-light-200 divide-light-200 divide-y rounded-2xl border">
        {#each unadded as server (server.reference)}
          <li class="flex flex-col gap-3 px-4 py-3" data-testid="offered-server">
            <div class="flex flex-wrap items-center gap-x-3 gap-y-2">
              <div class="flex min-w-0 grow flex-col gap-0.5">
                <span class="flex items-center gap-2">
                  <span class="truncate font-mono text-sm font-medium">{server.name}</span>
                  {#if !server.available}
                    <Badge size="tiny" shape="round" color="warning">Unavailable</Badge>
                  {/if}
                </span>
                <span class="text-muted truncate text-xs">{server.kind} {server.object}</span>
                {#if server.url}
                  <span class="text-muted truncate font-mono text-xs">{server.url}</span>
                {/if}
                {#if server.headers.length > 0}
                  <span class="text-muted truncate text-xs">Takes {server.headers.join(', ')}</span>
                {/if}
              </div>
              {#if !(form?.kind === 'offered' && form.server.reference === server.reference)}
                <Button
                  size="small"
                  shape="round"
                  variant="outline"
                  leadingIcon={mdiPlus}
                  aria-label="Add {server.name}"
                  onclick={() => open({ kind: 'offered', server })}
                >
                  Add
                </Button>
              {/if}
            </div>
            {#if form?.kind === 'offered' && form.server.reference === server.reference}
              {@render editor(form)}
            {/if}
          </li>
        {/each}
      </ul>
    </div>
  {/if}
</div>
