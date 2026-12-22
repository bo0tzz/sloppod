<script lang="ts">
  import { Button, ModalBody, ModalFooter, Text } from '@immich/ui';
  import { mdiEarth } from '@mdi/js';
  import type { Publication } from '#lib/api.ts';
  import { absoluteTime } from '#lib/format.ts';
  import { DEFAULT_PUBLISH_FOR, PUBLISH_FOR, clock, expiryText, publishExpiry, type PublishFor } from '#lib/publishing.svelte.ts';
  import Dialog from './Dialog.svelte';

  /**
   * Confirms publishing a shown file from its card, with how long the link lasts, as approving a publish proposal does.
   * Publishing again keeps the link's expiry unless another is picked: the runtime leaves it as it is when none is sent,
   * and can't take one away. Closes with the expiry to send (none for never), or the publication to keep as it is, or
   * nothing when cancelled.
   */
  let { publication, onClose }: { publication: Publication | null; onClose: (result?: { expiresAt?: string; keep?: Publication }) => void } = $props();

  const again = $derived(publication !== null);
  const current = $derived(expiryText(publication?.expires_at, clock.now));
  // svelte-ignore state_referenced_locally
  let choice = $state<PublishFor | 'keep'>(publication ? 'keep' : DEFAULT_PUBLISH_FOR);
  const choices = $derived(PUBLISH_FOR.filter((c) => !again || c.value !== 'never'));

  function confirm() {
    if (choice === 'keep') onClose({ keep: publication! });
    else onClose({ expiresAt: publishExpiry(choice) });
  }
</script>

<Dialog title={again ? 'Publish it again?' : 'Publish at a public link?'} icon={mdiEarth} size="small" onClose={() => onClose()}>
  <ModalBody>
    <div class="flex flex-col gap-3 pb-4" data-testid="publish-dialog">
      <Text size="small">
        {again
          ? 'Its public link will serve the file as it is now.'
          : 'Anyone with the link can open the file as it is now, without signing in, until you revoke it in Settings.'}
      </Text>
      <label class="flex items-center gap-2 text-sm">
        The link lasts
        <select class="bg-light-100 rounded-lg px-2 py-1" bind:value={choice} data-testid="publish-expiry">
          {#if again}
            <option value="keep" title={publication?.expires_at ? absoluteTime(publication.expires_at) : undefined}>
              {current ? `as it is: ${current}` : 'until you revoke it'}
            </option>
          {/if}
          {#each choices as c (c.value)}
            <option value={c.value}>{again ? `${c.label} from now` : c.label}</option>
          {/each}
        </select>
      </label>
    </div>
  </ModalBody>
  <ModalFooter>
    <div class="flex w-full justify-end gap-2">
      <Button color="secondary" variant="ghost" shape="round" onclick={() => onClose()}>Cancel</Button>
      <Button shape="round" onclick={confirm}>{again ? 'Publish again' : 'Publish'}</Button>
    </div>
  </ModalFooter>
</Dialog>
