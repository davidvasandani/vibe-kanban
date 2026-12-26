/* @vitest-environment jsdom */
import React, { act } from 'react';
import { createRoot } from 'react-dom/client';
import { WorkspaceSummary as SidebarRow } from '@vibe/ui/components/WorkspaceSummary';
import {
  QueryClient,
  QueryClientProvider,
  focusManager,
} from '@tanstack/react-query';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import type { WorkspaceSummary, WorkspaceWithStatus } from 'shared/types';
import {
  SUMMARY_REQUEST_TIMEOUT_MS,
  useWorkspaces,
  type UseWorkspacesResult,
} from './useWorkspaces';
import { resetSharedJsonPatchStreamsForTests } from '@/shared/lib/sharedJsonPatchStream';
import { workspaceSummaryKeys } from './workspaceSummaryKeys';

vi.mock('react-i18next', () => ({
  useTranslation: () => ({ t: (key: string) => key }),
}));

const openSocket = vi.hoisted(() => vi.fn());
const request = vi.hoisted(() => vi.fn());
const host = vi.hoisted(() => ({ id: null as string | null }));
vi.mock('@/shared/lib/localApiTransport', () => ({
  makeLocalApiRequest: request,
  openLocalApiWebSocket: openSocket,
}));
vi.mock('@/shared/providers/HostIdProvider', () => ({
  useHostId: () => host.id,
}));
// Exercise the shared socket and JSON Patch reducer with real wire frames.
const sockets = new Map<boolean, WebSocket>();

function message(archived: boolean, frame: unknown) {
  const socket = sockets.get(archived)!;
  socket.onmessage!.call(
    socket,
    new MessageEvent('message', { data: JSON.stringify(frame) })
  );
}

function pushStats(
  archived: boolean,
  revision: number,
  files: number,
  id = 'one'
) {
  act(() =>
    message(archived, {
      JsonPatch: [
        {
          op: 'add',
          path: `/summary_stats/${id}`,
          value: {
            stats_revision: revision,
            stats_stale: false,
            files_changed: files,
            lines_added: files * 10,
            lines_removed: files * 2,
          },
        },
      ],
    })
  );
}

function initialize(archived: boolean, epoch: string | null = 'a') {
  const workspace = {
    id: 'one',
    name: 'Workspace',
    branch: 'branch',
    pinned: true,
    archived,
    is_running: false,
    creation_status: 'ready',
    created_at: '2026-09-16T00:00:00Z',
    updated_at: '2026-09-16T00:00:00Z',
  } as WorkspaceWithStatus;
  message(archived, {
    JsonPatch: [
      { op: 'replace', path: '/workspaces', value: { one: workspace } },
      ...(epoch
        ? [
            { op: 'add', path: '/stats_epoch', value: epoch },
            { op: 'add', path: '/summary_stats', value: {} },
          ]
        : []),
    ],
  });
  message(archived, { Ready: true });
}

globalThis.IS_REACT_ACT_ENVIRONMENT = true;

function summary(overrides: Partial<WorkspaceSummary> = {}): WorkspaceSummary {
  return {
    workspace_id: 'one',
    latest_session_id: 'session',
    has_pending_approval: true,
    stats_stale: false,
    stats_revision: 1,
    files_changed: 3,
    lines_added: 20,
    lines_removed: 4,
    latest_process_completed_at: '2026-09-16T00:00:00Z',
    latest_process_status: 'completed',
    has_running_dev_server: true,
    has_running_poller: true,
    has_unseen_turns: true,
    pr_status: 'open',
    pr_number: 42n,
    pr_url: 'https://example.com/pull/42',
    affinity: {
      kind: 'local',
      placement_state: 'ready',
      worker_node_id: null,
      worker_hostname: null,
      requested_worker_node_id: null,
      requested_worker_hostname: null,
    } as WorkspaceSummary['affinity'],
    ...overrides,
  };
}

function response(summaries: WorkspaceSummary[], epoch: string | null = 'a') {
  return {
    ok: true,
    json: async () => ({
      success: true,
      data: { summaries, stats_epoch: epoch ?? undefined },
    }),
  };
}

