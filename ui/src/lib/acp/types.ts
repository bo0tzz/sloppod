// The subset of the ACP v1 schema the UI reads. Field names follow the schema.

export type Meta = { _meta?: Record<string, unknown> | null };

export type ContentBlock =
  | ({ type: 'text'; text: string } & Meta)
  | ({ type: 'image'; data: string; mimeType: string; uri?: string | null } & Meta)
  | ({ type: 'audio'; data: string; mimeType: string } & Meta)
  | ({ type: 'resource_link'; uri: string; name: string; title?: string | null; mimeType?: string | null; size?: number | null } & Meta)
  | ({ type: 'resource'; resource: { uri: string; text?: string; blob?: string; mimeType?: string | null } } & Meta);

export type ContentChunk = { content: ContentBlock; messageId?: string | null } & Meta;

export type ToolKind = 'read' | 'edit' | 'delete' | 'move' | 'search' | 'execute' | 'think' | 'fetch' | 'switch_mode' | 'other';
export type ToolCallStatus = 'pending' | 'in_progress' | 'completed' | 'failed';

export type ToolCallContent =
  | ({ type: 'content'; content: ContentBlock } & Meta)
  | ({ type: 'diff'; path: string; oldText?: string | null; newText: string } & Meta)
  | ({ type: 'terminal'; terminalId: string } & Meta);

export type ToolCallLocation = { path: string; line?: number | null } & Meta;

export type ToolCall = {
  toolCallId: string;
  title: string;
  kind?: ToolKind;
  status?: ToolCallStatus;
  content?: ToolCallContent[];
  locations?: ToolCallLocation[];
  rawInput?: unknown;
  rawOutput?: unknown;
} & Meta;

export type ToolCallUpdate = {
  toolCallId: string;
  title?: string | null;
  kind?: ToolKind | null;
  status?: ToolCallStatus | null;
  content?: ToolCallContent[] | null;
  locations?: ToolCallLocation[] | null;
  rawInput?: unknown;
  rawOutput?: unknown;
} & Meta;

export type PlanEntry = {
  content: string;
  priority: 'high' | 'medium' | 'low';
  status: 'pending' | 'in_progress' | 'completed';
};

export type ConfigSelectOption = { value: string; name: string; description?: string | null };
export type ConfigSelectGroup = { group: string; name: string; options: ConfigSelectOption[] };

/** A session config option such as `model`. Select options may come flat or grouped. */
export type SessionConfigOption = {
  id: string;
  name: string;
  description?: string | null;
  category?: string | null;
} & (
  | { type: 'select'; currentValue: string; options: ConfigSelectOption[] | ConfigSelectGroup[] }
  | { type: 'boolean'; currentValue: boolean }
);

export type AvailableCommand = { name: string; description: string };

export type SessionUpdate =
  | ({ sessionUpdate: 'user_message_chunk' } & ContentChunk)
  | ({ sessionUpdate: 'agent_message_chunk' } & ContentChunk)
  | ({ sessionUpdate: 'agent_thought_chunk' } & ContentChunk)
  | ({ sessionUpdate: 'tool_call' } & ToolCall)
  | ({ sessionUpdate: 'tool_call_update' } & ToolCallUpdate)
  | ({ sessionUpdate: 'plan'; entries: PlanEntry[] } & Meta)
  | ({ sessionUpdate: 'available_commands_update'; availableCommands: AvailableCommand[] } & Meta)
  | ({ sessionUpdate: 'session_info_update'; title?: string | null; updatedAt?: string | null } & Meta)
  | ({ sessionUpdate: 'notice'; severity: string; title: string; description?: string | null; resume?: boolean } & Meta)
  | ({
      sessionUpdate: 'compaction_update';
      compactionId: string;
      status: string;
      summary?: ContentBlock[] | null;
      error?: string | null;
    } & Meta)
  | ({ sessionUpdate: 'compaction_summary_chunk'; compactionId: string; content: ContentBlock } & Meta)
  | ({ sessionUpdate: 'config_option_update'; configOptions: SessionConfigOption[] } & Meta)
  | ({ sessionUpdate: 'usage_update' } & Meta);

/** `_meta.sloppod.seq` is the update's place in the session's log, what the read position is counted in; `at` is when it was recorded. */
export type SessionNotification = {
  sessionId: string;
  update: SessionUpdate;
  _meta?: { sloppod?: { seq?: number; at?: string } } | null;
};

export type PermissionOption = {
  optionId: string;
  name: string;
  kind: 'allow_once' | 'allow_always' | 'reject_once' | 'reject_always';
};

export type RequestPermissionRequest = {
  sessionId: string;
  toolCall: ToolCallUpdate;
  options: PermissionOption[];
};

export type EnumOption = { const: string; title?: string; description?: string } & Meta;

/** One field of a form elicitation's schema: primitives, and arrays of enums. */
export type ElicitationField = {
  type: 'string' | 'number' | 'integer' | 'boolean' | 'array';
  title?: string;
  description?: string;
  oneOf?: EnumOption[];
  enum?: string[];
  enumNames?: string[];
  items?: { type?: string; anyOf?: EnumOption[]; enum?: string[] };
  default?: unknown;
  minimum?: number;
  maximum?: number;
};

export type ElicitationRequest = {
  sessionId: string;
  mode: 'form' | 'url';
  message: string;
  /** A form elicitation's fields. A URL elicitation has none: the user opens a link and comes back. */
  requestedSchema?: { type: 'object'; properties: Record<string, ElicitationField>; required?: string[] };
  url?: string;
  /** A URL elicitation's own id, which the server completes it under; the same each time it's sent. */
  elicitationId?: string;
  toolCallId?: string;
  /**
   * `sloppod.questionId`: an `ask_user` question's own id, the same each time the runtime sends it — a question the
   * agent asked without waiting. `sloppod.cardId`: the same for a tool's question, which the runtime makes unique in
   * the session (a server's `elicitationId` isn't: two servers can choose the same). `sloppod.server`: the MCP server
   * the question is from, when the runtime can tell.
   */
  _meta?: { sloppod?: { questionId?: string; cardId?: string; server?: string } };
};

export type ElicitationResponse =
  | { action: 'accept'; content?: Record<string, unknown> }
  | { action: 'decline' }
  | { action: 'cancel' };

export type InitializeResponse = {
  protocolVersion: number;
  agentCapabilities?: { promptCapabilities?: { image?: boolean } } & Record<string, unknown>;
  agentInfo?: { name: string; version?: string } | null;
  _meta?: { steering?: { supported?: boolean } } & Record<string, unknown>;
};

export type LoadSessionResponse = {
  configOptions?: SessionConfigOption[] | null;
} & Meta;

export type StopReason = 'end_turn' | 'max_tokens' | 'max_turn_requests' | 'refusal' | 'cancelled';
