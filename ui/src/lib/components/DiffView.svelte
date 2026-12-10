<script lang="ts">
  import { Badge, Button, Icon, Textarea } from '@immich/ui';
  import { tick } from 'svelte';
  import { mdiChevronRight, mdiPlus } from '@mdi/js';
  import type { DiffLine, FileDiff } from '#lib/diff.ts';
  import { lineOn, sideOf, type LineComments } from '#lib/comments.svelte.ts';

  let {
    diff,
    open = true,
    wrap = false,
    comments,
    head,
  }: {
    diff: FileDiff;
    open?: boolean;
    wrap?: boolean;
    /** Line comments (#52): drafts and findings are shown at their lines, and new ones can be written. */
    comments?: LineComments;
    /** A stack's branch this diff is of, which its comments name. */
    head?: string;
  } = $props();

  const space = $derived(wrap ? 'whitespace-pre-wrap break-all' : 'whitespace-pre');

  const PAGE = 400;
  let limit = $state(PAGE);
  const shown = $derived(diff.lines.slice(0, limit));

  const statusLabel = { added: 'new', deleted: 'deleted', renamed: 'renamed', modified: '' } as const;

  const rowClass = {
    add: 'bg-success-500/15',
    del: 'bg-danger-500/15',
    hunk: 'bg-primary/10 text-muted',
    meta: 'text-muted italic',
    ctx: '',
  } as const;

  const marker = { add: '+', del: '-', ctx: ' ', hunk: '', meta: '' } as const;
  const severityColors = { p0: 'danger', p1: 'warning', p2: 'secondary' } as const;

  const commentable = (row: DiffLine) => row.type === 'add' || row.type === 'del' || row.type === 'ctx';

  // Choosing lines: a drag across the gutter's buttons, or a click and then a shift-click.
  let anchor = $state<number | null>(null);
  let dragging = $state<{ from: number; to: number } | null>(null);

  /** The lines rows `a` to `b` cover, on the side of the last: what a comment on them is on. */
  function target(a: number, b: number) {
    // Within the hunk of the row it ends on: the lines between hunks aren't shown, so a suggestion couldn't cover them.
    let start = a;
    const step = a < b ? 1 : -1;
    for (let i = b; i !== a; i -= step) {
      if (shown[i - step]?.type === 'hunk') {
        start = i;
        break;
      }
    }
    const [from, to] = start <= b ? [start, b] : [b, start];
    const last = shown[b];
    const side = sideOf(last);
    const lines = shown
      .slice(from, to + 1)
      .map((row) => lineOn(row, side))
      .filter((line): line is number => line !== undefined);
    const line = Math.min(...lines);
    const end = Math.max(...lines);
    return { path: diff.path, head, side, line, ...(end > line ? { end_line: end } : {}) };
  }

  function compose(a: number, b: number) {
    if (!comments) return;
    comments.compose({ ...target(a, b), body: '' });
    anchor = b;
    focusComposer();
  }

  function focusComposer() {
    void tick().then(() => root?.querySelector<HTMLTextAreaElement>('[data-testid="comment-composer"] textarea')?.focus());
  }

  let root = $state<HTMLElement>();

  function startDrag(event: PointerEvent, index: number) {
    if (event.button !== 0) return;
    event.preventDefault();
    if (event.shiftKey && anchor !== null) {
      compose(anchor, index);
      return;
    }
    dragging = { from: index, to: index };
  }

  function endDrag() {
    if (!dragging) return;
    const { from, to } = dragging;
    dragging = null;
    compose(from, to);
  }

  /** The gutter button pressed from the keyboard: one line, or a range from the last with shift. */
  function onKeyboardClick(event: MouseEvent, index: number) {
    if (event.detail !== 0) return;
    compose(event.shiftKey && anchor !== null ? anchor : index, index);
  }

  /** Whether `row` is in the lines being chosen or commented on. */
  function chosen(index: number, row: DiffLine): boolean {
    if (dragging) {
      const [from, to] = dragging.from <= dragging.to ? [dragging.from, dragging.to] : [dragging.to, dragging.from];
      return index >= from && index <= to;
    }
    const c = comments?.composing;
    if (!c || c.path !== diff.path || c.head !== head) return false;
    const line = lineOn(row, c.side);
    return line !== undefined && line >= c.line && line <= (c.end_line ?? c.line);
  }

  /** The text of the lines being commented on, which a suggestion starts from. */
  function chosenText(): string {
    const c = comments?.composing;
    if (!c) return '';
    return diff.lines
      .filter((row) => {
        const line = lineOn(row, c.side);
        return line !== undefined && line >= c.line && line <= (c.end_line ?? c.line);
      })
      .map((row) => row.text)
      .join('\n');
  }

  const lines = (c: { line: number; end_line?: number }) => (c.end_line ? `Lines ${c.line}–${c.end_line}` : `Line ${c.line}`);
