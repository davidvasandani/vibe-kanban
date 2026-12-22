import { useCallback } from 'react';
import { create } from 'zustand';
import { useQueryClient } from '@tanstack/react-query';
import type { ExecutionProcess, ExecutorConfig } from 'shared/types';
import { sessionsApi } from '@/shared/lib/api';
import type { InterruptDraft } from './useSessionMessageEditor';
import { drainDraftWrites } from './serializeDraftWrite';
import { useCreateSession } from './useCreateSession';

interface UseSessionSendOptions {
  /** Session ID for existing sessions */
  sessionId: string | undefined;
  /** Workspace ID for creating new sessions */
  workspaceId: string | undefined;
  /** Whether in new session mode */
  isNewSessionMode: boolean;
  /** Callback when session is selected (to exit new session mode) */
  onSelectSession?: (sessionId: string) => void;
  /** Unified executor config (executor + variant + overrides) */
  executorConfig?: ExecutorConfig | null;
  /** Flush the originating draft before cancellation starts. */
  beforeInterrupt?: () => Promise<InterruptDraft>;
  /** Reconcile the process returned by a successful existing-session send. */
  onFollowUpAccepted?: (process: ExecutionProcess) => void;
  /** Observe a failed existing-session send, e.g. to offer recovery. */
  onFollowUpFailed?: (
    prompt: string,
    error: unknown,
    sessionId: string
  ) => void;
}

interface SendState {
  pending?: 'send' | 'interrupt' | 'queue';
  error?: string;
}

// Switching sessions remounts the composer. Keep the guard and errors for
// the original session until its request settles or the error is dismissed.
const useSubmissions = create<Record<string, SendState>>(() => ({}));

export function isInterruptPending(id: string) {
  return useSubmissions.getState()[id]?.pending === 'interrupt';
}

export function useInterruptPending(id: string | undefined) {
  return useSubmissions(
    (states) => !!id && states[id]?.pending === 'interrupt'
  );
}

interface UseSessionSendResult {
  /** Send a message. Returns true on success, false on failure. */
  send: (message: string, interruptProcessId?: string) => Promise<boolean>;
  /** Whether a send operation is in progress */
  isSending: boolean;
  isInterrupting: boolean;
  isPreparingQueue: boolean;
  submitQueue: (submit: () => Promise<void>) => Promise<boolean>;
  /** Error message if send failed */
  error: string | null;
  /** Clear the error */
  clearError: () => void;
}

/**
 * Hook for sending messages in SessionChatBoxContainer.
 * Handles both new session creation and existing session follow-up.
 *
 * Unlike useFollowUpSend, this hook:
 * - Takes message/variant as parameters to send() (not captured in closure)
 * - Returns boolean for success/failure (caller handles cleanup)
 * - Has no prompt composition (no conflict/review/clicked markdown)
 */
export function useSessionSend({
  sessionId,
  workspaceId,
  isNewSessionMode,
  onSelectSession,
  executorConfig,
  beforeInterrupt,
  onFollowUpAccepted,
  onFollowUpFailed,
}: UseSessionSendOptions): UseSessionSendResult {
  const queryClient = useQueryClient();
  const { mutateAsync: createSession, isPending: isCreatingSession } =
    useCreateSession();
  const key = sessionId ?? `new:${workspaceId}`;
  const { pending, error } = useSubmissions((states) => states[key]) ?? {};
  const update = useCallback(
    (state?: SendState) => {
      useSubmissions.setState((current) => {
        const next = { ...current };
        if (state) next[key] = state;
        else delete next[key];
        return next;
      }, true);
    },
    [key]
  );

  // Include scratch persistence in the same reservation as the queue request.
  const submitQueue = useCallback(
    async (submit: () => Promise<void>) => {
      if (!sessionId || useSubmissions.getState()[key]?.pending) return false;
      update({ pending: 'queue' });
      try {
        await submit();
        return true;
      } finally {
        update();
      }
    },
    [key, sessionId, update]
  );

  const send = useCallback(
    async (message: string, interruptProcessId?: string): Promise<boolean> => {
      if (
        useSubmissions.getState()[key]?.pending ||
        (interruptProcessId && isNewSessionMode)
      )
        return false;
      const trimmed = message.trim();
      if (!trimmed) return false;
      if (!executorConfig) {
        update({ error: 'No executor selected' });
        return false;
      }

      update();

      if (isNewSessionMode) {
        // New session flow
        if (!workspaceId) {
          update({ error: 'No workspace selected' });
          return false;
        }
        try {
          const session = await createSession({
            workspaceId,
            prompt: trimmed,
            executorConfig,
          });
          onSelectSession?.(session.id);
          return true;
        } catch (e: unknown) {
          const err = e as { message?: string };
          update({
            error: `Failed to create session: ${err.message ?? 'Unknown error'}`,
          });
          return false;
        }
      } else {
        // Existing session flow
        if (!sessionId) return false;
        update({ pending: interruptProcessId ? 'interrupt' : 'send' });
        try {
          const payload = {
            prompt: trimmed,
            executor_config: executorConfig,
            retry_process_id: null,
            force_when_dirty: null,
            perform_git_reset: null,
          };
          const saved = interruptProcessId
            ? await beforeInterrupt?.()
            : undefined;
          if (!interruptProcessId) await drainDraftWrites(sessionId);
          const process = interruptProcessId
            ? await sessionsApi.interrupt(sessionId, interruptProcessId, {
                ...payload,
                draft: saved?.serverDraft ?? null,
              })
            : await sessionsApi.followUp(sessionId, payload);
          saved?.onAccepted?.();
          if (process) onFollowUpAccepted?.(process);
          else
            void queryClient.invalidateQueries({
              queryKey: ['queue-status', sessionId],
            });
          update();
          return true;
        } catch (e: unknown) {
          const err = e as { message?: string };
          update({
            error: `Failed to send: ${err.message ?? 'Unknown error'}`,
          });
          // A failed interrupt may already have stopped the turn. Never replay
          // it as an ordinary send through automatic worker recovery.
          if (!interruptProcessId) onFollowUpFailed?.(trimmed, e, sessionId);
          return false;
        }
      }
    },
    [
      key,
      update,
      beforeInterrupt,
      sessionId,
      workspaceId,
      isNewSessionMode,
      createSession,
      onSelectSession,
      executorConfig,
      onFollowUpAccepted,
      onFollowUpFailed,
      queryClient,
    ]
  );

  const clearError = useCallback(() => {
    if (useSubmissions.getState()[key]?.error) update();
  }, [key, update]);

  return {
    send,
    submitQueue,
    isPreparingQueue: pending === 'queue',
    isSending:
      pending === 'send' || pending === 'interrupt' || isCreatingSession,
    isInterrupting: pending === 'interrupt',
    error: error ?? null,
    clearError,
  };
}
