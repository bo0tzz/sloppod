<script lang="ts">
  import { Alert, Button, Checkbox, Field, Heading, IconButton, Input, Text, Textarea, modalManager } from '@immich/ui';
  import { mdiClose, mdiGithub, mdiPencilOutline, mdiPlus, mdiRefresh, mdiTrashCanOutline } from '@mdi/js';
  import { onMount } from 'svelte';
  import { api, type FetchedSkill, type Skill, type SkillChange, type SkillFile } from '#lib/api.ts';
  import DiffView from '#lib/components/DiffView.svelte';
  import { parseUnifiedDiff } from '#lib/diff.ts';
  import { opensForAdding } from '#lib/forms.ts';

  /** The user's skills (#403): every one of their work sessions gets them, written where its agent loads skills. */
  let skills = $state<Skill[] | null>(null);
  let loadError = $state<string | null>(null);

  /** What's open: a skill being written (`'new'` or its id), or one being fetched from GitHub (`'github'`, or the id
   * of the skill it would update). */
  let writing = $state<string | null>(null);
  let fetching = $state<string | null>(null);

  let skillMd = $state('');
  /** The other files of a skill being written; ones that aren't text are kept as they are, not edited. */
  let files = $state<SkillFile[]>([]);

  let repo = $state('');
  let path = $state('');
  let reference = $state('');
  let fetched = $state<FetchedSkill | null>(null);

  let busy = $state(false);
  let formError = $state<string | null>(null);

  const TEMPLATE = '---\nname: my-skill\ndescription: What it does, and when to use it.\n---\n\n# My skill\n\n';

  const errorMessage = (e: unknown) => (e instanceof Error ? e.message : String(e));
  const short = (commit: string) => commit.slice(0, 7);
  const where = (skill: Skill) =>
    skill.git ? `${skill.git.repo}${skill.git.path ? `/${skill.git.path}` : ''}` : '';

  async function refresh() {
    try {
      skills = await api.listSkills();
      loadError = null;
    } catch (e) {
      loadError = errorMessage(e);
    }
  }

  onMount(() => {
    void refresh();
  });

  function close() {
    writing = null;
    fetching = null;
    fetched = null;
    formError = null;
  }

  async function write(skill: Skill | null) {
    close();
    if (!skill) {
      skillMd = TEMPLATE;
      files = [];
      writing = 'new';
      return;
    }
    try {
      const full = await api.getSkill(skill.id);
      skillMd = full.contents.find((file) => file.path === 'SKILL.md')?.content ?? '';
      files = full.contents.filter((file) => file.path !== 'SKILL.md');
      writing = skill.id;
    } catch (e) {
      loadError = errorMessage(e);
    }
  }

  async function saveWritten(event: SubmitEvent) {
    event.preventDefault();
    busy = true;
    formError = null;
    const body = { files: [{ path: 'SKILL.md', content: skillMd }, ...files.map((file) => ({ ...file, path: file.path.trim() }))] };
    try {
      if (writing === 'new') await api.createSkill(body);
      else if (writing) await api.replaceSkill(writing, body);
      close();
      await refresh();
    } catch (e) {
      formError = errorMessage(e);
    } finally {
      busy = false;
    }
  }

  function fromGitHub(skill: Skill | null) {
    close();
    repo = skill?.git?.repo ?? '';
    path = skill?.git?.path ?? '';
    reference = '';
    fetching = skill?.id ?? 'github';
  }

  async function fetchSkill(event: SubmitEvent) {
    event.preventDefault();
    busy = true;
    formError = null;
    fetched = null;
    try {
      fetched = await api.fetchSkill({
        repo: repo.trim(),
        path: path.trim(),
        ref: reference.trim(),
        ...(fetching && fetching !== 'github' ? { skill: fetching } : {}),
      });
    } catch (e) {
      formError = errorMessage(e);
    } finally {
      busy = false;
    }
  }

  async function saveFetched() {
    if (!fetched) return;
    busy = true;
    formError = null;
    try {
      if (fetching === 'github') await api.createSkill({ git: fetched.git });
      else if (fetching) await api.replaceSkill(fetching, { git: fetched.git });
      close();
      await refresh();
    } catch (e) {
      formError = errorMessage(e);
    } finally {
      busy = false;
    }
  }

  async function remove(skill: Skill) {
    const confirmed = await modalManager.showDialog({
      title: `Delete ${skill.name}?`,
      prompt: 'Your sessions stop getting it from their agent’s next start.',
      confirmText: 'Delete',
      icon: mdiTrashCanOutline,
    });
    if (!confirmed) return;
    try {
      await api.deleteSkill(skill.id);
      await refresh();
    } catch (e) {
      loadError = errorMessage(e);
    }
  }

  function describe(change: SkillChange) {
    const parts: string[] = [];
    if (change.sizes) {
      const [before, after] = change.sizes;
      parts.push(`${before ?? 'none'} → ${after ?? 'none'} bytes`);
    }
    if (change.executable !== undefined) parts.push(change.executable ? 'now executable' : 'no longer executable');
    return parts.join(', ');
  }
