import { useEffect, useRef } from 'react';
import { useLexicalComposerContext } from '@lexical/react/LexicalComposerContext';
import {
  $convertToMarkdownString,
  $convertFromMarkdownString,
  type Transformer,
} from '@lexical/markdown';
import { TableNode } from '@lexical/table';
import { $getRoot, type EditorState } from 'lexical';
import { $hasAutoLinks, AUTO_LINK_UPDATE_TAG } from './ReadOnlyAutoLinkPlugin';

type MarkdownSyncPluginProps = {
  value: string;
  onChange?: (markdown: string) => void;
  onEditorStateChange?: (state: EditorState) => void;
  editable: boolean;
  transformers: Transformer[];
};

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
  transformers,
}: MarkdownSyncPluginProps) {
  const [editor] = useLexicalComposerContext();
  const lastSerializedRef = useRef<string | undefined>(undefined);
  const previousValueRef = useRef<string>();
  const prevTransformersRef = useRef(transformers);

  // Detect transformer changes and force re-parse
  if (transformers !== prevTransformersRef.current) {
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
  }, [editor, value, transformers, editable]);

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
  }, [editor, onChange, onEditorStateChange, transformers]);

  return null;
}
