import { sloppodTool, type ToolItem, type TranscriptItem } from './acp/transcript.svelte.ts';
import type { SecretRequest } from './api.ts';
import { resultId } from './highlights.ts';

const isRequestCall = (item: TranscriptItem): item is ToolItem => item.type === 'tool' && sloppodTool(item) === 'request_secret';

const RESULT_ID = /secret request ([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})/;

/**
 * The secret request each `request_secret` call in the transcript made, by the call's id, from the id its result names
 * (`Asked (secret request <id>). …`); and the requests no call claims, e.g. from an agent that doesn't pass results on,
 * which show after the transcript rather than not at all.
 */
export function matchSecretRequests(
  items: TranscriptItem[],
  requests: SecretRequest[],
): { matched: Map<string, SecretRequest>; unmatched: SecretRequest[] } {
  const matched = new Map<string, SecretRequest>();
  const claimed = new Set<string>();
  for (const item of items.filter(isRequestCall)) {
    const id = resultId(item, RESULT_ID);
    const request = id ? requests.find((r) => r.id === id) : undefined;
    if (request) {
      matched.set(item.toolCallId, request);
      claimed.add(request.id);
    }
  }
  return { matched, unmatched: requests.filter((r) => !claimed.has(r.id)) };
}
