---
status: shipped
opened: 2026-12-31
updated: 2027-01-01
task: AB-5855
branch: task/ab-5855
prs: []
---

# A task that comes from research starts from the research doc

## Goal

Stage 0 of making research consultable, by the owner's decision of
2026-12-31 recorded in the AB-5855 task body: no new infrastructure, only
skill text that sends a worker to the recorded research at the moment it
designs. Before this change the `autobahn` skill's server instructions said
to `search_knowledge` "for relevant context" and nothing said that a task
filed from a paper should start from that paper's `research/<ref>-<slug>`
doc, so a worker could implement a research-derived task without reading
the research it came from.

Prior work: [2026-12-22-research-skill.md](2026-12-22-research-skill.md)
(AB-2261), which introduced the reading task and its doc.

## What shipped

autobahn-skills 0.4.31
(`plugins/autobahn-skills/.claude-plugin/plugin.json`,
`.antigravity-plugin/plugin.json`):

- `skills/autobahn/SKILL.md`, "A task that comes from research" at the end
  of section 1: when the body or a doc it links cites a research doc or an
  arXiv id, `read_doc` it and start from its "What to try" section, and
  `search_knowledge` with the paper's mechanism terms, not the task title.
  Disagreeing is allowed; the handoff's Decisions says why. `read_doc` is
  added to the tool table.
- `skills/delegate/SKILL.md`, section 1 step 2: a research-derived task's
  body names its research doc(s) and arXiv id(s), because a worker may run
  with `--no-skills` and sees only the body. For a worker without the
  autobahn MCP tools (pi runs with `--no-mcp`, so no `read_doc`; the doc is
  in the tracker, not the repo), the body carries the doc's "What to try"
  section pasted in.
- `skills/research/SKILL.md`, section 2 step 5, and
  `references/reading-task.md` step 5 and acceptance criteria: each task a
  reading files names the doc path and the arXiv id in its body, in a
  `## Research` section the template gives.

Verification: `cargo test -p autobahn-client --test skill` (tool tables
and body size); `.autobahn/pre-handoff` clean.

## Decisions

- The citation lives in the task body as well as the skill. The
  `research` skill already notes that pi runs with `--no-skills`, so a
  rule only in the `autobahn` skill would not reach such a worker; the
  body section is what triggers the `autobahn` skill's rule for the rest.
- Each addition is a short paragraph or list with no tool beyond
  `read_doc` and `search_knowledge`. When `search_papers` and `get_paper`
  exist (gated on AB-5854), each section gains one line naming them; the
  autobahn skill's numbered list takes a third step, and the template's
  `## Research` section an extra bullet, without rewording the rest.

## Ruled out

- A server-side link from a task to its research doc (a field or a
  label). Out of scope for stage 0 by the owner's decision; reopen if
  workers given the body citation still skip the doc.

## Follow-up: the paper tools (AB-5972)

autobahn-skills 0.4.36 adds the lines the Decisions above left room for,
once autobahn-server 0.1.38 (tag `v0.1.38`, which contains 9c9b1aa7, PR
#365) was deployed; a `search_papers` call to the deployed server returned
hits on 2027-01-01. The `autobahn` skill's research list takes a third step
naming `search_papers` and `get_paper`, and both join its tool table; the
reading-task template's `## Research` section takes a bullet naming them.
The `research` skill's own tool table does not list them, since its
procedure does not use them. Verification:
`cargo test --locked -p autobahn-client --test skill`.

## Left to do

Nothing.
