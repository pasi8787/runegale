import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import type { CSSProperties } from "react";
import { t } from "./i18n";
import type {
  AccountDto,
  AccountError,
  ThreadCursor,
  ThreadListItem,
} from "./ipc/client";
import {
  addGmailAccount,
  asAccountError,
  listAccounts,
  listThreads,
} from "./ipc/client";
import { collectThreadIds, createThreadPrefetch } from "./prefetch";
import { ThreadList } from "./panes/threadlist/ThreadList";

const gridStyle: CSSProperties = {
  display: "grid",
  gridTemplateColumns: "220px 320px 1fr",
  height: "100vh",
};

const paneStyle: CSSProperties = {
  minHeight: 0,
  minWidth: 0,
};

const THREAD_PAGE_END_THRESHOLD_PX = 200;

interface ThreadsError {
  error: AccountError;
  loadMore: boolean;
}

export function App() {
  const [accounts, setAccounts] = useState<AccountDto[]>([]);
  const [loading, setLoading] = useState(true);
  const [connecting, setConnecting] = useState(false);
  const [error, setError] = useState<AccountError | null>(null);
  // Newly arrived bodies only need a re-render so rendered rows can pick
  // the cached content up; the revision is the signal itself.
  const [, setBodiesRevision] = useState(0);
  const [threads, setThreads] = useState<ThreadListItem[]>([]);
  const [threadsLoading, setThreadsLoading] = useState(false);
  const [threadsError, setThreadsError] = useState<ThreadsError | null>(null);
  const [nextCursor, setNextCursor] = useState<ThreadCursor | null>(null);
  const [selectedThreadId, setSelectedThreadId] = useState<string | null>(
    null,
  );
  const loadingMoreRef = useRef(false);
  const threadListRef = useRef<HTMLDivElement>(null);
  // Bumped by every initial fetch and every account change; an in-flight
  // page whose token went stale belongs to a superseded request or account
  // and must not touch state.
  const pageRequestRef = useRef(0);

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

  const activeAccountId = accounts.find(
    (account) => account.status !== "reauth_required",
  )?.id;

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

  const showConnectButton = !loading && accounts.length === 0;

  return (
    <div style={gridStyle}>
      <aside data-testid="sidebar" style={paneStyle}>
        {showConnectButton && (
          <button
            type="button"
            data-testid="add-gmail-account"
            disabled={connecting}
            onClick={handleConnect}
          >
            {t(connecting ? "common.connecting" : "common.add_gmail_account")}
          </button>
        )}
        <ul data-testid="account-list">
          {accounts.map((account) => (
            <li key={account.id}>
              {account.email}
              <span> ({account.status})</span>
            </li>
          ))}
        </ul>
        {error && (
          <p data-testid="account-error" role="alert">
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
        <ThreadList
          items={threads}
          loading={threadsLoading}
          failed={threadsError !== null}
          selectedThreadId={selectedThreadId}
          onSelectThread={setSelectedThreadId}
          onScroll={handleThreadScroll}
          scrollRef={threadListRef}
        />
      </section>
      <main data-testid="reading-pane" style={paneStyle} />
    </div>
  );
}