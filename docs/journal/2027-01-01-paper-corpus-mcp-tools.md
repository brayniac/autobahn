---
status: shipped
opened: 2027-01-01
updated: 2027-01-01
task: AB-5856
branch: task/ab-5856
prs: []
---

# search_papers and get_paper: the arXiv corpus as MCP tools

Shipped in autobahn-server: two MCP tools that proxy the researcher's paper
search and full-text routes, so a lead or worker can consult the corpus
mid-task. This is the MCP half of the work whose researcher half is
[the paper search and text entry](2026-12-31-researcher-paper-search-and-text.md)
(AB-5854, PR #362).

## Goal

The owner decided on 2026-12-31 that the arXiv corpus should be consultable
while an agent works. The researcher API has the search and the text; the
agents reach autobahn-server's MCP, not the researcher's host.

## What shipped

- `crates/autobahn-server/src/papers.rs`: argument checks, the result shapes,
  the paging of text and the error text. `search_papers {query, k?,
  category?, since?}` returns `matched` and hits with `id`, `title`,
  `snippet`, `categories`, `submitted` and `link`. `get_paper {id, offset?,
  max_chars?}` returns `id`, `version`, `link`, `status`, `pages`,
  `total_chars`, `offset`, `text` and `next_offset`.
- `ResearchClient::paper_search` and `paper_text`
  (`crates/autobahn-server/src/web/research_client.rs`) return
  `CorpusError`, which keeps the researcher's error code. The existing
  `get_json` maps every 404 other than `not_found` to "needs a newer
  researcher", so it would have lost `not_in_bucket`.
- `Mcp::with_research` (`crates/autobahn-server/src/mcp.rs`), built in
  `api::router` from `Config::researcher_url`.
- Tests: `crates/autobahn-server/tests/papers.rs` runs a real server and MCP
  client against a fake researcher (an axum router, the pattern of
  `tests/research_portal.rs`). It covers ranked hits, the part size caps and
  continuation, each researcher error code, a researcher that is down or
  not configured, and that neither the researcher's address nor its
  messages reach a result. Unit tests are in `papers.rs`.
- `docs/design.md` ("MCP tools" table and "Paper corpus tools"), README
  ("Research pages").

## Decisions

- The researcher is the one `serve --researcher-url` names, the same as for
  the `/research` pages, rather than a new flag or a `serve --config` block.
  One researcher serves both, and a second setting could point them at
  different corpora. If the API gains a token, it goes beside that URL.
- `k` is at most 25 (the researcher allows 100) and a text part at most
  50,000 characters (default 20,000). A hit is a few hundred bytes, and a
  40-page paper is over 150,000 characters (the test's 40 pages of 800
  words come to about 161,000), so a paper takes several calls and the
  caller can stop early.
- Offsets count Unicode scalar values over the whole text, with a
  `[page N/M]` line before each page. The researcher's route has no range,
  so the server fetches the whole text on every call and cuts the part.
  That costs one local request per part. The alternative, caching texts in
  the server, was not worth the state.
- Error text is written by the server from the code. The researcher's
  messages can name paths on its host (`text_missing` and
  `extraction_failed` in `crates/researcher/src/fulltext.rs`), so they go
  to the server log only. A `400` message is passed on, cut to 300
  characters, since it describes the arguments.
- The text timeout is 150 s because a first request downloads the PDF and
  runs pdftotext, which the researcher allows 60 s
  (`DEFAULT_EXTRACT_TIMEOUT`). The search timeout is 20 s; very common
  terms took 3 to 5.5 s on the synthetic corpus of the AB-5854 entry.

## Ruled out

- Passing the researcher's error messages through. They can name its
  filesystem. Reopen if a code turns out too vague to act on; then add that
  code's detail by name, not the raw message.
- A result that holds the whole paper. It would land a 150,000-character
  text in one context. Not to reopen.

## Verification

`cargo test -p autobahn-server --test papers` passed (5 tests), and so did
`cargo test -p autobahn-server --lib papers` (5 tests). The full
`cargo test --locked --workspace` run is recorded in the handoff.

## Left to do

- The one-line pointer to these tools in the skills that AB-5855 shaped for
  it (PR #361): a third numbered step in the `autobahn` skill's research
  subsection and a bullet in the reading-task template's `## Research`
  block. It waits for this to be deployed, so a skill does not name tools
  the server does not have yet.
- Hybrid retrieval (embeddings beside FTS), only if stage-2 query logs show
  FTS missing conceptual queries; file it then as an investigation with the
  measured misses.
