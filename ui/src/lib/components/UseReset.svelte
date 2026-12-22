<script lang="ts">
  import { Button, modalManager } from '@immich/ui';
  import { mdiRestore } from '@mdi/js';
  import { api, ApiError, type Quota } from '#lib/api.ts';
  import { absoluteTime } from '#lib/format.ts';
  import { quotas } from '#lib/quotas.svelte.ts';
  import { NOT_ALLOWED, outcomeMessage, resetAllowed, resetToUse } from '#lib/resets.ts';

  /** "Use a reset" for a ChatGPT login that holds some: confirmed first, since a used reset can't be got back. */
  let { quota }: { quota: Quota } = $props();

  const reset = $derived(quota.banked_resets ? resetToUse(quota.banked_resets) : undefined);
  const allowed = $derived(resetAllowed(quota, reset));
  let using = $state(false);
  let result = $state<{ ok: boolean; text: string } | null>(null);
  /** The id of a use that failed without an answer: trying again sends it again, so at most one reset is used. */
  let pending = $state<{ id: string; credit?: string } | null>(null);

  const refills = $derived(reset?.clears?.length ? reset.clears.map((w) => w.replaceAll('_', ' ')).join(' and ') : "the login's limits");

  async function confirm() {
    const what = reset?.label ? `“${reset.label}”` : 'a reset';
    const expires = reset?.expires_at ? `, which expires ${absoluteTime(reset.expires_at)}` : '';
    const confirmed = await modalManager.showDialog({
      title: 'Use a reset?',
      prompt: `This uses ${what}${expires}, and refills ${refills} now. A used reset can't be got back.`,
      confirmText: 'Use it',
      icon: mdiRestore,
    });
    if (!confirmed) return;
    await send({ id: crypto.randomUUID(), credit: reset?.id });
  }

  async function send(request: { id: string; credit?: string }) {
    using = true;
    result = null;
    pending = null;
    try {
      const used = await api.useReset(quota.credential_id, request.id, request.credit);
      if (used.quota) quotas.apply(quota.credential_id, used.quota);
      result = outcomeMessage(used.outcome, used.windows_reset);
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      // The runtime refusing the request outright (4xx) used nothing; anything else may have.
      if (error instanceof ApiError && error.status < 500) {
        result = { ok: false, text: `No reset was used: ${message}` };
      } else {
        pending = request;
        result = { ok: false, text: `Couldn't tell whether a reset was used (${message}). Trying again uses at most one.` };
      }
    } finally {
      using = false;
    }
  }
</script>

<div class="flex flex-col gap-1" data-testid="use-reset">
  <div>
    {#if pending}
      <Button size="tiny" variant="outline" loading={using} disabled={using} onclick={() => send(pending!)} data-testid="use-reset-again"
        >Try again</Button
      >
    {:else}
      <Button size="tiny" variant="outline" loading={using} disabled={using || !allowed} onclick={confirm} data-testid="use-reset-button"
        >Use a reset</Button
      >
    {/if}
  </div>
  {#if !allowed && !pending}
    <span class="text-muted text-xs" data-testid="use-reset-not-allowed">{NOT_ALLOWED}</span>
  {/if}
  {#if result}
    <span class="text-xs {result.ok ? 'text-success' : 'text-danger'}" data-testid="use-reset-result">{result.text}</span>
  {/if}
</div>
