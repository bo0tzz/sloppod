<script lang="ts">
  import { Icon, ModalBody, modalManager } from '@immich/ui';
  import { mdiDownload, mdiEarth, mdiFileOutline, mdiImageOutline, mdiLanConnect, mdiOpenInApp, mdiOpenInNew } from '@mdi/js';
  import { api, ApiError, type OpenHandler, type Publication, type Shown } from '#lib/api.ts';
  import { absoluteTime, bytes, clockTime } from '#lib/format.ts';
  import { clock, expiryText, isLive, publishedHere as published } from '#lib/publishing.svelte.ts';
  import { INLINE_TYPES, isPort, openUrl, plainClick, publicLink, shownUrl, type PaneTarget } from '#lib/shown.ts';
  import { Copier, publishCopy, startCopy, type CopyState } from '#lib/copy.svelte.ts';
  import { openHandlers } from '#lib/handlers.svelte.ts';
  import { accepts, handlerUrl } from '#lib/open-handlers.ts';
  import { viewerFor } from '#lib/viewers.ts';
  import Dialog from './Dialog.svelte';
  import PublishModal from './PublishModal.svelte';
  import PublishedLink from './PublishedLink.svelte';
  import ViewerFrame from './ViewerFrame.svelte';

  /**
   * A file or port the agent showed with `show_user` (ADR 34). A raster image shows inline, from the runtime's route
   * for it, and opens full size on click; any other file is a card with its name, size and type. Both can be
   * downloaded, and with previews on (`onOpen`), open in the pane beside the chat. With previews on, a file a viewer takes
   * (a 3D model, a Markdown document: `#lib/viewers.ts`) also shows in it inline, framed from the files host, and the pane shows it in it
   * too. A port is a card that opens it there.
   * While the session isn't running, or the file is gone from its workspace, what's served of it is the copy kept from the
   * last read, so the card says when that was. A retracted one stays, muted, with the agent's reason, and offers nothing to open.
   * The owner can publish a file at a public link from here, as it is now and for as long as they pick, which copies the
   * link unless they turned that off in Settings, and copy the link of one that's published. A file an "Open in …"
   * handler takes opens in its app from here: that publishes it as it is now at a link of its own, for the app's one
   * fetch, and leaves its public link as it is.
   */
  let { shown, copy = false, onOpen }: { shown: Shown; copy?: boolean; onOpen?: (target: PaneTarget) => void } = $props();

  const port = $derived(isPort(shown) ? shown : null);
  const file = $derived(isPort(shown) ? null : shown);
  const retracted = $derived(shown.retracted_at !== undefined);
  const image = $derived(file !== null && INLINE_TYPES.includes(file.content_type));
  /** A viewer that renders it inline, from the files host: only with previews on. */
  const viewer = $derived(file !== null && onOpen ? viewerFor(file) : null);
  const label = $derived(shown.title ?? (port ? `Port ${port.port}` : file!.name));
  let open = $state(false);
  /** What the image is as of: it's loaded again when the file is read again or the session goes up or down, and an
   * image that failed to load is tried again then. */
  const revision = $derived(file ? `${file.read_at}${copy ? '-copy' : ''}` : '');
  const src = $derived(file ? `${shownUrl(file)}?v=${encodeURIComponent(revision)}` : '');
  let brokenAt = $state<string | null>(null);
  const broken = $derived(brokenAt === revision);
  /** Parked with no copy kept (over 25 MB, or its copy gone): nothing can be opened until the session runs. */
  const liveOnly = $derived(file !== null && copy && !file.kept);
  // Closed for good once there's nothing to show, not reopened when there is again.
  $effect(() => {
    if (retracted || liveOnly) open = false;
  });

  /** What publishing from this card made, until the records are fetched again. */
  let publishedHere = $state<Publication | null>(null);
  /** A link this card found ended when it read the records again, though what it was given still shows it. */
  let endedHere = $state<string | null>(null);
  /** The file's link, the newer of what's fetched and what this card published; one past its expiry has ended, though
   * the sweep hasn't revoked it yet. */
  const publication = $derived.by(() => {
    const here = publishedHere?.shown_id === file?.id ? publishedHere : null;
    const fetched = file?.publication ?? null;
    const newest = here && (!fetched || here.updated_at >= fetched.updated_at) ? here : fetched;
    return newest && newest.id !== endedHere && !published.revoked.has(newest.id) && isLive(newest, clock.now) ? newest : null;
  });
  let publishing = $state(false);
  let publishError = $state<string | null>(null);
  const linkCopier = new Copier();
  /** What publishing from this card just made, and whether its link went to the clipboard by itself. */
  let justPublished = $state<{ id: string; link: string; copied: CopyState } | null>(null);

  /** The shown file's live link as the runtime has it now. */
  async function liveLink(session: string, id: string): Promise<Publication | undefined> {
    const now = (await api.listShown(session)).find((item) => item.id === id);
    return now && !isPort(now) ? now.publication : undefined;
  }

  async function publish() {
    if (!file) return;
    const { session_id: session, id: shownId } = file;
    const confirmed = await modalManager.show(PublishModal, { publication });
    if (!confirmed) return;
    publishing = true;
    publishError = null;
    justPublished = null;
    // Started now, in what's left of the click on Publish, for browsers that count that strictly.
    const copy = publishCopy.enabled ? startCopy() : null;
    // Says the kept link ended, and takes the file's live link, if another, as the runtime has it now.
    const ended = (keep: Publication, live: Publication | undefined) => {
      copy?.give(null);
      endedHere = keep.id;
      if (live && isLive(live) && live.id !== keep.id) publishedHere = live;
      publishError = 'Its link ended meanwhile: publish it again to pick how long a new one lasts.';
    };
    try {
      // Kept, the card reads the link again first, since its record may be stale (revoked, or its expiry changed, in
      // another tab), and the runtime updates only that link, with the expiry it has as it's updated: one that ends
      // after the read gets a 409, and no link is made or extended.
      if (confirmed.keep) {
        const live = await liveLink(session, shownId);
        if (!live || live.id !== confirmed.keep.id || !isLive(live)) {
          ended(confirmed.keep, live);
          return;
        }
        // Its expiry changed since the card loaded (another tab, an approved proposal): the owner confirms the new one.
        if (live.expires_at !== confirmed.keep.expires_at) {
          copy?.give(null);
          publishedHere = live;
          publishError = `Its link's expiry changed meanwhile: it ${expiryText(live.expires_at, Date.now()) ?? "doesn't expire"} now. Publish again to keep that, or pick another.`;
          return;
        }
      }
      try {
        publishedHere = confirmed.keep
          ? await api.republishShown(session, shownId, confirmed.keep.id, confirmed.views)
          : await api.publishShown(session, shownId, confirmed.expiresAt, confirmed.views);
      } catch (error) {
        if (confirmed.keep && error instanceof ApiError && error.status === 409) {
          ended(confirmed.keep, await liveLink(session, shownId).catch(() => undefined));
          return;
        }
        throw error;
      }
      published.publish(publishedHere.id, publishedHere);
      if (!publishedHere.url) {
        copy?.give(null);
        publishError = "Published, but its link couldn't be loaded: find it in Settings, under Published files.";
        return;
      }
      const link = publicLink(publishedHere);
      copy?.give(link);
      justPublished = { id: publishedHere.id, link, copied: copy ? await copy.outcome : 'idle' };
    } catch (error) {
      copy?.give(null);
      publishError = error instanceof Error ? error.message : String(error);
    } finally {
      publishing = false;
    }
  }

  $effect(() => {
    if (file && !retracted) void openHandlers.load();
  });
  const handlers = $derived(file && !retracted ? openHandlers.list.filter((h) => accepts(h, file)) : []);
  let openingIn = $state<string | null>(null);
  /** The handler last opened from here, whose hint stays under the buttons: the browser can't tell whether its app is installed. */
  let openedIn = $state<{ handler: OpenHandler; url: string } | null>(null);
  let openError = $state<string | null>(null);

  async function openIn(handler: OpenHandler) {
    if (!file) return;
    openingIn = handler.id;
    openError = null;
    openedIn = null;
    // A web app opens in a tab of its own, which has to be opened in the click itself; an app's own scheme is handed
    // to the app from this tab, which stays.
    const web = handler.template.toLowerCase().startsWith('https:');
    const tab = web ? window.open('', '_blank') : null;
    try {
      const publication = await api.openShown(file.session_id, file.id, handler.id);
      if (!publication.url) throw new Error("its link couldn't be loaded");
      const url = handlerUrl(handler.template, publicLink(publication));
      if (tab) {
        tab.opener = null;
        tab.location.href = url;
      } else if (web) {
        window.open(url, '_blank', 'noopener');
      } else {
        window.location.href = url;
      }
      openedIn = { handler, url };
    } catch (error) {
      tab?.close();
      openError = `Couldn't open it in ${handler.name}: ${error instanceof Error ? error.message : String(error)}`;
    } finally {
      openingIn = null;
    }
  }

  /**
   * Whether a link may be copied. A limited one may have used its last view since this card read it, which nothing
   * tells the card, so it's read again first: one that ended is dropped, and one that can't be read stays, to try again.
   */
  async function stillLive(shown: Publication): Promise<boolean> {
    publishError = null;
    if (shown.views_left === undefined || !file) return true;
    let live: Publication | undefined;
    try {
      live = await liveLink(file.session_id, file.id);
    } catch (error) {
      publishError = `Couldn't check that its link still works: ${error instanceof Error ? error.message : String(error)}`;
      return false;
    }
    if (live?.id === shown.id && isLive(live)) return true;
    endedHere = shown.id;
    justPublished = null;
    if (live && isLive(live)) publishedHere = live;
    publishError = 'Its link was used up or ended meanwhile: publish it again for a new one.';
    return false;
  }

  /** The link once `stillLive` says it may be copied, else a rejection, which copies nothing. */
  const checked = (shown: Publication, link: string) =>
    stillLive(shown).then((live) => (live ? link : Promise.reject(new Error('its link ended'))));

  function copyLink() {
    const shown = publication;
    if (!shown?.url) return;
    // The write starts in the click, with the link to come, for browsers that count that strictly.
    linkCopier.copy(checked(shown, publicLink(shown))).catch(() => undefined);
  }

  function openPane(event: MouseEvent, target: PaneTarget) {
    if (!onOpen || !plainClick(event)) return;
    event.preventDefault();
    onOpen(target);
  }

  function openImage() {
    if (onOpen && file) onOpen({ kind: 'file', file });
    else open = true;
  }
