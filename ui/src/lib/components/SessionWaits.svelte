<script lang="ts">
  import { Button, Icon } from '@immich/ui';
  import { mdiTimerSandComplete } from '@mdi/js';
  import { api, type Session, type Wait } from '#lib/api.ts';
  import { absoluteTime, timeAgo, timeWithDay } from '#lib/format.ts';
  import { userTimezone } from '#lib/user-timezone.svelte.ts';

  /**
   * What the session's agent waits for (`wait_for`, #72): each open wait's reason, the events and the check that end it
   * (with the check's last runs) and when its timer runs out, with a way to end it. Read again whenever the session's
   * count of open waits changes. Also how many times waits woke it, to see whether they loop.
   */
  let { session }: { session: Session } = $props();

  let waits = $state<Wait[]>([]);
  let error = $state<string | null>(null);
  let ending = $state<string | null>(null);

  $effect(() => {
    const id = session.id;
    const count = session.waits ?? 0;
    if (count === 0) {
      waits = [];
      return;
    }
    let current = true;
    api
      .listWaits(id)
      .then((listed) => {
        if (current) waits = listed;
      })
      .catch((cause) => {
        if (current) error = `Couldn't load its waits: ${cause instanceof Error ? cause.message : String(cause)}`;
      });
    return () => {
      current = false;
    };
  });

  async function end(wait: Wait) {
    ending = wait.id;
    error = null;
    try {
      await api.endWait(session.id, wait.id);
      waits = waits.filter((w) => w.id !== wait.id);
    } catch (cause) {
      error = `Couldn't end the wait: ${cause instanceof Error ? cause.message : String(cause)}`;
    } finally {
      ending = null;
    }
  }

  const wakes = $derived(session.condition_wakes ?? 0);

  /** A check's period as people say it: `15 minutes`, `1 hour`, `2 days`. */
  function every(seconds: number): string {
    const [n, unit] =
      seconds % 86_400 === 0
        ? [seconds / 86_400, 'day']
        : seconds % 3600 === 0
          ? [seconds / 3600, 'hour']
          : [Math.round(seconds / 60), 'minute'];
    return `${n} ${unit}${n === 1 ? '' : 's'}`;
  }

  /** What a check's run said, or why it failed. */
  function said(run: NonNullable<Wait['check']>['runs'][number]): string {
    if (run.error) return `failed: ${run.error}`;
    const note = run.note ? `: ${run.note}` : '';
    return run.wake ? `said to wake${note}` : `not yet${note}`;
  }
</script>

{#if waits.length > 0 || wakes > 0 || error}
  <section class="flex flex-col gap-2 border-t pt-3" aria-label="Waits" data-testid="session-waits">
    <h2 class="text-sm font-semibold">{waits.length > 0 ? 'Waiting for' : 'Waits'}</h2>
    {#each waits as wait (wait.id)}
      {@const until = timeWithDay(wait.until, userTimezone.value)}
      <div class="border-light-200 flex flex-col gap-1.5 rounded-2xl border px-3 py-2 text-sm" data-testid="wait">
        <div class="flex items-start gap-2">
          <Icon icon={mdiTimerSandComplete} size="1.1em" class="text-muted mt-0.5 shrink-0" aria-hidden />
          <p class="min-w-0 flex-1 break-words" data-testid="wait-reason">{wait.reason}</p>
        </div>
        {#if wait.events.length > 0}
          <ul class="text-muted flex flex-col gap-0.5 text-xs" data-testid="wait-events">
            {#each wait.events as event, i (i)}
              <li class="break-words">
                <code>{event.event}</code> on {event.repo}{#if event.filter}{" where "}<code>{event.filter}</code>{/if}
              </li>
            {/each}
          </ul>
        {/if}
        {#if wait.pull}
          {@const pull = wait.pull}
          <p class="text-muted text-xs break-words" data-testid="wait-pull">
            {wait.events.length > 0 ? 'or the' : 'The'} checks of {pull.repo}#{pull.number}{#if pull.head}{' at '}<code
                >{pull.head.slice(0, 7)}</code
              >{/if}
            {pull.checks === 'failed' ? 'failing, or all passing' : 'all finishing'}
          </p>
        {/if}
        {#if wait.check}
          {@const check = wait.check}
          <div class="text-muted flex flex-col gap-0.5 text-xs" data-testid="wait-check">
            <p>
              {wait.events.length > 0 ? 'or its check' : 'Its check'}, every {every(check.every_secs)}{#if check.next_at}{@const next =
                  timeWithDay(check.next_at, userTimezone.value)}, next <time datetime={check.next_at} title={next.title}
                  >{next.label}</time
                >{/if}{#if check.failures > 0}{`; ${check.failures} failed in a row`}{/if}
            </p>
            {#if check.runs.length > 0}
              <ul class="flex flex-col gap-0.5" data-testid="wait-check-runs">
                {#each check.runs.slice(0, 3) as run (run.at)}
                  <li class="break-words" class:text-danger={!!run.error}>
                    <time datetime={run.at} title={absoluteTime(run.at)}>{timeAgo(run.at)}</time>: {said(run)}
                  </li>
                {/each}
              </ul>
            {/if}
          </div>
        {/if}
        {#if wait.deployed}
          <p class="text-muted text-xs break-words" data-testid="wait-deployed">
            {wait.events.length > 0 || wait.check ? 'or a deploy' : 'A deploy'} that brings <code>{wait.deployed}</code>
          </p>
        {/if}
        <div class="flex items-center justify-between gap-2">
          <time class="text-muted text-xs" datetime={wait.until} title={until.title} data-testid="wait-until">
            {wait.events.length > 0 || wait.check || wait.deployed || wait.pull ? 'or until' : 'until'}
            {until.label}
          </time>
          <Button
            size="small"
            shape="round"
            variant="ghost"
            color="secondary"
            disabled={ending === wait.id}
            onclick={() => end(wait)}
            title="End this wait without it firing; the agent is told"
          >
            End
          </Button>
        </div>
      </div>
    {/each}
    {#if wakes > 0}
      <p class="text-muted text-xs" data-testid="condition-wakes">
        Waits have woken it {wakes === 1 ? 'once' : `${wakes} times`}.
      </p>
    {/if}
    {#if error}
      <p class="text-danger text-sm" role="alert">{error}</p>
    {/if}
  </section>
{/if}
