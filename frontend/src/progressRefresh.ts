// #89 / ADR-0011: the initial sync emits a progress event per phase-B page
// and per phase-C thread (the C0 metadata burst runs at ~4 events/s), far
// faster than a thread-list re-fetch should run. A trailing throttle
// coalesces a burst into at most one refresh per window and never drops
// the last event, so the tail of a stream always lands in the list.
export const PROGRESS_REFRESH_INTERVAL_MS = 1000;

export interface ProgressRefresh {
  /** Record progress activity; schedules a refresh if none is pending. */
  notify(): void;
  /** Drop any scheduled refresh (unmount / account switch). */
  cancel(): void;
}

export function createProgressRefresh(
  run: () => void,
  intervalMs: number = PROGRESS_REFRESH_INTERVAL_MS,
): ProgressRefresh {
  let timer: ReturnType<typeof setTimeout> | undefined;
  let pending = false;
  return {
    notify() {
      pending = true;
      if (timer !== undefined) return;
      timer = setTimeout(() => {
        timer = undefined;
        if (!pending) return;
        pending = false;
        run();
      }, intervalMs);
    },
    cancel() {
      if (timer !== undefined) clearTimeout(timer);
      timer = undefined;
      pending = false;
    },
  };
}