</script>

{#snippet writeForm(title: string)}
  <form use:opensForAdding={close} class="border-light-200 bg-light-50 flex flex-col gap-3 rounded-2xl border p-4" onsubmit={saveWritten} data-testid="skill-form">
    <Heading tag="h3" size="tiny">{title}</Heading>
    <Field label="SKILL.md" description="Frontmatter with its name and description, then its instructions.">
      <Textarea bind:value={skillMd} class="min-h-48 font-mono text-sm" />
    </Field>
    {#each files as file, index (index)}
      <div class="border-light-200 flex flex-col gap-2 rounded-xl border p-3" data-testid="skill-file">
        <div class="flex items-end gap-2">
          <div class="grow">
            <Field label="File path">
              <Input bind:value={file.path} class="font-mono" placeholder="references/notes.md" disabled={file.content === undefined} />
            </Field>
          </div>
          <IconButton icon={mdiClose} aria-label="Remove {file.path || 'this file'}" variant="ghost" shape="round" size="small" color="secondary" onclick={() => files.splice(index, 1)} />
        </div>
        {#if file.content === undefined}
          <Text color="muted" size="small">Not text: kept as it is.</Text>
        {:else}
          <Textarea bind:value={file.content} aria-label="Content of {file.path || 'the file'}" class="min-h-24 font-mono text-sm" />
          <label class="flex items-center gap-2 text-sm">
            <Checkbox bind:checked={file.executable} size="tiny" aria-label="Executable" />
            Executable
          </label>
        {/if}
      </div>
    {/each}
    <div>
      <Button size="small" shape="round" variant="ghost" leadingIcon={mdiPlus} onclick={() => files.push({ path: '', content: '', executable: false })}>
        Add a file
      </Button>
    </div>
    {#if formError}
      <Alert color="danger" size="small">{formError}</Alert>
    {/if}
    <div class="flex justify-end gap-2">
      <Button variant="ghost" color="secondary" shape="round" onclick={close}>Cancel</Button>
      <Button type="submit" shape="round" loading={busy}>Save</Button>
    </div>
  </form>
{/snippet}

{#snippet fetchForm(skill: Skill | null)}
  <form use:opensForAdding={close} class="border-light-200 bg-light-50 flex flex-col gap-3 rounded-2xl border p-4" onsubmit={fetchSkill} data-testid="skill-fetch">
    <Heading tag="h3" size="tiny">{skill ? `Update ${skill.name}` : 'Add a skill from GitHub'}</Heading>
    {#if skill?.git}
      <Text color="muted" size="small">At {short(skill.git.commit)} now. Fetch another commit to see what changes before you take it.</Text>
    {/if}
    <div class="grid gap-3 sm:grid-cols-2">
      <Field label="Repository" required="indicator">
        <Input bind:value={repo} autocomplete="off" class="font-mono" placeholder="owner/name" />
      </Field>
      <Field label="Directory" description="Where its SKILL.md is; empty for the root.">
        <Input bind:value={path} autocomplete="off" class="font-mono" placeholder="skills/my-skill" />
      </Field>
    </div>
    <Field label="Branch, tag or commit" description="Empty for the default branch. The skill is pinned to the commit it names.">
      <Input bind:value={reference} autocomplete="off" class="font-mono" placeholder="main" />
    </Field>
    {#if formError}
      <Alert color="danger" size="small">{formError}</Alert>
    {/if}
    <div class="flex justify-end gap-2">
      <Button variant="ghost" color="secondary" shape="round" onclick={close}>Cancel</Button>
      <Button type="submit" shape="round" variant={fetched ? 'outline' : 'filled'} loading={busy && !fetched} disabled={!repo.trim()}>Fetch</Button>
    </div>
    {#if fetched}
      <div class="border-light-200 flex flex-col gap-3 border-t pt-3" data-testid="skill-fetched">
        <div class="flex flex-col gap-1">
          <span class="font-mono text-sm font-medium">{fetched.name}</span>
          <Text size="small">{fetched.description}</Text>
          <Text color="muted" size="small">
            {fetched.git.repo} at <span class="font-mono">{short(fetched.git.commit)}</span>, {fetched.files.length} file{fetched.files.length === 1 ? '' : 's'}.
            Its scripts run in your sessions’ pods.
          </Text>
        </div>
        {#if fetched.changes}
          {#if fetched.changes.length === 0}
            <Text size="small" data-testid="skill-unchanged">Nothing changes.</Text>
          {:else}
            <div class="flex flex-col gap-2" data-testid="skill-changes">
              {#each fetched.changes as change (change.path)}
                {@const parsed = change.patch ? parseUnifiedDiff(change.patch)?.[0] : undefined}
                {#if parsed}
                  <DiffView diff={{ ...parsed, path: change.path }} open={change.status !== 'removed'} wrap />
                {/if}
                {#if !parsed || describe(change)}
                  <Text size="small" class="font-mono">{change.path}: {change.status}{describe(change) ? `, ${describe(change)}` : ''}</Text>
                {/if}
              {/each}
            </div>
          {/if}
        {:else}
          <details class="text-sm">
            <summary class="cursor-pointer">SKILL.md and its files</summary>
            <pre class="bg-light-100 mt-2 max-h-80 overflow-auto rounded-lg p-3 text-xs whitespace-pre-wrap">{fetched.skill_md}</pre>
            <ul class="text-muted mt-2 font-mono text-xs">
              {#each fetched.files as file (file.path)}
                <li>{file.path}{file.executable ? ' (executable)' : ''}</li>
              {/each}
            </ul>
          </details>
        {/if}
        <div class="flex justify-end">
          <Button shape="round" loading={busy} disabled={skill?.git?.commit === fetched.git.commit} onclick={saveFetched}>
            {skill ? `Update to ${short(fetched.git.commit)}` : 'Add skill'}
          </Button>
        </div>
      </div>
    {/if}
  </form>
{/snippet}

<section class="flex flex-col gap-3" data-testid="skills-section" aria-labelledby="skills-title">
  <div class="flex flex-col gap-1">
    <Heading tag="h2" size="tiny" id="skills-title">Your skills</Heading>
    <Text color="muted" size="small">
      Skills in the open Agent Skills format: a SKILL.md and the files it refers to. Every one of your sessions gets them
      where its agent loads skills, from the agent’s next start. One from GitHub stays at the commit you added it at until
      you update it.
    </Text>
  </div>

  {#if loadError}
    <Alert color="danger" size="small" title="Couldn't load your skills">{loadError}</Alert>
  {/if}
  {#if skills}
    {#if skills.length > 0}
      <ul class="border-light-200 divide-light-200 divide-y rounded-2xl border">
        {#each skills as skill (skill.id)}
          {#if writing === skill.id}
            <li class="p-2">{@render writeForm(`Edit ${skill.name}`)}</li>
          {:else if fetching === skill.id}
            <li class="p-2">{@render fetchForm(skill)}</li>
          {:else}
            <li class="flex flex-col gap-1 px-4 py-3" data-testid="skill">
              <div class="flex items-center gap-2">
                <div class="flex min-w-0 grow flex-col gap-0.5">
                  <span class="truncate font-mono text-sm font-medium" data-testid="skill-name">{skill.name}</span>
                  <span class="text-muted line-clamp-2 text-xs">{skill.description}</span>
                  <span class="text-muted text-xs" data-testid="skill-source">
                    {#if skill.git}
                      From <span class="font-mono">{where(skill)}</span> at <span class="font-mono">{short(skill.git.commit)}</span>
                    {:else}
                      Written here
                    {/if}
                    · {skill.files.length} file{skill.files.length === 1 ? '' : 's'}
                  </span>
                </div>
                {#if skill.git}
                  <IconButton icon={mdiRefresh} aria-label="Update {skill.name}" variant="ghost" shape="round" size="small" color="secondary" onclick={() => fromGitHub(skill)} />
                {:else}
                  <IconButton icon={mdiPencilOutline} aria-label="Edit {skill.name}" variant="ghost" shape="round" size="small" color="secondary" onclick={() => write(skill)} />
                {/if}
                <IconButton icon={mdiTrashCanOutline} aria-label="Delete {skill.name}" variant="ghost" shape="round" size="small" color="danger" onclick={() => remove(skill)} />
              </div>
              {#each skill.refused as refusal (refusal.agent)}
                <Text size="small" color="warning" data-testid="skill-refused">Sessions on {refusal.agent} go without it: {refusal.reason}</Text>
              {/each}
            </li>
          {/if}
        {/each}
      </ul>
    {:else}
      <Text color="muted" size="small" class="border-light-300 rounded-2xl border border-dashed px-4 py-3">No skills yet.</Text>
    {/if}
    {#if writing === 'new'}
      {@render writeForm('New skill')}
    {:else if fetching === 'github'}
      {@render fetchForm(null)}
    {:else}
      <div class="flex flex-wrap gap-2">
        <Button size="small" shape="round" variant="outline" leadingIcon={mdiPlus} onclick={() => write(null)}>Write a skill</Button>
        <Button size="small" shape="round" variant="outline" leadingIcon={mdiGithub} onclick={() => fromGitHub(null)}>Add from GitHub</Button>
      </div>
    {/if}
  {/if}
</section>
