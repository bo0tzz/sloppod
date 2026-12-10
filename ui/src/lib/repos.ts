import type { RepoOption } from './components/RepoPicker.svelte';
import type { TokenChoice } from './components/StartingCard.svelte';
import { api, type Credential, type GitHubUserConfig } from './api.ts';

/**
 * What a token's repositories come to in a picker (#352): the ones it can push to first, then the rest, each in name
 * order, the rest marked because a session on one can't push its branch. A credential added before the runtime kept
 * that list has no `writable`, and its repositories are offered as they come, unmarked.
 */
export function offeredRepositories(repositories: string[], writable?: string[]): RepoOption[] {
  if (!writable) return repositories.map((repo) => ({ value: repo }));
  const pushable = new Set(writable);
  const byName = (a: string, b: string) => a.toLowerCase().localeCompare(b.toLowerCase());
  const canPush = repositories.filter((repo) => pushable.has(repo)).sort(byName);
  const readOnly = repositories.filter((repo) => !pushable.has(repo)).sort(byName);
  return [
    ...canPush.map((repo) => ({ value: repo })),
    ...readOnly.map((repo) => ({ value: repo, label: `${repo} (read-only)` })),
  ];
}

/** The page of a repository's board (ADR 33), for `owner/name`. */
export function boardHref(repo: string): string {
  return `/repos/${repo.split('/').map(encodeURIComponent).join('/')}`;
}

/** A branch of `owner/name` on GitHub; a branch name's slashes are path separators there. */
export function branchHref(repo: string, branch: string): string {
  const path = (value: string) => value.split('/').map(encodeURIComponent).join('/');
  return `https://github.com/${path(repo)}/tree/${path(branch)}`;
}

/** One of the user's GitHub tokens (`github-user`) as a repository picker offers it. */
export function tokenChoice(credential: Credential): TokenChoice {
  const config = credential.config as unknown as GitHubUserConfig;
  return {
    id: credential.id,
    label: `${config.login} (${credential.name})`,
    repositories: config.repositories,
    writable: config.writable,
    more: config.more_repositories,
  };
}

/**
 * One of the user's GitHub tokens read again from GitHub, which may have given it repositories since it was last read;
 * null if that fails, when what was read before stands.
 */
export async function refreshedToken(id: string): Promise<TokenChoice | null> {
  return api.refreshCredential(id).then(tokenChoice, () => null);
}

/** `tokens` with `fresh` in place of the one it's a newer read of. */
export function withToken(tokens: TokenChoice[], fresh: TokenChoice | null): TokenChoice[] {
  return fresh ? tokens.map((token) => (token.id === fresh.id ? fresh : token)) : tokens;
}

/**
 * `repo` as `token` lists it (GitHub's names are case-insensitive), `repo` itself if the token reaches more than it
 * lists, or null if it can't be picked with the token.
 */
export function reachedAs(token: TokenChoice, repo: string): string | null {
  const listed = token.repositories.find((candidate) => candidate.toLowerCase() === repo.toLowerCase());
  return listed ?? (token.more ? repo : null);
}
