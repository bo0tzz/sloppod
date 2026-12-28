<script lang="ts">
  import { Alert, Button, Field, Heading, IconButton, Input, Select, Text, Textarea, modalManager, toastManager } from '@immich/ui';
  import { mdiCallMerge, mdiPencilOutline, mdiPlus, mdiTrashCanOutline } from '@mdi/js';
  import { onMount } from 'svelte';
  import { api, type Tag } from '#lib/api.ts';
  import { opensForAdding } from '#lib/forms.ts';

  /** The user's tags (ADR 31): what they're called, which repositories apply them, and renaming, merging and deleting. */
  let tags = $state<Tag[] | null>(null);
  let loadError = $state<string | null>(null);
  let showUnused = $state(false);

  /** The tag being edited, `'new'` for a new one. */
  let editing = $state<string | null>(null);
  let name = $state('');
  let rules = $state('');
  let instructions = $state('');
  let saving = $state(false);
  let formError = $state<string | null>(null);

  let merging = $state<string | null>(null);
  let mergeInto = $state('');

  const errorMessage = (e: unknown) => (e instanceof Error ? e.message : String(e));
  // The most used first: one tag per repository adds up, and the ones in use are what's looked for.
  const sorted = $derived([...(tags ?? [])].sort((a, b) => b.sessions - a.sessions || a.name.localeCompare(b.name)));
  const used = $derived(sorted.filter((tag) => tag.sessions > 0));
  const unused = $derived(sorted.filter((tag) => tag.sessions === 0));
  const shown = $derived(showUnused ? sorted : used);

  async function refresh() {
    try {
      tags = await api.listTags();
      loadError = null;
    } catch (e) {
      loadError = errorMessage(e);
    }
  }

  onMount(() => {
    void refresh();
  });

  function edit(tag: Tag | null) {
    merging = null;
    editing = tag?.id ?? 'new';
    name = tag?.name ?? '';
    rules = tag?.rules.join('\n') ?? '';
    instructions = tag?.instructions ?? '';
    formError = null;
  }

  async function save(event: SubmitEvent) {
    event.preventDefault();
    saving = true;
    formError = null;
    const body = {
      name: name.trim(),
      rules: rules
        .split(/[\n,]/)
        .map((rule) => rule.trim())
        .filter(Boolean),
      instructions: instructions.trim() || null,
    };
    try {
      if (editing === 'new') await api.createTag(body);
      else if (editing) await api.editTag(editing, body);
      editing = null;
      await refresh();
    } catch (e) {
      formError = errorMessage(e);
    } finally {
      saving = false;
    }
  }

  function startMerge(tag: Tag) {
    editing = null;
    merging = tag.id;
    mergeInto = '';
  }

  async function merge(tag: Tag) {
    const into = tags?.find((other) => other.id === mergeInto);
    if (!into) return;
    try {
      await api.mergeTag(tag.id, into.id);
      toastManager.success(`Merged ${tag.name} into ${into.name}`);
      merging = null;
      await refresh();
    } catch (e) {
      toastManager.danger({ title: `Couldn't merge ${tag.name}`, description: errorMessage(e) });
    }
  }

  async function remove(tag: Tag) {
    const confirmed = await modalManager.showDialog({
      title: `Delete ${tag.name}?`,
      prompt:
        tag.sessions > 0
          ? `It comes off the ${tag.sessions === 1 ? 'session' : `${tag.sessions} sessions`} that carry it. The sessions stay as they are otherwise.`
          : 'No session carries it.',
      confirmText: 'Delete',
      icon: mdiTrashCanOutline,
    });
    if (!confirmed) return;
    try {
      await api.deleteTag(tag.id);
      await refresh();
    } catch (e) {
      toastManager.danger({ title: `Couldn't delete ${tag.name}`, description: errorMessage(e) });
    }
  }
</script>

