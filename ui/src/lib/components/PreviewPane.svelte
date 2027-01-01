<script lang="ts">
  import { Icon, IconButton, LoadingSpinner, Text, Theme, themeManager } from '@immich/ui';
  import { mdiClose, mdiDownload, mdiOpenInNew, mdiReload } from '@mdi/js';
  import { api } from '#lib/api.ts';
  import { clockTime } from '#lib/format.ts';
  import { paneLogin, paneTitle, shownUrl, type PaneTarget } from '#lib/shown.ts';
  import { viewerFor } from '#lib/viewers.ts';
  import { readStored, writeStored } from '#lib/storage.ts';
  import { untrack } from 'svelte';

  /**
   * The pane beside the chat (ADR 34): a shown port, or a shown file that isn't a raster image shown inline, in a
   * sandboxed frame on the preview origin. Opening it, reloading it and "open in new tab" each mint a fresh one-time
   * login, which the frame (or tab) trades for the preview host's cookie. The frame keeps the preview host's own origin
   * (`allow-same-origin`, which is what lets its login cookie go with its requests) but can't navigate the UI, open
   * windows or modals, and gets no permission-gated features. On a wide screen it's a column the user can widen; on a
   * narrow one, it covers the chat.
   */
  let {
    sessionId,
    target,
    copy = false,
    docked,
    room,
    onClose,
    onLoaded,
  }: {
    sessionId: string;
    target: PaneTarget;
    /** The session isn't running, so a file is served from its copy, as of when it was read. */
    copy?: boolean;
    /** How wide it may be beside the chat, leaving the chat and a docked sidebar their room. */
    room: number;
    /** Wide enough to sit beside the chat; otherwise it covers it. */
    docked: boolean;
    onClose: () => void;
    /** A file has loaded in the frame: its record is read again, for the "as of" of the read that served it. */
    onLoaded?: () => void;
  } = $props();

  const WIDTH_KEY = 'sloppod.pane.width';
  const MIN_WIDTH = 320;
  let width = $state(Number(readStored(WIDTH_KEY)) || 560);

  let src = $state<string | null>(null);
  let error = $state<string | null>(null);
  /** Which login the frame is on: an answer to an older request, for a target since left, is dropped. */
  let asked = 0;

  const title = $derived(paneTitle(target));
  const file = $derived(target.kind === 'file' ? target.file : null);
  const pdf = $derived(file?.content_type === 'application/pdf');
  /**
   * Whether the browser's PDF viewer shows a PDF in the sandboxed frame: Firefox's (pdf.js) does. Chromium's refuses to
   * run in any sandboxed frame, whatever its flags, though `pdfViewerEnabled` says it has one; Safari's is untried. The
   * others are offered a new tab instead.
   */
  const pdfInFrame =
    typeof navigator !== 'undefined' && navigator.pdfViewerEnabled === true && /\bFirefox\//.test(navigator.userAgent);
  const framed = $derived(!pdf || pdfInFrame);
  /** A viewer's page, the runtime's own code, may open a document's web links in a tab of their own. */
  const sandbox = $derived(
    'allow-scripts allow-same-origin allow-forms allow-downloads' +
      (file && viewerFor(file) ? ' allow-popups allow-popups-to-escape-sandbox' : ''),
  );

  async function login(): Promise<string> {
    const { url } = await api.mintPreview(sessionId, paneLogin(target, themeManager.value === Theme.Dark));
    return url;
  }

  async function load() {
    const mine = ++asked;
    src = null;
    error = null;
    if (!framed) return;
    try {
      const url = await login();
      if (mine === asked) src = url;
    } catch (e) {
      if (mine === asked) error = e instanceof Error ? e.message : String(e);
    }
  }

  /** What it shows: a newer copy of the same record (read again, retitled) isn't something else to load. A file's session
   * going up or down is, so that what's framed is what the "as of" line says it is: live, or the copy. */
  const key = $derived(target.kind === 'port' ? `port:${target.port.id}` : `file:${target.file.id}:${copy}`);
  // Loaded again whenever it's pointed at something else.
  $effect(() => {
    void key;
    untrack(() => void load());
  });
  /** The file framed from its copy because it was gone from the running pod: once it's back (shown again), what's
   * framed is loaded again live, as the line then says. */
  let goneId: string | null = null;
  $effect(() => {
    const id = file?.id ?? null;
    const gone = file?.gone ?? false;
    if (goneId !== null && goneId === id && !gone) untrack(() => void load());
    goneId = gone ? id : null;
  });

  /**
   * Opens what the pane shows in a new tab, with a login of its own. The tab is opened at once, while the click still
   * counts as the user's (a popup blocker wants that), cut off from this page, and sent to the login once it's minted.
   */
  async function openInTab() {
    const tab = window.open('about:blank', '_blank');
    if (tab) tab.opener = null;
    try {
      const url = await login();
      if (tab) tab.location.href = url;
      else window.open(url, '_blank', 'noopener,noreferrer');
    } catch (e) {
      tab?.close();
      error = e instanceof Error ? e.message : String(e);
    }
  }

  /** How wide it is: what the user chose, within the room there is beside the chat now. */
  const shownWidth = $derived(Math.round(Math.min(Math.max(width, MIN_WIDTH), Math.max(room, MIN_WIDTH))));

  function startResize(event: PointerEvent) {
    const handle = event.currentTarget as HTMLElement;
    handle.setPointerCapture(event.pointerId);
    const startX = event.clientX;
    const startWidth = shownWidth;
    const move = (e: PointerEvent) => {
      width = Math.min(Math.max(startWidth + startX - e.clientX, MIN_WIDTH), Math.max(room, MIN_WIDTH));
    };
    const up = () => {
      handle.removeEventListener('pointermove', move);
      handle.removeEventListener('pointerup', up);
      writeStored(WIDTH_KEY, String(Math.round(width)));
    };
    handle.addEventListener('pointermove', move);
    handle.addEventListener('pointerup', up);
  }

  function resizeByKey(event: KeyboardEvent) {
    const step = event.shiftKey ? 80 : 20;
    if (event.key === 'ArrowLeft') width = Math.min(shownWidth + step, Math.max(room, MIN_WIDTH));
    else if (event.key === 'ArrowRight') width = Math.max(MIN_WIDTH, shownWidth - step);
    else return;
    event.preventDefault();
    writeStored(WIDTH_KEY, String(Math.round(width)));
  }
