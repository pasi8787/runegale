import { useCallback, useEffect, useRef, useState } from "react";
import type { CSSProperties } from "react";
import { t } from "../../i18n";
import {
  asAccountError,
  fetchThreadBodies,
  getThread,
  type AccountError,
  type InlineImageDto,
  type ThreadMessageDto,
} from "../../ipc/client";

const paneStyle: CSSProperties = {
  height: "100%",
  overflowY: "auto",
  padding: 12,
  boxSizing: "border-box",
};

const messageStyle: CSSProperties = {
  borderBottom: "1px solid rgba(128, 128, 128, 0.3)",
  paddingBottom: 12,
  marginBottom: 12,
};

const headerStyle: CSSProperties = {
  display: "flex",
  flexDirection: "column",
  gap: 2,
  marginBottom: 8,
};

const frameStyle: CSSProperties = {
  width: "100%",
  minHeight: 240,
  border: "none",
};

const bodyErrorStyle: CSSProperties = {
  border: "1px solid rgba(214, 69, 65, 0.55)",
  borderRadius: 6,
  padding: 8,
  marginBottom: 12,
};

const bodyErrorTextStyle: CSSProperties = {
  margin: "0 0 8px",
};

// The frame's only content escape hatch is a data: URL; default-src 'none'
// keeps every other scheme unreachable by construction (ADR-0004).
export function frameDocument(body: string): string {
  return `<!doctype html>
<html>
  <head>
    <meta charset="utf-8" />
    <meta http-equiv="Content-Security-Policy" content="default-src 'none'; img-src data: blob:; style-src 'unsafe-inline'" />
    <style>
      body { margin: 0; padding: 12px; font-family: system-ui, sans-serif; overflow-wrap: break-word; }
      img { max-width: 100%; height: auto; }
    </style>
  </head>
  <body>${body}</body>
</html>`;
}

export function resolveInlineImages(
  html: string,
  images: InlineImageDto[],
): string {
  let resolved = html;
  for (const image of images) {
    if (image.token === "") continue;
    resolved = resolved.split(image.token).join(image.data_url);
  }
  return resolved;
}

export function formatAttachmentSize(bytes: number): string {
  if (bytes < 1024) {
    return t("common.attachment_size_b", { size: bytes });
  }
  if (bytes < 1024 * 1024) {
    return t("common.attachment_size_kb", { size: (bytes / 1024).toFixed(1) });
  }
  return t("common.attachment_size_mb", {
    size: (bytes / (1024 * 1024)).toFixed(1),
  });
}

export interface ReadingPaneProps {
  accountId: string;
  // Provider thread id, exactly as the thread list selects it.
  threadId: string | null;
  // Bumped whenever newly arrived bodies (e.g. a scroll prefetch) may
  // change what this pane should render, so an open pane refreshes
  // without re-selection.
  bodiesRevision?: number;
}

