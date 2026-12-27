import { invoke } from "@tauri-apps/api/core";

export type Provider = "gmail" | "microsoft";

export type AccountStatus =
  | "connected"
  | "syncing"
  | "up_to_date"
  | "reauth_required"
  | "error";

export interface AccountDto {
  id: string;
  provider: Provider;
  email: string;
  display_name: string;
  status: AccountStatus;
}

export interface AccountError {
  code: string;
  message: string;
}

export function listAccounts(): Promise<AccountDto[]> {
  return invoke<AccountDto[]>("account_list");
}

export function addGmailAccount(): Promise<AccountDto> {
  return invoke<AccountDto>("account_add_gmail");
}

export function reconnectAccount(accountId: string): Promise<AccountDto> {
  return invoke<AccountDto>("account_reconnect", { accountId });
}

export interface PrefetchEntryDto {
  provider_thread_id: string;
  outcome: "cached" | "fetched";
  messages: number;
}

export interface ThreadPrefetchDto {
  entries: PrefetchEntryDto[];
  error: AccountError | null;
}

export function prefetchThreadBodies(
  accountId: string,
  providerThreadIds: string[],
): Promise<ThreadPrefetchDto> {
  return invoke("thread_prefetch", { accountId, providerThreadIds });
}

export interface ThreadListItem {
  id: string;
  provider_thread_id: string;
  subject: string;
  snippet: string;
  senders: string[];
  latest_date_ms: number;
  unread_count: number;
}

export interface ThreadCursor {
  latest_date_ms: number;
  thread_id: string;
}

export interface ThreadListPage {
  items: ThreadListItem[];
  next_cursor: ThreadCursor | null;
}

export function listThreads(
  accountId: string,
  location: string | null,
  cursor?: ThreadCursor | null,
  limit?: number,
): Promise<ThreadListPage> {
  return invoke<ThreadListPage>("threads_list", {
    accountId,
    location,
    cursor,
    limit,
  });
}

export function asAccountError(error: unknown): AccountError {
  if (
    typeof error === "object" &&
    error !== null &&
    "code" in error &&
    "message" in error
  ) {
    const { code, message } = error as { code: unknown; message: unknown };
    if (typeof code === "string" && typeof message === "string") {
      return { code, message };
    }
  }
  return { code: "unknown_error", message: String(error) };
}