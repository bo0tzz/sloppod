<script lang="ts">
  import { Alert, Button, Heading, IconButton, Input, LoadingSpinner, Text } from '@immich/ui';
  import { mdiPlus, mdiTrashCanOutline } from '@mdi/js';
  import { onMount } from 'svelte';
  import { api, type DirectHosts } from '#lib/api.ts';
  import { absoluteTime } from '#lib/format.ts';

  /** The hosts all the user's sessions reach directly (#95), added here or by approving a session's request for one;
   * and, folded, the deployment's package hosts, which sessions with `packages` reach. */
  let hosts = $state<DirectHosts | null>(null);
  let loadError = $state<string | null>(null);
  let actionError = $state<string | null>(null);
  let adding = $state('');
  let busy = $state(false);
  let showPackages = $state(false);

  const errorText = (e: unknown) => (e instanceof Error ? e.message : String(e));

  async function refresh() {
    try {
      hosts = await api.listHosts();
      loadError = null;
    } catch (e) {
      loadError = errorText(e);
    }
  }

  onMount(() => {
    void refresh();
  });

  async function add(event: SubmitEvent) {
    event.preventDefault();
    const host = adding.trim();
    if (!host || busy) return;
    busy = true;
    actionError = null;
    try {
      await api.addHost(host);
      adding = '';
      await refresh();
    } catch (e) {
      actionError = errorText(e);
    } finally {
      busy = false;
    }
  }

  async function remove(host: string) {
    actionError = null;
    try {
      await api.removeHost(host);
      await refresh();
    } catch (e) {
      actionError = errorText(e);
    }
  }
</script>

<section class="flex flex-col gap-3" data-testid="hosts-section" aria-labelledby="hosts-title">
  <div class="flex flex-col gap-1">
    <Heading tag="h2" size="tiny" id="hosts-title">Hosts</Heading>
    <Text color="muted" size="small">
      Hosts all your sessions reach directly, on ports 443 and 80, without credentials: a private registry or forge, a
      chart repository. A change reaches running sessions at once. A host for one session only is in its grants.
    </Text>
  </div>

  {#if loadError}
    <Alert color="danger" size="small" title="Couldn't load your hosts">{loadError}</Alert>
  {:else if hosts === null}
    <div class="flex py-4"><LoadingSpinner /></div>
  {:else}
    {#if hosts.own.length > 0}
      <ul class="border-light-200 divide-light-200 divide-y rounded-xl border text-sm">
        {#each hosts.own as host (host.host)}
          <li class="flex items-center gap-3 px-3 py-2" data-testid="owner-host">
            <span class="min-w-0 grow truncate font-mono" title="Added {absoluteTime(host.added_at)}">{host.host}</span>
            <IconButton
              icon={mdiTrashCanOutline}
              aria-label="Remove {host.host}"
              variant="ghost"
              shape="round"
              size="small"
              color="danger"
              onclick={() => remove(host.host)}
            />
          </li>
        {/each}
      </ul>
    {:else}
      <Text color="muted" size="small" class="border-light-300 rounded-2xl border border-dashed px-4 py-3">No hosts of yours yet.</Text>
    {/if}
    {#if actionError}
      <Alert color="danger" size="small">{actionError}</Alert>
    {/if}
    <form class="flex items-center gap-2" onsubmit={add} data-testid="owner-host-form">
      <div class="grow">
        <Input bind:value={adding} autocomplete="off" placeholder="git.example.com" aria-label="Host" class="font-mono" />
      </div>
      <Button type="submit" size="small" shape="round" variant="outline" leadingIcon={mdiPlus} loading={busy} disabled={!adding.trim()}>
        Add host
      </Button>
    </form>
    {#if hosts.packages.length > 0}
      <button type="button" class="text-muted self-start text-xs underline" onclick={() => (showPackages = !showPackages)}>
        {showPackages ? 'Hide' : 'Show'} the {hosts.packages.length} package hosts that sessions with packages reach
      </button>
      {#if showPackages}
        <p class="text-muted font-mono text-xs break-words" data-testid="package-hosts">{hosts.packages.join(', ')}</p>
      {/if}
    {/if}
  {/if}
</section>
