/**
 * Where a repository's pages are, by its name (ADR 40): `owner/name` is on GitHub, `host/owner/name` on the Forgejo at
 * that host. The runtime's half is `forge` in sloppod-contracts.
 */
const encoded = (path: string) => path.split('/').map(encodeURIComponent).join('/');

const hosted = (repo: string) => repo.split('/').length === 3;

export const repoUrl = (repo: string): string => `https://${hosted(repo) ? '' : 'github.com/'}${encoded(repo)}`;

export const issueUrl = (repo: string, number: number | string): string => `${repoUrl(repo)}/issues/${number}`;

export const pullUrl = (repo: string, number: number | string): string =>
  `${repoUrl(repo)}/${hosted(repo) ? 'pulls' : 'pull'}/${number}`;

/** A branch's files; its name's slashes are path separators there. */
export const branchUrl = (repo: string, branch: string): string =>
  `${repoUrl(repo)}/${hosted(repo) ? 'src/branch' : 'tree'}/${encoded(branch)}`;

/** Where `repo#number` is, as a work item's link names an issue or pull request; null for anything else. */
export function numberedUrl(target: string, kind: 'issue' | 'pull_request'): string | null {
  const parts = /^((?:[^/#:]+\/)?[^/#:]+\/[^/#:]+)#(\d+)$/.exec(target);
  if (!parts) return null;
  return kind === 'issue' ? issueUrl(parts[1], parts[2]) : pullUrl(parts[1], parts[2]);
}
