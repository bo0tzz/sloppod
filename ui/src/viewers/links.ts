/**
 * Whether a link in a document the viewer shows goes anywhere: only to the web or a mail client. The files host serves
 * just the one file, so a relative link, or one to a fragment, has nothing to reach.
 */
export const reachable = (href: string) => /^(?:https?:\/\/|mailto:)/i.test(href.trim());
