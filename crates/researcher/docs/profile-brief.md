# Writing a research profile

A profile tells `researcher` which arXiv papers would help a project. It is
one TOML file, `<name>.toml` in the profiles directory, that lists the project's open problems
and the kinds of paper that would move each one forward. It also lists the
techniques the project has built, which a newer paper could improve on,
replace or contradict. An agent drafts it by reading the project's
repositories; a person edits it.
`profiles/examples/netstack.toml` in this repository shows the shape and
the fields, for a made-up project. The profiles in use are kept with the
instance that judges them, not in this repository; match the length and
register of a finished one there.

## Inputs

You are given a profile name and a list of repository directories under
a workspace directory. Read them; do not modify them. A local checkout
may be on a feature branch or behind its remote, and a remote-tracking
ref may not have been fetched. Of `upstream/main`, `origin/main` and
`main`, read the one with the newest commit:

```sh
git -C <repo> for-each-ref --sort=-committerdate --count=1 \
  --format='%(refname:short)' \
  refs/remotes/upstream/main refs/remotes/origin/main refs/heads/main
```

Read files with `git -C <repo> show <ref>:<path>` and history with
`git -C <repo> log <ref>`, and record that commit. If two of the refs have
diverged (each has commits the other lacks), say so in your handoff.

If a listed directory does not exist or is empty, leave it out of
`sources`, say so in your handoff, and draft from the others.

Read, in each repository, whichever of these exist:

1. `README.md` and `CLAUDE.md`: what the project is and how it is run.
2. `PRINCIPLES.md` or similar: constraints that rule papers in or out.
3. The engineering journal (`docs/journal/`, `journal/`): its index first,
   then every entry whose status is open, and the results and NO-GOs of
   shipped ones. Open entries and their "Left to do", "Open
   questions" and "Risks" sections are where the open problems are. A
   long entry is a series of dated sections: read its status paragraph,
   then the dated sections from the newest back. A later section
   supersedes an earlier "Next:" line or plan, in that entry or another;
   check that a problem is still open in the newest material before
   writing it. A status line ("open", "not merged", "not built") may be
   stale: check `git log` for a later commit or PR that did the work.
   Shipped entries, and the merged steps of open ones, are where the
   implementations are.
4. A backlog or roadmap file (`BACKLOG.md`, `ROADMAP.md`, `docs/backlog*`).
5. `git -C <repo> log --oneline -50 <ref>` for what is being worked on
   now. If a commit newer than the journal's last update reports a result
   (its subject names a measurement or an experiment directory), read its
   message and any README it adds under `experiments/`; it supersedes the
   journal's "Not measured" and "Next:" lines.
6. The project's design docs and docs site (`docs/*.md`, `docs-site/`),
   for what is built and which papers it follows.

Do not read the whole source tree. Read code only to settle what a document
leaves unclear.

## What to write

- A comment line near the top naming the commit of each repository you
  read (the newest-main ref above, `git rev-parse --short <ref>`), as in the
  example.
- `name`: the given profile name. `title`: one line naming the project.
- `sources`: the repository directory names you read.
- `summary`: four to eight lines. What the project is, what it runs on, what
  it is measured against, and what is in progress.
- `categories`: the arXiv categories a paper for this project would be filed
  under (`cs.OS`, `cs.DC`, `cs.PF`, `cs.DB`, `cs.NI`, `cs.AR`, `cs.LG`,
  `cs.CL`, `cs.DS`, ...). Three to six. Each one adds papers to read every
  day, so include a broad category such as `cs.LG` only when the problems
  need it.
- `exclude`: topics that share the keywords but would not help.
- `criteria` (optional, 1 to 600 words): rules for this project's verdicts,
  given to the judge after its general rules, which they take precedence
  over. Say what makes a paper strong, weak or none for this project. Write
  it when the profile's keywords also appear in papers about layers the
  project cannot act at or observe. Then name the layers that count, and
  state that a paper whose mechanism acts elsewhere is none, whatever words
  it shares with the problems. `profiles/examples/netstack.toml` has a
  short one.
