import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import type { CSSProperties } from "react";
import { t } from "./i18n";
import type { AccountDto, AccountError } from "./ipc/client";
import { addGmailAccount, asAccountError, listAccounts } from "./ipc/client";
import { collectThreadIds, createThreadPrefetch } from "./prefetch";

const gridStyle: CSSProperties = {
  display: "grid",
  gridTemplateColumns: "220px 320px 1fr",
  height: "100vh",
};

const paneStyle: CSSProperties = {
  minHeight: 0,
  minWidth: 0,
};

export function App() {
  const [accounts, setAccounts] = useState<AccountDto[]>([]);
  const [loading, setLoading] = useState(true);
  const [connecting, setConnecting] = useState(false);
  const [error, setError] = useState<AccountError | null>(null);
  // Newly arrived bodies only need a re-render so rendered rows can pick
  // the cached content up; the revision is the signal itself.
  const [, setBodiesRevision] = useState(0);
  const threadListRef = useRef<HTMLElement>(null);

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

  const prefetchAccountId = accounts.find(
    (account) => account.status !== "reauth_required",
  )?.id;
  const prefetch = useMemo(
    () =>
      prefetchAccountId === undefined
        ? undefined
        : createThreadPrefetch(prefetchAccountId, {
            onNewBodies: () => setBodiesRevision((revision) => revision + 1),
          }),
    [prefetchAccountId],
  );

  const handleThreadScroll = useCallback(() => {
    const container = threadListRef.current;
    if (container === null || prefetch === undefined) return;
    const { visible, ordered } = collectThreadIds(container);
    prefetch.onVisibleIdsChange(visible, ordered);
  }, [prefetch]);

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
      <section
        data-testid="thread-list"
        ref={threadListRef}
        onScroll={handleThreadScroll}
        style={paneStyle}
      />
      <main data-testid="reading-pane" style={paneStyle} />
    </div>
  );
}