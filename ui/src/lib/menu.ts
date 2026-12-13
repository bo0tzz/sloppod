import { menuManager, type ActionItem, type ContextMenuPosition, type MenuItems } from '@immich/ui';
import { tick } from 'svelte';

/**
 * Opens a menu at `target`, like @immich/ui's ContextMenuButton (#367): opened from the keyboard, the menu focuses its
 * first item, so Enter picks it; and an item's action runs once the menu has closed and handed focus back, so a dialog
 * it opens keeps the focus it takes.
 */
export async function openMenu(target: HTMLElement, items: MenuItems, fromKeyboard: boolean, position: ContextMenuPosition) {
  let chosen: (() => void) | null = null;
  const deferred = items.map((item) =>
    typeof item === 'object' && 'onAction' in item
      ? ({ ...item, onAction: (...args) => (chosen = () => item.onAction?.(...args)) } satisfies ActionItem)
      : item,
  );
  const closed = menuManager.show({ target, position, items: deferred });
  if (fromKeyboard) {
    await tick();
    requestAnimationFrame(() => document.querySelector<HTMLElement>('[role="menu"] [role="menuitem"]')?.focus());
  }
  await closed;
  await tick();
  (chosen as (() => void) | null)?.();
}
