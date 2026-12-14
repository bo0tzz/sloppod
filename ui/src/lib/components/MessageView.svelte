<script lang="ts">
  import { Icon, IconButton } from '@immich/ui';
  import { mdiAlertCircleOutline, mdiBugOutline, mdiCheck, mdiContentCopy, mdiLinkVariant, mdiPencilOutline, mdiSteering } from '@mdi/js';
  import { messageMarkdown, type MessageItem } from '#lib/acp/transcript.svelte.ts';
  import { MediaQuery } from 'svelte/reactivity';
  import { timeWithDay } from '#lib/format.ts';
  import { userTimezone } from '#lib/user-timezone.svelte.ts';
  import Markdown from './Markdown.svelte';
  import FileChip from './FileChip.svelte';

  /** `bundleUrl`: where the debug bundle of the message's turn downloads from (#378). `streaming`: the message is still
   * coming in. */
  let {
    message,
    bundleUrl,
    streaming = false,
    edited = false,
    earlierShown = false,
    onToggleEarlier,
    onEdit,
  }: {
    message: MessageItem;
    bundleUrl?: string;
    streaming?: boolean;
    /** The user edited it (#47): it says so, and the earlier version unfolds under it. */
    edited?: boolean;
    earlierShown?: boolean;
    onToggleEarlier?: () => void;
    /** Edits the message: given only while it can be edited. */
    onEdit?: () => void;
  } = $props();

  const user = $derived(message.type === 'user');
  /** When it was made, as the user's setting has it; their messages have no toolbar to put it in. */
  const time = $derived(message.at ? timeWithDay(message.at, userTimezone.value) : null);
  // With a pointer the actions overlay the message's last line, so they're small enough to fit inside it; touch keeps
  // the size a finger needs.
  const fine = new MediaQuery('(pointer: fine)');
  const actionSize = $derived(fine.current ? 'tiny' : 'small');

  let copyState = $state<'idle' | 'copied' | 'failed'>('idle');
  let copyTimer: ReturnType<typeof setTimeout> | undefined;
  const copyFeedback = {
    idle: { icon: mdiContentCopy, label: 'Copy message', status: '' },
    copied: { icon: mdiCheck, label: 'Copied', status: 'Copied the message' },
    // The clipboard needs a secure context and the user's permission.
    failed: { icon: mdiAlertCircleOutline, label: "Couldn't copy", status: "Couldn't copy the message" },
  };

  async function copy() {
    try {
      await navigator.clipboard.writeText(messageMarkdown(message));
      copyState = 'copied';
    } catch {
      copyState = 'failed';
    }
    clearTimeout(copyTimer);
    copyTimer = setTimeout(() => (copyState = 'idle'), 2000);
  }

  $effect(() => () => clearTimeout(copyTimer));
</script>

<div
  class="group/message flex {user ? 'flex-col items-end' : ''}"
  data-testid="message-{message.type}"
  data-steering={message.steering || undefined}
  data-edited={edited || undefined}
