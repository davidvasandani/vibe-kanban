import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { useQueryClient } from '@tanstack/react-query';
import { useDropzone } from 'react-dropzone';
import {
  type AskUserQuestionItem,
  BaseAgentCapability,
  type Session,
  BaseCodingAgent,
  ExecutionProcessStatus,
  PermissionPolicy,
} from 'shared/types';
import { AgentIcon } from '@/shared/components/AgentIcon';
import { useHostId } from '@/shared/providers/HostIdProvider';
import { workspaceSessionKeys } from '@/shared/hooks/workspaceSessionKeys';
import { useWorkspaceExecution } from '@/shared/hooks/useWorkspaceExecution';
import { useWorkspaceIssueComments } from '@/shared/hooks/useWorkspaceIssueComments';
import { useWorkspaceRepo } from '@/shared/hooks/useWorkspaceRepo';
import { useUserSystem } from '@/shared/hooks/useUserSystem';
import { useIsRealMobile } from '@/shared/hooks/useIsMobile';
import WYSIWYGEditor from '@/shared/components/WYSIWYGEditor';
import { useApprovalFeedbackOptional } from '../model/contexts/ApprovalFeedbackContext';
import { useMessageEditContext } from '../model/contexts/MessageEditContext';
import { useEntries, useTokenUsage } from '../model/contexts/EntriesContext';
import { useExecutionProcesses } from '@/shared/hooks/useExecutionProcesses';
import { useExecutionProcessesContext } from '@/shared/hooks/useExecutionProcessesContext';
import { useReviewOptional } from '@/shared/hooks/useReview';
import { useActions } from '@/shared/hooks/useActions';
import { useTodos } from '../model/hooks/useTodos';
import { getLatestConfigFromProcesses } from '@/shared/lib/executor';
import { useExecutorConfig } from '@/shared/hooks/useExecutorConfig';
import { useSessionMessageEditor } from '../model/hooks/useSessionMessageEditor';
import { useSessionQueueInteraction } from '../model/hooks/useSessionQueueInteraction';
import { useSessionSend } from '../model/hooks/useSessionSend';
import { useWorkerUnavailableRecovery } from '../model/hooks/useWorkerUnavailableRecovery';
import { useSessionAttachments } from '../model/hooks/useSessionAttachments';
import { useMessageEditRetry } from '../model/hooks/useMessageEditRetry';
import { useBranchStatus } from '@/shared/hooks/useBranchStatus';
import { useWorkspaceBranch } from '../model/hooks/useWorkspaceBranch';
import { useApprovalMutation } from '../model/hooks/useApprovalMutation';
import { useApprovals } from '@/shared/hooks/useApprovals';
import { ResolveConflictsDialog } from '@/shared/dialogs/tasks/ResolveConflictsDialog';
import { workspaceSummaryKeys } from '@/shared/hooks/workspaceSummaryKeys';
import { buildAgentPrompt } from '@/shared/lib/promptMessage';
import { formatDateShortWithTime } from '@/shared/lib/date';
import { toPrettyCase } from '@/shared/lib/string';
import {
  resolveSessionSendMessage,
  SessionChatBox,
  type ExecutionStatus,
  type SessionChatBoxEditorRenderProps,
} from '@vibe/ui/components/SessionChatBox';
import { ModelSelectorContainer } from '@/shared/components/ModelSelectorContainer';
import {
  useWorkspacePanelState,
  RIGHT_MAIN_PANEL_MODES,
} from '@/shared/stores/useUiPreferencesStore';
import { useInspectModeStore } from '../model/store/useInspectModeStore';
import { Actions } from '@/shared/actions';
import {
  isSpecialIcon,
  getActionTooltip,
  isActionEnabled,
  isActionVisible,
  type ActionDefinition,
} from '@/shared/types/actions';
import { SettingsDialog } from '@/shared/dialogs/settings/SettingsDialog';
import { useActionVisibilityContext } from '@/shared/hooks/useActionVisibilityContext';
import { PrCommentsDialog } from '@/shared/dialogs/tasks/PrCommentsDialog';
import type { NormalizedComment } from '@vibe/ui/components/pr-comment-node';
import { useAppNavigation } from '@/shared/hooks/useAppNavigation';
import { queueApi, sessionsApi } from '@/shared/lib/api';
import { RenameSessionDialog } from '@vibe/ui/components/RenameSessionDialog';
import type { TurnNavigationItem } from '@vibe/ui/components/TurnNavigationPopup';
import { ArrowsClockwiseIcon, BugIcon } from '@phosphor-icons/react';
import { ConfirmDialog } from '@/shared/dialogs/shared/ConfirmDialog';
import { toast } from 'sonner';
import { restartAgentForMcpChanges } from '../model/restartAgentForMcpChanges';
import { useMcpRefresh } from '../model/useMcpRefresh';
import { useProjectContextOptional } from '@/shared/hooks/useProjectContext';
import {
  acquireMcpDebugCreation,
  buildMcpGithubIssueUrl,
  buildMcpDebugIssueRequest,
  buildMcpRuntimeDiagnostic,
  mcpDebugAvailability,
  mcpDebugCreationKey,
  releaseMcpDebugCreation,
} from '@/shared/lib/mcpDebugIssue';

/**
 * Follow-up prompt sent when resuming a run interrupted by a server restart.
 * Keep in sync with RESUME_INTERRUPTED_PROMPT in
 * crates/services/src/services/container.rs — boot-time auto-resume uses the
 * same prompt and treats runs that already carry it as resumed once.
 */
const RESUME_INTERRUPTED_PROMPT =
  'The previous run was interrupted by a vibe-kanban restart before it could finish. Review the current state of the working tree and continue the task from where it left off.';

/** Compute execution status from boolean flags */
/** What a successful send clears, captured when the send starts. */
interface SendCleanup {
  clearsComposer: boolean;
  clearSubmittedComments?: () => void;
  /** Composer text at send time; a later edit is never cleared. */
  composerText: string | null;
}

const NO_SEND_CLEANUP: SendCleanup = {
  clearsComposer: false,
  composerText: null,
};

function computeExecutionStatus(params: {
  isInFeedbackMode: boolean;
  isInEditMode: boolean;
  isStopping: boolean;
  isQueueLoading: boolean;
  isSendingFollowUp: boolean;
  isInterrupting: boolean;
  isQueued: boolean;
  isAttemptRunning: boolean;
}): ExecutionStatus {
  if (params.isInFeedbackMode) return 'feedback';
  if (params.isInEditMode) return 'edit';
  if (params.isInterrupting) return 'interrupting';
  if (params.isStopping) return 'stopping';
  if (params.isQueueLoading) return 'queue-loading';
  if (params.isSendingFollowUp) return 'sending';
  if (params.isQueued) return 'queued';
  if (params.isAttemptRunning) return 'running';
  return 'idle';
}

