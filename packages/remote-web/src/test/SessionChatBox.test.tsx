import { describe, it, expect, vi } from "vitest";
import { render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import {
  SessionChatBox,
  DEFAULT_CONTINUE_PROMPT,
  resolveSessionSendMessage,
  type ExecutionStatus,
} from "@vibe/ui/components/SessionChatBox";

function renderChatBox(overrides: {
  status?: ExecutionStatus;
  value?: string;
  isNewSessionMode?: boolean;
  selectedSessionId?: string;
  isDraftLoading?: boolean;
  issueSimpleId?: string;
  interruptible?: boolean;
  reviewOnly?: boolean;
}) {
  const onSend = vi.fn();
  const onQueue = vi.fn();
  const onInterrupt = vi.fn();
  const onStop = vi.fn();
  let submit = () => {};
  const hasSession = "selectedSessionId" in overrides;
  render(
    <SessionChatBox
      status={overrides.status ?? "idle"}
      issueSimpleId={overrides.issueSimpleId}
      editor={{ value: overrides.value ?? "", onChange: vi.fn() }}
      isDraftLoading={overrides.isDraftLoading ?? false}
      renderEditor={({ onCmdEnter, disabled }) => {
        submit = onCmdEnter;
        return <textarea data-testid="editor" disabled={disabled} />;
      }}
      reviewComments={
        overrides.reviewOnly
          ? { count: 1, previewMarkdown: "fix", onClear: vi.fn() }
          : undefined
      }
      actions={{
        onSend,
        onQueue,
        onInterrupt: overrides.interruptible ? onInterrupt : undefined,
        onCancelQueue: vi.fn(),
        onStop,
        onPasteFiles: vi.fn(),
      }}
      session={{
        sessions: hasSession
          ? [{ id: overrides.selectedSessionId!, created_at: "2026-01-01" }]
          : [],
        selectedSessionId: overrides.selectedSessionId,
        onSelectSession: vi.fn(),
        isNewSessionMode: overrides.isNewSessionMode ?? false,
      }}
    />,
  );
  return { onSend, onQueue, onInterrupt, onStop, submit };
}

// Without an i18n provider, t() returns the key, so match the key or the
// translated label.
const sendButton = () => screen.getByRole("button", { name: /(^|\.)send$/i });

describe("running follow-up delivery", () => {
  const active = {
    selectedSessionId: "s1",
    status: "running",
    value: "correction",
    interruptible: true,
  } as const;
  const interrupt = () =>
    screen.queryByRole("button", { name: /interrupt(?: & send)?$/i });

  it("keeps Queue as the shortcut and makes interruption explicit", async () => {
    const { onQueue, onInterrupt, onStop, onSend, submit } =
      renderChatBox(active);
    submit();
    await userEvent.click(screen.getByRole("button", { name: /queue$/i }));
    expect(onQueue).toHaveBeenCalledTimes(2);
    expect(onInterrupt).not.toHaveBeenCalled();
    await userEvent.click(interrupt()!);
    expect(onInterrupt).toHaveBeenCalledTimes(1);
    expect(onQueue).toHaveBeenCalledTimes(2);
    expect(onStop).not.toHaveBeenCalled();
    expect(onSend).not.toHaveBeenCalled();
    await userEvent.click(screen.getByRole("button", { name: /stop$/i }));
    expect(onStop).toHaveBeenCalledTimes(1);
  });

  it("allows edits but blocks submission during queue cancellation", () => {
    const { submit, onQueue, onInterrupt, onSend } = renderChatBox({
      ...active,
      status: "queue-loading",
    });
    expect(screen.getByTestId("editor")).toBeEnabled();
    submit();
    expect(onQueue).not.toHaveBeenCalled();
    expect(onInterrupt).not.toHaveBeenCalled();
    expect(onSend).not.toHaveBeenCalled();
  });

  it("allows review comments alone", () => {
    renderChatBox({ ...active, value: "", reviewOnly: true });
    expect(interrupt()).toBeEnabled();
  });

  it.each([{ value: "  " }, { isDraftLoading: true }])(
    "blocks an empty or unrestored draft %o",
    (override) => {
      renderChatBox({ ...active, ...override });
      expect(interrupt()).toBeDisabled();
    },
  );

  it("omits Interrupt without a running agent in this session", () => {
    renderChatBox({ ...active, interruptible: false });
    expect(interrupt()).not.toBeInTheDocument();
  });

  it.each([
    "queued",
    "idle",
    "interrupting",
    "stopping",
    "sending",
    "queue-loading",
  ] as const)("omits Interrupt when %s", (status) => {
    renderChatBox({ ...active, status });
    expect(interrupt()).not.toBeInTheDocument();
  });
});

describe("SessionChatBox – sending the prefilled (placeholder) prompt", () => {
  it("enables Continue with an empty editor in an existing session", async () => {
    const { onSend } = renderChatBox({ value: "", selectedSessionId: "s1" });

    const btn = screen.getByRole("button", { name: "Continue" });
    expect(btn).toBeEnabled();

    await userEvent.click(btn);
    expect(onSend).toHaveBeenCalledTimes(1);
    expect(onSend).toHaveBeenCalledWith(DEFAULT_CONTINUE_PROMPT);
  });

  it("keeps Send disabled with an empty editor in new-session mode", () => {
    renderChatBox({ value: "", isNewSessionMode: true });
    expect(sendButton()).toBeDisabled();
  });

  it("keeps Send disabled in placeholder mode (no session selected)", () => {
    renderChatBox({ value: "" });
    expect(sendButton()).toBeDisabled();
  });

  it("keeps prompt actions disabled while a persisted draft is still loading", () => {
    // Enabling it here would render a clickable button that no-ops, because
    // the resolver refuses to substitute the prompt until the draft loads.
    renderChatBox({ value: "", selectedSessionId: "s1", isDraftLoading: true });
    for (const name of ["Continue", "What’s left", "Status"]) {
      expect(screen.getByRole("button", { name })).toBeDisabled();
    }
  });

  it("keeps Send enabled when the editor has content", () => {
    renderChatBox({ value: "do the thing", selectedSessionId: "s1" });
    expect(sendButton()).toBeEnabled();
  });
});

describe("empty composer prompt actions", () => {
  it.each([
    ["Continue", "Continue working on this task"],
    ["What’s left", "What’s left on VK-123"],
    ["Status", "Status"],
  ])("sends the exact %s prompt", async (label, prompt) => {
    const { onSend } = renderChatBox({
      value: "  ",
      selectedSessionId: "s1",
      issueSimpleId: "VK-123",
    });
    await userEvent.click(screen.getByRole("button", { name: label }));
    expect(onSend).toHaveBeenCalledTimes(1);
    expect(onSend).toHaveBeenCalledWith(prompt);
    expect(
      screen.queryByRole("button", { name: /(^|\.)send$/i }),
    ).not.toBeInTheDocument();
    expect(
      screen
        .getAllByRole("button")
        .map((button) => button.textContent)
        .filter((label) =>
          ["Continue", "What’s left", "Status"].includes(label ?? ""),
        ),
    ).toEqual(["Continue", "What’s left", "Status"]);
  });

  it("disables only the issue-specific prompt when identity is unavailable", async () => {
    const { onSend } = renderChatBox({ selectedSessionId: "s1" });
    expect(screen.getByRole("button", { name: "Continue" })).toBeEnabled();
    expect(screen.getByRole("button", { name: "Status" })).toBeEnabled();
    const remaining = screen.getByRole("button", { name: "What’s left" });
    expect(remaining).toBeDisabled();
    await userEvent.click(remaining);
    expect(onSend).not.toHaveBeenCalled();
  });

  it.each([
    "running",
    "queued",
    "sending",
    "stopping",
    "queue-loading",
  ] as const)("preserves %s controls", (status) => {
    renderChatBox({ selectedSessionId: "s1", status });
    expect(
      screen.queryByRole("button", { name: "Continue" }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "What’s left" }),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "Status" }),
    ).not.toBeInTheDocument();
  });

  it("sends typed text through the ordinary callback", async () => {
    const { onSend } = renderChatBox({
      value: "hello",
      selectedSessionId: "s1",
    });
    await userEvent.click(sendButton());
    expect(onSend).toHaveBeenCalledTimes(1);
    expect(onSend).toHaveBeenCalledWith();
    expect(
      screen.queryByRole("button", { name: "Continue" }),
    ).not.toBeInTheDocument();
  });
});

