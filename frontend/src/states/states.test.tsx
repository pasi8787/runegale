import {
  act,
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
} from "@testing-library/react";
import {
  afterEach,
  beforeAll,
  beforeEach,
  describe,
  expect,
  it,
  vi,
} from "vitest";

// jsdom reports zero-height elements, which would make the virtualized
// thread list believe nothing is visible and render no rows.
beforeAll(() => {
  Object.defineProperty(HTMLElement.prototype, "clientHeight", {
    configurable: true,
    get() {
      return 400;
    },
  });
  Object.defineProperty(HTMLElement.prototype, "clientWidth", {
    configurable: true,
    get() {
      return 320;
    },
  });
});

vi.mock("../ipc/client", () => ({
  listAccounts: vi.fn(),
  addGmailAccount: vi.fn(),
  listThreads: vi.fn(),
  prefetchThreadBodies: vi.fn(),
  reconnectAccount: vi.fn(),
  checkNow: vi.fn(),
  onSyncProgress: vi.fn(),
  onAccountStatus: vi.fn(),
  asAccountError: (error: unknown) => {
    if (
      typeof error === "object" &&
      error !== null &&
      "code" in error &&
      "message" in error
    ) {
      return error as { code: string; message: string };
    }
    return { code: "unknown", message: String(error) };
  },
}));

import {
  addGmailAccount,
  checkNow,
  listAccounts,
  listThreads,
  onAccountStatus,
  onSyncProgress,
  reconnectAccount,
  type AccountStatusEvent,
  type SyncProgressEvent,
} from "../ipc/client";
import { App } from "../App";
import { PROGRESS_REFRESH_INTERVAL_MS } from "../progressRefresh";
import { AccountError } from "./AccountError";

const account = {
  id: "acc-1",
  provider: "gmail" as const,
  email: "reader@example.com",
  display_name: "Reader",
  status: "connected" as const,
};

const brokenAccount = {
  id: "acc-broken",
  provider: "gmail" as const,
  email: "revoked@example.com",
  display_name: "Revoked",
  status: "reauth_required" as const,
};

const threadItem = {
  id: "thr-1",
  provider_thread_id: "prov-1",
  subject: "Hello there",
  snippet: "First lines…",
  senders: ["sender@example.com"],
  latest_date_ms: 1_700_000_000_000,
  unread_count: 1,
  sync_order: 0,
};

let accountStatusHandler: ((payload: AccountStatusEvent) => void) | undefined;
let syncProgressHandler: ((payload: SyncProgressEvent) => void) | undefined;

