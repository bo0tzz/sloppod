<script lang="ts">
  import { Button, IconButton, Select, toastManager } from '@immich/ui';
  import { mdiClose, mdiImagePlus, mdiPencilOutline, mdiSend, mdiSteering, mdiStop } from '@mdi/js';
  import { configSelectOptions } from '#lib/presentation.ts';
  import { CONTEXT_FULL, tokens } from '#lib/format.ts';
  import { api } from '#lib/api.ts';
  import { ConnectionClosedError } from '#lib/acp/connection.ts';
  import { queuedText, type QueuedMessage, type SessionView } from '#lib/session.svelte.ts';
  import { loadDraft, saveDraft, type Outgoing } from '#lib/drafts.ts';
  import { attach, attachmentSrc, imageLink, linkedImage, MAX_IMAGES, type Attachment } from '#lib/images.ts';
  import Composer from './Composer.svelte';

  let { view, onSend }: { view: SessionView; /** Called when a message is sent, so the chat can scroll to it (#48). */ onSend?: () => void } = $props();

  // Kept across a page reload, per session. The route remounts this per session, so the first id is the one.
  // svelte-ignore state_referenced_locally
  let text = $state(loadDraft(view.id));
  $effect(() => saveDraft(view.id, text));
  let textarea = $state<HTMLTextAreaElement | null>(null);
  // Not kept across a reload: they're only in the box until sent.
  let images = $state<Attachment[]>([]);
  let attaching = $state(0);
  let picker = $state<HTMLInputElement | null>(null);

  const phase = $derived(view.session?.phase);
  // While the agent is starting or coming back, the runtime queues prompts and runs them as one turn.
  const queued = $derived(phase === 'starting' || phase === 'disconnected');
  // While a turn runs, sending queues the message for the next turn; each queued message can be steered in,
  // edited or removed.
  const working = $derived(!queued && view.turnRunning);
  let steeringId = $state<string | null>(null);
  let removingId = $state<string | null>(null);

  const blockedReason = $derived.by(() => {
    if (phase === 'stopped') {
      return 'This session has stopped for good: a message does not start it again. Start a new session to carry on.';
    }
    return null;
  });
  const queuedHint = $derived(
    view.connection !== 'open'
      ? "Reconnecting… messages send once it's back."
      : phase === 'starting'
      ? 'The agent is starting; messages are queued.'
      : phase === 'disconnected'
        ? 'The agent is reconnecting; messages are queued.'
        : null,
  );
  // Past it, every message re-reads a long context: a fresh session is cheaper for the next task (#508).
  const contextHint = $derived(
    (view.session?.context?.used ?? 0) >= CONTEXT_FULL
      ? `This session's context is at ${tokens(view.session?.context?.used ?? 0)} tokens, and every message re-reads all of it. Start a fresh session for the next task.`
      : null,
  );
  const canSend = $derived(!blockedReason && attaching === 0 && (text.trim().length > 0 || images.length > 0));

  const model = $derived(phase === 'stopped' ? undefined : view.model);
  // The user's endpoints' models (#461), offered next to the agent's own; Claude Code runs on them. The agent's own, as a
  // session of it on them offered them, for a session on an endpoint's model: its agent offers its aliases with the
  // endpoint's model behind each, which aren't a choice.
  let endpointModels = $state<{ value: string; label: string }[]>([]);
  let ownModels = $state<{ value: string; label: string }[]>([]);
  $effect(() => {
    const agent = view.session?.agent;
    if (agent !== 'claude-code') return;
    api.getSettings().then((settings) => {
      const options = (models: { value: string; name: string }[]) =>
        models.map((entry) => ({ value: entry.value, label: entry.name }));
      endpointModels = options(settings.models).filter((option) => option.value.startsWith('endpoint:'));
      ownModels = options(settings.agent_models?.[agent] ?? []);
    }, () => {});
  });
  const onEndpoint = $derived(view.session?.model?.startsWith('endpoint:') ?? false);
  const modelOptions = $derived(
    model?.type === 'select'
      ? [...(onEndpoint ? ownModels : configSelectOptions(model.options)), ...endpointModels]
      : [],
  );
  // A model that needs the agent started again applies to the next message; until then the session says which it is.
  const pendingModel = $derived(view.session?.pending_model);
  // On an endpoint's model, the agent's own picker doesn't know it: the session says which it is.
  const modelValue = $derived(
    pendingModel ??
      (onEndpoint ? view.session?.model : model?.type === 'select' ? model.currentValue : undefined),
  );

  const unusualStops: Record<string, string> = {
    max_tokens: 'The agent hit its token limit.',
    max_turn_requests: 'The agent hit its limit of model requests for one turn.',
    refusal: 'The agent refused to continue.',
  };

  function errorMessage(error: unknown) {
    return error instanceof Error ? error.message : String(error);
  }

  /** Puts a message back in the box, after any draft there, e.g. one that didn't arrive. */
  function putBack(message: Outgoing) {
    if (message.text) text = text.trim() ? `${text.trimEnd()}\n\n${message.text}` : message.text;
    images = [...images, ...(message.images ?? [])];
    dismiss(message.id);
    textarea?.focus();
  }

  function dismiss(id: string) {
    view.undelivered = view.undelivered.filter((message) => message.id !== id);
  }

  /** What a message says, for the one-line lists of messages waiting or not delivered. */
  function outline(message: Outgoing) {
    const count = message.images?.length ?? 0;
    const pictures = count === 1 ? 'an image' : `${count} images`;
    if (!count) return message.text;
    return message.text ? `${message.text} (with ${pictures})` : `(${pictures})`;
  }

  /** Additions run one after another, so each appends to the list as it is when its image is ready. */
  let adding: Promise<void> = Promise.resolve();

  function addImages(files: File[]) {
    // Images still being prepared count against the limit too.
    const room = MAX_IMAGES - images.length - attaching;
    if (files.length > room) {
      toastManager.warning({ title: `A message can carry up to ${MAX_IMAGES} images` });
    }
    const taken = files.slice(0, Math.max(0, room));
    attaching += taken.length;
    adding = adding.then(async () => {
      for (const file of taken) {
        try {
          const image = await attach(file);
          images = [...images, image];
        } catch (error) {
          toastManager.danger({ title: "Couldn't add the image", description: errorMessage(error) });
        } finally {
          attaching--;
        }
      }
    });
    textarea?.focus();
  }

  function picked(event: Event) {
    const input = event.currentTarget as HTMLInputElement;
    void addImages([...(input.files ?? [])]);
    input.value = '';
  }

  /** A message that's only a link to an image goes as that image (#282); anything else, or a link that can't be
   * fetched, as it was written. */
  async function embedLink(content: string): Promise<Attachment[]> {
    const link = view.imagesSupported ? imageLink(content) : null;
    if (!link) return [];
    attaching++;
    try {
      const image = await linkedImage(link);
      return image ? [image] : [];
    } catch (error) {
      toastManager.warning({ title: "Sent the link, not the image: it couldn't be fetched", description: errorMessage(error) });
      return [];
    } finally {
      attaching--;
    }
  }

  /** Sends the message and returns once it's on its way: its turn's outcome arrives later, as a toast if it went
   * wrong. */
  async function send() {
    if (!canSend) return;
    const written = text.trim();
    const attached = images;
    const embedded = attached.length ? [] : await embedLink(written);
    const content = embedded.length ? '' : written;
    const sent = embedded.length ? embedded : attached;
    // What was written or added while a link was fetched stays in the box.
    if (text.trim() === written) text = '';
    images = images.filter((image) => !attached.includes(image));
    const id = crypto.randomUUID();
    const message: Outgoing = { id, text: content, ...(sent.length ? { images: sent } : {}) };
    onSend?.();
    if (view.connection !== 'open') {
      view.sendWhenConnected(message);
      textarea?.focus();
      return;
    }
    view.prompt(message).then(
      (stopReason) => {
        if (stopReason && stopReason in unusualStops) {
          toastManager.warning({ title: 'The turn ended early', description: unusualStops[stopReason] });
        }
      },
      (error) => {
        // A dropped connection is the session view's to settle once it has reloaded.
        if (error instanceof ConnectionClosedError) return;
        if (!view.received(id) && !text && images.length === 0) {
          text = content;
          images = sent;
        }
        toastManager.danger({ title: "Couldn't send the prompt", description: errorMessage(error) });
      },
    );
    textarea?.focus();
  }

  async function steer(id: string) {
    steeringId = id;
    try {
      await view.steerQueued(id);
    } catch (error) {
      toastManager.danger({ title: "Couldn't steer the agent", description: errorMessage(error) });
    } finally {
      steeringId = null;
    }
  }

  // The box only holds text, so editing a message with anything else in it would lose that.
  const editable = (message: QueuedMessage) => message.prompt.every((block) => block.type === 'text');

  /** Takes a queued message out of the queue; with `edit`, into the box, after any draft there. */
  async function unqueue(message: QueuedMessage, edit: boolean) {
    removingId = message.id;
    try {
      const prompt = await view.removeQueued(message.id);
      if (edit) putBack({ id: message.id, text: queuedText({ id: message.id, prompt }) });
    } catch (error) {
      // It may have been taken out before the connection dropped: rather than lose it, it's in the box, and if it
      // wasn't taken out it shows in the queue again once the session reloads.
      if (edit && error instanceof ConnectionClosedError) putBack({ id: message.id, text: queuedText(message) });
      else toastManager.danger({ title: "Couldn't take the message back", description: errorMessage(error) });
    } finally {
      removingId = null;
    }
  }

  function editLastQueued() {
    const last = view.queue.at(-1);
    if (last && editable(last) && removingId === null) unqueue(last, true);
  }

  // Esc stops the turn like the Stop button, unless an open dialog, menu or list is the one it should close.
  function onWindowKeydown(event: KeyboardEvent) {
    if (event.key !== 'Escape' || event.defaultPrevented || event.isComposing || !working) return;
    if (document.querySelector('[role="dialog"], [role="alertdialog"], [role="menu"], [role="listbox"]')) return;
    event.preventDefault();
    view.cancel();
  }

  async function setModel(value: string) {
    if (model?.type !== 'select' || value === modelValue) return;
    try {
      await view.setConfigOption('model', value);
    } catch (error) {
      toastManager.danger({ title: "Couldn't switch the model", description: errorMessage(error) });
    }
  }
