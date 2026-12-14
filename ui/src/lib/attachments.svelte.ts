import { toastManager } from '@immich/ui';
import type { Upload } from '#lib/api.ts';
import { MAX_FILE_BYTES, MAX_FILES } from '#lib/files.ts';
import { attach, imageLink, linkedImage, MAX_IMAGES, type Attachment } from '#lib/images.ts';

const errorMessage = (error: unknown) => (error instanceof Error ? error.message : String(error));

/** A file other than an image in the box: uploading (`upload` and `error` null), uploaded, or failed. */
export type AttachedFile = {
  key: string;
  name: string;
  mimeType: string;
  size: number;
  /** What to upload; null for one already uploaded that was put back in the box. */
  file: File | null;
  /** How many bytes of it have been sent. */
  sent: number;
  upload: Upload | null;
  error: string | null;
};

/** Uploads a file for the message, reporting how many bytes are sent. */
export type Uploader = (file: File, onProgress: (sent: number) => void, signal: AbortSignal) => Promise<Upload>;

/**
 * What's attached in a message box, until it's sent: pasted, dropped or picked. Images go inline, once prepared, when
 * the agent takes them (`inlineImages`); any other file, or an image when it doesn't, is uploaded to be linked.
 */
export class Attachments {
  images = $state<Attachment[]>([]);
  files = $state<AttachedFile[]>([]);
  /** How many images are still being prepared, including a linked image being fetched. */
  attaching = $state(0);
  /** While what's in the box is being sent as it was: nothing can be added or removed. */
  locked = $state(false);
  /** Additions run one after another, so each appends to the list as it is when its image is ready. */
  #adding: Promise<void> = Promise.resolve();
  /** Uploads under way, by key, to cancel when their file is removed. */
  #uploading = new Map<string, AbortController>();
  #upload: Uploader;
  #inlineImages: () => boolean;

  constructor(upload: Uploader, inlineImages: () => boolean) {
    this.#upload = upload;
    this.#inlineImages = inlineImages;
  }

  /** Nothing is attached, or being prepared. */
  get empty() {
    return this.images.length === 0 && this.files.length === 0 && this.attaching === 0;
  }

  /** Everything attached is ready to send: no image is being prepared, and every file is uploaded. */
  get ready() {
    return this.attaching === 0 && this.files.every((file) => file.upload !== null);
  }

  /** The files uploaded, to link from the message. */
  get uploads(): Upload[] {
    return this.files.flatMap((file) => (file.upload ? [file.upload] : []));
  }

  add(files: File[]) {
    if (this.locked) return;
    const inline = this.#inlineImages();
    const images = inline ? files.filter((file) => file.type.startsWith('image/')) : [];
    this.#addImages(images);
    this.#addFiles(files.filter((file) => !images.includes(file)));
  }

  #addImages(files: File[]) {
    if (files.length === 0) return;
    // Images still being prepared count against the limit too.
    const room = MAX_IMAGES - this.images.length - this.attaching;
    if (files.length > room) {
      toastManager.warning({ title: `A message can carry up to ${MAX_IMAGES} images` });
    }
    const taken = files.slice(0, Math.max(0, room));
    this.attaching += taken.length;
    this.#adding = this.#adding.then(async () => {
      for (const file of taken) {
        try {
          const image = await attach(file);
          this.images = [...this.images, image];
        } catch {
          // One the browser can't prepare (a TIFF, say) still goes, as a file.
          this.#addFiles([file]);
        } finally {
          this.attaching--;
        }
      }
    });
  }

  #addFiles(files: File[]) {
    for (const file of files) {
      const name = file.name || 'file';
      if (file.size > MAX_FILE_BYTES) {
        toastManager.danger({
          title: `${name} is over ${MAX_FILE_BYTES >> 20} MB`,
          description: `A file can be at most ${MAX_FILE_BYTES >> 20} MB, so it wasn't attached.`,
        });
        continue;
      }
      if (this.files.length >= MAX_FILES) {
        toastManager.warning({
          title: `A message can carry up to ${MAX_FILES} files`,
          description: `${name} wasn't attached.`,
        });
        continue;
      }
      const key = crypto.randomUUID();
      const mimeType = file.type || 'application/octet-stream';
      this.files = [...this.files, { key, name, mimeType, size: file.size, file, sent: 0, upload: null, error: null }];
      this.#start(key);
    }
  }

  #find(key: string) {
    return this.files.find((file) => file.key === key);
  }

  #start(key: string) {
    const entry = this.#find(key);
    if (!entry?.file) return;
    entry.error = null;
    entry.sent = 0;
    const controller = new AbortController();
    this.#uploading.set(key, controller);
    const progress = (sent: number) => {
      const current = this.#find(key);
      if (current) current.sent = sent;
    };
    this.#upload(entry.file, progress, controller.signal)
      .finally(() => this.#uploading.delete(key))
      .then(
        (upload) => {
          const current = this.#find(key);
          if (current) current.upload = upload;
        },
        (error) => {
          const current = this.#find(key);
          if (current) current.error = errorMessage(error);
        },
      );
  }

  /** Uploads a file whose upload failed again. */
  retry(key: string) {
    const entry = this.#find(key);
    if (this.locked || !entry?.error) return;
    this.#start(key);
  }

  remove(index: number) {
    if (this.locked) return;
    this.images = this.images.filter((_, i) => i !== index);
  }

  removeFile(key: string) {
    if (this.locked) return;
    this.#uploading.get(key)?.abort();
    this.files = this.files.filter((file) => file.key !== key);
  }

  /** Takes what was sent out of the box; anything added meanwhile stays. */
  sent({ images, files }: { images: Attachment[]; files: Upload[] }) {
    this.images = this.images.filter((image) => !images.includes(image));
    this.files = this.files.filter((file) => !file.upload || !files.includes(file.upload));
  }

  /** Puts what a message carried back in the box, e.g. one that didn't arrive. */
  putBack({ images = [], files = [] }: { images?: Attachment[]; files?: Upload[] }) {
    this.images = [...this.images, ...images];
    const back = files.map((upload) => ({
      key: crypto.randomUUID(),
      name: upload.name,
      mimeType: upload.mimeType,
      size: upload.size,
      file: null,
      sent: upload.size,
      upload,
      error: null,
    }));
    this.files = [...this.files, ...back];
  }

  /** A message that's only a link to an image goes as that image (#282); anything else, or a link that can't be
   * fetched, as it was written. */
  async embedLink(content: string): Promise<Attachment[]> {
    const link = imageLink(content);
    if (!link) return [];
    this.attaching++;
    try {
      const image = await linkedImage(link);
      return image ? [image] : [];
    } catch (error) {
      toastManager.warning({ title: "Sent the link, not the image: it couldn't be fetched", description: errorMessage(error) });
      return [];
    } finally {
      this.attaching--;
    }
  }
}
