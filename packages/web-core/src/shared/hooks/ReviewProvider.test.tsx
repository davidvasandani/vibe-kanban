/* @vitest-environment jsdom */
import React, { act } from 'react';
import { createRoot } from 'react-dom/client';
import { expect, it } from 'vitest';
import { DiffSide } from '@/shared/types/diff';
import { ReviewProvider } from './ReviewProvider';
import { useReview } from './useReview';

globalThis.IS_REACT_ACT_ENVIRONMENT = true;

it('only clears unchanged comments from the submitted prompt', () => {
  let review!: ReturnType<typeof useReview>;
  function Harness() {
    review = useReview();
    return null;
  }
  const root = createRoot(document.createElement('div'));
  act(() =>
    root.render(
      <ReviewProvider>
        <Harness />
      </ReviewProvider>
    )
  );
  const line = { filePath: 'src/file', side: DiffSide.New, lineNumber: 3 };
  act(() => {
    review.addComment({ ...line, text: 'sent' });
    review.addComment({ ...line, text: 'original' });
  });
  const finishSend = review.clearSubmittedComments;
  act(() => {
    review.updateComment(review.comments[1].id, 'edited');
    review.addComment({ ...line, text: 'new' });
    review.setDraft('draft', { ...line, text: 'unsent' });
  });
  act(() => finishSend());
  expect(review.comments.map((item) => item.text)).toEqual(['edited', 'new']);
  expect(review.drafts.draft.text).toBe('unsent');
  act(() => root.unmount());
});