- `seeds`: arXiv ids of systems papers a document names as relevant to an
  open problem, or compares the project against. Papers an implementation
  follows go in that implementation's `follows`, not here. Leave out model
  building blocks (attention, normalisation layers, position encodings,
  optimizers) and other papers the profile's categories would not surface.
  A document that names a paper without its arXiv id: find the id with the
  arXiv API, with the title only in the query, and include it only when
  the returned title and authors match. A paper not on arXiv is left out.

  ```sh
  curl -sG https://export.arxiv.org/api/query \
    --data-urlencode 'search_query=ti:"<title>"' -d max_results=3
  ```
- `[[problems]]`: three to six, one per open problem. If the sources show
  fewer than three, do not invent or split one to reach three: write the
  ones there are, let `profile check` fail, and say so in your handoff.
  Each has:
  - `name`: the problem in one line.
  - `detail`: 40 to 120 words. What is open, what has been measured or ruled
    out (with the numbers the source gives), and then "Useful:" followed by
    the kinds of paper that would help.
  - `keywords`: five to eight phrases a relevant abstract would contain.
- `[[implementations]]`: two to eight, one per technique the project has
  built that a paper could improve on, replace or contradict: an eviction
  policy, a kernel, a scheduling or batching scheme, a data layout, a
  driver design. Pick the techniques a reader of the literature would
  recognise, not plumbing (a CLI flag, a file format migration, a release).
  If the sources show fewer than two, write the ones there are, let
  `profile check` fail, and say so in your handoff; do not split one
  technique into two. Each has:
  - `name`: the technique in one line.
  - `detail`: 30 to 100 words. What is built, whether it is on by default or
    under what condition it runs, what it was measured to do (with the
    numbers and qualifiers the source gives), and then "Useful:" followed by
    the kinds of paper that would improve on it.
  - `keywords`: three to eight phrases a relevant abstract would contain.
  - `follows`: arXiv ids of the papers it implements or adapts, found with
    the arXiv API as for `seeds`. The exclusions under `seeds` do not apply:
    an attention kernel follows the attention paper it implements. Empty
    when it follows no paper.

Top-level keys go above the first `[[problems]]`, and every
`[[implementations]]` goes after the last problem's keys. TOML assigns
every key after a `[[problems]]` or `[[implementations]]` header to that
entry, and `profile check` rejects the unknown field.

## Rules

- Every number and claim comes from a file you read. Quote a figure with
  the qualifier the source gives it (which run, which machine, which arm).
  Do not combine figures from different runs into one comparison unless the
  source does.
- A problem is open work. A gap a project document records is open work
  whether or not a plan names it: a "Not implemented" list, the unbuilt
  parts of a standard or paper the document names, or a limitation a result
  records. Do not list unbuilt parts of a standard that no project document
  names. A shipped technique is an implementation, not a problem; a shipped
  result can also be context for a problem.
- Do not name a client, an engagement, a customer or a company's product
  that a repository mentions as the subject of consulting work. Describe it
  generically ("a cache workload", "the server under test"). Profiles are
  committed to a GitHub repository.
- Plain declarative prose, as in the example. No metaphor, no marketing.

## Where to write it

Write the file in the profiles repository you are given, at
`profiles/<name>.toml`: the checkout whose `profiles/` directory the
instance's `config.toml` names. Add nothing else and change no code.
Commit only the profile file.

## Done when

`researcher profile check <checkout>/profiles/<name>.toml` exits 0, or fails only
on the problem or implementation count as described above. The check
enforces:

- 3 to 6 categories and 3 to 6 problems;
- per problem, 40 to 120 words of `detail` and 5 to 8 keywords;
- 2 to 8 implementations;
- per implementation, 30 to 100 words of `detail` and 3 to 8 keywords;
- every seed and `follows` entry is an arXiv id;
- `criteria`, if present, 1 to 600 words.

Each problem's `detail` names what is open and what kind of paper would
help; each implementation's names what is built and what kind of paper
would improve on it.
