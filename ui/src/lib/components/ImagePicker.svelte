<script lang="ts">
  import { IconButton } from '@immich/ui';
  import { mdiImagePlus } from '@mdi/js';
  import type { Attachments } from '#lib/attachments.svelte.ts';
  import { MAX_IMAGES } from '#lib/images.ts';

  let { attachments, onPicked }: { attachments: Attachments; /** After images were picked, e.g. to focus the box. */ onPicked?: () => void } =
    $props();
  let picker = $state<HTMLInputElement | null>(null);

  function picked(event: Event) {
    const input = event.currentTarget as HTMLInputElement;
    attachments.add([...(input.files ?? [])]);
    input.value = '';
    onPicked?.();
  }
</script>

<input bind:this={picker} type="file" accept="image/*" multiple hidden onchange={picked} data-testid="image-picker" />
<IconButton
  size="small"
  shape="round"
  variant="ghost"
  color="secondary"
  icon={mdiImagePlus}
  aria-label="Add images"
  title="Add images (or paste or drop them)"
  disabled={attachments.locked || attachments.images.length >= MAX_IMAGES}
  onclick={() => picker?.click()}
/>
