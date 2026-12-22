<script lang="ts">
  import { Text } from '@immich/ui';
  import { api } from '#lib/api.ts';
  import { bytes } from '#lib/format.ts';
  import { reviewPath, snapshotFileUrl, snapshotUrl } from '#lib/shown.ts';

  /**
   * A site's snapshot under review (ADR 34, 2026-12-22): its entry page framed on the session's files host, away from
   * the UI's origin, with its assets, and every file it holds listed, each opening in the frame. Without a preview
   * domain, only the entry page is framed, from the owner's snapshot route, where its assets don't load. Each file can be
   * downloaded too, as the frozen bytes it would publish: one that doesn't render opens nowhere else.
   */
  let {
    sessionId,
    snapshot,
    entry,
    files,
    testid,
  }: {
    sessionId: string;
    snapshot: string;
    entry: string;
    files?: { path: string; content_type: string; size: number }[];
    testid: string;
  } = $props();

  /** Whether a login for the files host could be minted: without a preview domain it can't. */
  let onHost = $state(false);
  let src = $state<string | null>(null);
  let fallback = $state(false);
  let openError = $state<string | null>(null);

  $effect(() => {
    const path = reviewPath(snapshot, entry);
    let gone = false;
    onHost = false;
    src = null;
    fallback = false;
    api
      .mintPreview(sessionId, { files: true, path })
      .then(({ url }) => {
        if (gone) return;
        onHost = true;
        src = url;
      })
      .catch(() => {
        if (gone) return;
        fallback = true;
        src = snapshotUrl(snapshot);
      });
    return () => {
      gone = true;
    };
  });

  /** Whether the frame shows a file of this type, as the runtime's `pane_type` does: anything else is an attachment. */
  const renders = (type: string) =>
    /^image\/(png|jpeg|gif|webp|svg\+xml)$/.test(type) || type.startsWith('text/') || type === 'application/pdf' || type === 'application/json';

  /** Opens one of its files in the frame, with a fresh login, as the pane does. */
  const open = async (path: string) => {
    openError = null;
    try {
      const { url } = await api.mintPreview(sessionId, { files: true, path: reviewPath(snapshot, path) });
      src = url;
    } catch (error) {
      openError = `${path} can't open here (${error instanceof Error ? error.message : String(error)}); download it instead.`;
    }
  };
</script>

<div class="flex flex-col gap-2">
  {#if src}
    {#if fallback}
      <!-- On the UI's origin: fully sandboxed, so nothing in it reaches the owner's login. -->
      <iframe
        {src}
        title="The snapshot"
        sandbox=""
        referrerpolicy="no-referrer"
        class="border-light-200 h-96 w-full rounded-lg border bg-white"
        data-testid={testid}
      ></iframe>
      <Text color="muted" size="small">Without a preview domain, the page shows here without its other files.</Text>
    {:else}
      <!-- On the files host, which holds no credential of the UI's: same-origin there so its assets load, with nothing
           that runs. -->
      <iframe
        {src}
        title="The snapshot"
        sandbox="allow-same-origin"
        referrerpolicy="no-referrer"
        class="border-light-200 h-96 w-full rounded-lg border bg-white"
        data-testid={testid}
      ></iframe>
    {/if}
  {/if}
  {#if openError}
    <Text color="danger" size="small" data-testid="proposal-publish-open-error">{openError}</Text>
  {/if}
  {#if files}
    <div class="flex flex-col gap-1">
      <Text size="small" fontWeight="semi-bold">Every file it publishes</Text>
      <ul class="border-light-200 divide-light-200 max-h-64 divide-y overflow-y-auto rounded-xl border text-sm" data-testid="proposal-publish-files">
        {#each files as file (file.path)}
          <li class="flex gap-3 px-3 py-1">
            {#if onHost && renders(file.content_type)}
              <button type="button" class="text-primary min-w-0 grow truncate text-left font-mono" onclick={() => open(file.path)}>
                {file.path}
              </button>
            {:else}
              <span class="min-w-0 grow truncate font-mono">{file.path}</span>
            {/if}
            <span class="text-muted">{bytes(file.size)}</span>
            <a
              href={snapshotFileUrl(snapshot, file.path)}
              download={file.path.split('/').pop()}
              class="text-primary"
              data-testid="proposal-publish-file-download">Download</a
            >
          </li>
        {/each}
      </ul>
    </div>
  {/if}
</div>
