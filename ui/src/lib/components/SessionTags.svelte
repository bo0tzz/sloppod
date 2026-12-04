<script lang="ts">
  import { Icon, toastManager } from '@immich/ui';
  import { mdiClose } from '@mdi/js';
  import { api, type Session } from '#lib/api.ts';

  /** A session's tags (ADR 31), taken off one by one, and added by name: a new name makes the tag. */
  let { session, onChange }: { session: Session; onChange: (session: Session) => void } = $props();

  let name = $state('');
  let busy = $state(false);
  /** The user's tag names, offered while typing; fetched when the field is first used. */
  let known = $state<string[] | null>(null);
  const offered = $derived(
    (known ?? []).filter((known) => !session.tags.some((tag) => tag.name.toLowerCase() === known.toLowerCase())),
  );

  async function loadKnown() {
    try {
      known = (await api.listTags()).map((tag) => tag.name);
    } catch {
      // Only the suggestions are missing.
    }
  }

  async function change(action: () => Promise<Session>, failure: string) {
    busy = true;
    try {
      onChange(await action());
      return true;
    } catch (e) {
      toastManager.danger({ title: failure, description: e instanceof Error ? e.message : String(e) });
      return false;
    } finally {
      busy = false;
    }
  }

  async function add(event: SubmitEvent) {
    event.preventDefault();
    const wanted = name.trim();
    if (!wanted || busy) return;
    if (await change(() => api.tagSession(session.id, wanted), `Couldn't tag it ${wanted}`)) {
      name = '';
      if (known && !known.some((tag) => tag.toLowerCase() === wanted.toLowerCase())) known = [...known, wanted];
    }
  }
</script>

<section class="flex flex-col gap-2" aria-labelledby="session-tags-title" data-testid="session-tags-editor">
  <h2 class="text-sm font-semibold" id="session-tags-title">Tags</h2>
  {#if session.tags.length > 0}
    <ul class="flex flex-wrap gap-1.5">
      {#each session.tags as tag (tag.id)}
        <li class="bg-light-200 flex max-w-full items-center gap-0.5 rounded-full ps-2 pe-0.5 text-xs" data-testid="session-tag">
          <span class="truncate">{tag.name}</span>
          <button
            type="button"
            class="hover:bg-light-300 rounded-full p-0.5"
            aria-label="Remove the tag {tag.name}"
            title="Remove"
            disabled={busy}
            onclick={() => change(() => api.untagSession(session.id, tag.id), `Couldn't remove ${tag.name}`)}
          >
            <Icon icon={mdiClose} size="1em" aria-hidden />
          </button>
        </li>
      {/each}
    </ul>
  {:else}
    <p class="text-muted text-xs">None yet.</p>
  {/if}
  <form class="flex" onsubmit={add}>
    <input
      bind:value={name}
      list="session-tag-names"
      maxlength={140}
      autocomplete="off"
      placeholder="Add a tag…"
      aria-label="Add a tag"
      class="border-light-300 bg-light w-full rounded-full border px-3 py-1 text-xs"
      onfocus={() => known === null && loadKnown()}
    />
    <datalist id="session-tag-names">
      {#each offered as option (option)}
        <option value={option}></option>
      {/each}
    </datalist>
  </form>
</section>
