/* @vitest-environment jsdom */
import { expect, it } from 'vitest';
import { ScratchType, type ExecutorConfig } from 'shared/types';
import {
  clearSubmittedLocalDraft,
  persistLocalScratch,
} from './useLocalStorageScratch';

it('clears only the originating session and matching submitted draft', () => {
  const type = ScratchType.DRAFT_FOLLOW_UP;
  const save = (id: string, message: string, model = 'one') =>
    persistLocalScratch(type, id, {
      payload: {
        type: 'DRAFT_FOLLOW_UP',
        data: { message, executor_config: { model } as ExecutorConfig },
      },
    })!;
  const read = (id: string) => localStorage.getItem(`vk-scratch:${type}:${id}`);
  const sent = save('origin', 'sent');
  const other = save('other', 'sent');
  clearSubmittedLocalDraft(sent);
  expect(read('origin')).toBeNull();
  expect(read('other')).toContain('sent');
  const updated = save('origin', 'sent', 'two');
  clearSubmittedLocalDraft(sent);
  expect(read('origin')).toContain('two');
  expect(() =>
    persistLocalScratch(type, 'origin', { payload: sent.payload }, sent)
  ).toThrow('Draft changed');
  expect(() =>
    persistLocalScratch(type, 'origin', { payload: sent.payload }, null)
  ).toThrow('Draft changed');
  expect(read('origin')).toContain('two');
  clearSubmittedLocalDraft(updated);
  clearSubmittedLocalDraft(other);
});
