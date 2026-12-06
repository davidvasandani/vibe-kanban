/* @vitest-environment jsdom */
import React, { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { TRANSFORMERS } from '@lexical/markdown';
import { LexicalComposer } from '@lexical/react/LexicalComposer';
import { RichTextPlugin } from '@lexical/react/LexicalRichTextPlugin';
import { ContentEditable } from '@lexical/react/LexicalContentEditable';
import { LexicalErrorBoundary } from '@lexical/react/LexicalErrorBoundary';
import { HeadingNode, QuoteNode } from '@lexical/rich-text';
import { ListItemNode, ListNode } from '@lexical/list';
import { CodeHighlightNode, CodeNode } from '@lexical/code';
import { AutoLinkNode, LinkNode } from '@lexical/link';
import { MarkdownSyncPlugin } from '@vibe/ui/components/MarkdownSyncPlugin';

globalThis.IS_REACT_ACT_ENVIRONMENT = true;
let container: HTMLDivElement;
let root: Root;

// The plugin formats in the reader's locale and timezone. Pin both by
// defaulting whatever the caller leaves unspecified; explicit args pass through.
const RealDateTimeFormat = Intl.DateTimeFormat;
let locale = 'en-US';

beforeEach(() => {
  locale = 'en-US';
  vi.spyOn(Intl, 'DateTimeFormat').mockImplementation(
    ((locales?: string | string[], options?: Intl.DateTimeFormatOptions) =>
      new RealDateTimeFormat(locales ?? locale, {
        timeZone: 'America/Los_Angeles',
        ...options,
      })) as unknown as typeof Intl.DateTimeFormat
  );
  container = document.createElement('div');
  document.body.appendChild(container);
  root = createRoot(container);
});
afterEach(() => {
  act(() => root.unmount());
  container.remove();
  vi.restoreAllMocks();
});

function Editor({
  markdown,
  anchor,
  onChange,
}: {
  markdown: string;
  anchor: string | null;
  onChange?: (markdown: string) => void;
}) {
  return (
    <LexicalComposer
      initialConfig={{
        namespace: 'utc-dates',
        editable: false,
        nodes: [
          HeadingNode,
          QuoteNode,
          ListNode,
          ListItemNode,
          CodeNode,
          CodeHighlightNode,
          LinkNode,
          AutoLinkNode,
        ],
        onError: (error) => {
          throw error;
        },
      }}
    >
      <MarkdownSyncPlugin
        value={markdown}
        onChange={onChange}
        utcDateAnchor={anchor}
        editable={false}
        transformers={TRANSFORMERS}
      />
      <RichTextPlugin
        contentEditable={<ContentEditable />}
        placeholder={null}
        ErrorBoundary={LexicalErrorBoundary}
      />
    </LexicalComposer>
  );
}

async function render(
  markdown: string,
  anchor: string | null = null,
  onChange?: (markdown: string) => void
) {
  await act(async () => {
    root.render(
      <Editor markdown={markdown} anchor={anchor} onChange={onChange} />
    );
  });
}

describe('read-only Markdown UTC dates', () => {
  it('converts a bold date and keeps it bold', async () => {
    await render('**December 6, 2026 at 01:55 UTC**');
    const strong = container.querySelector('strong')!;
    expect(strong.textContent).toContain('December 5, 2026');
    expect(strong.textContent).toMatch(/5:55\s?PM/);
    expect(container.textContent).not.toContain('UTC');
  });

  it('converts link text and leaves the href alone', async () => {
    await render('[December 6, 2026 at 01:55 UTC](https://example.com/x)');
    const link = container.querySelector('a')!;
    expect(link.getAttribute('href')).toBe('https://example.com/x');
    expect(link.textContent).toContain('December 5, 2026');
  });

  it('leaves inline and fenced code literal', async () => {
    const md = [
      'run `December 6, 2026 at 01:55 UTC` now',
      '',
      '```',
      'December 6, 2026 at 01:55 UTC',
      '```',
    ].join('\n');
    await render(md);
    expect(container.querySelector('code')!.textContent).toContain(
      'December 6, 2026 at 01:55 UTC'
    );
    expect(container.querySelectorAll('code')[1].textContent).toContain(
      'December 6, 2026 at 01:55 UTC'
    );
    expect(container.textContent).not.toContain('December 5');
  });

  it('converts every date in a message', async () => {
    await render(
      'December 6, 2026 at 01:55 UTC then July 4, 2026 at 01:55 UTC'
    );
    expect(container.textContent).toContain('December 5, 2026');
    expect(container.textContent).toContain('July 3, 2026');
    expect(container.textContent).not.toContain('UTC');
  });

  it('never reports localized markdown to the source', async () => {
    const md = '**December 6, 2026 at 01:55 UTC** and [x](https://a.io)';
    const changes: string[] = [];
    await render(md, null, (m) => changes.push(m));
    expect(container.textContent).toContain('December 5, 2026');
    expect(changes.every((c) => c === md)).toBe(true);
  });

  it('converts an explicit year with a null anchor', async () => {
    await render('December 6, 2026 at 01:55 UTC', null);
    expect(container.textContent).toContain('December 5, 2026');
  });

  it('converts a yearless date with an anchor and not without', async () => {
    await render('December 6 at 01:55 UTC', '2026-12-06T00:00:00Z');
    expect(container.textContent).toContain('December 5');
    expect(container.textContent).not.toContain('UTC');

    act(() => root.unmount());
    root = createRoot(container);
    await render('December 6 at 01:55 UTC', null);
    expect(container.textContent).toBe('December 6 at 01:55 UTC');
  });

  it('converts a date split across inline formatting', async () => {
    await render('**December 6, 2026** at 01:55 UTC');
    expect(container.textContent).toMatch(/^December 5, 2026.*5:55\s?PM/);
    expect(container.textContent).not.toContain('UTC');
    // Date fields stay bold; the time zone came from plain text.
    expect(container.querySelector('strong')!.textContent).toContain(
      'December 5, 2026'
    );
    expect(container.querySelector('strong')!.textContent).not.toContain('PM');
  });

  it('converts a date whose first letter is formatted', async () => {
    await render('**D**ecember 6, 2026 at 01:55 UTC');
    expect(container.textContent).toContain('December 5, 2026');
    expect(container.textContent).not.toContain('UTC');
    expect(container.querySelector('strong')!.textContent?.trim()).toBe('D');
  });

  it('converts a date whose zone is formatted', async () => {
    await render('December 6, 2026 at 01:55 **U**TC');
    expect(container.textContent).toContain('December 5, 2026');
    expect(container.textContent).not.toContain('UTC');
  });

  it('keeps formatting and links with each field when a locale reorders them', async () => {
    locale = 'en-GB'; // day before month
    await render(
      '[**December**](https://example.com/x) *6*, 2026 at 01:55 UTC'
    );
    expect(container.textContent).toMatch(/^5 December 2026/);
    const link = container.querySelector('a')!;
    expect(link.getAttribute('href')).toBe('https://example.com/x');
    expect(link.textContent?.trim()).toBe('December');
    expect(link.querySelector('strong')!.textContent?.trim()).toBe('December');
    expect(container.querySelector('em')!.textContent?.trim()).toBe('5');
    expect(container.querySelectorAll('a')).toHaveLength(1);
  });

  it('leaves a date alone when an offset is in the next node', async () => {
    await render('December 6, 2026 at 01:55 UTC**+02:00**');
    expect(container.textContent).toBe('December 6, 2026 at 01:55 UTC+02:00');
  });

  it('keeps italic time formatting on the time fields', async () => {
    await render('December 6, 2026 at *01:55* UTC');
    expect(container.querySelector('em')!.textContent).toMatch(/5:55/);
    expect(container.textContent).not.toContain('UTC');
  });

  it('keeps partial emphasis when the localized hour shrinks', async () => {
    await render('December 6, 2026 at 0**1**:55 UTC — see 2 examples');
    expect(container.querySelector('strong')?.textContent?.trim()).toBe('5');
    expect(container.textContent).toMatch(/5:55\sPM/);
  });

  it('retains a link to one digit when the localized hour would shrink', async () => {
    await render('December 6, 2026 at 0[1](https://example.com):55 UTC');
    expect(container.textContent).toContain('01:55 UTC');
    expect(container.querySelector('a')?.textContent).toBe('1');
  });

  it('converts a date that spans a link boundary', async () => {
    await render('[December 6, 2026](https://example.com) at 01:55 UTC');
    expect(container.querySelector('a')!.textContent).toContain(
      'December 5, 2026'
    );
    expect(container.textContent).not.toContain('UTC');
  });

  it('does not join text across code or blocks', async () => {
    await render(
      'December 6, 2026 at `01:55` UTC\n\nDecember 6, 2026 at\n\n01:55 UTC'
    );
    expect(container.textContent).toContain('December 6, 2026 at');
    expect(container.textContent).not.toContain('December 5');
  });

  it('converts a date followed by a colon', async () => {
    await render('Starts December 6, 2026 at 01:55 UTC: be ready');
    expect(container.textContent).toContain('December 5, 2026');
    expect(container.textContent).toMatch(/PM.*: be ready/);
    expect(container.textContent).not.toContain('UTC');
  });

  it('leaves a colon followed by more time alone', async () => {
    await render('December 6, 2026 at 01:55 UTC:30');
    expect(container.textContent).toBe('December 6, 2026 at 01:55 UTC:30');
  });

  it('converts only the explicit-year date in a mixed message with no anchor', async () => {
    await render(
      'December 6, 2026 at 01:55 UTC and December 6 at 01:55 UTC',
      null
    );
    expect(container.textContent).toContain('December 5, 2026');
    expect(container.textContent).toContain('and December 6 at 01:55 UTC');
  });
});
