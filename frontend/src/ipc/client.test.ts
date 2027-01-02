import { invoke } from "@tauri-apps/api/core";
import { beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

import {
  addGmailAccount,
  asAccountError,
  fetchThreadBodies,
  listAccounts,
  prefetchThreadBodies,
  reconnectAccount,
} from "./client";

const invokeMock = vi.mocked(invoke);

describe("ipc client", () => {
  beforeEach(() => {
    invokeMock.mockReset();
  });

  it("listAccounts_invokes_account_list", async () => {
    invokeMock.mockResolvedValue([]);
    await listAccounts();
    expect(invokeMock).toHaveBeenCalledWith("account_list");
  });

  it("addGmailAccount_invokes_account_add_gmail", async () => {
    invokeMock.mockResolvedValue({});
    await addGmailAccount();
    expect(invokeMock).toHaveBeenCalledWith("account_add_gmail");
  });

  it("reconnectAccount_passes_camel_case_account_id", async () => {
    invokeMock.mockResolvedValue({});
    await reconnectAccount("acc-1");
    expect(invokeMock).toHaveBeenCalledWith("account_reconnect", {
      accountId: "acc-1",
    });
  });

  it("prefetchThreadBodies_invokes_thread_prefetch_with_camel_case_args", async () => {
    invokeMock.mockResolvedValue({ entries: [], error: null });
    await prefetchThreadBodies("acc-1", ["thr-2", "thr-1"]);
    expect(invokeMock).toHaveBeenCalledWith("thread_prefetch", {
      accountId: "acc-1",
      providerThreadIds: ["thr-2", "thr-1"],
    });
  });

  it("fetchThreadBodies_invokes_thread_fetch_bodies_with_camel_case_args", async () => {
    invokeMock.mockResolvedValue({
      account_id: "acc-1",
      provider_thread_id: "thr-1",
      outcome: "fetched",
      messages: 1,
    });
    await fetchThreadBodies("acc-1", "thr-1");
    expect(invokeMock).toHaveBeenCalledWith("thread_fetch_bodies", {
      accountId: "acc-1",
      providerThreadId: "thr-1",
    });
  });

  it("asAccountError_extracts_code_and_message", () => {
    expect(
      asAccountError({ code: "missing_client_id", message: "nope" }),
    ).toEqual({ code: "missing_client_id", message: "nope" });
  });

  it("asAccountError_falls_back_for_unknown_shapes", () => {
    expect(asAccountError("boom")).toEqual({
      code: "unknown_error",
      message: "boom",
    });
    expect(asAccountError({ code: 42, message: "nope" })).toEqual({
      code: "unknown_error",
      message: "[object Object]",
    });
  });
});