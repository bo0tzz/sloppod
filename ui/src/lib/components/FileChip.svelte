<script lang="ts">
  import { Icon } from '@immich/ui';
  import type { Snippet } from 'svelte';
  import { fileIcon } from '#lib/files.ts';
  import { bytes } from '#lib/format.ts';

  let {
    name,
    mimeType,
    size,
    title,
    detail,
    children,
    testid = 'file-chip',
  }: {
    name: string;
    mimeType: string | null | undefined;
    size: number | null | undefined;
    title?: string;
    /** In place of the size, e.g. how far an upload is. */
    detail?: string;
    /** After the name and size, e.g. buttons. */
    children?: Snippet;
    testid?: string;
  } = $props();
</script>

<span
  class="bg-light-100 border-light-200 inline-flex max-w-full items-center gap-1.5 rounded-lg border px-2 py-1 text-sm"
  title={title ?? name}
  data-testid={testid}
>
  <Icon icon={fileIcon(mimeType, name)} aria-hidden class="text-muted shrink-0" />
  <span class="min-w-0 truncate" data-testid="file-chip-name">{name}</span>
  {#if detail ?? size != null}
    <span class="text-muted shrink-0 text-xs" data-testid="file-chip-size">{detail ?? bytes(size ?? 0)}</span>
  {/if}
  {@render children?.()}
</span>
