# Issue Tracker

This repository uses GitHub Issues for tracking bugs and feature requests.

- Repository: `pasi8787/runegale`
- Default branch: `main`

## Issue types

| Type | Default label | Meaning |
| --- | --- | --- |
| Epic | `epic` | A high-level tracking issue representing a large feature or goal. Child User Stories are linked as sub-issues. |
| User Story | `story` | A feature written from the user's perspective. |
| Task | `task` | A specific piece of work. |
| Bug | `bug` | An unexpected problem or behavior. |
| Request | `request` | A request of an idea or new functionality. |

## Templates

Issue form templates live in `.github/ISSUE_TEMPLATE/` (one YAML per type plus `config.yml`).

- Blank issues are disabled; general questions and early ideas go to GitHub Discussions.
- Each template pre-applies its type's default label.
- User Story titles follow `As a <user>, I want <goal>`; acceptance criteria use Given/When/Then.
- Bug reports require repro steps and a severity (Low, Medium, High, Critical).
- Epic bodies must state objective, success metrics, and scope.