export function ReadingPane({
  accountId,
  threadId,
  bodiesRevision = 0,
}: ReadingPaneProps) {
  const [messages, setMessages] = useState<ThreadMessageDto[] | null>(null);
  const [error, setError] = useState<AccountError | null>(null);
  // Body-fetch failure while cached bodies are still on screen: surfaced as
  // a retryable banner over the messages instead of replacing them.
  const [bodyFetchError, setBodyFetchError] = useState<AccountError | null>(null);
  const [reloadToken, setReloadToken] = useState(0);
  const [rawVisible, setRawVisible] = useState<Record<string, boolean>>({});
  // One on-open fetch attempt per (account, thread) selection: a failed
  // attempt resurfaces as an error whose retry button clears the guard, and
  // a still-pending result must not loop. Keyed on the composite id because
  // two accounts can share a provider thread id.
  const bodyFetchAttemptedRef = useRef(false);
  const selectionKeyRef = useRef<string | null>(null);
  // Monotonic across fetch attempts: a completion only applies while it is
  // still the newest attempt. Needed because leaving and re-entering the
  // same selection restarts the fetch, and the re-entered key passes the
  // key gate while the older in-flight fetch is still pending.
  const bodyFetchAttemptRef = useRef(0);
  // Mirrors `messages` so an async body-fetch completion picks between the
  // banner and the full error pane from what is rendered right now: a
  // revision-bump re-read can supersede the list the fetch started with.
  const renderedMessagesRef = useRef<ThreadMessageDto[] | null>(null);

  useEffect(() => {
    if (threadId === null) {
      setMessages(null);
      renderedMessagesRef.current = null;
      setError(null);
      setBodyFetchError(null);
      bodyFetchAttemptedRef.current = false;
      selectionKeyRef.current = null;
      return;
    }
    const selectionKey = `${accountId}\u0000${threadId}`;
    if (selectionKeyRef.current !== selectionKey) {
      selectionKeyRef.current = selectionKey;
      bodyFetchAttemptedRef.current = false;
      setBodyFetchError(null);
    }
    let cancelled = false;
    setRawVisible({});
    setMessages(null);
    renderedMessagesRef.current = null;
    getThread(accountId, threadId)
      .then((list) => {
        if (cancelled) return;
        setMessages(list);
        renderedMessagesRef.current = list;
        setError(null);
        const needsBodies = list.some(
          (message) => message.status === "pending",
        );
        if (!needsBodies) {
          // The banner's retry is the only recovery path while bodies are
          // still missing (the on-open guard blocks a re-fetch), so clear
          // it only once the bodies have actually arrived.
          setBodyFetchError(null);
        }
        if (needsBodies && !bodyFetchAttemptedRef.current) {
          bodyFetchAttemptedRef.current = true;
          const attempt = ++bodyFetchAttemptRef.current;
          fetchThreadBodies(accountId, threadId)
            .then(() => {
              // Gated on the selection key, not the run's `cancelled` flag:
              // a bodiesRevision bump (any prefetch delivery) re-runs this
              // effect and would otherwise swallow this completion, leaving
              // the pane on "not fetched yet" until re-selection.
              // Both gates are required: the key check is the only one that
              // drops a completion on a cached detour (that detour starts no
              // fetch, so the attempt cannot change), and the attempt check
              // is the only one on an A→B→A re-entry (the key matches again).
              if (selectionKeyRef.current !== selectionKey) return;
              if (bodyFetchAttemptRef.current !== attempt) return;
              setReloadToken((token) => token + 1);
            })
            .catch((err: unknown) => {
              // Same gates as the success path, but terminal there: a stale
              // rejection would clobber a newer render with no reloadToken
              // bump to recover, stranding the pane on the error. Both are
              // required for the same reasons as above: key-only misses an
              // A→B→A re-entry, attempt-only misfires on a cached detour.
              if (selectionKeyRef.current !== selectionKey) return;
              if (bodyFetchAttemptRef.current !== attempt) return;
              const rendered = renderedMessagesRef.current;
              if (
                rendered !== null &&
                rendered.some((message) => message.status !== "pending")
              ) {
                setBodyFetchError(asAccountError(err));
                return;
              }
              setMessages(null);
              renderedMessagesRef.current = null;
              setError(asAccountError(err));
            });
        }
      })
      .catch((err: unknown) => {
        if (cancelled) return;
        setMessages(null);
        renderedMessagesRef.current = null;
        setError(asAccountError(err));
      });
    return () => {
      cancelled = true;
    };
  }, [accountId, threadId, reloadToken, bodiesRevision]);

  const retry = useCallback(() => {
    bodyFetchAttemptedRef.current = false;
    setBodyFetchError(null);
    setReloadToken((token) => token + 1);
  }, []);

  if (threadId === null) return null;

  if (error !== null) {
    return (
      <div style={paneStyle}>
        <p data-testid="reading-pane-error" role="alert">
          {t("common.reading_pane_error")} {error.code}: {error.message}
        </p>
        <button type="button" data-testid="reading-pane-retry" onClick={retry}>
          {t("common.retry")}
        </button>
      </div>
    );
  }

  if (messages === null) {
    return (
      <div style={paneStyle}>
        <p data-testid="reading-pane-loading">{t("states.loading")}</p>
      </div>
    );
  }

  return (
    <div style={paneStyle}>
      {bodyFetchError !== null && (
        <div
          data-testid="reading-pane-body-error"
          role="alert"
          style={bodyErrorStyle}
        >
          <p style={bodyErrorTextStyle}>
            {t("common.reading_pane_error")} {bodyFetchError.code}:{" "}
            {bodyFetchError.message}
          </p>
          <button
            type="button"
            data-testid="reading-pane-body-error-retry"
            onClick={retry}
          >
            {t("common.retry")}
          </button>
        </div>
      )}
      {messages.map((message) => (
        <MessageCard
          key={message.id}
          message={message}
          rawVisible={rawVisible[message.id] === true}
          onToggleRaw={() =>
            setRawVisible((prev) => ({
              ...prev,
              [message.id]: !prev[message.id],
            }))
          }
        />
      ))}
    </div>
  );
}