</script>

<section
  class={[
    'bg-light flex min-h-0 flex-col',
    docked ? 'border-light-200 relative shrink-0 border-s' : 'absolute inset-0 z-20',
  ]}
  style:width={docked ? `${shownWidth}px` : undefined}
  aria-label="Pane: {title}"
  data-testid="pane"
  data-docked={docked ? 'true' : 'false'}
>
  {#if docked}
    <!-- A focusable separator is a widget: it moves with the arrow keys. -->
    <!-- svelte-ignore a11y_no_noninteractive_element_interactions, a11y_no_noninteractive_tabindex -->
    <div
      class="hover:bg-primary/30 absolute inset-y-0 -start-1 z-10 w-2 cursor-col-resize"
      role="separator"
      aria-orientation="vertical"
      aria-label="Resize the pane"
      aria-valuenow={shownWidth}
      tabindex="0"
      onpointerdown={startResize}
      onkeydown={resizeByKey}
      data-testid="pane-resize"
    ></div>
  {/if}
  <div class="border-light-200 flex h-11 shrink-0 items-center gap-1 border-b ps-3 pe-1">
    <div class="flex min-w-0 grow flex-col">
      <span class="truncate text-sm font-medium" data-testid="pane-title">{title}</span>
      {#if file && (copy || file.gone)}
        <span class="text-muted truncate text-xs" title={file.read_at} data-testid="pane-as-of">as of {clockTime(file.read_at)}</span>
      {/if}
    </div>
    {#if framed}
      <IconButton icon={mdiReload} aria-label="Reload" size="small" variant="ghost" shape="round" color="secondary" onclick={load} />
    {/if}
    {#if file}
      <IconButton
        icon={mdiDownload}
        aria-label="Download"
        size="small"
        variant="ghost"
        shape="round"
        color="secondary"
        href={shownUrl(file, true)}
        download={file.name}
      />
    {/if}
    <IconButton
      icon={mdiOpenInNew}
      aria-label="Open in new tab"
      size="small"
      variant="ghost"
      shape="round"
      color="secondary"
      onclick={openInTab}
    />
    <IconButton icon={mdiClose} aria-label="Close the pane" size="small" variant="ghost" shape="round" color="secondary" onclick={onClose} />
  </div>
  <div class="relative min-h-0 grow">
    {#if error}
      <div class="flex h-full items-center justify-center p-6 text-center" data-testid="pane-error">
        <Text color="muted" size="small">Couldn't open it: {error}</Text>
      </div>
    {:else if !framed}
      <div class="flex h-full flex-col items-center justify-center gap-3 p-6 text-center" data-testid="pane-pdf-link">
        <Text color="muted" size="small">This browser can't show a PDF in the pane.</Text>
        <button type="button" class="text-primary flex items-center gap-1 text-sm" onclick={openInTab}>
          <Icon icon={mdiOpenInNew} size="1.1em" aria-hidden />
          Open the PDF in a new tab
        </button>
      </div>
    {:else if src}
      {#key src}
        <iframe
          {src}
          {title}
          class="h-full w-full border-0"
          {sandbox}
          referrerpolicy="no-referrer"
          data-testid="pane-frame"
          onload={target.kind === 'file' ? onLoaded : undefined}
        ></iframe>
      {/key}
    {:else}
      <div class="flex h-full items-center justify-center"><LoadingSpinner /></div>
    {/if}
  </div>
</section>
