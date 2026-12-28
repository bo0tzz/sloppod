<script lang="ts">
  import {
    Alert,
    Badge,
    Button,
    Field,
    Heading,
    IconButton,
    Input,
    PasswordInput,
    Text,
    Textarea,
    modalManager,
    toastManager,
  } from '@immich/ui';
  import { mdiPlus, mdiTrashCanOutline } from '@mdi/js';
  import { api, ApiError, type Credential, type ForgejoConfig, type GitHubUserConfig } from '#lib/api.ts';
  import { absoluteTime, timeAgo } from '#lib/format.ts';
  import { opensForAdding } from '#lib/forms.ts';
  import { tokenExpiry, type CredentialField, type CredentialKindSpec } from '#lib/presentation.ts';
  import { quotas } from '#lib/quotas.svelte.ts';
  import { offeredRepositories, typedNames } from '#lib/repos.ts';
  import { onMount } from 'svelte';
  import BankedResets from './BankedResets.svelte';
  import UseReset from './UseReset.svelte';

  let {
    spec,
    credentials,
    onChanged,
  }: { spec: CredentialKindSpec; credentials: Credential[]; onChanged: () => Promise<void> } = $props();

  // The resets an inference account holds show by it, as they do with its limits.
  onMount(() => (spec.kind === 'claude' || spec.kind === 'chatgpt' ? quotas.subscribe() : undefined));
  const quotaOf = (credential: Credential) => quotas.list.find((quota) => quota.credential_id === credential.id);
  const bankedOf = (credential: Credential) => quotaOf(credential)?.banked_resets;

  let adding = $state(false);
  let saving = $state(false);
  let error = $state<string | null>(null);
  let name = $state('');
  let config = $state<Record<string, string>>({});
  let secret = $state('');

  const complete = $derived(
    name.trim() !== '' && secret.trim() !== '' && spec.fields.every((field) => field.optional || (config[field.key] ?? '').trim() !== ''),
  );

  /** Where to make the secret, once what's filled in says. */
  const secretLink = $derived(spec.secret.link?.(config) ?? null);

  const fieldLabel = (key: string) => spec.fields.find((field) => field.key === key)?.label ?? key;

  function reset() {
    adding = false;
    error = null;
    name = '';
    config = {};
    secret = '';
  }

  function errorMessage(e: unknown) {
    return e instanceof Error ? e.message : String(e);
  }

  async function save(event: SubmitEvent) {
    event.preventDefault();
    if (!complete || saving) return;
    saving = true;
    error = null;
    try {
      const given: Record<string, string | string[]> = {};
      for (const field of [...spec.fields, ...(spec.details?.fields ?? [])]) {
        const value = (config[field.key] ?? '').trim();
        if (value) given[field.key] = field.list ? typedNames(value) : value;
      }
      await api.createCredential({ kind: spec.kind, name: name.trim(), config: given, secret: secret.trim() });
      toastManager.success(`Added ${name.trim()}`);
      reset();
      await onChanged();
    } catch (e) {
      error = errorMessage(e);
    } finally {
      saving = false;
    }
  }

  async function makeDefault(credential: Credential) {
    try {
      await api.makeDefaultCredential(credential.id);
      await onChanged();
    } catch (e) {
      toastManager.danger({ title: "Couldn't change the default", description: errorMessage(e) });
    }
  }

  let refreshing = $state<string | null>(null);
  /** A Forgejo token limited to repositories the user named, being read again: those it's for now, one a line. */
  let refreshingFor = $state<string | null>(null);
  let refreshRepositories = $state('');
  let refreshError = $state<string | null>(null);

  function closeRefresh() {
    refreshingFor = null;
    refreshRepositories = '';
    refreshError = null;
  }

  /** Reads a token's repositories again, as its forge has them now; one limited to named repositories, for those the
   * user names now, at first the ones they named before. */
  async function refresh(credential: Credential) {
    const { listed, repositories } = credential.config as Partial<ForgejoConfig>;
    if (spec.kind === 'forgejo' && listed && refreshingFor !== credential.id) {
      closeRefresh();
      refreshingFor = credential.id;
      refreshRepositories = (repositories ?? []).join('\n');
      return;
    }
    refreshing = credential.id;
    refreshError = null;
    try {
      await api.refreshCredential(credential.id, refreshingFor === credential.id ? typedNames(refreshRepositories) : undefined);
      closeRefresh();
      await onChanged();
    } catch (e) {
      if (refreshingFor === credential.id) refreshError = errorMessage(e);
      else toastManager.danger({ title: `Couldn't refresh ${credential.name}`, description: errorMessage(e) });
    } finally {
      refreshing = null;
    }
  }

  let webhookFor = $state<string | null>(null);
  let webhookSecret = $state('');
  let webhookError = $state<string | null>(null);
  const webhookUrl = $derived(`${location.origin}/webhooks/${spec.kind === 'forgejo' ? 'forgejo' : 'github'}`);
  /** Whose deliveries a credential's webhook secret is for: a GitHub App's, or a Forgejo's repositories'. */
  const takesWebhook = $derived(spec.kind === 'github-app' || spec.kind === 'forgejo');

  function closeWebhook() {
    webhookFor = null;
    webhookSecret = '';
    webhookError = null;
  }

  async function setWebhook(credential: Credential, secret: string | null) {
    if (secret !== null && secret.trim() === '') return;
    webhookError = null;
    try {
      await api.setWebhookSecret(credential.id, secret === null ? null : secret.trim());
      toastManager.success(secret === null ? 'Webhook secret cleared' : 'Webhook secret set');
      closeWebhook();
      await onChanged();
    } catch (e) {
      webhookError = errorMessage(e);
    }
  }

  /** Every kind takes a new secret in place but an MCP sign-in, which is renewed by signing in to its server again. */
  const replaceable = $derived(spec.kind !== 'oauth');
  let replacingFor = $state<string | null>(null);
  let newSecret = $state('');
  /** For a Forgejo's token: the repositories the new one is limited to, at first those the user named before. */
  let newRepositories = $state('');
  let replaceError = $state<string | null>(null);
  let replacing = $state(false);
  /**
   * Why the runtime wants the owner to confirm a new secret (a ChatGPT login for another account), with the secret it was
   * about: offered only while the field still holds that one.
   */
  let otherAccountFor = $state<{ why: string; secret: string } | null>(null);
  const otherAccount = $derived(otherAccountFor && otherAccountFor.secret === newSecret.trim() ? otherAccountFor.why : null);

  function closeReplace() {
    replacingFor = null;
    newSecret = '';
    newRepositories = '';
    replaceError = null;
    otherAccountFor = null;
  }

  function openReplace(credential: Credential) {
    closeReplace();
    replacingFor = credential.id;
    const { listed, repositories } = credential.config as Partial<ForgejoConfig>;
    if (spec.kind === 'forgejo' && listed) newRepositories = (repositories ?? []).join('\n');
  }

  /** Gives the credential a new secret in place, so the sessions and grants naming it keep it. */
  async function replaceSecret(credential: Credential, otherAccountToo = false) {
    const secret = newSecret.trim();
    if (secret === '' || replacing) return;
    replacing = true;
    replaceError = null;
    otherAccountFor = null;
    try {
      await api.replaceCredentialSecret(
        credential.id,
        secret,
        otherAccountToo,
        spec.kind === 'forgejo' ? typedNames(newRepositories) : undefined,
      );
      toastManager.success(`Replaced ${credential.name}'s ${spec.secret.label.toLowerCase()}`);
      closeReplace();
      await onChanged();
    } catch (e) {
      if (e instanceof ApiError && e.status === 409) otherAccountFor = { why: e.message, secret };
      else replaceError = errorMessage(e);
    } finally {
      replacing = false;
    }
  }

  /** The dashboard's link to a refused credential (`?replace={id}`) opens its form, once its row is here. */
  let linkOpened = false;
  $effect(() => {
    if (linkOpened) return;
    const wanted = new URLSearchParams(location.search).get('replace');
    const credential = credentials.find((candidate) => candidate.id === wanted);
    if (credential) {
      linkOpened = true;
      openReplace(credential);
    }
  });

  async function remove(credential: Credential) {
    const confirmed = await modalManager.showDialog({
      title: `Delete ${credential.name}?`,
      prompt: spec.deletion ?? `New sessions can no longer use this ${spec.noun}. Its secret is deleted with it.`,
      confirmText: 'Delete',
      icon: mdiTrashCanOutline,
    });
    if (!confirmed) return;
    try {
      await api.deleteCredential(credential.id);
      await onChanged();
    } catch (e) {
      toastManager.danger({ title: `Couldn't delete ${credential.name}`, description: errorMessage(e) });
    }
  }
