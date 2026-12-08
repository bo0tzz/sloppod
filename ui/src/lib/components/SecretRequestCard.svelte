<script lang="ts">
  import { Button, Icon } from '@immich/ui';
  import { mdiClose, mdiLockOutline } from '@mdi/js';
  import { onDestroy } from 'svelte';
  import type { SecretRequest } from '#lib/api.ts';
  import { absoluteTime, timeAgo } from '#lib/format.ts';
  import { browserSealer } from '#lib/sealers.ts';

  /**
   * A secret the agent asked for (ADR 36): a form of its own, unlike anything else in the chat. What's typed here is
   * sealed in this browser, by the sealer's module, to the keys shown, and only the sealed file is sent; the values are
   * kept nowhere but these inputs (no draft, no storage) and cleared once the file is sent or the form closes.
   */
  let {
    request,
    onSeal,
    onDecline,
  }: {
    request: SecretRequest;
    onSeal: (request: SecretRequest, sealed: string) => Promise<void>;
    onDecline: (request: SecretRequest, reason: string) => Promise<void>;
  } = $props();

  const open = $derived(request.state === 'open');
  let values = $state<Record<string, string>>({});
  let declining = $state(false);
  let reason = $state('');
  let busy = $state(false);
  let error = $state<string | null>(null);
  let showTemplate = $state(false);

  function clear() {
    values = {};
    empty = {};
  }
  onDestroy(clear);
  $effect(() => {
    if (!open) clear();
  });

  /** Fields the user means to leave empty, which a blank input alone doesn't say. */
  let empty = $state<Record<string, boolean>>({});
  const filled = $derived(request.fields.every((field) => empty[field.name] || (values[field.name] ?? '') !== ''));

  /** A long key (a post-quantum age recipient is about two thousand characters) shown by its start and end. */
  function folded(key: string): string {
    return key.length > 40 ? `${key.slice(0, 20)}…${key.slice(-12)}` : key;
  }

  async function seal() {
    busy = true;
    error = null;
    try {
      const sealer = browserSealer(request.sealer);
      if (!sealer) throw new Error(`this page has no ${request.sealer} sealer`);
      const typed = Object.fromEntries(
        request.fields.map((field) => [field.name, empty[field.name] ? '' : (values[field.name] ?? '')]),
      );
      const sealed = (await sealer).seal(request, typed);
      await onSeal(request, sealed);
      clear();
    } catch (cause) {
      // Nothing was sent: the values stay, to try again.
      error = `Couldn't seal it: ${cause instanceof Error ? cause.message : String(cause)}`;
    } finally {
      busy = false;
    }
  }

  async function decline() {
    busy = true;
    error = null;
    try {
      await onDecline(request, reason.trim());
      clear();
    } catch (cause) {
      error = `Couldn't decline it: ${cause instanceof Error ? cause.message : String(cause)}`;
    } finally {
      busy = false;
    }
  }

  const status = $derived(
    request.state === 'open'
      ? 'Secret requested'
      : request.state === 'declined'
        ? 'Declined'
        : request.state === 'withdrawn'
          ? 'Withdrawn'
          : request.delivery_error
            ? 'Sealed, not written'
            : request.delivered_at
              ? 'Sealed and written'
              : 'Sealed',
  );
</script>

<div
  class="flex flex-col gap-3 rounded-2xl border-2 border-dashed px-4 py-3 text-left {open
    ? 'border-warning/60 bg-warning/5'
    : 'border-light-200 bg-light-50 text-muted'}"
  data-testid="secret-card"
  data-state={request.state}
