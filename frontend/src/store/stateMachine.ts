// Pure UI-state selection (#65): no browser APIs, no React, no IPC — the
// whole state table is reviewable as inputs -> one state.
//
// Machine status codes cross the IPC boundary as strings; they mirror
// `AccountStatus::as_str` in crates/domain.

// Machine codes are multi-segment slugs on purpose: the i18n hardcoded-string
// scanner treats single words as copy shapes, and these values never render —
// components own the user-visible text.
export type UiState =
  | "no_accounts"
  | "sync_in_progress"
  | "network_offline"
  | "account_error"
  | "empty_location"
  | "empty_thread"
  | "content_ready";

export interface AccountSummary {
  id: string;
  email: string;
  status: string;
}

export interface SyncProgressSummary {
  phase: string;
  fetched: number;
  total: number;
}

export interface StateMachineSelection {
  accountId?: string;
  location?: string | null;
  threadId?: string | null;
  // Threads currently loaded for the selected location; 0/undefined means
  // the list has not been populated yet.
  threadCount?: number;
  // Messages inside the selected thread; undefined means not loaded.
  threadMessageCount?: number;
}

export interface StateMachineInput {
  accounts: AccountSummary[];
  // Live initial-sync progress per account; an account leaves this map when
  // it stops syncing (up-to-date or error), so presence means "in progress".
  syncStatus: Record<string, SyncProgressSummary | undefined>;
  online: boolean;
  selection: StateMachineSelection;
}

function isInErrorState(status: string): boolean {
  return status === "reauth_required" || status === "error";
}

function selectedAccount(
  input: StateMachineInput,
): AccountSummary | undefined {
  const { accounts, selection } = input;
  if (accounts.length === 0) return undefined;
  // A single account is implicitly the selection until account switching
  // exists; otherwise the selection names the account explicitly.
  return (
    accounts.find((account) => account.id === selection.accountId) ??
    (accounts.length === 1 ? accounts[0] : undefined)
  );
}

function isSyncing(
  account: AccountSummary,
  syncStatus: Record<string, SyncProgressSummary | undefined>,
): boolean {
  return account.status === "syncing" || syncStatus[account.id] !== undefined;
}

export function selectState(input: StateMachineInput): UiState {
  const { accounts, syncStatus, online, selection } = input;

  // First run outranks everything: there is no account to inspect.
  if (accounts.length === 0) return "no_accounts";

  const account = selectedAccount(input);
  if (account !== undefined && isInErrorState(account.status)) {
    return "account_error";
  }

  // Syncing only blocks the view while the list is still unpopulated; rows
  // that already exist stay readable during incremental syncs.
  const listPopulated = (selection.threadCount ?? 0) > 0;
  if (
    account !== undefined &&
    isSyncing(account, syncStatus) &&
    !listPopulated
  ) {
    return "sync_in_progress";
  }

  // Offline is a banner state: cached mail stays readable, so it only
  // outranks the empty/ready copy, never the error or sync states above.
  if (!online) return "network_offline";

  if (
    selection.threadId !== undefined &&
    selection.threadId !== null &&
    selection.threadMessageCount === 0
  ) {
    return "empty_thread";
  }

  if (
    (selection.threadId === undefined || selection.threadId === null) &&
    (selection.threadCount ?? 0) === 0
  ) {
    return "empty_location";
  }

  return "content_ready";
}