<script lang="ts">
  import { Alert, Badge, Button, Field, Heading, IconButton, Input, Select, Text, modalManager, toastManager } from '@immich/ui';
  import { mdiPencilOutline, mdiPlus, mdiTrashCanOutline } from '@mdi/js';
  import { api, type Credential, type Definition, type OfferedServer } from '#lib/api.ts';
  import { opensForAdding } from '#lib/forms.ts';

  /** The user's `token` credentials, which a definition can attach to its requests; `version` changes when they do, which
   * can detach one from a definition (deleting a token does). */
  let { tokens, version }: { tokens: Credential[]; version: number } = $props();

  /** What the form is for: a new definition, changing one, or adding a server a source offers. Only one is open. */
  type Form = { kind: 'new' } | { kind: 'edit'; definition: Definition } | { kind: 'offered'; server: OfferedServer };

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

  /** A sourced definition's URL is its source's, so the form only asks for one for a definition of the user's own. */
  const asksUrl = $derived(form?.kind === 'new' || (form?.kind === 'edit' && !form.definition.source));
  const complete = $derived(
    (form?.kind === 'edit' || name.trim() !== '') && description.trim() !== '' && (!asksUrl || url.trim() !== ''),
  );
  const credentialOptions = $derived([
    { value: NONE, label: 'None' },
    ...tokens.map((token) => ({ value: token.id, label: token.name })),
  ]);
  const credentialName = (id: string) => tokens.find((token) => token.id === id)?.name ?? 'a credential that no longer exists';
  const errorMessage = (e: unknown) => (e instanceof Error ? e.message : String(e));
  /** The definitions that follow an offered server, so its entry can say it's added already. */
  const addedAs = (server: OfferedServer) =>
    (definitions ?? []).filter((definition) => definition.source?.reference === server.reference).map((d) => d.name);
  /** An object's name as a definition's: lowercase letters, digits and dashes, starting with a letter, up to 32. */
  const suggestedName = (server: OfferedServer) =>
    server.name
      .toLowerCase()
      .replace(/[^a-z0-9-]+/g, '-')
      .replace(/^[^a-z]+/, '')
      .slice(0, 32)
      .replace(/-+$/, '');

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

  function reset() {
    form = null;
    error = null;
    name = '';
    description = '';
    url = '';
    credential = NONE;
  }

  function open(next: Form) {
    reset();
    form = next;
    if (next.kind === 'edit') {
      description = next.definition.description;
      url = next.definition.mcp_url;
      credential = next.definition.credential_id ?? NONE;
    } else if (next.kind === 'offered') {
      name = suggestedName(next.server);
    }
  }

  async function save(event: SubmitEvent) {
    event.preventDefault();
    if (!form || !complete || saving) return;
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

{#snippet editor(current: Form)}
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

<section class="flex flex-col gap-3" data-testid="capabilities" aria-labelledby="capabilities-title">
  <div class="flex flex-col gap-1">
    <Heading tag="h2" size="tiny" id="capabilities-title">Capabilities</Heading>
    <Text color="muted" size="small">
      Your own MCP servers, e.g. your logs or metrics. A session gets one when you grant it by its name from the session's
      Grants; sloppod serves it to the session, so its token never enters the pod.
    </Text>
  </div>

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
              {#if definition.credential_id}
                <span class="text-muted truncate text-xs">Token: {credentialName(definition.credential_id)}</span>
              {/if}
            </div>
            <div class="flex gap-1">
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
  {:else if offered.length > 0}
    <div class="flex flex-col gap-3 pt-2" data-testid="offered-servers">
      <div class="flex flex-col gap-1">
        <Heading tag="h3" size="tiny">Offered servers</Heading>
        <Text color="muted" size="small">
          MCP servers run in the cluster, offered to everyone. Add one to make it a capability of your own; it follows the
          server wherever it moves.
        </Text>
      </div>
      <ul class="border-light-200 divide-light-200 divide-y rounded-2xl border">
        {#each offered as server (server.reference)}
          {@const added = addedAs(server)}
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
                {#if added.length > 0}
                  <span class="text-muted truncate text-xs">Added as {added.join(', ')}</span>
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
</section>
