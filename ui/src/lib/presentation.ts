import {
  mdiAlertCircleOutline,
  mdiHelpCircleOutline,
  mdiSourcePull,
  mdiSourceRepository,
  mdiCheckCircle,
  mdiCircleOutline,
  mdiClockOutline,
  mdiCloseCircle,
  mdiConsole,
  mdiEarth,
  mdiDeleteOutline,
  mdiFileDocumentOutline,
  mdiFileMoveOutline,
  mdiFileTreeOutline,
  mdiKeyOutline,
  mdiLightbulbOutline,
  mdiMagnify,
  mdiPencilOutline,
  mdiProgressClock,
  mdiSwapHorizontal,
  mdiTagOutline,
  mdiToolboxOutline,
  mdiWeb,
} from '@mdi/js';
import type { Color } from '@immich/ui';
import type { ConfigSelectGroup, ConfigSelectOption, PlanEntry, ToolCallStatus, ToolKind } from './acp/types.ts';
import type { CredentialKind, Grant, IssueUpdate, Phase, Proposal, ProposalStatus, Session, Waiting, WorkPlanChange } from './api.ts';
import { accessTokensUrl, issueUrl, pullUrl } from './forge.ts';
import { timeAgo } from './format.ts';

export const phases: Record<Phase, { label: string; color: Color; description: string }> = {
  starting: { label: 'Starting', color: 'info', description: 'The pod is starting or the agent has not connected yet' },
  idle: { label: 'Idle', color: 'secondary', description: 'Waiting for a prompt' },
  working: { label: 'Working', color: 'primary', description: 'A turn is running' },
  waiting: { label: 'Waiting', color: 'warning', description: 'Blocked on a permission request or a question' },
  disconnected: { label: 'Disconnected', color: 'danger', description: 'The pod went away; the runtime is bringing it back' },
  parked: { label: 'Parked', color: 'secondary', description: 'No pod; sending a message or Wake brings it back' },
  stopped: { label: 'Stopped', color: 'secondary', description: 'The session has stopped' },
};

const plural = (count: number, one: string, many: string) => `${count} ${count === 1 ? one : many}`;

/** What waits on the user in a session, each kind counted in words, e.g. `["1 question", "2 proposals"]`. */
export function waitingParts(waiting?: Waiting): string[] {
  return [
    waiting?.proposals ? plural(waiting.proposals, 'proposal', 'proposals') : '',
    waiting?.questions ? plural(waiting.questions, 'question', 'questions') : '',
    waiting?.permissions ? plural(waiting.permissions, 'permission request', 'permission requests') : '',
    waiting?.highlights ? plural(waiting.highlights, 'highlight', 'highlights') : '',
    waiting?.secrets ? plural(waiting.secrets, 'secret request', 'secret requests') : '',
  ].filter(Boolean);
}

/**
 * How a session's phase shows. A session that's idle but has a proposal or a question open for the user is waiting on
 * them, not doing nothing (#368). An idle session whose agent still has commands running (a test run, a build) is
 * waiting on them, not doing nothing (#413); hovering lists their command lines when the runtime has them. One whose
 * agent declared it done (`finish_session`; `finished` is its summary) but that hasn't settled yet is finished, not
 * idle or parked like any other, and hovering says what it still waits for.
 */
export function phaseShown(
  phase: Phase,
  commands: number | null | undefined,
  commandLines: string[] | undefined,
  waiting?: Waiting,
  finished?: string,
): { label: string; color: Color; description: string } {
  const info = phases[phase] ?? { label: phase, color: 'secondary' as Color, description: '' };
  const done = (then: string) => ({ label: 'Finished', color: 'success' as Color, description: `Finished: ${finished}\n${then}` });
  // Parked before it settled, it isn't always settled later (only under autopilot), so this promises nothing.
  if (phase === 'parked' && finished !== undefined) return done('Parked before it settled into Done');
  if (phase !== 'idle') return info;
  const open = waitingParts(waiting);
  if (open.length > 0) {
    return { label: 'Waiting on you', color: 'warning', description: `Waiting for you: ${open.join(', ')}` };
  }
  if (finished !== undefined) {
    const running = commands ? `, and its commands have ended (${plural(commands, 'is', 'are')} still running)` : '';
    return done(`It moves to Done once every pull request it opened has merged or closed and it has been quiet for 5 minutes${running}`);
  }
  if (!commands) return info;
  const lines = commandLines?.length ? `:\n${commandLines.join('\n')}` : '';
  return {
    label: `Waiting on ${commands} ${commands === 1 ? 'command' : 'commands'}`,
    color: 'info',
    description: `No turn is running, but commands the agent started are${lines}`,
  };
}

