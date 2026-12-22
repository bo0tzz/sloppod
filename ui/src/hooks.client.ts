import type { HandleClientError } from '@sveltejs/kit/hooks';

/** A route whose code failed to load, as in a rolling deploy, loads the page again, once (`src/app.html`), rather than
 * showing the error page; the error page waits for the reload instead of flashing before it. */
export const handleError: HandleClientError = ({ error, event }) => {
  const missing = window.missingCode;
  if (missing?.failed(error) && missing.reload(event.url.href)) return new Promise(() => {});
};
