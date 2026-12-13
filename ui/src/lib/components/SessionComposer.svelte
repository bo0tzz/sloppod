<script lang="ts">
  import { Button, Icon, IconButton, Select, toastManager } from '@immich/ui';
  import { mdiClose, mdiPencilOutline, mdiRestart, mdiSend, mdiSteering, mdiStop } from '@mdi/js';
  import { configSelectOptions } from '#lib/presentation.ts';
  import { CONTEXT_FULL, tokens } from '#lib/format.ts';
  import { api } from '#lib/api.ts';
  import { ConnectionClosedError, RpcError, UNAVAILABLE } from '#lib/acp/connection.ts';
  import { queuedText, quietMinutes, quietText, type QueuedMessage, type SessionView } from '#lib/session.svelte.ts';
  import { loadDraft, saveDraft, type Outgoing } from '#lib/drafts.ts';
  import { Attachments } from '#lib/attachments.svelte.ts';
  import AttachmentList from './AttachmentList.svelte';
  import FilePicker from './FilePicker.svelte';
  import FileChip from './FileChip.svelte';
  import { asUpload, linkedFile, MAX_FILES } from '#lib/files.ts';
  import type { ContentBlock } from '#lib/acp/types.ts';
  import { MAX_IMAGES } from '#lib/images.ts';
  import Composer from './Composer.svelte';

  let { view, onSend }: { view: SessionView; /** Called when a message is sent, so the chat can scroll to it (#48). */ onSend?: () => void } = $props();

  // Kept across a page reload, per session. The route remounts this per session, so the first id is the one.
  // svelte-ignore state_referenced_locally
  let text = $state(loadDraft(view.id));
  $effect(() => saveDraft(view.id, text));
  let textarea = $state<HTMLTextAreaElement | null>(null);
  // Not kept across a reload: they're only in the box until sent.
  const attachments = new Attachments(
    (file, onProgress, signal) => api.uploadFile(view.id, file, onProgress, signal),
    () => view.imagesSupported,
  );

  const phase = $derived(view.session?.phase);
  // While the agent is starting or coming back, the runtime queues prompts and runs them as one turn.
  const queued = $derived(phase === 'starting' || phase === 'disconnected');
  // While a turn runs, sending queues the message for the next turn; each queued message can be steered in,
  // edited or removed.
  const working = $derived(!queued && view.turnRunning);
  let now = $state(Date.now());
  $effect(() => {
    const timer = setInterval(() => (now = Date.now()), 30_000);
    return () => clearInterval(timer);
  });
  // `now` ticks it; the clock is read afresh, so a session pushed between ticks is measured from now.
  const quiet = $derived.by(() => (void now, working ? quietMinutes(view.session ?? undefined, Date.now()) : null));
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
  const canSend = $derived(
    // An edit (#47) is text alone: the box holds the message's text, and the draft's attachments wait for after it.
    !blockedReason &&
      (view.editing
        ? text.trim().length > 0
        : attachments.ready && (text.trim().length > 0 || !attachments.empty)),
  );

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

  let restarting = $state(false);
  async function restartAgent() {
    restarting = true;
    try {
      await api.restartAgent(view.id);
    } catch (error) {
      toastManager.danger({ title: "Couldn't restart the agent", description: errorMessage(error) });
    } finally {
      restarting = false;
    }
  }

  /** Whether what a message carries fits in the box beside what's there; says so if not. */
  function fits(message: Outgoing) {
    const images = attachments.images.length + (message.images?.length ?? 0);
    const files = attachments.files.length + (message.files?.length ?? 0);
    if (images <= MAX_IMAGES && files <= MAX_FILES) return true;
    toastManager.warning({
      title: "It doesn't fit in the box",
      description: `A message carries up to ${MAX_IMAGES} images and ${MAX_FILES} files: send or remove some of what's there first.`,
    });
    return false;
  }

  /** Puts a message back in the box, after any draft there, e.g. one that didn't arrive. */
  function putBack(message: Outgoing) {
    if (!fits(message)) return;
    if (message.text) text = text.trim() ? `${text.trimEnd()}\n\n${message.text}` : message.text;
    attachments.putBack(message);
    dismiss(message.id);
    textarea?.focus();
  }

  function dismiss(id: string) {
    view.undelivered = view.undelivered.filter((message) => message.id !== id);
  }

  /** What a message says, for the one-line lists of messages waiting or not delivered. */
  function outline(message: Outgoing) {
    const count = (things: unknown[] | undefined, one: string, many: string) =>
      !things?.length ? [] : [things.length === 1 ? one : `${things.length} ${many}`];
    const carried = [...count(message.images, 'an image', 'images'), ...count(message.files, 'a file', 'files')].join(' and ');
    if (!carried) return message.text;
    return message.text ? `${message.text} (with ${carried})` : `(${carried})`;
  }

  function addFiles(files: File[]) {
    attachments.add(files);
    textarea?.focus();
  }

  // Editing the latest message (#47): its text goes in the box, and the draft there waits until the edit is sent or
  // given up.
  let stashed: string | null = null;
  let editingId: string | null = null;
  $effect(() => {
    const editing = view.editing;
    if (!editing || editing.messageId === editingId) return;
    if (editingId === null) stashed = text;
    editingId = editing.messageId;
    text = editing.text;
    textarea?.focus();
  });

  /** Leaves the edit: the draft from before it goes back in the box. */
  function stopEditing(restore: boolean) {
    if (restore || !text.trim()) text = stashed ?? '';
    else if (stashed?.trim()) text = `${text.trimEnd()}\n\n${stashed}`;
    stashed = null;
    editingId = null;
    view.editing = null;
  }

  /** Sends the box as the edit of the message (#47). On failure the edited text goes back in the box. */
  function sendEdit(edits: string) {
    const written = text.trim();
    const message: Outgoing = { id: crypto.randomUUID(), text: written };
    text = '';
    stopEditing(false);
    onSend?.();
    view.editMessage(edits, message).then(
      (stopReason) => {
        if (stopReason && stopReason in unusualStops) {
          toastManager.warning({ title: 'The turn ended early', description: unusualStops[stopReason] });
        }
      },
      (error) => {
        if (view.received(message.id)) return;
        // Back in the box as the edit it was, for the user to send again or give up.
        view.editing = { messageId: edits, text: written };
        toastManager.danger({ title: "Couldn't edit the message", description: errorMessage(error) });
      },
    );
    textarea?.focus();
  }

  /** Sends the message and returns once it's on its way: its turn's outcome arrives later, as a toast if it went
   * wrong. */
  async function send() {
    if (!canSend) return;
    if (view.editing) return sendEdit(view.editing.messageId);
    const written = text.trim();
    const attached = attachments.images;
    const files = attachments.uploads;
    const embedded =
      attached.length || files.length || !view.imagesSupported ? [] : await attachments.embedLink(written);
    const content = embedded.length ? '' : written;
    const sent = embedded.length ? embedded : attached;
    // What was written or added while a link was fetched stays in the box.
    if (text.trim() === written) text = '';
    attachments.sent({ images: attached, files });
    const id = crypto.randomUUID();
    const message: Outgoing = {
      id,
      text: content,
      ...(sent.length ? { images: sent } : {}),
      ...(files.length ? { files: $state.snapshot(files) } : {}),
    };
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
        // The agent's link dropped (a restart) with the message in hand: the runtime keeps it for the agent's return.
        if (error instanceof RpcError && error.code === UNAVAILABLE && view.received(id)) return;
        if (!view.received(id)) {
          // Back in the box if that's empty; otherwise listed as not arrived, to put back once there's room.
          if (!text && attachments.empty) {
            text = content;
            attachments.putBack({ images: sent, files });
          } else {
            view.undelivered.push(message);
          }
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

  // The box holds text and uploaded files, so editing a message with anything else in it (images) would lose that.
  const editable = (message: QueuedMessage) =>
    message.prompt.every((block) => block.type === 'text' || linkedFile(block) !== null);

  /** A queued message as it goes back in the box. */
  const backInBox = (id: string, prompt: ContentBlock[]): Outgoing => {
    const files = prompt.flatMap((block) => {
      const file = linkedFile(block);
      return file ? [asUpload(file)] : [];
    });
    return { id, text: queuedText({ id, prompt }), ...(files.length ? { files } : {}) };
  };

  /** Takes a queued message out of the queue; with `edit`, into the box, after any draft there. */
  async function unqueue(message: QueuedMessage, edit: boolean) {
    if (edit && !fits(backInBox(message.id, message.prompt))) return;
    removingId = message.id;
    try {
      const prompt = await view.removeQueued(message.id);
      if (edit) putBack(backInBox(message.id, prompt));
    } catch (error) {
      // It may have been taken out before the connection dropped: rather than lose it, it's in the box, and if it
      // wasn't taken out it shows in the queue again once the session reloads.
      if (edit && error instanceof ConnectionClosedError) putBack(backInBox(message.id, message.prompt));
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

{#if quiet !== null}
  <div class="border-light-200 shrink-0 border-t px-3 pt-2" data-testid="agent-quiet">
    <div class="bg-warning/10 mx-auto flex w-full max-w-3xl items-center gap-2 rounded-xl px-3 py-1.5 text-sm">
      <span class="text-warning-700 min-w-0 grow">
        {quietText(quiet)}{view.session?.doing?.kind === 'tool' ? ` (last: ${view.session.doing.text})` : ''}.
      </span>
      <Button
        size="tiny"
        shape="round"
        variant="outline"
        leadingIcon={mdiRestart}
        loading={restarting}
        title="Restart the agent in its pod: it's told, and carries on where it left off"
        onclick={restartAgent}
      >
        Restart the agent
      </Button>
    </div>
  </div>
{/if}

{#if view.steering.length > 0}
  <div class="border-light-200 shrink-0 border-t px-3 pt-2" data-testid="steering-messages">
    <ul class="mx-auto flex w-full max-w-3xl flex-col gap-1">
      {#each view.steering as message (message.id)}
        <li class="bg-light-100 flex items-center gap-2 rounded-xl px-3 py-1.5 text-sm" data-testid="steering-message">
          <span class="text-muted shrink-0 text-xs">Steered in, waiting for the agent</span>
          {@render queuedContent(message)}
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
          {@render queuedContent(message)}
          {#if view.steeringSupported && !message.edits}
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

{#if view.editing}
  <div class="border-light-200 shrink-0 border-t px-3 pt-2" data-testid="editing-message">
    <div class="bg-primary/10 mx-auto flex w-full max-w-3xl items-center gap-2 rounded-xl px-3 py-1.5 text-sm">
      <Icon icon={mdiPencilOutline} aria-hidden class="text-primary shrink-0" />
      <span class="min-w-0 grow">
        Editing your last message. Sending replaces it{working ? ', and stops the reply to it' : ''}; the agent is told, and
        keeps what it did.
      </span>
      <Button size="tiny" shape="round" variant="ghost" color="secondary" onclick={() => stopEditing(true)}>Cancel</Button>
    </div>
  </div>
{/if}

<Composer
  bind:text
  bind:ref={textarea}
  label="Prompt"
  placeholder={working ? 'Queue a message for when the agent is done…' : 'Message the agent…'}
  sendLabel={view.editing ? 'Send edit' : 'Send'}
  sendIcon={mdiSend}
  sendColor="primary"
  {canSend}
  onSend={send}
  onRecall={editLastQueued}
  onFiles={view.editing ? undefined : addFiles}
  attachments={!view.editing && !attachments.empty ? attachmentList : undefined}
  notice={blockedReason || queuedHint || contextHint ? notice : undefined}
>
  {#snippet leading()}
    {#if !view.editing}
      <FilePicker {attachments} onPicked={() => textarea?.focus()} />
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

{#snippet attachmentList()}
  <AttachmentList {attachments} />
{/snippet}

{#snippet queuedContent(message: QueuedMessage)}
  {@const said = queuedText(message)}
  {@const files = message.prompt.flatMap((block) => linkedFile(block) ?? [])}
  <span class="flex min-w-0 grow flex-wrap items-center gap-1">
    {#if said || files.length === 0}
      <span class="min-w-0 truncate" title={said}>{said || 'An image'}</span>
    {/if}
    {#each files as file, index (index)}
      <FileChip name={file.name} mimeType={file.mimeType} size={file.size} title={file.path} />
    {/each}
  </span>
{/snippet}
