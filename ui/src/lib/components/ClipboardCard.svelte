<script lang="ts">
  import { Button, Icon } from '@immich/ui';
  import { mdiAlertCircleOutline, mdiCheck, mdiClipboardTextOutline, mdiContentCopy } from '@mdi/js';
  import type { ClipboardText } from '#lib/clipboard.ts';
  import { Copier } from '#lib/copy.svelte.ts';

  /**
   * Text the agent gave the user to copy (#53). A browser writes to the clipboard only on the user's click, so the agent
   * can't: the card holds the text until they press Copy, and stays in the chat to copy again later, unless the agent
   * takes it back (`retract_clipboard`): then it stays as a record, muted, with the reason, and can't be copied.
   */
  let { clip }: { clip: ClipboardText } = $props();
  const retracted = $derived(clip.retraction !== undefined);

  /** How many lines show before the rest is folded away. */
  const SHOWN_LINES = 8;
  const lines = $derived(clip.text.split('\n'));
  let expanded = $state(false);
  const shown = $derived(expanded || lines.length <= SHOWN_LINES ? clip.text : lines.slice(0, SHOWN_LINES).join('\n'));

  const copier = new Copier(null);
  const copyState = $derived(copier.state);
  const copy = () => copier.copy(clip.text);
</script>

<div
  class="border-light-200 bg-light-50 flex flex-col gap-2 rounded-2xl border px-4 py-3 text-left {retracted ? 'text-muted' : ''}"
  data-testid="clipboard-card"
  data-retracted={retracted ? 'true' : 'false'}
>
  <div class="text-muted flex items-center gap-2 text-xs">
    <Icon icon={mdiClipboardTextOutline} size="1.1em" aria-hidden />
    <span class="font-medium" data-testid="clipboard-label">{retracted ? 'Retracted' : (clip.label ?? 'To copy')}</span>
    {#if retracted && clip.label}<span>{clip.label}</span>{/if}
  </div>
  <pre
    class="bg-light-100 border-light-200 max-h-96 overflow-auto rounded-lg border px-3 py-2 font-mono text-xs leading-5 break-all whitespace-pre-wrap {retracted
      ? 'line-through'
      : ''}"
    data-testid="clipboard-text">{shown}</pre>
  {#if lines.length > SHOWN_LINES}
    <button type="button" class="text-primary self-start text-xs" onclick={() => (expanded = !expanded)}>
      {expanded ? 'Show less' : `Show all ${lines.length} lines`}
    </button>
  {/if}
  {#if retracted}
    <!-- Taken back as wrong or out of date: it stays as a record, but isn't offered to copy. -->
    <p class="text-sm" data-testid="clipboard-retraction">Retracted{clip.retraction ? `: ${clip.retraction}` : ''}</p>
  {:else}
    <div class="flex items-center gap-2">
      <Button
        size="small"
        shape="round"
        leadingIcon={copyState === 'copied' ? mdiCheck : copyState === 'failed' ? mdiAlertCircleOutline : mdiContentCopy}
        onclick={copy}
      >
        {copyState === 'copied' ? 'Copy again' : 'Copy'}
      </Button>
      <span class="text-xs {copyState === 'failed' ? 'text-danger' : 'text-muted'}" role="status">
        {copyState === 'copied' ? 'Copied to your clipboard' : copyState === 'failed' ? "Couldn't copy: the browser refused" : ''}
      </span>
    </div>
  {/if}
</div>
