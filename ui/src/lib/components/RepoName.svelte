<script lang="ts">
  import type { HTMLAttributes } from 'svelte/elements';
  import { forgeHost } from '#lib/forge.ts';

  /** A repository's name, with `suffix` after it (`#12`), cut short where there's no room: its forge's host first, since
   * the rest is what tells it from the user's others. */
  let { repo, suffix = '', class: className, ...rest }: { repo: string; suffix?: string } & HTMLAttributes<HTMLSpanElement> = $props();

  const host = $derived(forgeHost(repo));
</script>

<span class={['flex min-w-0', className]} {...rest}
  >{#if host}<span class="shrink-[999] truncate">{host}/</span>{/if}<span class="truncate">{host ? repo.slice(host.length + 1) : repo}{suffix}</span></span
>
