<script lang="ts">
  import { Icon } from '@immich/ui';
  import { mdiPencilOutline } from '@mdi/js';
  import type { ToolItem } from '#lib/acp/transcript.svelte.ts';
  import { minutesSeconds } from '#lib/format.ts';
  import { inputLength, inputPreview, toolTitle } from '#lib/presentation.ts';

  /**
   * The calls of the response the model is writing (`writingCalls`), so their spinners don't read as a hang: how much
   * of their input has come and for how long, what each one's input says so far, and that none runs until the whole
   * response is written. A long response (several work items with their descriptions) takes minutes to write.
   */
  let { calls }: { calls: ToolItem[] } = $props();

  let now = $state(Date.now());
  $effect(() => {
    const timer = setInterval(() => (now = Date.now()), 1000);
    return () => clearInterval(timer);
  });

  const characters = $derived(calls.reduce((sum, call) => sum + inputLength(call.rawInput), 0));
  const since = $derived(calls.find((call) => call.at)?.at ?? null);
</script>

<div class="text-muted flex flex-col gap-1 px-1 text-xs" data-testid="writing-calls" data-count={calls.length}>
  <div class="flex items-center gap-1.5">
    <Icon icon={mdiPencilOutline} size="1.1em" class="shrink-0 animate-pulse" aria-hidden />
    <span data-testid="writing-calls-summary">
      Writing {calls.length === 1 ? '1 tool call' : `${calls.length} tool calls`}: {characters.toLocaleString('en')} characters
      so far{#if since}, for {minutesSeconds((now - Date.parse(since)) / 1000)}{/if}
    </span>
  </div>
  <ul class="flex flex-col gap-0.5 ps-5">
    {#each calls as call (call.key)}
      {@const preview = inputPreview(call.rawInput)}
      <li class="truncate" data-testid="writing-call">
        <span class="text-dark">{toolTitle(call.title).title}</span>{#if preview}: {preview}{/if}
      </li>
    {/each}
  </ul>
  <p class="ps-5">
    {calls.length === 1 ? 'It runs' : 'They run, one after another,'} once the model has written its whole response. Each
    field of the input shows here once it's complete.
  </p>
</div>
