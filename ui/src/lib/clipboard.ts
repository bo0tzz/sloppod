import type { ToolItem, TranscriptItem } from './acp/transcript.svelte.ts';
import { resultId } from './highlights.ts';

/** What the agent gave the user to copy with `copy_to_clipboard` (#53), what it called it, and why it took it back, if it did. */
export type ClipboardText = { text: string; label?: string; retraction?: string };

/** A completed call to one of sloppod's tools: `mcp__sloppod__<name>` (Claude Code), `mcp.sloppod.<name>` (Codex), or bare. */
const isCompletedCall = (item: TranscriptItem, name: string): item is ToolItem =>
  item.type === 'tool' && item.status === 'completed' && new RegExp(`^(mcp__sloppod__|mcp\\.sloppod\\.)?${name}$`).test(item.title);

/** A call's input: `rawInput`, or `rawInput.arguments` where Codex wraps it with the server and tool. */
function input(item: ToolItem): Record<string, unknown> | undefined {
  const raw = item.rawInput as (Record<string, unknown> & { arguments?: Record<string, unknown> }) | undefined;
  return raw?.arguments ?? raw;
}

const words = (value: unknown) => (typeof value === 'string' && value.trim() ? value : undefined);

const CLIP_ID = /\(clip ([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})\)/;

/**
 * The card each completed `copy_to_clipboard` call in the transcript makes, by the call's id. The runtime keeps nothing
 * of it, so the call is the card: its input is the text, and the id its result names (`… (clip <id>) …`) is what a
 * later `retract_clipboard {id, reason}` call takes back. A call that failed or is still running makes none, and shows
 * as a tool call.
 */
export function clipboardCards(items: TranscriptItem[]): Map<string, ClipboardText> {
  const retractions = new Map<string, string>();
  for (const item of items) {
    if (!isCompletedCall(item, 'retract_clipboard')) continue;
    const { id, reason } = input(item) ?? {};
    if (typeof id === 'string' && !retractions.has(id)) retractions.set(id, words(reason) ?? '');
  }
  const cards = new Map<string, ClipboardText>();
  for (const item of items) {
    if (!isCompletedCall(item, 'copy_to_clipboard')) continue;
    const { text, label } = input(item) ?? {};
    if (typeof text !== 'string') continue;
    const id = resultId(item, CLIP_ID);
    cards.set(item.toolCallId, { text, label: words(label), retraction: id === undefined ? undefined : retractions.get(id) });
  }
  return cards;
}