let client: QueryClient;
let container: HTMLDivElement;
let root: ReturnType<typeof createRoot>;
let latest: UseWorkspacesResult;
function Probe() {
  latest = useWorkspaces();
  const row = latest.workspaces[0];
  return row ? <SidebarRow {...row} /> : null;
}
async function flush(ms = 10) {
  await act(async () => {
    await vi.advanceTimersByTimeAsync(ms);
  });
}
async function render() {
  await act(async () => {
    root.render(
      <QueryClientProvider client={client}>
        <Probe />
      </QueryClientProvider>
    );
  });
  act(() => {
    initialize(false);
    initialize(true);
  });
  await flush();
}
async function refresh() {
  await act(async () => {
    await client.invalidateQueries({ queryKey: workspaceSummaryKeys.all });
  });
  await flush();
}

beforeEach(() => {
  vi.useFakeTimers();
  openSocket.mockImplementation(async (endpoint: string) => {
    const socket = { close: vi.fn() } as unknown as WebSocket;
    sockets.set(endpoint.endsWith('archived=true'), socket);
    return socket;
  });
  client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  container = document.createElement('div');
  root = createRoot(container);
  request.mockResolvedValue(response([summary()]));
});
afterEach(() => {
  focusManager.setFocused(undefined);
  act(() => root.unmount());
  resetSharedJsonPatchStreamsForTests();
  sockets.clear();
  openSocket.mockReset();
  client.clear();
  request.mockReset();
  host.id = null;
  vi.restoreAllMocks();
  vi.useRealTimers();
});

it('skips count-only renders while hidden and resumes both lists without reconnecting', async () => {
  const visibility = vi.spyOn(document, 'visibilityState', 'get');
  function setVisibility(state: DocumentVisibilityState) {
    visibility.mockReturnValue(state);
    act(() => {
      document.dispatchEvent(new Event('visibilitychange'));
    });
  }
  await render();
  for (const revision of [10, 20]) {
    setVisibility('hidden');
    const before = latest;
    for (let i = 0; i < 10; i++) {
      pushStats(false, revision + i, i + revision);
      pushStats(true, revision + i, i + revision + 1);
    }
    expect(latest).toBe(before);
    setVisibility('visible');
    expect(latest.workspaces[0].filesChanged).toBe(revision + 9);
    expect(latest.archivedWorkspaces[0].filesChanged).toBe(revision + 10);
  }
  pushStats(false, 30, 42);
  expect(latest.workspaces[0].filesChanged).toBe(42);
  expect(openSocket).toHaveBeenCalledTimes(2);
});

it('publishes row changes with current counts even while hidden', async () => {
  vi.spyOn(document, 'visibilityState', 'get').mockReturnValue('hidden');
  await render();
  pushStats(false, 2, 9);
  act(() =>
    message(false, {
      JsonPatch: [
        { op: 'replace', path: '/workspaces/one/name', value: 'Renamed' },
      ],
    })
  );
  expect(latest.workspaces[0]).toMatchObject({
    name: 'Renamed',
    filesChanged: 9,
  });
  pushStats(false, 3, 10);
  act(() => root.render(null));
  const unmounted = latest;
  act(() => {
    document.dispatchEvent(new Event('visibilitychange'));
  });
  expect(latest).toBe(unmounted);
});

it('applies counts to the matching list without a request and polls only at 60s', async () => {
  await render();
  expect(openSocket).toHaveBeenCalledTimes(2);
  pushStats(false, 2, 5);
  pushStats(false, 3, 99, 'another');
  expect(container.textContent).toContain('5+50-10');
  expect(latest.workspaces[0]).toMatchObject({
    filesChanged: 5,
    linesAdded: 50,
    linesRemoved: 10,
    prNumber: 42,
    hasRunningPoller: true,
  });
  expect(latest.archivedWorkspaces[0].filesChanged).toBe(3);
  pushStats(true, 4, 0);
  expect(latest.archivedWorkspaces[0]).toMatchObject({
    filesChanged: 0,
    linesAdded: 0,
    linesRemoved: 0,
  });
  await flush(59_900);
  expect(request).toHaveBeenCalledTimes(2);
  request.mockResolvedValue(
    response([summary({ files_changed: 8, stats_revision: 5 })])
  );
  await flush(200);
  expect(request).toHaveBeenCalledTimes(4);
  expect(latest.workspaces[0].filesChanged).toBe(8);
  expect(latest.archivedWorkspaces[0].filesChanged).toBe(8);
  pushStats(false, 4, 9);
  expect(latest.workspaces[0].filesChanged).toBe(8);
  pushStats(false, 6, 0);
  expect(container.textContent).not.toContain('+20');
  expect(container.textContent).not.toContain('-4');
});

