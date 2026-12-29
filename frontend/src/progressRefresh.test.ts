import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  createProgressRefresh,
  PROGRESS_REFRESH_INTERVAL_MS,
} from "./progressRefresh";

describe("createProgressRefresh", () => {
  beforeEach(() => {
    vi.useFakeTimers();
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it("a_single_notify_fires_once_after_the_interval", () => {
    const run = vi.fn();
    const refresh = createProgressRefresh(run, 1000);

    refresh.notify();
    expect(run).not.toHaveBeenCalled();

    vi.advanceTimersByTime(999);
    expect(run).not.toHaveBeenCalled();

    vi.advanceTimersByTime(1);
    expect(run).toHaveBeenCalledTimes(1);
  });

  it("a_burst_within_one_window_collapses_into_a_single_refresh", () => {
    const run = vi.fn();
    const refresh = createProgressRefresh(run, 1000);

    for (let i = 0; i < 500; i += 1) {
      refresh.notify();
    }
    vi.advanceTimersByTime(1000);
    expect(run).toHaveBeenCalledTimes(1);
  });

  it("sustained_events_refresh_at_most_once_per_interval", () => {
    const run = vi.fn();
    const refresh = createProgressRefresh(run, 1000);

    for (let second = 0; second < 5; second += 1) {
      refresh.notify();
      refresh.notify();
      vi.advanceTimersByTime(1000);
    }
    expect(run).toHaveBeenCalledTimes(5);
  });

  it("the_final_event_still_schedules_a_refresh_after_the_stream_stops", () => {
    const run = vi.fn();
    const refresh = createProgressRefresh(run, 1000);

    refresh.notify();
    vi.advanceTimersByTime(1000);
    expect(run).toHaveBeenCalledTimes(1);

    // A late event opens a new window, so the tail of a slow stream is
    // never dropped.
    refresh.notify();
    vi.advanceTimersByTime(1000);
    expect(run).toHaveBeenCalledTimes(2);

    vi.advanceTimersByTime(10 * 1000);
    expect(run).toHaveBeenCalledTimes(2);
  });

  it("cancel_drops_the_scheduled_refresh_and_a_later_notify_starts_fresh", () => {
    const run = vi.fn();
    const refresh = createProgressRefresh(run, 1000);

    refresh.notify();
    refresh.cancel();
    vi.advanceTimersByTime(5000);
    expect(run).not.toHaveBeenCalled();

    refresh.notify();
    vi.advanceTimersByTime(1000);
    expect(run).toHaveBeenCalledTimes(1);
  });

  it("defaults_to_the_shared_interval_constant", () => {
    const run = vi.fn();
    const refresh = createProgressRefresh(run);

    refresh.notify();
    vi.advanceTimersByTime(PROGRESS_REFRESH_INTERVAL_MS - 1);
    expect(run).not.toHaveBeenCalled();
    vi.advanceTimersByTime(1);
    expect(run).toHaveBeenCalledTimes(1);
  });
});