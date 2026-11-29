import { FORCE_REFRESH_EVENT } from '@/shared/actions/forceRefreshAction';
import { useEffect, useRef } from 'react';
import { toast } from 'sonner';
import { useAppRuntime } from '@/shared/hooks/useAppRuntime';
import { ApiError, reportForceRefresh } from '@/shared/lib/api';

import type { ForceRefreshIncident as RefreshIncident } from 'shared/types';
export function refreshView(
  path: string
): Pick<RefreshIncident, 'view' | 'context_id'> {
  const parts = path.split('/');
  for (const [segment, view] of [
    ['workspaces', 'workspace'],
    ['issues', 'issue'],
    ['settings', 'settings'],
    ['projects', 'project'],
  ] as const) {
    const index = parts.indexOf(segment);
    if (index < 0) continue;
    const next = parts[index + 1] ?? '';
    return {
      view,
      context_id: /^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/i.test(next)
        ? next
        : null,
    };
  }
  return { view: 'other', context_id: null };
}

// getRandomValues also works on self-hosted HTTP origins without randomUUID.
function incidentId() {
  if (typeof crypto.randomUUID === 'function') return crypto.randomUUID();
  const bytes = crypto.getRandomValues(new Uint8Array(16));
  bytes[6] = (bytes[6] & 15) | 64;
  bytes[8] = (bytes[8] & 63) | 128;
  const hex = Array.from(bytes, (n) => n.toString(16).padStart(2, '0')).join(
    ''
  );
  return [
    hex.slice(0, 8),
    hex.slice(8, 12),
    hex.slice(12, 16),
    hex.slice(16, 20),
    hex.slice(20),
  ].join('-');
}

const marker = '_vk_force_refresh';
let pendingReload: URL | undefined;
const delivering = new Set<string>();
const week = 7 * 24 * 60 * 60 * 1000;

export function useForceRefresh(
  userId: string | null | undefined,
  serverConnected: boolean,
  version: string | null
) {
  const runtime = useAppRuntime();
  const observations = useRef({ serverConnected, version });
  observations.current = { serverConnected, version };
  useEffect(() => {
    if (runtime === 'local')
      return installForceRefresh(userId, () => observations.current);
  }, [runtime, userId]);
}

