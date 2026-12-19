import { SvelteMap } from "svelte/reactivity";
import { imageBlockSrc } from "../images.ts";
import { linkedFile, type LinkedFile } from "../files.ts";
import type {
  ContentBlock,
  ContentChunk,
  PlanEntry,
  SessionUpdate,
  ToolCall,
  ToolCallContent,
  ToolCallLocation,
  ToolCallStatus,
  ToolCallUpdate,
  ToolKind,
} from "./types.ts";

export type MessagePart =
  | { type: "text"; text: string }
  | { type: "image"; src: string }
  | { type: "link"; uri: string; name: string }
  /** A file the user uploaded for the message to link to: shown as a chip, not a link, since it's in the pod. */
  | ({ type: "file" } & LinkedFile);

export type MessageItem = {
  type: "user" | "agent" | "thought";
  key: string;
  /** The place in the session's log of the last event that touched this item, 0 where the runtime didn't say. */
  seq: number;
  /** The place of the event that made it. */
  firstSeq: number;
  /** The place of the last event that added to it: made it, or appended to a message. Changing it in place (a tool call's status, a plan's entries) isn't news, so an unread marker goes by this. */
  addedSeq: number;
  messageId: string | null;
  /** A user message delivered into a running turn (the runtime marks the echo with `_meta.sloppod.steering`). */
  steering: boolean;
  /** A message from sloppod itself (`_meta.sloppod.notice`), e.g. that a proposal was decided. */
  notice: boolean;
  /** The message this one replaces, when the user edited it (`_meta.sloppod.edits`, #47). */
  edits: string | null;
  /** A notice's one-line summary (`_meta.sloppod.summary`), e.g. for a message from another session: shown folded. */
  summary: string | null;
  /** When the message began (the time of its first chunk), as the runtime recorded it; `null` where it didn't say. */
  at: string | null;
  parts: MessagePart[];
};

export type ToolItem = {
  type: "tool";
  key: string;
  /** The place in the session's log of the last event that touched this item, 0 where the runtime didn't say. */
  seq: number;
  /** The place of the event that made it. */
  firstSeq: number;
  /** The place of the last event that added to it: made it, or appended to a message. Changing it in place (a tool call's status, a plan's entries) isn't news, so an unread marker goes by this. */
  addedSeq: number;
  toolCallId: string;
  /** When the call first showed (the time of the event that made it), as the runtime recorded it; `null` where it didn't say. */
  at: string | null;
  title: string;
  /** The tool's own name, where the agent gives it apart from the title (claude-agent-acp: `_meta.claudeCode.toolName`). */
  toolName: string | null;
  kind: ToolKind;
  status: ToolCallStatus;
  /**
   * The model is still writing the response the call is in: it came pending and no `usage_update` with a new count has
   * come since. claude-agent-acp sends one as each of the session's own responses starts and ends, when the count of
   * tokens changes, and none for a subagent's, so a subagent's call (`_meta.claudeCode.parentToolUseId`) never is.
   * A rate limit it hears of mid-response comes in one too, with the count unchanged.
   */
  writing: boolean;
  content: ToolCallContent[];
  locations: ToolCallLocation[];
  rawInput?: unknown;
  /** What the agent reported as the call's result, when it doesn't give it as `content` (Codex's MCP calls). */
  rawOutput?: unknown;
  /** Output the runtime delivered through the `_meta.terminal_output` extension, by terminal ID. */
  terminals: Record<string, string>;
};

export type PlanItem = {
  type: "plan";
  key: string;
  seq: number;
  firstSeq: number;
  addedSeq: number;
  entries: PlanEntry[];
};

export type CompactionItem = {
  type: "compaction";
  key: string;
  /** The place in the session's log of the last event that touched this item, 0 where the runtime didn't say. */
  seq: number;
  /** The place of the event that made it. */
  firstSeq: number;
  /** The place of the last event that added to it: made it, or appended to a message. Changing it in place (a tool call's status, a plan's entries) isn't news, so an unread marker goes by this. */
  addedSeq: number;
  compactionId: string;
  status: string;
  summary: string;
  error?: string | null;
};

