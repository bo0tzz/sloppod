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
