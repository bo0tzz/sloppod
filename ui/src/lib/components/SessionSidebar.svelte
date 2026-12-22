<script lang="ts">
  import { Button, Icon, IconButton, type ActionItem } from '@immich/ui';
  import { mdiChevronDown, mdiChevronRight, mdiClose } from '@mdi/js';
  import type { Snippet } from 'svelte';
  import type { PlanItem } from '#lib/acp/transcript.svelte.ts';
  import type { Session, Shown, WorkDone } from '#lib/api.ts';
  import type { PaneTarget } from '#lib/shown.ts';
  import type { QueuedMessage } from '#lib/session.svelte.ts';
  import SessionActivity from './SessionActivity.svelte';
  import SessionInfo from './SessionInfo.svelte';
  import SessionPublications from './SessionPublications.svelte';
  import SessionTags from './SessionTags.svelte';
  import SessionWaits from './SessionWaits.svelte';
  import WorkDoneList from './WorkDoneList.svelte';

  let {
    waiting,
    hasWaiting,
    snoozed,
    snoozedCount,
    workDone,
    shown,
    shownAsOf,
    onOpenShown,
    onShownChanged,
    session,
    onSessionChange,
    plan,
    running,
    queue,
    autoApproval,
    onManageGrants,
    onToggleReview,
    onSetAutoApproval,
    actions,
    docked,
    onClose,
  }: {
    /** What waits on the user: questions, permission requests, highlights and open proposals. */
    waiting: Snippet;
    hasWaiting: boolean;
    /** The highlights the user put off until later (#467), out of the way until they look for them. */
    snoozed: Snippet;
    snoozedCount: number;
    workDone: WorkDone[];
    /** The files and ports shown in the session, for its live public links. */
    shown: Shown[];
    shownAsOf: number;
    onOpenShown?: (target: PaneTarget) => void;
    onShownChanged: () => void;
    session: Session | null;
    onSessionChange: (session: Session) => void;
    /** The agent's latest plan in the transcript loaded, if it holds one. */
    plan: PlanItem | undefined;
    /** A turn is running. */
    running: boolean;
    /** Messages waiting behind the running turn. */
    queue: QueuedMessage[];
    /** Whether a standing approval approves its pull requests. */
    autoApproval: boolean;
    onManageGrants: () => void;
    onToggleReview: () => void;
    onSetAutoApproval: (on: boolean) => void;
    /** What can be done to the session, as they apply (ADR 25). */
    actions: ActionItem[];
    /** Beside the chat; otherwise over it, on a narrow screen. */
    docked: boolean;
    onClose: () => void;
  } = $props();

  let snoozedOpen = $state(false);
  const shownActions = $derived(actions.filter((action) => action.$if?.() ?? true));
</script>

<aside
  class={[
    'border-light-200 bg-light immich-scrollbar flex w-96 max-w-full shrink-0 flex-col gap-4 overflow-y-auto border-s p-3',
    !docked && 'absolute inset-y-0 end-0 z-10 shadow-xl',
  ]}
  aria-label="Session details"
  data-testid="side-panel"
>
  <div class="flex items-center justify-between">
    <h2 class="text-sm font-semibold">{hasWaiting ? 'Waiting on you' : 'Nothing waiting on you'}</h2>
    <IconButton icon={mdiClose} aria-label="Close the sidebar" title="Close the sidebar" size="small" shape="round" variant="ghost" color="secondary" onclick={onClose} />
  </div>
  {#if hasWaiting}
    <div class="flex flex-col gap-2" data-testid="waiting-items">
      {@render waiting()}
    </div>
  {/if}
  {#if snoozedCount > 0}
    <!-- Put off, so not what waits on the user: folded away under it, for when they go looking (#467). -->
    <section class="flex flex-col gap-2" aria-label="Snoozed">
      <button
        type="button"
        class="flex items-center gap-1 self-start text-sm font-semibold"
        aria-expanded={snoozedOpen}
        data-testid="snoozed-toggle"
        onclick={() => (snoozedOpen = !snoozedOpen)}
      >
        <Icon icon={snoozedOpen ? mdiChevronDown : mdiChevronRight} size="1.2em" aria-hidden />
        Snoozed ({snoozedCount})
      </button>
      {#if snoozedOpen}
        <div class="flex flex-col gap-2" data-testid="snoozed-items">
          {@render snoozed()}
        </div>
      {/if}
    </section>
  {/if}
  {#if session}
    <SessionWaits {session} />
    <SessionActivity {session} {plan} {running} {queue} />
  {/if}
  <SessionPublications {shown} {shownAsOf} onOpen={onOpenShown} onChanged={onShownChanged} />
  <section class="flex flex-col gap-2 border-t pt-3" aria-label="Work done">
    <h2 class="text-sm font-semibold">Work done</h2>
    <WorkDoneList items={workDone} />
  </section>
  {#if session}
    <SessionInfo {session} {autoApproval} {onManageGrants} {onToggleReview} {onSetAutoApproval} />
  {/if}
  {#if session?.kind === 'work'}
    <div class="border-t pt-3"><SessionTags {session} onChange={onSessionChange} /></div>
  {/if}
  {#if shownActions.length > 0}
    <section class="flex flex-col gap-2 border-t pt-3" aria-label="Actions" data-testid="sidebar-actions">
      <h2 class="text-sm font-semibold">Actions</h2>
      <div class="flex flex-wrap gap-1.5">
        {#each shownActions as action (action.title)}
          <Button
            size="small"
            shape="round"
            variant="outline"
            color={action.color ?? 'secondary'}
            leadingIcon={action.icon}
            onclick={(event: MouseEvent) => action.onAction?.({ action, event })}
          >
            {action.title}
          </Button>
        {/each}
      </div>
    </section>
  {/if}
</aside>