export function installForceRefresh(
  userId: string | null | undefined,
  observe: () => { serverConnected: boolean; version: string | null },
  navigate: (url: URL) => void = (url) => location.replace(url)
) {
  const pendingLogin = 'vk.forceRefresh.pendingLogin.';
  const prefix =
    userId === undefined
      ? pendingLogin
      : 'vk.forceRefresh.' + (userId ?? 'anonymous') + '.';
  const storage = () => (userId === undefined ? sessionStorage : localStorage);
  let navigating = false;
  let probing = false;
  let reloadRetry: number | undefined;
  let retry: number | undefined;
  let disposed = false;

  function keys() {
    return Object.keys(storage())
      .filter((key) => key.startsWith(prefix))
      .sort();
  }

  function scheduleRetry() {
    if (disposed || retry !== undefined) return;
    retry = window.setTimeout(() => {
      retry = undefined;
      void drain();
    }, 60_000);
  }

  async function drain() {
    if (disposed || userId === undefined || !navigator.onLine) return;
    try {
      // Incidents captured before auth loaded are held only in the initiating tab.
      for (const key of Object.keys(sessionStorage).filter((key) =>
        key.startsWith(pendingLogin)
      )) {
        const raw = sessionStorage.getItem(key);
        if (raw)
          storage().setItem(prefix + key.slice(pendingLogin.length), raw);
        sessionStorage.removeItem(key);
      }
      for (const key of keys()) {
        if (disposed) return;
        if (delivering.has(key)) {
          scheduleRetry();
          continue;
        }
        const raw = storage().getItem(key);
        if (!raw) continue;
        let entry: {
          incident: RefreshIncident;
          attempts: number;
          retryAfter?: number;
        };
        try {
          entry = JSON.parse(raw);
          if (
            !entry?.incident?.id ||
            !Number.isFinite(Date.parse(entry.incident.captured_at)) ||
            !Number.isInteger(entry.attempts)
          ) {
            throw new Error('Invalid stored incident');
          }
        } catch {
          storage().removeItem(key);
          toast.warning('A damaged refresh report could not be delivered.');
          continue;
        }
        if (
          Date.now() - Date.parse(entry.incident.captured_at) > week ||
          entry.attempts >= 5
        ) {
          storage().removeItem(key);
          toast.error(
            'The refresh investigation could not be reported. Check VK connectivity and remediation settings.'
          );
          continue;
        }
        if (entry.retryAfter && Date.now() < entry.retryAfter) {
          scheduleRetry();
          continue;
        }
        delivering.add(key);
        try {
          storage().setItem(
            key,
            JSON.stringify({ ...entry, attempts: entry.attempts + 1 })
          );
          const receipt = await reportForceRefresh(entry.incident);
          storage().removeItem(key);
          if (receipt.workspace_linked)
            toast.success('Refresh investigation queued on ' + receipt.issue);
          else
            toast.warning(
              'Refresh issue ' +
                receipt.issue +
                ' exists. Check its investigation workspace.'
            );
        } catch (error) {
          if (
            error instanceof ApiError &&
            [400, 403, 409, 413, 422].includes(error.statusCode ?? 0)
          ) {
            storage().removeItem(key);
            toast.error(
              'Refresh report was declined. Check access and the VK maintenance project and repository settings.'
            );
            continue;
          }
          toast.warning(
            'Refresh report pending. Check connectivity and the maintenance project and repository in remediation settings.'
          );
          if (error instanceof ApiError && error.statusCode === 429) {
            storage().setItem(
              key,
              JSON.stringify({
                ...entry,
                retryAfter: Date.now() + 60 * 60 * 1000,
              })
            );
          }
          scheduleRetry();
        } finally {
          delivering.delete(key);
        }
      }
    } catch {
      toast.warning('The browser could not read the pending refresh report.');
    }
  }

  function activate() {
    if (navigating || pendingReload) return;
    const id = incidentId();
    const { serverConnected, version } = observe();
    const incident: RefreshIncident = {
      id,
      captured_at: new Date().toISOString(),
      ...refreshView(location.pathname),
      online: navigator.onLine,
      server_connected: serverConnected,
      build: version && /^[a-f0-9]{7,40}$/i.test(version) ? version : null,
      local_offset_minutes: new Date().getTimezoneOffset(),
      mobile: matchMedia('(max-width: 768px)').matches,
      standalone: matchMedia('(display-mode: standalone)').matches,
      uptime_seconds: Math.floor(performance.now() / 1000),
    };
    try {
      const pending = keys();
      storage().setItem(
        prefix + incident.captured_at + '.' + id,
        JSON.stringify({ incident, attempts: 0 })
      );
      if (pending.length >= 20) {
        storage().removeItem(pending[0]);
        toast.warning('The oldest pending refresh report expired.');
      }
    } catch {
      // If storage is unavailable give the keepalive request a chance to finish.
      void reportForceRefresh(incident).catch(() =>
        toast.error('Refresh report could not be saved.')
      );
    }
    const url = new URL(location.href);
    url.searchParams.set(marker, id);
    pendingReload = url;
    void reconnect();
  }

  async function reconnect() {
    if (!pendingReload || probing || disposed) return;
    window.clearTimeout(reloadRetry);
    const url = pendingReload;
    probing = true;
    try {
      if (navigator.onLine) {
        const response = await fetch('/api/health', {
          cache: 'no-store',
          redirect: 'error',
          signal: AbortSignal.timeout(5_000),
        });
        if (response.ok && (await response.json()).data === 'OK' && !disposed) {
          pendingReload = undefined;
          navigating = true;
          navigate(url);
          return;
        }
      }
    } catch {
      // Keep the loaded shell when the VK server or proxy is unavailable.
    } finally {
      probing = false;
    }
    if (disposed) return;
    if (reloadRetry === undefined) {
      toast.info('Refresh queued. This view will reload when VK is reachable.');
    }
    reloadRetry = window.setTimeout(reconnect, 5_000);
  }
  const url = new URL(location.href);
  if (url.searchParams.has(marker)) {
    url.searchParams.delete(marker);
    history.replaceState(history.state, '', url);
  }
  void reconnect();
  void drain();
  window.addEventListener('online', reconnect);
  window.addEventListener(FORCE_REFRESH_EVENT, activate);
  window.addEventListener('online', drain);
  return () => {
    disposed = true;
    window.clearTimeout(retry);
    window.clearTimeout(reloadRetry);
    window.removeEventListener('online', reconnect);
    window.removeEventListener('online', drain);
    window.removeEventListener(FORCE_REFRESH_EVENT, activate);
  };
}