interface MessageCardProps {
  message: ThreadMessageDto;
  rawVisible: boolean;
  onToggleRaw: () => void;
}

function MessageCard({ message, rawVisible, onToggleRaw }: MessageCardProps) {
  return (
    <article
      style={messageStyle}
      data-testid="message"
      data-message-id={message.id}
    >
      <header style={headerStyle}>
        <strong data-testid="message-subject">
          {t("common.message_subject", { subject: message.subject })}
        </strong>
        <span data-testid="message-from">
          {t("common.message_from", {
            senders:
              message.senders.length > 0
                ? message.senders.join(", ")
                : t("common.message_from_placeholder"),
          })}
        </span>
        <span data-testid="message-to">
          {t("common.message_to", {
            recipients:
              message.recipients.length > 0
                ? message.recipients.join(", ")
                : t("common.message_to_placeholder"),
          })}
        </span>
        <span data-testid="message-date">
          {new Date(message.date_ms).toLocaleString()}
        </span>
      </header>
      {message.attachments.length > 0 && (
        <div
          data-testid="attachment-chips"
          aria-label={t("common.message_attachments")}
        >
          {message.attachments.map((attachment, index) => (
            <span key={index} data-testid="attachment-chip">
              {attachment.file_name ?? t("common.attachment_unnamed")} ·{" "}
              {attachment.mime_type} · {formatAttachmentSize(attachment.size_bytes)}
            </span>
          ))}
        </div>
      )}
      <MessageBody message={message} rawVisible={rawVisible} onToggleRaw={onToggleRaw} />
    </article>
  );
}

function MessageBody({ message, rawVisible, onToggleRaw }: MessageCardProps) {
  if (message.status === "failed") {
    return (
      <div data-testid="message-fallback">
        <p>{t("common.message_parse_failed")}</p>
        <button
          type="button"
          data-testid="message-raw-toggle"
          aria-expanded={rawVisible}
          onClick={onToggleRaw}
        >
          {rawVisible
            ? t("common.message_hide_raw")
            : t("common.message_show_raw")}
        </button>
        {rawVisible && message.raw_text !== null && (
          <pre data-testid="message-raw">{message.raw_text}</pre>
        )}
      </div>
    );
  }
  if (message.status === "pending") {
    return <p data-testid="message-pending">{t("common.message_pending")}</p>;
  }
  if (message.status === "no_body") {
    return <p data-testid="message-no-body">{t("common.message_no_body")}</p>;
  }
  if (message.body_html !== null) {
    return (
      <iframe
        data-testid="message-frame"
        title={message.subject}
        sandbox=""
        srcDoc={frameDocument(
          resolveInlineImages(message.body_html, message.inline_images),
        )}
        style={frameStyle}
      />
    );
  }
  if (message.body_plain !== null) {
    return <pre data-testid="message-plain">{message.body_plain}</pre>;
  }
  return <p data-testid="message-no-body">{t("common.message_no_body")}</p>;
}