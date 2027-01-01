<script lang="ts">
  import { Alert, Badge, Heading, LoadingSpinner, Text } from '@immich/ui';
  import { page } from '$app/state';
  import { api, type Board, type BoardSession } from '#lib/api.ts';
  import ChatHeader from '#lib/components/ChatHeader.svelte';
  import PhaseBadge from '#lib/components/PhaseBadge.svelte';
  import { absoluteTime, timeAgo } from '#lib/format.ts';
  import { boardHref } from '#lib/repos.ts';

  /** A repository's board (ADR 33): what the user's sessions are doing there, as the runtime writes it. The path is its
   * name, `owner/name` or, off GitHub, `host/owner/name` (ADR 40). */
  const repo = $derived(page.params.repo ?? '');
  let board = $state<Board | null>(null);
  let others = $state<{ repo: string; sessions: number }[]>([]);
  let error = $state<string | null>(null);

  /** Loads the board; an answer for a repository no longer shown is dropped. */
  async function load() {
    const asked = repo;
    try {
      const [loaded, boards] = await Promise.all([api.getBoard(asked), api.listBoards().catch(() => [])]);
      if (asked !== repo) return;
      board = loaded;
      others = boards.filter((b) => b.repo.toLowerCase() !== asked.toLowerCase());
      error = null;
    } catch (e) {
      if (asked === repo) error = e instanceof Error ? e.message : String(e);
    }
  }

  // Again for another repository, and every 30 seconds while the page is open, since pushes and polls change it.
  $effect(() => {
    void repo;
    board = null;
    void load();
    const timer = setInterval(() => {
      if (document.visibilityState === 'visible') void load();
    }, 30_000);
    return () => clearInterval(timer);
  });

  const titleOf = (id: string) => board?.sessions.find((s) => s.id === id)?.title;
  /** How many of a branch's files show before the rest are folded away. */
  const FILES_SHOWN = 8;
  const prOf = (session: BoardSession, branch: string) => session.pull_requests.find((pr) => pr.branch === branch);
</script>

<svelte:head>
  <title>{repo} · sloppod</title>
</svelte:head>

<div class="flex h-full min-h-0 flex-col">
  <ChatHeader title={board?.repo ?? repo} subtitle="Board: what your sessions are doing here" mono={false} />
  <div class="min-h-0 grow overflow-y-auto">
    <div class="mx-auto flex w-full max-w-3xl flex-col gap-6 px-4 py-4">
      {#if error}
        <Alert color="danger" size="small">{error}</Alert>
      {/if}
      {#if !board}
        {#if !error}<div class="flex justify-center py-12"><LoadingSpinner size="large" /></div>{/if}
      {:else}
        <ul class="flex flex-col gap-3" data-testid="board-sessions">
          {#each board.sessions as session (session.id)}
            <li class="flex flex-col gap-2 rounded-lg border border-light-200 px-4 py-3" data-testid="board-session">
              <div class="flex flex-wrap items-center gap-x-3 gap-y-1">
                <a class="font-medium hover:underline" href="/sessions/{encodeURIComponent(session.id)}">{session.title}</a>
                <PhaseBadge phase={session.phase} />
                {#if session.started_at}
                  <Text size="tiny" color="muted" title={absoluteTime(session.started_at)}>started {timeAgo(session.started_at)}</Text>
                {/if}
              </div>
              {#if session.parent_id}
                <Text size="small" color="muted">
                  A sub-session of <a class="underline" href="/sessions/{encodeURIComponent(session.parent_id)}">{titleOf(session.parent_id) ?? 'another session'}</a>
                </Text>
              {/if}
              {#if session.item}
                <Text size="small" data-testid="board-item">
                  <span class="text-muted">On</span>
                  <a class="underline" href="/work/{encodeURIComponent(session.item.graph_id)}?item={encodeURIComponent(session.item.id)}">{session.item.title}</a>
                </Text>
              {/if}
              {#each session.plans as plan (plan.id)}
                <div class="flex flex-col gap-1 rounded-md bg-light-100 px-3 py-2" data-testid="board-plan">
                  <Text size="tiny" color="muted" title={absoluteTime(plan.updated_at)}>
                    Plan{#if plan.updated_at !== plan.created_at}, changed{/if} {timeAgo(plan.updated_at)}, on <code>{plan.branch}</code>
                  </Text>
                  <Text size="small" class="whitespace-pre-wrap">{plan.text}</Text>
                  <ul class="text-muted ms-3 font-mono text-xs break-all">
                    {#each plan.paths as path (path)}
                      <li>{path}</li>
                    {/each}
                  </ul>
                </div>
              {/each}
              {#each session.pull_requests as pr (pr.number)}
                <div class="flex flex-wrap items-baseline gap-x-2 text-sm" data-testid="board-pr">
                  <a class="underline" href={pr.url} target="_blank" rel="noreferrer">#{pr.number}</a>
                  <Badge color="success" size="tiny" shape="round">Open</Badge>
                  <span class="text-muted font-mono text-xs break-all">{pr.branch} → {pr.base}</span>
                </div>
              {/each}
              {#each session.branches as branch (branch.branch)}
                {@const pr = prOf(session, branch.branch)}
                <div class="flex flex-col gap-1" data-testid="board-branch">
                  <Text size="small">
                    <code>{branch.branch}</code>
                    <span class="text-muted">changes {branch.files.length} {branch.files.length === 1 ? 'file' : 'files'} against <code>{branch.base}</code>{#if pr}, #{pr.number}{/if}</span>
                  </Text>
                  <ul class="text-muted ms-3 font-mono text-xs break-all">
                    {#each branch.files.slice(0, FILES_SHOWN) as file (file)}
                      <li>{file}</li>
                    {/each}
                  </ul>
                  {#if branch.files.length > FILES_SHOWN}
                    <details class="ms-3 text-xs">
                      <summary class="text-muted cursor-pointer">{branch.files.length - FILES_SHOWN} more</summary>
                      <ul class="text-muted font-mono break-all">
                        {#each branch.files.slice(FILES_SHOWN) as file (file)}
                          <li>{file}</li>
                        {/each}
                      </ul>
                    </details>
                  {/if}
                </div>
              {/each}
            </li>
          {:else}
            <Text size="small" color="muted">None of your sessions are working on {board.repo} right now.</Text>
          {/each}
        </ul>
        <Text size="tiny" color="muted">
          sloppod writes this from what it tracks: the sessions on the repository with their work items, the files each branch
          changes and open pull requests, along with the plans sessions post for changes no diff shows yet. Work leaves it once it
          merges, closes or its session ends.
        </Text>
        {#if others.length > 0}
          <section class="flex flex-col gap-1" data-testid="board-others">
            <Heading tag="h2" size="tiny">Other repositories</Heading>
            <div class="flex flex-wrap gap-x-4 gap-y-1 text-sm">
              {#each others as other (other.repo)}
                <a class="hover:underline" href={boardHref(other.repo)}>{other.repo} <span class="text-muted">({other.sessions})</span></a>
              {/each}
            </div>
          </section>
        {/if}
      {/if}
    </div>
  </div>
</div>
