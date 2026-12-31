const snapshotLimit = 30;
const snapshotsByKind = {
  page: new Map<string, unknown>(),
  detail: new Map<string, unknown>(),
};
type SnapshotKind = keyof typeof snapshotsByKind;
let generation = 0;
let scopeChanges = 0;
let scope = { revision: 0, changing: false };
const scopeListeners = new Set<() => void>();

export function pageSnapshotGeneration() { return generation; }

export function readPageSnapshot<T>(key: string, kind: SnapshotKind = 'page'): T | undefined {
  return snapshotsByKind[kind].get(key) as T | undefined;
}

export function savePageSnapshot<T>(key: string, value: T, expectedGeneration = generation, kind: SnapshotKind = 'page') {
  if (expectedGeneration !== generation) return;
  const snapshots = snapshotsByKind[kind];
  snapshots.delete(key);
  snapshots.set(key, value);
  if (snapshots.size > snapshotLimit) {
    const oldest = snapshots.keys().next().value;
    if (oldest !== undefined) snapshots.delete(oldest);
  }
}

// Retain navigation/list state and the latest detail without changing login scope.
export function trimBackgroundSnapshots() {
  const details = snapshotsByKind.detail;
  for (const key of details.keys()) {
    if (details.size <= 1) break;
    details.delete(key);
  }
}

export function clearPageSnapshots() {
  generation += 1;
  for (const snapshots of Object.values(snapshotsByKind)) snapshots.clear();
}

export function getPageSnapshotScope() { return scope; }

export function subscribePageSnapshotScope(notify: () => void) {
  scopeListeners.add(notify);
  return () => { scopeListeners.delete(notify); };
}

function publishScope(revision: number, changing: boolean) {
  clearPageSnapshots();
  scope = { revision, changing };
  scopeListeners.forEach(notify => notify());
}

// A native scope write can finish after its settings page has unmounted.
export async function withPageSnapshotScopeChange<T>(change: () => Promise<T>): Promise<T> {
  scopeChanges += 1;
  publishScope(scope.revision + 1, true);
  try {
    return await change();
  } finally {
    if (--scopeChanges === 0) publishScope(scope.revision, false);
  }
}
