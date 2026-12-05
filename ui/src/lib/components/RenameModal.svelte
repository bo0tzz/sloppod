<script lang="ts">
  import { Alert, Button, Field, Input, ModalBody, ModalFooter, Text } from '@immich/ui';
  import { mdiPencilOutline } from '@mdi/js';
  import Dialog from './Dialog.svelte';
  import { api, type Session } from '#lib/api.ts';

  /** Renames a session; the agent doesn't rename it after this. Closes with the renamed session, or nothing. */
  let { session, onClose }: { session: Session; onClose: (renamed?: Session) => void } = $props();

  const form = 'rename-session';
  // svelte-ignore state_referenced_locally
  let title = $state(session.title);
  let saving = $state(false);
  let error = $state<string | null>(null);

  async function rename() {
    if (!title.trim() || saving) return;
    saving = true;
    error = null;
    try {
      onClose(await api.updateSession(session.id, { title: title.trim() }));
    } catch (e) {
      error = e instanceof Error ? e.message : String(e);
      saving = false;
    }
  }
</script>

<Dialog title="Rename session" icon={mdiPencilOutline} size="small" onClose={() => onClose()}>
  <ModalBody>
    <form
      id={form}
      class="flex flex-col gap-3 pb-4"
      data-testid="rename-session"
      onsubmit={(event) => {
        event.preventDefault();
        void rename();
      }}
    >
      <Field label="Title">
        <Input bind:value={title} maxlength={80} autocomplete="off" />
      </Field>
      <Text color="muted" size="small">The agent keeps the name you give it.</Text>
      {#if error}
        <Alert color="danger" size="small">{error}</Alert>
      {/if}
    </form>
  </ModalBody>
  <ModalFooter>
    <div class="flex w-full justify-end gap-2">
      <Button color="secondary" variant="ghost" shape="round" onclick={() => onClose()}>Cancel</Button>
      <Button type="submit" form={form} shape="round" disabled={!title.trim()} loading={saving}>Rename</Button>
    </div>
  </ModalFooter>
</Dialog>
