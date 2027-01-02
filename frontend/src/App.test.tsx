import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";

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
  // Every element spans the viewport, so collectThreadIds() sees the
  // rendered rows as visible and the scroll prefetch has work to do.
  Object.defineProperty(Element.prototype, "getBoundingClientRect", {
    configurable: true,
    value() {
      return {
        top: 0,
        left: 0,
        right: 320,
        bottom: 400,
        width: 320,
        height: 400,
        x: 0,
        y: 0,
        toJSON: () => ({}),
      };
    },
  });
});

vi.mock("./ipc/client", () => ({
  listAccounts: vi.fn(),
  addGmailAccount: vi.fn(),
  getThread: vi.fn(),
  listThreads: vi.fn(),
  prefetchThreadBodies: vi.fn(),
  fetchThreadBodies: vi.fn(),
  reconnectAccount: vi.fn(),
  checkNow: vi.fn(),
  onSyncProgress: vi.fn(() => Promise.resolve(() => {})),
  onAccountStatus: vi.fn(() => Promise.resolve(() => {})),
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
  fetchThreadBodies,
  getThread,
  listAccounts,
  listThreads,
  prefetchThreadBodies,
  reconnectAccount,
  checkNow,
  onSyncProgress,
  onAccountStatus,
  type ThreadBodiesDto,
} from "./ipc/client";
import { App } from "./App";

const account = {
  id: "acc-1",
  provider: "gmail" as const,
  email: "reader@example.com",
  display_name: "Reader",
  status: "connected" as const,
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

const threadsStoreError = {
  code: "threads_list_store_failed",
  message: "thread list could not be read from local storage",
};

describe("App", () => {
  afterEach(cleanup);

  beforeEach(() => {
    vi.mocked(listAccounts).mockReset();
    vi.mocked(addGmailAccount).mockReset();
    vi.mocked(getThread).mockReset();
    vi.mocked(listThreads).mockReset();
    vi.mocked(prefetchThreadBodies).mockReset();
    vi.mocked(fetchThreadBodies).mockReset();
    vi.mocked(reconnectAccount).mockReset();
    vi.mocked(checkNow).mockReset();
    vi.mocked(checkNow).mockResolvedValue({ account_id: "", outcome: "ok" });
    vi.mocked(onSyncProgress).mockClear();
    vi.mocked(onAccountStatus).mockClear();
    vi.mocked(onSyncProgress).mockResolvedValue(() => {});
    vi.mocked(onAccountStatus).mockResolvedValue(() => {});
    vi.mocked(listAccounts).mockResolvedValue([]);
    vi.mocked(getThread).mockResolvedValue([]);
    vi.mocked(listThreads).mockResolvedValue({ items: [], next_cursor: null });
    vi.mocked(prefetchThreadBodies).mockResolvedValue({
      entries: [],
      error: null,
    });
    vi.mocked(fetchThreadBodies).mockResolvedValue({
      account_id: "acc-1",
      provider_thread_id: "prov-1",
      outcome: "fetched",
      messages: 1,
    });
  });

  it("renders_three_pane_skeleton", async () => {
    render(<App />);
    expect(screen.getByTestId("sidebar")).toBeTruthy();
    expect(screen.getByTestId("thread-list")).toBeTruthy();
    expect(screen.getByTestId("reading-pane")).toBeTruthy();
    await waitFor(() =>
      expect(screen.getByTestId("add-gmail-account")).toBeTruthy(),
    );
  });

  it("first_run_shows_add_gmail_account_button_when_no_accounts", async () => {
    render(<App />);
    await waitFor(() =>
      expect(screen.getByTestId("add-gmail-account")).toBeTruthy(),
    );
  });

  it("connect_button_lists_account_with_email_and_hides_button", async () => {
    vi.mocked(addGmailAccount).mockResolvedValue(account);
    render(<App />);
    fireEvent.click(await screen.findByTestId("add-gmail-account"));
    await waitFor(() =>
      expect(screen.getByTestId("account-list").textContent).toContain(
        "reader@example.com",
      ),
    );
    expect(screen.queryByTestId("add-gmail-account")).toBeNull();
  });

  it("active_account_loads_thread_rows_into_the_middle_pane", async () => {
    vi.mocked(listAccounts).mockResolvedValue([account]);
    vi.mocked(listThreads).mockResolvedValue({
      items: [threadItem],
      next_cursor: null,
    });
    render(<App />);
    const row = await screen.findByTestId("thread-row");
    expect(row.dataset.threadId).toBe("prov-1");
    expect(listThreads).toHaveBeenCalledWith(account.id, null);
  });

  it("initial_fetch_failure_shows_error_and_never_the_empty_state", async () => {
    vi.mocked(listAccounts).mockResolvedValue([account]);
    vi.mocked(listThreads).mockRejectedValue(threadsStoreError);
    render(<App />);
    await waitFor(() =>
      expect(screen.getByTestId("thread-list-error").textContent).toContain(
        threadsStoreError.code,
      ),
    );
    expect(screen.queryByTestId("empty-location")).toBeNull();
    expect(screen.queryByTestId("thread-row")).toBeNull();
  });

  it("retry_button_reloads_threads_and_clears_the_error", async () => {
    vi.mocked(listAccounts).mockResolvedValue([account]);
    vi.mocked(listThreads)
      .mockRejectedValueOnce(threadsStoreError)
      .mockResolvedValueOnce({ items: [threadItem], next_cursor: null });
    render(<App />);
    fireEvent.click(await screen.findByTestId("thread-list-retry"));
    const row = await screen.findByTestId("thread-row");
    expect(row.dataset.threadId).toBe("prov-1");
    expect(screen.queryByTestId("thread-list-error")).toBeNull();
    expect(listThreads).toHaveBeenCalledTimes(2);
  });

  it("load_more_failure_surfaces_an_error_with_retry_instead_of_being_swallowed", async () => {
    const cursor = {
      latest_date_ms: threadItem.latest_date_ms,
      sync_order: threadItem.sync_order,
    };
    vi.mocked(listAccounts).mockResolvedValue([account]);
    vi.mocked(listThreads)
      .mockResolvedValueOnce({ items: [threadItem], next_cursor: cursor })
      .mockRejectedValueOnce(threadsStoreError);
    render(<App />);
    await screen.findByTestId("thread-row");
    fireEvent.scroll(screen.getByTestId("thread-list-scroll"));
    await waitFor(() =>
      expect(listThreads).toHaveBeenLastCalledWith(account.id, null, cursor),
    );
    await waitFor(() =>
      expect(screen.getByTestId("thread-list-error").textContent).toContain(
        threadsStoreError.code,
      ),
    );
    expect(screen.getByTestId("thread-list-retry")).toBeTruthy();
  });

  it("load_more_retry_button_refetches_the_cursor_and_keeps_loaded_pages", async () => {
    const cursor = {
      latest_date_ms: threadItem.latest_date_ms,
      sync_order: threadItem.sync_order,
    };
    vi.mocked(listAccounts).mockResolvedValue([account]);
    vi.mocked(listThreads)
      .mockResolvedValueOnce({ items: [threadItem], next_cursor: cursor })
      .mockRejectedValueOnce(threadsStoreError)
      .mockResolvedValueOnce({
        items: [{ ...threadItem, id: "thr-2", provider_thread_id: "prov-2" }],
        next_cursor: null,
      });
    render(<App />);
    await screen.findByTestId("thread-row");
    fireEvent.scroll(screen.getByTestId("thread-list-scroll"));
    await waitFor(() =>
      expect(screen.getByTestId("thread-list-error")).toBeTruthy(),
    );
    fireEvent.click(screen.getByTestId("thread-list-retry"));
    await waitFor(() =>
      expect(screen.queryByTestId("thread-list-error")).toBeNull(),
    );
    expect(listThreads).toHaveBeenLastCalledWith(account.id, null, cursor);
    expect(
      screen.getAllByTestId("thread-row").map((row) => row.dataset.threadId),
    ).toEqual(["prov-1", "prov-2"]);
  });

  it("successful_load_more_after_failure_clears_the_stale_error", async () => {
    const cursor = {
      latest_date_ms: threadItem.latest_date_ms,
      sync_order: threadItem.sync_order,
    };
    vi.mocked(listAccounts).mockResolvedValue([account]);
    vi.mocked(listThreads)
      .mockResolvedValueOnce({ items: [threadItem], next_cursor: cursor })
      .mockRejectedValueOnce(threadsStoreError)
      .mockResolvedValueOnce({
        items: [{ ...threadItem, id: "thr-2", provider_thread_id: "prov-2" }],
        next_cursor: null,
      });
    render(<App />);
    await screen.findByTestId("thread-row");
    fireEvent.scroll(screen.getByTestId("thread-list-scroll"));
    await waitFor(() =>
      expect(screen.getByTestId("thread-list-error").textContent).toContain(
        threadsStoreError.code,
      ),
    );
    fireEvent.scroll(screen.getByTestId("thread-list-scroll"));
    await waitFor(() =>
      expect(screen.queryByTestId("thread-list-error")).toBeNull(),
    );
    expect(
      screen.getAllByTestId("thread-row").map((row) => row.dataset.threadId),
    ).toEqual(["prov-1", "prov-2"]);
  });

  it("opening_a_thread_triggers_the_lazy_body_fetch_and_renders_it", async () => {
    vi.mocked(listAccounts).mockResolvedValue([account]);
    vi.mocked(listThreads).mockResolvedValue({
      items: [threadItem],
      next_cursor: null,
    });
    vi.mocked(getThread)
      .mockResolvedValueOnce([
        {
          id: "msg-1",
          senders: [],
          recipients: [],
          subject: "Hello there",
          date_ms: 1_700_000_000_000,
          snippet: "",
          status: "pending",
          body_html: null,
          body_plain: null,
          inline_images: [],
          attachments: [],
          raw_text: null,
        },
      ])
      .mockResolvedValue([
        {
          id: "msg-1",
          senders: [],
          recipients: [],
          subject: "Hello there",
          date_ms: 1_700_000_000_000,
          snippet: "",
          status: "parsed",
          body_html: "<p>fetched body</p>",
          body_plain: null,
          inline_images: [],
          attachments: [],
          raw_text: null,
        },
      ]);
    render(<App />);
    fireEvent.click(await screen.findByTestId("thread-row"));
    const frame = await screen.findByTestId("message-frame");
    expect(frame.getAttribute("srcdoc")).toContain("fetched body");
    expect(fetchThreadBodies).toHaveBeenCalledWith(account.id, "prov-1");
    expect(getThread).toHaveBeenCalledTimes(2);
  });

  it("prefetched_bodies_refresh_an_open_pane_without_reselection", async () => {
    vi.mocked(listAccounts).mockResolvedValue([account]);
    vi.mocked(listThreads).mockResolvedValue({
      items: [threadItem],
      next_cursor: null,
    });
    // The on-open fetch is still in flight; the prefetch batch is what
    // actually delivers the bodies, and the revision bump alone must
    // refresh the open pane.
    const openFetch = new Promise<ThreadBodiesDto>(() => {});
    vi.mocked(fetchThreadBodies).mockImplementation(() => openFetch);
    vi.mocked(prefetchThreadBodies).mockResolvedValue({
      entries: [
        {
          provider_thread_id: "prov-1",
          outcome: "fetched",
          messages: 1,
        },
      ],
      error: null,
    });
    vi.mocked(getThread)
      .mockResolvedValueOnce([
        {
          id: "msg-1",
          senders: [],
          recipients: [],
          subject: "Hello there",
          date_ms: 1_700_000_000_000,
          snippet: "",
          status: "pending",
          body_html: null,
          body_plain: null,
          inline_images: [],
          attachments: [],
          raw_text: null,
        },
      ])
      .mockResolvedValue([
        {
          id: "msg-1",
          senders: [],
          recipients: [],
          subject: "Hello there",
          date_ms: 1_700_000_000_000,
          snippet: "",
          status: "parsed",
          body_html: "<p>delivered by prefetch</p>",
          body_plain: null,
          inline_images: [],
          attachments: [],
          raw_text: null,
        },
      ]);
    render(<App />);
    fireEvent.click(await screen.findByTestId("thread-row"));
    await screen.findByTestId("message-pending");
    fireEvent.scroll(screen.getByTestId("thread-list-scroll"));
    const frame = await screen.findByTestId("message-frame", undefined, {
      timeout: 3000,
    });
    expect(frame.getAttribute("srcdoc")).toContain("delivered by prefetch");
    expect(prefetchThreadBodies).toHaveBeenCalledWith(account.id, ["prov-1"]);
    expect(getThread).toHaveBeenCalledTimes(2);
  });

  it("connect_failure_shows_error_code_without_crashing", async () => {
    vi.mocked(addGmailAccount).mockRejectedValue({
      code: "missing_client_id",
      message: "client id is not configured",
    });
    render(<App />);
    fireEvent.click(await screen.findByTestId("add-gmail-account"));
    await waitFor(() =>
      expect(screen.getByRole("alert").textContent).toContain(
        "missing_client_id",
      ),
    );
    expect(screen.getByTestId("add-gmail-account")).toBeTruthy();
  });
});