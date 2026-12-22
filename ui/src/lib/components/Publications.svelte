<script lang="ts">
  import { Alert, Button, Heading, LoadingSpinner, Text } from '@immich/ui';
  import { onMount } from 'svelte';
  import { api, type Publication } from '#lib/api.ts';
  import { bytes } from '#lib/format.ts';
  import { sessions } from '#lib/sessions.svelte.ts';
  import { Copier, publishCopy } from '#lib/copy.svelte.ts';
  import { publicLink } from '#lib/shown.ts';

  /** The files the user published at public links (ADR 34, 2026-12-21): live ones to copy or revoke, revoked ones after. */
  let publications = $state<Publication[] | null>(null);
  let loadError = $state<string | null>(null);
  let actionError = $state<string | null>(null);
  const copier = new Copier();

  const sessionTitle = (id: string) => sessions.list.find((session) => session.id === id)?.title || 'a session';
  const errorText = (e: unknown) => (e instanceof Error ? e.message : String(e));
  const live = $derived(publications?.filter((p) => !p.revoked_at) ?? []);

  async function refresh() {
    try {
      publications = await api.listPublications();
      loadError = null;
    } catch (e) {
      loadError = errorText(e);
    }
  }

  onMount(() => {
    void refresh();
  });

  async function revoke(id: string) {
    actionError = null;
    try {
      await api.revokePublication(id);
      await refresh();
    } catch (e) {
      actionError = errorText(e);
    }
  }

  function copy(publication: Publication) {
    void copier.copy(publicLink(publication), publication.id);
  }
</script>

<section class="flex flex-col gap-3" data-testid="publications" aria-labelledby="publications-title">
  <div class="flex flex-col gap-1">
    <Heading tag="h2" size="tiny" id="publications-title">Published files</Heading>
    <Text color="muted" size="small">
      Files you published at a public link, from a shown file's card or a session's proposal. Anyone with a link opens the
      file as it was published, without signing in. Revoking ends the link for good.
    </Text>
  </div>
  <label class="flex items-center gap-2 text-sm">
    <input
      type="checkbox"
      checked={publishCopy.enabled}
      onchange={(event) => publishCopy.set(event.currentTarget.checked)}
      data-testid="publish-copy-setting"
    />
    Copy the link when I publish
    <span class="text-muted">(in this browser)</span>
  </label>

  {#if loadError}
    <Alert color="danger" size="small" title="Couldn't load your published files">{loadError}</Alert>
  {:else if publications === null}
    <div class="flex py-4"><LoadingSpinner /></div>
  {:else if live.length === 0}
    <Text color="muted" size="small">None.</Text>
  {:else}
    <ul class="border-light-200 divide-light-200 divide-y rounded-xl border text-sm">
      {#each live as publication (publication.id)}
        <li class="flex items-center gap-3 px-3 py-2" data-testid="publication">
          <span class="min-w-0 grow">
            <span class="font-medium">{publication.name}</span>
            <span class="text-muted">({#if publication.site}a site of {publication.files} files, {/if}{bytes(publication.size)})</span>
            from <a class="underline" href="/sessions/{publication.session_id}">{sessionTitle(publication.session_id)}</a>
            <span class="text-muted">
              {#if publication.last_served_at}, last opened {new Date(publication.last_served_at).toLocaleString()}{:else}, not opened yet{/if}
              {#if publication.expires_at}, until {new Date(publication.expires_at).toLocaleString()}{/if}
            </span>
          </span>
          <Button size="small" shape="round" variant="ghost" onclick={() => copy(publication)} data-testid="publication-copy">
            {copier.of(publication.id) === 'copied' ? 'Copied' : copier.of(publication.id) === 'failed' ? "Couldn't copy" : 'Copy link'}
          </Button>
          <Button
            size="small"
            shape="round"
            color="danger"
            variant="outline"
            onclick={() => revoke(publication.id)}
            data-testid="publication-revoke"
          >
            Revoke
          </Button>
        </li>
      {/each}
    </ul>
  {/if}
  {#if actionError}
    <Alert color="danger" size="small">{actionError}</Alert>
  {/if}
</section>
