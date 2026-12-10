<script lang="ts">
  import { Icon, Text } from '@immich/ui';
  import { mdiChevronRight } from '@mdi/js';
  import type { ChangeRequest } from '#lib/api.ts';
  import { absoluteTime } from '#lib/format.ts';

  let { requests }: { requests: ChangeRequest[] } = $props();

  const lines = (c: { line: number; end_line?: number }) => (c.end_line ? `${c.line}–${c.end_line}` : `${c.line}`);
</script>

<!-- The changes the user asked for before (#52), and what the agent replied: open while the last one is unanswered. -->
<details class="group rounded-xl border border-light-200" open={!requests.at(-1)?.answered_at} data-testid="change-requests">
  <summary class="flex cursor-pointer list-none items-center gap-2 px-3 py-2 text-sm font-medium">
    <Icon icon={mdiChevronRight} size="1.1rem" class="transition-transform group-open:rotate-90" aria-hidden />
    Changes you asked for ({requests.length})
  </summary>
  <div class="flex flex-col gap-4 px-3 pb-3">
    {#each requests as request (request.id)}
      <section class="flex flex-col gap-2 text-sm" data-testid="change-request">
        <Text size="tiny" color="muted">{absoluteTime(request.created_at)}</Text>
        {#if request.note}
          <p class="whitespace-pre-wrap">{request.note}</p>
        {/if}
        {#if request.comments.length > 0}
          <ul class="flex flex-col gap-2">
            {#each request.comments as comment (comment.id)}
              <li class="bg-light-100 flex flex-col gap-1 rounded-lg p-2">
                <span class="font-mono text-xs break-all">
                  <span class="text-muted">{comment.id}</span>
                  {comment.path}:{lines(comment)}{comment.side === 'old' ? ' (removed)' : ''}{comment.head ? ` on ${comment.head}` : ''}
                </span>
                <p class="whitespace-pre-wrap">{comment.body}</p>
                {#if comment.suggestion !== undefined}
                  <pre class="bg-light-200/50 overflow-x-auto rounded p-2 font-mono text-xs">{comment.suggestion}</pre>
                {/if}
              </li>
            {/each}
          </ul>
        {/if}
        {#if request.replies}
          <div>
            <Text size="tiny" color="muted">The agent's replies</Text>
            <p class="whitespace-pre-wrap" data-testid="change-request-replies">{request.replies}</p>
          </div>
        {:else if !request.answered_at}
          <Text size="tiny" color="muted">With the agent.</Text>
        {/if}
      </section>
    {/each}
  </div>
</details>
