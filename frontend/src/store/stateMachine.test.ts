import { describe, expect, it } from "vitest";
import {
  selectState,
  type AccountSummary,
  type StateMachineInput,
} from "./stateMachine";

const healthy = (id = "acc-1"): AccountSummary => ({
  id,
  email: `${id}@example.com`,
  status: "up_to_date",
});

function input(
  overrides: Partial<StateMachineInput> & { selection?: Partial<StateMachineInput["selection"]> },
): StateMachineInput {
  const { selection, ...rest } = overrides;
  return {
    accounts: [healthy()],
    syncStatus: {},
    online: true,
    selection: { accountId: "acc-1", ...selection },
    ...rest,
  };
}

describe("selectState", () => {
  it("no_accounts_selects_first_run_state", () => {
    expect(selectState(input({ accounts: [] }))).toBe("no_accounts");
    // Even with a stale selection, the first-run flow wins.
    expect(
      selectState(
        input({
          accounts: [],
          selection: { accountId: "acc-1", threadCount: 5 },
        }),
      ),
    ).toBe("no_accounts");
  });

  it("syncing_shows_progress_until_first_rows", () => {
    const syncing: AccountSummary = { ...healthy(), status: "syncing" };
    expect(
      selectState(input({ accounts: [syncing], selection: { threadCount: 0 } })),
    ).toBe("sync_in_progress");
    // Progress events alone (status not yet transitioned) also count.
    expect(
      selectState(
        input({
          accounts: [healthy()],
          syncStatus: { "acc-1": { phase: "thread_index", fetched: 3, total_estimate: 10 } },
          selection: { threadCount: 0 },
        }),
      ),
    ).toBe("sync_in_progress");
    // First rows arrived: reading resumes even mid-sync.
    expect(
      selectState(
        input({
          accounts: [syncing],
          syncStatus: { "acc-1": { phase: "thread_index", fetched: 3, total_estimate: 10 } },
          selection: { threadCount: 4 },
        }),
      ),
    ).toBe("content_ready");
    // Sync finished and the list is still empty: not syncing anymore.
    expect(
      selectState(input({ accounts: [healthy()], selection: { threadCount: 0 } })),
    ).toBe("empty_location");
    // Order pinned: an unfinished initial sync outranks the offline banner.
    expect(
      selectState(
        input({ accounts: [syncing], online: false, selection: { threadCount: 0 } }),
      ),
    ).toBe("sync_in_progress");
  });

  it("offline_selects_offline_but_reading_stays_available", () => {
    // Offline never hides populated content: the state is a banner on top.
    expect(
      selectState(
        input({ online: false, selection: { threadCount: 12, threadId: "t-1", threadMessageCount: 3 } }),
      ),
    ).toBe("network_offline");
    // Empty cached locations still report offline, not "empty".
    expect(
      selectState(input({ online: false, selection: { threadCount: 0 } })),
    ).toBe("network_offline");
    // An error outranks the offline banner: re-auth is the real blocker.
    const broken: AccountSummary = { ...healthy(), status: "error" };
    expect(
      selectState(input({ accounts: [broken], online: false })),
    ).toBe("account_error");
  });

  it("account_error_is_scoped_to_one_account_others_unaffected", () => {
    const broken: AccountSummary = { ...healthy("acc-1"), status: "reauth_required" };
    const fine: AccountSummary = healthy("acc-2");
    // The error is only visible while the broken account is selected.
    expect(
      selectState(
        input({ accounts: [broken, fine], selection: { accountId: "acc-1" } }),
      ),
    ).toBe("account_error");
    expect(
      selectState(
        input({ accounts: [broken, fine], selection: { accountId: "acc-2", threadCount: 7 } }),
      ),
    ).toBe("content_ready");
    // A plain "error" status scopes the same way.
    expect(
      selectState(
        input({
          accounts: [{ ...broken, status: "error" }, fine],
          selection: { accountId: "acc-2", threadCount: 7 },
        }),
      ),
    ).toBe("content_ready");
    // Pinned: with several accounts and no explicit selection, no account's
    // error is attributed — the shell must name the selected account.
    expect(
      selectState(
        input({
          accounts: [broken, fine],
          selection: { accountId: undefined, threadCount: 7 },
        }),
      ),
    ).toBe("content_ready");
  });

  it("empty_location_and_empty_thread_detected_from_selection", () => {
    expect(selectState(input({ selection: { threadCount: 0 } }))).toBe(
      "empty_location",
    );
    expect(selectState(input({ selection: { threadCount: 0, threadId: null } }))).toBe(
      "empty_location",
    );
    // A selected thread with no messages is the thread's empty state.
    expect(
      selectState(
        input({ selection: { threadId: "t-1", threadCount: 5, threadMessageCount: 0 } }),
      ),
    ).toBe("empty_thread");
    // An unopened thread (count undefined) is not "empty thread".
    expect(
      selectState(
        input({ selection: { threadId: "t-1", threadCount: 5 } }),
      ),
    ).toBe("content_ready");
  });

  it("ready_when_synced_and_populated", () => {
    expect(
      selectState(
        input({ selection: { threadCount: 20, threadId: "t-1", threadMessageCount: 2 } }),
      ),
    ).toBe("content_ready");
    // connected (initial status) with rows is ready too.
    expect(
      selectState(
        input({
          accounts: [{ ...healthy(), status: "connected" }],
          selection: { threadCount: 3 },
        }),
      ),
    ).toBe("content_ready");
  });
});