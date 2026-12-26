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
});

vi.mock("./ipc/client", () => ({
  listAccounts: vi.fn(),
  addGmailAccount: vi.fn(),
  listThreads: vi.fn(),
  prefetchThreadBodies: vi.fn(),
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
  listAccounts,
  listThreads,
} from "./ipc/client";
import { App } from "./App";

const account = {
  id: "acc-1",
  provider: "gmail" as const,
  email: "reader@example.com",
  display_name: "Reader",
  status: "connected" as const,
};

describe("App", () => {
  afterEach(cleanup);

  beforeEach(() => {
    vi.mocked(listAccounts).mockReset();
    vi.mocked(addGmailAccount).mockReset();
    vi.mocked(listThreads).mockReset();
    vi.mocked(listAccounts).mockResolvedValue([]);
    vi.mocked(listThreads).mockResolvedValue({ items: [], next_cursor: null });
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
      items: [
        {
          id: "thr-1",
          provider_thread_id: "prov-1",
          subject: "Hello there",
          snippet: "First lines…",
          senders: ["sender@example.com"],
          latest_date_ms: 1_700_000_000_000,
          unread_count: 1,
        },
      ],
      next_cursor: null,
    });
    render(<App />);
    const row = await screen.findByTestId("thread-row");
    expect(row.dataset.threadId).toBe("prov-1");
    expect(listThreads).toHaveBeenCalledWith(account.id, null);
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