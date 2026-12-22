# Implementation sequence

1. Validate the exact active turn, prompt, executor and queue under session admission. Refuse stale requests without stopping other work.
2. Use the existing process-specific stop outside the admission lock. Wait for authoritative settlement with a deadline and revalidate before starting a normal same-session follow-up. Return the process or an actionable failure.
3. Add Interrupt alongside Queue and Stop in the shared running composer. Preserve keyboard queueing, context composition and send cleanup. Guard against repeated clicks and retain drafts on failure.
4. Exercise lifecycle decisions and rendered interactions, verify both frontends, format, review and document.
