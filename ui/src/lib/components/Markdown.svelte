<script lang="ts">
  import { renderMarkdown } from '#lib/markdown.svelte.ts';

  /** `diagrams`: off while the text is still streaming in, so a half-written diagram shows as its source. */
  let {
    text,
    breaks = false,
    diagrams = true,
    class: className = '',
  }: { text: string; breaks?: boolean; diagrams?: boolean; class?: string } = $props();

  const html = $derived(renderMarkdown(text, { breaks, diagrams }));
</script>

<div class="markdown {className}">
  {@html html}
</div>