/** Shared props across all modes */
interface SharedProps {
  /** Available sessions for this workspace */
  sessions: Session[];
  /** Number of files changed in current session */
  filesChanged: number;
  /** Number of lines added */
  linesAdded: number;
  /** Number of lines removed */
  linesRemoved: number;
  /** Callback to scroll to previous user message */
  onScrollToPreviousMessage: () => void;
  /** Callback to scroll to bottom of conversation */
  onScrollToBottom: (behavior?: 'auto' | 'smooth') => void;
  /** Callback to scroll to a specific user message by patchKey */
  onScrollToUserMessage: (patchKey: string) => void;
  /** Returns the patchKey of the user message currently visible in the viewport */
  getActiveTurnPatchKey?: () => string | null;
  /** Disable the "view code" click handler (for VS Code extension) */
  disableViewCode: boolean;
  /** Replace diff stats with an "Open Workspace" button in header */
  showOpenWorkspaceButton: boolean;
  /** Called when user clicks "Clear Context and Accept" on a plan approval. Receives the plan text. */
  onClearContextAndAcceptPlan?: (planText: string) => Promise<void>;
}

/** Props for existing session mode */
interface ExistingSessionProps extends SharedProps {
  mode: 'existing-session';
  /** The current session */
  session: Session;
  /** Called when a session is selected */
  onSelectSession: (sessionId: string) => void;
  /** Callback to start new session mode */
  onStartNewSession: (() => void) | undefined;
}

/** Props for new session mode */
interface NewSessionProps extends SharedProps {
  mode: 'new-session';
  /** Workspace ID for creating new sessions */
  workspaceId: string;
  /** Called when a session is selected */
  onSelectSession: (sessionId: string) => void;
}

/** Props for placeholder mode (no workspace selected) */
interface PlaceholderProps extends SharedProps {
  mode: 'placeholder';
}

type SessionChatBoxContainerProps =
  | ExistingSessionProps
  | NewSessionProps
  | PlaceholderProps;