</script>

<svelte:window onpointerup={endDrag} />

<details class="group/file border-light-200 overflow-hidden rounded-lg border" {open} bind:this={root} data-testid="diff">
  <summary
    class="bg-light-100 flex cursor-pointer list-none items-center gap-2 px-3 py-1.5 text-xs [&::-webkit-details-marker]:hidden"
  >
    <Icon icon={mdiChevronRight} class="shrink-0 transition-transform group-open/file:rotate-90" aria-hidden />
    <span class="min-w-0 grow truncate font-mono" title={diff.path}>
      {#if diff.oldPath}{diff.oldPath} → {/if}{diff.path}
    </span>
    {#if statusLabel[diff.status]}
      <span class="text-muted shrink-0">{statusLabel[diff.status]}</span>
    {/if}
    <span class="text-success-600 shrink-0 font-mono">+{diff.additions}</span>
    <span class="text-danger-600 shrink-0 font-mono">−{diff.deletions}</span>
  </summary>
  <div class="overflow-x-auto">
    <table class="w-full border-collapse font-mono text-xs leading-5">
      <tbody>
        {#each shown as line, index (index)}
          <tr
            class="group/row {rowClass[line.type]} {chosen(index, line) ? 'outline-primary outline outline-1 -outline-offset-1' : ''}"
            onpointerenter={() => dragging && commentable(line) && (dragging = { ...dragging, to: index })}
            data-testid="diff-row"
          >
            {#if line.type === 'hunk' || line.type === 'meta'}
              <td colspan="2" class="px-3 {space}">{line.text}</td>
            {:else}
              <td class="text-muted border-light-200 relative w-px border-e px-2 text-end align-top select-none {comments ? 'ps-6' : ''}">
                {#if comments}
                  <button
                    type="button"
                    class="bg-primary text-light absolute start-0.5 top-0.5 flex size-4 items-center justify-center rounded opacity-0 group-hover/row:opacity-100 focus-visible:opacity-100"
                    aria-label={line.type === 'del' ? `Comment on removed line ${line.oldNo}` : `Comment on line ${line.newNo}`}
                    title="Comment on this line; drag or shift-click for several"
                    onpointerdown={(event) => startDrag(event, index)}
                    onclick={(event) => onKeyboardClick(event, index)}
                    data-testid="comment-line"
                  >
                    <Icon icon={mdiPlus} size="0.875rem" aria-hidden />
                  </button>
                {/if}
                {line.type === 'del' ? line.oldNo : line.newNo}
              </td>
              <td class="pe-3 {space}"><span class="inline-block w-4 text-center select-none opacity-60">{marker[line.type]}</span>{line.text}</td>
            {/if}
          </tr>
          {#if comments && commentable(line)}
            {#each comments.findingsAt(diff.path, line) as finding (finding.id)}
              <tr>
                <td colspan="2" class="border-light-200 border-y px-3 py-2 font-sans">
                  <div class="bg-warning-500/10 flex flex-col gap-1 rounded-lg p-2 text-sm" data-testid="diff-finding">
                    <div class="flex flex-wrap items-center gap-2">
                      <span class="text-muted text-xs">Codex</span>
                      <Badge color={severityColors[finding.severity]} shape="round" size="tiny">{finding.severity}</Badge>
                      <span class="font-medium">{finding.title}</span>
                    </div>
                    <p class="whitespace-pre-wrap">{finding.explanation}</p>
                    {#if finding.suggested_fix}
                      <p class="whitespace-pre-wrap"><span class="text-muted">Fix:</span> {finding.suggested_fix}</p>
                    {/if}
                  </div>
                </td>
              </tr>
            {/each}
            {#each comments.draftsAt(diff.path, head, line) as draft (draft.key)}
              {#if comments.composing?.key !== draft.key}
                <tr>
                  <td colspan="2" class="border-light-200 border-y px-3 py-2 font-sans">
                    <div class="bg-primary/5 flex flex-col gap-1 rounded-lg p-2 text-sm" data-testid="line-comment">
                      <div class="flex items-center gap-2">
                        <span class="text-muted grow text-xs">{lines(draft)}{draft.side === 'old' ? ', removed' : ''} · draft</span>
                        <Button size="tiny" variant="ghost" color="secondary" onclick={() => (comments.edit(draft.key), focusComposer())}>Edit</Button>
                        <Button size="tiny" variant="ghost" color="danger" onclick={() => comments.remove(draft.key)}>Delete</Button>
                      </div>
                      <p class="whitespace-pre-wrap">{draft.body}</p>
                      {#if draft.suggestion !== undefined}
                        <span class="text-muted text-xs">Suggested change</span>
                        <pre class="bg-light-100 overflow-x-auto rounded p-2 font-mono text-xs">{draft.suggestion}</pre>
                      {/if}
                    </div>
                  </td>
                </tr>
              {/if}
            {/each}
            {#if comments.composingAt(diff.path, head, line) && comments.composing}
              {@const composing = comments.composing}
              <tr>
                <td colspan="2" class="border-light-200 border-y px-3 py-2 font-sans">
                  <div class="flex flex-col gap-2" data-testid="comment-composer">
                    <span class="text-muted text-xs">{lines(composing)}{composing.side === 'old' ? ', removed' : ''}</span>
                    <Textarea bind:value={composing.body} rows={3} aria-label="Comment" placeholder="What should change here?" />
                    {#if composing.suggestion !== undefined}
                      <Textarea bind:value={composing.suggestion} rows={4} aria-label="Suggested change" class="font-mono text-xs" />
                    {/if}
                    <div class="flex flex-wrap justify-end gap-2">
                      {#if composing.suggestion === undefined}
                        <Button size="small" variant="ghost" color="secondary" class="mr-auto" onclick={() => (composing.suggestion = chosenText())}>
                          Suggest a change
                        </Button>
                      {:else}
                        <Button size="small" variant="ghost" color="secondary" class="mr-auto" onclick={() => (composing.suggestion = undefined)}>
                          No suggestion
                        </Button>
                      {/if}
                      <Button size="small" variant="ghost" color="secondary" onclick={() => comments.cancel()}>Cancel</Button>
                      <Button size="small" disabled={!composing.body.trim()} onclick={() => comments.save()}>
                        {composing.key ? 'Save comment' : 'Add comment'}
                      </Button>
                    </div>
                  </div>
                </td>
              </tr>
            {/if}
          {/if}
        {/each}
      </tbody>
    </table>
  </div>
  {#if diff.lines.length > limit}
    <div class="border-light-200 flex justify-center border-t p-1">
      <Button size="tiny" variant="ghost" color="secondary" onclick={() => (limit += PAGE * 5)}>
        Show {Math.min(diff.lines.length - limit, PAGE * 5)} more lines
      </Button>
    </div>
  {/if}
</details>
