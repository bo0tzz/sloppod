import type { ToolItem, TranscriptItem } from './acp/transcript.svelte.ts';

/** What the agent gave the user to copy with `copy_to_clipboard` (#53), and what it called it. */
export type ClipboardText = { text: string; label?: string };

/** What agents call the tool: `mcp__sloppod__copy_to_clipboard` (Claude Code), `mcp.sloppod.copy_to_clipboard` (Codex), or bare. */
const isClipboardCall = (item: TranscriptItem): item is ToolItem =>
  item.type === 'tool' && /^(mcp__sloppod__|mcp\.sloppod\.)?copy_to_clipboard$/.test(item.title);

/**
 * The text a completed `copy_to_clipboard` call gave, from its input: `rawInput`, or `rawInput.arguments` where Codex
 * wraps it with the server and tool. The runtime keeps nothing of it, so the call is the card. A call that failed or is
 * still running gives none, and shows as a tool call.
 */
export function clipboardText(item: TranscriptItem): ClipboardText | undefined {
  if (!isClipboardCall(item) || item.status !== 'completed') return undefined;
  type Input = { text?: unknown; label?: unknown };
  const raw = item.rawInput as (Input & { arguments?: Input }) | undefined;
  const input = raw?.arguments ?? raw;
  if (typeof input?.text !== 'string') return undefined;
  return { text: input.text, label: typeof input.label === 'string' && input.label.trim() ? input.label : undefined };
}
