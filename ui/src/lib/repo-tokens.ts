import type { TokenChoice } from './components/StartingCard.svelte';
import { api } from './api.ts';
import { tokenChoice } from './repos.ts';

/**
 * One of the user's tokens read again from its forge, which may have given it repositories since it was last read;
 * null if that fails, when what was read before stands.
 */
export async function refreshedToken(id: string): Promise<TokenChoice | null> {
  return api.refreshCredential(id).then(tokenChoice, () => null);
}
