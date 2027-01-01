<script lang="ts">
  import { LoadingSpinner, Text, Theme, themeManager } from '@immich/ui';
  import { api, type ShownFile } from '#lib/api.ts';
  import { viewerPath, type Viewer } from '#lib/viewers.ts';

  /**
   * A shown file in its viewer, framed inline from the session's files host (ADR 34, 2026-12-24), as the pane frames
   * it. Browsers keep only about 16 WebGL contexts live, so the frame is there only while the card is on screen, or
   * near it, and goes, with its context, once it scrolls away; it logs in again when it comes back. A preview viewer's
   * frame (a document) is still: it takes the document's height up to the card's, and a click on it opens the pane.
   */
  let {
    file,
    viewer,
    label,
    revision,
    onOpen,
  }: { file: ShownFile; viewer: Viewer; label: string; revision: string; onOpen?: () => void } = $props();

  const MAX_HEIGHT = 320;
  const MIN_HEIGHT = 48;

  let element = $state<HTMLElement>();
  let frame = $state<HTMLIFrameElement>();
  let visible = $state(false);
  let src = $state<string | null>(null);
  let error = $state<string | null>(null);
  /** A preview's height, as its page reports it. */
  let height = $state<number | null>(null);
  let asked = 0;

  $effect(() => {
    if (!element) return;
    const observer = new IntersectionObserver(([entry]) => (visible = entry.isIntersecting), { rootMargin: '200px 0px' });
    observer.observe(element);
    return () => observer.disconnect();
  });

  function measured(event: MessageEvent) {
    if (!viewer.preview || !frame || event.source !== frame.contentWindow) return;
    const reported = Number(event.data?.sloppodViewerHeight);
    if (Number.isFinite(reported) && reported > 0) height = Math.min(Math.max(Math.ceil(reported), MIN_HEIGHT), MAX_HEIGHT);
  }

  async function load() {
    const mine = ++asked;
    error = null;
    try {
      const path = viewerPath(file, themeManager.value === Theme.Dark, true);
      const { url } = await api.mintPreview(file.session_id, { files: true, path });
      if (mine === asked) src = url;
    } catch (e) {
      if (mine === asked) error = e instanceof Error ? e.message : String(e);
    }
  }

  $effect(() => {
    void revision;
    void themeManager.value;
    if (visible) {
      void load();
    } else {
      asked++;
      src = null;
    }
  });
</script>

<svelte:window onmessage={measured} />

<div
  bind:this={element}
  class="border-light-200 bg-light relative box-content overflow-hidden rounded-lg border"
  style:height="{height ?? MAX_HEIGHT}px"
  data-testid="shown-viewer"
  data-viewer={viewer.id}
>
  {#if error}
    <div class="flex h-full items-center justify-center p-4 text-center">
      <Text color="muted" size="small">Couldn't open the {viewer.name.toLowerCase()} viewer: {error}</Text>
    </div>
  {:else if src}
    {#key src}
      <iframe
        bind:this={frame}
        {src}
        title={label}
        class={['h-full w-full border-0', viewer.preview && 'pointer-events-none']}
        sandbox="allow-scripts allow-same-origin"
        referrerpolicy="no-referrer"
        inert={viewer.preview}
        data-testid="shown-viewer-frame"
      ></iframe>
    {/key}
    {#if viewer.preview && onOpen}
      <button
        type="button"
        class="absolute inset-0 cursor-pointer"
        aria-label="Open {label} in the pane"
        onclick={onOpen}
        data-testid="shown-viewer-open"
      ></button>
    {/if}
  {:else}
    <div class="flex h-full items-center justify-center"><LoadingSpinner /></div>
  {/if}
</div>