it('renders a push before the initial read settles and keeps it over an older response', async () => {
  let finish!: (value: ReturnType<typeof response>) => void;
  request.mockReturnValue(
    new Promise((resolve) => {
      finish = resolve;
    })
  );
  await render();
  pushStats(false, 2, 6);
  expect(latest.workspaces[0].filesChanged).toBe(6);
  expect(latest.workspaces[0].prNumber).toBeUndefined();
  finish(response([summary({ stats_stale: true })]));
  await flush();
  expect(latest.workspaces[0]).toMatchObject({ filesChanged: 6, prNumber: 42 });
  request.mockRejectedValue(new Error('offline'));
  await refresh();
  expect(latest.workspaces[0].filesChanged).toBe(6);
});

it('keeps a newly archived row’s counts even if another row has a newer revision', async () => {
  request.mockResolvedValue(
    response([summary({ workspace_id: 'other', stats_revision: 10 })])
  );
  await render();
  pushStats(true, 9, 4);
  expect(latest.archivedWorkspaces[0].filesChanged).toBe(4);
  request.mockResolvedValue(
    response([
      summary({
        stats_revision: 10,
        files_changed: null,
        lines_added: null,
        lines_removed: null,
      }),
    ])
  );
  await refresh();
  expect(latest.archivedWorkspaces[0].filesChanged).toBeUndefined();
});

it('repairs a missed push when the poll reads a newer row after starting', async () => {
  await render();
  let finish!: (value: ReturnType<typeof response>) => void;
  request.mockReturnValue(
    new Promise((resolve) => {
      finish = resolve;
    })
  );
  await flush(60_000);
  pushStats(false, 11, 5);
  expect(latest.workspaces[0].filesChanged).toBe(5);
  finish(response([summary({ stats_revision: 12, files_changed: 8 })]));
  await flush();
  expect(latest.workspaces[0].filesChanged).toBe(8);
});

it('preserves a push across a cold reconnect until a newer snapshot clears it', async () => {
  await render();
  pushStats(false, 2, 5);
  act(() => initialize(false, 'b'));
  expect(latest.workspaces[0].filesChanged).toBe(5);
  request.mockRejectedValue(new Error('offline'));
  await refresh();
  expect(latest.workspaces[0].filesChanged).toBe(5);
  request.mockResolvedValue(
    response(
      [
        summary({
          stats_revision: 0,
          files_changed: null,
          lines_added: null,
          lines_removed: null,
        }),
      ],
      'b'
    )
  );
  await refresh();
  expect(latest.workspaces[0].filesChanged).toBeUndefined();
});

it('accepts a restarted coordinator’s low revision over a delayed old response', async () => {
  await render();
  pushStats(false, 100, 5);
  let finish!: (value: ReturnType<typeof response>) => void;
  request.mockReturnValue(
    new Promise((resolve) => {
      finish = resolve;
    })
  );
  await flush(60_000);
  act(() => initialize(false, 'b'));
  pushStats(false, 1, 7);
  expect(latest.workspaces[0].filesChanged).toBe(7);
  finish(response([summary({ stats_revision: 101 })]));
  await flush();
  expect(latest.workspaces[0].filesChanged).toBe(7);
  request.mockResolvedValue(response([summary({ stats_revision: 2 })], 'b'));
  await refresh();
  expect(latest.workspaces[0].filesChanged).toBe(3);
});

it('returns to HTTP counts after a rollback to an unversioned server', async () => {
  await render();
  pushStats(false, 100, 5);
  act(() => initialize(false, null));
  request.mockResolvedValue(
    response([summary({ stats_revision: undefined })], null)
  );
  await refresh();
  expect(latest.workspaces[0].filesChanged).toBe(3);
});

