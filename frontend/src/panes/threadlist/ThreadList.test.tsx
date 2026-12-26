import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { useRef } from "react";
import { afterEach, beforeAll, describe, expect, it, vi } from "vitest";
import { t } from "../../i18n";
import type { ThreadListItem } from "../../ipc/client";
import { ThreadList, formatThreadTime } from "./ThreadList";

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

  it("renders_rows_newest_first", async () => {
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
    const firstRow = screen.getAllByTestId("thread-row")[0];
    expect(firstRow.textContent).toContain(
      t("common.thread_row_sender", { senders: "sender-thr-new@example.com" }),
    );
    expect(firstRow.textContent).toContain(
      t("common.thread_row_subject", { subject: "Subject thr-new" }),
    );
    expect(firstRow.textContent).toContain(
      t("common.thread_row_snippet", { snippet: "Snippet thr-new" }),
    );
    expect(firstRow.textContent).toContain(
      t("common.thread_row_time", {
        time: formatThreadTime(3_000),
      }),
    );
  });

  it("unread_badge_only_when_unread_count_at_least_one", async () => {
    const items = [
      makeItem({ id: "thr-unread", unread_count: 2 }),
      makeItem({ id: "thr-read", unread_count: 0 }),
    ];
    render(<Harness items={items} />);
    await waitFor(() =>
      expect(screen.getAllByTestId("thread-row")).toHaveLength(2),
    );
    const badges = screen.getAllByTestId("unread-badge");
    expect(badges).toHaveLength(1);
    expect(badges[0].textContent).toBe(t("common.unread"));
    expect(
      screen
        .getAllByTestId("thread-row")[0]
        .querySelector('[data-testid="unread-badge"]'),
    ).toBeTruthy();
    expect(
      screen
        .getAllByTestId("thread-row")[1]
        .querySelector('[data-testid="unread-badge"]'),
    ).toBeNull();
  });

  it("empty_location_shows_empty_state", async () => {
    render(<Harness items={[]} />);
    const empty = await screen.findByTestId("empty-location");
    expect(empty.textContent).toBe(t("states.empty_location"));
    expect(screen.queryByTestId("thread-row")).toBeNull();
  });

  it("row_selection_calls_on_select_thread_and_marks_row_selected", async () => {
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