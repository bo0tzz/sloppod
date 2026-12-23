<script lang="ts">
  import { Button } from '@immich/ui';
  import { mdiCheck, mdiContentCopy } from '@mdi/js';
  import { Copier, type CopyState } from '#lib/copy.svelte.ts';

  /**
   * What publishing just made: its public link, and whether it went to the clipboard by itself. A refused copy says so
   * and offers a button, which the browser lets write since it's a click of its own. `check`, when given, says first
   * whether the link may still be copied.
   */
  let { link, copied, check }: { link: string; copied: CopyState; check?: () => Promise<boolean> } = $props();

  async function copy() {
    if (!check || (await check())) void button.copy(link);
  }
  // A copy by hand stays said, rather than going back to the refusal it mended.
  const button = new Copier(null);
  const outcome = $derived(button.state !== 'idle' ? button.state : copied);
</script>

<div class="flex flex-col gap-1 text-sm" data-testid="published-link" data-copy={outcome}>
  <span class={outcome === 'failed' ? 'text-danger' : 'text-muted'} role="status" data-testid="published-link-status">
    {outcome === 'copied'
      ? 'Published: link copied to your clipboard'
      : outcome === 'failed'
        ? "Published. Couldn't copy automatically:"
        : 'Published:'}
  </span>
  <div class="flex items-center gap-2">
    <a class="text-primary min-w-0 truncate underline" href={link} target="_blank" rel="noreferrer" data-testid="published-link-url"
      >{link}</a
    >
    <Button
      size="small"
      shape="round"
      variant="ghost"
      leadingIcon={outcome === 'copied' ? mdiCheck : mdiContentCopy}
      onclick={copy}
      data-testid="published-link-copy">{outcome === 'copied' ? 'Copy again' : 'Copy'}</Button
    >
  </div>
</div>
