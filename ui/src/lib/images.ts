import type { ToolCallContent } from '#lib/acp/types.ts';
import { api } from '#lib/api.ts';

/**
 * Images attached to a prompt, as the `image` content blocks they're sent as. They go into the session's event log
 * and the agent's context, so each is scaled down and re-encoded until it fits the model's limits.
 */

/** `uri` is where an image from a link came from. */
export type Attachment = { mimeType: string; data: string; uri?: string };

/** The longest side the model looks at; a larger image only costs more. */
const MAX_SIDE = 1568;
/** The API takes images up to 5 MB once base64-encoded. */
export const MAX_BYTES = 3_500_000;
export const MAX_IMAGES = 10;
const SENT_AS_IS = ['image/png', 'image/jpeg', 'image/gif', 'image/webp'];

function base64(bytes: ArrayBuffer): string {
  let binary = '';
  const view = new Uint8Array(bytes);
  for (let i = 0; i < view.length; i += 0x8000) binary += String.fromCharCode(...view.subarray(i, i + 0x8000));
  return btoa(binary);
}

async function encode(blob: Blob): Promise<Attachment> {
  return { mimeType: blob.type, data: base64(await blob.arrayBuffer()) };
}

/** An image file as an attachment: as it is when the model takes it so, otherwise scaled down and re-encoded. */
export async function attach(file: File): Promise<Attachment> {
  if (!file.type.startsWith('image/')) throw new Error(`${file.name || 'That file'} isn't an image`);
  const bitmap = await createImageBitmap(file).catch(() => {
    throw new Error(`${file.name || 'That image'} couldn't be read`);
  });
  const scale = Math.min(1, MAX_SIDE / Math.max(bitmap.width, bitmap.height));
  if (scale === 1 && SENT_AS_IS.includes(file.type) && file.size <= MAX_BYTES) {
    bitmap.close();
    return encode(file);
  }
  const canvas = document.createElement('canvas');
  canvas.width = Math.max(1, Math.round(bitmap.width * scale));
  canvas.height = Math.max(1, Math.round(bitmap.height * scale));
  canvas.getContext('2d')?.drawImage(bitmap, 0, 0, canvas.width, canvas.height);
  bitmap.close();
  const toBlob = (type: string, quality?: number) =>
    new Promise<Blob | null>((resolve) => canvas.toBlob(resolve, type, quality));
  // PNG keeps screenshots' text sharp; a photo that's too big as one fits as a JPEG.
  for (const [type, quality] of [['image/png'], ['image/jpeg', 0.85], ['image/jpeg', 0.6]] as const) {
    const blob = await toBlob(type, quality);
    if (blob && blob.size <= MAX_BYTES) return encode(blob);
  }
  throw new Error(`${file.name || 'That image'} is too big to send`);
}

/** The link a message is, when it's only an http(s) link: it may be to an image (#282). */
export function imageLink(text: string): string | null {
  if (!/^https?:\/\/\S+$/i.test(text)) return null;
  return URL.canParse(text) ? text : null;
}

/** The image at a link as an attachment, fetched by the runtime and prepared as a pasted one; null for a link to
 * something that isn't an image. */
export async function linkedImage(url: string): Promise<Attachment | null> {
  const blob = await api.imageLink(url);
  if (!blob) return null;
  const name = new URL(url).pathname.split('/').pop() || 'The image';
  return { ...(await attach(new File([blob], name, { type: blob.type }))), uri: url };
}

export const attachmentSrc = (image: Attachment) => `data:${image.mimeType};base64,${image.data}`;

/**
 * Whether an image may be shown: only one that's inline. Loading any other URL, even this site's, makes the browser
 * send a request the content's author chose; for anything an agent wrote, that's a way out of the pod's egress.
 */
export function inlineImage(src: string): boolean {
  try {
    const { protocol } = new URL(src);
    return protocol === "data:" || protocol === "blob:";
  } catch {
    return false;
  }
}

/** What an ACP image block shows: its data, or its URI only when that's inline; null for one to show as a link. */
export function imageBlockSrc(block: {
  data?: string;
  mimeType?: string;
  uri?: string | null;
}): string | null {
  if (block.data) return `data:${block.mimeType};base64,${block.data}`;
  return block.uri && inlineImage(block.uri) ? block.uri : null;
}

/** The images a tool's output shows in the chat, e.g. a screenshot the agent read: the inline ones, as their `src`. */
export function toolImages(content: ToolCallContent[]): string[] {
  return content.flatMap((block) => {
    const src = block.type === 'content' && block.content.type === 'image' ? imageBlockSrc(block.content) : null;
    return src ? [src] : [];
  });
}
