import { useEffect, useRef } from 'react';
import { useLexicalComposerContext } from '@lexical/react/LexicalComposerContext';
import {
  $convertToMarkdownString,
  $convertFromMarkdownString,
  type Transformer,
} from '@lexical/markdown';
import { $isCodeNode } from '@lexical/code';
import { $isLinkNode, type LinkNode } from '@lexical/link';
import {
  convertUtcDates,
  findUtcDateMatches,
  localizeMatch,
} from '../lib/utc-date';
import { TableNode } from '@lexical/table';
import {
  $copyNode,
  $getRoot,
  $isElementNode,
  $isTextNode,
  type EditorState,
  type LexicalNode,
  type TextNode,
} from 'lexical';
import { $hasAutoLinks, AUTO_LINK_UPDATE_TAG } from './ReadOnlyAutoLinkPlugin';

type MarkdownSyncPluginProps = {
  value: string;
  onChange?: (markdown: string) => void;
  onEditorStateChange?: (state: EditorState) => void;
  editable: boolean;
  utcDateAnchor?: string | null;
  transformers: Transformer[];
};

/**
 * Contiguous inline prose: text nodes (including those inside links) joined
 * across formatting boundaries. Code, line breaks and block boundaries end a
 * run.
 */
function $collectTextRuns(root: LexicalNode): TextNode[][] {
  const runs: TextNode[][] = [];
  let current: TextNode[] = [];
  const flush = () => {
    if (current.length) runs.push(current);
    current = [];
  };
  const visit = (node: LexicalNode) => {
    if ($isTextNode(node)) {
      if (node.isSimpleText()) current.push(node);
      else flush();
    } else if ($isElementNode(node) && !$isCodeNode(node)) {
      const inline = node.isInline();
      if (!inline) flush();
      node.getChildren().forEach(visit);
      if (!inline) flush();
    } else {
      flush();
    }
  };
  visit(root);
  flush();
  return runs;
}

