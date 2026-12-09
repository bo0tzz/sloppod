<script lang="ts">
  import { Icon } from '@immich/ui';
  import { mdiConsoleLine, mdiMessageTextOutline, mdiTimerAlertOutline, mdiTrayFull, mdiWrenchOutline } from '@mdi/js';
  import type { PlanItem } from '#lib/acp/transcript.svelte.ts';
  import type { Session } from '#lib/api.ts';
  import { absoluteTime, plainLine, timeAgo } from '#lib/format.ts';
  import { queuedText, quietMinutes, quietText, type QueuedMessage } from '#lib/session.svelte.ts';
  import PlanView from './PlanView.svelte';

  let {
    session,
    plan,
    running,
    queue,
  }: {
    session: Session;
    /** The agent's latest plan, when the transcript loaded holds it; otherwise the session's summary of it is shown. */
    plan: PlanItem | undefined;
    running: boolean;
    queue: QueuedMessage[];
  } = $props();

  let now = $state(Date.now());
  $effect(() => {
    const timer = setInterval(() => (now = Date.now()), 30_000);
    return () => clearInterval(timer);
  });

  const doing = $derived(session.doing);
  const doingText = $derived(doing ? (doing.kind === 'message' ? plainLine(doing.text) : doing.text) : '');
  const commands = $derived(session.commands ?? 0);
  // `now` ticks it; the clock is read afresh, so a session pushed between ticks is measured from now.
  const quiet = $derived.by(() => (void now, running ? quietMinutes(session, Date.now()) : null));
  // A settled session's plan is done with, as on its card in the list.
  const summary = $derived(!plan && !session.settled_at ? session.plan : undefined);
</script>

<section class="flex flex-col gap-2 border-t pt-3" aria-label="What's happening" data-testid="session-activity">
  <h2 class="text-sm font-semibold">What's happening</h2>
  {#if session.status}
    <p class="flex min-w-0 items-baseline gap-1.5 text-sm" data-testid="activity-status">
      <span class="min-w-0">{session.status.text}</span>
      <time class="text-muted shrink-0 text-xs" datetime={session.status.at} title="Status set {absoluteTime(session.status.at)}">{timeAgo(session.status.at, now)}</time>
    </p>
  {/if}
  {#if running}
    <div class="flex min-w-0 items-center gap-1.5 text-sm" data-testid="activity-turn" data-kind={doing?.kind}>
      {#if doing}
        <Icon icon={doing.kind === 'tool' ? mdiWrenchOutline : mdiMessageTextOutline} size="1.1em" class="text-muted shrink-0" aria-label={doing.kind === 'tool' ? 'Tool call' : 'Message'} />
        <span class="min-w-0 grow truncate" title={doingText} data-testid="activity-doing">{doingText}</span>
        <time class="text-muted shrink-0 text-xs" datetime={doing.at} title={absoluteTime(doing.at)}>{timeAgo(doing.at, now)}</time>
      {:else}
        <span data-testid="activity-doing">A turn is running</span>
      {/if}
    </div>
    {#if quiet !== null}
      <p class="text-warning-700 flex items-center gap-1.5 text-sm" data-testid="activity-quiet">
        <Icon icon={mdiTimerAlertOutline} size="1.1em" class="shrink-0" aria-hidden />
        {quietText(quiet)}
      </p>
    {/if}
  {:else}
    <p class="text-muted text-sm" data-testid="activity-idle">No turn running.</p>
  {/if}
  {#if commands > 0}
    <div class="flex flex-col gap-1 text-sm" data-testid="activity-commands">
      <span class="flex items-center gap-1.5">
        <Icon icon={mdiConsoleLine} size="1.1em" class="text-muted shrink-0" aria-hidden />
        {commands} {commands === 1 ? 'command' : 'commands'} running
      </span>
      {#each session.command_lines ?? [] as line, index (index)}
        <code class="bg-light-100 truncate rounded px-1.5 py-0.5 text-xs" title={line}>{line}</code>
      {/each}
    </div>
  {/if}
  {#if plan}
    <PlanView {plan} />
  {:else if summary}
    <div class="flex min-w-0 items-center gap-2 text-xs" data-testid="activity-plan-summary">
      <span class="text-muted shrink-0">Plan {summary.done}/{summary.total}</span>
      {#if summary.current}
        <span class="min-w-0 truncate" title={summary.current}>{summary.current}</span>
      {/if}
    </div>
  {/if}
  {#if queue.length > 0}
    <div class="flex flex-col gap-1" data-testid="activity-queue">
      <span class="text-muted flex items-center gap-1.5 text-xs">
        <Icon icon={mdiTrayFull} size="1.1em" aria-hidden />
        {queue.length} queued behind the turn
      </span>
      <ol class="flex flex-col gap-1">
        {#each queue as message (message.id)}
          <li class="bg-light-100 truncate rounded-lg px-2 py-1 text-sm" title={queuedText(message)} data-testid="activity-queued">{queuedText(message) || 'An image'}</li>
        {/each}
      </ol>
    </div>
  {/if}
</section>
