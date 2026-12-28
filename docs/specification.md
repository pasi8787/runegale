# Specification

Version 1.4 · 2026-12-21 · Personal project, distributed via GitHub Releases.
Terminology follows `GLOSSARY.md`; rationale for major decisions in `docs/adr/`.
Keyword semantics: MUST = mandatory acceptance requirement; MUST NOT = forbidden; SHOULD = strong default.

---

## 1. Problem Statement & Goals

**Goals / measurable success criteria.**

OS: Windows 11

| # | Criterion | Target |
|---|---|---|
| G1 | Cold start to usable UI | < 2 s |
| G2 | Idle RAM (backgrounded, ~50k cached Messages) | < 200 MB |
| G3 | New mail visible after provider receipt | < 60 s |
| G4 | Message/thread list scrolling | 60 fps |
| G5 | Initial sync of a 20,000-message mailbox | completes, resumable across interruptions |
| G6 | Offline search first results (50k cached Messages) | < 500 ms |

**Stack (ADR-0005 — decided 2026-12-21): Rust + Tauri v2** (WebView2, which ships with Windows 11). The GPUI feasibility spike per ADR-0005 ran first and **failed Gate 1 (HTML mail rendering)**: `TextView::html` (gpui-base 1.0.0) has no CSS/box model (`<style>` blocks dropped, inline box styles ignored) and flattens nested-table cell contents, so table-based mail — the normal shape of real HTML mail — collapses. 5/5 representative messages FAILED; evidence in the private spike repo (`spike-evidence/gate1/`). Gates 2–4 were not run: under the spike's decision rule a Gate 1 failure forces the Tauri switch regardless of their outcome. No patched-GPUI hybrid; C#/WinUI 3 not needed. All requirements below are stack-independent; the perf targets G1–G2 still apply to the Tauri build (WebView2 process model included).

## 2. Non-Goals (Out of Scope)

- Contacts / recipient autocomplete
- Scheduled send (beyond the Undo-Send Window)
- Read/delivery receipts, priority flags, voting buttons
- PGP / S/MIME encryption
- Calendar and contacts sync (mail only)
- Unified cross-account inbox
- IMAP, POP3, EWS, self-hosted servers (ADR-0001)
- Attachment-content search and attachment-filename search
- Offline whole-mailbox body search — server-side search requires a connection (v1; §3.8)
- Inline images and logos in Signatures (v1)
- Automatic signature appending (v1: manual insertion only)
- Per-sender remote-image exceptions ("always load from this sender") — v1 loads remote images per message only, never remembered
- Mobile and Linux (v1 is Windows 11 x64; provider layer SHOULD stay platform-agnostic for later ports)
- Monetization, ads, account-count limits, telemetry, analytics of any kind

## 3. Domain Concepts & State Rules

Core entities and their rules (definitions in `GLOSSARY.md`).

### 3.1 Entities & relationships

- An **Account** belongs to exactly one **Provider** (Gmail or Microsoft). 1–10 Accounts per installation. Each Account independently owns its Messages, Drafts, Signatures, Labels/Folders, and Queued Operations.
- A **Message** belongs to exactly one Account and exactly one **Thread**. Thread identity is decided by the Provider (Gmail thread IDs; Microsoft conversation IDs) — the client MUST NOT invent its own thread identity from headers alone when the provider supplies one.
- A Message's membership in mail locations: Gmail Accounts → any number of **Labels** per Message; Microsoft Accounts → its **Folder**. Labels/Folders are per-Account and provider-native.
- A **Draft** is a Message in Draft state stored server-side; it lives in the Account's Drafts location regardless of which client created it.
- A **Signature** is owned by an Account; an Account has one or more Signatures; each is rich-text-formatted without images.

### 3.2 Message state transitions

```
                    ┌─────────── (synced from provider)
                    ▼
  Composing ──► Draft (server-side) ──► Send pressed
                    ▲                        │
                    │                Undo-Send Window (local hold,
                    └─── cancelled ◄──── 5–120 s, default 30 s)
                                             │ expired
                                             ▼
                                  Queued Operation (if offline)
                                             │ flushed / sent
                                             ▼
                                   Message in Sent location
                                             │ provider sync
                                             ▼
                                  Cached Message (in Thread)
```

- Cancellation inside the Undo-Send Window returns the message to Draft state; it MUST NOT reach the provider.
- After the window expires, delivery is one-way; the only recall is manual (delete from Sent — a provider operation).

### 3.3 Cache state rules (server authority — ADR-0002)

- The **Cache** mirrors provider state and is never authoritative; it MUST be fully rebuildable from providers (delete-and-resync must work).
- Every mutation is a provider operation. Offline, mutations become **Queued Operations**: applied locally immediately, replayed in order when connectivity allows, surviving app restarts.
- Conflict rule: on divergence between queued local state and provider state, the provider result wins.
- Queued Operations MUST be user-visible ("N changes pending") until fully flushed.

### 3.4 Thread display state (list pane)

- A Thread in the list is **Collapsed** (default; one representative row) or **Expanded** (its Messages listed inline, newest-first). Expansion is only via the explicit "open thread" action — never automatic.
- **Selection**: Collapsed thread → the thread's representative row is active. Expanded thread → the clicked Message row is active. Selecting a row scrolls the reading pane to that Message's inline rendering.
- A Thread is **unread** iff it contains ≥1 unread Message; the unread badge shows on the representative row.

### 3.5 Remote-content policy states

Per Message: **Blocked** (default) → **Allowed for this message** (via explicit action). There is no persistent per-sender exception in v1 — the allowed state applies to the currently displayed message only and resets on next open. Sandboxing (scripts/forms/active content stripped, never executed) applies in all states.

### 3.6 Rendering invariant

Mail HTML MUST render in a sandboxed context; mail-authored scripts, forms, iframes, and embedded objects MUST NOT execute in the application process. Remote Content obeys §3.5; links are clickable and open in the default browser.

### 3.7 App lifecycle states

- **Running** (window visible) ⇄ **Minimized** (taskbar) ⇄ **Tray** (no window; still syncing, still notifying).
- Close (X) → Tray. Tray icon click → restore to last **Session**. Quit only from the tray menu.
- Cold launch → first Account's inbox (no session restore). Restore-from-tray → exact Session (Account, view, selection, scroll position).

### 3.8 Connectivity scope (v1)

Decided in ADR-0011 (#84). The v1 offline guarantee covers cached content only:

- **Available offline:** browsing cached Threads/Messages; opening Threads whose Messages are cached; searching the local cache (G6 measures this layer); compose and send queued as Queued Operations (§3.3) and delivered on reconnect; the Undo-Send Window.
- **Requires a connection:** whole-mailbox body search (server-side `q=`); opening Threads whose Messages are not cached (bodies are lazy-fetched per ADR-0009); new-mail visibility (G3); Labels/Folders structure sync.
- Search results MUST indicate which layer served them, and the UI MUST distinguish "sync not complete" (transient, until phase C finishes) from "offline" (structural) with distinct indicators.