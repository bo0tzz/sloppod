<script lang="ts">
  import { Alert, Button, Heading, LoadingSpinner, Text } from '@immich/ui';
  import { onMount } from 'svelte';
  import { api, type Publication } from '#lib/api.ts';
  import { absoluteTime, bytes } from '#lib/format.ts';
  import { sessions } from '#lib/sessions.svelte.ts';
  import { clock, endedText, expiryText, isLive, publishedHere } from '#lib/publishing.svelte.ts';
  import { Copier, publishCopy } from '#lib/copy.svelte.ts';
  import { publicLink } from '#lib/shown.ts';

  /** The files the user published at public links (ADR 34, 2026-12-21): live ones to copy or revoke, then the ones
   * revoked or expired, so a link that ended doesn't vanish without a trace. */
  let publications = $state<Publication[] | null>(null);
  let loadError = $state<string | null>(null);
  let actionError = $state<string | null>(null);
  const copier = new Copier();
  const OPENED_SHOWN = 10;

  const sessionTitle = (id: string) => sessions.list.find((session) => session.id === id)?.title || 'a session';
  const errorText = (e: unknown) => (e instanceof Error ? e.message : String(e));
  /** A file opened in an app from its card is published at a link of its own, which isn't a share: listed apart. */
  const links = $derived(publications?.filter((p) => !p.handler) ?? []);
  const live = $derived(links.filter((p) => isLive(p, clock.now)));
  const ended = $derived(links.filter((p) => !isLive(p, clock.now)));
  /** Opened in apps: every one still live (the app hasn't fetched it yet), to revoke, then the latest few that ended. */
  const opened = $derived.by(() => {
    const all = publications?.filter((p) => p.handler) ?? [];
    const live = all.filter((p) => isLive(p, clock.now));
    return [...live, ...all.filter((p) => !isLive(p, clock.now)).slice(0, OPENED_SHOWN)];
  });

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
      // A session view this tab keeps may still hold it as live.
      publishedHere.revoke(id);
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
            </span>
            {#if publication.views_left !== undefined}
              <span class="text-muted" data-testid="publication-views"
                >, {publication.views_left === 1 ? '1 view' : `${publication.views_left} views`} left</span
              >
            {/if}
            {#if publication.expires_at}
              <span class="text-muted" title={absoluteTime(publication.expires_at)} data-testid="publication-expiry"
                >, {expiryText(publication.expires_at, clock.now)}</span
              >
            {/if}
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
  {#if ended.length > 0}
    <Heading tag="h3" size="tiny">Ended</Heading>
    <ul class="border-light-200 divide-light-200 divide-y rounded-xl border text-sm">
      {#each ended as publication (publication.id)}
        {@const at = publication.revoked_at ?? publication.expires_at}
        <li class="text-muted flex items-center gap-3 px-3 py-2" data-testid="publication-ended">
          <span class="min-w-0 grow">
            <span class="font-medium">{publication.name}</span>
            from <a class="underline" href="/sessions/{publication.session_id}">{sessionTitle(publication.session_id)}</a>,
            <span title={at ? absoluteTime(at) : undefined} data-testid="publication-ended-at">{endedText(publication, clock.now)}</span>
          </span>
          <!-- Expired by this browser's clock, not yet revoked: the runtime's clock may not be there yet. -->
          {#if !publication.revoked_at}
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
          {/if}
        </li>
      {/each}
    </ul>
  {/if}
  {#if opened.length > 0}
    <Heading tag="h3" size="tiny">Opened in apps</Heading>
    <Text color="muted" size="small">
      Each time you open a file in an app from its card, it's published at a link of its own for the app to fetch, which
      ends once it's fetched or after a few minutes.
    </Text>
    <ul class="border-light-200 divide-light-200 divide-y rounded-xl border text-sm">
      {#each opened as publication (publication.id)}
        {@const waiting = isLive(publication, clock.now)}
        <li class="text-muted flex items-center gap-3 px-3 py-2" data-testid="publication-opened">
          <span class="min-w-0 grow">
            <span class="font-medium">{publication.name}</span>
            in {publication.handler}, from
            <a class="underline" href="/sessions/{publication.session_id}">{sessionTitle(publication.session_id)}</a>,
            <span title={absoluteTime(publication.created_at)}
              >{waiting ? `waiting for the app, ${expiryText(publication.expires_at, clock.now)}` : endedText(publication, clock.now)}</span
            >
          </span>
          {#if !publication.revoked_at}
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
          {/if}
        </li>
      {/each}
    </ul>
  {/if}
  {#if actionError}
    <Alert color="danger" size="small">{actionError}</Alert>
  {/if}
</section>
