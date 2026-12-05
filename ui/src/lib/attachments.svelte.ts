import { toastManager } from '@immich/ui';
import { attach, imageLink, linkedImage, MAX_IMAGES, type Attachment } from '#lib/images.ts';

const errorMessage = (error: unknown) => (error instanceof Error ? error.message : String(error));

/** The images in a message box, until it's sent: pasted, dropped or picked, and those still being prepared. */
export class Attachments {
  images = $state<Attachment[]>([]);
  /** How many are still being prepared, including a linked image being fetched. */
  attaching = $state(0);
  /** While what's in the box is being sent as it was: nothing can be added or removed. */
  locked = $state(false);
  /** Additions run one after another, so each appends to the list as it is when its image is ready. */
  #adding: Promise<void> = Promise.resolve();

  add(files: File[]) {
    if (this.locked) return;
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
        } catch (error) {
          toastManager.danger({ title: "Couldn't add the image", description: errorMessage(error) });
        } finally {
          this.attaching--;
        }
      }
    });
  }

  remove(index: number) {
    if (this.locked) return;
    this.images = this.images.filter((_, i) => i !== index);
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
