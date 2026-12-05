<script lang="ts">
  import { IconButton } from '@immich/ui';
  import { mdiClose } from '@mdi/js';
  import type { Attachments } from '#lib/attachments.svelte.ts';
  import { attachmentSrc } from '#lib/images.ts';

  let { attachments }: { attachments: Attachments } = $props();
</script>

<ul class="flex flex-wrap gap-2" data-testid="attachments">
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
</ul>