export type NoticeItem = {
  type: "notice";
  key: string;
  /** The place in the session's log of the last event that touched this item, 0 where the runtime didn't say. */
  seq: number;
  /** The place of the event that made it. */
  firstSeq: number;
  /** The place of the last event that added to it: made it, or appended to a message. Changing it in place (a tool call's status, a plan's entries) isn't news, so an unread marker goes by this. */
  addedSeq: number;
  severity: string;
  title: string;
  description?: string | null;
  /** A turn that was stopped or failed: the user can resume it (#406). */
  resume?: boolean;
};

export type TranscriptItem =
  MessageItem | ToolItem | PlanItem | CompactionItem | NoticeItem;

const chunkTypes = {
  user_message_chunk: "user",
  agent_message_chunk: "agent",
  agent_thought_chunk: "thought",
} as const;

function blockToPart(block: ContentBlock): MessagePart | null {
  switch (block.type) {
    case "text":
      return { type: "text", text: block.text };
    case "image": {
      const src = imageBlockSrc(block);
      return src
        ? { type: "image", src }
        : { type: "link", uri: block.uri ?? "", name: block.uri ?? "image" };
    }
    case "resource_link": {
      const file = linkedFile(block);
      return file ? { type: "file", ...file } : { type: "link", uri: block.uri, name: block.title ?? block.name };
    }
    case "resource":
      return block.resource.text === undefined
        ? { type: "link", uri: block.resource.uri, name: block.resource.uri }
        : { type: "text", text: block.resource.text };
    default:
      return null;
  }
}

/** A message as the Markdown it arrived as; images have no Markdown form and are left out. */
export function messageMarkdown(message: MessageItem): string {
  return message.parts
    .flatMap((part) => {
      if (part.type === "text") return [part.text];
      if (part.type === "link") return [`[${part.name}](${part.uri})`];
      if (part.type === "file") return [`[${part.name}](file://${part.path})`];
      return [];
    })
    .join("\n\n");
}

export function blockText(block: ContentBlock): string {
  const part = blockToPart(block);
  return part?.type === "text" ? part.text : "";
}

/** Folds `session/update` notifications into a list of renderable items. */
export class Transcript {
  items = $state<TranscriptItem[]>([]);

  #seq = 0;
  // Reactive, so a permission card that looked its tool call up before it arrived picks it up.
  #tools = new SvelteMap<string, ToolItem>();
  #compactions = new Map<string, CompactionItem>();
  #plan: PlanItem | null = null;
  #writing = new Set<ToolItem>();
  #used: unknown = undefined;

  #at = 0;
  #time: string | null = null;
  /** The place of the latest update applied, for what needs to look again whenever any item changes. */
  seq = $state(0);