>
  <div
    class={user
      ? `group relative max-w-[85%] rounded-2xl rounded-ee-md px-4 py-2.5 ${message.steering ? 'bg-warning-500/15' : 'bg-primary/10'}`
      : 'group relative w-full min-w-0'}
  >
    {#if message.steering}
      <div class="text-warning-700 dark:text-warning-400 mb-1 flex items-center gap-1 text-xs font-medium">
        <Icon icon={mdiSteering} aria-hidden />
        Steered into the running turn
      </div>
    {/if}
    {#each message.parts as part, index (index)}
      {#if part.type === 'text'}
        <Markdown text={part.text} breaks={user} diagrams={!streaming} />
      {:else if part.type === 'file'}
        <div class="my-1"><FileChip name={part.name} mimeType={part.mimeType} size={part.size} title={part.path} /></div>
      {:else if part.type === 'image'}
        <img src={part.src} alt="" class="my-2 max-h-80 rounded-lg" />
      {:else}
        <a
          href={part.uri}
          target="_blank"
          rel="noopener noreferrer"
          class="bg-light-100 my-1 inline-flex items-center gap-1 rounded-lg px-2 py-1 text-sm"
        >
          <Icon icon={mdiLinkVariant} aria-hidden />
          {part.name}
        </a>
      {/if}
    {/each}
    {#if user && time}
      <!-- On hover, in the corner of the bubble, in the padding under its last line; on touch screens always, as a line under it. -->
      <time
        datetime={message.at ?? undefined}
        title={time.title}
        data-testid="message-time"
        class="text-muted block text-end text-xs transition-opacity select-none pointer-fine:pointer-events-none pointer-fine:absolute pointer-fine:right-3 pointer-fine:bottom-0.5 pointer-fine:text-[10px] pointer-fine:leading-none pointer-fine:opacity-0 pointer-fine:group-hover:opacity-100"
        >{time.label}</time
      >
    {/if}
    {#if !user}
      <!-- With a pointer, a small toolbar over the message's bottom corner, where a last line seldom reaches, shown on
           hover or keyboard focus and taking no room of its own: it can't stick out of the message, as the transcript's
           rows contain their paint. On touch screens it's always shown, as one row under the message. -->
      <div
        data-testid="message-actions"
        class="-ms-2 flex items-center transition-opacity pointer-fine:pointer-events-none pointer-fine:absolute pointer-fine:bottom-0 pointer-fine:right-0 pointer-fine:ms-0 pointer-fine:rounded-full pointer-fine:bg-light-50 pointer-fine:opacity-0 pointer-fine:shadow-sm pointer-fine:group-hover:pointer-events-auto pointer-fine:group-hover:opacity-100 pointer-fine:focus-within:pointer-events-auto pointer-fine:focus-within:opacity-100"
      >
        {#if time}
          <time
            datetime={message.at ?? undefined}
            title={time.title}
            data-testid="message-time"
            class="text-muted px-1.5 text-xs whitespace-nowrap select-none"
            >{time.label}</time
          >
        {/if}
        <IconButton
          icon={copyFeedback[copyState].icon}
          aria-label={copyFeedback[copyState].label}
          variant="ghost"
          shape="round"
          color={copyState === 'failed' ? 'danger' : 'secondary'}
          size={actionSize}
          onclick={copy}
        />
        <span class="sr-only" role="status">{copyFeedback[copyState].status}</span>
        {#if bundleUrl}
          <!-- For reporting a response that was stopped, e.g. by a safety classifier: a file the user reads first. -->
          <IconButton
            icon={mdiBugOutline}
            aria-label="Download debug bundle"
            title="Download debug bundle: this turn and the few before it, to read before sending it on"
            variant="ghost"
            shape="round"
            color="secondary"
            size={actionSize}
            href={bundleUrl}
            download
          />
        {/if}
      </div>
    {/if}
  </div>
  {#if user && (edited || onEdit)}
    <div class="mt-0.5 flex items-center gap-1" data-testid="message-edit-row">
      {#if edited}
        <!-- The earlier version, and what the agent made of it, unfold under the message (#47). -->
        <button
          type="button"
          class="text-muted hover:text-dark rounded px-1 text-xs"
          aria-expanded={earlierShown}
          data-testid="message-edited"
          title={earlierShown ? 'Hide the earlier version' : 'Show the earlier version and the reply to it'}
          onclick={onToggleEarlier}
        >
          edited
        </button>
      {/if}
      {#if onEdit}
        <!-- With a pointer, shown on hover or keyboard focus, as the other messages' actions are; on touch, always. -->
        <IconButton
          icon={mdiPencilOutline}
          aria-label="Edit message"
          title="Edit: replaces this message, and stops the reply to it if one is running"
          variant="ghost"
          shape="round"
          color="secondary"
          size={actionSize}
          class="transition-opacity pointer-fine:opacity-0 pointer-fine:group-hover/message:opacity-100 pointer-fine:focus-visible:opacity-100"
          onclick={onEdit}
        />
      {/if}
    </div>
  {/if}
</div>
