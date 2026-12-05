import type { Definition, OfferedServer } from '#lib/api.ts';

/** An offered server that can be granted straight away, under the name it's added as when first granted. */
export type GrantableOffer = { name: string; description: string; reference: string };

/** The offered servers the user can grant without adding them first (ADR 2, 2026-12-05): those that are available and
 * need no credential, which they haven't added and whose name (`grant_as`, none for a name sloppod keeps) none of theirs
 * has. */
export function grantableOffers(offered: OfferedServer[], definitions: Definition[]): GrantableOffer[] {
  const names = new Set(definitions.map((definition) => definition.name));
  const added = new Set(definitions.flatMap((definition) => (definition.source ? [definition.source.reference] : [])));
  const offers: GrantableOffer[] = [];
  for (const server of offered) {
    const name = server.grant_as;
    if (!name || server.headers.length > 0 || !server.available || added.has(server.reference) || names.has(name)) continue;
    names.add(name);
    offers.push({ name, description: `${server.kind} ${server.object}`, reference: server.reference });
  }
  return offers;
}
