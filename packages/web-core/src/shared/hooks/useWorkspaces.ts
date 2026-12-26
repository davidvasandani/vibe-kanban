import { useLayoutEffect, useMemo, useRef } from 'react';
import { useQuery } from '@tanstack/react-query';
import { useJsonPatchWsStream } from '@/shared/hooks/useJsonPatchWsStream';
import { workspaceSummaryKeys } from '@/shared/hooks/workspaceSummaryKeys';
import { makeLocalApiRequest } from '@/shared/lib/localApiTransport';
import { useHostId } from '@/shared/providers/HostIdProvider';
import { WorkspaceCreationStatus } from 'shared/types';
import type {
  DiffStats,
  WorkspaceWithStatus,
  WorkspaceSummary,
  WorkspaceSummaryResponse,
  ApiResponse,
  WorkspaceAffinitySummary,
} from 'shared/types';

// UI-specific workspace type for sidebar display
export interface SidebarWorkspace {
  id: string;
  name: string;
  branch: string;
  createdAt: string;
  updatedAt: string;
  description: string;
  filesChanged?: number;
  linesAdded?: number;
  linesRemoved?: number;
  isRunning?: boolean;
  isCreating?: boolean;
  isPinned?: boolean;
  isArchived?: boolean;
  hasPendingApproval?: boolean;
  hasRunningDevServer?: boolean;
  hasRunningPoller?: boolean;
  hasUnseenActivity?: boolean;
  latestProcessCompletedAt?: string;
  latestProcessStatus?:
    | 'running'
    | 'completed'
    | 'failed'
    | 'killed'
    | 'interrupted'
    | 'indeterminate';
  prStatus?: 'open' | 'merged' | 'closed' | 'unknown';
  prNumber?: number;
  prUrl?: string;
  serverAffinity?: WorkspaceAffinitySummary;
}

// Keep the old export name for backwards compatibility
export type Workspace = SidebarWorkspace;

export interface UseWorkspacesResult {
  workspaces: SidebarWorkspace[];
  archivedWorkspaces: SidebarWorkspace[];
  isLoading: boolean;
  isConnected: boolean;
  error: string | null;
}

// State shape from the WebSocket stream
type WorkspacesState = {
  workspaces: Record<string, WorkspaceWithStatus>;
  stats_epoch?: string;
  summary_stats: Record<
    string,
    DiffStats & Pick<WorkspaceSummary, 'stats_revision' | 'stats_stale'>
  >;
};

// Transform WorkspaceWithStatus to SidebarWorkspace, optionally merging summary data
function toSidebarWorkspace(
  ws: WorkspaceWithStatus,
  summary: WorkspaceSummary | undefined,
  pushed: WorkspacesState['summary_stats'][string] | undefined
): SidebarWorkspace {
  const stats = pushed ?? summary;
  return {
    id: ws.id,
    name: ws.name ?? ws.branch, // Use name if available, fallback to branch
    branch: ws.branch,
    createdAt: ws.created_at,
    updatedAt: ws.updated_at,
    description: '',
    filesChanged: stats?.files_changed ?? undefined,
    linesAdded: stats?.lines_added ?? undefined,
    linesRemoved: stats?.lines_removed ?? undefined,
    // Real data from stream
    isRunning: ws.is_running,
    isCreating:
      ws.creation_status === WorkspaceCreationStatus.queued ||
      ws.creation_status === WorkspaceCreationStatus.running,
    isPinned: ws.pinned,
    isArchived: ws.archived,
    // Additional data from summary
    hasPendingApproval: summary?.has_pending_approval,
    hasRunningDevServer: summary?.has_running_dev_server,
    hasRunningPoller: summary?.has_running_poller,
    hasUnseenActivity: summary?.has_unseen_turns,
    latestProcessCompletedAt: summary?.latest_process_completed_at ?? undefined,
    latestProcessStatus: summary?.latest_process_status ?? undefined,
    prStatus: summary?.pr_status ?? undefined,
    prNumber:
      summary?.pr_number != null ? Number(summary.pr_number) : undefined,
    prUrl: summary?.pr_url ?? undefined,
    serverAffinity: summary?.affinity,
  };
}

export const workspaceKeys = {
  all: ['workspaces'] as const,
};

// workspaceSummaryKeys is imported from @/shared/hooks/workspaceSummaryKeys

// React Query joins every poll onto an in-flight fetch, so a request that never
// settles (common on suspended mobile pages) would stall the sidebar metadata
// until reload. The deadline turns it into a failed refresh instead.
export const SUMMARY_REQUEST_TIMEOUT_MS = 20_000;

// A manual controller rather than AbortSignal.any/timeout: older iOS Safari
// lacks `any`, and `timeout` ignores fake timers in tests. `aborted` rejects
// on abort, so the deadline also holds for transports that ignore the signal
// (the remote frontend's WebRTC transport).
function withRequestTimeout(upstream: AbortSignal | undefined, ms: number) {
  const controller = new AbortController();
  let timedOut = false;
  const aborted = new Promise<never>((_resolve, reject) => {
    controller.signal.addEventListener(
      'abort',
      () => reject(controller.signal.reason),
      { once: true }
    );
  });
  // Only observed through Promise.race; never an unhandled rejection.
  aborted.catch(() => {});
  const abortFromUpstream = () => controller.abort(upstream?.reason);
  if (upstream?.aborted) {
    abortFromUpstream();
  } else {
    upstream?.addEventListener('abort', abortFromUpstream, { once: true });
  }
  const timer = setTimeout(() => {
    timedOut = true;
    controller.abort(new DOMException('Request timed out', 'TimeoutError'));
  }, ms);
  return {
    signal: controller.signal,
    aborted,
    timedOut: () => timedOut,
    cleanup: () => {
      clearTimeout(timer);
      upstream?.removeEventListener('abort', abortFromUpstream);
    },
  };
}

