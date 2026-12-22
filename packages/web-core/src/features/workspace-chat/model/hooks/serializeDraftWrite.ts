// A composer may unmount before its last request arrives at the server.
// Preserve write order for each draft across those remounts.
const writes = new Map<string, Promise<unknown>>();

export async function serializeDraftWrite<T>(
  id: string,
  write: () => Promise<T>
): Promise<T> {
  const previous = writes.get(id);
  const current = previous
    ? previous.then(write, write)
    : Promise.resolve().then(write);
  writes.set(id, current);
  try {
    return await current;
  } finally {
    if (writes.get(id) === current) writes.delete(id);
  }
}

// Normal follow-up dispatch deletes the server draft. Let queued writes
// settle first so they cannot recreate the draft after that deletion.
export async function drainDraftWrites(id: string) {
  while (writes.has(id)) {
    await writes.get(id)?.catch(() => undefined);
  }
}