describe("resolveSessionSendMessage", () => {
  const base = {
    message: "",
    hasReviewComments: false,
    isNewSessionMode: false,
    isDraftLoaded: true,
  };

  it("substitutes the default continue prompt for an empty message in an existing session", () => {
    expect(resolveSessionSendMessage(base)).toBe(DEFAULT_CONTINUE_PROMPT);
    expect(resolveSessionSendMessage({ ...base, message: "   " })).toBe(
      DEFAULT_CONTINUE_PROMPT,
    );
  });

  it("keeps a typed message as-is", () => {
    expect(resolveSessionSendMessage({ ...base, message: "fix the bug" })).toBe(
      "fix the bug",
    );
  });

  it("does not substitute when review comments carry the content", () => {
    expect(
      resolveSessionSendMessage({ ...base, hasReviewComments: true }),
    ).toBe("");
  });

  it("does not substitute in new-session mode", () => {
    expect(resolveSessionSendMessage({ ...base, isNewSessionMode: true })).toBe(
      "",
    );
  });

  it("does not substitute while a persisted draft is still loading", () => {
    expect(resolveSessionSendMessage({ ...base, isDraftLoaded: false })).toBe(
      "",
    );
  });

  it("advertises the same prompt the placeholder shows", () => {
    // The placeholder must stay in sync with the prompt that gets sent.
    expect(DEFAULT_CONTINUE_PROMPT).toBe("Continue working on this task");
  });
});