/** Rebuild each matching inline run in locale order, preserving its links and styles. */
function $localizeUtcDates(root: LexicalNode, anchorMs: number | null) {
  for (const run of $collectTextRuns(root)) {
    const text = run.map((node) => node.getTextContent()).join('');
    if (run.length === 1) {
      if (run[0].hasFormat('code')) continue;
      const local = convertUtcDates(text, anchorMs);
      if (local !== text) run[0].setTextContent(local);
      continue;
    }
    const matches = findUtcDateMatches(text);
    if (!matches.length) continue;

    const spans = run.map((node) => ({ node, start: 0, end: 0 }));
    let offset = 0;
    for (const span of spans) {
      span.start = offset;
      offset += span.node.getTextContentSize();
      span.end = offset;
    }
    const pieces: { node: TextNode; value: string; format?: number }[] = [];
    const copyRange = (start: number, end: number) => {
      for (const span of spans) {
        const left = Math.max(start, span.start);
        const right = Math.min(end, span.end);
        if (left < right)
          pieces.push({ node: span.node, value: text.slice(left, right) });
      }
    };
    let cursor = 0;
    for (const match of matches) {
      if (
        spans.some(
          ({ node, start, end }) =>
            node.hasFormat('code') && start < match.end && end > match.start
        )
      )
        continue;
      const parts = localizeMatch(match, anchorMs);
      if (!parts) continue;
      copyRange(cursor, match.start);
      const pieceStart = pieces.length;
      let changesPartialLink = false;
      for (const part of parts) {
        const digits = /^\p{Number}+$/u.test(part.text)
          ? /^\d+/.exec(text.slice(part.offset))?.[0]
          : undefined;
        if (
          digits
            ? digits === part.text
            : text.startsWith(part.text, part.offset)
        ) {
          copyRange(part.offset, part.offset + part.text.length);
        } else {
          const span = spans.find((s) => s.end > part.offset)!;
          if (part.field) {
            const fieldLength =
              /^[A-Za-z0-9]+/.exec(text.slice(part.offset))?.[0].length ?? 0;
            if (
              spans.some(
                (other) =>
                  other.start > part.offset &&
                  other.start < part.offset + fieldLength &&
                  other.node.getParent()?.getKey() !==
                    span.node.getParent()?.getKey()
              )
            ) {
              changesPartialLink = true;
              break;
            }
          }
          let format = span.node.getFormat();
          if (digits) {
            for (const field of spans) {
              if (
                field.end > part.offset &&
                field.start < part.offset + digits.length
              )
                format |= field.node.getFormat();
            }
          }
          pieces.push({ node: span.node, value: part.text, format });
        }
      }
      const retainedParents = new Set(
        pieces
          .slice(pieceStart)
          .map((piece) => piece.node.getParent()?.getKey())
      );
      const lostLink = spans.some(({ node, start, end }) => {
        const link = node.getParent();
        return (
          start < match.end &&
          end > match.start &&
          $isLinkNode(link) &&
          !retainedParents.has(link.getKey())
        );
      });
      if (changesPartialLink || lostLink) {
        pieces.length = pieceStart;
        copyRange(match.start, match.end);
      }
      cursor = match.end;
    }
    if (!cursor) continue;
    copyRange(cursor, text.length);

    const first = run[0];
    const parent = first.getParent();
    const insertion = $isLinkNode(parent) ? parent : first;
    if ($isLinkNode(parent)) {
      const prefix = first.getPreviousSiblings();
      if (prefix.length)
        insertion.insertBefore($copyNode(parent).append(...prefix));
    }
    let currentLink: LinkNode | null = null;
    let sourceLink: LinkNode | null = null;
    for (const piece of pieces) {
      const link = piece.node.getParent();
      const node = $copyNode(piece.node).setTextContent(piece.value);
      if (piece.format !== undefined) node.setFormat(piece.format);
      if ($isLinkNode(link)) {
        if (!currentLink || !sourceLink?.is(link)) {
          currentLink = $copyNode(link);
          insertion.insertBefore(currentLink);
          sourceLink = link;
        }
        currentLink.append(node);
      } else {
        currentLink = null;
        insertion.insertBefore(node);
      }
    }
    for (const node of run) node.remove();
  }
}

/**
 * Handles bidirectional markdown synchronization between Lexical editor and external state.
 *
 * Uses an internal ref to prevent infinite update loops during bidirectional sync.
 */