const failures = [
  ['HTTP', () => Promise.resolve({ ok: false, status: 503 })],
  ['network', () => Promise.reject(new Error('offline'))],
  [
    'API',
    () => Promise.resolve({ ok: true, json: async () => ({ success: false }) }),
  ],
  [
    'missing data',
    () => Promise.resolve({ ok: true, json: async () => ({ success: true }) }),
  ],
  [
    'invalid collection',
    () =>
      Promise.resolve({
        ok: true,
        json: async () => ({ success: true, data: { summaries: {} } }),
      }),
  ],
  [
    'invalid JSON',
    () =>
      Promise.resolve({
        ok: true,
        json: async () => {
          throw new SyntaxError('invalid JSON');
        },
      }),
  ],
] as const;

it.each(failures)(
  'retains active and archived metadata on %s failure and recovers on polling',
  async (_kind, fail) => {
    await render();
    const before = latest;
    expect(before.workspaces[0].prNumber).toBe(42);
    request.mockImplementation(fail);
    await refresh();
    expect(latest.workspaces).toEqual(before.workspaces);
    expect(latest.archivedWorkspaces).toEqual(before.archivedWorkspaces);
    for (const archived of [false, true]) {
      expect(
        client.getQueryState(workspaceSummaryKeys.byArchived(archived, null))
          ?.status
      ).toBe('error');
    }
    request.mockResolvedValue(
      response([summary({ files_changed: 7, pr_status: 'merged' })])
    );
    await flush(60_000);
    expect(latest.workspaces[0]).toMatchObject({
      filesChanged: 7,
      prStatus: 'merged',
    });
    expect(latest.archivedWorkspaces[0].filesChanged).toBe(7);
  }
);

it('accepts explicit clears and successful empty snapshots', async () => {
  await render();
  request.mockResolvedValue(
    response([
      summary({
        files_changed: 0,
        lines_added: 0,
        lines_removed: 0,
        has_pending_approval: false,
        has_running_dev_server: false,
        has_running_poller: false,
        has_unseen_turns: false,
        latest_process_completed_at: undefined,
        latest_process_status: null,
        pr_status: null,
        pr_number: null,
        pr_url: null,
      }),
    ])
  );
  await refresh();
  expect(latest.workspaces[0]).toMatchObject({
    filesChanged: 0,
    hasPendingApproval: false,
    hasRunningPoller: false,
    hasUnseenActivity: false,
    prStatus: undefined,
    prNumber: undefined,
  });
  // A complete snapshot with no entry for this workspace removes enrichment.
  request.mockResolvedValue(response([summary({ workspace_id: 'another' })]));
  await refresh();
  expect(latest.workspaces[0].filesChanged).toBeUndefined();
  request.mockResolvedValue(response([]));
  await refresh();
  expect(latest.workspaces[0]).toMatchObject({
    name: 'Workspace',
    isPinned: true,
    isRunning: false,
    filesChanged: undefined,
  });
  expect(latest.archivedWorkspaces[0].prNumber).toBeUndefined();
  expect(
    client.getQueryState(workspaceSummaryKeys.byArchived(false, null))?.status
  ).toBe('success');
});

it('keeps active and archived query outcomes independent', async () => {
  await render();
  request.mockImplementation(async (_url: string, init: RequestInit) => {
    if (JSON.parse(init.body as string).archived)
      throw new Error('archive unavailable');
    return response([summary({ files_changed: 9 })]);
  });
  await refresh();
  expect(latest.workspaces[0].filesChanged).toBe(9);
  expect(latest.archivedWorkspaces[0].filesChanged).toBe(3);
});

it('keeps initial failures retryable without inventing metadata', async () => {
  request.mockRejectedValue(new Error('offline'));
  await render();
  expect(latest.workspaces[0].filesChanged).toBeUndefined();
  expect(
    client.getQueryState(workspaceSummaryKeys.byArchived(false, null))?.status
  ).toBe('error');
  request.mockResolvedValue(response([summary()]));
  await flush(60_000);
  expect(latest.workspaces[0].filesChanged).toBe(3);
});

