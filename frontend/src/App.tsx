import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import type { CSSProperties } from "react";
import type { UnlistenFn } from "@tauri-apps/api/event";
import { t } from "./i18n";
import type {
  AccountDto,
  AccountError as AccountErrorInfo,
  ThreadCursor,
  ThreadListItem,
} from "./ipc/client";
import {
  addGmailAccount,
  asAccountError,
  checkNow,
  listAccounts,
  listThreads,
  onAccountStatus,
  onSyncProgress,
  reconnectAccount,
} from "./ipc/client";
import { collectThreadIds, createThreadPrefetch } from "./prefetch";
import { createProgressRefresh } from "./progressRefresh";
import { ReadingPane } from "./panes/readingpane/ReadingPane";
import { ThreadList } from "./panes/threadlist/ThreadList";
import { AccountError as AccountErrorView } from "./states/AccountError";
import { NoAccounts } from "./states/NoAccounts";
import { OfflineBanner } from "./states/OfflineBanner";
import { SyncProgress } from "./states/SyncProgress";
import {
  isInErrorState,
  selectState,
  type SyncProgressSummary,
} from "./store/stateMachine";

const appShellStyle: CSSProperties = {
  display: "flex",
  flexDirection: "column",
  height: "100vh",
};

const gridStyle: CSSProperties = {
  display: "grid",
  gridTemplateColumns: "220px 320px 1fr",
  flex: 1,
  minHeight: 0,
};

const paneStyle: CSSProperties = {
  minHeight: 0,
  minWidth: 0,
};

const THREAD_PAGE_END_THRESHOLD_PX = 200;

interface ThreadsError {
  error: AccountErrorInfo;
  loadMore: boolean;
}

