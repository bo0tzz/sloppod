import type { Definition, OfferedServer } from '#lib/api.ts';

/** An object's name as a definition's: lowercase letters, digits and dashes, starting with a letter, up to 32. */
export const suggestedName = (server: OfferedServer) =>
  server.name
    .toLowerCase()
    .replace(/[^a-z0-9-]+/g, '-')
    .replace(/^[^a-z]+/, '')
    .slice(0, 32)
    .replace(/-+$/, '');

/** An offered server that can be granted straight away, under the name it's added as when first granted. */
export type GrantableOffer = { name: string; description: string; reference: string };

/** The offered servers the user can grant without adding them first (ADR 2, 2026-12-05): those that need no
 * credential, which they haven't added and whose name none of theirs has. */
export function grantableOffers(offered: OfferedServer[], definitions: Definition[]): GrantableOffer[] {
  const names = new Set(definitions.map((definition) => definition.name));
  const added = new Set(definitions.flatMap((definition) => (definition.source ? [definition.source.reference] : [])));
  const offers: GrantableOffer[] = [];
  for (const server of offered) {
    const name = suggestedName(server);
    if (server.headers.length > 0 || !server.available || added.has(server.reference) || !name || names.has(name)) continue;
    names.add(name);
    offers.push({ name, description: `${server.kind} ${server.object}`, reference: server.reference });
  }
  return offers;
}
