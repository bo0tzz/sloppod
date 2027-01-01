<script lang="ts">
  import { Button, Checkbox, Field, IconButton, Input, Select, Text } from '@immich/ui';
  import { mdiClose, mdiPlus } from '@mdi/js';
  import RepoPicker, { type RepoOption } from './RepoPicker.svelte';
  import type { RepoRow, TokenChoice } from './StartingCard.svelte';
  import { attribution, namePlaceholder, offeredRepositories } from '#lib/repos.ts';

  /**
   * Repositories a session gets write access to, each with who it acts as there: the GitHub App or one of the user's
   * tokens. A new session's starting set and a graph's autopilot settings both list them so. `preferred` repositories
   * are offered first (a graph's own, say). Without `onNamed` there's no choice of branch naming, though a row keeps
   * what it has.
   */
  let {
    rows,
    tokens,
    repos,
    preferred = [],
    testid = 'starting',
    onAdd,
    onRemove,
    onRepo,
    onIdentity,
    onNamed,
  }: {
    rows: RepoRow[];
    tokens: TokenChoice[];
    /** What the GitHub App reaches. */
    repos: string[];
    preferred?: string[];
    /** What the rows' test ids start with: `{testid}-repos`, `{testid}-repo`, and so on. */
    testid?: string;
    onAdd: () => void;
    onRemove: (id: number) => void;
    onRepo: (id: number, repo: string) => void;
    onIdentity: (id: number, credential: string | null) => void;
    onNamed?: (id: number, named: boolean) => void;
  } = $props();

  const APP = 'app';
  const identities = $derived([
    { value: APP, label: 'The GitHub App' },
    ...tokens.map((token) => ({ value: token.id, label: token.label })),
  ]);
  /** A Forgejo's token is named with its host, which takes more room. */
  const hosts = $derived(tokens.some((token) => token.host));
  const tokenOf = (row: RepoRow) => tokens.find((token) => token.id === row.credential);
  /** A row acting as a token that's no longer the user's (deleted since it was saved): nothing is offered until it acts as someone else. */
  const gone = (row: RepoRow) => !!row.credential && !tokenOf(row);
  const identitiesOf = (row: RepoRow) =>
    gone(row) ? [{ value: row.credential as string, label: 'A deleted token' }, ...identities] : identities;
  const same = (a: string, b: string) => a.toLowerCase() === b.toLowerCase();
  const listed = (row: RepoRow) => !gone(row) && (tokenOf(row)?.repositories ?? repos).includes(row.repo);
  /** What a row can choose from: what its identity reaches, less what the other rows already have, the token's
   * writable repositories first and the rest marked (#352), and the preferred ones before the rest. A repository the
   * row has that its identity doesn't list (one saved before, or that the listing missed) is kept, so it still shows,
   * unless a token that reaches more shows it in its own field. */
  function choices(row: RepoRow): RepoOption[] {
    const taken = new Set(rows.filter((other) => other.id !== row.id).map((other) => other.repo));
    const token = tokenOf(row);
    const offered = offeredRepositories(
      (gone(row) ? [] : (token?.repositories ?? repos)).filter((name) => !taken.has(name)),
      token?.writable,
    );
    if (row.repo && !listed(row) && !token?.more) offered.push({ value: row.repo });
    const first = (option: RepoOption) => preferred.some((repo) => same(repo, option.value));
    return [...offered.filter(first), ...offered.filter((option) => !first(option))];
  }
  const shown = (row: RepoRow) => listed(row) || (!!row.repo && !tokenOf(row)?.more);
</script>

<div class="flex flex-col gap-2" data-testid="{testid}-repos">
  {#each rows as row (row.id)}
    {@const token = tokenOf(row)}
    <div class="flex flex-wrap items-end gap-2" data-testid="{testid}-repo">
      {#if tokens.length > 0 || gone(row)}
        <div class={['max-w-full', hosts ? 'w-80' : 'w-44']}>
          <Field label="Act as">
            <Select
              options={identitiesOf(row)}
              value={row.credential ?? APP}
              onChange={(value) => onIdentity(row.id, value === APP ? null : value)}
            />
          </Field>
        </div>
      {/if}
      <div class="min-w-48 grow">
        <RepoPicker
          label="Repository"
          options={choices(row)}
          value={shown(row) ? row.repo : undefined}
          onChange={(value) => onRepo(row.id, value)}
        />
      </div>
      {#if token?.more}
        <div class="min-w-40 grow">
          <Field label="Or another">
            <Input
              value={listed(row) ? '' : row.repo}
              placeholder={namePlaceholder(token)}
              autocomplete="off"
              data-testid="{testid}-unlisted-repo"
              oninput={(event) => onRepo(row.id, event.currentTarget.value.trim())}
            />
          </Field>
        </div>
      {/if}
      <IconButton
        icon={mdiClose}
        aria-label="Remove repository"
        variant="ghost"
        color="secondary"
        shape="round"
        size="small"
        onclick={() => onRemove(row.id)}
      />
    </div>
    {#if token}
      <Text color="muted" size="tiny">{attribution(token)}</Text>
    {:else if gone(row)}
      <Text color="danger" size="tiny" data-testid="{testid}-repo-token-gone">The token this acted as was deleted: choose who it acts as now.</Text>
    {/if}
    {#if row.repo && onNamed}
      <label
        class="flex items-center gap-2 text-xs"
        data-testid="{testid}-repo-named"
        title="For a repository where no sloppod/* branch may appear: the session asks for each branch it pushes, and you approve each one."
      >
        <Checkbox
          size="tiny"
          checked={row.named ?? false}
          aria-label="Name branches on {row.repo}"
          onCheckedChange={(on) => onNamed(row.id, on)}
        />
        The session names its own branches here, each approved by you (no <span class="font-mono">sloppod/*</span>)
      </label>
    {/if}
  {/each}
  <div>
    <Button size="tiny" shape="round" variant="ghost" leadingIcon={mdiPlus} onclick={onAdd}>Add repository</Button>
  </div>
</div>