</script>

<div
  class="border-light-200 bg-light-50 flex flex-col gap-2 rounded-2xl border px-4 py-3 text-left {retracted ? 'text-muted' : ''}"
  data-testid="shown-card"
  data-kind={port ? 'port' : image ? 'image' : viewer ? 'viewer' : 'file'}
  data-retracted={retracted ? 'true' : 'false'}
>
  <div class="text-muted flex items-center gap-2 text-xs">
    <Icon icon={port ? mdiLanConnect : image ? mdiImageOutline : mdiFileOutline} size="1.1em" aria-hidden />
    <span
      class="min-w-0 truncate font-medium {retracted ? 'line-through' : ''}"
      title={file ? file.path : `Port ${port!.port}`}
      data-testid="shown-name">{label}</span
    >
    {#if file}
      <span class="shrink-0" data-testid="shown-meta">{bytes(file.size)} · {file.content_type.split(';')[0]}</span>
      {#if (copy || file.gone) && !retracted}
        <span class="shrink-0" title={file.read_at} data-testid="shown-as-of">as of {clockTime(file.read_at)}</span>
      {/if}
    {:else if port!.title}
      <span class="shrink-0" data-testid="shown-meta">port {port!.port}</span>
    {/if}
  </div>
  {#if retracted}
    <p class="text-sm" data-testid="shown-retraction">
      Retracted{shown.retraction_reason ? `: ${shown.retraction_reason}` : ''}
    </p>
  {:else if port}
    {#if onOpen}
      <a
        href={openUrl({ kind: 'port', port })}
        target="_blank"
        rel="noopener"
        class="text-primary flex items-center gap-1 self-start text-sm"
        onclick={(event) => openPane(event, { kind: 'port', port })}
        data-testid="shown-open"
      >
        <Icon icon={mdiOpenInApp} size="1.1em" aria-hidden />
        Open
      </a>
    {:else}
      <p class="text-sm" data-testid="shown-unavailable">Ports open only on a deployment with previews.</p>
    {/if}
  {:else if liveOnly}
    <p class="text-sm" data-testid="shown-unavailable">No copy of it is kept, so it opens only while the session runs.</p>
  {:else if file}
    {#if image && !broken}
      <button type="button" class="self-start" onclick={openImage} title="Open full size">
        <img
          {src}
          alt={label}
          class="max-h-96 max-w-full rounded-lg"
          data-testid="shown-image"
          onerror={() => (brokenAt = revision)}
        />
      </button>
    {:else if image}
      <p class="text-sm" data-testid="shown-unavailable">It can't be shown now.</p>
    {:else if viewer}
      <ViewerFrame file={file} {viewer} {label} {revision} onOpen={onOpen && file ? () => onOpen({ kind: 'file', file }) : undefined} />
    {/if}
    <div class="flex flex-wrap gap-4">
      {#if onOpen && !image && (file.pane || viewer)}
        <a
          href={openUrl({ kind: 'file', file })}
          target="_blank"
          rel="noopener"
          class="text-primary flex items-center gap-1 text-sm"
          onclick={(event) => openPane(event, { kind: 'file', file })}
          data-testid="shown-open"
        >
          <Icon icon={mdiOpenInApp} size="1.1em" aria-hidden />
          Open
        </a>
      {/if}
      <a
        href={shownUrl(file, true)}
        download={file.name}
        class="text-primary flex items-center gap-1 text-sm"
        data-testid="shown-download"
      >
        <Icon icon={mdiDownload} size="1.1em" aria-hidden />
        Download
      </a>
      {#if publication?.url && justPublished?.id !== publication.id}
        <button type="button" class="text-primary flex items-center gap-1 text-sm" onclick={copyLink} data-testid="shown-copy-link">
          <Icon icon={mdiEarth} size="1.1em" aria-hidden />
          {linkCopier.state === 'copied' ? 'Copied' : linkCopier.state === 'failed' ? "Couldn't copy: the browser refused" : 'Copy public link'}
        </button>
      {/if}
      <!-- A site is published again only through a proposal, where every file it would serve is reviewed. One past its
           expiry has ended, so it's published anew. -->
      {#if !publication?.site}
        <button
          type="button"
          class="text-primary flex items-center gap-1 text-sm"
          onclick={publish}
          disabled={publishing}
          data-testid="shown-publish"
        >
          {#if !publication}<Icon icon={mdiEarth} size="1.1em" aria-hidden />{/if}
          {publication ? 'Publish again' : 'Publish'}
        </button>
      {/if}
      {#each handlers as handler (handler.id)}
        <button
          type="button"
          class="text-primary flex items-center gap-1 text-sm"
          onclick={() => openIn(handler)}
          disabled={openingIn !== null}
          title={handler.hint}
          data-testid="shown-open-in"
        >
          <Icon icon={mdiOpenInNew} size="1.1em" aria-hidden />
          Open in {handler.name}
        </button>
      {/each}
      {#if publication?.expires_at}
        <span class="text-muted text-sm" title={absoluteTime(publication.expires_at)} data-testid="shown-publication-expiry">
          Its link {expiryText(publication.expires_at, clock.now)}
        </span>
      {/if}
      {#if publication?.views_left !== undefined}
        <span class="text-muted text-sm" data-testid="shown-publication-views">
          {publication.views_left === 1 ? '1 view' : `${publication.views_left} views`} left
        </span>
      {/if}
    </div>
    {#if justPublished && justPublished.id === publication?.id}
      <PublishedLink link={justPublished.link} copied={justPublished.copied} check={(link) => (publication ? checked(publication, link) : Promise.reject(new Error('its link ended')))} />
    {/if}
    {#if publishError}
      <p class="text-danger text-sm" data-testid="shown-publish-error">{publishError}</p>
    {/if}
    {#if openedIn}
      <p class="text-muted text-sm" data-testid="shown-opened-in">
        Sent to {openedIn.handler.name} with a link that works {openedIn.handler.views === 1 ? 'once' : `${openedIn.handler.views} times`}, for the
        next few minutes.{openedIn.handler.hint ? ` ${openedIn.handler.hint}` : ''}
        <!-- The app may not have opened (not installed, or the browser asked first): the link is still unused then. -->
        <a
          class="text-primary underline"
          href={openedIn.url}
          target={openedIn.url.toLowerCase().startsWith('https:') ? '_blank' : undefined}
          rel="noopener noreferrer"
          data-testid="shown-open-again">Nothing opened? Try again</a
        >
      </p>
    {/if}
    {#if openError}
      <p class="text-danger text-sm" data-testid="shown-open-error">{openError}</p>
    {/if}
  {/if}
</div>

{#if open && file}
  <Dialog title={label} icon={mdiImageOutline} size="giant" onClose={() => (open = false)}>
    <ModalBody>
      <div class="flex justify-center pb-4" data-testid="shown-full">
        <img {src} alt={label} class="max-w-full" />
      </div>
    </ModalBody>
  </Dialog>
{/if}
