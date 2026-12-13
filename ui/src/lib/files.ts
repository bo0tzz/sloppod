import {
  mdiFileCodeOutline,
  mdiFileDocumentOutline,
  mdiFileExcelOutline,
  mdiFileImageOutline,
  mdiFileOutline,
  mdiFilePdfBox,
  mdiFolderZipOutline,
} from '@mdi/js';
import type { Upload } from './api.ts';
import type { ContentBlock } from './acp/types.ts';

/**
 * Files other than images attached to a message: uploaded to the session first, then linked from the prompt with a
 * `resource_link` block naming the upload (docs/api.md, `session/prompt`). The runtime refuses past these.
 */
export const MAX_FILE_BYTES = 25 * 1024 * 1024;
export const MAX_FILES = 10;

/** The block a message links an uploaded file with; the runtime fills in the rest from the upload. */
export const fileLink = (upload: Upload): ContentBlock => ({
  type: 'resource_link',
  uri: `file://${upload.path}`,
  name: upload.name,
  mimeType: upload.mimeType,
  size: upload.size,
  _meta: { sloppod: { upload: upload.id } },
});

/** A file linked from a message, as its chip shows it, with the id of its upload. */
export type LinkedFile = { upload: string; name: string; mimeType: string | null; size: number | null; path: string };

/** A linked file as the upload a message can link to again, e.g. one taken back out of the queue. */
export const asUpload = (file: LinkedFile): Upload => ({
  id: file.upload,
  name: file.name,
  path: file.path,
  mimeType: file.mimeType ?? 'application/octet-stream',
  size: file.size ?? 0,
});

/** The file a `resource_link` block links to, when it's one the user uploaded (`_meta.sloppod.upload`). */
export function linkedFile(block: ContentBlock): LinkedFile | null {
  if (block.type !== 'resource_link') return null;
  const sloppod = block._meta?.sloppod as { upload?: unknown } | undefined;
  if (typeof sloppod?.upload !== 'string') return null;
  return {
    upload: sloppod.upload,
    name: block.name,
    mimeType: block.mimeType ?? null,
    size: typeof block.size === 'number' ? block.size : null,
    path: block.uri.replace(/^file:\/\//, ''),
  };
}

const TEXT_LIKE = /^(text\/|application\/(json|xml|yaml|x-yaml|toml|javascript|x-sh))/;
const SHEETS = /spreadsheet|excel|csv/;
const ARCHIVES = /zip|tar|gzip|x-7z|x-rar|compressed/;

/** The icon for a file of this type. */
export function fileIcon(mimeType: string | null | undefined, name = ''): string {
  const type = mimeType ?? '';
  if (type === 'application/pdf' || name.toLowerCase().endsWith('.pdf')) return mdiFilePdfBox;
  if (type.startsWith('image/')) return mdiFileImageOutline;
  if (SHEETS.test(type)) return mdiFileExcelOutline;
  if (ARCHIVES.test(type)) return mdiFolderZipOutline;
  if (type === 'text/plain' || type === 'text/markdown') return mdiFileDocumentOutline;
  if (TEXT_LIKE.test(type)) return mdiFileCodeOutline;
  return mdiFileOutline;
}
