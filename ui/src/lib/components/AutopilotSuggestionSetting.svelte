<script lang="ts">
  import { Alert, Button, Field, Heading, Input, LoadingSpinner, Text, toastManager } from '@immich/ui';
  import { onMount } from 'svelte';
  import { api, type Settings } from '#lib/api.ts';
  import { quotas } from '#lib/quotas.svelte.ts';

  /** When a run is suggested by the quota meter before an account's weekly reset (ADR 32). */
  let settings = $state<Settings | null>(null);
  let loadError = $state<string | null>(null);
  let saving = $state(false);
  let hours = $state('');

  const hoursValue = $derived(/^\d+$/.test(hours.trim()) && Number(hours) <= 168 ? Number(hours) : NaN);
  const invalid = $derived(Number.isNaN(hoursValue));
  const changed = $derived(settings !== null && hoursValue !== settings.autopilot_suggest_hours);

  function load(loaded: Settings) {
    settings = loaded;
    hours = String(loaded.autopilot_suggest_hours);
  }

  onMount(async () => {
    try {
      load(await api.getSettings());
    } catch (e) {
      loadError = e instanceof Error ? e.message : String(e);
    }
  });

  async function save(event: SubmitEvent) {
    event.preventDefault();
    if (invalid || saving) return;
    saving = true;
    try {
      load(await api.updateSettings({ autopilot_suggest_hours: hoursValue }));
      void quotas.readSuggestions();
      toastManager.success('Saved when autopilot is suggested');
    } catch (e) {
      toastManager.danger({ title: "Couldn't save", description: e instanceof Error ? e.message : String(e) });
    } finally {
      saving = false;
    }
  }
</script>

<section class="flex flex-col gap-3" data-testid="autopilot-suggestion-setting" aria-labelledby="autopilot-suggestion-title">
  <div class="flex flex-col gap-1">
    <Heading tag="h2" size="tiny" id="autopilot-suggestion-title">Suggesting autopilot</Heading>
    <Text color="muted" size="small">
      What's left of a Claude account's week is lost when it resets. When the reset is near and any of it is left, the usage
      meter suggests an autopilot run on a graph that hands the account over, until the last window before the reset.
    </Text>
  </div>
  {#if loadError}
    <Alert color="danger" size="small" title="Couldn't load your settings">{loadError}</Alert>
  {:else if !settings}
    <div class="flex py-4"><LoadingSpinner /></div>
  {:else}
    <form class="flex flex-wrap items-end gap-3" onsubmit={save}>
      <div class="min-w-48 grow">
        <Field label="Reset within (hours)" description="0 never suggests one; at most 168." invalid={Number.isNaN(hoursValue)}>
          <Input bind:value={hours} inputmode="numeric" autocomplete="off" data-testid="autopilot-suggest-hours" />
        </Field>
      </div>
      <Button type="submit" shape="round" loading={saving} disabled={!changed || invalid}>Save</Button>
    </form>
  {/if}
</section>
