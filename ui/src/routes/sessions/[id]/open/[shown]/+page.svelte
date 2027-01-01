<script lang="ts">
  import { page } from '$app/state';
  import { LoadingSpinner, Text, Theme, themeManager } from '@immich/ui';
  import { onMount } from 'svelte';
  import { api } from '#lib/api.ts';
  import { isPort, paneLogin } from '#lib/shown.ts';

  /**
   * A stable link to what the pane shows, for a new tab: the pane's own login is one-time and lasts 30 seconds, so
   * this mints one when the tab opens and replaces itself with it.
   */
  let error = $state<string | null>(null);
  /** Sent on to the login: a file the browser downloads rather than shows leaves this page where it is. */
  let sent = $state(false);

  onMount(() => {
    const session = page.params.id!;
    const id = page.params.shown!;
    let left = false;
    (async () => {
      try {
        const shown = (await api.listShown(session)).find((item) => item.id === id);
        if (!shown) throw new Error("the session hasn't shown it");
        if (shown.retracted_at !== undefined) throw new Error('the agent took it back');
        if (left) return;
        const target = isPort(shown) ? { kind: 'port' as const, port: shown } : { kind: 'file' as const, file: shown };
        const { url } = await api.mintPreview(session, paneLogin(target, themeManager.value === Theme.Dark));
        if (left) return;
        sent = true;
        window.location.replace(url);
      } catch (e) {
        error = e instanceof Error ? e.message : String(e);
      }
    })();
    return () => (left = true);
  });
</script>

<div class="flex h-full items-center justify-center p-6 text-center" data-testid="shown-opening">
  {#if error}
    <Text color="muted" data-testid="shown-open-failed">Couldn't open it: {error}</Text>
  {:else if sent}
    <Text color="muted" data-testid="shown-open-sent">Opening it. If your browser downloaded it instead, you can close this tab.</Text>
  {:else}
    <LoadingSpinner />
  {/if}
</div>