  /** `seq` is the update's place in the session's log (`_meta.sloppod.seq` on the notification). */
  apply(update: SessionUpdate, seq = 0, at: string | null = null) {
    this.#at = seq;
    this.#time = at;
    if (seq > this.seq) this.seq = seq;
    switch (update.sessionUpdate) {
      case "user_message_chunk":
      case "agent_message_chunk":
      case "agent_thought_chunk":
        this.#chunk(chunkTypes[update.sessionUpdate], update);
        break;
      case "tool_call":
        this.#toolCall(update);
        break;
      case "tool_call_update":
        this.#toolCallUpdate(update);
        break;
      case "plan":
        this.#planUpdate(update.entries);
        break;
      case "usage_update": {
        const used = (update as { used?: unknown }).used;
        if (used === this.#used) break;
        this.#used = used;
        for (const item of this.#writing) item.writing = false;
        this.#writing.clear();
        break;
      }
      case "compaction_update":
        this.#compaction(update.compactionId, (item) => {
          item.status = update.status;
          if (update.summary)
            item.summary = update.summary.map(blockText).join("");
          if (update.error) item.error = update.error;
        });
        break;
      case "compaction_summary_chunk":
        this.#compaction(update.compactionId, (item) => {
          item.summary += blockText(update.content);
        });
        break;
      case "notice":
        this.#push<NoticeItem>({
          type: "notice",
          key: this.#key(),
          severity: update.severity,
          title: update.title,
          description: update.description,
          resume: update.resume === true,
        });
        break;
    }
  }

  #key() {
    return `i${this.#seq++}`;
  }

  #push<T extends TranscriptItem>(
    item: Omit<T, "seq" | "firstSeq" | "addedSeq">,
  ): T {
    this.items.push({
      ...item,
      seq: this.#at,
      firstSeq: this.#at,
      addedSeq: this.#at,
    } as T);
    // Return the reactive proxy so later mutations are tracked.
    return this.items[this.items.length - 1] as T;
  }

  #chunk(type: MessageItem["type"], chunk: ContentChunk) {
    const part = blockToPart(chunk.content);
    if (!part) return;
    const messageId = chunk.messageId ?? null;
    const last = this.items.at(-1);

    // Without message IDs, consecutive chunks of the same kind are one message.
    if (last?.type === type && last.messageId === messageId) {
      const lastPart = last.parts.at(-1);
      if (part.type === "text" && lastPart?.type === "text") {
        lastPart.text += part.text;
      } else {
        last.parts.push(part);
      }
      last.seq = this.#at;
      last.addedSeq = this.#at;
      return;
    }

    if (type === "user") {
      this.#plan = null;
    }
    const sloppodMeta = chunk._meta?.sloppod as
      { steering?: boolean; notice?: boolean; summary?: string; edits?: string } | undefined;
    this.#push<MessageItem>({
      type,
      key: this.#key(),
      messageId,
      steering: sloppodMeta?.steering === true,
      notice: sloppodMeta?.notice === true,
      edits: typeof sloppodMeta?.edits === "string" ? sloppodMeta.edits : null,
      summary:
        typeof sloppodMeta?.summary === "string" ? sloppodMeta.summary : null,
      at: this.#time,
      parts: [part],
    });
  }

  #toolCall(call: ToolCall) {
    const existing = this.#tools.get(call.toolCallId);
    if (existing) {
      this.#toolCallUpdate(call);
      return;
    }
    const item = this.#push<ToolItem>({
      type: "tool",
      key: this.#key(),
      toolCallId: call.toolCallId,
      at: this.#time,
      title: call.title,
      toolName: toolName(call._meta),
      kind: call.kind ?? "other",
      status: call.status ?? "pending",
      writing: (call.status ?? "pending") === "pending" && !subagentCall(call._meta),
      content: call.content ?? [],
      locations: call.locations ?? [],
      rawInput: call.rawInput,
      rawOutput: call.rawOutput,
      terminals: {},
    });
    this.#tools.set(call.toolCallId, item);
    if (item.writing) this.#writing.add(item);
    this.#terminalMeta(item, call._meta);
  }

  #toolCallUpdate(update: ToolCallUpdate) {
    let item = this.#tools.get(update.toolCallId);
    if (!item) {
      this.#toolCall({
        ...update,
        title: update.title ?? "Tool call",
      } as ToolCall);
      return;
    }
    item.seq = this.#at;
    if (update.title) item.title = update.title;
    item.toolName = toolName(update._meta) ?? item.toolName;
    if (update.kind) item.kind = update.kind;
    if (update.status) item.status = update.status;
    if (item.status !== "pending" && item.writing) {
      item.writing = false;
      this.#writing.delete(item);
    }
    if (update.content) item.content = update.content;
    if (update.locations) item.locations = update.locations;
    if (update.rawInput !== undefined) item.rawInput = update.rawInput;
    if (update.rawOutput !== undefined) item.rawOutput = update.rawOutput;
    this.#terminalMeta(item, update._meta);
  }

  #terminalMeta(
    item: ToolItem,
    meta: Record<string, unknown> | null | undefined,
  ) {
    for (const key of ["terminal_output", "terminal_output_delta"]) {
      const output = meta?.[key] as
        { terminal_id?: string; data?: string } | undefined;
      if (output?.terminal_id && typeof output.data === "string") {
        item.terminals[output.terminal_id] =
          (item.terminals[output.terminal_id] ?? "") + output.data;
      }
    }
  }

  /** A plan update replaces the plan of the current turn; a new turn gets a new plan. */
  #planUpdate(entries: PlanEntry[]) {
    if (this.#plan) {
      this.#plan.entries = entries;
      this.#plan.seq = this.#at;
    } else {
      this.#plan = this.#push<PlanItem>({
        type: "plan",
        key: this.#key(),
        entries,
      });
    }
  }

  #compaction(compactionId: string, mutate: (item: CompactionItem) => void) {
    let item = this.#compactions.get(compactionId);
    if (!item) {
      item = this.#push<CompactionItem>({
        type: "compaction",
        key: this.#key(),
        compactionId,
        status: "in_progress",
        summary: "",
      });
      this.#compactions.set(compactionId, item);
    }
    item.seq = this.#at;
    mutate(item);
  }

  /** The tool call a permission request refers to, if the transcript has seen it. */
  tool(toolCallId: string): ToolItem | undefined {
    return this.#tools.get(toolCallId);
  }
}