it('isolates host switches and late responses even when workspace IDs match', async () => {
  await render();
  let finishOldHost!: (value: ReturnType<typeof response>) => void;
  const pending = new Promise<ReturnType<typeof response>>((resolve) => {
    finishOldHost = resolve;
  });
  request.mockReturnValue(pending);
  const oldRefresh = client.invalidateQueries({
    queryKey: workspaceSummaryKeys.all,
  });
  await flush();
  pushStats(false, 3, 5);
  host.id = 'second-host';
  request.mockRejectedValue(new Error('new host unavailable'));
  await render();
  expect(latest.workspaces[0].prNumber).toBeUndefined();
  expect(latest.archivedWorkspaces[0].prNumber).toBeUndefined();
  await act(async () => {
    finishOldHost(response([summary({ files_changed: 99 })]));
    await oldRefresh;
  });
  await flush();
  expect(latest.workspaces[0].filesChanged).toBeUndefined();
  request.mockResolvedValue(response([summary({ files_changed: 8 })]));
  await flush(60_000);
  expect(latest.workspaces[0].filesChanged).toBe(8);
  expect(request).toHaveBeenCalledWith(
    '/api/host/second-host/workspaces/summaries',
    expect.anything()
  );
});

// Models a request that never settles on its own (a suspended mobile page):
// it only ends when its signal aborts.
function hangUntilAborted(signals: AbortSignal[]) {
  return (_url: string, init: RequestInit) =>
    new Promise((_resolve, reject) => {
      const signal = init.signal!;
      signals.push(signal);
      signal.addEventListener('abort', () => reject(signal.reason));
    });
}

it('aborts a summaries request that never settles and recovers on the next poll', async () => {
  await render();
  const before = latest;
  const signals: AbortSignal[] = [];
  request.mockImplementation(hangUntilAborted(signals));

  await flush(60_000);
  expect(signals).toHaveLength(2);
  // The deadline expires well before the next fallback poll.
  await flush(SUMMARY_REQUEST_TIMEOUT_MS - 1000);
  expect(signals).toHaveLength(2);
  expect(signals.every((signal) => signal.aborted)).toBe(false);

  await flush(1000);
  expect(signals.every((signal) => signal.aborted)).toBe(true);
  const state = client.getQueryState(
    workspaceSummaryKeys.byArchived(false, null)
  );
  expect(state?.status).toBe('error');
  expect((state?.error as Error).message).toBe(
    'Workspace summaries request timed out'
  );
  expect(latest.workspaces).toEqual(before.workspaces);

  request.mockResolvedValue(response([summary({ files_changed: 11 })]));
  await flush(60_000);
  expect(latest.workspaces[0].filesChanged).toBe(11);
  expect(latest.archivedWorkspaces[0].filesChanged).toBe(11);
});

it('forwards query cancellation to the in-flight summaries request', async () => {
  await render();
  const signals: AbortSignal[] = [];
  request.mockImplementation(hangUntilAborted(signals));
  await flush(60_000);
  expect(signals).toHaveLength(2);

  await act(async () => {
    await client.cancelQueries({ queryKey: workspaceSummaryKeys.all });
  });
  expect(signals.every((signal) => signal.aborted)).toBe(true);
  expect(latest.workspaces[0].filesChanged).toBe(3);
});

it('refetches summaries when the page becomes visible again', async () => {
  await render();
  await flush(2000);
  request.mockClear();
  request.mockResolvedValue(response([summary({ files_changed: 12 })]));

  act(() => focusManager.setFocused(false));
  act(() => focusManager.setFocused(true));
  await flush();

  expect(request).toHaveBeenCalledTimes(2);
  expect(latest.workspaces[0].filesChanged).toBe(12);
});

it('enforces the deadline even when the transport ignores the abort signal', async () => {
  await render();
  const before = latest;
  // The remote WebRTC transport does not forward `signal`.
  request.mockImplementation(() => new Promise(() => {}));

  await flush(60_000 + SUMMARY_REQUEST_TIMEOUT_MS);
  const state = client.getQueryState(
    workspaceSummaryKeys.byArchived(false, null)
  );
  expect(state?.status).toBe('error');
  expect((state?.error as Error).message).toBe(
    'Workspace summaries request timed out'
  );
  expect(latest.workspaces).toEqual(before.workspaces);

  request.mockResolvedValue(response([summary({ files_changed: 13 })]));
  await flush(60_000);
  expect(latest.workspaces[0].filesChanged).toBe(13);
});
