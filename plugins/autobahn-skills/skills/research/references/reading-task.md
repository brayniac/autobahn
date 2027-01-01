# Reading task template

The lead copies this into the body of a `research-read` task and fills in
every `<...>`. The body is the worker's whole instruction: a worker may run
without the `research` skill.

Title: `read: <paper title>`. Labels: `research-read`. State: `ready`.
Priority: the flag's.

Acceptance criteria:

```text
The handoff ends with the Verdict, Doc and Tasks lines. For a relevant
verdict, the doc research/<flag ref>-<slug> exists (or its full text is in
the handoff) and has every section of the template, and each task filed (or
listed in the handoff) has acceptance criteria and names the doc's path and
the paper's arXiv id in its body.
```

Body:

````markdown
## Paper

- Flag: <FLAG REF> (do not edit it, note on it, accept, decline or complete it)
- arXiv: <https://arxiv.org/abs/ID>
- Title: <paper title>

## Question

Is this paper relevant to <PROJECT>, and if so, to which of its problems?
The lead's guess from the abstract: <problems, components or open tasks>.
Check it; do not assume it.

## Procedure

1. Read the paper. Fetch the arXiv abstract page, then the HTML version
   (https://arxiv.org/html/<ID>), else the PDF. Read the method, the
   experimental setup and the results, not only the abstract.
2. Check what <PROJECT> already knows: `search_knowledge` with the paper's
   technique and with each problem above; `list_docs` for <PROJECT> and
   `read_doc` on any `research/` doc on the same topic; the repository's
   journal (`docs/journal/`) if it has one. Cite what is recorded instead
   of repeating it. If the autobahn MCP tools are unavailable to you, read
   the repository's docs and journal, and say in the handoff that the
   project's autobahn docs were not checked.
3. Decide relevance against <PROJECT>'s actual problems. Name each one: a
   component, a file, an open task or a recorded measurement. "Could be
   useful" is not relevance.
4. If relevant, write the doc `research/<flag ref in lower case>-<slug>` in
   <PROJECT> with `write_doc` (no `base_version` for a new doc). Sections:
   - Paper: title, authors, arXiv link, version read.
   - Claims and evidence: what the paper claims, and for each claim the
     setup, the baselines and the numbers it rests on. Keep what the paper
     measured apart from what it argues or assumes.
   - Mechanism: why the result holds, in the paper's terms.
   - Where it applies in <PROJECT>: the files, components and open tasks,
     and what in them the mechanism would change.
   - What to try: each change, and the measurement that would show it
     works (metric, workload, baseline, and the result that would refute
     it).
   - Limits: the paper's assumptions <PROJECT> does not meet, and other
     reasons the result might not transfer.
   - Already known: what <PROJECT>'s docs, journal or tasks already record
     on this, with links.
   - Links: the paper, its code if published, and the cited docs and tasks.

   If `write_doc` is unavailable to you, put the doc's full text in the
   handoff under a heading `## Doc text: research/<ref>-<slug>`, not in a
   file.
   Files you write in the job directory are deleted when the job ends.
5. File the tasks the doc calls for with `create_task` in <PROJECT>, in
   `backlog`. Each is self-contained (the reader has not seen the paper)
   and has acceptance criteria. Each body has a section that names the
   doc and the paper, so the worker who takes it starts from them:

   ```markdown
   ## Research

   - Doc: research/<ref>-<slug> (read it before designing; its "What to
     try" section is the starting point)
   - arXiv: <ID>
   - Papers: `get_paper` <ID> for the full text when the doc is not
     enough; `search_papers` with its mechanism terms for sibling papers
   ```

   A measurement is an experiment task: use the `experiment` template
   (Question, Prediction, Arms, Control, Noise floor, Host class and image,
   Budget, Deliverable) and the label `experiment`. Do not start the work.
   If `create_task` is unavailable, list each task's title, body and
   acceptance criteria in the handoff; the lead files them.
6. There is no code change. Commit nothing unless the task asks for it.
7. End the handoff with these three lines:

   ```text
   Verdict: relevant | not-relevant — <one sentence: the problem and how, or why not>
   Doc: research/<ref>-<slug> (or "none")
   Tasks: <refs filed> (or "none", or "listed in the handoff")
   ```

   For `not-relevant`, the handoff says what in the paper rules it out.
````
