<script lang="ts">
  import { Button, ModalBody, ModalFooter, Text } from '@immich/ui';
  import { mdiEarth } from '@mdi/js';
  import type { Publication } from '#lib/api.ts';
  import { absoluteTime } from '#lib/format.ts';
  import {
    DEFAULT_PUBLISH_FOR,
    PUBLISH_FOR,
    PUBLISH_VIEWS,
    clock,
    expiryText,
    publishExpiry,
    publishViews,
    type PublishFor,
    type PublishViews,
  } from '#lib/publishing.svelte.ts';
  import Dialog from './Dialog.svelte';

  /**
   * Confirms publishing a shown file from its card, with how long the link lasts, as approving a publish proposal does.
   * Publishing again keeps the link's expiry unless another is picked; the runtime can't take one away. A link can also
   * be limited to a number of views, after which it's revoked. Closes with the expiry and view limit to send (none for
   * never and for any number), or the publication to keep as it is, or nothing when cancelled.
   */
  let {
    publication,
    onClose,
  }: {
    publication: Publication | null;
    onClose: (result?: { expiresAt?: string; views?: number; keep?: Publication }) => void;
  } = $props();

  const again = $derived(publication !== null);
  const current = $derived(expiryText(publication?.expires_at, clock.now));
  // svelte-ignore state_referenced_locally
  let choice = $state<PublishFor | 'keep'>(publication ? 'keep' : DEFAULT_PUBLISH_FOR);
  const choices = $derived(PUBLISH_FOR.filter((c) => !again || c.value !== 'never'));
  // svelte-ignore state_referenced_locally
  let views = $state<PublishViews | 'keep'>(publication ? 'keep' : 'any');
  /** A view limit can't be taken away from a live link, only set again. */
  const viewChoices = $derived(PUBLISH_VIEWS.filter((c) => !again || c.value !== 'any'));
  const currentViews = $derived(
    publication?.views_left === undefined ? 'any number of times' : publication.views_left === 1 ? '1 more time' : `${publication.views_left} more times`,
  );

  function confirm() {
    if (choice === 'keep') onClose({ keep: publication! });
    else onClose({ expiresAt: publishExpiry(choice), views: views === 'keep' ? undefined : publishViews(views) });
  }
</script>

<Dialog title={again ? 'Publish it again?' : 'Publish at a public link?'} icon={mdiEarth} size="small" onClose={() => onClose()}>
  <ModalBody>
    <div class="flex flex-col gap-3 pb-4" data-testid="publish-dialog">
      <Text size="small">
        {again
          ? 'Its public link will serve the file as it is now.'
          : 'Anyone with the link can open the file as it is now, without signing in, until it runs out or you revoke it in Settings.'}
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
      {#if choice !== 'keep'}
        <label class="flex items-center gap-2 text-sm">
          It opens
          <select class="bg-light-100 rounded-lg px-2 py-1" bind:value={views} data-testid="publish-views">
            {#if again}
              <option value="keep">as it does: {currentViews}</option>
            {/if}
            {#each viewChoices as c (c.value)}
              <option value={c.value}>{c.label}</option>
            {/each}
          </select>
        </label>
        {#if views !== 'any' && views !== 'keep'}
          <Text size="small" color="muted" data-testid="publish-views-warning">
            Each time the link is fetched counts, including by the link previews of chat apps such as Slack and by mail
            scanners: a link limited to one view pasted into a chat may be used up before anyone clicks it.
          </Text>
        {/if}
      {/if}
    </div>
  </ModalBody>
  <ModalFooter>
    <div class="flex w-full justify-end gap-2">
      <Button color="secondary" variant="ghost" shape="round" onclick={() => onClose()}>Cancel</Button>
      <Button shape="round" onclick={confirm}>{again ? 'Publish again' : 'Publish'}</Button>
    </div>
  </ModalFooter>
</Dialog>
