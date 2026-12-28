/**
 * Where a repository's pages are, by its name (ADR 40): `owner/name` is on GitHub, `host/owner/name` on the Forgejo at
 * that host. The runtime's half is `forge` in sloppod-contracts.
 */
const encoded = (path: string) => path.split('/').map(encodeURIComponent).join('/');

/** The host of the forge a repository is on; null for GitHub. */
export function forgeHost(repo: string): string | null {
  const parts = repo.split('/');
  return parts.length === 3 ? parts[0] : null;
}

const hosted = (repo: string) => forgeHost(repo) !== null;

/** What the forge a repository is on is called. */
export const forgeName = (repo: string): string => (hosted(repo) ? 'Forgejo' : 'GitHub');

export const repoUrl = (repo: string): string => `https://${hosted(repo) ? '' : 'github.com/'}${encoded(repo)}`;

export const issueUrl = (repo: string, number: number | string): string => `${repoUrl(repo)}/issues/${number}`;

export const pullUrl = (repo: string, number: number | string): string =>
  `${repoUrl(repo)}/${hosted(repo) ? 'pulls' : 'pull'}/${number}`;

/** A branch's files; its name's slashes are path separators there. */
export const branchUrl = (repo: string, branch: string): string =>
  `${repoUrl(repo)}/${hosted(repo) ? 'src/branch' : 'tree'}/${encoded(branch)}`;

/** A directory's files at a commit; `''` is the repository's root. */
export const treeUrl = (repo: string, commit: string, path: string): string =>
  `${repoUrl(repo)}/${hosted(repo) ? 'src/commit' : 'tree'}/${encoded(commit)}${path ? `/${encoded(path)}` : ''}`;

/** Where an account makes its access tokens on the Forgejo at `address`; null until that's an address one can be at. */
export function accessTokensUrl(address: string): string | null {
  try {
    const url = new URL(address.trim());
    return url.protocol === 'https:' && !url.port && url.hostname.includes('.') ? `${url.origin}/user/settings/applications` : null;
  } catch {
    return null;
  }
}

/** Where `repo#number` is, as a work item's link names an issue or pull request; null for anything else. */
export function numberedUrl(target: string, kind: 'issue' | 'pull_request'): string | null {
  const parts = /^((?:[^/#:]+\/)?[^/#:]+\/[^/#:]+)#(\d+)$/.exec(target);
  if (!parts) return null;
  return kind === 'issue' ? issueUrl(parts[1], parts[2]) : pullUrl(parts[1], parts[2]);
}
