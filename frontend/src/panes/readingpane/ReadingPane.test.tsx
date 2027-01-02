import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { t } from "../../i18n";
import type { ThreadBodiesDto, ThreadMessageDto } from "../../ipc/client";
import { fetchThreadBodies, getThread } from "../../ipc/client";
import { ReadingPane } from "./ReadingPane";

vi.mock("../../ipc/client", () => ({
  getThread: vi.fn(),
  fetchThreadBodies: vi.fn(),
  asAccountError: (error: unknown) => {
    if (
      typeof error === "object" &&
      error !== null &&
      "code" in error &&
      "message" in error
    ) {
      return error as { code: string; message: string };
    }
    return { code: "unknown", message: String(error) };
  },
}));

function makeMessage(
  overrides: Partial<ThreadMessageDto> & { id: string },
): ThreadMessageDto {
  return {
    senders: ["alice@example.com"],
    recipients: ["bob@example.com"],
    subject: `Subject ${overrides.id}`,
    date_ms: 1_700_000_000_000,
    snippet: "snippet",
    status: "parsed",
    body_html: "<p>hello</p>",
    body_plain: null,
    inline_images: [],
    attachments: [],
    raw_text: null,
    ...overrides,
  };
}

function renderPane(messages: ThreadMessageDto[]) {
  vi.mocked(getThread).mockResolvedValue(messages);
  return render(<ReadingPane accountId="acc-1" threadId="prov-thr-1" />);
}

