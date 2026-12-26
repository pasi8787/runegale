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
  const [threadsError, setThreadsError] = useState<AccountError | null>(null);
  const [nextCursor, setNextCursor] = useState<ThreadCursor | null>(null);
  const [selectedThreadId, setSelectedThreadId] = useState<string | null>(
    null,
  );
  const loadingMoreRef = useRef(false);
  const threadListRef = useRef<HTMLDivElement>(null);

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

  useEffect(() => {
    if (activeAccountId === undefined) {
      setThreads([]);
      setNextCursor(null);
      setSelectedThreadId(null);
      return;
    }
    let cancelled = false;
    setThreadsLoading(true);
    listThreads(activeAccountId, null)
      .then((page) => {
        if (cancelled) return;
        setThreads(page.items);
        setNextCursor(page.next_cursor);
        setThreadsError(null);
      })
      .catch((err: unknown) => {
        if (cancelled) return;
        setThreadsError(asAccountError(err));
      })
      .finally(() => {
        if (!cancelled) setThreadsLoading(false);
      });
    return () => {
      cancelled = true;
    };
  }, [activeAccountId]);

  const loadMoreThreads = useCallback(() => {
    const container = threadListRef.current;
    if (
      container === null ||
      activeAccountId === undefined ||
      nextCursor === null ||
      loadingMoreRef.current
    ) {
      return;
    }
    const nearEnd =
      container.scrollTop +
        container.clientHeight >=
      container.scrollHeight - THREAD_PAGE_END_THRESHOLD_PX;
    if (!nearEnd) return;
    loadingMoreRef.current = true;
    listThreads(activeAccountId, null, nextCursor)
      .then((page) => {
        setThreads((prev) => [...prev, ...page.items]);
        setNextCursor(page.next_cursor);
      })
      .catch(() => {})
      .finally(() => {
        loadingMoreRef.current = false;
      });
  }, [activeAccountId, nextCursor]);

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
            {threadsError.code}: {threadsError.message}
          </p>
        )}
        <ThreadList
          items={threads}
          loading={threadsLoading}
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