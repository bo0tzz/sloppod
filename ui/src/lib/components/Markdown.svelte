<script lang="ts">
  import { mdiAlertCircleOutline, mdiCheck, mdiContentCopy } from '@mdi/js';
  import { renderMarkdown } from '#lib/markdown.svelte.ts';

  /** `diagrams`: off while the text is still streaming in, so a half-written diagram shows as its source. */
  let {
    text,
    breaks = false,
    diagrams = true,
    class: className = '',
  }: { text: string; breaks?: boolean; diagrams?: boolean; class?: string } = $props();

  const html = $derived(renderMarkdown(text, { breaks, diagrams }));

  let container: HTMLDivElement;

  const feedback = {
    idle: { icon: mdiContentCopy, label: 'Copy code' },
    copied: { icon: mdiCheck, label: 'Copied' },
    // The clipboard needs a secure context and the user's permission.
    failed: { icon: mdiAlertCircleOutline, label: "Couldn't copy" },
  };

  function show(button: HTMLButtonElement, state: keyof typeof feedback) {
    button.setAttribute('aria-label', feedback[state].label);
    button.title = feedback[state].label;
    button.dataset.state = state;
    button.querySelector('path')?.setAttribute('d', feedback[state].icon);
  }

  function copyButton(block: Element): HTMLButtonElement {
    const button = document.createElement('button');
    button.type = 'button';
    button.className = 'copy-code';
    const svg = document.createElementNS('http://www.w3.org/2000/svg', 'svg');
    svg.setAttribute('viewBox', '0 0 24 24');
    svg.setAttribute('aria-hidden', 'true');
    svg.append(document.createElementNS('http://www.w3.org/2000/svg', 'path'));
    button.append(svg);
    show(button, 'idle');
    let timer: ReturnType<typeof setTimeout> | undefined;
    button.addEventListener('click', async () => {
      try {
        await navigator.clipboard.writeText(block.querySelector('pre code')?.textContent ?? '');
        show(button, 'copied');
      } catch {
        show(button, 'failed');
      }
      clearTimeout(timer);
      timer = setTimeout(() => show(button, 'idle'), 2000);
    });
    return button;
  }

  // The rendered HTML is replaced whenever it changes, buttons and all, so each render's code blocks get theirs here.
  $effect(() => {
    void html;
    for (const block of container.querySelectorAll('.code-block')) {
      if (!block.querySelector(':scope > .copy-code')) block.append(copyButton(block));
    }
  });
</script>

<div class="markdown {className}" bind:this={container}>
  {@html html}
</div>