export function App() {
  const [accounts, setAccounts] = useState<AccountDto[]>([]);
  const [loading, setLoading] = useState(true);
  const [connecting, setConnecting] = useState(false);
  const [reconnecting, setReconnecting] = useState(false);
  const [error, setError] = useState<AccountErrorInfo | null>(null);
  // Bodies arriving via prefetch bump this revision; the reading pane
  // treats it as a refresh signal so an open pane picks the cached content
  // up without re-selection.
  const [bodiesRevision, setBodiesRevision] = useState(0);
  const [threads, setThreads] = useState<ThreadListItem[]>([]);
  const [threadsLoading, setThreadsLoading] = useState(false);
  const [threadsError, setThreadsError] = useState<ThreadsError | null>(null);
  const [nextCursor, setNextCursor] = useState<ThreadCursor | null>(null);
  const [selectedThreadId, setSelectedThreadId] = useState<string | null>(
    null,
  );
  const [selectedAccountId, setSelectedAccountId] = useState<string | null>(
    null,
  );
  const [syncStatus, setSyncStatus] = useState<
    Record<string, SyncProgressSummary | undefined>
  >({});
  const [online, setOnline] = useState(navigator.onLine);
  const loadingMoreRef = useRef(false);
  const threadListRef = useRef<HTMLDivElement>(null);
  // Bumped by every initial fetch and every account change; an in-flight
  // page whose token went stale belongs to a superseded request or account
  // and must not touch state.
  const pageRequestRef = useRef(0);
  // `sync://progress` carries no account id, so progress is attributed to
  // whichever account last reported the "syncing" status.
  const syncingAccountRef = useRef<string | null>(null);
  // Event handlers are registered once, so they read the open account and
  // the fetch callback through refs instead of stale closures.
  const activeAccountIdRef = useRef<string | undefined>(undefined);
  const refreshThreadsRef = useRef<((accountId: string) => void) | null>(
    null,
  );
  // #89: progress-driven refreshes replace the first page, like the
  // up_to_date refresh; once the user has paged in more rows, collapsing
  // back to page 1 would yank their scroll position, so those refreshes
  // stand down until the next initial fetch.
  const listExtendedRef = useRef(false);

  useEffect(() => {
    let cancelled = false;
    listAccounts()
      .then((list) => {
        if (!cancelled) setAccounts(list);
      })
      .catch((err: unknown) => {
        if (!cancelled) setError(asAccountError(err));
      })
      .finally(() => {
        if (!cancelled) setLoading(false);
      });
    return () => {
      cancelled = true;
    };
  }, []);

  useEffect(() => {
    let cancelled = false;
    const unlistens: UnlistenFn[] = [];
    const register = (signal: string, promise: Promise<UnlistenFn>) => {
      promise
        .then((unlisten) => {
          if (cancelled) {
            unlisten();
          } else {
            unlistens.push(unlisten);
          }
        })
        .catch((err: unknown) => {
          // A failed subscription leaves this signal dark; listAccounts
          // status recovery only runs at mount, so leave a trace.
          console.warn(signal, err);
        });
    };
    // #89: stream rows while the initial sync runs instead of waiting for
    // up_to_date; the throttle anchors a fixed window at the first
    // notify() and caps re-fetches during the phase-B enumeration and
    // the phase-C metadata burst to one refresh per window.
    const progressRefresh = createProgressRefresh(() => {
      // Re-read at fire time: the refresh can land after the selection
      // moved, the sync ended, or more pages were loaded.
      const accountId = syncingAccountRef.current;
      if (accountId === null) return;
      if (accountId !== activeAccountIdRef.current) return;
      if (listExtendedRef.current) return;
      refreshThreadsRef.current?.(accountId);
    });
    register(
      "account://status",
      onAccountStatus((payload) => {
        setAccounts((prev) =>
          prev.map((account) =>
            account.id === payload.account_id
              ? { ...account, status: payload.status }
              : account,
          ),
        );
        if (payload.status === "syncing") {
          syncingAccountRef.current = payload.account_id;
          return;
        }
        // Concurrent syncs mean the ref may track another account; the map
        // entry must still be cleared unconditionally or sync_in_progress
        // can stick forever.
        if (syncingAccountRef.current === payload.account_id) {
          syncingAccountRef.current = null;
        }
        setSyncStatus((prev) => {
          if (!(payload.account_id in prev)) return prev;
          const next = { ...prev };
          delete next[payload.account_id];
          return next;
        });
        // Sync completion can deliver new threads; refresh the open list so
        // the view is not stuck on a stale "no messages" page.
        if (
          payload.status === "up_to_date" &&
          payload.account_id === activeAccountIdRef.current
        ) {
          refreshThreadsRef.current?.(payload.account_id);
        }
      }),
    );
    register(
      "sync://progress",
      onSyncProgress((payload) => {
        const accountId = syncingAccountRef.current;
        if (accountId === null) return;
        setSyncStatus((prev) => ({ ...prev, [accountId]: payload }));
        // Only the open account's list is on screen; progress attributed
        // to another account must not schedule a refresh of it.
        if (accountId === activeAccountIdRef.current) {
          progressRefresh.notify();
        }
      }),
    );
    return () => {
      cancelled = true;
      unlistens.forEach((unlisten) => unlisten());
      progressRefresh.cancel();
    };
  }, []);

  useEffect(() => {
    const handleOnline = () => setOnline(true);
    const handleOffline = () => setOnline(false);
    window.addEventListener("online", handleOnline);
    window.addEventListener("offline", handleOffline);
    return () => {
      window.removeEventListener("online", handleOnline);
      window.removeEventListener("offline", handleOffline);
    };
  }, []);

  const handleConnect = useCallback(() => {
    setConnecting(true);
    setError(null);
    addGmailAccount()
      .then((account) => {
        setAccounts((prev) =>
          prev.some((existing) => existing.id === account.id)
            ? prev
            : [...prev, account],
        );
      })
      .catch((err: unknown) => {
        setError(asAccountError(err));
      })
      .finally(() => {
        setConnecting(false);
      });
  }, []);

  const handleReconnect = useCallback((accountId: string) => {
    setReconnecting(true);
    reconnectAccount(accountId)
      .then((account) => {
        setAccounts((prev) =>
          prev.map((existing) =>
            existing.id === account.id ? account : existing,
          ),
        );
      })
      .catch((err: unknown) => {
        setError(asAccountError(err));
      })
      .finally(() => {
        setReconnecting(false);
      });
  }, []);

  const selectedAccount =
    accounts.find((account) => account.id === selectedAccountId) ??
    accounts.find((account) => !isInErrorState(account.status)) ??
    accounts[0];

  const activeAccountId =
    selectedAccount !== undefined && !isInErrorState(selectedAccount.status)
      ? selectedAccount.id
      : undefined;
  useEffect(() => {
    activeAccountIdRef.current = activeAccountId;
  }, [activeAccountId]);

  const uiState = useMemo(
    () =>
      selectState({
        accounts,
        syncStatus,
        online,
        selection: {
          accountId: selectedAccount?.id,
          threadId: selectedThreadId,
          threadCount: threads.length,
        },
      }),
    [accounts, syncStatus, online, selectedAccount, selectedThreadId, threads.length],
  );

  const handleCheckNow = useCallback(() => {
    if (activeAccountId === undefined) return;
    const accountId = activeAccountId;
    // Best effort: the background poller owns retries and backoff.
    // check_now answers via IPC without a status event, so refresh the
    // open list here; skip when the selection moved in the meantime.
    checkNow(accountId)
      .then(() => {
        if (activeAccountIdRef.current === accountId) {
          refreshThreadsRef.current?.(accountId);
        }
      })
      .catch(() => {});
  }, [activeAccountId]);

  const prefetch = useMemo(
    () =>
      activeAccountId === undefined
        ? undefined
        : createThreadPrefetch(activeAccountId, {
            onNewBodies: () => setBodiesRevision((revision) => revision + 1),
          }),
    [activeAccountId],
  );

  const fetchInitialPage = useCallback((accountId: string) => {
    const token = ++pageRequestRef.current;
    // Invalidating the page request must also release the load-more guard:
    // any in-flight load-more is now stale and must not block new fetches.
    loadingMoreRef.current = false;
    listExtendedRef.current = false;
    setThreadsLoading(true);
    setThreadsError(null);
    listThreads(accountId, null)
      .then((page) => {
        if (token !== pageRequestRef.current) return;
        setThreads(page.items);
        setNextCursor(page.next_cursor);
      })
      .catch((err: unknown) => {
        if (token !== pageRequestRef.current) return;
        setThreadsError({ error: asAccountError(err), loadMore: false });
      })
      .finally(() => {
        if (token === pageRequestRef.current) setThreadsLoading(false);
      });
  }, []);
  useEffect(() => {
    refreshThreadsRef.current = fetchInitialPage;
  }, [fetchInitialPage]);

  useEffect(() => {
    if (activeAccountId === undefined) {
      // Invalidate any in-flight page and drop the previous account's state,
      // including a stale fetch error.
      pageRequestRef.current += 1;
      loadingMoreRef.current = false;
      setThreads([]);
      setNextCursor(null);
      setSelectedThreadId(null);
      setThreadsError(null);
      return;
    }
    fetchInitialPage(activeAccountId);
  }, [activeAccountId, fetchInitialPage]);

  const requestMoreThreads = useCallback(() => {
    if (
      activeAccountId === undefined ||
      nextCursor === null ||
      loadingMoreRef.current
    ) {
      return;
    }
    loadingMoreRef.current = true;
    const token = pageRequestRef.current;
    listThreads(activeAccountId, null, nextCursor)
      .then((page) => {
        if (token !== pageRequestRef.current) return;
        listExtendedRef.current = true;
        setThreads((prev) => [...prev, ...page.items]);
        setNextCursor(page.next_cursor);
        setThreadsError(null);
      })
      .catch((err: unknown) => {
        if (token !== pageRequestRef.current) return;
        setThreadsError({ error: asAccountError(err), loadMore: true });
      })
      .finally(() => {
        if (token === pageRequestRef.current) loadingMoreRef.current = false;
      });
  }, [activeAccountId, nextCursor]);

  const loadMoreThreads = useCallback(() => {
    const container = threadListRef.current;
    if (container === null) return;
    const nearEnd =
      container.scrollTop +
        container.clientHeight >=
      container.scrollHeight - THREAD_PAGE_END_THRESHOLD_PX;
    if (!nearEnd) return;
    requestMoreThreads();
  }, [requestMoreThreads]);

  const handleThreadScroll = useCallback(() => {
    const container = threadListRef.current;
    if (container === null) return;
    if (prefetch !== undefined) {
      const { visible, ordered } = collectThreadIds(container);
      prefetch.onVisibleIdsChange(visible, ordered);
    }
    loadMoreThreads();
  }, [prefetch, loadMoreThreads]);

  return (
    <div style={appShellStyle}>
      {!online && (
        <OfflineBanner
          onCheckNow={activeAccountId !== undefined ? handleCheckNow : undefined}
        />
      )}
      <div style={gridStyle}>
        <aside data-testid="sidebar" style={paneStyle}>
          <ul data-testid="account-list">
            {accounts.map((account) => (
              <li key={account.id}>
                <button
                  type="button"
                  data-testid={`account-select-${account.id}`}
                  aria-current={
                    selectedAccount?.id === account.id ? "true" : undefined
                  }
                  onClick={() => setSelectedAccountId(account.id)}
                >
                  {account.email}
                  <span> ({t(`account_status.${account.status}`)})</span>
                </button>
              </li>
            ))}
          </ul>
          {error && (
            <p data-testid="accounts-fetch-error" role="alert">
              {error.code}: {error.message}
            </p>
          )}
        </aside>
        <section data-testid="thread-list" style={paneStyle}>
          {threadsError && (
            <p data-testid="thread-list-error" role="alert">
              {threadsError.error.code}: {threadsError.error.message}{" "}
              <button
                type="button"
                data-testid="thread-list-retry"
                onClick={() => {
                  if (activeAccountId === undefined) return;
                  if (threadsError?.loadMore && nextCursor !== null) {
                    requestMoreThreads();
                    return;
                  }
                  fetchInitialPage(activeAccountId);
                }}
              >
                {t("common.retry")}
              </button>
            </p>
          )}
          {loading ? (
            <ThreadList
              items={threads}
              loading={threadsLoading}
              failed={threadsError !== null}
              selectedThreadId={selectedThreadId}
              onSelectThread={setSelectedThreadId}
              onScroll={handleThreadScroll}
              scrollRef={threadListRef}
            />
          ) : uiState === "no_accounts" ? (
            <NoAccounts connecting={connecting} onAddAccount={handleConnect} />
          ) : uiState === "account_error" && selectedAccount !== undefined ? (
            <AccountErrorView
              accountEmail={selectedAccount.email}
              errorCode={
                selectedAccount.status === "reauth_required"
                  ? "invalid_grant"
                  : "sync_failed"
              }
              onReconnect={() => handleReconnect(selectedAccount.id)}
              reconnecting={reconnecting}
            />
          ) : uiState === "sync_in_progress" && selectedAccount !== undefined ? (
            <SyncProgress progress={syncStatus[selectedAccount.id]} />
          ) : (
            <ThreadList
              items={threads}
              loading={threadsLoading}
              failed={threadsError !== null}
              selectedThreadId={selectedThreadId}
              onSelectThread={setSelectedThreadId}
              onScroll={handleThreadScroll}
              scrollRef={threadListRef}
            />
          )}
        </section>
        <main data-testid="reading-pane" style={paneStyle}>
          {activeAccountId !== undefined && (
            <ReadingPane
              accountId={activeAccountId}
              threadId={selectedThreadId}
              bodiesRevision={bodiesRevision}
            />
          )}
        </main>
      </div>
    </div>
  );
}