describe("ReadingPane", () => {
  beforeEach(() => {
    vi.mocked(getThread).mockReset();
    vi.mocked(fetchThreadBodies).mockReset();
    vi.mocked(fetchThreadBodies).mockResolvedValue({
      account_id: "acc-1",
      provider_thread_id: "prov-thr-1",
      outcome: "fetched",
      messages: 1,
    });
  });

  afterEach(cleanup);

  it("messages_render_newest_first", async () => {
    renderPane([
      makeMessage({ id: "msg-new", date_ms: 3_000 }),
      makeMessage({ id: "msg-mid", date_ms: 2_000 }),
      makeMessage({ id: "msg-old", date_ms: 1_000 }),
    ]);
    const articles = await screen.findAllByTestId("message");
    expect(articles.map((article) => article.dataset.messageId)).toEqual([
      "msg-new",
      "msg-mid",
      "msg-old",
    ]);
  });

  it("iframe_sandbox_forbids_scripts_forms_and_same_origin", async () => {
    renderPane([makeMessage({ id: "msg-1" })]);
    const frame = await screen.findByTestId("message-frame");
    expect(frame.hasAttribute("sandbox")).toBe(true);
    const sandbox = frame.getAttribute("sandbox") ?? "";
    expect(sandbox).not.toContain("allow-scripts");
    expect(sandbox).not.toContain("allow-forms");
    expect(sandbox).not.toContain("allow-same-origin");
  });

  it("frame_csp_blocks_all_network_by_default", async () => {
    renderPane([makeMessage({ id: "msg-1" })]);
    const frame = await screen.findByTestId("message-frame");
    const srcdoc = frame.getAttribute("srcdoc") ?? "";
    // default-src 'none' is the whole story: no scheme is reachable unless
    // a later directive re-admits it, and none of them do.
    expect(srcdoc).toContain('http-equiv="Content-Security-Policy"');
    expect(srcdoc).toContain(
      'content="default-src \'none\'; img-src data: blob:; style-src \'unsafe-inline\'"',
    );
    expect(srcdoc).not.toContain("default-src *");
    expect(srcdoc).not.toContain("http:");
    expect(srcdoc).not.toContain("https:");
  });

  it("cid_image_resolved_from_local_part", async () => {
    renderPane([
      makeMessage({
        id: "msg-1",
        body_html: '<p><img src="__runegale_cid_0__" alt="logo"></p>',
        inline_images: [
          {
            token: "__runegale_cid_0__",
            data_url: "data:image/png;base64;iVBORw0KGgo=",
          },
        ],
      }),
    ]);
    const frame = await screen.findByTestId("message-frame");
    const srcdoc = frame.getAttribute("srcdoc") ?? "";
    expect(srcdoc).toContain('src="data:image/png;base64;iVBORw0KGgo="');
    expect(srcdoc).not.toContain("__runegale_cid_0__");
    expect(srcdoc).not.toContain("cid:");
  });

  it("failed_parse_shows_fallback_with_raw_view_option", async () => {
    renderPane([
      makeMessage({
        id: "msg-1",
        status: "failed",
        body_html: null,
        raw_text: "From: alice@example.com\r\n\r\nraw body",
      }),
    ]);
    const fallback = await screen.findByTestId("message-fallback");
    expect(fallback.textContent).toContain(t("common.message_parse_failed"));
    expect(screen.queryByTestId("message-raw")).toBeNull();

    fireEvent.click(screen.getByTestId("message-raw-toggle"));
    const raw = screen.getByTestId("message-raw");
    expect(raw.textContent).toBe("From: alice@example.com\r\n\r\nraw body");

    fireEvent.click(screen.getByTestId("message-raw-toggle"));
    expect(screen.queryByTestId("message-raw")).toBeNull();
  });

  it("attachment_chips_show_metadata_only", async () => {
    renderPane([
      makeMessage({
        id: "msg-1",
        body_html: "<p>secret body text</p>",
        attachments: [
          { file_name: "logo.png", mime_type: "image/png", size_bytes: 2048 },
          { file_name: null, mime_type: "application/pdf", size_bytes: 512 },
        ],
      }),
    ]);
    const chips = await screen.findAllByTestId("attachment-chip");
    expect(chips).toHaveLength(2);
    expect(chips[0].textContent).toContain("logo.png");
    expect(chips[0].textContent).toContain("image/png");
    expect(chips[0].textContent).toContain("2.0 KB");
    expect(chips[1].textContent).toContain(t("common.attachment_unnamed"));
    expect(chips[1].textContent).toContain("application/pdf");
    for (const chip of chips) {
      expect(chip.textContent).not.toContain("secret body text");
    }
  });

  it("pending_and_no_body_states_show_their_notes", async () => {
    renderPane([
      makeMessage({ id: "msg-pending", status: "pending", body_html: null }),
      makeMessage({ id: "msg-nobody", status: "no_body", body_html: null }),
    ]);
    expect(await screen.findByTestId("message-pending")).toBeTruthy();
    expect(screen.getByTestId("message-no-body")).toBeTruthy();
  });

  it("pending_messages_trigger_an_open_fetch_then_render", async () => {
    vi.mocked(getThread)
      .mockResolvedValueOnce([
        makeMessage({ id: "msg-1", status: "pending", body_html: null }),
      ])
      .mockResolvedValue([makeMessage({ id: "msg-1" })]);
    render(<ReadingPane accountId="acc-1" threadId="prov-thr-1" />);
    // ADR 0009: opening an uncached thread fires exactly one lazy fetch,
    // and the pane refreshes to the rendered body without re-selection.
    await screen.findByTestId("message-pending");
    await screen.findByTestId("message-frame");
    expect(fetchThreadBodies).toHaveBeenCalledTimes(1);
    expect(fetchThreadBodies).toHaveBeenCalledWith("acc-1", "prov-thr-1");
    expect(getThread).toHaveBeenCalledTimes(2);
  });

  it("cached_and_terminal_messages_never_trigger_a_body_fetch", async () => {
    renderPane([
      makeMessage({ id: "msg-1" }),
      makeMessage({ id: "msg-2", status: "no_body", body_html: null }),
      makeMessage({
        id: "msg-3",
        status: "failed",
        body_html: null,
        raw_text: "raw",
      }),
    ]);
    await screen.findAllByTestId("message");
    expect(fetchThreadBodies).not.toHaveBeenCalled();
    expect(getThread).toHaveBeenCalledTimes(1);
  });

  it("open_fetch_failure_surfaces_error_and_retry_refetches_bodies", async () => {
    const pendingMessage = [
      makeMessage({ id: "msg-1", status: "pending", body_html: null }),
    ];
    vi.mocked(getThread)
      .mockResolvedValueOnce(pendingMessage)
      .mockResolvedValueOnce(pendingMessage)
      .mockResolvedValue([makeMessage({ id: "msg-1" })]);
    vi.mocked(fetchThreadBodies).mockRejectedValueOnce({
      code: "quota",
      message: "quota backpressure exhausted",
    });
    render(<ReadingPane accountId="acc-1" threadId="prov-thr-1" />);
    const error = await screen.findByTestId("reading-pane-error");
    expect(error.textContent).toContain("quota");

    vi.mocked(fetchThreadBodies).mockResolvedValue({
      account_id: "acc-1",
      provider_thread_id: "prov-thr-1",
      outcome: "fetched",
      messages: 1,
    });
    fireEvent.click(screen.getByTestId("reading-pane-retry"));
    await screen.findByTestId("message-frame");
    expect(fetchThreadBodies).toHaveBeenCalledTimes(2);
  });

  it("body_fetch_failure_keeps_cached_messages_and_shows_retryable_banner", async () => {
    const mixedMessages = [
      makeMessage({ id: "msg-cached" }),
      makeMessage({ id: "msg-pending", status: "pending", body_html: null }),
    ];
    const parsedMessages = [
      makeMessage({ id: "msg-cached" }),
      makeMessage({ id: "msg-pending" }),
    ];
    vi.mocked(getThread)
      .mockResolvedValueOnce(mixedMessages) // open: one cached, one pending
      .mockResolvedValueOnce(mixedMessages) // retry re-read
      .mockResolvedValue(parsedMessages); // after the retry fetch succeeds
    vi.mocked(fetchThreadBodies).mockRejectedValueOnce({
      code: "quota",
      message: "quota backpressure exhausted",
    });
    render(<ReadingPane accountId="acc-1" threadId="prov-thr-1" />);
    const banner = await screen.findByTestId("reading-pane-body-error");
    expect(banner.textContent).toContain("quota");
    // The cached body survived the rejection, and the failure did not
    // escalate to the full error pane.
    expect(screen.getByTestId("message-frame")).toBeTruthy();
    expect(screen.queryByTestId("reading-pane-error")).toBeNull();

    vi.mocked(fetchThreadBodies).mockResolvedValue({
      account_id: "acc-1",
      provider_thread_id: "prov-thr-1",
      outcome: "fetched",
      messages: 2,
    });
    fireEvent.click(screen.getByTestId("reading-pane-body-error-retry"));
    await waitFor(() =>
      expect(screen.queryByTestId("message-pending")).toBeNull(),
    );
    // Wait for the final state (two rendered bodies), not the absence of
    // the pending note: a transient loading render also has none.
    await waitFor(() =>
      expect(screen.getAllByTestId("message-frame")).toHaveLength(2),
    );
    expect(screen.queryByTestId("reading-pane-body-error")).toBeNull();
    expect(screen.queryByTestId("message-pending")).toBeNull();
    expect(fetchThreadBodies).toHaveBeenCalledTimes(2);
  });

  it("body_fetch_failure_without_cached_bodies_shows_full_error_pane_with_retry", async () => {
    const pendingOnly = [
      makeMessage({ id: "msg-pending", status: "pending", body_html: null }),
    ];
    vi.mocked(getThread)
      .mockResolvedValueOnce(pendingOnly)
      .mockResolvedValueOnce(pendingOnly)
      .mockResolvedValue([makeMessage({ id: "msg-pending" })]);
    vi.mocked(fetchThreadBodies).mockRejectedValueOnce({
      code: "quota",
      message: "quota backpressure exhausted",
    });
    render(<ReadingPane accountId="acc-1" threadId="prov-thr-1" />);
    // Nothing cached: the full error pane stays the right surface, and the
    // banner (whose retry is the only recovery while content is on screen)
    // is not used.
    const error = await screen.findByTestId("reading-pane-error");
    expect(error.textContent).toContain("quota");
    expect(screen.queryByTestId("reading-pane-body-error")).toBeNull();

    vi.mocked(fetchThreadBodies).mockResolvedValue({
      account_id: "acc-1",
      provider_thread_id: "prov-thr-1",
      outcome: "fetched",
      messages: 1,
    });
    fireEvent.click(screen.getByTestId("reading-pane-retry"));
    await screen.findByTestId("message-frame");
    expect(fetchThreadBodies).toHaveBeenCalledTimes(2);
  });

  it("banner_retry_failure_again_re_banners_after_the_retry_rejects", async () => {
    const mixedMessages = [
      makeMessage({ id: "msg-cached" }),
      makeMessage({ id: "msg-pending", status: "pending", body_html: null }),
    ];
    vi.mocked(getThread).mockResolvedValue(mixedMessages);
    vi.mocked(fetchThreadBodies).mockRejectedValue({
      code: "quota",
      message: "quota backpressure exhausted",
    });
    render(<ReadingPane accountId="acc-1" threadId="prov-thr-1" />);
    await screen.findByTestId("reading-pane-body-error");

    // The retry clears the banner and re-reads; a second rejection must
    // surface the banner again instead of stranding on the pending note.
    fireEvent.click(screen.getByTestId("reading-pane-body-error-retry"));
    await waitFor(() => expect(fetchThreadBodies).toHaveBeenCalledTimes(2));
    await screen.findByTestId("reading-pane-body-error");
    expect(fetchThreadBodies).toHaveBeenCalledTimes(2);
  });

  it("banner_clears_on_deselection_and_not_return_on_reselection", async () => {
    const mixedMessages = [
      makeMessage({ id: "msg-cached" }),
      makeMessage({ id: "msg-pending", status: "pending", body_html: null }),
    ];
    const parsedMessages = [
      makeMessage({ id: "msg-cached" }),
      makeMessage({ id: "msg-pending" }),
    ];
    vi.mocked(getThread)
      .mockResolvedValueOnce(mixedMessages) // open: one cached, one pending
      .mockResolvedValue(parsedMessages); // re-selection: bodies arrived
    vi.mocked(fetchThreadBodies).mockRejectedValueOnce({
      code: "quota",
      message: "quota backpressure exhausted",
    });
    const { rerender } = render(
      <ReadingPane accountId="acc-1" threadId="prov-thr-1" />,
    );
    await screen.findByTestId("reading-pane-body-error");

    // Deselecting tears the pane down; no banner may survive it.
    rerender(<ReadingPane accountId="acc-1" threadId={null} />);
    expect(screen.queryByTestId("reading-pane-body-error")).toBeNull();
    expect(screen.queryByTestId("message")).toBeNull();

    // Re-selecting the same thread starts clean: bodies render, the old
    // banner is not resurrected.
    rerender(<ReadingPane accountId="acc-1" threadId="prov-thr-1" />);
    await screen.findAllByTestId("message-frame");
    expect(screen.queryByTestId("reading-pane-body-error")).toBeNull();
  });

  it("banner_clears_on_selection_key_change_account_switch", async () => {
    const mixedMessages = [
      makeMessage({ id: "msg-cached" }),
      makeMessage({ id: "msg-pending", status: "pending", body_html: null }),
    ];
    const parsedMessages = [
      makeMessage({ id: "msg-cached" }),
      makeMessage({ id: "msg-pending" }),
    ];
    vi.mocked(getThread)
      .mockResolvedValueOnce(mixedMessages) // acc-1 open: one cached, one pending
      .mockResolvedValue(parsedMessages); // acc-2: cached, no fetch
    vi.mocked(fetchThreadBodies).mockRejectedValueOnce({
      code: "quota",
      message: "quota backpressure exhausted",
    });
    const { rerender } = render(
      <ReadingPane accountId="acc-1" threadId="prov-thr-1" />,
    );
    await screen.findByTestId("reading-pane-body-error");

    // Switching accounts changes the composite selection key: the banner
    // belongs to the old selection and must not carry over.
    rerender(<ReadingPane accountId="acc-2" threadId="prov-thr-1" />);
    await waitFor(() => expect(getThread).toHaveBeenCalledWith("acc-2", "prov-thr-1"));
    // Two rendered frames = the new cached render; the old one had one.
    await waitFor(() =>
      expect(screen.getAllByTestId("message-frame")).toHaveLength(2),
    );
    expect(screen.queryByTestId("reading-pane-body-error")).toBeNull();
    expect(fetchThreadBodies).toHaveBeenCalledTimes(1);
  });

  it("bodies_revision_change_refreshes_the_open_pane", async () => {
    vi.mocked(getThread)
      .mockResolvedValueOnce([
        makeMessage({ id: "msg-1", body_html: "<p>old</p>" }),
      ])
      .mockResolvedValue([
        makeMessage({ id: "msg-1", body_html: "<p>new body</p>" }),
      ]);
    const { rerender } = render(
      <ReadingPane accountId="acc-1" threadId="prov-thr-1" bodiesRevision={0} />,
    );
    await screen.findByTestId("message-frame");
    expect(getThread).toHaveBeenCalledTimes(1);

    // Prefetch delivered bodies elsewhere: the revision bump must refresh
    // the open pane without re-selection or restart.
    rerender(
      <ReadingPane accountId="acc-1" threadId="prov-thr-1" bodiesRevision={1} />,
    );
    await waitFor(() => expect(getThread).toHaveBeenCalledTimes(2));
    const srcdoc = screen.getByTestId("message-frame").getAttribute("srcdoc") ?? "";
    expect(srcdoc).toContain("new body");
    expect(srcdoc).not.toContain("old");
  });

  it("bodies_revision_bump_mid_fetch_does_not_swallow_fetch_completion", async () => {
    const pendingMessage = [
      makeMessage({ id: "msg-1", status: "pending", body_html: null }),
    ];
    // The executor runs synchronously, so this is always assigned before
    // the late completion fires.
    let resolveFetch!: (value: ThreadBodiesDto) => void;
    vi.mocked(fetchThreadBodies).mockReturnValue(
      new Promise<ThreadBodiesDto>((resolve) => {
        resolveFetch = resolve;
      }),
    );
    vi.mocked(getThread)
      .mockResolvedValueOnce(pendingMessage)
      .mockResolvedValueOnce(pendingMessage)
      .mockResolvedValue([makeMessage({ id: "msg-1" })]);
    const { rerender } = render(
      <ReadingPane accountId="acc-1" threadId="prov-thr-1" bodiesRevision={0} />,
    );
    await screen.findByTestId("message-pending");
    expect(fetchThreadBodies).toHaveBeenCalledTimes(1);

    // A prefetch delivery for other threads bumps the revision while the
    // on-open fetch is still in flight; the pane must not strand on the
    // pending note when the fetch later completes.
    rerender(
      <ReadingPane accountId="acc-1" threadId="prov-thr-1" bodiesRevision={1} />,
    );
    await waitFor(() => expect(getThread).toHaveBeenCalledTimes(2));
    resolveFetch({
      account_id: "acc-1",
      provider_thread_id: "prov-thr-1",
      outcome: "fetched",
      messages: 1,
    });
    await screen.findByTestId("message-frame");
    expect(fetchThreadBodies).toHaveBeenCalledTimes(1);
  });

  it("bodies_revision_reread_clears_the_banner_once_bodies_render", async () => {
    const mixedMessages = [
      makeMessage({ id: "msg-cached" }),
      makeMessage({ id: "msg-pending", status: "pending", body_html: null }),
    ];
    const parsedMessages = [
      makeMessage({ id: "msg-cached" }),
      makeMessage({ id: "msg-pending" }),
    ];
    vi.mocked(getThread)
      .mockResolvedValueOnce(mixedMessages) // open: fetch fails, banner up
      .mockResolvedValue(parsedMessages); // revision re-read: bodies arrived
    vi.mocked(fetchThreadBodies).mockRejectedValueOnce({
      code: "quota",
      message: "quota backpressure exhausted",
    });
    const { rerender } = render(
      <ReadingPane accountId="acc-1" threadId="prov-thr-1" bodiesRevision={0} />,
    );
    await screen.findByTestId("reading-pane-body-error");

    // A prefetch delivery bumps the revision while the banner is up: the
    // re-read renders the arrived bodies, which clears the banner. The
    // on-open fetch guard holds, so no new fetch fires for this re-read.
    rerender(
      <ReadingPane accountId="acc-1" threadId="prov-thr-1" bodiesRevision={1} />,
    );
    await waitFor(() =>
      expect(screen.getAllByTestId("message-frame")).toHaveLength(2),
    );
    expect(screen.queryByTestId("reading-pane-body-error")).toBeNull();
    expect(screen.queryByTestId("message-pending")).toBeNull();
    expect(fetchThreadBodies).toHaveBeenCalledTimes(1);
  });

  it("stale_body_fetch_rejection_after_reselect_does_not_clobber_parsed_render", async () => {
    const pendingMessage = [
      makeMessage({ id: "msg-1", status: "pending", body_html: null }),
    ];
    const parsedMessage = [makeMessage({ id: "msg-1" })];
    const deferredFetches: Array<{
      resolve: (value: ThreadBodiesDto) => void;
      reject: (reason: unknown) => void;
    }> = [];
    vi.mocked(fetchThreadBodies).mockImplementation(
      () =>
        new Promise<ThreadBodiesDto>((resolve, reject) => {
          deferredFetches.push({ resolve, reject });
        }),
    );
    vi.mocked(getThread)
      .mockResolvedValueOnce(pendingMessage) // open acc-1/prov-thr-1
      .mockResolvedValueOnce(parsedMessage) // switch to B: cached, no fetch
      .mockResolvedValueOnce(pendingMessage) // re-enter acc-1/prov-thr-1
      .mockResolvedValue(parsedMessage); // revision bump and later refreshes
    const { rerender } = render(
      <ReadingPane accountId="acc-1" threadId="prov-thr-1" bodiesRevision={0} />,
    );
    await screen.findByTestId("message-pending");
    expect(fetchThreadBodies).toHaveBeenCalledTimes(1); // Fetch1 in flight

    // Leave to a cached thread, then re-enter the same selection: the guard
    // resets and Fetch2 starts while Fetch1 is still in flight.
    rerender(
      <ReadingPane accountId="acc-1" threadId="prov-thr-b" bodiesRevision={0} />,
    );
    await screen.findByTestId("message-frame");
    expect(fetchThreadBodies).toHaveBeenCalledTimes(1);
    rerender(
      <ReadingPane accountId="acc-1" threadId="prov-thr-1" bodiesRevision={0} />,
    );
    await screen.findByTestId("message-pending");
    await waitFor(() => expect(fetchThreadBodies).toHaveBeenCalledTimes(2));
    expect(getThread).toHaveBeenCalledTimes(3);

    // A prefetch delivery bumps the revision: the pane refreshes to the
    // parsed render without a new fetch (the guard holds).
    rerender(
      <ReadingPane accountId="acc-1" threadId="prov-thr-1" bodiesRevision={1} />,
    );
    await screen.findByTestId("message-frame");
    await waitFor(() => expect(getThread).toHaveBeenCalledTimes(4));
    expect(fetchThreadBodies).toHaveBeenCalledTimes(2);

    // Fetch1 (started before the round trip) rejects late. Its completion is
    // superseded by Fetch2, so it must not clobber the parsed render.
    await act(async () => {
      deferredFetches[0].reject({
        code: "quota",
        message: "quota backpressure exhausted",
      });
    });
    expect(screen.getByTestId("message-frame")).toBeTruthy();
    expect(screen.queryByTestId("reading-pane-error")).toBeNull();

    // The current fetch still completes normally.
    await act(async () => {
      deferredFetches[1].resolve({
        account_id: "acc-1",
        provider_thread_id: "prov-thr-1",
        outcome: "fetched",
        messages: 1,
      });
    });
    await screen.findByTestId("message-frame");
    expect(screen.queryByTestId("reading-pane-error")).toBeNull();
    expect(fetchThreadBodies).toHaveBeenCalledTimes(2);
    expect(getThread).toHaveBeenCalledTimes(5);
  });

  it("stale_body_fetch_success_after_reselect_does_not_clobber_newer_state", async () => {
    const pendingMessage = [
      makeMessage({ id: "msg-1", status: "pending", body_html: null }),
    ];
    const parsedMessage = [makeMessage({ id: "msg-1" })];
    const deferredFetches: Array<{
      resolve: (value: ThreadBodiesDto) => void;
      reject: (reason: unknown) => void;
    }> = [];
    vi.mocked(fetchThreadBodies).mockImplementation(
      () =>
        new Promise<ThreadBodiesDto>((resolve, reject) => {
          deferredFetches.push({ resolve, reject });
        }),
    );
    vi.mocked(getThread)
      .mockResolvedValueOnce(pendingMessage) // open acc-1/prov-thr-1
      .mockResolvedValueOnce(parsedMessage) // switch to B: cached, no fetch
      .mockResolvedValueOnce(pendingMessage) // re-enter acc-1/prov-thr-1
      .mockResolvedValue(parsedMessage); // refresh after the reloadToken bump
    const { rerender } = render(
      <ReadingPane accountId="acc-1" threadId="prov-thr-1" bodiesRevision={0} />,
    );
    await screen.findByTestId("message-pending");
    expect(fetchThreadBodies).toHaveBeenCalledTimes(1); // Fetch1 in flight

    // Detour through a cached thread (starts no fetch), then re-enter:
    // Fetch2 supersedes Fetch1 on the attempt sequence, not the key.
    rerender(
      <ReadingPane accountId="acc-1" threadId="prov-thr-b" bodiesRevision={0} />,
    );
    await screen.findByTestId("message-frame");
    expect(fetchThreadBodies).toHaveBeenCalledTimes(1);
    rerender(
      <ReadingPane accountId="acc-1" threadId="prov-thr-1" bodiesRevision={0} />,
    );
    await screen.findByTestId("message-pending");
    await waitFor(() => expect(fetchThreadBodies).toHaveBeenCalledTimes(2));
    expect(getThread).toHaveBeenCalledTimes(3);

    // Fetch1 — superseded by Fetch2 on re-entry — completes late with
    // success. A reloadToken bump from it would be a harmless re-read of
    // the current selection, but the attempt gate drops it outright.
    await act(async () => {
      deferredFetches[0].resolve({
        account_id: "acc-1",
        provider_thread_id: "prov-thr-1",
        outcome: "fetched",
        messages: 1,
      });
    });
    // No bump, no premature refresh, and the re-entered selection's
    // pending render (awaiting Fetch2) is untouched.
    expect(getThread).toHaveBeenCalledTimes(3);
    expect(screen.getByTestId("message-pending")).toBeTruthy();
    expect(screen.queryByTestId("message-frame")).toBeNull();
    expect(screen.queryByTestId("reading-pane-error")).toBeNull();

    await act(async () => {
      deferredFetches[1].resolve({
        account_id: "acc-1",
        provider_thread_id: "prov-thr-1",
        outcome: "fetched",
        messages: 1,
      });
    });
    await screen.findByTestId("message-frame");
    expect(screen.queryByTestId("reading-pane-error")).toBeNull();
    expect(fetchThreadBodies).toHaveBeenCalledTimes(2);
    expect(getThread).toHaveBeenCalledTimes(4);
  });

  it("account_switch_with_same_thread_id_refetches_bodies", async () => {
    const pendingMessage = [
      makeMessage({ id: "msg-1", status: "pending", body_html: null }),
    ];
    vi.mocked(getThread).mockResolvedValue(pendingMessage);
    const { rerender } = render(
      <ReadingPane accountId="acc-1" threadId="prov-thr-1" />,
    );
    await screen.findByTestId("message-pending");
    expect(fetchThreadBodies).toHaveBeenCalledTimes(1);
    expect(fetchThreadBodies).toHaveBeenCalledWith("acc-1", "prov-thr-1");

    // Two active accounts can expose the same provider thread id; the
    // switch must reset the per-selection fetch guard.
    rerender(<ReadingPane accountId="acc-2" threadId="prov-thr-1" />);
    await waitFor(() => expect(fetchThreadBodies).toHaveBeenCalledTimes(2));
    expect(fetchThreadBodies).toHaveBeenLastCalledWith("acc-2", "prov-thr-1");
    expect(getThread).toHaveBeenCalledWith("acc-2", "prov-thr-1");
  });

  it("unmount_mid_fetch_discards_late_completion_without_warnings", async () => {
    const consoleError = vi.spyOn(console, "error").mockImplementation(() => {});
    try {
      // The executor runs synchronously, so this is always assigned before
      // the late completion fires.
      let resolveFetch!: (value: ThreadBodiesDto) => void;
      vi.mocked(fetchThreadBodies).mockReturnValue(
        new Promise<ThreadBodiesDto>((resolve) => {
          resolveFetch = resolve;
        }),
      );
      vi.mocked(getThread).mockResolvedValue([
        makeMessage({ id: "msg-1", status: "pending", body_html: null }),
      ]);
      const { unmount } = render(
        <ReadingPane accountId="acc-1" threadId="prov-thr-1" />,
      );
      await screen.findByTestId("message-pending");
      expect(fetchThreadBodies).toHaveBeenCalledTimes(1);

      unmount();
      // React 19 silently discards state updates on unmounted components:
      // the late completion must neither crash nor log act/state warnings.
      await act(async () => {
        resolveFetch({
          account_id: "acc-1",
          provider_thread_id: "prov-thr-1",
          outcome: "fetched",
          messages: 1,
        });
      });
      expect(consoleError).not.toHaveBeenCalled();
    } finally {
      consoleError.mockRestore();
    }
  });

  it("fetch_error_surfaces_with_a_retry_that_refetches", async () => {
    vi.mocked(getThread).mockRejectedValue({ code: "boom", message: "failed" });
    render(<ReadingPane accountId="acc-1" threadId="prov-thr-1" />);
    const error = await screen.findByTestId("reading-pane-error");
    expect(error.textContent).toContain("boom");

    vi.mocked(getThread).mockResolvedValue([makeMessage({ id: "msg-1" })]);
    fireEvent.click(screen.getByTestId("reading-pane-retry"));
    await screen.findByTestId("message-frame");
    await waitFor(() => expect(getThread).toHaveBeenCalledTimes(2));
  });

  it("renders_nothing_without_a_selected_thread", () => {
    render(<ReadingPane accountId="acc-1" threadId={null} />);
    expect(screen.queryByTestId("message")).toBeNull();
    expect(getThread).not.toHaveBeenCalled();
  });
});