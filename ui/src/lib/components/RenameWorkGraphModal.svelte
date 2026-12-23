<script lang="ts">
  import { Alert, Button, Field, Input, ModalBody, ModalFooter } from '@immich/ui';
  import { mdiPencilOutline } from '@mdi/js';
  import Dialog from './Dialog.svelte';
  import { api, type WorkGraph } from '#lib/api.ts';

  /** Renames a work graph. Closes with the renamed graph, or nothing. */
  let { graph, onClose }: { graph: WorkGraph; onClose: (renamed?: WorkGraph) => void } = $props();

  const form = 'rename-work-graph';
  // svelte-ignore state_referenced_locally
  let name = $state(graph.name);
  let saving = $state(false);
  let error = $state<string | null>(null);
  const unchanged = $derived(!name.trim() || name.trim() === graph.name);

  async function rename() {
    if (unchanged || saving) return;
    saving = true;
    error = null;
    try {
      onClose(await api.renameWorkGraph(graph.id, name.trim()));
    } catch (e) {
      error = e instanceof Error ? e.message : String(e);
      saving = false;
    }
  }
</script>

<Dialog title="Rename work graph" icon={mdiPencilOutline} size="small" onClose={() => onClose()}>
  <ModalBody>
    <form
      id={form}
      class="flex flex-col gap-3 pb-4"
      data-testid="rename-work-graph"
      onsubmit={(event) => {
        event.preventDefault();
        void rename();
      }}
    >
      <Field label="Name">
        <Input bind:value={name} maxlength={100} autocomplete="off" />
      </Field>
      {#if error}
        <Alert color="danger" size="small">{error}</Alert>
      {/if}
    </form>
  </ModalBody>
  <ModalFooter>
    <div class="flex w-full justify-end gap-2">
      <Button color="secondary" variant="ghost" shape="round" onclick={() => onClose()}>Cancel</Button>
      <Button type="submit" form={form} shape="round" disabled={unchanged} loading={saving}>Rename</Button>
    </div>
  </ModalFooter>
</Dialog>
