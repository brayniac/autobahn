# Agent instructions

## Engineering journal

This repository keeps an engineering journal in `docs/journal/`. Read
`docs/journal/README.md` for the format before writing an entry.

- For a non-trivial change (a feature, an investigation, a refactor or a
  migration), open or update the entry for it in the same PR as the work. Skip
  it for a typo, a lint fix, a version bump or a single-file mechanical change.
- Search `docs/journal/` first, including `status: no-go` entries, so a
  recorded dead end is not tried again without new evidence.
- Record decisions and ruled-out options with their reason and a reopen
  condition. Cite a PR, commit or file for every claim. Do not invent any.
- Close the entry (`status: shipped`, `no-go` or `superseded`), update
  `updated`, and update the index in `docs/journal/README.md` in the PR that
  ships the work.
- This repository is public. An entry must not name a client, an employer or an
  engagement.

## Worker prompt

The prompt autobahn-client gives a dispatched worker does not mention the
journal yet. A worker on a task that needs an entry gets this section from the
repository, so follow it as above. See `docs/journal/2026-12-01-adopt-journal.md`.
