<script lang="ts">
  import { Icon, ModalBody } from '@immich/ui';
  import { mdiDownload, mdiFileOutline, mdiImageOutline } from '@mdi/js';
  import type { ShownFile } from '#lib/api.ts';
  import { bytes, clockTime } from '#lib/format.ts';
  import { INLINE_TYPES, shownUrl } from '#lib/shown.ts';
  import Dialog from './Dialog.svelte';

  /**
   * A file the agent showed with `show_user` (ADR 34). A raster image shows inline, from the runtime's route for it,
   * and opens full size on click; any other kind is a card with its name, size and type. Both can be downloaded. While
   * the session isn't running, what's served is the copy kept from the last read, so the card says when that was. A
   * retracted one stays, muted, with the agent's reason, and offers nothing to open.
   */
  let { file, copy = false }: { file: ShownFile; copy?: boolean } = $props();

  const retracted = $derived(file.retracted_at !== undefined);
  const image = $derived(INLINE_TYPES.includes(file.content_type));
  const label = $derived(file.title ?? file.name);
  let open = $state(false);
  let broken = $state(false);
</script>

<div
  class="border-light-200 bg-light-50 flex flex-col gap-2 rounded-2xl border px-4 py-3 text-left {retracted ? 'text-muted' : ''}"
  data-testid="shown-card"
  data-kind={image ? 'image' : 'file'}
  data-retracted={retracted ? 'true' : 'false'}
>
  <div class="text-muted flex items-center gap-2 text-xs">
    <Icon icon={image ? mdiImageOutline : mdiFileOutline} size="1.1em" aria-hidden />
    <span class="min-w-0 truncate font-medium {retracted ? 'line-through' : ''}" title={file.path} data-testid="shown-name"
      >{label}</span
    >
    <span class="shrink-0" data-testid="shown-meta">{bytes(file.size)} · {file.content_type.split(';')[0]}</span>
    {#if copy && !retracted}
      <span class="shrink-0" title={file.read_at} data-testid="shown-as-of">as of {clockTime(file.read_at)}</span>
    {/if}
  </div>
  {#if retracted}
    <p class="text-sm" data-testid="shown-retraction">
      Retracted{file.retraction_reason ? `: ${file.retraction_reason}` : ''}
    </p>
  {:else}
    {#if image && !broken}
      <button type="button" class="self-start" onclick={() => (open = true)} title="Open full size">
        <img
          src={shownUrl(file)}
          alt={label}
          class="max-h-96 max-w-full rounded-lg"
          data-testid="shown-image"
          onerror={() => (broken = true)}
        />
      </button>
    {:else if image}
      <p class="text-sm" data-testid="shown-unavailable">
        It can't be shown now{copy && !file.kept ? ': no copy is kept, so it opens only while the session runs' : ''}.
      </p>
    {/if}
    <a
      href={shownUrl(file, true)}
      download={file.name}
      class="text-primary flex items-center gap-1 self-start text-sm"
      data-testid="shown-download"
    >
      <Icon icon={mdiDownload} size="1.1em" aria-hidden />
      Download
    </a>
  {/if}
</div>

{#if open}
  <Dialog title={label} icon={mdiImageOutline} size="giant" onClose={() => (open = false)}>
    <ModalBody>
      <div class="flex justify-center pb-4" data-testid="shown-full">
        <img src={shownUrl(file)} alt={label} class="max-w-full" />
      </div>
    </ModalBody>
  </Dialog>
{/if}
