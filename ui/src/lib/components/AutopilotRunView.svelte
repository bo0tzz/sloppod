<script lang="ts">
  import { Badge, Heading, Text } from '@immich/ui';
  import type { DashboardRun } from '#lib/api.ts';
  import { absoluteTime, clockTime } from '#lib/format.ts';
  import Markdown from './Markdown.svelte';

  /** The autopilot run the dashboard is anchored on (#137): its digest, then when it ran, its windows and its week. */
  let { run }: { run: DashboardRun } = $props();

  const endings: Record<string, string> = {
    ended: 'ended at its time',
    spent: 'ended early: its last window was too short for another session',
    stopped: 'stopped by you',
    done: 'its target is done',
    dropped: 'its target was dropped',
    stuck: 'ended stuck on what only you can move',
  };
  const how = $derived(run.stopped_at ? (endings[run.stop_reason ?? 'stopped'] ?? run.stop_reason) : 'going');
  const percent = (fraction: number) => `${Math.round(fraction * 100)}%`;
  const span = (window: { from: string; to: string }) => `${clockTime(window.from)}–${clockTime(window.to)}`;
</script>

<section class="flex flex-col gap-3" data-testid="run-view" data-run={run.id}>
  <div class="flex flex-wrap items-baseline gap-x-2">
    <Heading tag="h2" size="tiny">
      Autopilot run on <a class="hover:underline" href="/work/{run.graph_id}?view=autopilot" data-testid="run-view-graph">{run.graph}</a>
    </Heading>
    <span class="text-muted text-xs" data-testid="run-view-when">
      <time datetime={run.started_at} title={absoluteTime(run.started_at)}>{clockTime(run.started_at)}</time>
      to
      {#if run.stopped_at}
        <time datetime={run.stopped_at} title={absoluteTime(run.stopped_at)}>{clockTime(run.stopped_at)}</time>
      {:else}
        <time datetime={run.ends_at} title={absoluteTime(run.ends_at)}>{clockTime(run.ends_at)}</time>
      {/if}
    </span>
    <Badge size="tiny" shape="round" color={run.stopped_at ? 'secondary' : 'primary'} data-testid="run-view-how">{how}</Badge>
  </div>

  <div class="border-light-200 flex flex-col gap-2 rounded-2xl border px-4 py-3" data-testid="run-view-digest">
    <Text size="tiny" color="muted" fontWeight="semi-bold">Digest</Text>
    {#if run.digest.text}
      <Markdown text={run.digest.text} class="text-sm" />
      {#if run.digest.session_id}
        <a class="text-muted text-xs hover:underline" href="/sessions/{run.digest.session_id}" data-testid="run-view-digest-session">
          Written by its digest session{run.digest.at ? `, ${clockTime(run.digest.at)}` : ''}
        </a>
      {/if}
    {:else if run.digest.session_id}
      <p class="text-sm" data-testid="run-view-digest-pending">
        <a class="hover:underline" href="/sessions/{run.digest.session_id}">Its digest session</a> is writing it.
      </p>
    {:else if run.digest.error}
      <p class="text-danger text-sm" data-testid="run-view-digest-error">The digest session didn't start: {run.digest.error}</p>
    {:else if !run.digest.on}
      <p class="text-muted text-sm" data-testid="run-view-digest-off">
        Digests are off in the graph's <a class="underline" href="/work/{run.graph_id}?view=autopilot">autopilot settings</a>.
      </p>
    {:else if !run.stopped_at}
      <p class="text-muted text-sm" data-testid="run-view-digest-later">A session writes it in the margin of the run's last window.</p>
    {:else}
      <p class="text-muted text-sm" data-testid="run-view-digest-none">This run has none.</p>
    {/if}
  </div>

  <dl class="grid grid-cols-[auto_1fr] gap-x-4 gap-y-1 text-sm">
    <dt class="text-muted">Account</dt>
    <dd data-testid="run-view-account">{run.account_name ?? 'a deleted account'}</dd>
    {#if run.windows}
      <dt class="text-muted">Windows</dt>
      <dd data-testid="run-view-windows" data-count={run.windows.length}>
        {run.windows.length}: {run.windows.map(span).join(', ')}
      </dd>
    {/if}
    {#if run.week}
      <dt class="text-muted">Week</dt>
      <dd data-testid="run-view-week">
        {#if run.week.spent !== undefined}
          {percent(run.week.spent)} spent, {percent(run.week.at_start)} to {percent(run.week.at_stop)}
        {:else}
          the week reset during it; {percent(run.week.at_stop)} of the new one used
        {/if}
      </dd>
    {/if}
  </dl>
</section>
