<script lang="ts">
  import { Alert, Button, Field, Input, ModalBody, ModalFooter, Text } from '@immich/ui';
  import { mdiDeleteOutline } from '@mdi/js';
  import Dialog from './Dialog.svelte';
  import { api, type WorkGraph } from '#lib/api.ts';

  /**
   * Deletes a work graph with its items and history, for good: the owner types its name to confirm. Closes with
   * whether it was deleted.
   */
  let { graph, items, onClose }: { graph: WorkGraph; items: number; onClose: (deleted: boolean) => void } = $props();

  const form = 'delete-work-graph';
  let typed = $state('');
  let deleting = $state(false);
  let error = $state<string | null>(null);
  const confirmed = $derived(typed === graph.name);

  async function remove() {
    if (!confirmed || deleting) return;
    deleting = true;
    error = null;
    try {
      await api.deleteWorkGraph(graph.id);
      onClose(true);
    } catch (e) {
      error = e instanceof Error ? e.message : String(e);
      deleting = false;
    }
  }
</script>

<Dialog title="Delete work graph" icon={mdiDeleteOutline} size="small" closeOnEsc={!deleting} closeOnBackdropClick={!deleting} onClose={() => !deleting && onClose(false)}>
  <ModalBody>
    <form
      id={form}
      class="flex flex-col gap-3 pb-4"
      data-testid="delete-work-graph"
      onsubmit={(event) => {
        event.preventDefault();
        void remove();
      }}
    >
      <Text size="small">
        This deletes <strong>{graph.name}</strong> with its {items === 1 ? '1 item' : `${items} items`}, their links and
        history, and its autopilot settings and runs. It can't be undone. Sessions granted the graph can no longer use it.
      </Text>
      <Field label="Type the graph's name to confirm">
        <Input bind:value={typed} autocomplete="off" placeholder={graph.name} />
      </Field>
      {#if error}
        <Alert color="danger" size="small">{error}</Alert>
      {/if}
    </form>
  </ModalBody>
  <ModalFooter>
    <div class="flex w-full justify-end gap-2">
      <Button color="secondary" variant="ghost" shape="round" disabled={deleting} onclick={() => onClose(false)}>Cancel</Button>
      <Button type="submit" form={form} color="danger" shape="round" disabled={!confirmed} loading={deleting}>Delete</Button>
    </div>
  </ModalFooter>
</Dialog>
