<script lang="ts">
  import { Alert, Heading, IconButton, LoadingSpinner } from '@immich/ui';
  import { mdiCogOutline, mdiFileTreeOutline, mdiPlus } from '@mdi/js';
  import { onMount } from 'svelte';
  import { page } from '$app/state';
  import { api } from '#lib/api.ts';
  import AutopilotOverview from '#lib/components/AutopilotOverview.svelte';
  import ChatHeader from '#lib/components/ChatHeader.svelte';
  import Dashboard from '#lib/components/Dashboard.svelte';
  import QuotaMeters from '#lib/components/QuotaMeters.svelte';
  import SessionList from '#lib/components/SessionList.svelte';
  import WorkFrontier from '#lib/components/WorkFrontier.svelte';
  import { sessions } from '#lib/sessions.svelte.ts';
  import { sidebar } from '#lib/sidebar.svelte.ts';

  let noClaude = $state(false);
  let noRepos = $state(false);
  /** The autopilot run the dashboard is anchored on, if any (#137). */
  const run = $derived(page.url.searchParams.get('run') ?? undefined);

  onMount(async () => {
    const [credentials, repos] = await Promise.allSettled([api.listCredentials(), api.listRepos()]);
    noClaude = credentials.status === 'fulfilled' && !credentials.value.some((credential) => credential.kind === 'claude');
    const forgejo = credentials.status === 'fulfilled' && credentials.value.some((credential) => credential.kind === 'forgejo');
    noRepos = repos.status === 'fulfilled' && repos.value.length === 0 && !forgejo;
  });
</script>

<svelte:head>
  <title>{run ? 'Autopilot run' : 'Home'} · sloppod</title>
</svelte:head>

<div class="flex h-full min-h-0 flex-col">
  <ChatHeader
    title={run ? 'Autopilot run' : 'Home'}
    subtitle={run ? 'What it did, and its digest' : "What needs you, what's running, and what happened"}
    mono={false}
    back={Boolean(run)}
  >
    {#snippet actions()}
      <!-- The sidebar has these while it's open; on a phone there isn't one. -->
      {#if !sidebar.available || !sidebar.open}
        <IconButton href="/new" icon={mdiPlus} aria-label="New session" shape="round" />
        <IconButton href="/work" icon={mdiFileTreeOutline} aria-label="Work" variant="ghost" shape="round" color="secondary" />
        <IconButton href="/settings" icon={mdiCogOutline} aria-label="Settings" variant="ghost" shape="round" color="secondary" />
      {/if}
    {/snippet}
  </ChatHeader>
  <div class="min-h-0 grow overflow-y-auto">
    <div class="mx-auto flex w-full max-w-3xl flex-col gap-6 px-4 pt-4 pb-8">
      {#if noClaude}
        <div data-testid="nudge-claude">
          <Alert color="warning" size="small" title="No Claude account">
            Sessions need one to start. <a href="/settings" class="underline">Add it in settings</a>.
          </Alert>
        </div>
      {/if}
      {#if noRepos}
        <div data-testid="nudge-repos">
          <Alert color="info" size="small" title="No repositories available">
            Sessions can still chat, but can't work on code. <a href="/settings" class="underline">Add a GitHub App or a Forgejo account in settings</a>.
          </Alert>
        </div>
      {/if}

      {#if !sidebar.available}
        <!-- The sidebar has the usage meters where there is one. -->
        <QuotaMeters framed />
      {/if}

      <AutopilotOverview />

      {#if sessions.error}
        <Alert color="danger" title="Couldn't load sessions" size="small">{sessions.error}</Alert>
      {/if}

      {#if !sessions.loaded}
        <div class="flex justify-center py-12"><LoadingSpinner size="large" /></div>
      {:else}
        {#key run}
          <Dashboard {run} />
        {/key}
      {/if}

      {#if !run}
        <WorkFrontier />
      {/if}

      {#if !sidebar.available && sessions.loaded}
        <!-- On a phone the home page is where the session list is, less the sessions the dashboard has as cards above. -->
        <section class="flex flex-col gap-2" data-testid="all-sessions">
          <Heading tag="h2" size="tiny">{run ? 'Sessions' : 'Other sessions'}</Heading>
          <SessionList sessions={sessions.sorted} unknown={sessions.lost} skip={run ? [] : ['waiting', 'working']} />
        </section>
      {/if}
    </div>
  </div>
</div>
