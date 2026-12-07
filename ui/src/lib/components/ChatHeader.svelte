<script lang="ts">
  import { IconButton } from '@immich/ui';
  import { mdiArrowLeft, mdiMenu, mdiMenuOpen } from '@mdi/js';
  import type { Snippet } from 'svelte';
  import { sidebar } from '#lib/sidebar.svelte.ts';

  let {
    title,
    subtitle,
    subtitleHref,
    mono = true,
    back = true,
    actions,
  }: {
    title: string;
    subtitle?: string;
    /** Where the subtitle leads, if anywhere. */
    subtitleHref?: string;
    mono?: boolean;
    /** Whether a phone gets a way back to the home page, which the home page itself doesn't need. */
    back?: boolean;
    actions?: Snippet;
  } = $props();
</script>

<header class="border-light-200 flex h-14 shrink-0 items-center gap-1 border-b ps-1 pe-2 md:gap-2 md:ps-2">
  {#if back}
    <IconButton href="/" icon={mdiArrowLeft} aria-label="All sessions" variant="ghost" shape="round" color="secondary" class="md:hidden" />
  {/if}
  <!-- On narrow screens the open sidebar covers this button and has its own. -->
  {#if sidebar.available && (sidebar.wide || !sidebar.open)}
    <IconButton
      icon={sidebar.open ? mdiMenuOpen : mdiMenu}
      aria-label={sidebar.open ? 'Hide sessions' : 'Show sessions'}
      aria-expanded={sidebar.open}
      variant="ghost"
      shape="round"
      color="secondary"
      onclick={() => sidebar.toggle()}
    />
  {/if}
  <div class="flex min-w-0 grow flex-col">
    <h1 class="truncate text-sm leading-tight font-semibold md:text-base" data-testid="session-title">{title}</h1>
    {#if subtitle && subtitleHref}
      <a href={subtitleHref} class="text-muted truncate text-xs hover:underline {mono ? 'font-mono' : ''}" data-testid="session-subtitle">{subtitle}</a>
    {:else if subtitle}
      <span class="text-muted truncate text-xs {mono ? 'font-mono' : ''}" data-testid="session-subtitle">{subtitle}</span>
    {/if}
  </div>
  {@render actions?.()}
</header>
