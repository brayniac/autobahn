---
status: shipped
opened: 2026-12-15
updated: 2026-12-15
task: AB-584
branch: task/ab-584
prs: []
commits: [0e9295d4]
---

# Journal sync: search a repository's docs/journal from the server

Continues [Knowledge search: cover task handoffs and review findings](2026-12-15-knowledge-search-handoffs-reviews.md) (AB-583, PR #176).

## Goal

Journals hold decisions, measured results and recorded dead ends, and an agent
in another repository, or with no checkout, could not search them. Copy them
to the server as one more `search_knowledge` source without giving the server
repository credentials. The behaviour is described in `docs/design.md`,
"Journal sync"; this entry records why.

## What shipped

In `0e9295d4`:

- `autobahn-client journal-sync` (`crates/autobahn-client/src/journal_sync.rs`).
- `GET` and `POST /api/projects/{KEY}/journal`
  (`crates/autobahn-server/src/service/journal.rs`), with the types, limits
  and frontmatter parser both sides use in
  `crates/autobahn-types/src/journal.rs`.
- Migration 0025: `journal_syncs` and `journal_entries`.
- `search_knowledge` source `journal`; `DocHit` has `commit` and `status`.
- `project-merge` moves or deletes the source project's entries.

## Decisions

- **A separate table, as the task expected.** `list_docs`, `project_brief`,
  `export` and `write_doc` read `docs` and need no change. The entries share
  `doc_sections_fts` with the other sources, so BM25 scores stay comparable
  (the reason AB-583 recorded).
- **The client sends the whole list of paths and hashes, and the server makes
  its copy equal to it.** Additions, changes and deletions are one rule in one
  transaction, and the stored set is always the journal at one commit. The
  commit is therefore stored once per project, and a hit on an entry the last
  sync did not change still has the last sync's commit, where
  `git show <commit>:<path>` prints the same text.
- **Older commits are detected by ancestry in the client and a base-commit
  check in the server.** Only the client has the history. Only the server sees
  two clients at once: one that fetched an older commit could otherwise post
  after one that fetched a newer commit. A sync with no changed entry still
  posts the new commit, because an unrecorded commit would let a sync from a
  commit before it through.
- **A synced commit that cannot be found in the fetched history is refused,
  with `--force` as the way out.** A rewritten branch, a lagging mirror and a
  shallow clone look the same from the client. The exception is a project whose
  `repo` changed since the last sync, where unrelated history is expected.
- **The default branch is asked of the remote.** `Repo::remote_default_branch`,
  which dispatch uses, trusts `refs/remotes/<remote>/HEAD`. That ref is local,
  so `git remote set-head` on an unmerged branch would publish it.
- **HTTP routes, not MCP tools.** A first sync of this repository is about
  1 MB, and agents do not need the tools in their context.
- **An unknown `status` word is stored.** Other repositories may use other
  words than this one's four. Only a missing or multi-word status is reported.
- **A skipped entry's earlier copy is removed.** Keeping it would show text
  the repository does not have at the hit's commit.
- **A merged project keeps one journal.** If the destination has been synced,
  the source's entries are deleted, because the next sync reads only the
  destination's `repo` and nothing could update them.

## Ruled out

- **Entries as docs under a path prefix**: they would appear in `list_docs`,
  `project_brief` and `export`, and `write_doc` could edit them. Reopen if
  docs get a read-only kind that those readers leave out.
- **Commit dates or sync times to order commits**: a commit date is set by the
  committer's clock, and a sync time says nothing about the commit. Reopen if
  the server gets a way to read history.
- **One request per entry**: a sync interrupted part-way would leave entries
  of two commits. Reopen if the 16 MiB limit has to be raised.
- **Journals of several repositories in one project**: the command checks the
  checkout against the one `repo` a project has. Reopen when a project needs
  the journals of the repositories in its `repos`; the tables then need the
  repository in their keys.

## Verification

On 2026-12-15, on macOS:

- `cargo test --locked -p autobahn-client --test journal_sync`: 12 passed.
  `cargo test --locked -p autobahn-server --test journal`: 7 passed.
- 17 mutations of the checks and filters, one at a time, each failed at least
  one of those tests: held actor, server repo check, base commit, deletion of
  unlisted entries, deletion of old index rows, merge with a synced
  destination, customer visibility, one hit per entry, ancestry, hash
  comparison, no send when nothing changed, dry run, default branch from the
  remote, `HEAD` instead of the fetched commit, remote match, `README.md`,
  symlink.
- The two debug binaries against a clone of this repository at `a2916a33`:
  108 entries added in 0.9 s, none skipped and none with a frontmatter
  problem; the second run reported 108 unchanged in 0.2 s (one run each).
- `cargo fmt --all -- --check` and `cargo clippy --locked --workspace
  --all-targets -- -D warnings` pass; `cargo test --locked --workspace`: 1753
  passed, 0 failed, 10 ignored.

## Left to do

- Running it on a schedule, which the task left out.
- The ranking effect of the fourth source on docs is not measured. AB-583
  measured that handoffs and reviews displace some docs. A caller that wants
  docs only passes `sources = ["doc"]`, as `search-eval` does.
