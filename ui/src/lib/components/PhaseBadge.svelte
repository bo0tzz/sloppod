<script lang="ts">
  import { Badge } from '@immich/ui';
  import type { Phase, Waiting } from '#lib/api.ts';
  import { phaseShown } from '#lib/presentation.ts';

  let {
    phase,
    commands = null,
    commandLines = [],
    waiting,
    archived = false,
    finished,
    unknown = false,
    size = 'tiny',
  }: {
    phase: Phase;
    commands?: number | null;
    commandLines?: string[];
    waiting?: Waiting;
    /** The connection is down: the state was last heard as `phase`, and may have changed since. */
    unknown?: boolean;
    /** It's archived (ADR 25), which its phase, parked, doesn't say. */
    archived?: boolean;
    /** Its agent declared it done (`finish_session`) and it hasn't settled yet: what it said it did. */
    finished?: string;
    size?: 'tiny' | 'small';
  } = $props();

  const info = $derived(
    unknown
      ? { label: 'Unknown', color: 'secondary' as const, description: "The connection is down: what it's doing shows again once it's back" }
      : archived && phase === 'parked'
        ? { label: 'Archived', color: 'secondary' as const, description: 'Archived: its workspace is gone. Resuming it starts it afresh from its branch and transcript' }
      : phaseShown(phase, commands, commandLines, waiting, finished),
  );
  const live = $derived(!unknown && (phase === 'working' || phase === 'starting'));
</script>

<Badge
  color={info.color}
  {size}
  shape="round"
  title={info.description}
  class="shrink-0"
  data-testid="phase"
  data-phase={phase}
  data-commands={commands ?? undefined}
>
  {#if live}
    <span class="relative me-0.5 flex size-2">
      <span class="absolute inline-flex size-full animate-ping rounded-full bg-current opacity-60"></span>
      <span class="relative inline-flex size-2 rounded-full bg-current"></span>
    </span>
  {/if}
  {info.label}
</Badge>
