<script lang="ts">
  import { Alert, Button, Field, Input, LoadingSpinner, ModalBody, ModalFooter, Select, Text } from '@immich/ui';
  import Dialog from './Dialog.svelte';
  import RepoPicker from './RepoPicker.svelte';
  import type { TokenChoice } from './StartingCard.svelte';
  import { refreshedToken } from '#lib/repo-tokens.ts';
  import { attribution, namePlaceholder, offeredRepositories, reachedAs, throughApp, tokenChoices, withToken } from '#lib/repos.ts';
  import { mdiSourceRepository } from '@mdi/js';
  import { onMount } from 'svelte';
  import { api, type Session } from '#lib/api.ts';

  let {
    session,
    onAdded,
    onClose,
  }: { session: Session; onAdded: (session: Session, repo: string) => void; onClose: () => void } = $props();

  const APP = 'app';
  /** The body's form, so the footer's Add button submits it (Enter in a field does too). */
  const form = 'add-repository';

  let repos = $state<string[] | null>(null);
  let tokens = $state<TokenChoice[]>([]);
  let actAs = $state(APP);
  let repo = $state<string>();
  let typed = $state('');
  let saving = $state(false);
  let error = $state<string | null>(null);

  const token = $derived(tokens.find((candidate) => candidate.id === actAs));
  const identities = $derived([
    { value: APP, label: 'The GitHub App' },
    ...tokens.map((entry) => ({ value: entry.id, label: entry.label })),
  ]);
  // A repository the session has as the App can be switched to a token, but a token's can't go back to the App: adding
  // it without a credential would leave the grant acting as the person.
  const granted = $derived(
    new Set(
      session.grants
        .filter((grant) => grant.capability === 'repo' && (!token || grant.params.credential === token.id))
        .map((grant) => String(grant.params.repo)),
    ),
  );
  // A token that reaches more repositories than were listed when it was added can be given one that isn't listed.
  const unlisted = $derived(token?.more ?? false);
  const wanted = $derived(unlisted && typed.trim() ? typed.trim() : repo);
  // What the token can push to first, the rest marked (#352); the App's repositories are all its own.
  const available = $derived(
    offeredRepositories(
      (token ? token.repositories : (repos ?? [])).filter((candidate) => !granted.has(candidate)),
      token?.writable,
    ),
  );

  onMount(async () => {
    // Without tokens, or if they can't be listed, the modal offers the App alone.
    api
      .listCredentials()
      .then((credentials) => {
        tokens = tokenChoices(credentials);
      })
      .catch(() => {});
    try {
      repos = throughApp(await api.listRepos());
    } catch (e) {
      repos = [];
      error = e instanceof Error ? e.message : String(e);
    }
  });

  async function add() {
    if (!wanted || saving) return;
    saving = true;
    error = null;
    try {
      onAdded(await api.addSessionRepo(session.id, wanted, token?.id), wanted);
      onClose();
    } catch (e) {
      error = e instanceof Error ? e.message : String(e);
      saving = false;
    }
  }
</script>

<Dialog title="Add repository" icon={mdiSourceRepository} size="small" {onClose}>
  <ModalBody>
    <!-- A form, so Enter in any field adds the repository rather than doing nothing (#371). -->
    <form
      id={form}
      class="flex flex-col gap-3 pb-4"
      data-testid="add-repo"
      onsubmit={(event) => {
        event.preventDefault();
        void add();
      }}
    >
      <Text color="muted" size="small">The session gets write access to its own branch in the repository.</Text>
      {#if tokens.length > 0}
        <Field label="Act as">
          <Select options={identities} bind:value={actAs} onChange={(value) => {
              repo = undefined;
              typed = '';
              // It may reach repositories now that it didn't when it was last read.
              if (value !== APP)
                void refreshedToken(value).then((fresh) => {
                  const before = wanted;
                  tokens = withToken(tokens, fresh);
                  if (!fresh || fresh.id !== actAs || !before) return;
                  // What was picked or typed before stays, in the field that shows it now, if the token still reaches it.
                  const reached = reachedAs(fresh, before);
                  const listed = reached !== null && fresh.repositories.includes(reached);
                  repo = listed ? reached : undefined;
                  typed = reached !== null && !listed ? reached : '';
                });
            }} />
        </Field>
        {#if token}
          <Text color="muted" size="small">{attribution(token)}</Text>
        {/if}
      {/if}
      {#if repos === null}
        <div class="flex justify-center py-4"><LoadingSpinner /></div>
      {:else if available.length === 0 && !error && !unlisted}
        <Text size="small">
          No more repositories available.
          <a href="/settings" class="text-primary underline">Check your {token?.host ? 'Forgejo account' : token ? 'GitHub account' : 'GitHub App'} in settings</a>.
        </Text>
      {:else if available.length > 0}
        <RepoPicker label="Repository" options={available} bind:value={repo} />
      {/if}
      {#if unlisted}
        <Field label={available.length > 0 ? 'Or another repository' : 'Repository'}>
          <Input bind:value={typed} placeholder={token ? namePlaceholder(token) : undefined} autocomplete="off" data-testid="unlisted-repo" />
        </Field>
        <Text color="muted" size="small">This token reaches more repositories than are listed. {token?.host ?? 'GitHub'} decides whether it reaches this one.</Text>
      {/if}
      {#if error}
        <Alert color="danger" size="small">{error}</Alert>
      {/if}
    </form>
  </ModalBody>
  <ModalFooter>
    <div class="flex w-full justify-end gap-2">
      <Button color="secondary" variant="ghost" shape="round" onclick={onClose}>Cancel</Button>
      <Button type="submit" form={form} shape="round" disabled={!wanted} loading={saving}>Add</Button>
    </div>
  </ModalFooter>
</Dialog>
