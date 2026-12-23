<script lang="ts">
  import { Alert, Button, Heading, IconButton, Input, LoadingSpinner, Text } from '@immich/ui';
  import { mdiPlus, mdiTrashCanOutline } from '@mdi/js';
  import { onMount } from 'svelte';
  import { api } from '#lib/api.ts';
  import { openHandlers } from '#lib/handlers.svelte.ts';

  /** The apps a shown file opens in from its card (ADR 34, 2026-12-23): sloppod's own, and the user's, added here with
   * a URL whose `{url}` is the file's link: an app's own scheme, or a web app that opens a file from a URL. */
  let loaded = $state(false);
  let loadError = $state<string | null>(null);
  let actionError = $state<string | null>(null);
  let busy = $state(false);
  let name = $state('');
  let template = $state('');
  let accepts = $state('');
  let hint = $state('');

  const errorText = (e: unknown) => (e instanceof Error ? e.message : String(e));

  async function refresh() {
    try {
      await api.listHandlers().then((list) => (openHandlers.list = list));
      loadError = null;
    } catch (e) {
      loadError = errorText(e);
    } finally {
      loaded = true;
    }
  }

  onMount(() => {
    void refresh();
  });

  async function add(event: SubmitEvent) {
    event.preventDefault();
    if (busy) return;
    busy = true;
    actionError = null;
    try {
      await api.addHandler({
        name: name.trim(),
        template: template.trim(),
        accepts: accepts.split(/[\s,]+/).filter(Boolean),
        hint: hint.trim() || undefined,
      });
      name = template = accepts = hint = '';
      await refresh();
    } catch (e) {
      actionError = errorText(e);
    } finally {
      busy = false;
    }
  }

  async function remove(id: string) {
    actionError = null;
    try {
      await api.removeHandler(id);
      await refresh();
    } catch (e) {
      actionError = errorText(e);
    }
  }
</script>

<section class="flex flex-col gap-3" data-testid="open-handlers" aria-labelledby="open-handlers-title">
  <div class="flex flex-col gap-1">
    <Heading tag="h2" size="tiny" id="open-handlers-title">Open in apps</Heading>
    <Text color="muted" size="small">
      Apps a shown file opens in from its card, for the files each one takes. Opening one publishes the file as it is at a
      link of its own, which the app fetches once, within a few minutes; the file's public link, if it has one, stays as
      it is. Add an app by the URL that opens a file in it, with <code>{'{url}'}</code> where the file's link goes: its own
      scheme, such as <code>orcaslicer://open?file={'{url}'}</code>, or a web app, such as
      <code>https://app.diagrams.net/#U{'{url}'}</code>.
    </Text>
  </div>

  {#if loadError}
    <Alert color="danger" size="small" title="Couldn't load your apps">{loadError}</Alert>
  {:else if !loaded}
    <div class="flex py-4"><LoadingSpinner /></div>
  {:else}
    <ul class="border-light-200 divide-light-200 divide-y rounded-xl border text-sm">
      {#each openHandlers.list as handler (handler.id)}
        <li class="flex items-center gap-3 px-3 py-2" data-testid="open-handler">
          <span class="min-w-0 grow">
            <span class="font-medium">{handler.name}</span>
            <span class="text-muted">for {handler.accepts.join(', ')}</span>
            <span class="text-muted block truncate font-mono text-xs" title={handler.template}>{handler.template}</span>
          </span>
          {#if handler.builtin}
            <span class="text-muted text-xs">built in</span>
          {:else}
            <IconButton
              icon={mdiTrashCanOutline}
              aria-label="Remove {handler.name}"
              variant="ghost"
              shape="round"
              size="small"
              color="danger"
              onclick={() => remove(handler.id)}
            />
          {/if}
        </li>
      {/each}
    </ul>
    {#if actionError}
      <Alert color="danger" size="small">{actionError}</Alert>
    {/if}
    <form class="flex flex-col gap-2" onsubmit={add} data-testid="open-handler-form">
      <div class="flex flex-wrap gap-2">
        <div class="min-w-40 grow"><Input bind:value={name} autocomplete="off" placeholder="draw.io" aria-label="App name" /></div>
        <div class="min-w-40 grow">
          <Input bind:value={accepts} autocomplete="off" placeholder="drawio, svg" aria-label="File extensions or types" />
        </div>
      </div>
      <Input
        bind:value={template}
        autocomplete="off"
        placeholder={'https://app.diagrams.net/#U{url}'}
        aria-label="URL that opens a file"
        class="font-mono"
      />
      <div class="flex items-center gap-2">
        <div class="grow">
          <Input bind:value={hint} autocomplete="off" placeholder="A hint under its button (optional)" aria-label="Hint" />
        </div>
        <Button
          type="submit"
          size="small"
          shape="round"
          variant="outline"
          leadingIcon={mdiPlus}
          loading={busy}
          disabled={!name.trim() || !template.trim() || !accepts.trim()}
        >
          Add app
        </Button>
      </div>
    </form>
  {/if}
</section>
