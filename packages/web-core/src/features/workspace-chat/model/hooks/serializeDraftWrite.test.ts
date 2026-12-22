import { expect, it } from 'vitest';
import { drainDraftWrites, serializeDraftWrite } from './serializeDraftWrite';

it('waits for every earlier autosave before an interrupt without blocking other sessions', async () => {
  let finish!: () => void;
  const saving = new Promise<void>((resolve) => {
    finish = resolve;
  });
  const order: string[] = [];
  const first = serializeDraftWrite('session', async () => {
    await saving;
    order.push('first');
  });
  const second = serializeDraftWrite('session', async () => {
    order.push('second');
  });
  const interrupt = serializeDraftWrite('session', async () => {
    order.push('interrupt');
  });
  await serializeDraftWrite('other', async () => {
    order.push('other');
  });
  expect(order).toEqual(['other']);
  finish();
  await Promise.all([first, second, interrupt]);
  expect(order).toEqual(['other', 'first', 'second', 'interrupt']);
});

it('drains pending autosaves before ordinary follow-up cleanup', async () => {
  let finish!: () => void;
  const saving = new Promise<void>((resolve) => {
    finish = resolve;
  });
  let draft = '';
  const first = serializeDraftWrite('id', () => saving);
  const second = serializeDraftWrite('id', async () => {
    draft = 'sent';
  });
  const cleanup = drainDraftWrites('id').then(() => {
    draft = '';
  });
  await Promise.resolve();
  finish();
  await Promise.all([first, second, cleanup]);
  expect(draft).toBe('');
});
