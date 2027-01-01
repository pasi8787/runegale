import { prefetchThreadBodies, type ThreadPrefetchDto } from "./ipc/client";

export const PREFETCH_DEBOUNCE_MS = 300;
export const PREFETCH_LOOKAHEAD = 5;

// ADR 0009: the batch covers what is on screen plus a small lookahead ahead
// of the scroll cursor; the backend enforces the hard quota budget itself.
export function selectPrefetchIds(
  visibleIds: string[],
  orderedIds: string[],
  lookahead: number = PREFETCH_LOOKAHEAD,
): string[] {
  const visible = [...new Set(visibleIds)];
  if (visible.length === 0) return [];
  const oldestVisible = orderedIds.filter((id) => visible.includes(id)).pop();
  if (oldestVisible === undefined) return visible;
  const ahead = orderedIds.indexOf(oldestVisible) + 1;
  return [...visible, ...orderedIds.slice(ahead, ahead + lookahead)];
}

export interface ThreadPrefetchDeps {
  prefetch?: (
    accountId: string,
    providerThreadIds: string[],
  ) => Promise<ThreadPrefetchDto>;
  debounceMs?: number;
  onNewBodies?: (providerThreadIds: string[]) => void;
}

export function createThreadPrefetch(
  accountId: string,
  deps: ThreadPrefetchDeps = {},
) {
  const prefetch = deps.prefetch ?? prefetchThreadBodies;
  const debounceMs = deps.debounceMs ?? PREFETCH_DEBOUNCE_MS;
  let timer: ReturnType<typeof setTimeout> | undefined;
  let pendingIds: string[] = [];
  let inFlight = false;

  const schedule = () => {
    if (timer !== undefined) clearTimeout(timer);
    timer = setTimeout(flush, debounceMs);
  };

  const flush = () => {
    // The backend command is async and can overlap; a second flush mid-flight
    // would stack network prefetches, so the pending batch waits instead.
    if (inFlight) return;
    const ids = pendingIds;
    pendingIds = [];
    if (ids.length === 0) return;
    inFlight = true;
    const release = () => {
      inFlight = false;
      if (pendingIds.length > 0) schedule();
    };
    // Quota backpressure and other errors are deliberately swallowed: the
    // next scroll re-triggers the batch, so a failed one must not alarm.
    try {
      prefetch(accountId, ids)
        .then((result: ThreadPrefetchDto) => {
          const arrived = result.entries
            .filter((entry) => entry.outcome === "fetched")
            .map((entry) => entry.provider_thread_id);
          if (arrived.length > 0) deps.onNewBodies?.(arrived);
        })
        .catch(() => {})
        .finally(release);
    } catch {
      // A dep that throws synchronously never attaches the promise chain,
      // so the guard must reset here too or inFlight wedges forever.
      release();
    }
  };

  return {
    onVisibleIdsChange(visibleIds: string[], orderedIds: string[]) {
      const ids = selectPrefetchIds(visibleIds, orderedIds);
      if (ids.length === 0) return;
      pendingIds = ids;
      schedule();
    },
    cancel() {
      if (timer !== undefined) {
        clearTimeout(timer);
        timer = undefined;
      }
      pendingIds = [];
    },
  };
}

export function collectThreadIds(container: HTMLElement): {
  visible: string[];
  ordered: string[];
} {
  const rows = [
    ...container.querySelectorAll<HTMLElement>("[data-thread-id]"),
  ];
  const bounds = container.getBoundingClientRect();
  const visible: string[] = [];
  for (const row of rows) {
    const rect = row.getBoundingClientRect();
    if (rect.bottom > bounds.top && rect.top < bounds.bottom) {
      const id = row.dataset.threadId;
      if (id !== undefined) visible.push(id);
    }
  }
  return {
    visible,
    ordered: rows
      .map((row) => row.dataset.threadId)
      .filter((id): id is string => id !== undefined),
  };
}