describe("UI states", () => {
  afterEach(cleanup);

  beforeEach(() => {
    vi.mocked(listAccounts).mockReset();
    vi.mocked(addGmailAccount).mockReset();
    vi.mocked(listThreads).mockReset();
    vi.mocked(reconnectAccount).mockReset();
    vi.mocked(onSyncProgress).mockReset();
    vi.mocked(onAccountStatus).mockReset();
    vi.mocked(checkNow).mockResolvedValue({ account_id: "", outcome: "ok" });
    accountStatusHandler = undefined;
    syncProgressHandler = undefined;
    vi.mocked(listAccounts).mockResolvedValue([]);
    vi.mocked(listThreads).mockResolvedValue({
      items: [],
      next_cursor: null,
    });
    vi.mocked(onAccountStatus).mockImplementation(async (handler) => {
      accountStatusHandler = handler;
      return () => {};
    });
    vi.mocked(onSyncProgress).mockImplementation(async (handler) => {
      syncProgressHandler = handler;
      return () => {};
    });
  });

  it("first_run_shows_add_account_flow_when_no_accounts", async () => {
    vi.mocked(addGmailAccount).mockResolvedValue(account);
    render(<App />);
    await waitFor(() =>
      expect(screen.getByTestId("no-accounts")).toBeTruthy(),
    );
    fireEvent.click(screen.getByTestId("add-gmail-account"));
    await waitFor(() =>
      expect(screen.getByTestId("account-list").textContent).toContain(
        "reader@example.com",
      ),
    );
    expect(screen.queryByTestId("no-accounts")).toBeNull();
  });

  it("sync_progress_renders_phase_and_counts_from_event", async () => {
    vi.mocked(listAccounts).mockResolvedValue([account]);
    render(<App />);
    await waitFor(() =>
      expect(screen.getByTestId("account-list").textContent).toContain(
        "reader@example.com",
      ),
    );
    act(() => {
      accountStatusHandler?.({ account_id: "acc-1", status: "syncing" });
    });
    act(() => {
      syncProgressHandler?.({
        phase: "profile_labels",
        fetched: 3,
        total_estimate: 10,
      });
    });
    await waitFor(() =>
      expect(screen.getByTestId("sync-progress")).toBeTruthy(),
    );
    expect(screen.getByTestId("sync-progress-detail").textContent).toContain(
      "Loading profiles and labels",
    );
    expect(screen.getByTestId("sync-progress-detail").textContent).toContain(
      "3 of 10",
    );
  });

  it("offline_banner_shown_and_cached_reading_unaffected", async () => {
    vi.mocked(listAccounts).mockResolvedValue([account]);
    vi.mocked(listThreads).mockResolvedValue({
      items: [threadItem],
      next_cursor: null,
    });
    render(<App />);
    await waitFor(() => expect(screen.getByTestId("thread-row")).toBeTruthy());
    expect(screen.queryByTestId("offline-banner")).toBeNull();
    fireEvent(window, new Event("offline"));
    await waitFor(() =>
      expect(screen.getByTestId("offline-banner")).toBeTruthy(),
    );
    expect(screen.getByTestId("thread-row")).toBeTruthy();
    fireEvent.click(screen.getByTestId("offline-check-now"));
    expect(checkNow).toHaveBeenCalledWith("acc-1");
    // check_now answers via IPC without a status event, so the click must
    // refresh the open list on resolve.
    await waitFor(() => expect(listThreads).toHaveBeenCalledTimes(2));
    expect(listThreads).toHaveBeenLastCalledWith("acc-1", null);
  });

  it("account_error_shows_catalog_text_and_reconnect_action", async () => {
    vi.mocked(listAccounts).mockResolvedValue([brokenAccount]);
    render(<App />);
    await waitFor(() =>
      expect(screen.getByTestId("account-error")).toBeTruthy(),
    );
    expect(screen.getByTestId("account-error-text").textContent).toContain(
      "Sign-in for revoked@example.com expired or was revoked",
    );
    expect(screen.getByTestId("account-error-reconnect")).toBeTruthy();
  });

  it("reconnect_invokes_account_reconnect_for_that_account_only", async () => {
    vi.mocked(listAccounts).mockResolvedValue([brokenAccount, account]);
    vi.mocked(reconnectAccount).mockResolvedValue({
      ...brokenAccount,
      status: "connected",
    });
    render(<App />);
    await waitFor(() =>
      expect(screen.getByTestId("account-select-acc-broken")).toBeTruthy(),
    );
    fireEvent.click(screen.getByTestId("account-select-acc-broken"));
    await waitFor(() =>
      expect(screen.getByTestId("account-error")).toBeTruthy(),
    );
    fireEvent.click(screen.getByTestId("account-error-reconnect"));
    await waitFor(() =>
      expect(reconnectAccount).toHaveBeenCalledWith("acc-broken"),
    );
    expect(reconnectAccount).toHaveBeenCalledTimes(1);
    expect(screen.getByTestId("account-list").textContent).toContain(
      "reader@example.com",
    );
  });

  it("sync_view_clears_when_concurrent_syncs_finish_in_any_order", async () => {
    const otherAccount = {
      id: "acc-2",
      provider: "gmail" as const,
      email: "other@example.com",
      display_name: "Other",
      status: "connected" as const,
    };
    vi.mocked(listAccounts).mockResolvedValue([account, otherAccount]);
    render(<App />);
    await waitFor(() =>
      expect(screen.getByTestId("account-list").textContent).toContain(
        "other@example.com",
      ),
    );
    act(() => {
      accountStatusHandler?.({ account_id: "acc-1", status: "syncing" });
    });
    act(() => {
      syncProgressHandler?.({
        phase: "thread_index",
        fetched: 5,
        total_estimate: 10,
      });
    });
    act(() => {
      accountStatusHandler?.({ account_id: "acc-2", status: "syncing" });
    });
    // acc-1 finishes while the ref tracks acc-2: its map entry must still
    // clear, otherwise sync_in_progress sticks on a stale entry.
    act(() => {
      accountStatusHandler?.({ account_id: "acc-1", status: "up_to_date" });
    });
    act(() => {
      accountStatusHandler?.({ account_id: "acc-2", status: "up_to_date" });
    });
    await waitFor(() =>
      expect(screen.queryByTestId("sync-progress")).toBeNull(),
    );
    const listText = screen.getByTestId("account-list").textContent ?? "";
    expect(listText).toContain("(Up to date)");
    expect(listText).not.toContain("(Syncing…)");
  });

  it("thread_list_refreshes_when_sync_completes_for_open_account", async () => {
    vi.mocked(listAccounts).mockResolvedValue([account]);
    vi.mocked(listThreads)
      .mockResolvedValueOnce({ items: [], next_cursor: null })
      .mockResolvedValue({ items: [threadItem], next_cursor: null });
    render(<App />);
    await waitFor(() =>
      expect(screen.getByTestId("account-list").textContent).toContain(
        "reader@example.com",
      ),
    );
    await waitFor(() =>
      expect(screen.getByTestId("empty-location")).toBeTruthy(),
    );
    act(() => {
      accountStatusHandler?.({ account_id: "acc-1", status: "up_to_date" });
    });
    await waitFor(() => expect(screen.getByTestId("thread-row")).toBeTruthy());
    expect(listThreads).toHaveBeenCalledTimes(2);
    expect(listThreads).toHaveBeenLastCalledWith("acc-1", null);
  });

  it("refresh_follows_the_selection_after_an_account_switch", async () => {
    const otherAccount = {
      id: "acc-2",
      provider: "gmail" as const,
      email: "other@example.com",
      display_name: "Other",
      status: "connected" as const,
    };
    vi.mocked(listAccounts).mockResolvedValue([account, otherAccount]);
    render(<App />);
    await waitFor(() =>
      expect(screen.getByTestId("account-list").textContent).toContain(
        "other@example.com",
      ),
    );
    fireEvent.click(screen.getByTestId("account-select-acc-2"));
    await waitFor(() => expect(listThreads).toHaveBeenCalledTimes(2));
    expect(listThreads).toHaveBeenLastCalledWith("acc-2", null);
    act(() => {
      accountStatusHandler?.({ account_id: "acc-2", status: "up_to_date" });
    });
    await waitFor(() => expect(listThreads).toHaveBeenCalledTimes(3));
    expect(listThreads).toHaveBeenLastCalledWith("acc-2", null);
  });

  it("sync_completion_for_another_account_does_not_refresh_open_list", async () => {
    const otherAccount = {
      id: "acc-2",
      provider: "gmail" as const,
      email: "other@example.com",
      display_name: "Other",
      status: "connected" as const,
    };
    vi.mocked(listAccounts).mockResolvedValue([account, otherAccount]);
    render(<App />);
    await waitFor(() =>
      expect(screen.getByTestId("account-list").textContent).toContain(
        "other@example.com",
      ),
    );
    act(() => {
      accountStatusHandler?.({ account_id: "acc-2", status: "up_to_date" });
    });
    expect(listThreads).toHaveBeenCalledTimes(1);
  });

  it("sidebar_shows_localized_status_text_not_raw_enum", async () => {
    vi.mocked(listAccounts).mockResolvedValue([account]);
    render(<App />);
    await waitFor(() =>
      expect(screen.getByTestId("account-list").textContent).toContain(
        "(Connected)",
      ),
    );
    expect(
      screen.getByTestId("account-list").textContent,
    ).not.toContain("(connected)");
  });

  it("missing_error_code_falls_back_to_english_not_blank", () => {
    render(
      <AccountError
        accountEmail="reader@example.com"
        errorCode="not_in_catalog"
        onReconnect={() => {}}
      />,
    );
    const text = screen.getByTestId("account-error-text").textContent;
    expect(text?.trim()).not.toBe("");
    expect(text).toContain("not_in_catalog");
  });

  it("progress_events_stream_rows_while_initial_sync_is_running", async () => {
    vi.mocked(listAccounts).mockResolvedValue([account]);
    vi.mocked(listThreads)
      .mockResolvedValueOnce({ items: [], next_cursor: null })
      .mockResolvedValue({ items: [threadItem], next_cursor: null });
    render(<App />);
    await waitFor(() =>
      expect(screen.getByTestId("account-list").textContent).toContain(
        "reader@example.com",
      ),
    );
    await waitFor(() =>
      expect(screen.getByTestId("empty-location")).toBeTruthy(),
    );
    vi.useFakeTimers();
    try {
      act(() => {
        accountStatusHandler?.({ account_id: "acc-1", status: "syncing" });
      });
      act(() => {
        syncProgressHandler?.({
          phase: "thread_index",
          fetched: 120,
          total_estimate: 5_000,
        });
      });
      // The list is still unpopulated, so sync blocks the view (#65).
      expect(screen.getByTestId("sync-progress")).toBeTruthy();
      expect(screen.queryByTestId("thread-row")).toBeNull();
      // Progress alone does not refetch: the refresh waits for the
      // trailing edge of the throttle window.
      expect(listThreads).toHaveBeenCalledTimes(1);
      await act(async () => {
        vi.advanceTimersByTime(PROGRESS_REFRESH_INTERVAL_MS);
      });
      // The refreshed page streams in while the sync is still running.
      expect(listThreads).toHaveBeenCalledTimes(2);
      expect(listThreads).toHaveBeenLastCalledWith("acc-1", null);
      expect(screen.getByTestId("thread-row")).toBeTruthy();
      expect(screen.queryByTestId("sync-progress")).toBeNull();
      // Sync is still in progress: a later window refreshes again.
      act(() => {
        syncProgressHandler?.({
          phase: "thread_metadata",
          fetched: 1,
          total_estimate: 5_000,
        });
      });
      await act(async () => {
        vi.advanceTimersByTime(PROGRESS_REFRESH_INTERVAL_MS);
      });
      expect(listThreads).toHaveBeenCalledTimes(3);
    } finally {
      vi.useRealTimers();
    }
  });

  it("a_progress_event_burst_collapses_into_a_single_list_refresh", async () => {
    vi.mocked(listAccounts).mockResolvedValue([account]);
    vi.mocked(listThreads).mockResolvedValue({
      items: [threadItem],
      next_cursor: null,
    });
    render(<App />);
    await waitFor(() => expect(screen.getByTestId("thread-row")).toBeTruthy());
    vi.useFakeTimers();
    try {
      act(() => {
        accountStatusHandler?.({ account_id: "acc-1", status: "syncing" });
      });
      // A phase-B/C burst: many events inside one window…
      act(() => {
        for (let i = 0; i < 50; i += 1) {
          syncProgressHandler?.({
            phase: "thread_index",
            fetched: i,
            total_estimate: 5_000,
          });
        }
      });
      // …collapse into a single refresh at the trailing edge, not 50.
      expect(listThreads).toHaveBeenCalledTimes(1);
      await act(async () => {
        vi.advanceTimersByTime(PROGRESS_REFRESH_INTERVAL_MS);
      });
      expect(listThreads).toHaveBeenCalledTimes(2);
      // A later burst schedules exactly one more.
      act(() => {
        for (let i = 0; i < 50; i += 1) {
          syncProgressHandler?.({
            phase: "thread_metadata",
            fetched: i,
            total_estimate: 5_000,
          });
        }
      });
      await act(async () => {
        vi.advanceTimersByTime(PROGRESS_REFRESH_INTERVAL_MS);
      });
      expect(listThreads).toHaveBeenCalledTimes(3);
      // With the stream stopped, nothing refreshes on its own.
      await act(async () => {
        vi.advanceTimersByTime(10 * PROGRESS_REFRESH_INTERVAL_MS);
      });
      expect(listThreads).toHaveBeenCalledTimes(3);
    } finally {
      vi.useRealTimers();
    }
  });

  it("progress_for_another_syncing_account_does_not_refresh_open_list", async () => {
    const otherAccount = {
      id: "acc-2",
      provider: "gmail" as const,
      email: "other@example.com",
      display_name: "Other",
      status: "connected" as const,
    };
    vi.mocked(listAccounts).mockResolvedValue([account, otherAccount]);
    render(<App />);
    await waitFor(() =>
      expect(screen.getByTestId("account-list").textContent).toContain(
        "other@example.com",
      ),
    );
    vi.useFakeTimers();
    try {
      act(() => {
        accountStatusHandler?.({ account_id: "acc-2", status: "syncing" });
      });
      act(() => {
        syncProgressHandler?.({
          phase: "thread_index",
          fetched: 5,
          total_estimate: 10,
        });
      });
      await act(async () => {
        vi.advanceTimersByTime(10 * PROGRESS_REFRESH_INTERVAL_MS);
      });
      // Only the open account's initial fetch happened; acc-2's progress
      // must not schedule a refresh of acc-1's list.
      expect(listThreads).toHaveBeenCalledTimes(1);
      expect(listThreads).toHaveBeenLastCalledWith("acc-1", null);
    } finally {
      vi.useRealTimers();
    }
  });

  it("progress_refresh_stands_down_once_more_pages_are_loaded", async () => {
    const cursor = {
      latest_date_ms: threadItem.latest_date_ms,
      sync_order: threadItem.sync_order,
    };
    vi.mocked(listAccounts).mockResolvedValue([account]);
    vi.mocked(listThreads)
      .mockResolvedValueOnce({ items: [threadItem], next_cursor: cursor })
      .mockResolvedValue({
        items: [{ ...threadItem, id: "thr-2", provider_thread_id: "prov-2" }],
        next_cursor: null,
      });
    render(<App />);
    await waitFor(() => expect(screen.getByTestId("thread-row")).toBeTruthy());
    // Scrolling near the end pages in more rows.
    fireEvent.scroll(screen.getByTestId("thread-list-scroll"));
    await waitFor(() => expect(listThreads).toHaveBeenCalledTimes(2));
    await waitFor(() =>
      expect(screen.getAllByTestId("thread-row")).toHaveLength(2),
    );
    vi.useFakeTimers();
    try {
      act(() => {
        accountStatusHandler?.({ account_id: "acc-1", status: "syncing" });
      });
      act(() => {
        syncProgressHandler?.({
          phase: "thread_metadata",
          fetched: 1,
          total_estimate: 10,
        });
      });
      await act(async () => {
        vi.advanceTimersByTime(10 * PROGRESS_REFRESH_INTERVAL_MS);
      });
      // The list was extended past page 1, so progress refreshes stand
      // down instead of collapsing it back to the first page.
      expect(listThreads).toHaveBeenCalledTimes(2);
      expect(screen.getAllByTestId("thread-row")).toHaveLength(2);
    } finally {
      vi.useRealTimers();
    }
  });

  it("up_to_date_supersedes_a_pending_progress_refresh", async () => {
    vi.mocked(listAccounts).mockResolvedValue([account]);
    vi.mocked(listThreads).mockResolvedValue({
      items: [threadItem],
      next_cursor: null,
    });
    render(<App />);
    await waitFor(() => expect(screen.getByTestId("thread-row")).toBeTruthy());
    vi.useFakeTimers();
    try {
      act(() => {
        accountStatusHandler?.({ account_id: "acc-1", status: "syncing" });
      });
      act(() => {
        syncProgressHandler?.({
          phase: "thread_index",
          fetched: 1,
          total_estimate: 10,
        });
      });
      // The sync ends while the trailing edge is still pending; the
      // up_to_date refresh already landed the latest rows.
      act(() => {
        accountStatusHandler?.({ account_id: "acc-1", status: "up_to_date" });
      });
      expect(listThreads).toHaveBeenCalledTimes(2);
      await act(async () => {
        vi.advanceTimersByTime(PROGRESS_REFRESH_INTERVAL_MS);
      });
      // The stale timer must stand down at fire time instead of
      // refetching on top of the completion refresh.
      expect(listThreads).toHaveBeenCalledTimes(2);
      expect(listThreads).toHaveBeenLastCalledWith("acc-1", null);
    } finally {
      vi.useRealTimers();
    }
  });

  it("progress_refresh_stands_down_when_the_selection_moves_before_it_fires", async () => {
    const otherAccount = {
      id: "acc-2",
      provider: "gmail" as const,
      email: "other@example.com",
      display_name: "Other",
      status: "connected" as const,
    };
    vi.mocked(listAccounts).mockResolvedValue([account, otherAccount]);
    render(<App />);
    await waitFor(() =>
      expect(screen.getByTestId("account-list").textContent).toContain(
        "other@example.com",
      ),
    );
    vi.useFakeTimers();
    try {
      act(() => {
        accountStatusHandler?.({ account_id: "acc-1", status: "syncing" });
      });
      act(() => {
        syncProgressHandler?.({
          phase: "thread_index",
          fetched: 1,
          total_estimate: 10,
        });
      });
      // The user moves to another account while the trailing edge is
      // pending; the open-account check happens at fire time.
      act(() => {
        fireEvent.click(screen.getByTestId("account-select-acc-2"));
      });
      expect(listThreads).toHaveBeenCalledTimes(2);
      await act(async () => {
        vi.advanceTimersByTime(PROGRESS_REFRESH_INTERVAL_MS);
      });
      // The stale refresh stands down instead of refetching acc-1's list
      // behind the new selection.
      expect(listThreads).toHaveBeenCalledTimes(2);
      expect(listThreads).toHaveBeenLastCalledWith("acc-2", null);
    } finally {
      vi.useRealTimers();
    }
  });

  it("unmounting_cancels_a_pending_progress_refresh", async () => {
    vi.mocked(listAccounts).mockResolvedValue([account]);
    render(<App />);
    await waitFor(() =>
      expect(screen.getByTestId("account-list").textContent).toContain(
        "reader@example.com",
      ),
    );
    vi.useFakeTimers();
    try {
      act(() => {
        accountStatusHandler?.({ account_id: "acc-1", status: "syncing" });
      });
      act(() => {
        syncProgressHandler?.({
          phase: "thread_index",
          fetched: 1,
          total_estimate: 10,
        });
      });
      expect(listThreads).toHaveBeenCalledTimes(1);
      cleanup();
      await act(async () => {
        vi.advanceTimersByTime(PROGRESS_REFRESH_INTERVAL_MS);
      });
      // Unmount must drop the pending timer; nothing may refetch after it.
      expect(listThreads).toHaveBeenCalledTimes(1);
    } finally {
      vi.useRealTimers();
    }
  });
});