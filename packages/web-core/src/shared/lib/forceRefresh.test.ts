// @vitest-environment jsdom
import { forceRefreshAction } from '@/shared/actions/forceRefreshAction';
import type { ActionVisibilityContext } from '@/shared/types/actions';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { installForceRefresh, refreshView } from './forceRefresh';
import { reportForceRefresh } from '@/shared/lib/api';

vi.mock('@/shared/lib/api', () => ({
  ApiError: class extends Error {},
  reportForceRefresh: vi.fn(),
}));
vi.mock('sonner', () => ({
  toast: { info: vi.fn(), error: vi.fn(), warning: vi.fn(), success: vi.fn() },
}));
const observe = () => ({ serverConnected: false, version: 'ac1841d2' });
const activate = forceRefreshAction.execute;
let cleanup: (() => void) | undefined;

beforeEach(() => {
  vi.stubGlobal(
    'fetch',
    vi.fn().mockResolvedValue(new Response(JSON.stringify({ data: 'OK' })))
  );
  vi.stubGlobal('matchMedia', () => ({ matches: false }));
  localStorage.clear();
  sessionStorage.clear();
  history.replaceState({}, '', '/projects/board?filter=private#here');
  vi.mocked(reportForceRefresh)
    .mockReset()
    .mockResolvedValue({ issue: 'VK-1', workspace_linked: true });
});
afterEach(() => {
  cleanup?.();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

describe('manual force refresh', () => {
  it('exposes the searchable action only in self-hosted VK', () => {
    const visibility = (appRuntime: 'local' | 'remote') =>
      forceRefreshAction.isVisible({ appRuntime } as ActionVisibilityContext);
    expect(visibility('local')).toBe(true);
    expect(visibility('remote')).toBe(false);
    expect(forceRefreshAction.label).toBe('Force Refresh');
    expect(forceRefreshAction.keywords).toContain('reload');
  });
  it('preserves the current URL and delivers a single redacted incident after navigation', async () => {
    const navigate = vi.fn();
    cleanup = installForceRefresh('owner', observe, navigate);
    activate();
    activate();
    await vi.waitFor(() => expect(navigate).toHaveBeenCalledTimes(1));
    const url = navigate.mock.calls[0][0] as URL;
    expect(url.pathname + url.searchParams.get('filter') + url.hash).toBe(
      '/projects/boardprivate#here'
    );
    const id = url.searchParams.get('_vk_force_refresh');
    expect(id).toBeTruthy();
    expect(localStorage.length).toBe(1);
    cleanup();
    history.replaceState({}, '', url);
    cleanup = installForceRefresh('owner', observe, navigate);
    await vi.waitFor(() => expect(localStorage.length).toBe(0));
    expect(reportForceRefresh).toHaveBeenCalledWith(
      expect.objectContaining({
        id,
        view: 'project',
        context_id: null,
        server_connected: false,
      })
    );
    expect(
      JSON.stringify(vi.mocked(reportForceRefresh).mock.calls)
    ).not.toContain('private');
    expect(location.search).toBe('?filter=private');
  });
  it('keeps the current offline shell until reconnect', async () => {
    const online = vi.spyOn(navigator, 'onLine', 'get').mockReturnValue(false);
    const navigate = vi.fn();
    cleanup = installForceRefresh('owner', observe, navigate);
    activate();
    expect(localStorage.length).toBe(1);
    expect(navigate).not.toHaveBeenCalled();
    online.mockReturnValue(true);
    window.dispatchEvent(new Event('online'));
    await vi.waitFor(() => expect(navigate).toHaveBeenCalledTimes(1));
  });
  it('keeps the shell when the device is online but VK is unavailable', async () => {
    const probe = vi.mocked(fetch);
    probe.mockRejectedValueOnce(new Error('proxy unreachable'));
    const navigate = vi.fn();
    cleanup = installForceRefresh('owner', observe, navigate);
    activate();
    await Promise.resolve();
    expect(navigate).not.toHaveBeenCalled();
    const key = localStorage.key(0)!;
    const { incident } = JSON.parse(localStorage.getItem(key)!);
    window.dispatchEvent(new Event('online'));
    await vi.waitFor(() => expect(navigate).toHaveBeenCalledTimes(1));
    expect(
      navigate.mock.calls[0][0].searchParams.get('_vk_force_refresh')
    ).toBe(incident.id);
  });

  it('retries the saved UUID after a failed request and skips damaged entries', async () => {
    const navigate = vi.fn();
    cleanup = installForceRefresh('owner', observe, navigate);
    activate();
    await vi.waitFor(() => expect(navigate).toHaveBeenCalledTimes(1));
    cleanup();
    localStorage.setItem('vk.forceRefresh.owner.0', '{');
    vi.mocked(reportForceRefresh).mockRejectedValueOnce(new Error('offline'));
    cleanup = installForceRefresh('owner', observe, navigate);
    await vi.waitFor(() => expect(reportForceRefresh).toHaveBeenCalledTimes(1));
    expect(localStorage.length).toBe(1);
    const original = vi.mocked(reportForceRefresh).mock.calls[0][0];
    cleanup();
    cleanup = installForceRefresh('owner', observe, navigate);
    await vi.waitFor(() => expect(localStorage.length).toBe(0));
    expect(reportForceRefresh).toHaveBeenLastCalledWith(original);
  });

  it('delivers an incident captured while auth was loading after identity resolves', async () => {
    const navigate = vi.fn();
    cleanup = installForceRefresh(undefined, observe, navigate);
    activate();
    expect(sessionStorage.length).toBe(1);
    await vi.waitFor(() => expect(navigate).toHaveBeenCalledTimes(1));
    cleanup();
    cleanup = installForceRefresh('owner', observe, vi.fn());
    await vi.waitFor(() => expect(reportForceRefresh).toHaveBeenCalledTimes(1));
    expect(sessionStorage.length).toBe(0);
  });

  it('reads only route categories and UUIDs', () => {
    expect(refreshView('/projects/secret/issues/arbitrary-text')).toEqual({
      view: 'issue',
      context_id: null,
    });
    const id = crypto.randomUUID();
    expect(
      refreshView('/hosts/host/projects/board/issues/issue/workspaces/' + id)
    ).toEqual({ view: 'workspace', context_id: id });
    expect(refreshView('/workspaces/' + id)).toEqual({
      view: 'workspace',
      context_id: id,
    });
  });
});
