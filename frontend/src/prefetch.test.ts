import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import {
  PREFETCH_DEBOUNCE_MS,
  PREFETCH_LOOKAHEAD,
  createThreadPrefetch,
  selectPrefetchIds,
} from "./prefetch";
import type { ThreadPrefetchDto } from "./ipc/client";

const newestFirst = ["thr-4", "thr-3", "thr-2", "thr-1", "thr-0"];

function prefetchDto(
  entries: Array<{
    provider_thread_id: string;
    outcome: "cached" | "fetched";
  }>,
): ThreadPrefetchDto {
  return {
    entries: entries.map((entry) => ({ ...entry, messages: 1 })),
    error: null,
  };
}

describe("selectPrefetchIds", () => {
  it("covers_visible_ids_plus_lookahead_after_the_scroll_cursor", () => {
    expect(
      selectPrefetchIds(["thr-2", "thr-1"], newestFirst, 2),
    ).toEqual(["thr-2", "thr-1", "thr-0"]);
  });

  it("appends_lookahead_ids_beyond_the_visible_window", () => {
    const extended = [...newestFirst, "extra-1", "extra-2"];
    expect(
      selectPrefetchIds(["thr-4"], extended, PREFETCH_LOOKAHEAD),
    ).toEqual(["thr-4", "thr-3", "thr-2", "thr-1", "thr-0", "extra-1"]);
  });

  it("dedupes_visible_ids_and_stops_at_the_end_of_the_list", () => {
    expect(selectPrefetchIds(["thr-1", "thr-1"], newestFirst, 10)).toEqual([
      "thr-1",
      "thr-0",
    ]);
  });

  it("returns_nothing_when_nothing_is_visible", () => {
    expect(selectPrefetchIds([], newestFirst, PREFETCH_LOOKAHEAD)).toEqual([]);
  });
});