{#snippet form(title: string)}
  <form use:opensForAdding={() => (editing = null)} class="border-light-200 bg-light-50 flex flex-col gap-3 rounded-2xl border p-4" onsubmit={save} data-testid="tag-form">
    <Heading tag="h3" size="tiny">{title}</Heading>
    <Field label="Name" required="indicator">
      <Input bind:value={name} autocomplete="off" maxlength={140} placeholder="ui" />
    </Field>
    <Field
      label="Repositories"
      description="One pattern a line, like immich-app/*, or git.example.com/*/* for a Forgejo's: a session granted a repository that matches gets the tag. Applies to repositories granted from now on."
    >
      <Textarea bind:value={rules} class="min-h-20 font-mono text-sm" placeholder="owner/name" />
    </Field>
    <Field
      label="Instructions"
      description="Added to the instructions of every session with the tag, after yours and before the repository's AGENTS.md. A change reaches a running session at its agent's next start. The agent can't add or remove a tag with instructions without your approval."
    >
      <Textarea bind:value={instructions} class="min-h-24 font-mono text-sm" placeholder="Markdown, e.g. - Use @immich/ui's components." />
    </Field>
    {#if formError}
      <Alert color="danger" size="small">{formError}</Alert>
    {/if}
    <div class="flex justify-end gap-2">
      <Button variant="ghost" color="secondary" shape="round" onclick={() => (editing = null)}>Cancel</Button>
      <Button type="submit" shape="round" loading={saving} disabled={!name.trim()}>Save</Button>
    </div>
  </form>
{/snippet}

<section class="flex flex-col gap-3" data-testid="tags-section" aria-labelledby="tags-title">
  <div class="flex flex-col gap-1">
    <Heading tag="h2" size="tiny" id="tags-title">Tags</Heading>
    <Text color="muted" size="small">
      Labels to find your sessions by, in the session list. A session is tagged with the repositories it's given, each
      under its own tag unless one of yours names it; you add and remove the rest from a session's details. A tag changes
      nothing about how a session runs unless you give it instructions.
    </Text>
  </div>

  {#if loadError}
    <Alert color="danger" size="small" title="Couldn't load your tags">{loadError}</Alert>
  {:else if tags}
    {#if shown.length > 0}
      <ul class="border-light-200 divide-light-200 divide-y rounded-2xl border">
        {#each shown as tag (tag.id)}
          {#if editing === tag.id}
            <li class="p-2">{@render form(`Edit ${tag.name}`)}</li>
          {:else}
            <li class="flex flex-col gap-2 px-4 py-3" data-testid="tag">
              <div class="flex items-center gap-2">
                <div class="flex min-w-0 grow flex-col gap-0.5">
                  <span class="truncate text-sm font-medium" data-testid="tag-name">{tag.name}</span>
                  <span class="text-muted text-xs">
                    {tag.sessions} session{tag.sessions === 1 ? '' : 's'}{#if tag.rules.length > 0}{' · '}<span class="font-mono">{tag.rules.join(', ')}</span>{/if}{#if tag.instructions}{' · '}<span data-testid="tag-instructions">with instructions</span>{/if}
                  </span>
                </div>
                <IconButton icon={mdiPencilOutline} aria-label="Edit {tag.name}" variant="ghost" shape="round" size="small" color="secondary" onclick={() => edit(tag)} />
                <IconButton
                  icon={mdiCallMerge}
                  aria-label="Merge {tag.name} into another tag"
                  variant="ghost"
                  shape="round"
                  size="small"
                  color="secondary"
                  disabled={tags.length < 2}
                  onclick={() => startMerge(tag)}
                />
                <IconButton icon={mdiTrashCanOutline} aria-label="Delete {tag.name}" variant="ghost" shape="round" size="small" color="danger" onclick={() => remove(tag)} />
              </div>
              {#if merging === tag.id}
                <div class="flex flex-wrap items-end gap-2" data-testid="tag-merge">
                  <div class="min-w-48 grow">
                    <Field label="Merge into" description="It gains this tag's sessions, repositories and instructions, and this tag goes.">
                      <Select
                        options={[{ value: '', label: 'Choose a tag' }, ...sorted.filter((other) => other.id !== tag.id).map((other) => ({ value: other.id, label: other.name }))]}
                        bind:value={mergeInto}
                      />
                    </Field>
                  </div>
                  <Button variant="ghost" color="secondary" shape="round" size="small" onclick={() => (merging = null)}>Cancel</Button>
                  <Button shape="round" size="small" disabled={!mergeInto} onclick={() => merge(tag)}>Merge</Button>
                </div>
              {/if}
            </li>
          {/if}
        {/each}
      </ul>
    {:else}
      <Text color="muted" size="small" class="border-light-300 rounded-2xl border border-dashed px-4 py-3">
        {tags.length > 0 ? 'No tag is on a session.' : 'No tags yet.'}
      </Text>
    {/if}
    {#if unused.length > 0}
      <button type="button" class="text-muted self-start text-xs underline" onclick={() => (showUnused = !showUnused)}>
        {showUnused ? 'Hide' : 'Show'} {unused.length} unused
      </button>
    {/if}
    {#if editing === 'new'}
      {@render form('New tag')}
    {:else}
      <div>
        <Button size="small" shape="round" variant="outline" leadingIcon={mdiPlus} onclick={() => edit(null)}>Add tag</Button>
      </div>
    {/if}
  {/if}
</section>
