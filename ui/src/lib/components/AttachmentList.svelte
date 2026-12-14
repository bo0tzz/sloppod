<script lang="ts">
  import { IconButton } from '@immich/ui';
  import { mdiClose, mdiReload } from '@mdi/js';
  import type { AttachedFile, Attachments } from '#lib/attachments.svelte.ts';
  import { attachmentSrc } from '#lib/images.ts';
  import FileChip from './FileChip.svelte';

  let { attachments }: { attachments: Attachments } = $props();

  const percent = (file: AttachedFile) => Math.min(100, Math.round((file.sent / Math.max(1, file.size)) * 100));
</script>

<ul class="flex flex-wrap items-center gap-2" data-testid="attachments">
  {#each attachments.images as image, index (index)}
    <li class="border-light-200 relative size-16 overflow-hidden rounded-lg border" data-testid="attachment">
      <img src={attachmentSrc(image)} alt="Attached image {index + 1}" class="size-full object-cover" />
      <IconButton
        size="tiny"
        shape="round"
        color="secondary"
        icon={mdiClose}
        aria-label="Remove image {index + 1}"
        class="absolute top-0.5 right-0.5"
        disabled={attachments.locked}
        onclick={() => attachments.remove(index)}
      />
    </li>
  {/each}
  {#if attachments.attaching > 0}
    <li class="border-light-200 text-muted flex size-16 items-center justify-center rounded-lg border text-xs">Adding…</li>
  {/if}
  {#each attachments.files as file (file.key)}
    <li
      class="relative max-w-64"
      data-testid="attached-file"
      data-state={file.upload ? 'uploaded' : file.error ? 'failed' : 'uploading'}
    >
      <FileChip
        name={file.name}
        mimeType={file.mimeType}
        size={file.size}
        title={file.error ? `${file.name}: ${file.error}` : file.name}
        detail={file.upload ? undefined : file.error ? "Didn't upload" : `${percent(file)}%`}
        testid="attached-file-chip"
      >
        {#if file.error}
          <IconButton
            size="tiny"
            shape="round"
            variant="ghost"
            color="secondary"
            icon={mdiReload}
            aria-label="Retry {file.name}"
            title="Upload it again"
            disabled={attachments.locked}
            onclick={() => attachments.retry(file.key)}
          />
        {/if}
        <IconButton
          size="tiny"
          shape="round"
          variant="ghost"
          color="secondary"
          icon={mdiClose}
          aria-label="Remove {file.name}"
          disabled={attachments.locked}
          onclick={() => attachments.removeFile(file.key)}
        />
      </FileChip>
      {#if !file.upload && !file.error}
        <div
          class="bg-light-200 absolute inset-x-1 bottom-0 h-0.5 overflow-hidden rounded-full"
          role="progressbar"
          aria-label="Uploading {file.name}"
          aria-valuenow={percent(file)}
          aria-valuemin={0}
          aria-valuemax={100}
        >
          <div class="bg-primary h-full transition-[width]" style:width="{percent(file)}%"></div>
        </div>
      {/if}
    </li>
  {/each}
</ul>