/**
 * Where each edited message's earlier versions begin (#47), by the edited message's index: the message it replaces, or
 * where that one's own earlier versions begin when it was an edit too, so a fold holds every version before it. What
 * lies from there up to the edited message (the earlier text and the agent's reply to it) is folded under it. An edit
 * of a message that isn't loaded folds nothing.
 */
export function editFolds(items: TranscriptItem[]): Map<number, number> {
  const folds = new Map<number, number>();
  const at = new Map<string, number>();
  items.forEach((item, index) => {
    if (item.type !== "user" || !item.messageId) return;
    const replaced = item.edits === null ? undefined : at.get(item.edits);
    if (replaced !== undefined) folds.set(index, folds.get(replaced) ?? replaced);
    at.set(item.messageId, index);
  });
  return folds;
}

/**
 * The user's latest message, by index, when it can be edited (#47): a message of their own (not a steer, nor a notice
 * from sloppod), of text alone as the box holds, with nothing after it but the agent's output.
 */
export function editableMessage(items: TranscriptItem[]): number | null {
  const index = items.findLastIndex((item) => item.type === "user");
  const item = items[index];
  if (item?.type !== "user" || !item.messageId || item.steering || item.notice) return null;
  return item.parts.every((part) => part.type === "text") ? index : null;
}

/** The tool's name as claude-agent-acp gives it beside the title, e.g. `mcp__sloppod__show_user` for "sloppod: show_user". */
function toolName(meta: Record<string, unknown> | null | undefined): string | null {
  const name = (meta?.claudeCode as { toolName?: unknown } | undefined)?.toolName;
  return typeof name === "string" ? name : null;
}

/**
 * Which of sloppod's own tools a call is, by its bare name (`show_user`), or nothing for another tool's. Claude Code
 * names one `mcp__sloppod__<name>` (in `_meta`, with a title "sloppod: <name>"; older logs' titles have the full name),
 * Codex `mcp.sloppod.<name>`, and an agent that doesn't prefix it the bare name.
 */
export function sloppodTool(item: Pick<ToolItem, "title" | "toolName">): string | undefined {
  return /^(?:mcp__sloppod__|mcp\.sloppod\.|sloppod: )?([a-z_]+)$/.exec(item.toolName ?? item.title)?.[1];
}

/** Whether a tool call is a subagent's: claude-agent-acp says which call started the subagent. */
function subagentCall(meta: Record<string, unknown> | null | undefined): boolean {
  const claudeCode = meta?.claudeCode as { parentToolUseId?: unknown } | undefined;
  return typeof claudeCode?.parentToolUseId === "string";
}

/**
 * The tool calls of the response the model is writing. A response's calls run only once the model has written all of
 * it (Claude Code, in the mode sessions run in), and until then claude-agent-acp sends each field of a call's input
 * once it's complete, nothing of the field being written.
 */
export function writingCalls(items: TranscriptItem[]): ToolItem[] {
  return items.filter((item): item is ToolItem => item.type === "tool" && item.writing);
}
