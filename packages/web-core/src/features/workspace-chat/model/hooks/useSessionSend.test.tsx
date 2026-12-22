/* @vitest-environment jsdom */
import React, { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { ExecutionProcess, ExecutorConfig, Session } from 'shared/types';
import { useSessionMessageEditor } from './useSessionMessageEditor';
import { useSessionSend } from './useSessionSend';

globalThis.IS_REACT_ACT_ENVIRONMENT = true;

const mocks = vi.hoisted(() => ({
  updateScratch: vi.fn(),
  followUp: vi.fn(),
  interrupt: vi.fn(),
  createSession: vi.fn(),
  invalidateQueries: vi.fn(),
}));

vi.mock('@/shared/hooks/useAppRuntime', () => ({
  useAppRuntime: () => 'local',
}));
vi.mock('@/shared/providers/HostIdProvider', () => ({ useHostId: () => null }));
vi.mock('@/shared/lib/sharedJsonPatchStream', () => ({
  invalidateSharedJsonPatchStream: vi.fn(),
}));
vi.mock('@/shared/hooks/useScratch', () => ({
  useScratch: () => ({
    scratch: null,
    updateScratch: mocks.updateScratch,
    isLoading: false,
  }),
}));

vi.mock('@tanstack/react-query', () => ({
  useQueryClient: () => ({ invalidateQueries: mocks.invalidateQueries }),
}));

vi.mock('@/shared/lib/api', () => ({
  sessionsApi: { followUp: mocks.followUp, interrupt: mocks.interrupt },
}));

vi.mock('./useCreateSession', () => ({
  useCreateSession: () => ({
    mutateAsync: mocks.createSession,
    isPending: false,
  }),
}));

const executorConfig = {} as ExecutorConfig;
const acceptedProcess = {
  id: 'process',
  session_id: 'session',
} as ExecutionProcess;

type SendHook = ReturnType<typeof useSessionSend>;
let sendHook: SendHook;

function Harness(props: Parameters<typeof useSessionSend>[0]) {
  sendHook = useSessionSend(props);
  return null;
}

describe('useSessionSend', () => {
  let container: HTMLDivElement;
  let root: Root;

  beforeEach(() => {
    mocks.followUp.mockReset();
    mocks.interrupt.mockReset();
    mocks.createSession.mockReset();
    mocks.invalidateQueries.mockReset();
    container = document.createElement('div');
    document.body.appendChild(container);
    root = createRoot(container);
  });

  afterEach(() => {
    act(() => root.unmount());
    container.remove();
  });

  it('reconciles the process returned by a successful follow-up', async () => {
    mocks.followUp.mockResolvedValue(acceptedProcess);
    const onFollowUpAccepted = vi.fn();
    act(() =>
      root.render(
        <Harness
          sessionId="session"
          workspaceId="workspace"
          isNewSessionMode={false}
          executorConfig={executorConfig}
          onFollowUpAccepted={onFollowUpAccepted}
        />
      )
    );

    let success = false;
    await act(async () => {
      success = await sendHook.send(' hello ');
    });

    expect(success).toBe(true);
    expect(mocks.followUp).toHaveBeenCalledWith(
      'session',
      expect.objectContaining({ prompt: 'hello' })
    );
    expect(onFollowUpAccepted).toHaveBeenCalledOnce();
    expect(onFollowUpAccepted).toHaveBeenCalledWith(acceptedProcess);
  });

  it('interrupts the selected process once and reconciles the new turn', async () => {
    mocks.interrupt.mockResolvedValue(acceptedProcess);
    const onFollowUpAccepted = vi.fn();
    act(() =>
      root.render(
        <Harness
          sessionId="session"
          workspaceId="workspace"
          isNewSessionMode={false}
          executorConfig={executorConfig}
          onFollowUpAccepted={onFollowUpAccepted}
        />
      )
    );

    await act(async () => {
      const first = sendHook.send(' correction ', 'current');
      expect(await sendHook.send(' correction ', 'current')).toBe(false);
      expect(await first).toBe(true);
    });
    expect(mocks.interrupt).toHaveBeenCalledOnce();
    expect(mocks.interrupt).toHaveBeenCalledWith('session', 'current', {
      draft: null,
      prompt: 'correction',
      executor_config: executorConfig,
      retry_process_id: null,
      force_when_dirty: null,
      perform_git_reset: null,
    });
    expect(mocks.followUp).not.toHaveBeenCalled();
    expect(onFollowUpAccepted).toHaveBeenCalledWith(acceptedProcess);
  });

  it('saves before stopping and isolates pending work and errors across sessions', async () => {
    let saved!: () => void;
    const beforeInterrupt = () =>
      new Promise<{ serverDraft: null }>((resolve) => {
        saved = () => resolve({ serverDraft: null });
      });
    const select = (id: string) =>
      act(() =>
        root.render(
          <Harness
            key={id}
            sessionId={id}
            workspaceId="workspace"
            isNewSessionMode={false}
            executorConfig={executorConfig}
            beforeInterrupt={beforeInterrupt}
          />
        )
      );
    mocks.interrupt.mockRejectedValue(new Error('stop refused'));
    select('first');
    let result!: Promise<boolean>;
    act(() => {
      result = sendHook.send('correction', 'active');
    });
    expect(sendHook.isInterrupting).toBe(true);
    expect(mocks.interrupt).not.toHaveBeenCalled();
    select('second');
    expect(sendHook.isSending).toBe(false);
    select('first');
    expect(sendHook.isInterrupting).toBe(true);
    expect(await sendHook.send('duplicate', 'active')).toBe(false);
    select('second');
    await act(async () => {
      saved();
      expect(await result).toBe(false);
    });
    expect(mocks.interrupt).toHaveBeenCalledWith(
      'first',
      'active',
      expect.anything()
    );
    expect(sendHook.error).toBeNull();
    select('first');
    expect(sendHook.isSending).toBe(false);
    expect(sendHook.error).toContain('stop refused');
  });

  it('protects the saved correction from preset changes after remounting', async () => {
    let editor!: ReturnType<typeof useSessionMessageEditor>;
    function Composer({ id }: { id: string }) {
      editor = useSessionMessageEditor({ scratchId: id });
      return (
        <Harness
          sessionId={id}
          workspaceId="workspace"
          isNewSessionMode={false}
          executorConfig={executorConfig}
        />
      );
    }
    const select = (id: string) =>
      act(() => root.render(<Composer key={id} id={id} />));
    let finish!: () => void;
    mocks.interrupt.mockReturnValue(
      new Promise((resolve) => {
        finish = () => resolve(acceptedProcess);
      })
    );
    select('pending');
    let sent!: Promise<boolean>;
    act(() => {
      sent = sendHook.send('correction', 'active');
    });
    select('other');
    select('pending');
    expect(editor.hasInitialValue).toBe(false);
    await act(async () => {
      await editor.saveToScratch(editor.localMessage, executorConfig);
    });
    expect(mocks.updateScratch).not.toHaveBeenCalled();
    await act(async () => {
      finish();
      expect(await sent).toBe(true);
    });
    expect(editor.hasInitialValue).toBe(true);
  });

  it('blocks an interrupt while a remounted session is still queueing', async () => {
    const select = (id: string) =>
      act(() =>
        root.render(
          <Harness
            key={id}
            sessionId={id}
            isNewSessionMode={false}
            workspaceId="workspace"
            executorConfig={executorConfig}
          />
        )
      );
    let finish!: () => void;
    const saving = new Promise<void>((resolve) => {
      finish = resolve;
    });
    select('origin');
    let queued!: Promise<boolean>;
    act(() => {
      queued = sendHook.submitQueue(() => saving);
    });
    select('other');
    expect(sendHook.isPreparingQueue).toBe(false);
    select('origin');
    expect(sendHook.isPreparingQueue).toBe(true);
    expect(await sendHook.send('duplicate', 'active')).toBe(false);
    expect(mocks.interrupt).not.toHaveBeenCalled();
    await act(async () => {
      finish();
      expect(await queued).toBe(true);
    });
    expect(sendHook.isPreparingQueue).toBe(false);
  });

  it('does not cancel when saving the correction fails', async () => {
    act(() =>
      root.render(
        <Harness
          sessionId="session"
          isNewSessionMode={false}
          workspaceId="workspace"
          executorConfig={executorConfig}
          beforeInterrupt={async () => {
            throw new Error('draft storage unavailable');
          }}
        />
      )
    );
    await act(async () => {
      expect(await sendHook.send('correction', 'active')).toBe(false);
    });
    expect(sendHook.error).toContain('draft storage unavailable');
    expect(mocks.interrupt).not.toHaveBeenCalled();
    expect(mocks.followUp).not.toHaveBeenCalled();
  });

  it('keeps failed interrupts out of automatic resend recovery', async () => {
    const onFollowUpFailed = vi.fn();
    mocks.interrupt.mockRejectedValue(new Error('turn changed'));
    act(() =>
      root.render(
        <Harness
          sessionId="session"
          workspaceId="workspace"
          isNewSessionMode={false}
          executorConfig={executorConfig}
          onFollowUpFailed={onFollowUpFailed}
        />
      )
    );
    await act(async () => {
      expect(await sendHook.send('correction', 'current')).toBe(false);
    });
    expect(sendHook.error).toContain('turn changed');
    expect(sendHook.isSending).toBe(false);
    expect(onFollowUpFailed).not.toHaveBeenCalled();
    expect(mocks.followUp).not.toHaveBeenCalled();
  });

  it('accepts a queued follow-up without inventing an execution', async () => {
    mocks.followUp.mockResolvedValue(null);
    const onFollowUpAccepted = vi.fn();
    act(() =>
      root.render(
        <Harness
          sessionId="session"
          workspaceId="workspace"
          isNewSessionMode={false}
          executorConfig={executorConfig}
          onFollowUpAccepted={onFollowUpAccepted}
        />
      )
    );
    let success = false;
    await act(async () => {
      success = await sendHook.send('correction');
    });
    expect(success).toBe(true);
    expect(onFollowUpAccepted).not.toHaveBeenCalled();
    expect(mocks.invalidateQueries).toHaveBeenCalledWith({
      queryKey: ['queue-status', 'session'],
    });
  });

  it('does not reconcile a failed follow-up', async () => {
    mocks.followUp.mockRejectedValue(new Error('offline'));
    const onFollowUpAccepted = vi.fn();
    act(() =>
      root.render(
        <Harness
          sessionId="session"
          workspaceId="workspace"
          isNewSessionMode={false}
          executorConfig={executorConfig}
          onFollowUpAccepted={onFollowUpAccepted}
        />
      )
    );

    let success = true;
    await act(async () => {
      success = await sendHook.send('hello');
    });

    expect(success).toBe(false);
    expect(onFollowUpAccepted).not.toHaveBeenCalled();
    expect(sendHook.error).toBe('Failed to send: offline');
  });

  it('reports a failed follow-up with its trimmed prompt, error and session', async () => {
    const failure = new Error('think4 is not accepting new executions');
    mocks.followUp.mockRejectedValue(failure);
    const onFollowUpFailed = vi.fn();
    act(() =>
      root.render(
        <Harness
          sessionId="session"
          workspaceId="workspace"
          isNewSessionMode={false}
          executorConfig={executorConfig}
          onFollowUpFailed={onFollowUpFailed}
        />
      )
    );

    await act(async () => {
      await sendHook.send(' hello ');
    });

    expect(onFollowUpFailed).toHaveBeenCalledOnce();
    expect(onFollowUpFailed).toHaveBeenCalledWith('hello', failure, 'session');
  });

  it('does not reconcile new-session creation', async () => {
    mocks.createSession.mockResolvedValue({ id: 'new-session' } as Session);
    const onFollowUpAccepted = vi.fn();
    const onSelectSession = vi.fn();
    act(() =>
      root.render(
        <Harness
          sessionId={undefined}
          workspaceId="workspace"
          isNewSessionMode
          executorConfig={executorConfig}
          onFollowUpAccepted={onFollowUpAccepted}
          onSelectSession={onSelectSession}
        />
      )
    );

    let success = false;
    await act(async () => {
      success = await sendHook.send('hello');
    });

    expect(success).toBe(true);
    expect(onFollowUpAccepted).not.toHaveBeenCalled();
    expect(onSelectSession).toHaveBeenCalledWith('new-session');
  });
});