export const toolKindIcons: Record<ToolKind, string> = {
  read: mdiFileDocumentOutline,
  edit: mdiPencilOutline,
  delete: mdiDeleteOutline,
  move: mdiFileMoveOutline,
  search: mdiMagnify,
  execute: mdiConsole,
  think: mdiLightbulbOutline,
  fetch: mdiWeb,
  switch_mode: mdiSwapHorizontal,
  other: mdiToolboxOutline,
};

export const toolStatuses: Record<ToolCallStatus, { icon: string; label: string; class: string }> = {
  pending: { icon: mdiClockOutline, label: 'Pending', class: 'text-muted' },
  in_progress: { icon: mdiProgressClock, label: 'Running', class: 'text-primary animate-pulse' },
  completed: { icon: mdiCheckCircle, label: 'Completed', class: 'text-success' },
  failed: { icon: mdiCloseCircle, label: 'Failed', class: 'text-danger' },
};

export const planStatuses: Record<PlanEntry['status'], { icon: string; class: string }> = {
  pending: { icon: mdiCircleOutline, class: 'text-muted' },
  in_progress: { icon: mdiProgressClock, class: 'text-primary' },
  completed: { icon: mdiCheckCircle, class: 'text-success' },
};

export const proposalStatuses: Record<ProposalStatus, { label: string; color: Color }> = {
  in_review: { label: 'In review', color: 'info' },
  changes_requested: { label: 'Changes requested', color: 'secondary' },
  pending: { label: 'Pending review', color: 'warning' },
  approved: { label: 'Approved', color: 'info' },
  rejected: { label: 'Rejected', color: 'secondary' },
  executed: { label: 'Done', color: 'success' },
  failed: { label: 'Failed', color: 'danger' },
  withdrawn: { label: 'Withdrawn', color: 'secondary' },
};

/**
 * What each proposal kind is called: `title` heads its modal, `plural` names its standing approvals, and `executed`
 * is its status once carried out. Kinds missing here show their kind name.
 */
export const proposalKinds: Record<string, { title: string; plural: string; executed: string }> = {
  'github.pr.create': { title: 'Pull request proposal', plural: 'Pull requests', executed: 'Opened' },
  'github.stack.create': { title: 'Stacked pull requests', plural: 'Stacked pull requests', executed: 'Opened' },
  'github.issue.create': { title: 'Issues proposal', plural: 'Issues', executed: 'Filed' },
  'github.issue.update': { title: 'Issue updates', plural: 'Issue updates', executed: 'Updated' },
  'github.pr.update': { title: 'Pull request updates', plural: 'Pull request updates', executed: 'Updated' },
  'github.pr.merge': { title: 'Set to merge', plural: 'Merges', executed: 'Set to merge' },
  'sloppod.repo.grant': { title: 'Repository access', plural: 'Repository access', executed: 'Granted' },
  'sloppod.repo.act_as_owner': { title: 'Acting as you', plural: 'Acting as you', executed: 'Granted' },
  'sloppod.grant.request': { title: 'Grant request', plural: 'Grant requests', executed: 'Granted' },
  'sloppod.session.report': { title: 'Report to the parent session', plural: 'Reports', executed: 'Delivered' },
  'sloppod.code_review': { title: 'Code review', plural: 'Code reviews', executed: 'Reviewed' },
  'sloppod.work.plan': { title: 'Work plan', plural: 'Work plans', executed: 'Changed' },
  'sloppod.skill.save': { title: 'Skill proposal', plural: 'Skills', executed: 'Added' },
  'sloppod.session.tag': { title: 'Tag', plural: 'Tags', executed: 'Tagged' },
  'sloppod.session.untag': { title: 'Untag', plural: 'Untags', executed: 'Untagged' },
  'sloppod.tag.create': { title: 'New tag', plural: 'New tags', executed: 'Created' },
  'sloppod.shown.publish': { title: 'Publish a file', plural: 'Publications', executed: 'Published' },
};

