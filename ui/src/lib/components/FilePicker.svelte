<script lang="ts">
  import { IconButton } from '@immich/ui';
  import { mdiPaperclip } from '@mdi/js';
  import type { Attachments } from '#lib/attachments.svelte.ts';

  let { attachments, onPicked }: { attachments: Attachments; /** After files were picked, e.g. to focus the box. */ onPicked?: () => void } =
    $props();
  let picker = $state<HTMLInputElement | null>(null);

  function picked(event: Event) {
    const input = event.currentTarget as HTMLInputElement;
    attachments.add([...(input.files ?? [])]);
    input.value = '';
    onPicked?.();
  }
</script>

<input bind:this={picker} type="file" multiple hidden onchange={picked} data-testid="file-picker" />
<IconButton
  size="small"
  shape="round"
  variant="ghost"
  color="secondary"
  icon={mdiPaperclip}
  aria-label="Attach files"
  title="Attach files (or paste or drop them)"
  disabled={attachments.locked}
  onclick={() => picker?.click()}
/>
