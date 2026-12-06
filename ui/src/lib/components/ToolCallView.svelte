<script lang="ts">
  import { Icon } from '@immich/ui';
  import { mdiChevronRight } from '@mdi/js';
  import type { ToolItem } from '#lib/acp/transcript.svelte.ts';
  import { toolImages } from '#lib/images.ts';
  import { hasInput, toolKindIcons, toolStatuses, toolTitle } from '#lib/presentation.ts';
  import { toolWorkIds, workHref, workTitle } from '#lib/work-refs.svelte.ts';
  import ToolContent from './ToolContent.svelte';

  let { tool }: { tool: ToolItem } = $props();

  let open = $state(false);
  const status = $derived(toolStatuses[tool.status] ?? toolStatuses.pending);
  const display = $derived(toolTitle(tool.title));
  /** Shown below the call, folded or not: an image the agent read, such as a screenshot, is for the user to see too. */
  const images = $derived(toolImages(tool.content));
  /** The work items a work tool touched, to click through to. */
  const workItems = $derived.by(() => {
    const output = tool.content.map((block) => (block.type === 'content' && block.content.type === 'text' ? block.content.text : '')).join('\n');
    return toolWorkIds(tool.title, tool.rawInput, output).flatMap((id) => {
      const title = workTitle(id);
      return title ? [{ id, title }] : [];
    });
  });
  const hasDetails = $derived(tool.content.length > 0 || tool.locations.length > 0 || hasInput(tool.rawInput));
</script>

<div
  class="border-light-200 bg-light-50 rounded-xl border"
  data-testid="tool-call"
  data-status={tool.status}
  data-kind={tool.kind}
>
  <details bind:open class="group">
    <summary
      class="flex cursor-pointer list-none items-center gap-2 px-3 py-2 text-sm [&::-webkit-details-marker]:hidden"
    >
      <Icon icon={toolKindIcons[tool.kind] ?? toolKindIcons.other} class="text-muted shrink-0" size="1.1em" aria-hidden />
      <span class="min-w-0 grow truncate {tool.kind === 'execute' ? 'font-mono text-xs' : ''}" title={tool.title}>
        {display.title}
      </span>
      <span class="text-muted hidden shrink-0 text-xs sm:inline">{display.server ?? tool.kind.replace('_', ' ')}</span>
      <Icon icon={status.icon} class="shrink-0 {status.class}" size="1.1em" title={status.label} />
      <Icon
        icon={mdiChevronRight}
        class="text-muted shrink-0 transition-transform group-open:rotate-90 {hasDetails ? '' : 'invisible'}"
        aria-hidden
      />
    </summary>
    {#if open && hasDetails}
      <div class="border-light-200 border-t p-3">
        <ToolContent
          content={tool.content}
          locations={tool.locations}
          terminals={tool.terminals}
          rawInput={tool.rawInput}
          images={false}
        />
      </div>
    {/if}
  </details>
  {#if workItems.length > 0}
    <div class="flex flex-wrap gap-x-3 gap-y-1 px-3 pb-2 text-sm" data-testid="tool-work-items">
      {#each workItems as item (item.id)}
        <a href={workHref(item.id)} class="text-primary min-w-0 truncate underline">{item.title}</a>
      {/each}
    </div>
  {/if}
  {#if images.length > 0}
    <div class="flex flex-wrap gap-2 px-3 pb-3" data-testid="tool-images">
      {#each images as src, index (index)}
        <img {src} alt="" class="max-h-96 max-w-full rounded-lg" />
      {/each}
    </div>
  {/if}
</div>