// Fetch workspace summaries from the API by archived status
async function fetchWorkspaceSummariesByArchived(
  archived: boolean,
  hostId: string | null,
  requestedEpoch: string | undefined,
  signal: AbortSignal
) {
  const basePath = hostId ? `/api/host/${hostId}` : '/api';
  const request = withRequestTimeout(signal, SUMMARY_REQUEST_TIMEOUT_MS);

  const load = async () => {
    const response = await makeLocalApiRequest(
      `${basePath}/workspaces/summaries`,
      {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ archived }),
        signal: request.signal,
      }
    );

    // Failed refreshes must reject so React Query retains this scope's last
    // successful snapshot instead of replacing sidebar metadata with an empty map.
    if (!response.ok) {
      throw new Error(
        `Failed to fetch workspace summaries (${response.status})`
      );
    }

    const data: ApiResponse<WorkspaceSummaryResponse> = await response.json();
    if (!data.success || !Array.isArray(data.data?.summaries)) {
      throw new Error('Invalid workspace summaries response');
    }

    const map = new Map<string, WorkspaceSummary>();
    for (const summary of data.data.summaries) {
      map.set(summary.workspace_id, summary);
    }
    return { summaries: map, epoch: data.data.stats_epoch, requestedEpoch };
  };

  try {
    return await Promise.race([load(), request.aborted]);
  } catch (error) {
    if (request.timedOut()) {
      throw new Error('Workspace summaries request timed out');
    }
    throw error;
  } finally {
    request.cleanup();
  }
}

const initialData = (): WorkspacesState => ({
  workspaces: {},
  summary_stats: {},
});

function onlyStatsChanged(previous: WorkspacesState, next: WorkspacesState) {
  return (
    previous.workspaces === next.workspaces &&
    previous.stats_epoch === next.stats_epoch
  );
}

function useWorkspaceList(archived: boolean, hostId: string | null) {
  // No limit: keep backfill working when a workspace changes lists.
  const apiBasePath = hostId ? `/api/host/${hostId}` : '/api';
  const endpoint = `${apiBasePath}/workspaces/streams/ws?archived=${archived}`;
  const stream = useJsonPatchWsStream<WorkspacesState>(
    endpoint,
    true,
    initialData,
    { deferWhileHidden: onlyStatsChanged }
  );
  const { data } = stream;
  const epoch = data?.stats_epoch;
  const { data: snapshot } = useQuery({
    queryKey: workspaceSummaryKeys.byArchived(archived, hostId),
    queryFn: ({ signal }) =>
      fetchWorkspaceSummariesByArchived(archived, hostId, epoch, signal),
    enabled: stream.isInitialized,
    staleTime: 1000,
    refetchInterval: 60_000,
    refetchOnWindowFocus: true,
    refetchOnMount: 'always',
  });

  // Stats patches leave the workspace map intact. Keep sorting off that path.
  const rows = data?.workspaces;
  // Keep the last push through a cold reconnect until the new coordinator
  // supplies counts or a successful HTTP snapshot for the same list.
  type Push = WorkspacesState['summary_stats'][string] & { epoch?: string };
  const retained = useRef<{
    endpoint: string;
    stats: Record<string, Push>;
  } | null>(null);
  const stats = useMemo(() => {
    const previous =
      retained.current?.endpoint === endpoint
        ? retained.current.stats
        : undefined;
    const merged: Record<string, Push> = {};
    for (const id of Object.keys(rows ?? {})) {
      const live = data?.summary_stats[id];
      const push = live ? { ...live, epoch } : previous?.[id];
      if (!push) continue;
      // Compare revisions only within a coordinator. Across a restart,
      // prefer the new socket over an old in-flight response. A poll
      // started on this socket can also recover from a legacy rollback.
      const newer =
        !snapshot ||
        (snapshot.epoch === push.epoch
          ? push.stats_revision >
            (snapshot.summaries.get(id)?.stats_revision ?? 0)
          : snapshot.epoch !== epoch && snapshot.requestedEpoch !== epoch);
      if (newer) merged[id] = push;
    }
    return merged;
  }, [data?.summary_stats, rows, endpoint, epoch, snapshot]);
  useLayoutEffect(() => {
    retained.current = { endpoint, stats };
  }, [endpoint, stats]);
  const sorted = useMemo(() => {
    if (!rows) return [];
    return Object.values(rows).sort((a, b) => {
      if (a.pinned !== b.pinned) return a.pinned ? -1 : 1;
      return (
        new Date(b.created_at).getTime() - new Date(a.created_at).getTime()
      );
    });
  }, [rows]);
  const workspaces = useMemo(
    () =>
      sorted.map((ws) =>
        toSidebarWorkspace(ws, snapshot?.summaries.get(ws.id), stats[ws.id])
      ),
    [sorted, snapshot, stats]
  );

  return { ...stream, workspaces };
}

export function useWorkspaces(): UseWorkspacesResult {
  const hostId = useHostId();
  const active = useWorkspaceList(false, hostId);
  const archived = useWorkspaceList(true, hostId);

  return {
    workspaces: active.workspaces,
    archivedWorkspaces: archived.workspaces,
    isLoading: !active.isInitialized || !archived.isInitialized,
    isConnected: active.isConnected && archived.isConnected,
    error: active.error || archived.error,
  };
}