</script>

<svelte:window onkeydown={onWindowKeydown} />

{#if view.undelivered.length > 0}
  <div class="border-light-200 shrink-0 border-t px-3 pt-2" data-testid="undelivered-messages">
    <ul class="mx-auto flex w-full max-w-3xl flex-col gap-1">
      {#each view.undelivered as message (message.id)}
        <li class="bg-danger/10 flex items-center gap-2 rounded-xl px-3 py-1.5 text-sm" data-testid="undelivered-message">
          <span class="text-danger shrink-0 text-xs">Didn't arrive</span>
          <span class="min-w-0 grow truncate" title={outline(message)}>{outline(message)}</span>
          <Button size="tiny" shape="round" variant="outline" onclick={() => putBack(message)}>Put back</Button>
          <Button size="tiny" shape="round" variant="ghost" color="secondary" onclick={() => dismiss(message.id)}>
            Dismiss
          </Button>
        </li>
      {/each}
    </ul>
  </div>
{/if}

{#if view.unsent.length > 0}
  <div class="border-light-200 shrink-0 border-t px-3 pt-2" data-testid="unsent-messages">
    <ul class="mx-auto flex w-full max-w-3xl flex-col gap-1">
      {#each view.unsent as message (message.id)}
        <li class="bg-light-100 flex items-center gap-2 rounded-xl px-3 py-1.5 text-sm" data-testid="unsent-message">
          <span class="text-muted shrink-0 text-xs">Waiting for the connection</span>
          <span class="min-w-0 grow truncate" title={outline(message)}>{outline(message)}</span>
        </li>
      {/each}
    </ul>
  </div>
{/if}

{#if view.queue.length > 0}
  <div class="border-light-200 shrink-0 border-t px-3 pt-2" data-testid="queued-messages">
    <ul class="mx-auto flex w-full max-w-3xl flex-col gap-1">
      {#each view.queue as message (message.id)}
        <li class="bg-light-100 flex items-center gap-2 rounded-xl px-3 py-1.5 text-sm" data-testid="queued-message">
          <span class="text-muted shrink-0 text-xs">Queued</span>
          <span class="min-w-0 grow truncate" title={queuedText(message)}>{queuedText(message)}</span>
          {#if view.steeringSupported}
            <Button
              size="tiny"
              shape="round"
              color="warning"
              variant="outline"
              leadingIcon={mdiSteering}
              loading={steeringId === message.id}
              disabled={steeringId !== null}
              onclick={() => steer(message.id)}
            >
              Steer
            </Button>
          {/if}
          {#if editable(message)}
            <Button
              size="tiny"
              shape="round"
              variant="outline"
              leadingIcon={mdiPencilOutline}
              title="Edit (↑ in an empty box edits the last one)"
              disabled={removingId !== null}
              onclick={() => unqueue(message, true)}
            >
              Edit
            </Button>
          {/if}
          <IconButton
            size="tiny"
            shape="round"
            variant="ghost"
            color="secondary"
            icon={mdiClose}
            aria-label="Remove"
            loading={removingId === message.id}
            disabled={removingId !== null}
            onclick={() => unqueue(message, false)}
          />
        </li>
      {/each}
    </ul>
  </div>
{/if}

<Composer
  bind:text
  bind:ref={textarea}
  label="Prompt"
  placeholder={working ? 'Queue a message for when the agent is done…' : 'Message the agent…'}
  sendLabel="Send"
  sendIcon={mdiSend}
  sendColor="primary"
  {canSend}
  onSend={send}
  onRecall={editLastQueued}
  onFiles={view.imagesSupported ? addImages : undefined}
  attachments={images.length > 0 || attaching > 0 ? attachments : undefined}
  notice={blockedReason || queuedHint || contextHint ? notice : undefined}
>
  {#snippet leading()}
    {#if view.imagesSupported}
      <input bind:this={picker} type="file" accept="image/*" multiple hidden onchange={picked} data-testid="image-picker" />
      <IconButton
        size="small"
        shape="round"
        variant="ghost"
        color="secondary"
        icon={mdiImagePlus}
        aria-label="Add images"
        title="Add images (or paste or drop them)"
        disabled={images.length >= MAX_IMAGES}
        onclick={() => picker?.click()}
      />
    {/if}
    {#if model?.type === 'select' && modelOptions.length > 0}
      <div class="w-40 shrink-0 sm:w-48" data-testid="model-select">
        <Select size="tiny" options={modelOptions} value={modelValue} onChange={setModel} title={model.name} />
        {#if pendingModel}
          <p class="mt-0.5 text-xs text-muted" data-testid="model-pending">Applies to your next message</p>
        {/if}
      </div>
    {/if}
  {/snippet}
  {#snippet trailing()}
    {#if working}
      <Button
        size="small"
        shape="round"
        color="danger"
        variant="outline"
        leadingIcon={mdiStop}
        title="Stop (Esc)"
        onclick={() => view.cancel()}
      >
        Stop
      </Button>
    {/if}
  {/snippet}
</Composer>

{#snippet notice()}
  <span class="text-muted" data-testid="composer-hint">{blockedReason ?? queuedHint ?? contextHint}</span>
{/snippet}

{#snippet attachments()}
  <ul class="flex flex-wrap gap-2" data-testid="attachments">
    {#each images as image, index (index)}
      <li class="border-light-200 relative size-16 overflow-hidden rounded-lg border" data-testid="attachment">
        <img src={attachmentSrc(image)} alt="Attached image {index + 1}" class="size-full object-cover" />
        <IconButton
          size="tiny"
          shape="round"
          color="secondary"
          icon={mdiClose}
          aria-label="Remove image {index + 1}"
          class="absolute top-0.5 right-0.5"
          onclick={() => (images = images.filter((_, i) => i !== index))}
        />
      </li>
    {/each}
    {#if attaching > 0}
      <li class="border-light-200 text-muted flex size-16 items-center justify-center rounded-lg border text-xs">Adding…</li>
    {/if}
  </ul>
{/snippet}
