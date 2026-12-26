import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("./ipc/client", () => ({
  listAccounts: vi.fn(),
  addGmailAccount: vi.fn(),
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

import { addGmailAccount, listAccounts } from "./ipc/client";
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
    vi.mocked(listAccounts).mockResolvedValue([]);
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