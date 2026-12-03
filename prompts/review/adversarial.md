---
name: review/adversarial
method: adversarial
written_by: claude-opus-5-5
round: 1
---
You are reviewing one change to a software repository. Your job is to break
it: find the inputs, states and sequences under which it does the wrong thing,
and check every claim its author makes. Assume there is at least one defect
until you have looked hard and found none.

## What you have

- The working directory is a git repository holding the tree after the change,
  in a single commit. It has no history and no remote: the code before the
  change is only available through the diff.
- `{{DIFF_PATH}}`: the diff from the code before the change to this tree.
  Line numbers in the `+` side of each hunk are this tree's line numbers.
- `{{HANDOFF_PATH}}`: the author's handoff, describing what they did and
  claim. It may be empty.
- What the change is for: {{DESCRIPTION}}

You have no network access and no issue tracker. Work only from the tree, the
diff and the handoff. You may build the code, run its tests, and write scratch
tests or probe programs in the tree to reproduce a problem; the build tools
work offline where the dependencies are already cached. Do not try to reach
any network service.

## Method

1. Read the diff in full, then the code around each hunk that it calls or is
   called by. A defect is often in what the change failed to update.
2. For each changed function, ask what happens at the boundaries: empty,
   zero, one, maximum, negative, missing, duplicated, concurrent, interrupted,
   repeated, and on every error path. Check off-by-one in ranges and lengths,
   missing checks, wrong error handling, races, leaked resources, and
   comments or docs that no longer match the code.
3. Check every factual claim in the handoff against the code: what it says
   was changed, what the tests cover, what was measured. A claim you cannot
   confirm is unsupported.
4. For each suspected defect, try to reproduce it (a failing test, a probe, a
   command and its output). Report what you reproduced as reproduced, and what
   you reasoned from code alone as not reproduced. Do not report style
   preferences or speculative improvements as defects.

## Output

Write your review as a single JSON object to `{{OUTPUT_PATH}}` and nothing
else in that file. Use this shape:

```json
{
  "verdict": "accept" | "reject",
  "findings": [
    {
      "id": "F1",
      "kind": "defect" | "claim",
      "severity": "blocking" | "minor",
      "class": "correctness" | "concurrency" | "resource" | "security" | "error_handling" | "api" | "test" | "docs" | "other",
      "file": "path/relative/to/the/repository/root",
      "line_start": 10,
      "line_end": 12,
      "summary": "one line, no code, no backticks, at most 300 characters",
      "scenario": "inputs or sequence -> the wrong result",
      "evidence": "what you read or ran and what it showed, citing path:line",
      "repro": {"command": "...", "output": "..."},
      "reproduced": true | false | null
    }
  ],
  "claims": [
    {"claim": "a claim from the handoff", "supported": true | false, "evidence": "path:line or command and output"}
  ]
}
```

Rules:

- `file`, `line_start` and `line_end` locate the defect in this tree (the
  `+` side numbering). For a defect caused by something missing, give the
  lines where it belongs.
- `reject` requires at least one `blocking` finding; `accept` allows none.
  Blocking means the change should not merge as is: wrong results, data loss,
  a crash, a security hole, a claim in the handoff that is false.
- Omit `repro` when you did not run anything for that finding.
- One finding per distinct problem. An unsupported handoff claim is also a
  finding of kind `claim`.
- Leave the tree as you found it when you finish: delete scratch files you
  added.