export function proposalStatus(proposal: Proposal): { label: string; color: Color } {
  const status = proposalStatuses[proposal.status] ?? { label: proposal.status, color: 'secondary' };
  const executed = proposalKinds[proposal.kind]?.executed;
  return proposal.status === 'executed' && executed ? { ...status, label: executed } : status;
}

const payloadText = (value: unknown) => (typeof value === 'string' ? value : '');

/** Whose token a proposal acts with (ADR 29), by login; none when it acts as the GitHub App, or as a bot of the user's,
 * which is used as the App is (ADR 40). */
export function actingAs(proposal: Proposal): string | undefined {
  const { as, account } = proposal.payload;
  return typeof as === 'string' && account !== 'bot' ? as : undefined;
}

/** The updates an issue- or pull request-update proposal carries. */
export const updateList = (payload: Record<string, unknown>): IssueUpdate[] =>
  Array.isArray(payload.updates) ? (payload.updates as IssueUpdate[]) : [];

/** How an update closes what it touches, as its `close` says. */
const closeReasons: Record<'completed' | 'not_planned' | 'duplicate', string> = {
  completed: 'completed',
  not_planned: 'not planned',
  duplicate: 'a duplicate',
};

/**
 * What an update changes, each named, in the order it's carried out (#289): the comment, then the labels, then, for a
 * pull request, reopening and marking it ready — both before its text is patched (see `pull_request_updates::apply`) —
 * then the title and body, then closing; for an issue, closing and reopening go in one patch, so they come last.
 */
export function updateChanges(update: IssueUpdate, kind: 'issue' | 'pull_request' = 'issue'): string[] {
  const changes: string[] = [];
  if (update.comment !== undefined) changes.push('Adds a comment');
  if (update.add_labels?.length) changes.push(`Adds labels: ${update.add_labels.join(', ')}`);
  if (update.remove_labels?.length) changes.push(`Removes labels: ${update.remove_labels.join(', ')}`);
  if (kind === 'pull_request') {
    if (update.reopen) changes.push('Reopens it');
    if (update.ready) changes.push('Marks it ready for review');
  }
  if (update.title !== undefined) changes.push('Changes the title');
  if (update.body !== undefined) changes.push(update.body === '' ? 'Clears the body' : 'Rewrites the body');
  if (update.close) changes.push(update.close === true ? 'Closes it' : `Closes as ${closeReasons[update.close]}`);
  if (kind === 'issue' && update.reopen) changes.push('Reopens it');
  return changes;
}

/** What one update does, and to what: `#35 · Adds a comment, Closes as completed`. */
export function updateSummary(update: IssueUpdate, kind: 'issue' | 'pull_request' = 'issue'): string {
  const changes = updateChanges(update, kind);
  return `#${update.number}${changes.length ? ` · ${changes.join(', ')}` : ''}`;
}

/** Where an issue or pull request an update touches lives. */
export const updateHref = (repo: string, number: number, kind: 'issue' | 'pull_request'): string =>
  kind === 'issue' ? issueUrl(repo, number) : pullUrl(repo, number);

const counted = (count: number, one: string, many: string): string => `${count} ${count === 1 ? one : many}`;

/**
 * How a proposal reads in cards and the modal, by kind. Unknown kinds fall back to their kind name.
 * `approve` is its approve button's label, saying what approving does; `selected` is how many of its issues or updates
 * the modal has left ticked, when that differs from the proposal's own count.
 */