</script>

<section class="flex flex-col gap-3" data-testid="credentials-{spec.kind}" aria-labelledby="credentials-{spec.kind}-title">
  <div class="flex flex-col gap-1">
    <Heading tag="h2" size="tiny" id="credentials-{spec.kind}-title">{spec.title}</Heading>
    <Text color="muted" size="small">{spec.description}</Text>
  </div>

  {#if credentials.length > 0}
    <ul class="border-light-200 divide-light-200 divide-y rounded-2xl border">
      {#each credentials as credential (credential.id)}
        <li
          class="flex scroll-mt-4 flex-wrap items-center gap-x-3 gap-y-2 px-4 py-3"
          id="credential-{credential.id}"
          data-testid="credential"
          data-rejected={credential.rejected ? 'true' : undefined}
        >
          <div class="flex min-w-0 grow flex-col gap-0.5">
            <div class="flex items-center gap-2">
              <span class="truncate font-medium">{credential.name}</span>
              {#if credential.default}
                <Badge size="tiny" shape="round" color="primary" data-testid="default-badge">Default</Badge>
              {/if}
              {#if credential.rejected}
                <Badge size="tiny" shape="round" color="danger" data-testid="rejected-badge">Refused</Badge>
              {/if}
            </div>
            {#if bankedOf(credential)}
              <div class="text-xs"><BankedResets banked={bankedOf(credential)!} /></div>
            {/if}
            {#if spec.kind === 'chatgpt'}
              <!-- Kept whether or not it holds any: what a use came to stays shown once its last reset is spent. -->
              <UseReset credentialId={credential.id} quota={quotaOf(credential)} />
            {/if}
            {#if credential.rejected}
              <span class="text-danger text-xs" data-testid="credential-rejected" title={absoluteTime(credential.rejected.at)}>
                Refused by its provider since {absoluteTime(credential.rejected.at)}: {credential.rejected.reason}. Sign in again and replace its
                {spec.secret.label.toLowerCase()}.
              </span>
            {/if}
            {#if spec.kind === 'github-user'}
              {@const token = credential.config as GitHubUserConfig}
              {@const expiry = tokenExpiry(token.expires_at)}
              <span class="text-muted truncate text-xs">Account: <span class="font-mono">{token.login}</span></span>
              <span
                class="truncate text-xs {expiry.level === 'ok' ? 'text-muted' : expiry.level === 'soon' ? 'text-warning-700' : 'text-danger'}"
                title={token.expires_at ? absoluteTime(token.expires_at) : undefined}
                data-testid="token-expiry"
                data-level={expiry.level}>{expiry.text}{expiry.level === 'ok' ? '' : '; make a new token and replace this one'}</span
              >
              <span class="text-muted truncate text-xs" title={token.repositories.join('\n')} data-testid="token-repositories">
                Reaches {token.repositories.length}{token.more_repositories ? '+' : ''}
                {token.repositories.length === 1 ? 'repository' : 'repositories'}
              </span>
            {:else if spec.kind === 'forgejo'}
              {@const token = credential.config as ForgejoConfig}
              <span class="text-muted truncate text-xs" data-testid="token-account">
                {token.account === 'bot' ? "A bot's account" : 'Your own account'}: <span class="font-mono">{token.login}</span> on
                <span class="font-mono">{token.host}</span>
              </span>
              <span
                class="text-muted truncate text-xs"
                title={offeredRepositories(token.repositories, token.writable).map((repo) => repo.label ?? repo.value).join('\n')}
                data-testid="token-repositories"
              >
                Reaches {token.repositories.length}{token.more_repositories ? '+' : ''}
                {token.repositories.length === 1 && !token.more_repositories ? 'repository' : 'repositories'}{#if token.writable}, can push to {token.writable.length}{/if}
              </span>
              {#if token.checked_at}
                <span class="text-muted truncate text-xs" title={absoluteTime(token.checked_at)} data-testid="token-checked">
                  Checked {timeAgo(token.checked_at)}
                </span>
              {/if}
              <span class="text-muted truncate text-xs" data-testid="webhook-status">
                {token.webhook ? 'Webhook secret set' : `No webhook: ${token.host} is polled`}
              </span>
            {:else if spec.kind === 'github-app'}
              <span class="text-muted truncate text-xs">{fieldLabel('app_id')}: <span class="font-mono">{credential.config.app_id}</span></span>
              <span class="text-muted truncate text-xs" data-testid="webhook-status">
                {credential.config.webhook ? 'Webhook secret set' : 'No webhook: GitHub is polled'}
              </span>
            {:else}
              {#each Object.entries(credential.config) as [key, value] (key)}
                <span class="text-muted truncate text-xs">{fieldLabel(key)}: <span class="font-mono">{value}</span></span>
              {/each}
            {/if}
          </div>
          <div class="flex items-center gap-1">
            {#if replaceable}
              <Button
                size="small"
                shape="round"
                variant={credential.rejected ? 'filled' : 'ghost'}
                color={credential.rejected ? 'primary' : 'secondary'}
                disabled={replacing}
                onclick={() => openReplace(credential)}
              >
                Replace {spec.secret.label.toLowerCase()}
              </Button>
            {/if}
            {#if takesWebhook}
              <Button size="small" shape="round" variant="ghost" color="secondary" onclick={() => (webhookFor = credential.id)}>
                {credential.config.webhook ? 'Change webhook secret' : 'Set webhook secret'}
              </Button>
            {/if}
            {#if spec.kind === 'github-user' || spec.kind === 'forgejo'}
              <Button
                size="small"
                shape="round"
                variant="ghost"
                color="secondary"
                loading={refreshing === credential.id}
                onclick={() => refresh(credential)}
              >
                Refresh repositories
              </Button>
            {/if}
            {#if !credential.default}
              <Button size="small" shape="round" variant="outline" color="secondary" onclick={() => makeDefault(credential)}>
                Make default
              </Button>
            {/if}
            <IconButton
              icon={mdiTrashCanOutline}
              aria-label="Delete {credential.name}"
              color="danger"
              variant="ghost"
              shape="round"
              size="small"
              onclick={() => remove(credential)}
            />
          </div>
          {#if replacingFor === credential.id}
            <form
              class="border-light-200 bg-light-50 flex w-full flex-col gap-3 rounded-2xl border p-4"
              data-testid="replace-secret-form"
              onsubmit={(event) => {
                event.preventDefault();
                replaceSecret(credential);
              }}
            >
              <Field
                label="New {spec.secret.label.toLowerCase()}"
                description="Replaces {credential.name}'s in place: the sessions and grants that name it keep it. {spec.secret.description ?? ''}"
              >
                {#if spec.secret.multiline}
                  <Textarea bind:value={newSecret} rows={6} class="font-mono text-xs" placeholder={spec.secret.placeholder} spellcheck="false" />
                {:else}
                  <PasswordInput bind:value={newSecret} autocomplete="off" />
                {/if}
              </Field>
              {#if spec.kind === 'forgejo'}
                <Field
                  label="Repositories"
                  description="For a token limited to chosen repositories: the ones it was made for, one a line. Leave it empty for any other token."
                >
                  <Textarea bind:value={newRepositories} rows={3} class="font-mono text-xs" placeholder="owner/name" spellcheck="false" />
                </Field>
              {/if}
              {#if replaceError}
                <Alert color="danger" size="small">{replaceError}</Alert>
              {/if}
              {#if otherAccount}
                <div data-testid="replace-other-account">
                  <Alert color="warning" size="small">
                    <span class="flex flex-col items-start gap-2">
                      <span>{otherAccount}.</span>
                      <Button size="small" shape="round" color="warning" loading={replacing} onclick={() => replaceSecret(credential, true)}>
                        Replace it anyway
                      </Button>
                    </span>
                  </Alert>
                </div>
              {/if}
              <div class="flex justify-end gap-2">
                <Button variant="ghost" color="secondary" shape="round" onclick={closeReplace}>Cancel</Button>
                <Button type="submit" shape="round" loading={replacing} disabled={newSecret.trim() === ''}>Save</Button>
              </div>
            </form>
          {/if}
          {#if refreshingFor === credential.id}
            <form
              class="border-light-200 bg-light-50 flex w-full flex-col gap-3 rounded-2xl border p-4"
              data-testid="refresh-form"
              onsubmit={(event) => {
                event.preventDefault();
                refresh(credential);
              }}
            >
              <Field
                label="Repositories"
                description="The token was made for chosen repositories, which it can't list: the ones it's for now, one a line. Each is checked with it."
              >
                <Textarea bind:value={refreshRepositories} rows={3} class="font-mono text-xs" placeholder="owner/name" spellcheck="false" />
              </Field>
              {#if refreshError}
                <Alert color="danger" size="small">{refreshError}</Alert>
              {/if}
              <div class="flex justify-end gap-2">
                <Button variant="ghost" color="secondary" shape="round" onclick={closeRefresh}>Cancel</Button>
                <Button type="submit" shape="round" loading={refreshing === credential.id} disabled={refreshRepositories.trim() === ''}>Refresh</Button>
              </div>
            </form>
          {/if}
          {#if webhookFor === credential.id}
            <form
              class="border-light-200 bg-light-50 flex w-full flex-col gap-3 rounded-2xl border p-4"
              data-testid="webhook-form"
              onsubmit={(event) => {
                event.preventDefault();
                setWebhook(credential, webhookSecret);
              }}
            >
              <Field
                label="Webhook secret"
                description={spec.kind === 'forgejo'
                  ? `The secret set on the webhooks of this Forgejo's repositories or organizations, whose URL is ${webhookUrl} (docs/deploy.md says which events). Its deliveries then tell sloppod when its pull requests change, and sessions can wait on them.`
                  : `The secret set on the app's webhook, whose URL is ${webhookUrl}. GitHub's deliveries then tell sloppod when its pull requests change, and polling slows to a backstop.`}
              >
                <PasswordInput bind:value={webhookSecret} autocomplete="off" />
              </Field>
              {#if webhookError}
                <Alert color="danger" size="small">{webhookError}</Alert>
              {/if}
              <div class="flex justify-end gap-2">
                {#if credential.config.webhook}
                  <Button variant="ghost" color="danger" shape="round" onclick={() => setWebhook(credential, null)}>
                    Clear
                  </Button>
                {/if}
                <Button variant="ghost" color="secondary" shape="round" onclick={closeWebhook}>Cancel</Button>
                <Button type="submit" shape="round" disabled={webhookSecret.trim() === ''}>Save</Button>
              </div>
            </form>
          {/if}
        </li>
      {/each}
    </ul>
  {:else}
    <Text color="muted" size="small" class="border-light-300 rounded-2xl border border-dashed px-4 py-3">{spec.empty}</Text>
  {/if}

  {#if adding}
    <form use:opensForAdding={reset} class="border-light-200 bg-light-50 flex flex-col gap-3 rounded-2xl border p-4" onsubmit={save}>
      <Heading tag="h3" size="tiny">New {spec.noun}</Heading>
      <Field label="Name" required="indicator">
        <Input bind:value={name} autocomplete="off" />
      </Field>
      {#each spec.fields as field (field.key)}
        {@render fieldInput(field)}
      {/each}
      <Field label={spec.secret.label} description={spec.secret.description} required="indicator">
        {#if spec.secret.multiline}
          <Textarea bind:value={secret} rows={6} class="font-mono text-xs" placeholder={spec.secret.placeholder} spellcheck="false" />
        {:else}
          <PasswordInput bind:value={secret} autocomplete="off" />
        {/if}
      </Field>
      {#if secretLink}
        <Text color="muted" size="small" data-testid="secret-link">
          Signed in as that account, make one at
          <a href={secretLink} class="text-primary break-all underline" target="_blank" rel="noopener noreferrer">{secretLink}</a>
        </Text>
      {/if}
      {#if spec.details}
        <div class="border-light-200 flex flex-col gap-3 border-t pt-3" role="group" aria-label={spec.details.title} data-testid="credential-details">
          <div class="flex flex-col gap-1">
            <Text size="small" class="font-medium">{spec.details.title}</Text>
            <Text color="muted" size="small">{spec.details.description}</Text>
          </div>
          {#each spec.details.fields as field (field.key)}
            {@render fieldInput(field)}
          {/each}
        </div>
      {/if}
      <Text color="muted" size="tiny">Secrets are stored by the runtime and never shown again.</Text>
      {#if error}
        <Alert color="danger" size="small">{error}</Alert>
      {/if}
      <div class="flex justify-end gap-2">
        <Button variant="ghost" color="secondary" shape="round" onclick={reset}>Cancel</Button>
        <Button type="submit" shape="round" loading={saving} disabled={!complete}>Save</Button>
      </div>
    </form>
  {:else}
    <div>
      <Button size="small" shape="round" variant="outline" leadingIcon={mdiPlus} onclick={() => (adding = true)}>
        Add {spec.noun}
      </Button>
    </div>
  {/if}
</section>

{#snippet fieldInput(field: CredentialField)}
  {#if field.choices}
    <div class="flex flex-col gap-1" role="radiogroup" aria-label={field.label}>
      <Text size="small" class="font-medium">{field.label} <span class="text-danger" aria-hidden="true">*</span></Text>
      {#each field.choices as choice (choice.value)}
        <label
          class="border-light-200 bg-light flex cursor-pointer items-start gap-2.5 rounded-xl border px-3 py-2 text-sm transition-colors {config[field.key] === choice.value
            ? 'border-primary bg-primary/10'
            : 'hover:bg-light-100'}"
        >
          <input type="radio" name="{spec.kind}-{field.key}" value={choice.value} class="accent-primary mt-0.5 size-4 shrink-0" bind:group={config[field.key]} />
          <span class="flex min-w-0 flex-col">
            <span class="font-medium">{choice.label}</span>
            <span class="text-muted text-xs">{choice.description}</span>
          </span>
        </label>
      {/each}
    </div>
  {:else}
    <Field label={field.label} description={field.description} required={field.optional ? undefined : 'indicator'}>
      {#if field.list}
        <Textarea bind:value={config[field.key]} rows={3} class="font-mono text-xs" placeholder={field.placeholder} spellcheck="false" />
      {:else}
        <Input bind:value={config[field.key]} type={field.type ?? 'text'} placeholder={field.placeholder} autocomplete="off" />
      {/if}
    </Field>
  {/if}
{/snippet}
