import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { useRef } from "react";
import { afterEach, beforeAll, describe, expect, it, vi } from "vitest";
import { t } from "../../i18n";
import type { ThreadListItem } from "../../ipc/client";
import { ThreadList } from "./ThreadList";

// jsdom reports zero-height elements, which would make the virtualizer
// believe nothing is visible; a fixed viewport height lets it measure.
beforeAll(() => {
  Object.defineProperty(HTMLElement.prototype, "clientHeight", {
    configurable: true,
    get() {
      return 400;
    },
  });
  Object.defineProperty(HTMLElement.prototype, "clientWidth", {
    configurable: true,
    get() {
      return 320;
    },
  });
});

function makeItem(
  overrides: Partial<ThreadListItem> & { id: string },
): ThreadListItem {
  return {
    provider_thread_id: overrides.id,
    subject: `Subject ${overrides.id}`,
    snippet: `Snippet ${overrides.id}`,
    senders: [`sender-${overrides.id}@example.com`],
    latest_date_ms: 1_700_000_000_000,
    unread_count: 0,
    sync_order: 0,
    ...overrides,
  };
}

interface HarnessProps {
  items: ThreadListItem[];
  loading?: boolean;
  failed?: boolean;
  selectedThreadId?: string | null;
  onSelectThread?: (providerThreadId: string) => void;
}

function Harness({
  items,
  loading = false,
  failed = false,
  selectedThreadId = null,
  onSelectThread = () => {},
}: HarnessProps) {
  const scrollRef = useRef<HTMLDivElement>(null);
  return (
    <ThreadList
      items={items}
      loading={loading}
      failed={failed}
      selectedThreadId={selectedThreadId}
      onSelectThread={onSelectThread}
      scrollRef={scrollRef}
    />
  );
}

describe("ThreadList", () => {
  afterEach(cleanup);

  it("renders_rows_newest_first_by_latest_date", async () => {
    const items = [
      makeItem({ id: "thr-new", latest_date_ms: 3_000 }),
      makeItem({ id: "thr-mid", latest_date_ms: 2_000 }),
      makeItem({ id: "thr-old", latest_date_ms: 1_000 }),
    ];
    render(<Harness items={items} />);
    await waitFor(() =>
      expect(screen.getAllByTestId("thread-row")).toHaveLength(3),
    );
    expect(
      screen
        .getAllByTestId("thread-row")
        .map((row) => row.dataset.threadId),
    ).toEqual(["thr-new", "thr-mid", "thr-old"]);
  });

  it("row_shows_sender_subject_snippet_and_time", async () => {
    render(<Harness items={[makeItem({ id: "thr-new", latest_date_ms: 3_000 })]} />);
    const row = await screen.findByTestId("thread-row");
    expect(row.textContent).toContain(
      t("common.thread_row_sender", { senders: "sender-thr-new@example.com" }),
    );
    expect(row.textContent).toContain(
      t("common.thread_row_subject", { subject: "Subject thr-new" }),
    );
    expect(row.textContent).toContain(
      t("common.thread_row_snippet", { snippet: "Snippet thr-new" }),
    );
    expect(row.textContent).toContain(
      t("common.thread_row_time", {
        time: new Date(3_000).toLocaleTimeString(),
      }),
    );
  });

  it("row_content_is_clipped_to_a_single_line_within_the_fixed_row_height", async () => {
    const items = [
      makeItem({
        id: "thr-long",
        subject: "long-".repeat(100),
        snippet: "snippet-".repeat(100),
      }),
    ];
    render(<Harness items={items} />);
    const row = await screen.findByTestId("thread-row");
    expect(row.style.height).toBe("88px");
    expect(row.style.overflow).toBe("hidden");
    const clippedSpans = Array.from(row.querySelectorAll("span")).filter(
      (span) => span.style.textOverflow === "ellipsis",
    );
    expect(clippedSpans).toHaveLength(4);
    for (const span of clippedSpans) {
      expect(span.style.whiteSpace).toBe("nowrap");
      expect(span.style.overflow).toBe("hidden");
      expect(span.style.textOverflow).toBe("ellipsis");
      expect(span.style.lineHeight).toBe("20px");
    }
  });

  it("row_without_senders_renders_the_em_dash_placeholder", async () => {
    render(<Harness items={[makeItem({ id: "thr-anon", senders: [] })]} />);
    const row = await screen.findByTestId("thread-row");
    expect(row.textContent).toContain(
      t("common.thread_row_sender_placeholder"),
    );
  });

  it("unread_badge_shown_iff_unread_count_at_least_one", async () => {
    const items = [
      makeItem({ id: "thr-unread", unread_count: 2 }),
      makeItem({ id: "thr-boundary", unread_count: 1 }),
      makeItem({ id: "thr-read", unread_count: 0 }),
    ];
    render(<Harness items={items} />);
    await waitFor(() =>
      expect(screen.getAllByTestId("thread-row")).toHaveLength(3),
    );
    const badges = screen.getAllByTestId("unread-badge");
    expect(badges).toHaveLength(2);
    expect(badges[0].textContent).toBe(t("common.unread"));
    const rows = screen.getAllByTestId("thread-row");
    expect(
      rows[0].querySelector('[data-testid="unread-badge"]'),
    ).toBeTruthy();
    expect(
      rows[1].querySelector('[data-testid="unread-badge"]'),
    ).toBeTruthy();
    expect(
      rows[2].querySelector('[data-testid="unread-badge"]'),
    ).toBeNull();
  });

  it("empty_location_shows_empty_state", async () => {
    render(<Harness items={[]} />);
    const empty = await screen.findByTestId("empty-location");
    expect(empty.textContent).toBe(t("states.empty_location"));
    expect(screen.queryByTestId("thread-row")).toBeNull();
  });

  it("clicking_row_selects_thread", async () => {
    const onSelectThread = vi.fn();
    const items = [
      makeItem({ id: "thr-a" }),
      makeItem({ id: "thr-b" }),
    ];
    const { rerender } = render(
      <Harness items={items} onSelectThread={onSelectThread} />,
    );
    await waitFor(() =>
      expect(screen.getAllByTestId("thread-row")).toHaveLength(2),
    );
    fireEvent.click(screen.getAllByTestId("thread-row")[1]);
    expect(onSelectThread).toHaveBeenCalledWith("thr-b");

    rerender(<Harness items={items} selectedThreadId="thr-b" />);
    await waitFor(() => {
      const rows = screen.getAllByTestId("thread-row");
      expect(rows.map((row) => row.dataset.selected)).toEqual([
        "false",
        "true",
      ]);
    });
  });

  it("virtualizes_large_mailboxes_to_render_only_a_window_of_rows", async () => {
    const items = Array.from({ length: 500 }, (_, index) =>
      makeItem({ id: `thr-${index}` }),
    );
    render(<Harness items={items} />);
    await waitFor(() =>
      expect(screen.getAllByTestId("thread-row").length).toBeGreaterThan(0),
    );
    expect(screen.getAllByTestId("thread-row").length).toBeLessThan(100);
  });

  it("failed_fetch_suppresses_the_empty_location_state", async () => {
    render(<Harness items={[]} failed />);
    await waitFor(() =>
      expect(screen.queryByTestId("empty-location")).toBeNull(),
    );
    expect(screen.queryByTestId("thread-row")).toBeNull();
  });

  it("loading_state_shows_loading_copy_before_items_arrive", async () => {
    render(<Harness items={[]} loading />);
    const loading = await screen.findByTestId("thread-list-loading");
    expect(loading.textContent).toBe(t("states.loading"));
  });
});