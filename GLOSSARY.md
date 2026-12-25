# Mail Client

A lightweight, tray-resident Windows 11 mail client that connects to Gmail and Microsoft accounts through their REST APIs, presenting mail offline-first with server-authoritative state.

## Language

### Accounts & Providers

**Account**:
One user identity on one mail provider, connected with its own credentials, whose server state is mirrored locally. An Account owns its Messages, Drafts, Signatures, and Labels/Folders.
_Avoid_: profile, mailbox, identity

**Provider**:
The remote mail service behind an **Account** (Gmail or Microsoft). Providers decide thread identity, folder/label semantics, and message size limits.

### Mail Content

**Message**:
A single email: the atomic unit of content, belonging to exactly one **Account** and one **Thread**.
_Avoid_: email, mail (as a noun for one item)

**Thread**:
A conversation grouping of related **Messages**. Thread identity is decided by the **Provider**, never by the client.
_Avoid_: conversation (reserved for the user-facing view), mail chain

**Remote Content**:
Content a **Message** references over the network (typically images). Blocked by default; permission is granted per message only and never remembered (no per-sender exceptions in v1).

**Attachment**:
A file carried by a **Message**. Fetched on demand; attachment contents are never indexed for search in v1.

**Metadata**:
The envelope-level description of a **Message** — sender, recipient, subject, date, snippet, and **Labels** — sufficient to list, sort, and route a **Message** without its **Body**.
_Avoid_: header (provider-specific), summary

**Body**:
The full content of a **Message**, as distinct from its **Metadata**. Fetched on demand and cached locally; a **Message** costs at most one network fetch for its **Body** per lifetime.

### Organization

**Label**:
A Gmail-style categorization: a **Message** may carry any number of **Labels** simultaneously.

**Folder**:
A Microsoft-style container: each **Message** location is a single **Folder**. Folders and Labels are the two provider dialects of the same user-facing idea — "where mail lives" — shown in the sidebar per Account.

### Composition

**Draft**:
An unsent message saved server-side, resumable and visible from every client of the **Account**.

**Signature**:
A formatted text block owned by an **Account**, manually inserted while composing. An Account has one or more Signatures; none are auto-appended in v1.

**Undo-Send Window**:
The configurable delay (default 30 s) between pressing Send and handing the message to the **Provider**, during which the send can be cancelled and the message returns to **Draft** state.

### State & Synchronization

**Cache**:
The local offline copy of an **Account**'s mail state. Never authoritative: it is rebuilt from the **Provider** and loses every conflict.

**Queued Operation**:
A user action (send, delete, move, flag) applied locally first and replayed against the **Provider** when connectivity allows. Queued Operations survive restarts and are user-visible until flushed.

**Session**:
What the app restores when reopened from the tray: the last Account, view, selection, and scroll position. A cold launch instead opens the first **Account**'s inbox.

### App Lifecycle

**Tray**:
The system-tray presence the app keeps while no window is shown. Closing the window parks the app in the **Tray** (still syncing, still notifying); only quitting from the tray menu stops the app.
