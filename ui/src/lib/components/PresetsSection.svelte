<script lang="ts">
  import { Alert, Heading, IconButton, LoadingSpinner, Text } from '@immich/ui';
  import { mdiPencilOutline, mdiTrashCanOutline } from '@mdi/js';
  import { onMount } from 'svelte';
  import { api, type Preset } from '#lib/api.ts';
  import PresetModal from './PresetModal.svelte';

  /** The user's session presets: saved ways to start a session, made here by editing one or on the new-session page. */
  let presets = $state<Preset[] | null>(null);
  let loadError = $state<string | null>(null);
  let actionError = $state<string | null>(null);
  let editing = $state<Preset | null>(null);

  const errorText = (e: unknown) => (e instanceof Error ? e.message : String(e));

  async function refresh() {
    try {
      presets = await api.listPresets();
      loadError = null;
    } catch (e) {
      loadError = errorText(e);
    }
  }

  onMount(() => {
    void refresh();
  });

  async function remove(preset: Preset) {
    actionError = null;
    try {
      await api.deletePreset(preset.id);
      await refresh();
    } catch (e) {
      actionError = errorText(e);
    }
  }
</script>

<section class="flex flex-col gap-3" data-testid="presets" aria-labelledby="presets-title">
  <div class="flex flex-col gap-1">
    <Heading tag="h2" size="tiny" id="presets-title">Presets</Heading>
    <Text color="muted" size="small">
      Saved ways to start a session: repositories and who acts there, grants, model, tags and a first message. Picking one
      on the <a href="/new" class="underline">new-session page</a> fills it in, and a session started from it gets its grants
      when you click Start. Save one there with "Save as preset".
    </Text>
  </div>

  {#if loadError}
    <Alert color="danger" size="small" title="Couldn't load your presets">{loadError}</Alert>
  {:else if presets === null}
    <div class="flex py-4"><LoadingSpinner /></div>
  {:else if presets.length === 0}
    <Text color="muted" size="small">You have no presets yet.</Text>
  {:else}
    <ul class="border-light-200 divide-light-200 divide-y rounded-xl border text-sm">
      {#each presets as preset (preset.id)}
        <li class="flex items-center gap-3 px-3 py-2" data-testid="preset">
          <span class="min-w-0 grow">
            <span class="font-medium">{preset.name}</span>
            <span class="text-muted">
              {preset.grants.length === 1 ? '1 grant' : `${preset.grants.length} grants`}{preset.model ? `, ${preset.model}` : ''}{preset.tags.length
                ? `, tagged ${preset.tags.join(', ')}`
                : ''}
            </span>
            {#if preset.template}
              <span class="text-muted block truncate text-xs" title={preset.template}>{preset.template}</span>
            {/if}
          </span>
          <IconButton
            icon={mdiPencilOutline}
            aria-label="Edit {preset.name}"
            variant="ghost"
            shape="round"
            size="small"
            color="secondary"
            onclick={() => (editing = preset)}
          />
          <IconButton
            icon={mdiTrashCanOutline}
            aria-label="Delete {preset.name}"
            variant="ghost"
            shape="round"
            size="small"
            color="danger"
            onclick={() => remove(preset)}
          />
        </li>
      {/each}
    </ul>
  {/if}
  {#if actionError}
    <Alert color="danger" size="small">{actionError}</Alert>
  {/if}
</section>

{#if editing}
  <PresetModal
    preset={editing}
    initial={editing}
    onClose={() => (editing = null)}
    onSaved={() => {
      editing = null;
      void refresh();
    }}
  />
{/if}
