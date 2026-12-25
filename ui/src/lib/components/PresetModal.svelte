<script lang="ts">
  import { Alert, Button, Field, Input, ModalBody, ModalFooter, Text, Textarea } from '@immich/ui';
  import { mdiBookmarkOutline } from '@mdi/js';
  import { onMount } from 'svelte';
  import Dialog from './Dialog.svelte';
  import ModelField from './ModelField.svelte';
  import { api, type Preset, type PresetChange, type StartingGrant } from '#lib/api.ts';
  import { parseTags } from '#lib/presets.ts';

  /** Saves a preset: a new one, or `preset` again. Its grants are given as they stand (the new-session page's, or the
   * preset's own) and listed first, since a session started from it gets them all. */
  let {
    preset,
    initial,
    offerNew = false,
    onSaved,
    onClose,
  }: {
    /** The preset being edited, if any. */
    preset: Preset | null;
    initial: Omit<PresetChange, 'name'>;
    /** With `preset`, offers saving as a new one beside updating it. */
    offerNew?: boolean;
    onSaved: (preset: Preset) => void;
    onClose: () => void;
  } = $props();

  const form = 'save-preset';
  // Taken once, as the dialog opens: editing it is the dialog's own.
  // svelte-ignore state_referenced_locally
  let name = $state(preset?.name ?? '');
  // svelte-ignore state_referenced_locally
  let template = $state(initial.template);
  // svelte-ignore state_referenced_locally
  let model = $state(initial.model ?? '');
  // svelte-ignore state_referenced_locally
  let tags = $state(initial.tags.join(', '));
  let models = $state<{ value: string; name: string }[]>([]);
  let tokens = $state<Record<string, string>>({});
  let graphs = $state<Record<string, string>>({});
  let busy = $state(false);
  let error = $state<string | null>(null);

  onMount(() => {
    api.getSettings().then((settings) => (models = settings.models), () => {});
    api.listCredentials().then(
      (list) =>
        (tokens = Object.fromEntries(
          list
            .filter((credential) => credential.kind === 'github-user')
            .map((credential) => [credential.id, `${String(credential.config.login ?? '')} (${credential.name})`]),
        )),
      () => {},
    );
    api.listWorkGraphs().then((list) => (graphs = Object.fromEntries(list.map((graph) => [graph.id, graph.name]))), () => {});
  });

  /** A grant as the user reads it. */
  function describe(grant: StartingGrant): string {
    if (grant.capability === 'repo') {
      const as = grant.credential ? (tokens[grant.credential] ?? 'one of your tokens') : 'the GitHub App';
      const named = grant.params?.branches === 'named' ? ', naming its own branches' : '';
      return `${grant.params?.repo}, as ${as}${named}`;
    }
    if (grant.capability === 'work') {
      const graph = grant.params?.graph ?? '';
      return `work: ${graphs[graph] ?? graph} (${grant.params?.level ?? 'track'})`;
    }
    return grant.capability;
  }

  async function save(asNew: boolean) {
    if (busy || !name.trim()) return;
    busy = true;
    error = null;
    const change: PresetChange = {
      name: name.trim(),
      template,
      model: model.trim() || undefined,
      tags: parseTags(tags),
      grants: initial.grants,
      agent: initial.agent,
    };
    try {
      onSaved(preset && !asNew ? await api.replacePreset(preset.id, change) : await api.createPreset(change));
    } catch (e) {
      error = e instanceof Error ? e.message : String(e);
      busy = false;
    }
  }
</script>

<Dialog title={preset ? `Save ${preset.name}` : 'Save as preset'} icon={mdiBookmarkOutline} size="medium" {onClose}>
  <ModalBody>
    <form
      id={form}
      class="flex flex-col gap-3 pb-4"
      data-testid="preset-form"
      onsubmit={(event) => {
        event.preventDefault();
        void save(false);
      }}
    >
      <div class="flex flex-col gap-1" data-testid="preset-grants">
        <Text size="small" class="font-medium">A session started from it gets</Text>
        {#if initial.grants.length > 0}
          <ul class="list-disc ps-5 text-sm">
            {#each initial.grants as grant, i (i)}
              <li>{describe(grant)}</li>
            {/each}
          </ul>
        {:else}
          <Text color="muted" size="small">Only what every session gets.</Text>
        {/if}
        <Text color="muted" size="small">
          These are granted when you start a session from it. To change them, pick the preset on the new-session page, change
          them there, and save it again.
        </Text>
      </div>
      <Field label="Name">
        <Input bind:value={name} autocomplete="off" placeholder="Triage an issue" data-testid="preset-name" />
      </Field>
      <Field label="First message" description={'Where {text} stands, text given with the preset goes, such as a link.'}>
        <Textarea bind:value={template} rows={4} data-testid="preset-template" />
      </Field>
      <ModelField label="Model" bind:value={model} {models} unset="Your default" testid="preset-model" />
      <Field label="Tags">
        <Input bind:value={tags} autocomplete="off" placeholder="Separated by commas" data-testid="preset-tags" />
      </Field>
      {#if error}
        <Alert color="danger" size="small">{error}</Alert>
      {/if}
    </form>
  </ModalBody>
  <ModalFooter>
    <div class="flex w-full justify-end gap-2">
      <Button color="secondary" variant="ghost" shape="round" onclick={onClose}>Cancel</Button>
      {#if preset && offerNew}
        <Button color="secondary" variant="outline" shape="round" disabled={!name.trim() || busy} onclick={() => save(true)}>
          Save as new
        </Button>
      {/if}
      <Button type="submit" form={form} shape="round" disabled={!name.trim()} loading={busy}>
        {preset ? 'Update' : 'Save'}
      </Button>
    </div>
  </ModalFooter>
</Dialog>
