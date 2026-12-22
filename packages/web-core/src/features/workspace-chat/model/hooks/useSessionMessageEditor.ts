import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  ScratchType,
  type DraftFollowUpData,
  type Scratch,
  type UpdateScratch,
  type ExecutorConfig,
} from 'shared/types';
import { useAppRuntime } from '@/shared/hooks/useAppRuntime';
import {
  clearSubmittedLocalDraft,
  persistLocalScratch,
} from '@/shared/hooks/useLocalStorageScratch';
import { serializeDraftWrite } from './serializeDraftWrite';
import { isInterruptPending, useInterruptPending } from './useSessionSend';
import { invalidateSharedJsonPatchStream } from '@/shared/lib/sharedJsonPatchStream';
import { useHostId } from '@/shared/providers/HostIdProvider';
import { scratchApi } from '@/shared/lib/api';
import { useScratch } from '@/shared/hooks/useScratch';
import { useDebouncedCallback } from '@/shared/hooks/useDebouncedCallback';

export interface InterruptDraft {
  serverDraft: Scratch | null;
  onAccepted?: () => void;
}

interface UseSessionMessageEditorOptions {
  /** Scratch ID (workspaceId for new session, sessionId for existing) */
  scratchId: string | undefined;
}

interface UseSessionMessageEditorResult {
  /** Current message value */
  localMessage: string;
  /** Set local message directly */
  setLocalMessage: (value: string) => void;
  /** Scratch data (message and variant) */
  scratchData: DraftFollowUpData | undefined;
  /** Whether scratch is loading */
  isScratchLoading: boolean;
  /** Whether the initial value has been applied from scratch */
  hasInitialValue: boolean;
  /** Save message and executor config to scratch */
  saveToScratch: (
    message: string,
    executorConfig: ExecutorConfig
  ) => Promise<void>;
  /** Interrupt requires a confirmed write. Browser drafts have no server revision. */
  saveInterruptDraft: (
    message: string,
    executorConfig: ExecutorConfig
  ) => Promise<InterruptDraft>;
  /** Delete the draft scratch */
  clearDraft: () => Promise<void>;
  /** Cancel pending debounced save */
  cancelDebouncedSave: () => void;
  /** Handle message change with debounced save */
  handleMessageChange: (value: string, executorConfig: ExecutorConfig) => void;
}

/**
 * Hook to manage message editing with draft persistence.
 * Handles local state, debounced saves to scratch, and sync on load.
 */
export function useSessionMessageEditor({
  scratchId,
}: UseSessionMessageEditorOptions): UseSessionMessageEditorResult {
  const runtime = useAppRuntime();
  const hostId = useHostId();
  const [hasInitialValue, setHasInitialValue] = useState(false);
  // A remounted composer must restore the post-handoff draft. Subscribing
  // earlier could restore a submitted message just before it is deleted.
  const interruptPending = useInterruptPending(scratchId);
  const deferRestore = interruptPending && !hasInitialValue;
  const revision = useMemo(
    () => ({
      id: scratchId,
      saved: null as Scratch | null,
    }),
    [scratchId]
  );
  const { scratch, updateScratch, deleteScratch, isLoading } = useScratch(
    ScratchType.DRAFT_FOLLOW_UP,
    scratchId ?? '',
    { enabled: !deferRestore }
  );
  const isScratchLoading = deferRestore || isLoading;

  const scratchData: DraftFollowUpData | undefined =
    scratch?.payload?.type === 'DRAFT_FOLLOW_UP'
      ? scratch.payload.data
      : undefined;

  const [localMessage, setLocalMessage] = useState('');
  const saveToScratch = useCallback(
    async (message: string, executorConfig: ExecutorConfig) => {
      // Preset changes can persist an empty editor after a session remount.
      // Only the interrupt preflight owns the draft until the reply arrives.
      if (!scratchId || isInterruptPending(scratchId)) return;
      try {
        await serializeDraftWrite(scratchId, async () => {
          revision.saved = await updateScratch({
            payload: {
              type: 'DRAFT_FOLLOW_UP',
              data: {
                message,
                executor_config: executorConfig,
              },
            },
          });
        });
      } catch (e) {
        console.error('Failed to save follow-up draft', e);
      }
    },
    [scratchId, updateScratch, revision]
  );

  const { debounced: debouncedSave, cancel: cancelDebouncedSave } =
    useDebouncedCallback(saveToScratch, 500);

  const saveInterruptDraft = useCallback(
    async (message: string, executorConfig: ExecutorConfig) => {
      cancelDebouncedSave();
      const update: UpdateScratch = {
        payload: {
          type: 'DRAFT_FOLLOW_UP',
          data: { message, executor_config: executorConfig },
        },
      };
      if (!scratchId) throw new Error('No session selected');
      // Wait for any autosave that already left the debounce queue.
      return serializeDraftWrite(scratchId, async () => {
        const expected = revision.saved;
        if (runtime === 'remote') {
          const saved = persistLocalScratch(
            ScratchType.DRAFT_FOLLOW_UP,
            scratchId,
            update,
            expected
          );
          if (!saved)
            throw new Error(
              'Could not save the draft. The turn was not interrupted.'
            );
          revision.saved = saved;
          return {
            serverDraft: null,
            onAccepted: () => {
              clearSubmittedLocalDraft(saved);
              if (revision.saved === saved) revision.saved = null;
            },
          };
        }
        const type = ScratchType.DRAFT_FOLLOW_UP;
        const saved = expected
          ? await scratchApi.update(type, scratchId, { ...update, expected })
          : await scratchApi.create(type, scratchId, update);
        revision.saved = saved;
        const endpoint = scratchApi.getStreamUrl(type, scratchId);
        invalidateSharedJsonPatchStream(endpoint, hostId);
        return {
          serverDraft: saved,
          onAccepted: () => {
            invalidateSharedJsonPatchStream(endpoint, hostId);
            if (revision.saved === saved) revision.saved = null;
          },
        };
      });
    },
    [cancelDebouncedSave, runtime, scratchId, revision, hostId]
  );

  // Track whether initial load has happened to avoid re-syncing during typing
  const hasLoadedRef = useRef(false);

  // Reset load state and clear message when scratchId changes (e.g., switching to approval mode)
  useEffect(() => {
    hasLoadedRef.current = false;
    setHasInitialValue(false);
    setLocalMessage('');
  }, [scratchId]);

  // Sync local message from scratch only on initial load
  useEffect(() => {
    if (isScratchLoading) return;
    if (hasLoadedRef.current) {
      // A successful ordinary send or explicit discard removed our revision.
      if (!scratch && !localMessage) revision.saved = null;
      return;
    }
    hasLoadedRef.current = true;
    revision.saved = scratch;
    setLocalMessage(scratchData?.message ?? '');
    setHasInitialValue(true);
  }, [isScratchLoading, scratchData?.message, scratch, revision, localMessage]);

  // Handle message change with debounced save
  // Pass executor profile at call-time to avoid stale closure
  const handleMessageChange = useCallback(
    (value: string, executorConfig: ExecutorConfig) => {
      setLocalMessage(value);
      debouncedSave(value, executorConfig);
    },
    [debouncedSave]
  );

  return {
    localMessage,
    setLocalMessage,
    scratchData,
    isScratchLoading,
    hasInitialValue,
    saveToScratch,
    saveInterruptDraft,
    clearDraft: useCallback(async () => {
      cancelDebouncedSave();
      if (scratchId) await serializeDraftWrite(scratchId, deleteScratch);
    }, [cancelDebouncedSave, scratchId, deleteScratch]),
    cancelDebouncedSave,
    handleMessageChange,
  };
}
