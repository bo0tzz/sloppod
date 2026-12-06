<script lang="ts">
  import { Text } from '@immich/ui';
  import type { SkillChange } from '#lib/api.ts';
  import DiffView from '#lib/components/DiffView.svelte';
  import { parseUnifiedDiff } from '#lib/diff.ts';

  /** What changes in a skill, file by file: a text file's lines, another's size, and whether it's executable. */
  let { changes }: { changes: SkillChange[] } = $props();

  function describe(change: SkillChange) {
    const parts: string[] = [];
    if (change.sizes) {
      const [before, after] = change.sizes;
      parts.push(`${before ?? 'none'} → ${after ?? 'none'} bytes`);
    }
    if (change.executable !== undefined) parts.push(change.executable ? 'now executable' : 'no longer executable');
    return parts.join(', ');
  }
</script>

{#if changes.length === 0}
  <Text size="small" data-testid="skill-unchanged">Nothing changes.</Text>
{:else}
  <div class="flex flex-col gap-2" data-testid="skill-changes">
    {#each changes as change (change.path)}
      {@const parsed = change.patch ? parseUnifiedDiff(change.patch)?.[0] : undefined}
      {#if parsed}
        <DiffView diff={{ ...parsed, path: change.path }} open={change.status !== 'removed'} wrap />
      {/if}
      {#if !parsed || describe(change)}
        <Text size="small" class="font-mono">{change.path}: {change.status}{describe(change) ? `, ${describe(change)}` : ''}</Text>
      {/if}
    {/each}
  </div>
{/if}
