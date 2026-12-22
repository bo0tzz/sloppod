<script lang="ts">
  import { Button, modalManager } from '@immich/ui';
  import { mdiLinkOff } from '@mdi/js';
  import { api, type Publication, type Shown, type ShownFile } from '#lib/api.ts';
  import { Copier } from '#lib/copy.svelte.ts';
  import { absoluteTime, timeAgo } from '#lib/format.ts';
  import { clock, expiryText, isLive, publishedHere } from '#lib/publishing.svelte.ts';
  import { isPort, publicLink, shownUrl, type PaneTarget } from '#lib/shown.ts';

  /**
   * The session's live public links (ADR 34), newest first, where the owner finds them again once their cards scrolled
   * away: to open, copy or revoke. One published in this tab is listed before the records are fetched again, and marked
   * for a few minutes. Shown only while there's one.
   */
  let {
    shown,
    shownAsOf,
    onOpen,
    onChanged,
  }: {
    shown: Shown[];
    /** When `shown` was asked for: a publish here before then is in it, or was revoked since. */
    shownAsOf: number;
    /** Opens a file in the pane, on a deployment with previews. */
    onOpen?: (target: PaneTarget) => void;
    /** A link was revoked here: the records are fetched again. */
    onChanged: () => void;
  } = $props();

  const copier = new Copier();
  let error = $state<string | null>(null);

  const rows = $derived.by(() => {
    const files = shown.filter((item): item is ShownFile => !isPort(item) && item.retracted_at === undefined);
    const rows: { file: ShownFile; publication: Publication }[] = [];
    for (const file of files) {
      let publication = file.publication;
      for (const { at, publication: here } of publishedHere.published.values()) {
        if (at <= shownAsOf || here?.shown_id !== file.id) continue;
        if (!publication || here.updated_at > publication.updated_at) publication = here;
      }
      if (publication && !publishedHere.revoked.has(publication.id) && isLive(publication, clock.now)) rows.push({ file, publication });
    }
    return rows.sort((a, b) => b.publication.updated_at.localeCompare(a.publication.updated_at));
  });

  async function revoke(publication: Publication) {
    const confirmed = await modalManager.showDialog({
      title: `Revoke the link to ${publication.name}?`,
      prompt: 'Anyone with the link loses it for good. Publishing the file again makes a new link.',
      confirmText: 'Revoke',
      icon: mdiLinkOff,
    });
    if (!confirmed) return;
    error = null;
    try {
      await api.revokePublication(publication.id);
      publishedHere.revoke(publication.id);
      onChanged();
    } catch (e) {
      error = e instanceof Error ? e.message : String(e);
    }
  }
</script>

{#if rows.length > 0}
  <section class="flex flex-col gap-2 border-t pt-3" aria-label="Published" data-testid="session-publications">
    <h2 class="text-sm font-semibold">Published</h2>
    <ul class="flex flex-col gap-2 text-sm">
      {#each rows as { file, publication } (publication.id)}
        {@const just = publishedHere.isJust(publication.id, clock.now)}
        <li class="flex flex-col gap-1" data-testid="session-publication" data-just={just ? 'true' : 'false'}>
          <div class="flex items-center gap-2">
            {#if onOpen && file.pane}
              <button
                type="button"
                class="text-primary min-w-0 truncate text-left font-medium underline"
                title={file.path}
                onclick={() => onOpen({ kind: 'file', file })}
                data-testid="session-publication-name">{publication.name}</button
              >
            {:else}
              <a
                class="text-primary min-w-0 truncate font-medium underline"
                href={shownUrl(file)}
                target="_blank"
                rel="noreferrer"
                title={file.path}
                data-testid="session-publication-name">{publication.name}</a
              >
            {/if}
            {#if just}
              <span class="bg-primary/10 text-primary shrink-0 rounded-full px-2 text-xs" data-testid="session-publication-just">just published</span>
            {/if}
          </div>
          <span class="text-muted text-xs">
            {#if publication.last_served_at}
              <span title={absoluteTime(publication.last_served_at)}>last opened {timeAgo(publication.last_served_at, clock.now)}</span>
            {:else}
              not opened yet
            {/if}
            {#if publication.expires_at}
              <span title={absoluteTime(publication.expires_at)} data-testid="session-publication-expiry"
                >· {expiryText(publication.expires_at, clock.now)}</span
              >
            {/if}
          </span>
          <div class="flex items-center gap-1">
            {#if publication.url}
              <Button
                size="tiny"
                shape="round"
                variant="ghost"
                onclick={() => void copier.copy(publicLink(publication), publication.id)}
                data-testid="session-publication-copy"
              >
                {copier.of(publication.id) === 'copied' ? 'Copied' : copier.of(publication.id) === 'failed' ? "Couldn't copy" : 'Copy link'}
              </Button>
            {:else}
              <span class="text-muted text-xs" data-testid="session-publication-no-link">Its link couldn't be loaded</span>
            {/if}
            <Button
              size="tiny"
              shape="round"
              variant="ghost"
              color="danger"
              onclick={() => revoke(publication)}
              data-testid="session-publication-revoke">Revoke</Button
            >
          </div>
        </li>
      {/each}
    </ul>
    {#if error}
      <p class="text-danger text-sm" role="alert">{error}</p>
    {/if}
  </section>
{/if}