describe("createThreadPrefetch", () => {
  const prefetch = vi.fn<(accountId: string, ids: string[]) => Promise<ThreadPrefetchDto>>();

  beforeEach(() => {
    vi.useFakeTimers();
    prefetch.mockReset();
    prefetch.mockResolvedValue(prefetchDto([]));
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it("debounces_rapid_scroll_events_into_a_single_call", async () => {
    const onNewBodies = vi.fn();
    const scheduler = createThreadPrefetch("acc-1", {
      prefetch,
      debounceMs: PREFETCH_DEBOUNCE_MS,
      onNewBodies,
    });
    scheduler.onVisibleIdsChange(["thr-3", "thr-2"], newestFirst);
    scheduler.onVisibleIdsChange(["thr-2", "thr-1"], newestFirst);
    scheduler.onVisibleIdsChange(["thr-1", "thr-0"], newestFirst);
    expect(prefetch).not.toHaveBeenCalled();
    await vi.advanceTimersByTimeAsync(PREFETCH_DEBOUNCE_MS);
    expect(prefetch).toHaveBeenCalledTimes(1);
    expect(prefetch).toHaveBeenCalledWith("acc-1", ["thr-1", "thr-0"]);
  });

  it("ignores_results_except_when_new_bodies_arrived", async () => {
    const onNewBodies = vi.fn();
    const scheduler = createThreadPrefetch("acc-1", {
      prefetch,
      debounceMs: 0,
      onNewBodies,
    });
    prefetch.mockResolvedValue(
      prefetchDto([{ provider_thread_id: "thr-4", outcome: "cached" }]),
    );
    scheduler.onVisibleIdsChange(["thr-4"], newestFirst);
    await vi.advanceTimersByTimeAsync(0);
    expect(onNewBodies).not.toHaveBeenCalled();

    prefetch.mockResolvedValue(
      prefetchDto([
        { provider_thread_id: "thr-4", outcome: "cached" },
        { provider_thread_id: "thr-3", outcome: "fetched" },
      ]),
    );
    scheduler.onVisibleIdsChange(["thr-3"], newestFirst);
    await vi.advanceTimersByTimeAsync(0);
    expect(onNewBodies).toHaveBeenCalledWith(["thr-3"]);
  });

  it("swallows_prefetch_failures_without_breaking_the_scheduler", async () => {
    const onNewBodies = vi.fn();
    const scheduler = createThreadPrefetch("acc-1", {
      prefetch,
      debounceMs: 0,
      onNewBodies,
    });
    prefetch.mockRejectedValue({ code: "quota", message: "backpressure" });
    scheduler.onVisibleIdsChange(["thr-4"], newestFirst);
    await vi.advanceTimersByTimeAsync(0);
    expect(onNewBodies).not.toHaveBeenCalled();
    prefetch.mockResolvedValue(prefetchDto([]));
    scheduler.onVisibleIdsChange(["thr-3"], newestFirst);
    await vi.advanceTimersByTimeAsync(0);
    expect(prefetch).toHaveBeenCalledTimes(2);
  });

  it("holds_the_pending_batch_while_a_prefetch_is_in_flight", async () => {
    let resolveFirst: (dto: ThreadPrefetchDto) => void = () => {};
    prefetch.mockReturnValue(
      new Promise<ThreadPrefetchDto>((resolve) => {
        resolveFirst = resolve;
      }),
    );
    const scheduler = createThreadPrefetch("acc-1", {
      prefetch,
      debounceMs: 0,
    });
    scheduler.onVisibleIdsChange(["thr-4"], newestFirst);
    await vi.advanceTimersByTimeAsync(0);
    expect(prefetch).toHaveBeenCalledTimes(1);

    scheduler.onVisibleIdsChange(["thr-3"], newestFirst);
    await vi.advanceTimersByTimeAsync(0);
    expect(prefetch).toHaveBeenCalledTimes(1);

    resolveFirst(prefetchDto([]));
    await vi.advanceTimersByTimeAsync(0);
    expect(prefetch).toHaveBeenCalledTimes(2);
    expect(prefetch).toHaveBeenLastCalledWith("acc-1", [
      "thr-3",
      "thr-2",
      "thr-1",
      "thr-0",
    ]);
  });

  it("rejecting_the_in_flight_prefetch_releases_the_guard_and_flushes_the_pending_batch", async () => {
    let rejectFirst: (reason: Error) => void = () => {};
    const first = new Promise<ThreadPrefetchDto>((_, reject) => {
      rejectFirst = reject;
    });
    prefetch.mockReturnValueOnce(first).mockResolvedValueOnce(
      prefetchDto([{ provider_thread_id: "thr-3", outcome: "fetched" }]),
    );
    const onNewBodies = vi.fn();
    const scheduler = createThreadPrefetch("acc-1", {
      prefetch,
      debounceMs: 0,
      onNewBodies,
    });
    scheduler.onVisibleIdsChange(["thr-4"], newestFirst);
    await vi.advanceTimersByTimeAsync(0);
    expect(prefetch).toHaveBeenCalledTimes(1);

    scheduler.onVisibleIdsChange(["thr-3"], newestFirst);
    await vi.advanceTimersByTimeAsync(0);
    expect(prefetch).toHaveBeenCalledTimes(1);

    rejectFirst(new Error("quota"));
    await vi.advanceTimersByTimeAsync(0);
    expect(prefetch).toHaveBeenCalledTimes(2);
    expect(prefetch).toHaveBeenLastCalledWith("acc-1", [
      "thr-3",
      "thr-2",
      "thr-1",
      "thr-0",
    ]);
    expect(onNewBodies).toHaveBeenCalledWith(["thr-3"]);
  });

  it("cancel_during_flight_does_not_resurrect_the_dropped_batch", async () => {
    let resolveFirst: (dto: ThreadPrefetchDto) => void = () => {};
    prefetch.mockReturnValueOnce(
      new Promise<ThreadPrefetchDto>((resolve) => {
        resolveFirst = resolve;
      }),
    );
    const scheduler = createThreadPrefetch("acc-1", {
      prefetch,
      debounceMs: 0,
    });
    scheduler.onVisibleIdsChange(["thr-4"], newestFirst);
    await vi.advanceTimersByTimeAsync(0);
    expect(prefetch).toHaveBeenCalledTimes(1);

    scheduler.onVisibleIdsChange(["thr-3"], newestFirst);
    await vi.advanceTimersByTimeAsync(0);
    expect(prefetch).toHaveBeenCalledTimes(1);

    scheduler.cancel();
    resolveFirst(prefetchDto([]));
    await vi.advanceTimersByTimeAsync(0);
    expect(prefetch).toHaveBeenCalledTimes(1);

    // The guard released with the in-flight call, so later scrolls still flow.
    scheduler.onVisibleIdsChange(["thr-2"], newestFirst);
    await vi.advanceTimersByTimeAsync(0);
    expect(prefetch).toHaveBeenCalledTimes(2);
    expect(prefetch).toHaveBeenLastCalledWith("acc-1", [
      "thr-2",
      "thr-1",
      "thr-0",
    ]);
  });

  it("a_synchronously_thrown_prefetch_dep_does_not_wedge_the_in_flight_guard", async () => {
    prefetch.mockImplementationOnce(() => {
      throw new Error("ipc bridge blew up");
    });
    const scheduler = createThreadPrefetch("acc-1", {
      prefetch,
      debounceMs: 0,
    });
    scheduler.onVisibleIdsChange(["thr-4"], newestFirst);
    await vi.advanceTimersByTimeAsync(0);
    expect(prefetch).toHaveBeenCalledTimes(1);

    scheduler.onVisibleIdsChange(["thr-3"], newestFirst);
    await vi.advanceTimersByTimeAsync(0);
    expect(prefetch).toHaveBeenCalledTimes(2);
    expect(prefetch).toHaveBeenLastCalledWith("acc-1", [
      "thr-3",
      "thr-2",
      "thr-1",
      "thr-0",
    ]);
  });

  it("cancel_drops_the_pending_batch", async () => {
    const scheduler = createThreadPrefetch("acc-1", {
      prefetch,
      debounceMs: PREFETCH_DEBOUNCE_MS,
    });
    scheduler.onVisibleIdsChange(["thr-4"], newestFirst);
    scheduler.cancel();
    await vi.advanceTimersByTimeAsync(PREFETCH_DEBOUNCE_MS);
    expect(prefetch).not.toHaveBeenCalled();
  });
});