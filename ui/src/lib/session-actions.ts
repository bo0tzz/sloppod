import { modalManager, toastManager, type ActionItem } from '@immich/ui';
import {
  mdiArchiveArrowDownOutline,
  mdiArchiveArrowUpOutline,
  mdiCheckAll,
  mdiPauseCircleOutline,
  mdiPencilOutline,
  mdiPinOffOutline,
  mdiPinOutline,
  mdiPlayCircleOutline,
  mdiTrashCanOutline,
} from '@mdi/js';
import { api, type Session } from './api.ts';
import { unread } from './presentation.ts';
import RenameModal from './components/RenameModal.svelte';
import { sessions } from './sessions.svelte.ts';

/** What the menus on a session do once an action has gone through. */
export type SessionActionHandlers = {
  /** The session as it is after the action. */
  changed?: (session: Session) => void;
  /** It was deleted. */
  deleted?: () => void;
};

function failed(title: string, error: unknown) {
  toastManager.danger({ title, description: error instanceof Error ? error.message : String(error) });
}

/**
 * The lifecycle actions on a session, as they apply (ADR 25): Rename, Pin/Unpin, Mark as read, Park/Wake, Archive/Resume
 * and Delete. The session's own menu and the sidebar's context menu offer the same ones, so they're kept here.
 */
export function sessionActions(session: Session, on: SessionActionHandlers = {}): ActionItem[] {
  const changed = (updated: Session) => {
    sessions.upsert(updated);
    on.changed?.(updated);
  };
  const run = async (title: string, action: () => Promise<Session>) => {
    try {
      changed(await action());
    } catch (error) {
      failed(title, error);
    }
  };
  return [
    {
      title: 'Rename…',
      icon: mdiPencilOutline,
      onAction: async () => {
        const renamed = await modalManager.show(RenameModal, { session });
        if (renamed) changed(renamed);
      },
    },
    {
      title: session.pinned ? 'Unpin' : 'Pin',
      icon: session.pinned ? mdiPinOffOutline : mdiPinOutline,
      onAction: () =>
        run(session.pinned ? "Couldn't unpin the session" : "Couldn't pin the session", () =>
          api.updateSession(session.id, { pinned: !session.pinned }),
        ),
    },
    {
      title: 'Mark as read',
      icon: mdiCheckAll,
      $if: () => unread(session),
      // Only the read position: the rest of this snapshot, taken when the menu opened, may be out of date by now. The
      // runtime pushes the whole session as well, to the session's own view too.
      onAction: async () => {
        try {
          sessions.read(session.id, (await api.setRead(session.id, session.reply_seq ?? 0)).seq);
        } catch (error) {
          failed("Couldn't mark the session read", error);
        }
      },
    },
    {
      title: 'Park',
      icon: mdiPauseCircleOutline,
      $if: () => session.phase === 'idle' || session.phase === 'disconnected',
      onAction: () => run("Couldn't park the session", () => api.parkSession(session.id)),
    },
    {
      title: 'Wake',
      icon: mdiPlayCircleOutline,
      $if: () => session.phase === 'parked' && !session.archived_at,
      onAction: () => run("Couldn't wake the session", () => api.wakeSession(session.id)),
    },
    {
      title: 'Archive…',
      icon: mdiArchiveArrowDownOutline,
      $if: () => !session.archived_at && !session.archiving && session.phase !== 'working' && session.phase !== 'waiting',
      onAction: async () => {
        const unpushed = session.unpushed_work;
        const confirmed = await modalManager.showDialog({
          title: 'Archive session?',
          prompt:
            (unpushed === undefined
              ? "Its workspace may hold work that isn't pushed: its pod hasn't said. "
              : unpushed.length > 0
                ? `Its workspace has work that isn't pushed, in ${unpushed.map((checkout) => checkout.path).join(', ')}, which archiving loses. `
                : '') +
            'Its pod and workspace go; its transcript, grants and proposals stay. Resuming it starts it afresh from its ' +
            'branch and transcript.',
          confirmText: 'Archive',
          icon: mdiArchiveArrowDownOutline,
        });
        if (confirmed) await run("Couldn't archive the session", () => api.archiveSession(session.id));
      },
    },
    {
      title: 'Resume',
      icon: mdiArchiveArrowUpOutline,
      $if: () => Boolean(session.archived_at),
      onAction: () => run("Couldn't resume the session", () => api.wakeSession(session.id)),
    },
    {
      title: 'Delete session',
      icon: mdiTrashCanOutline,
      color: 'danger',
      onAction: async () => {
        const confirmed = await modalManager.showDialog({
          title: 'Delete session?',
          prompt:
            'It stops and leaves your sessions. For a week you can restore it from Settings, with its files, branch and ' +
            'memory; after that it is gone for good. To just stop it for now, park it instead.',
          confirmText: 'Delete',
          icon: mdiTrashCanOutline,
        });
        if (!confirmed) return;
        try {
          await api.deleteSession(session.id);
          sessions.remove(session.id);
          on.deleted?.();
        } catch (error) {
          failed("Couldn't delete the session", error);
        }
      },
    },
  ];
}