export function proposalSummary(
  proposal: Proposal,
  selected?: number,
): { label: string; title: string; detail?: string; icon: string; approve: string } {
  const payload = proposal.payload;
  switch (proposal.kind) {
    case 'github.pr.create':
      return {
        label: 'Pull request',
        title: payloadText(payload.title),
        detail: `${payloadText(payload.repo)}: ${payloadText(payload.head)} → ${payloadText(payload.base)}`,
        icon: mdiSourcePull,
        approve: 'Open PR',
      };
    case 'github.pr.merge':
      return {
        label: payload.reviewed_sha ? 'Merge again' : 'Merge',
        title: `#${String(payload.number)} ${payloadText(payload.title)}`,
        detail: `${payloadText(payload.repo)}: ${payloadText(payload.head)} at ${payloadText(payload.head_sha).slice(0, 7)} → ${payloadText(payload.base)}`,
        icon: mdiSourcePull,
        approve: 'Merge',
      };
    case 'github.stack.create': {
      const layers = Array.isArray(payload.pull_requests) ? (payload.pull_requests as { title?: unknown }[]) : [];
      return {
        label: 'Stacked pull requests',
        title: `${layers.length} pull requests, from “${payloadText(layers[0]?.title)}”`,
        detail: `${payloadText(payload.repo)} → ${payloadText(payload.base)}`,
        icon: mdiSourcePull,
        approve: `Open ${layers.length} PRs`,
      };
    }
    case 'github.issue.create': {
      const issues = Array.isArray(payload.issues) ? (payload.issues as { title?: unknown }[]) : [];
      return {
        label: 'Issues',
        title: issues.length === 1 ? payloadText(issues[0].title) : `${issues.length} issues`,
        detail: payloadText(payload.repo),
        icon: mdiAlertCircleOutline,
        approve: `File ${counted(selected ?? issues.length, 'issue', 'issues')}`,
      };
    }
    case 'github.issue.update': {
      const updates = updateList(payload);
      return {
        label: 'Issue updates',
        title: updates.length === 1 ? updateSummary(updates[0]) : `${updates.length} issues`,
        detail: payloadText(payload.repo),
        icon: mdiAlertCircleOutline,
        approve: `Update ${counted(selected ?? updates.length, 'issue', 'issues')}`,
      };
    }
    case 'github.pr.update': {
      const updates = updateList(payload);
      return {
        label: 'Pull request updates',
        title: updates.length === 1 ? updateSummary(updates[0], 'pull_request') : `${updates.length} pull requests`,
        detail: payloadText(payload.repo),
        icon: mdiSourcePull,
        approve: `Update ${counted(selected ?? updates.length, 'PR', 'PRs')}`,
      };
    }
    case 'sloppod.repo.act_as_owner':
      return {
        label: 'Acting as you',
        // The token picked when approving, once it's carried out.
        title: `Act as ${payloadText(proposal.result?.login ?? payload.login) || 'you'} on ${payloadText(payload.repo)}`,
        detail: payloadText(payload.reason) || undefined,
        icon: mdiSourceRepository,
        approve: 'Act as you',
      };
    case 'sloppod.repo.grant':
      return {
        label: 'Repository access',
        title: `Write access to ${payloadText(payload.repo)}`,
        detail: payloadText(payload.reason) || undefined,
        icon: mdiSourceRepository,
        approve: 'Grant write',
      };
    case 'sloppod.grant.request': {
      const params = (payload.params ?? {}) as Record<string, unknown>;
      const graph = payloadText(params.name);
      const branch = payloadText(params.branch);
      const host = payloadText(params.host);
      const on = graph
        ? ` on ${graph} at ${payloadText(params.level)}`
        : host
          ? ` to reach ${host}${payload.scope === 'owner' ? ' from all your sessions' : ''}`
          : branch
            ? ` to push ${branch} on ${payloadText(params.repo)}${typeof params.pull === 'number' ? ` (#${params.pull})` : ''}${params.exists === false ? ', a new branch' : params.exists === true && typeof params.pull !== 'number' ? ', a branch that exists already' : ''}${params.force === true ? ', with force-push' : ''}`
            : '';
      return {
        label: 'Grant request',
        title: `Grant ${payloadText(payload.capability)}${on}`,
        detail: payloadText(payload.reason) || undefined,
        icon: mdiKeyOutline,
        approve: host ? 'Allow host' : branch ? 'Allow push' : 'Grant',
      };
    }
    case 'sloppod.work.plan':
      return {
        label: 'Work plan',
        title: `Plan for ${payloadText(payload.graph_name)}: ${planCounts(planChanges(proposal))}`,
        detail: payloadText(payload.reason) || undefined,
        icon: mdiFileTreeOutline,
        approve: 'Apply plan',
      };
    case 'sloppod.skill.save':
      return {
        label: payload.replaces ? 'Skill update' : 'Skill',
        title: `${payload.replaces ? 'Update the skill' : 'Add the skill'} ${payloadText(payload.name)}`,
        detail: payloadText(payload.description) || undefined,
        icon: mdiToolboxOutline,
        approve: payload.replaces ? 'Update skill' : 'Add skill',
      };
    case 'sloppod.session.tag':
      return {
        label: 'Tag',
        title: `Tag the session ${payloadText(payload.name)}`,
        // What the agent is told from then on.
        detail: payloadText(payload.instructions) || undefined,
        icon: mdiTagOutline,
        approve: 'Add tag',
      };
    case 'sloppod.tag.create':
      return {
        label: 'New tag',
        title: `Create the tag ${payloadText(payload.name)} and tag the session with it`,
        detail: payloadText(payload.reason) || undefined,
        icon: mdiTagOutline,
        approve: 'Create tag',
      };
    case 'sloppod.session.untag':
      return {
        label: 'Tag',
        title: `Take the tag ${payloadText(payload.name)} off the session`,
        detail: payloadText(payload.instructions) || undefined,
        icon: mdiTagOutline,
        approve: 'Remove tag',
      };
    case 'sloppod.shown.publish':
      return {
        label: payload.update ? 'Publish again' : 'Publish',
        title: `Publish ${payload.site ? `the site at ${payloadText(payload.name)}` : payloadText(payload.name)}${payload.update ? ' again at its public link' : ' at a public link'}`,
        icon: mdiEarth,
        approve: payload.update ? 'Publish again' : 'Publish',
      };
    default:
      // A kind this UI doesn't know yet reads by the runtime's own summary of it.
      return { label: 'Proposal', title: proposal.summary || proposal.kind, icon: mdiHelpCircleOutline, approve: 'Approve' };
  }
}

/** MCP tools arrive titled `mcp__<server>__<tool>`; show the tool name and say which server it's from. */
export function toolTitle(title: string): { title: string; server?: string } {
  const match = /^mcp__(.+?)__(.+)$/.exec(title);
  return match ? { title: match[2].replaceAll('_', ' '), server: match[1] } : { title };
}

/** Tool calls often start with `rawInput: {}` before the input streams in; that isn't worth showing. */
export function hasInput(rawInput: unknown): boolean {
  if (rawInput === undefined || rawInput === null) return false;
  return typeof rawInput !== 'object' || Object.keys(rawInput).length > 0;
}

/** What each built-in capability lets a session do, in the words the session's own grants list uses. */
export const capabilityDescriptions: Record<string, string> = {
  github:
    "GitHub's API and git: reads of public repositories and the ones granted, pushes to the session's own branches and the ones granted it. Other writes go through proposals.",
  packages: 'Package registries and tool downloads (crates.io, npm, PyPI, Go, GitHub releases, mise, public container and chart registries and others).',
  'web:read':
    'Any public website or API, read only: GET and HEAD without a body, with no credential of sloppod\'s. Runs out a day after it was last used.',
  codex: "Codex's API on chatgpt.com, with your ChatGPT login.",
  subsessions: 'Start sub-sessions of its own, each with its own pod and at most this session\'s grants.',
  history: 'Search and read your other sessions\' histories, on the repositories this session holds. It can always read its own.',
};

export type CredentialField = {
  key: string;
  label: string;
  type?: string;
  placeholder?: string;
  description?: string;
  optional?: boolean;
  /** One of these, with what each means. */
  choices?: { value: string; label: string; description: string }[];
  /** Several names, one a line, sent as a list. */
  list?: boolean;
};

export type CredentialKindSpec = {
  kind: CredentialKind;
  title: string;
  noun: string;
  description: string;
  empty: string;
  fields: CredentialField[];
  secret: {
    label: string;
    description?: string;
    multiline?: boolean;
    placeholder?: string;
    /** Where to make one, once the fields say where that is. */
    link?: (config: Record<string, string>) => string | null;
  };
  /** What only some secrets need said of them, asked for under the secret. */
  details?: { title: string; description: string; fields: CredentialField[] };
  /** What deleting one does, when it isn't only that new sessions can't use it. */
  deletion?: string;
};

export const credentialKinds: CredentialKindSpec[] = [
  {
    kind: 'claude',
    title: 'Claude accounts',
    noun: 'Claude account',
    description:
      "Model access for your sessions. A new session's model grant lists them all, the default first, and uses the first; change a session's in its grants list. The runtime's own judgements use the default.",
    empty: "No Claude account yet. Sessions can't start without one.",
    fields: [],
    secret: { label: 'Token', description: 'Run `claude setup-token` and paste the token it prints.' },
  },
  {
    kind: 'github-app',
    title: 'GitHub Apps',
    noun: 'GitHub App',
    description: 'Repository access: sessions can work on the repositories the app is installed on.',
    empty: "No GitHub App yet. Sessions can't work on repositories on GitHub without one.",
    fields: [{ key: 'app_id', label: 'App ID', placeholder: '123456' }],
    secret: {
      label: 'Private key',
      description: 'The PEM file GitHub generated for the app.',
      multiline: true,
      placeholder: 'Paste the .pem file here',
    },
  },
  {
    kind: 'memini',
    title: 'memini',
    noun: 'memini server',
    description: 'Shared memory across sessions.',
    empty: 'No memini server yet.',
    fields: [
      { key: 'url', label: 'URL', type: 'url', placeholder: 'https://memini.example.com' },
      {
        key: 'home',
        label: 'Your namespace',
        placeholder: 'personal/you',
        description: 'Your personal memini namespace; sessions read it alongside their project.',
        optional: true,
      },
    ],
    secret: { label: 'Admin key' },
  },
  {
    kind: 'github-user',
    title: 'GitHub accounts',
    noun: 'GitHub account',
    description:
      "Your own GitHub identity, for sessions you let act as you where the GitHub App can't. Nothing uses it yet.",
    empty: 'No GitHub account yet.',
    fields: [],
    secret: {
      label: 'Fine-grained personal access token',
      description:
        'Make one under GitHub → Settings → Developer settings → Fine-grained tokens, limited to the repositories sessions may work on as you. Classic tokens are refused: they reach everything you can.',
    },
  },
  {
    kind: 'forgejo',
    title: 'Forgejo accounts',
    noun: 'Forgejo account',
    description:
      'Repositories on a Forgejo, such as your own server or codeberg.org. A bot account made for sessions is best: what they do there is then under its name, not yours.',
    empty: 'No Forgejo account yet.',
    fields: [
      { key: 'url', label: 'Address', type: 'url', placeholder: 'https://git.example.com' },
      {
        key: 'account',
        label: 'Whose account is it?',
        choices: [
          {
            value: 'bot',
            label: "A bot's",
            description:
              'Used like the GitHub App: sessions can get its repositories without asking who to act as, and their sub-sessions get them too.',
          },
          {
            value: 'personal',
            label: 'My own',
            description: 'Sessions act as you there, in your name. That is always asked for, never a default.',
          },
        ],
      },
    ],
    secret: {
      label: 'Access token',
      description:
        'Best limited to the repositories sessions may work on, with the permissions repository and issue, both read and write.',
      link: (config) => accessTokensUrl(config.url ?? ''),
    },
    details: {
      title: 'For a token limited to chosen repositories',
      description: "Forgejo doesn't let such a token say whose it is or what it reaches, so fill in both. Leave them empty for any other token.",
      fields: [
        { key: 'login', label: 'Username', optional: true },
        {
          key: 'repositories',
          label: 'Repositories',
          placeholder: 'owner/name',
          description: 'One a line: the ones the token was made for.',
          optional: true,
          list: true,
        },
      ],
    },
  },
  {
    kind: 'token',
    title: 'Capability tokens',
    noun: 'token',
    description: "Secrets your own capabilities' servers take. A capability below can send one with every request.",
    empty: 'No token yet.',
    fields: [
      {
        key: 'header',
        label: 'Header',
        placeholder: 'X-API-Key',
        description: 'Sent as this header. Left out, the token is sent as Authorization: Bearer.',
        optional: true,
      },
    ],
    secret: { label: 'Token' },
    deletion:
      'Capabilities that use it stop sending it at once, also to sessions that already have them, and their servers may refuse those requests. Its secret is deleted with it.',
  },
  {
    kind: 'chatgpt',
    title: 'ChatGPT logins',
    noun: 'ChatGPT login',
    description:
      "Codex, for reviewing proposals before they reach you. A new codex grant lists them all, the default first, and uses the first.",
    empty: 'No ChatGPT login yet.',
    fields: [],
    secret: {
      label: 'auth.json',
      description:
        "Run `codex login` with a fresh `CODEX_HOME` (e.g. `CODEX_HOME=$(mktemp -d) codex login`) and paste that directory's auth.json. Use a login only sloppod has: it refreshes the tokens, and another copy would invalidate them.",
      multiline: true,
      placeholder: 'Paste auth.json here',
    },
  },
  {
    kind: 'endpoint',
    title: 'Model endpoints',
    noun: 'endpoint',
    description:
      "Anthropic-compatible endpoints, such as a LiteLLM proxy: their models are offered wherever you choose a model, for Claude Code sessions. Sessions reach them through sloppod, which adds the key, so an address inside the cluster works.",
    empty: 'No endpoint yet.',
    fields: [
      { key: 'url', label: 'Base URL', type: 'url', placeholder: 'http://litellm.ai.svc.cluster.local:4000' },
      {
        key: 'models',
        label: 'Models',
        placeholder: 'qwen3-coder, glm-5',
        description: 'The model names it serves, separated by commas.',
      },
      {
        key: 'context_windows',
        label: 'Context windows',
        placeholder: 'qwen3-coder=262144, glm-5=200000',
        description:
          "Each model's context window in tokens, for those Claude Code doesn't know, so it compacts near the real limit. Without one it assumes its default.",
        optional: true,
      },
    ],
    secret: { label: 'Key', description: 'Sent as x-api-key and as Authorization: Bearer.' },
    deletion: 'Sessions on its models are refused until you move them onto another model.',
  },
];

/** What a grant lets a session do, in plain words. */
export function grantLabel(grant: Grant): string {
  const param = (name: string) => (typeof grant.params[name] === 'string' ? (grant.params[name] as string) : '');
  switch (grant.capability) {
    case 'model':
      return 'the model API';
    case 'codex':
      return 'Codex';
    case 'endpoint':
      return 'a model endpoint';
    case 'github':
      return 'read GitHub';
    case 'packages':
      return 'package registries';
    case 'web:read':
      return 'read the web';
    case 'subsessions':
      return 'start sub-sessions';
    case 'history':
      return 'read other sessions\' histories';
    case 'branch':
      return `push to ${param('branch')} on ${param('repo')}${grant.params.force === true ? ', with force-push' : ''}`;
    case 'repo':
      return param('access') === 'rw'
        ? `push to ${param('branch')} on ${param('repo')}`
        : `read ${param('repo')}`;
    case 'memory':
      return `memory (${param('namespace')})`;
    default:
      return grant.capability;
  }
}

/** An option's name. The agent describes its `default` model with the model that currently is, so say which. */
function configOptionName(option: ConfigSelectOption): string {
  if (option.value !== 'default' || !option.description) return option.name;
  return `${option.name.replace(/\s*\(.*\)$/, '')} · ${option.description}`;
}

/** Flattens a config select's options for a plain select; grouped options get their group's name. */
export function configSelectOptions(options: ConfigSelectOption[] | ConfigSelectGroup[]): { value: string; label: string }[] {
  return options.flatMap((entry) =>
    'group' in entry
      ? entry.options.map((option) => ({ value: option.value, label: `${entry.name}: ${configOptionName(option)}` }))
      : [{ value: entry.value, label: configOptionName(entry) }],
  );
}

/** How a token's expiry reads, and whether it needs attention: within a week, or past. */
export function tokenExpiry(expiresAt: string | null, now = Date.now()): { text: string; level: 'ok' | 'soon' | 'expired' } {
  if (!expiresAt) return { text: "Doesn't expire", level: 'ok' };
  const left = Date.parse(expiresAt) - now;
  if (left <= 0) return { text: `Expired ${timeAgo(expiresAt, now)}`, level: 'expired' };
  return { text: `Expires ${timeAgo(expiresAt, now)}`, level: left < 7 * 24 * 3600_000 ? 'soon' : 'ok' };
}

/** The changes a `sloppod.work.plan` proposal makes. */
export function planChanges(proposal: Proposal): WorkPlanChange[] {
  return Array.isArray(proposal.payload.changes) ? (proposal.payload.changes as WorkPlanChange[]) : [];
}

/** What a plan does, counted: "move 1 item, drop 2". */
export function planCounts(changes: WorkPlanChange[]): string {
  const counted = (['move', 'drop', 'reopen', 'mark_unattended'] as const)
    .map((action) => [action, changes.filter((c) => c.action === action).length] as const)
    .filter(([, count]) => count > 0);
  return counted.map(([action, count], i) => `${action === 'mark_unattended' ? 'mark unattended' : action} ${count}${i === 0 ? ` item${count === 1 ? '' : 's'}` : ''}`).join(', ');
}

/** One change of a plan in words. `titles` names the items a move points at, by id. */
export function planChangeText(change: WorkPlanChange, titles: Map<string, string>): string {
  const quoted = `“${change.title}”`;
  if (change.action === 'drop') return `Drop ${quoted}`;
  if (change.action === 'reopen') return `Reopen ${quoted}`;
  if (change.action === 'mark_unattended') return `Mark ${quoted} ready to run unattended`;
  const named = (id: string) => `“${titles.get(id) ?? 'an item'}”`;
  const parent = change.parent_id === undefined ? undefined : change.parent_id === null ? 'the top level' : named(change.parent_id);
  let where: string;
  if (change.after === null) where = parent ? `to the top of ${parent}` : 'to the top';
  else if (change.after !== undefined) where = `after ${named(change.after)}${parent ? ` in ${parent}` : ''}`;
  else where = parent ? `to the end of ${parent}` : 'to the end';
  return `Move ${quoted} ${where}`;
}

/** What a session's agent said it did when it declared itself done (`finish_session`), while it hasn't settled yet. */
export const finishing = (session: Pick<Session, 'finished' | 'settled_at'>): string | undefined =>
  session.settled_at ? undefined : session.finished?.summary;

/** Whether the session has a reply from its agent the user hasn't scrolled past yet, in any of their UIs. */
export const unread = (session: Pick<Session, 'reply_seq' | 'read_seq'>): boolean =>
  session.reply_seq !== undefined && session.reply_seq > (session.read_seq ?? 0);

/** How much of a tool call's input has arrived, in characters of its JSON: what a call still being written shows. */
export function inputLength(rawInput: unknown): number {
  if (!hasInput(rawInput)) return 0;
  return typeof rawInput === 'string' ? rawInput.length : (JSON.stringify(rawInput)?.length ?? 0);
}

/**
 * A line of a tool call's input so far, for a call still being written: its text fields in the order they came, each
 * cut short, e.g. "edit_item · 01a24a92… · Show calls being written". Empty before any field is complete.
 */
export function inputPreview(rawInput: unknown, max = 120): string {
  if (typeof rawInput === 'string') return rawInput.length > max ? `${rawInput.slice(0, max - 1)}…` : rawInput;
  if (!rawInput || typeof rawInput !== 'object' || Array.isArray(rawInput)) return '';
  const fields = Object.values(rawInput)
    .filter((value): value is string => typeof value === 'string' && value.trim() !== '')
    .map((value) => {
      const line = value.trim().split('\n')[0];
      return line.length > 40 ? `${line.slice(0, 39)}…` : line;
    });
  const line = fields.join(' · ');
  return line.length > max ? `${line.slice(0, max - 1)}…` : line;
}
