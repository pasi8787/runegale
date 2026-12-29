// #89 / ADR-0011: the initial sync emits a progress event per phase-B page
// and per phase-C thread (the C0 metadata burst runs at ~4 events/s), far
// faster than a thread-list re-fetch should run. The throttle anchors a
// fixed window at the first notify(): at most one refresh per window,
// fired intervalMs later, so the last event inside a window always lands.
export const PROGRESS_REFRESH_INTERVAL_MS = 1000;

export interface ProgressRefresh {
  /** Record progress activity; opens a refresh window if none is open. */
  notify(): void;
  /**
   * Drop the scheduled refresh, if any. Account-switch safety does not
   * come from this: App re-checks the open account at fire time.
   */
  cancel(): void;
}

export function createProgressRefresh(
  run: () => void,
  intervalMs: number = PROGRESS_REFRESH_INTERVAL_MS,
): ProgressRefresh {
  let timer: ReturnType<typeof setTimeout> | undefined;
  return {
    notify() {
      if (timer !== undefined) return;
      timer = setTimeout(() => {
        timer = undefined;
        run();
      }, intervalMs);
    },
    cancel() {
      if (timer !== undefined) clearTimeout(timer);
      timer = undefined;
    },
  };
}