export function MarkdownSyncPlugin({
  value,
  onChange,
  onEditorStateChange,
  editable,
  utcDateAnchor,
  transformers,
}: MarkdownSyncPluginProps) {
  const [editor] = useLexicalComposerContext();
  const lastSerializedRef = useRef<string | undefined>(undefined);
  const previousValueRef = useRef<string>();
  const prevTransformersRef = useRef(transformers);

  const anchor = editable ? undefined : utcDateAnchor;
  const previousAnchor = useRef(anchor);

  // Detect transformer changes and force re-parse
  if (
    transformers !== prevTransformersRef.current ||
    previousAnchor.current !== anchor
  ) {
    previousAnchor.current = anchor;
    prevTransformersRef.current = transformers;
    lastSerializedRef.current = undefined;
  }

  // Handle editable state
  useEffect(() => {
    editor.setEditable(editable);
  }, [editor, editable]);

  useEffect(() => {
    if (!editor.hasNodes([TableNode])) return;

    return editor.registerMutationListener(TableNode, (mutations) => {
      for (const key of mutations.keys()) {
        const wrapper = editor.getElementByKey(key);
        if (wrapper?.tagName === 'DIV') {
          // Safari needs an explicit tab stop for keyboard scrolling.
          if (!editable) wrapper.tabIndex = 0;
          else wrapper.removeAttribute('tabindex');
        }
      }
    });
  }, [editor, editable]);

  // Handle controlled value changes (external → editor)
  useEffect(() => {
    const previousValue = previousValueRef.current;
    previousValueRef.current = value;
    if (value === lastSerializedRef.current) return;

    try {
      const rootElement = editor.getRootElement();
      const activeElement = rootElement?.ownerDocument.activeElement;
      // Appended chunks retain the order of existing tables. A replacement
      // document may reuse the same positions for different tables.
      const isStreamingAppend =
        previousValue !== undefined && value.startsWith(previousValue);
      const scrollState: { index: number; offset: number; focused: boolean }[] =
        [];
      if (!editable && isStreamingAppend && rootElement) {
        const previousLastLine = previousValue.slice(
          previousValue.lastIndexOf('\n') + 1
        );
        const continuedLine = value
          .slice(previousValue.length)
          .split('\n', 1)[0];
        const finalRowBecameProse =
          previousLastLine.trimEnd().endsWith('|') &&
          !(previousLastLine + continuedLine).trimEnd().endsWith('|');
        for (const [index, child] of Array.from(
          rootElement.children
        ).entries()) {
          if (
            child instanceof HTMLDivElement &&
            child.firstElementChild?.tagName === 'TABLE'
          ) {
            // The final table may consist solely of the row being extended.
            if (
              finalRowBecameProse &&
              child === rootElement.lastElementChild &&
              child.querySelectorAll('tr').length === 1
            ) {
              continue;
            }
            scrollState.push({
              index,
              offset: child.scrollLeft,
              focused: child === activeElement,
            });
          }
        }
      }

      editor.update(
        () => {
          if (value.trim() === '') {
            $getRoot().clear();
          } else {
            $convertFromMarkdownString(value, transformers);
            if (anchor !== undefined) {
              $localizeUtcDates($getRoot(), anchor ? Date.parse(anchor) : null);
            }
          }

          // Only position cursor at end if editor already has focus (user is actively editing)
          // This prevents unwanted focus when value changes externally (e.g., panel opening)
          if (editable && rootElement?.contains(document.activeElement)) {
            const root = $getRoot();
            const lastNode = root.getLastChild();
            if (lastNode) {
              lastNode.selectEnd();
            }
          }
        },
        {
          onUpdate: () => {
            if (scrollState.length === 0) return;

            const document = rootElement?.ownerDocument;
            scrollState.forEach(({ index, offset, focused }) => {
              const wrapper = rootElement?.children[index];
              if (
                !(wrapper instanceof HTMLDivElement) ||
                wrapper.firstElementChild?.tagName !== 'TABLE'
              ) {
                return;
              }
              if (focused && document?.activeElement === document?.body) {
                wrapper.focus({ preventScroll: true });
              }
              wrapper.scrollLeft = offset;
            });
          },
        }
      );
      lastSerializedRef.current = value;
    } catch (err) {
      console.error('Failed to parse markdown', err);
    }
  }, [editor, value, transformers, editable, anchor]);

  // Handle editor changes (editor → external)
  useEffect(() => {
    return editor.registerUpdateListener(({ editorState, tags }) => {
      onEditorStateChange?.(editorState);
      // Read-only auto links are display-only: a tree that holds them has
      // split text whose export would rewrite the value. That covers the
      // linking update and any later one (a read-only selection, say) until
      // the links are unwrapped. A fresh parse never contains them (see
      // ReadOnlyAutoLinkPlugin). In an editable editor an auto link can only
      // be user content (pasted from a rendered message), so it syncs.
      if (
        anchor !== undefined ||
        !onChange ||
        tags.has(AUTO_LINK_UPDATE_TAG) ||
        (!editor.isEditable() && editorState.read($hasAutoLinks))
      ) {
        return;
      }

      const markdown = editorState.read(() =>
        $convertToMarkdownString(transformers)
      );

      if (markdown === lastSerializedRef.current) return;

      lastSerializedRef.current = markdown;
      onChange(markdown);
    });
  }, [editor, onChange, onEditorStateChange, transformers, anchor]);

  return null;
}
