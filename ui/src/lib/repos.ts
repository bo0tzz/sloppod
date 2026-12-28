import type { RepoOption } from './components/RepoPicker.svelte';
import type { TokenChoice } from './components/StartingCard.svelte';
import type { Credential, ForgejoConfig, GitHubUserConfig } from './api.ts';
import { forgeHost } from './forge.ts';

/** Nothing here imports the app at runtime, so it's tested in Node; reading a token again is in `repo-tokens.ts`. */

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

/** The page of a repository's board (ADR 33), for `owner/name` or `host/owner/name`. */
export function boardHref(repo: string): string {
  return `/repos/${repo.split('/').map(encodeURIComponent).join('/')}`;
}

/** Of the repositories a session can be given without saying who it acts as (`GET /repos`), the ones it gets through the
 * GitHub App; the rest are on a Forgejo, as a bot of the user's, whose token offers them. */
export const throughApp = (repos: string[]): string[] => repos.filter((repo) => forgeHost(repo) === null);

/** The user's credentials a repository can be granted with, beside the GitHub App: GitHub tokens, then Forgejo's. */
export function tokenChoices(credentials: Credential[]): TokenChoice[] {
  return (['github-user', 'forgejo'] as const).flatMap((kind) =>
    credentials.filter((credential) => credential.kind === kind).map(tokenChoice),
  );
}

/** One of the user's tokens (`github-user` or `forgejo`) as a repository picker offers it. */
export function tokenChoice(credential: Credential): TokenChoice {
  if (credential.kind === 'forgejo') {
    const config = credential.config as unknown as ForgejoConfig;
    return {
      id: credential.id,
      label: `${config.login} @ ${config.host} (${config.account}, ${credential.name})`,
      host: config.host,
      account: config.account,
      repositories: config.repositories,
      writable: config.writable,
      more: config.more_repositories,
    };
  }
  const config = credential.config as unknown as GitHubUserConfig;
  return {
    id: credential.id,
    label: `${config.login} (${credential.name})`,
    repositories: config.repositories,
    writable: config.writable,
    more: config.more_repositories,
  };
}

/** Whose name a token's pushes are in, said where it's chosen. */
export const attribution = (token: TokenChoice): string =>
  `What the session pushes there is attributed to that ${token.account === 'bot' ? 'bot' : 'person'}.`;

/** What a repository's name looks like where a token's is typed. */
export const namePlaceholder = (token: TokenChoice): string => (token.host ? `${token.host}/owner/name` : 'owner/name');

/** Repositories as typed, separated by spaces, commas or lines. */
export const typedNames = (text: string): string[] => text.split(/[\s,]+/).filter(Boolean);

/** `tokens` with `fresh` in place of the one it's a newer read of. */
export function withToken(tokens: TokenChoice[], fresh: TokenChoice | null): TokenChoice[] {
  return fresh ? tokens.map((token) => (token.id === fresh.id ? fresh : token)) : tokens;
}

/** Whether `repo` can be on `token`'s own forge. A name still being typed can, as long as it can become one there. */
function onItsForge(token: TokenChoice, repo: string): boolean {
  if (!token.host) return forgeHost(repo) === null;
  const [own, name] = [`${token.host}/`.toLowerCase(), repo.toLowerCase()];
  return name.startsWith(own) || own.startsWith(name);
}

/**
 * `repo` as `token` lists it (names are case-insensitive), `repo` itself if the token reaches more than it lists and
 * it's on the token's own forge, or null if it can't be picked with the token.
 */
export function reachedAs(token: TokenChoice, repo: string): string | null {
  const listed = token.repositories.find((candidate) => candidate.toLowerCase() === repo.toLowerCase());
  return listed ?? (token.more && onItsForge(token, repo) ? repo : null);
}

/**
 * The first of `wanted` that a session gets without the user choosing who it acts as there: through the GitHub App,
 * which reaches `appRepos`, or as a bot of theirs that can push there (ADR 40), whose token it then names. Never as a
 * person.
 */
export function reachedByDefault(
  wanted: string[],
  appRepos: string[],
  tokens: TokenChoice[],
): { repo: string; credential?: string } | null {
  const bots = tokens.filter((token) => token.account === 'bot');
  for (const name of wanted) {
    const same = (candidate: string) => candidate.toLowerCase() === name.toLowerCase();
    const app = appRepos.find(same);
    if (app) return { repo: app };
    for (const bot of bots) {
      const repo = bot.writable?.find(same);
      if (repo) return { repo, credential: bot.id };
    }
  }
  return null;
}
