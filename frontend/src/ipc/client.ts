import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";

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

export const SYNC_PROGRESS_EVENT = "sync://progress";
export const ACCOUNT_STATUS_EVENT = "account://status";

export interface SyncProgressEvent {
  phase: "profile_labels" | "thread_index" | "thread_metadata";
  fetched: number;
  total_estimate: number;
}

export interface AccountStatusEvent {
  account_id: string;
  status: AccountStatus;
}

export function onSyncProgress(
  handler: (payload: SyncProgressEvent) => void,
): Promise<UnlistenFn> {
  return listen<SyncProgressEvent>(SYNC_PROGRESS_EVENT, (event) =>
    handler(event.payload),
  );
}

export function onAccountStatus(
  handler: (payload: AccountStatusEvent) => void,
): Promise<UnlistenFn> {
  return listen<AccountStatusEvent>(ACCOUNT_STATUS_EVENT, (event) =>
    handler(event.payload),
  );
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

export function checkNow(
  accountId: string,
): Promise<{ account_id: string; outcome: string }> {
  return invoke("account_check_now", { accountId });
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

export interface ThreadBodiesDto {
  account_id: string;
  provider_thread_id: string;
  outcome: "cached" | "fetched";
  messages: number;
}

// ADR 0009: the on-open lazy fetch. A fully cached thread costs zero
// network calls; an uncached one costs exactly one threads.get(full) behind
// quota-aware retry. Errors serialize as { code, message } (LazyFetchError).
export function fetchThreadBodies(
  accountId: string,
  providerThreadId: string,
): Promise<ThreadBodiesDto> {
  return invoke("thread_fetch_bodies", {
    accountId,
    providerThreadId,
  });
}

export interface InlineImageDto {
  token: string;
  data_url: string;
}

export interface AttachmentDto {
  file_name: string | null;
  mime_type: string;
  size_bytes: number;
}

export type ThreadMessageStatus = "parsed" | "failed" | "pending" | "no_body";

export interface ThreadMessageDto {
  id: string;
  senders: string[];
  recipients: string[];
  subject: string;
  date_ms: number;
  snippet: string;
  status: ThreadMessageStatus;
  body_html: string | null;
  body_plain: string | null;
  inline_images: InlineImageDto[];
  attachments: AttachmentDto[];
  raw_text: string | null;
}

export function getThread(
  accountId: string,
  providerThreadId: string,
): Promise<ThreadMessageDto[]> {
  return invoke<ThreadMessageDto[]>("thread_get", {
    accountId,
    threadId: providerThreadId,
  });
}

export interface ThreadListItem {
  id: string;
  provider_thread_id: string;
  subject: string;
  snippet: string;
  senders: string[];
  latest_date_ms: number;
  unread_count: number;
  sync_order: number;
}

export interface ThreadCursor {
  latest_date_ms: number;
  sync_order: number;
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