<script lang="ts">
  import { Button, modalManager } from '@immich/ui';
  import { mdiRestore } from '@mdi/js';
  import { api, ApiError, type Quota } from '#lib/api.ts';
  import { absoluteTime } from '#lib/format.ts';
  import { quotas } from '#lib/quotas.svelte.ts';
  import { NOT_ALLOWED, outcomeMessage, resetAllowed, resetToUse } from '#lib/resets.ts';

  /**
   * "Use a reset" for a ChatGPT login: offered while it holds some, confirmed first, since a used reset can't be got back.
   * What a use came to, and trying one again, stay shown once the login holds none.
   */
  let { credentialId, quota }: { credentialId: string; quota: Quota | undefined } = $props();

  const holds = $derived((quota?.banked_resets?.count ?? 0) > 0);
  const reset = $derived(quota?.banked_resets ? resetToUse(quota.banked_resets) : undefined);
  const allowed = $derived(!quota || resetAllowed(quota, reset));
  let using = $state(false);
  let result = $state<{ ok: boolean; text: string } | null>(null);
  /** The request of a use that went unanswered: trying again sends it again, so at most one reset is used. */
  let pending = $state<{ id: string; credit: string } | null>(null);

  async function confirm() {
    // As shown: a quota change while the dialog is open doesn't change which reset is used. Only one listed and not
    // expired is offered, so the owner always sees the one ChatGPT spends.
    const shown = quota?.banked_resets ? resetToUse(quota.banked_resets) : undefined;
    if (!shown) return;
    const what = shown.label ? `“${shown.label}”` : 'a reset';
    const expires = shown.expires_at ? `, which expires ${absoluteTime(shown.expires_at)}` : '';
    const refills = shown.clears?.length ? shown.clears.map((w) => w.replaceAll('_', ' ')).join(' and ') : "the login's limits";
    const confirmed = await modalManager.showDialog({
      title: 'Use a reset?',
      prompt: `This uses ${what}${expires}, and refills ${refills} now. A used reset can't be got back.`,
      confirmText: 'Use it',
      icon: mdiRestore,
    });
    if (!confirmed) return;
    await send({ id: crypto.randomUUID(), credit: shown.id }, false);
  }

  /** `retry` is a request whose earlier try went unanswered: nothing said now settles whether that one used a reset. */
  async function send(request: { id: string; credit: string }, retry: boolean) {
    using = true;
    result = null;
    pending = null;
    try {
      const used = await api.useReset(credentialId, request.id, request.credit);
      if (used.quota) quotas.apply(credentialId, used.quota);
      result = outcomeMessage(used.outcome, used.windows_reset);
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      // The runtime or ChatGPT refusing it outright (4xx) used nothing this time; anything else may have.
      if (error instanceof ApiError && error.status < 500 && !retry) {
        result = { ok: false, text: `No reset was used: ${message}` };
      } else {
        pending = request;
        result = {
          ok: false,
          text: retry
            ? `Trying again failed (${message}), so whether the earlier try used a reset still isn't known. Trying again uses at most one.`
            : `Couldn't tell whether a reset was used (${message}). Trying again uses at most one.`,
        };
      }
    } finally {
      using = false;
    }
  }
</script>

{#if holds || pending || result}
  <div class="flex flex-col gap-1" data-testid="use-reset">
    {#if pending}
      <div>
        <Button size="tiny" variant="outline" loading={using} disabled={using} onclick={() => send(pending!, true)} data-testid="use-reset-again"
          >Try again</Button
        >
      </div>
    {:else if holds}
      <div>
        <Button
          size="tiny"
          variant="outline"
          loading={using}
          disabled={using || !reset || !allowed}
          onclick={confirm}
          data-testid="use-reset-button">Use a reset</Button
        >
      </div>
      {#if !reset}
        <span class="text-muted text-xs" data-testid="use-reset-unlisted"
          >ChatGPT hasn't listed this login's resets, so which one would be used isn't known; they're listed again with its next usage read.</span
        >
      {:else if !allowed}
        <span class="text-muted text-xs" data-testid="use-reset-not-allowed">{NOT_ALLOWED}</span>
      {/if}
    {/if}
    {#if result}
      <span class="text-xs {result.ok ? 'text-success' : 'text-danger'}" data-testid="use-reset-result">{result.text}</span>
    {/if}
  </div>
{/if}
