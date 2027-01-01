import { useVirtualizer } from "@tanstack/react-virtual";
import type { CSSProperties, RefObject } from "react";
import { t } from "../../i18n";
import type { ThreadListItem } from "../../ipc/client";
import { EmptyLocation } from "./EmptyLocation";

const ROW_HEIGHT_PX = 88;
// Four fixed lines at this height must fit within ROW_HEIGHT_PX so the
// virtualizer's uniform-height assumption holds.
const ROW_LINE_HEIGHT_PX = 20;
const OVERSCAN_ROWS = 5;

const scrollerStyle: CSSProperties = {
  height: "100%",
  overflowY: "auto",
};

const rowStyle: CSSProperties = {
  display: "flex",
  flexDirection: "column",
  justifyContent: "center",
  width: "100%",
  boxSizing: "border-box",
  textAlign: "left",
  border: "none",
  background: "none",
  font: "inherit",
  overflow: "hidden",
};

const clippedTextStyle: CSSProperties = {
  display: "block",
  overflow: "hidden",
  whiteSpace: "nowrap",
  textOverflow: "ellipsis",
  lineHeight: ROW_LINE_HEIGHT_PX,
};

const metaLineStyle: CSSProperties = {
  display: "flex",
  alignItems: "center",
  gap: "6px",
};

const badgeStyle: CSSProperties = {
  flexShrink: 0,
  whiteSpace: "nowrap",
  lineHeight: ROW_LINE_HEIGHT_PX,
};

export function formatThreadTime(latestDateMs: number): string {
  return new Date(latestDateMs).toLocaleTimeString();
}

export interface ThreadListProps {
  items: ThreadListItem[];
  loading: boolean;
  // A failed fetch must never present as an empty location.
  failed?: boolean;
  selectedThreadId: string | null;
  onSelectThread: (providerThreadId: string) => void;
  onScroll?: () => void;
  scrollRef: RefObject<HTMLDivElement | null>;
}

export function ThreadList({
  items,
  loading,
  failed = false,
  selectedThreadId,
  onSelectThread,
  onScroll,
  scrollRef,
}: ThreadListProps) {
  const virtualizer = useVirtualizer({
    count: items.length,
    getScrollElement: () => scrollRef.current,
    estimateSize: () => ROW_HEIGHT_PX,
    overscan: OVERSCAN_ROWS,
  });

  if (loading && items.length === 0) {
    return (
      <div ref={scrollRef} style={scrollerStyle}>
        <p data-testid="thread-list-loading">{t("states.loading")}</p>
      </div>
    );
  }

  if (items.length === 0) {
    return (
      <div ref={scrollRef} style={scrollerStyle}>
        {failed ? null : <EmptyLocation />}
      </div>
    );
  }

  const virtualItems = virtualizer.getVirtualItems();
  const sizerStyle: CSSProperties = {
    height: virtualizer.getTotalSize(),
  };
  const spacerStyle: CSSProperties = {
    height: virtualItems[0]?.start ?? 0,
  };

  return (
    <div
      ref={scrollRef}
      data-testid="thread-list-scroll"
      onScroll={onScroll}
      style={scrollerStyle}
    >
      <div style={sizerStyle}>
        <div style={spacerStyle} />
        {virtualItems.map((virtualItem) => {
          const item = items[virtualItem.index];
          const selected = selectedThreadId === item.provider_thread_id;
          const rowHeightStyle: CSSProperties = {
            ...rowStyle,
            height: ROW_HEIGHT_PX,
          };
          return (
            <button
              key={item.id}
              type="button"
              data-testid="thread-row"
              data-thread-id={item.provider_thread_id}
              data-selected={selected ? "true" : "false"}
              style={rowHeightStyle}
              onClick={() => onSelectThread(item.provider_thread_id)}
            >
              <span style={clippedTextStyle}>
                {t("common.thread_row_sender", {
                  senders:
                    item.senders.length > 0
                      ? item.senders.join(", ")
                      : t("common.thread_row_sender_placeholder"),
                })}
              </span>
              <span style={clippedTextStyle}>
                {t("common.thread_row_subject", { subject: item.subject })}
              </span>
              <span style={clippedTextStyle}>
                {t("common.thread_row_snippet", { snippet: item.snippet })}
              </span>
              <span style={metaLineStyle}>
                <span style={clippedTextStyle}>
                  {t("common.thread_row_time", {
                    time: formatThreadTime(item.latest_date_ms),
                  })}
                </span>
                {item.unread_count >= 1 && (
                  <span data-testid="unread-badge" style={badgeStyle}>
                    {t("common.unread")}
                  </span>
                )}
              </span>
            </button>
          );
        })}
      </div>
    </div>
  );
}