>
  <div class="flex items-center gap-2 text-xs {open ? 'text-warning' : 'text-muted'}">
    <Icon icon={mdiLockOutline} size="1.2em" aria-hidden />
    <span class="font-medium" data-testid="secret-status">{status}</span>
    <span class="text-muted">· {request.sealer}</span>
    <time class="text-muted" datetime={request.created_at} title={absoluteTime(request.created_at)}>
      {timeAgo(request.created_at)}
    </time>
  </div>
  <p class="text-sm">
    For <code class="font-mono">{request.path}</code> in <code class="font-mono">{request.repo}</code>.
    {#if open}
      What you type here is sealed in this browser and only the sealed file is sent: not to the agent, the chat or
      sloppod's runtime.
    {/if}
  </p>
  <div class="flex flex-col gap-1 text-xs" data-testid="secret-keys">
    <span>
      Sealed to {request.keys.keys.length}
      {request.keys.keys.length === 1 ? 'key' : 'keys'} from
      {#if request.keys.source.url}
        <a class="underline" href={request.keys.source.url} target="_blank" rel="noopener noreferrer">{request.keys.source.description}</a>
      {:else}
        {request.keys.source.description}
      {/if}
    </span>
    <ul class="flex flex-col gap-0.5 font-mono">
      {#each request.keys.keys as key (key)}
        <li title={key} data-testid="secret-key">{folded(key)}</li>
      {/each}
    </ul>
  </div>
  {#if open}
    <form
      class="flex flex-col gap-3"
      autocomplete="off"
      onsubmit={(event) => {
        event.preventDefault();
        if (filled && !busy) void seal();
      }}
    >
      {#each request.fields as field (field.name)}
        <div class="flex flex-col gap-1">
        <label class="flex flex-col gap-1 text-sm">
          <span class="font-medium">{field.label}</span>
          {#if field.description}
            <span class="text-muted text-xs">{field.description}</span>
          {/if}
          {#if field.multiline}
            <!-- A textarea can't be a password field; the text is masked as one would be. -->
            <textarea
              class="secret-masked border-light-300 bg-light rounded-lg border px-3 py-2 font-mono text-xs"
              rows="4"
              autocomplete="off"
              autocapitalize="off"
              spellcheck="false"
              data-testid="secret-field-{field.name}"
              disabled={empty[field.name]}
              value={values[field.name] ?? ''}
              oninput={(event) => (values[field.name] = event.currentTarget.value)}
            ></textarea>
          {:else}
            <input
              type="password"
              class="border-light-300 bg-light rounded-lg border px-3 py-2 font-mono text-sm"
              autocomplete="off"
              data-testid="secret-field-{field.name}"
              disabled={empty[field.name]}
              value={values[field.name] ?? ''}
              oninput={(event) => (values[field.name] = event.currentTarget.value)}
            />
          {/if}
        </label>
        <label class="text-muted flex items-center gap-1 text-xs">
          <input type="checkbox" class="accent-primary" data-testid="secret-empty-{field.name}" bind:checked={empty[field.name]} />
          Leave it empty
        </label>
        </div>
      {/each}
      <div>
        <button type="button" class="text-muted text-xs underline" onclick={() => (showTemplate = !showTemplate)}>
          {showTemplate ? 'Hide' : 'Show'} the file it fills in
        </button>
        {#if showTemplate}
          <pre class="bg-light-100 border-light-200 mt-1 max-h-64 overflow-auto rounded-lg border px-3 py-2 font-mono text-xs" data-testid="secret-template">{request.template}</pre>
        {/if}
      </div>
      {#if declining}
        <label class="flex flex-col gap-1 text-sm">
          <span class="text-muted text-xs">Why, for the agent (optional)</span>
          <input
            class="border-light-300 bg-light rounded-lg border px-3 py-2 text-sm"
            data-testid="secret-decline-reason"
            bind:value={reason}
          />
        </label>
      {/if}
      <div class="flex items-center gap-2">
        {#if declining}
          <Button size="small" shape="round" color="secondary" loading={busy} onclick={decline} data-testid="secret-decline-confirm">
            Decline
          </Button>
          <Button size="small" shape="round" variant="ghost" onclick={() => (declining = false)}>Back</Button>
        {:else}
          <Button type="submit" size="small" shape="round" leadingIcon={mdiLockOutline} disabled={!filled} loading={busy} data-testid="secret-seal">
            Seal and send
          </Button>
          <Button size="small" shape="round" variant="ghost" leadingIcon={mdiClose} onclick={() => (declining = true)} data-testid="secret-decline">
            Decline
          </Button>
        {/if}
      </div>
    </form>
  {:else if request.reason}
    <p class="text-sm" data-testid="secret-reason">{request.state === 'withdrawn' ? 'Withdrawn' : 'Declined'}: {request.reason}</p>
  {:else if request.delivery_error}
    <p class="text-danger text-sm" data-testid="secret-delivery-error">{request.delivery_error}</p>
  {/if}
  {#if error}
    <p class="text-danger text-xs" data-testid="secret-error">{error}</p>
  {/if}
</div>

<style>
  .secret-masked {
    -webkit-text-security: disc;
  }
</style>
