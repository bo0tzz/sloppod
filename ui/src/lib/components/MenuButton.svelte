<script lang="ts">
  import { IconButton, type MenuItems } from '@immich/ui';
  import { mdiDotsVertical } from '@mdi/js';
  import { openMenu } from '#lib/menu.ts';

  /** A ⋮ button opening a menu (`openMenu`). */
  let { items, 'aria-label': label }: { items: MenuItems; 'aria-label': string } = $props();

  function open(event: MouseEvent) {
    event.stopPropagation();
    event.preventDefault();
    // A click from the keyboard (Enter, Space) has no pointer behind it.
    void openMenu(event.currentTarget as HTMLElement, items, event.detail === 0, 'top-right');
  }
</script>

<IconButton icon={mdiDotsVertical} color="secondary" variant="ghost" shape="round" aria-label={label} onclick={open} />