export function SessionChatBoxContainer(props: SessionChatBoxContainerProps) {
  const {
    mode,
    sessions,
    filesChanged,
    linesAdded,
    linesRemoved,
    onScrollToPreviousMessage,
    onScrollToBottom,
    onScrollToUserMessage,
    getActiveTurnPatchKey,
    disableViewCode = false,
    showOpenWorkspaceButton,
    onClearContextAndAcceptPlan,
  } = props;

  // Extract mode-specific values
  const session = mode === 'existing-session' ? props.session : undefined;
  const workspaceId =
    mode === 'existing-session'
      ? props.session.workspace_id
      : mode === 'new-session'
        ? props.workspaceId
        : undefined;
  const isNewSessionMode = mode === 'new-session';
  const onSelectSession =
    mode === 'placeholder' ? undefined : props.onSelectSession;
  const onStartNewSession =
    mode === 'existing-session' ? props.onStartNewSession : undefined;

  const sessionId = session?.id;
  const { data: workspaceIssueComments } =
    useWorkspaceIssueComments(workspaceId);
  const mcpRefresh = useMcpRefresh(workspaceId, sessionId);
  const refreshMcpStatus = mcpRefresh.refreshStatus;
  const queryClient = useQueryClient();
  const hostId = useHostId();

  const handleRenameSession = useCallback(
    (targetSessionId: string, currentName: string) => {
      void RenameSessionDialog.show({
        currentName,
        onRename: async (newName: string) => {
          await sessionsApi.update(targetSessionId, { name: newName });
          void queryClient.invalidateQueries({
            queryKey: workspaceSessionKeys.byWorkspace(workspaceId, hostId),
          });
        },
      });
    },
    [queryClient, hostId, workspaceId]
  );
  const appNavigation = useAppNavigation();
  const projectContext = useProjectContextOptional();

  const { executeAction } = useActions();
  const actionCtx = useActionVisibilityContext();
  const { rightMainPanelMode, setRightMainPanelMode } =
    useWorkspacePanelState(workspaceId);

  const handleViewCode = useCallback(() => {
    setRightMainPanelMode(
      rightMainPanelMode === RIGHT_MAIN_PANEL_MODES.CHANGES
        ? null
        : RIGHT_MAIN_PANEL_MODES.CHANGES
    );
  }, [rightMainPanelMode, setRightMainPanelMode]);

  const handleOpenWorkspace = useCallback(() => {
    if (!workspaceId) return;
    appNavigation.goToWorkspace(workspaceId);
  }, [appNavigation, workspaceId]);

  // Get entries early to extract pending approval for scratch key
  const { entries } = useEntries();
  const tokenUsageInfo = useTokenUsage();

  // Extract user messages for turn navigation
  const userMessageTurns: TurnNavigationItem[] = useMemo(() => {
    let turnNumber = 0;
    return entries
      .filter(
        (entry) =>
          entry.type === 'NORMALIZED_ENTRY' &&
          entry.content.entry_type.type === 'user_message'
      )
      .map((entry) => {
        turnNumber++;
        return {
          patchKey: entry.patchKey,
          content:
            entry.type === 'NORMALIZED_ENTRY' ? entry.content.content : '',
          turnNumber,
        };
      });
  }, [entries]);

  // Execution state
  const { reconcileExecutionProcess } = useExecutionProcessesContext();
  const { isAttemptRunning, stopExecution, isStopping, processes } =
    useWorkspaceExecution(workspaceId);
  useEffect(() => {
    if (!workspaceId || !sessionId) return;
    void refreshMcpStatus().catch(() => undefined);
    // Runtime discovery is asynchronous and does not itself mutate the process
    // list. Keep sampling through its bounded 30-second startup window.
    const timer = window.setInterval(() => {
      void refreshMcpStatus().catch(() => undefined);
    }, 2000);
    const stop = window.setTimeout(() => window.clearInterval(timer), 32000);
    return () => {
      window.clearInterval(timer);
      window.clearTimeout(stop);
    };
  }, [processes, refreshMcpStatus, sessionId, workspaceId]);

  // Approvals state
  const { getPendingForProcess } = useApprovals();

  // Get pending approval from running processes
  const pendingApproval = useMemo(() => {
    const runningProcesses = processes.filter(
      (p) => p.status === ExecutionProcessStatus.running
    );
    for (const proc of runningProcesses) {
      const info = getPendingForProcess(proc.id);
      if (info) {
        let questions: AskUserQuestionItem[] | undefined;
        for (const entry of entries) {
          if (entry.type !== 'NORMALIZED_ENTRY') continue;
          const entryType = entry.content.entry_type;
          if (
            entryType.type === 'tool_use' &&
            entryType.status.status === 'pending_approval' &&
            entryType.status.approval_id === info.approval_id &&
            entryType.action_type.action === 'ask_user_question'
          ) {
            questions = entryType.action_type.questions;
            break;
          }
        }
        return {
          approvalId: info.approval_id,
          timeoutAt: info.timeout_at,
          executionProcessId: info.execution_process_id,
          questions,
        };
      }
    }
    return null;
  }, [processes, getPendingForProcess, entries]);

  // Check if the current pending approval is specifically for a plan_presentation (ExitPlanMode)
  const isPlanPresentationPendingApproval = useMemo(() => {
    if (!pendingApproval) return false;
    for (let i = entries.length - 1; i >= 0; i--) {
      const entry = entries[i];
      if (entry.type !== 'NORMALIZED_ENTRY') continue;
      const entryType = entry.content.entry_type;
      if (
        entryType.type === 'tool_use' &&
        entryType.status.status === 'pending_approval' &&
        entryType.status.approval_id === pendingApproval.approvalId &&
        entryType.action_type.action === 'plan_presentation'
      ) {
        return true;
      }
    }
    return false;
  }, [pendingApproval, entries]);

  // Use approval_id as scratch key when pending approval exists to avoid
  // prefilling approval response with queued follow-up message
  const scratchId = useMemo(() => {
    if (pendingApproval?.approvalId) {
      return pendingApproval.approvalId;
    }
    return isNewSessionMode ? workspaceId : sessionId;
  }, [pendingApproval?.approvalId, isNewSessionMode, workspaceId, sessionId]);

  // Get repos for file search
  const { repos } = useWorkspaceRepo(workspaceId);
  const repoIds = repos.map((r) => r.id);

  // Approval feedback context
  const feedbackContext = useApprovalFeedbackOptional();
  const isInFeedbackMode = !!feedbackContext?.activeApproval;

  // Message edit context
  const editContext = useMessageEditContext();
  const isInEditMode = editContext.isInEditMode;

  // Get todos from entries
  const { todos, inProgressTodo } = useTodos(entries);

  // Review comments context (optional - only available when ReviewProvider wraps this)
  const reviewContext = useReviewOptional();
  const reviewMarkdown = useMemo(
    () => reviewContext?.generateReviewMarkdown() ?? '',
    [reviewContext]
  );
  const hasReviewComments = (reviewContext?.comments.length ?? 0) > 0;

  // Approval mutation for approve/deny/answer actions
  const {
    approveAsync,
    denyAsync,
    answerAsync,
    isApproving,
    isDenying,
    isAnswering,
    denyError,
    answerError,
  } = useApprovalMutation();

  // Branch status for edit retry and conflict detection
  const { data: branchStatus } = useBranchStatus(workspaceId);

  // Derive conflict state from branch status
  const hasConflicts = useMemo(() => {
    return (
      branchStatus?.some((r) => (r.conflicted_files?.length ?? 0) > 0) ?? false
    );
  }, [branchStatus]);

  const conflictedFilesCount = useMemo(() => {
    return (
      branchStatus?.reduce(
        (sum, r) => sum + (r.conflicted_files?.length ?? 0),
        0
      ) ?? 0
    );
  }, [branchStatus]);

  // Get workspace branch for conflict resolution dialog
  const { branch: attemptBranch } = useWorkspaceBranch(workspaceId);

  // Find the first repo with conflicts (for the resolve dialog)
  const repoWithConflicts = useMemo(
    () =>
      branchStatus?.find(
        (r) => r.is_rebase_in_progress || (r.conflicted_files?.length ?? 0) > 0
      ),
    [branchStatus]
  );

  const handleResolveConflicts = useCallback(() => {
    if (!workspaceId || !repoWithConflicts) return;
    ResolveConflictsDialog.show({
      workspaceId,
      conflictOp: repoWithConflicts.conflict_op ?? 'rebase',
      sourceBranch: attemptBranch,
      targetBranch: repoWithConflicts.target_branch_name,
      conflictedFiles: repoWithConflicts.conflicted_files ?? [],
      repoName: repoWithConflicts.repo_name,
    });
  }, [workspaceId, repoWithConflicts, attemptBranch]);

  // User profiles, config preference, and latest executor from processes
  const { profiles, config, capabilities } = useUserSystem();
  const isMobile = useIsRealMobile();
  // On mobile keyboards there is no Shift+Enter, so force ModifierEnter mode
  // (plain Enter inserts a newline; user taps the Send button to send).
  const effectiveSendShortcut = isMobile
    ? 'ModifierEnter'
    : config?.send_message_shortcut;

  // Fetch processes from last session to get full profile (only in new session mode)
  const lastSessionId = isNewSessionMode ? sessions?.[0]?.id : undefined;
  const { executionProcesses: lastSessionProcesses } =
    useExecutionProcesses(lastSessionId);

  // Compute latestConfig: current processes > last session processes > session metadata
  const latestConfig = useMemo(() => {
    // Current session's processes take priority (full ExecutorConfig)
    const fromProcesses = getLatestConfigFromProcesses(processes);
    if (fromProcesses) return fromProcesses;

    // Try full config from last session's processes
    const fromLastSession = getLatestConfigFromProcesses(lastSessionProcesses);
    if (fromLastSession) return fromLastSession;

    // Fallback: just executor from session metadata
    const lastSessionExecutor = sessions?.[0]?.executor;
    if (lastSessionExecutor) {
      return {
        executor: lastSessionExecutor as BaseCodingAgent,
      };
    }

    return null;
  }, [processes, lastSessionProcesses, sessions]);

  const needsExecutorSelection =
    isNewSessionMode || (!session?.executor && !latestConfig?.executor);

  // Message editor state
  const {
    localMessage,
    setLocalMessage,
    scratchData,
    isScratchLoading,
    hasInitialValue,
    saveToScratch,
    saveInterruptDraft,
    clearDraft,
    cancelDebouncedSave,
    handleMessageChange,
  } = useSessionMessageEditor({ scratchId });

  // Ref to access current message value for attachment handler
  const localMessageRef = useRef(localMessage);
  useEffect(() => {
    localMessageRef.current = localMessage;
  }, [localMessage]);

  // Attachment handling - insert markdown when attachments are uploaded
  const handleInsertMarkdown = useCallback(
    (markdown: string) => {
      const currentMessage = localMessageRef.current;
      const newMessage = currentMessage.trim()
        ? `${currentMessage}\n\n${markdown}`
        : markdown;
      setLocalMessage(newMessage);
    },
    [setLocalMessage]
  );

  // Auto-paste component context from inspect mode
  const pendingComponentMarkdown = useInspectModeStore(
    (s) => s.pendingComponentMarkdown
  );
  const clearPendingComponentMarkdown = useInspectModeStore(
    (s) => s.clearPendingComponentMarkdown
  );

  useEffect(() => {
    if (pendingComponentMarkdown) {
      handleInsertMarkdown(pendingComponentMarkdown);
      clearPendingComponentMarkdown();
    }
  }, [
    pendingComponentMarkdown,
    handleInsertMarkdown,
    clearPendingComponentMarkdown,
  ]);

  const { uploadFiles, localAttachments, clearUploadedAttachments } =
    useSessionAttachments(workspaceId, sessionId, handleInsertMarkdown);

  // Unified executor + variant + model selector options resolution
  const {
    executorConfig,
    effectiveExecutor,
    selectedVariant,
    executorOptions,
    variantOptions,
    presetOptions,
    setExecutor: handleExecutorChange,
    setVariant: setSelectedVariant,
    setOverrides: setExecutorOverrides,
  } = useExecutorConfig({
    profiles,
    lastUsedConfig: latestConfig,
    scratchConfig: scratchData?.executor_config ?? undefined,
    configExecutorProfile: config?.executor_profile,
    onPersist: (cfg) => void saveToScratch(localMessageRef.current, cfg),
  });

  const supportsContextUsage =
    !!effectiveExecutor &&
    capabilities?.[effectiveExecutor]?.includes(
      BaseAgentCapability.CONTEXT_USAGE
    );

  // Navigate to agent settings to customise variants
  const handleCustomise = () => {
    SettingsDialog.show({ initialSection: 'agents' });
  };

  // Queue interaction
  const {
    isQueued,
    queuedMessage,
    queuedConfig,
    isQueueLoading: isQueueMutating,
    queueMessage,
    cancelQueue,
    refreshQueueStatus,
  } = useSessionQueueInteraction({ sessionId });
  // How to finish a send once it succeeds, for the send in flight and for a
  // send that recovery resends later (the composer may hold its prompt).
  const pendingCleanups = useRef(new Map<string, SendCleanup>());
  const recoveryCleanupRef = useRef<SendCleanup>(NO_SEND_CLEANUP);
  const startRecoveryRef = useRef<
    | ((
        prompt: string,
        error: unknown,
        originSessionId: string | undefined
      ) => boolean)
    | null
  >(null);
  const handleFollowUpFailed = useCallback(
    (prompt: string, error: unknown, originSessionId: string) => {
      const cleanup =
        pendingCleanups.current.get(originSessionId) ?? NO_SEND_CLEANUP;
      if (startRecoveryRef.current?.(prompt, error, originSessionId)) {
        recoveryCleanupRef.current = cleanup;
      }
    },
    []
  );

  // Send actions
  const {
    send,
    isSending,
    isInterrupting,
    isPreparingQueue,
    submitQueue,
    error: sendError,
    clearError,
  } = useSessionSend({
    sessionId,
    workspaceId,
    isNewSessionMode,
    onSelectSession,
    executorConfig,
    beforeInterrupt: executorConfig
      ? () => saveInterruptDraft(localMessage, executorConfig)
      : undefined,
    onFollowUpAccepted: reconcileExecutionProcess,
    onFollowUpFailed: handleFollowUpFailed,
  });

  const isQueueLoading = isPreparingQueue || isQueueMutating;
  const runningAgentId = useMemo(
    () =>
      processes.find(
        (process) =>
          process.session_id === sessionId &&
          process.run_reason === 'codingagent' &&
          process.status === ExecutionProcessStatus.running
      )?.id,
    [processes, sessionId]
  );
  const sessionHasRunningAgent = Boolean(runningAgentId);
  const restartInProgressRef = useRef(false);
  const [isRestartingForMcp, setIsRestartingForMcp] = useState(false);

  const handleRestartForMcpChanges = useCallback(async () => {
    if (
      !sessionId ||
      !executorConfig ||
      isSending ||
      isQueueLoading ||
      restartInProgressRef.current
    )
      return;
    restartInProgressRef.current = true;
    setIsRestartingForMcp(true);

    try {
      const result = await restartAgentForMcpChanges({
        isRunning: sessionHasRunningAgent,
        executorConfig,
        confirmQueue: async () =>
          (await ConfirmDialog.show({
            title: 'Queue agent restart?',
            message:
              'The current turn will finish normally. Vibe Kanban will then start a fresh agent process so it can load the latest MCP configuration.',
            confirmText: 'Queue restart',
            cancelText: 'Cancel',
            variant: 'info',
          })) === 'confirmed',
        queueRestart: async (message, config, confirmedRunningRestart) => {
          const result = await queueApi.queueMcpRestart(sessionId, {
            message,
            executor_config: config,
            confirmed_running_restart: confirmedRunningRestart,
          });
          return result.status;
        },
      });

      if (result === 'queued') {
        toast.info('Agent restart queued after the current turn.');
      } else if (result === 'started') {
        toast.success('Agent restarted with the latest MCP configuration.');
      }
      if (result === 'queued' || result === 'started') {
        await mcpRefresh.refreshStatus().catch(() => undefined);
      }
    } catch {
      toast.error('Agent restart failed.');
    } finally {
      restartInProgressRef.current = false;
      setIsRestartingForMcp(false);
    }
  }, [
    executorConfig,
    isQueueLoading,
    isSending,
    mcpRefresh,
    sessionHasRunningAgent,
    sessionId,
  ]);

  const completeSuccessfulSend = useCallback(
    async (cleanup: SendCleanup) => {
      if (
        cleanup.clearsComposer &&
        cleanup.composerText === localMessageRef.current
      ) {
        cancelDebouncedSave();
        setLocalMessage('');
        clearUploadedAttachments();
        if (isNewSessionMode) await clearDraft();
      }
      requestAnimationFrame(() => {
        requestAnimationFrame(() => {
          onScrollToBottom('auto');
        });
      });
    },
    [
      cancelDebouncedSave,
      setLocalMessage,
      clearUploadedAttachments,
      isNewSessionMode,
      clearDraft,
      onScrollToBottom,
    ]
  );

  const recoveryProfile = executorConfig
    ? executorConfig.variant
      ? `${executorConfig.executor}:${executorConfig.variant}`
      : executorConfig.executor
    : undefined;
  const currentSessionIdRef = useRef(sessionId);
  currentSessionIdRef.current = sessionId;
  const resendAfterRecovery = useCallback(
    async (prompt: string) => {
      const cleanup = recoveryCleanupRef.current;
      const originSessionId = currentSessionIdRef.current;
      if (originSessionId)
        pendingCleanups.current.set(originSessionId, cleanup);
      onScrollToBottom('auto');
      const success = await send(prompt);
      if (originSessionId) pendingCleanups.current.delete(originSessionId);
      // Review comments belong to the workspace. Only the composer and
      // attachments depend on which session is currently selected.
      if (success) cleanup.clearSubmittedComments?.();
      if (success && currentSessionIdRef.current === originSessionId) {
        clearError();
        const keepsComposer =
          !cleanup.clearsComposer ||
          cleanup.composerText !== localMessageRef.current;
        await completeSuccessfulSend(cleanup);
        // A successful follow-up deletes the session's saved draft. Text the
        // user typed while recovery waited stays in the composer, so save it
        // again or it is lost on reload.
        if (keepsComposer && localMessageRef.current.trim() && executorConfig) {
          await saveToScratch(localMessageRef.current, executorConfig);
        }
      }
      return success;
    },
    [
      clearError,
      completeSuccessfulSend,
      executorConfig,
      onScrollToBottom,
      saveToScratch,
      send,
    ]
  );
  // An agent started by another route (a restart, another tab) must finish
  // before recovery resends on its own.
  const sessionHasRunningAgentRef = useRef(sessionHasRunningAgent);
  sessionHasRunningAgentRef.current = sessionHasRunningAgent;
  const canAutoResend = useCallback(
    () => !sessionHasRunningAgentRef.current,
    []
  );
  const serverRecovery = useWorkerUnavailableRecovery({
    sessionId: isNewSessionMode ? undefined : sessionId,
    workspaceId,
    requiredExecutorProfile: recoveryProfile,
    resend: resendAfterRecovery,
    canAutoResend,
  });
  const { start: startRecovery, dismiss: dismissRecovery } = serverRecovery;
  startRecoveryRef.current = startRecovery;

  const handleSend = useCallback(
    async (explicitPrompt?: string, interruptProcessId?: string) => {
      if (interruptProcessId && !localMessage.trim() && !reviewMarkdown) return;
      if (
        (explicitPrompt !== undefined || interruptProcessId) &&
        (!hasInitialValue || isScratchLoading)
      )
        return;
      // Sending with an empty editor in an existing session submits the
      // default continue prompt advertised by the placeholder.
      const message = resolveSessionSendMessage({
        message: explicitPrompt ?? localMessage,
        hasReviewComments: Boolean(reviewMarkdown),
        isNewSessionMode,
        isDraftLoaded: hasInitialValue && !isScratchLoading,
      });
      const { prompt, isSlashCommand } = buildAgentPrompt(message, [
        reviewMarkdown,
      ]);

      onScrollToBottom('auto');

      // A new send supersedes any recovery still waiting on an older one.
      dismissRecovery();
      const cleanup = {
        clearsComposer: true,
        clearSubmittedComments: isSlashCommand
          ? undefined
          : reviewContext?.clearSubmittedComments,
        composerText: localMessage,
      };
      if (sessionId) pendingCleanups.current.set(sessionId, cleanup);
      const success = await send(prompt, interruptProcessId);
      if (sessionId) pendingCleanups.current.delete(sessionId);
      if (!success) return;
      cleanup.clearSubmittedComments?.();
      if (isNewSessionMode || currentSessionIdRef.current === sessionId) {
        await completeSuccessfulSend(cleanup);
      }
    },
    [
      onScrollToBottom,
      send,
      sessionId,
      localMessage,
      reviewMarkdown,
      reviewContext,
      isNewSessionMode,
      hasInitialValue,
      isScratchLoading,
      completeSuccessfulSend,
      dismissRecovery,
    ]
  );

  // Interrupted-run resume affordance: the latest coding-agent process in
  // this session was stopped by a server restart and can be resumed.
  const hasInterruptedLatestProcess = useMemo(() => {
    if (!sessionId || isNewSessionMode) return false;
    const sessionAgentProcesses = processes.filter(
      (p) => p.session_id === sessionId && p.run_reason === 'codingagent'
    );
    const latest = sessionAgentProcesses[sessionAgentProcesses.length - 1];
    return latest?.status === ExecutionProcessStatus.interrupted;
  }, [processes, sessionId, isNewSessionMode]);

  const handleResumeInterrupted = useCallback(async () => {
    onScrollToBottom('auto');
    dismissRecovery();
    await send(RESUME_INTERRUPTED_PROMPT);
  }, [send, onScrollToBottom, dismissRecovery]);

  // Track previous process count for queue refresh
  const prevProcessCountRef = useRef(processes.length);

  // Refresh queue status when execution stops or new process starts
  useEffect(() => {
    const prevCount = prevProcessCountRef.current;
    prevProcessCountRef.current = processes.length;

    if (!workspaceId) return;

    if (!isAttemptRunning) {
      refreshQueueStatus();
      return;
    }

    if (processes.length > prevCount) {
      refreshQueueStatus();
    }
  }, [isAttemptRunning, workspaceId, processes.length, refreshQueueStatus]);

  // Queue message handler
  const handleQueueMessage = useCallback(async () => {
    // Allow queueing if there's a message OR review comments, and we have a config
    if ((!localMessage.trim() && !reviewMarkdown) || !executorConfig) return;

    const { prompt, isSlashCommand } = buildAgentPrompt(localMessage, [
      reviewMarkdown,
    ]);

    cancelDebouncedSave();
    // The queued message supersedes any refused send awaiting recovery.
    dismissRecovery();
    try {
      const submitted = await submitQueue(async () => {
        await saveToScratch(localMessage, executorConfig);
        await queueMessage(prompt, executorConfig);
      });
      if (!submitted) return;
    } catch (error) {
      toast.error(
        error instanceof Error ? error.message : 'Failed to queue message'
      );
      return;
    }
    if (!isSlashCommand) reviewContext?.clearSubmittedComments();
    if (currentSessionIdRef.current !== sessionId) return;
    clearError();

    if (localMessageRef.current === localMessage) {
      setLocalMessage('');
      clearUploadedAttachments();
    }
  }, [
    dismissRecovery,
    localMessage,
    reviewMarkdown,
    executorConfig,
    sessionId,
    queueMessage,
    submitQueue,
    clearError,
    cancelDebouncedSave,
    saveToScratch,
    setLocalMessage,
    clearUploadedAttachments,
    reviewContext,
  ]);

  // Editor change handler
  const handleEditorChange = useCallback(
    (value: string) => {
      if (isQueued) cancelQueue();
      if (executorConfig) {
        handleMessageChange(value, executorConfig);
      } else {
        setLocalMessage(value);
      }
      if (sendError) clearError();
    },
    [
      isQueued,
      cancelQueue,
      handleMessageChange,
      executorConfig,
      sendError,
      clearError,
      setLocalMessage,
    ]
  );

  // Handle feedback submission
  const handleSubmitFeedback = useCallback(async () => {
    if (!feedbackContext || !localMessage.trim()) return;
    try {
      await feedbackContext.submitFeedback(localMessage);
      cancelDebouncedSave();
      setLocalMessage('');
      await clearDraft();
    } catch {
      // Error is handled in context
    }
  }, [
    feedbackContext,
    localMessage,
    cancelDebouncedSave,
    setLocalMessage,
    clearDraft,
  ]);

  // Handle cancel feedback mode
  const handleCancelFeedback = useCallback(() => {
    feedbackContext?.exitFeedbackMode();
  }, [feedbackContext]);

  // Handle cancel queue - restore message to editor
  const handleCancelQueue = useCallback(async () => {
    if (queuedMessage) {
      setLocalMessage(queuedMessage);
    }
    if (queuedConfig) {
      setExecutorOverrides(queuedConfig);
    }
    await cancelQueue();
  }, [
    queuedMessage,
    queuedConfig,
    setLocalMessage,
    setExecutorOverrides,
    cancelQueue,
  ]);

  // Message edit retry mutation
  const editRetryMutation = useMessageEditRetry(sessionId ?? '', () => {
    // On success, clear edit mode and reset editor
    editContext.cancelEdit();
    cancelDebouncedSave();
    setLocalMessage('');
  });

  const areAttachmentInputsDisabled =
    mode === 'placeholder' ||
    isQueued ||
    isSending ||
    isStopping ||
    !!feedbackContext?.isSubmitting ||
    editRetryMutation.isPending ||
    isApproving ||
    isDenying ||
    isAnswering;

  const onDrop = useCallback(
    (acceptedFiles: File[]) => {
      if (acceptedFiles.length > 0) {
        uploadFiles(acceptedFiles);
      }
    },
    [uploadFiles]
  );

  const { getRootProps, getInputProps, isDragActive } = useDropzone({
    onDrop,
    disabled: areAttachmentInputsDisabled,
    noClick: true,
    noKeyboard: true,
  });

  // Handle edit submission
  const handleSubmitEdit = useCallback(async () => {
    if (!editContext.activeEdit || !localMessage.trim() || !executorConfig)
      return;
    // The edited retry supersedes any refused send still awaiting recovery.
    dismissRecovery();
    editRetryMutation.mutate({
      message: localMessage,
      executorConfig,
      executionProcessId: editContext.activeEdit.processId,
      branchStatus,
      processes,
    });
  }, [
    editContext.activeEdit,
    localMessage,
    executorConfig,
    branchStatus,
    processes,
    editRetryMutation,
    dismissRecovery,
  ]);

  // Handle cancel edit mode
  const handleCancelEdit = useCallback(() => {
    editContext.cancelEdit();
    setLocalMessage('');
  }, [editContext, setLocalMessage]);

  // Populate editor with original message when entering edit mode
  const prevEditRef = useRef(editContext.activeEdit);
  useEffect(() => {
    if (editContext.activeEdit && !prevEditRef.current) {
      // Just entered edit mode - populate with original message
      setLocalMessage(editContext.activeEdit.originalMessage);
    }
    prevEditRef.current = editContext.activeEdit;
  }, [editContext.activeEdit, setLocalMessage]);

  // Handle inserting PR comments into the message editor
  const handleInsertPrComments = useCallback(async () => {
    if (!workspaceId) return;
    const repoId = repos[0]?.id;
    if (!repoId) return;

    const result = await PrCommentsDialog.show({
      workspaceId: workspaceId,
      repoId,
    });
    if (result.comments.length > 0) {
      const markdownBlocks = result.comments.map((comment) => {
        const payload: NormalizedComment = {
          id:
            comment.comment_type === 'general'
              ? comment.id
              : comment.id.toString(),
          comment_type: comment.comment_type,
          author: comment.author,
          body: comment.body,
          created_at: comment.created_at,
          url: comment.url,
          ...(comment.comment_type === 'review' && {
            path: comment.path,
            line: comment.line != null ? Number(comment.line) : null,
            diff_hunk: comment.diff_hunk,
          }),
        };
        return '```gh-comment\n' + JSON.stringify(payload, null, 2) + '\n```';
      });
      handleInsertMarkdown(markdownBlocks.join('\n\n'));
    }
  }, [workspaceId, repos, handleInsertMarkdown]);

  // Toolbar actions handler
  const handleToolbarAction = useCallback(
    (action: ActionDefinition) => {
      if (action.requiresTarget && workspaceId) {
        executeAction(action, workspaceId);
      } else {
        executeAction(action);
      }
    },
    [executeAction, workspaceId]
  );

  // Define which actions appear in the toolbar
  const toolbarActionsList = useMemo(
    () =>
      [Actions.StartReview].filter((action) =>
        isActionVisible(action, actionCtx)
      ),
    [actionCtx]
  );

  const toolbarActionItems = useMemo(() => {
    const canUseCodexRefresh =
      effectiveExecutor === BaseCodingAgent.CODEX &&
      mcpRefresh.result?.status !== 'unsupported';
    const unusableServers =
      mcpRefresh.result?.servers.filter(
        (server) =>
          server.status === 'failed_retained' ||
          server.status === 'failed_unavailable' ||
          server.status === 'not_registered' ||
          server.status === 'connected_no_tools' ||
          (server.status === 'ready' && server.tool_count === 0)
      ) ?? [];
    const offerMcpIssue =
      unusableServers.length > 0 &&
      !!effectiveExecutor &&
      !!workspaceId &&
      !!sessionId;
    return [
      ...(workspaceId && sessionId
        ? [
            {
              id: 'refresh-mcp-tools',
              icon: ArrowsClockwiseIcon,
              label: canUseCodexRefresh
                ? 'Refresh MCP tools'
                : 'Restart agent for MCP changes',
              tooltip: mcpRefresh.result
                ? mcpRefresh.tooltip
                : canUseCodexRefresh
                  ? mcpRefresh.tooltip
                  : sessionHasRunningAgent
                    ? 'Queue a fresh agent process after the current turn finishes'
                    : 'Start a fresh agent process with the latest MCP configuration',
              disabled: canUseCodexRefresh
                ? mcpRefresh.isRefreshing
                : !executorConfig ||
                  isSending ||
                  isQueueLoading ||
                  isRestartingForMcp,
              onClick: canUseCodexRefresh
                ? mcpRefresh.refresh
                : handleRestartForMcpChanges,
            },
          ]
        : []),
      ...(offerMcpIssue
        ? [
            {
              id: 'open-mcp-diagnostic-issue',
              icon: BugIcon,
              label: 'Open VK issue for MCP failure',
              tooltip:
                'Create a prefilled issue with the active executor registry diagnostic',
              disabled: false,
              onClick: () => {
                if (
                  !effectiveExecutor ||
                  !workspaceId ||
                  !sessionId ||
                  !mcpRefresh.result
                )
                  return;
                const serverName = unusableServers
                  .map((server) => server.server_id)
                  .join(', ');
                const diagnostic = buildMcpRuntimeDiagnostic({
                  result: mcpRefresh.result,
                  executor: effectiveExecutor,
                  workspaceId,
                  sessionId,
                });
                if (!projectContext) {
                  window.open(
                    buildMcpGithubIssueUrl(serverName, diagnostic),
                    '_blank',
                    'noopener,noreferrer'
                  );
                  return;
                }
                const availability = mcpDebugAvailability(
                  true,
                  projectContext.statuses
                );
                if (!availability.available) {
                  toast.error(
                    'This project has no status column for the issue.'
                  );
                  return;
                }
                const key = mcpDebugCreationKey(
                  projectContext.projectId,
                  `runtime:${workspaceId}:${sessionId}:${mcpRefresh.result.generation}`
                );
                if (!acquireMcpDebugCreation(key)) return;
                const { persisted } = projectContext.insertIssue(
                  buildMcpDebugIssueRequest({
                    projectId: projectContext.projectId,
                    status: availability.status,
                    issues: projectContext.issues,
                    serverName,
                    executor: effectiveExecutor,
                    diagnostic,
                  })
                );
                void persisted
                  .then(() => toast.success('MCP diagnostic issue created.'))
                  .catch((error) =>
                    toast.error(
                      error instanceof Error
                        ? error.message
                        : 'Failed to create MCP diagnostic issue.'
                    )
                  )
                  .finally(() => releaseMcpDebugCreation(key));
              },
            },
          ]
        : []),
      ...toolbarActionsList.flatMap((action) => {
        if (isSpecialIcon(action.icon)) {
          return [];
        }

        const label = action.label;

        return [
          {
            id: action.id,
            icon: action.icon,
            label,
            tooltip: getActionTooltip(action, actionCtx),
            disabled: !isActionEnabled(action, actionCtx),
            onClick: () => handleToolbarAction(action),
          },
        ];
      }),
    ];
  }, [
    toolbarActionsList,
    actionCtx,
    handleToolbarAction,
    executorConfig,
    effectiveExecutor,
    handleRestartForMcpChanges,
    isQueueLoading,
    isRestartingForMcp,
    isSending,
    mcpRefresh,
    projectContext,
    sessionId,
    sessionHasRunningAgent,
    workspaceId,
  ]);

  // Handle approve action
  const handleApprove = useCallback(async () => {
    if (!pendingApproval) return;

    // Exit feedback mode if active
    feedbackContext?.exitFeedbackMode();

    try {
      await approveAsync({
        approvalId: pendingApproval.approvalId,
        executionProcessId: pendingApproval.executionProcessId,
      });

      // Switch from Plan mode to Edit (Auto) mode after accepting the plan
      if (executorConfig?.permission_policy === PermissionPolicy.PLAN) {
        setExecutorOverrides({ permission_policy: PermissionPolicy.AUTO });
      }

      // Invalidate workspace summary cache to update sidebar
      queryClient.invalidateQueries({ queryKey: workspaceSummaryKeys.all });
      onScrollToBottom();
    } catch {
      // Error is handled by mutation
    }
  }, [
    pendingApproval,
    feedbackContext,
    approveAsync,
    executorConfig,
    setExecutorOverrides,
    queryClient,
    onScrollToBottom,
  ]);

  // Handle request changes (deny with feedback)
  const handleRequestChanges = useCallback(async () => {
    if (!pendingApproval || !localMessage.trim()) return;

    try {
      await denyAsync({
        approvalId: pendingApproval.approvalId,
        executionProcessId: pendingApproval.executionProcessId,
        reason: localMessage.trim(),
      });
      cancelDebouncedSave();
      setLocalMessage('');
      await clearDraft();

      // Invalidate workspace summary cache to update sidebar
      queryClient.invalidateQueries({ queryKey: workspaceSummaryKeys.all });
      onScrollToBottom();
    } catch {
      // Error is handled by mutation
    }
  }, [
    pendingApproval,
    localMessage,
    denyAsync,
    cancelDebouncedSave,
    setLocalMessage,
    clearDraft,
    queryClient,
    onScrollToBottom,
  ]);

  // Handle "Clear Context and Accept" - extracts plan text from entries and delegates to parent
  const handleClearContextAndAccept = useCallback(async () => {
    if (!onClearContextAndAcceptPlan) return;
    // Find the most recent plan_presentation entry to use as the prompt
    let planText = '';
    for (let i = entries.length - 1; i >= 0; i--) {
      const entry = entries[i];
      if (
        entry.type === 'NORMALIZED_ENTRY' &&
        entry.content.entry_type.type === 'tool_use' &&
        entry.content.entry_type.action_type.action === 'plan_presentation'
      ) {
        planText = entry.content.entry_type.action_type.plan;
        break;
      }
    }
    await onClearContextAndAcceptPlan(planText);
  }, [onClearContextAndAcceptPlan, entries]);

  // Handle AskUserQuestion answer submission
  const handleAnswerQuestion = useCallback(
    async (answers: Array<{ question: string; answer: string[] }>) => {
      if (!pendingApproval) return;

      try {
        await answerAsync({
          approvalId: pendingApproval.approvalId,
          executionProcessId: pendingApproval.executionProcessId,
          answers,
        });
        queryClient.invalidateQueries({
          queryKey: workspaceSummaryKeys.all,
        });
        onScrollToBottom();
      } catch {
        // Error is handled by mutation
      }
    },
    [pendingApproval, answerAsync, queryClient, onScrollToBottom]
  );

  // Check if approval is timed out
  const isApprovalTimedOut = pendingApproval
    ? new Date() > new Date(pendingApproval.timeoutAt)
    : false;

  const status = computeExecutionStatus({
    isInFeedbackMode,
    isInEditMode,
    isStopping,
    isQueueLoading,
    isSendingFollowUp: isSending,
    isInterrupting,
    isQueued,
    isAttemptRunning,
  });

  // During loading, render with empty editor to preserve container UI
  // In approval mode, don't show queued message - it's for follow-up, not approval response
  const editorValue = useMemo(() => {
    if (isScratchLoading || !hasInitialValue) return '';
    if (pendingApproval) return localMessage;
    return queuedMessage ?? localMessage;
  }, [
    isScratchLoading,
    hasInitialValue,
    pendingApproval,
    queuedMessage,
    localMessage,
  ]);

  const renderEditor = useCallback(
    ({
      focusKey,
      placeholder,
      value,
      onChange,
      onCmdEnter,
      disabled,
      repoIds,
      executor,
      onPasteFiles,
      localAttachments,
    }: SessionChatBoxEditorRenderProps<BaseCodingAgent>) => (
      <WYSIWYGEditor
        key={focusKey}
        placeholder={placeholder}
        value={value}
        onChange={onChange}
        onCmdEnter={onCmdEnter}
        disabled={disabled}
        className="min-h-double max-h-[50vh] overflow-y-auto"
        repoIds={repoIds}
        executor={executor}
        sessionId={sessionId}
        autoFocus
        onPasteFiles={onPasteFiles}
        localAttachments={localAttachments}
        sendShortcut={effectiveSendShortcut}
      />
    ),
    [effectiveSendShortcut, sessionId]
  );

  const modelSelectorNode = effectiveExecutor ? (
    <ModelSelectorContainer
      agent={effectiveExecutor}
      workspaceId={workspaceId}
      sessionId={sessionId}
      onAdvancedSettings={handleCustomise}
      presets={variantOptions}
      selectedPreset={selectedVariant}
      onPresetSelect={setSelectedVariant}
      onOverrideChange={setExecutorOverrides}
      executorConfig={executorConfig}
      presetOptions={presetOptions}
    />
  ) : undefined;

  // In placeholder mode, render a disabled version to maintain visual structure
  if (mode === 'placeholder') {
    return (
      <SessionChatBox<BaseCodingAgent>
        status="idle"
        renderEditor={renderEditor}
        repoIds={repoIds}
        tokenUsageInfo={tokenUsageInfo}
        supportsContextUsage={false}
        formatExecutorLabel={toPrettyCase}
        formatSessionDate={(createdAt) =>
          formatDateShortWithTime(
            createdAt instanceof Date ? createdAt.toISOString() : createdAt
          )
        }
        renderAgentIcon={(executor, className) => (
          <AgentIcon
            agent={executor as BaseCodingAgent | null | undefined}
            className={className}
          />
        )}
        editor={{
          value: '',
          onChange: () => {},
        }}
        actions={{
          onSend: () => {},
          onQueue: () => {},
          onCancelQueue: () => {},
          onStop: () => {},
          onPasteFiles: () => {},
        }}
        session={{
          sessions: [],
          selectedSessionId: undefined,
          onSelectSession: () => {},
          isNewSessionMode: false,
          onNewSession: undefined,
        }}
        stats={{
          filesChanged: 0,
          linesAdded: 0,
          linesRemoved: 0,
        }}
        onViewCode={disableViewCode ? undefined : handleViewCode}
      />
    );
  }

  return (
    <SessionChatBox<BaseCodingAgent>
      status={status}
      issueSimpleId={workspaceIssueComments?.issue?.simple_id}
      onViewCode={disableViewCode ? undefined : handleViewCode}
      onOpenWorkspace={
        showOpenWorkspaceButton && workspaceId ? handleOpenWorkspace : undefined
      }
      onScrollToPreviousMessage={onScrollToPreviousMessage}
      userMessageTurns={userMessageTurns}
      onScrollToUserMessage={onScrollToUserMessage}
      getActiveTurnPatchKey={getActiveTurnPatchKey}
      renderEditor={renderEditor}
      repoIds={repoIds}
      tokenUsageInfo={tokenUsageInfo}
      supportsContextUsage={supportsContextUsage}
      formatExecutorLabel={toPrettyCase}
      formatSessionDate={(createdAt) =>
        formatDateShortWithTime(
          createdAt instanceof Date ? createdAt.toISOString() : createdAt
        )
      }
      renderAgentIcon={(executor, className) => (
        <AgentIcon
          agent={executor as BaseCodingAgent | null | undefined}
          className={className}
        />
      )}
      editor={{
        value: editorValue,
        onChange: handleEditorChange,
      }}
      isDraftLoading={isScratchLoading || !hasInitialValue}
      actions={{
        onSend: handleSend,
        onQueue: handleQueueMessage,
        onInterrupt:
          runningAgentId &&
          !isNewSessionMode &&
          executorConfig &&
          !isRestartingForMcp
            ? () => handleSend(undefined, runningAgentId)
            : undefined,
        onCancelQueue: handleCancelQueue,
        onStop: stopExecution,
        onPasteFiles: uploadFiles,
      }}
      session={{
        sessions,
        selectedSessionId: sessionId,
        onSelectSession: onSelectSession ?? (() => {}),
        isNewSessionMode: needsExecutorSelection,
        onNewSession: onStartNewSession,
        onRenameSession: handleRenameSession,
      }}
      toolbarActions={{
        items: toolbarActionItems,
      }}
      onPrCommentClick={
        actionCtx.hasOpenPR ? handleInsertPrComments : undefined
      }
      stats={{
        filesChanged,
        linesAdded,
        linesRemoved,
        hasConflicts,
        conflictedFilesCount,
        onResolveConflicts: handleResolveConflicts,
      }}
      interruptedNotice={
        hasInterruptedLatestProcess && !isAttemptRunning
          ? {
              onResume: handleResumeInterrupted,
              isResuming: isSending,
            }
          : undefined
      }
      serverRecoveryNotice={
        serverRecovery.state
          ? {
              phase: serverRecovery.state.phase,
              server: serverRecovery.state.refusedWorker,
              message: serverRecovery.state.message,
              alternatives: serverRecovery.state.alternatives.map((worker) => ({
                id: worker.id,
                label: worker.hostname,
              })),
              nextCheckAt: serverRecovery.state.nextCheckAt,
              deadline: serverRecovery.state.deadline,
              error: serverRecovery.state.error,
              onMoveTo: (workerNodeId) =>
                void serverRecovery.moveTo(workerNodeId),
              onRetryNow: () => void serverRecovery.retryNow(),
              onDismiss: serverRecovery.dismiss,
            }
          : undefined
      }
      error={serverRecovery.state ? null : sendError}
      agent={effectiveExecutor}
      todos={todos}
      inProgressTodo={inProgressTodo}
      executor={
        needsExecutorSelection
          ? {
              selected: effectiveExecutor,
              options: executorOptions,
              onChange: handleExecutorChange,
            }
          : undefined
      }
      feedbackMode={
        feedbackContext
          ? {
              isActive: isInFeedbackMode,
              onSubmitFeedback: handleSubmitFeedback,
              onCancel: handleCancelFeedback,
              isSubmitting: feedbackContext.isSubmitting,
              error: feedbackContext.error,
              isTimedOut: feedbackContext.isTimedOut,
            }
          : undefined
      }
      approvalMode={
        pendingApproval && !pendingApproval.questions
          ? {
              isActive: true,
              onApprove: handleApprove,
              onRequestChanges: handleRequestChanges,
              onClearContextAndAccept:
                onClearContextAndAcceptPlan && isPlanPresentationPendingApproval
                  ? handleClearContextAndAccept
                  : undefined,
              isSubmitting: isApproving || isDenying,
              isTimedOut: isApprovalTimedOut,
              error: denyError?.message ?? null,
            }
          : undefined
      }
      askQuestionMode={
        pendingApproval?.questions
          ? {
              isActive: true,
              questions: pendingApproval.questions,
              onSubmitAnswers: handleAnswerQuestion,
              isSubmitting: isAnswering,
              isTimedOut: isApprovalTimedOut,
              error: answerError?.message ?? null,
            }
          : undefined
      }
      editMode={{
        isActive: isInEditMode,
        onSubmitEdit: handleSubmitEdit,
        onCancel: handleCancelEdit,
        isSubmitting: editRetryMutation.isPending,
      }}
      reviewComments={
        hasReviewComments && reviewContext
          ? {
              count: reviewContext.comments.length,
              previewMarkdown: reviewMarkdown,
              onClear: reviewContext.clearComments,
            }
          : undefined
      }
      localAttachments={localAttachments}
      dropzone={{ getRootProps, getInputProps, isDragActive }}
      modelSelector={isInterrupting ? undefined : modelSelectorNode}
    />
  );
}
