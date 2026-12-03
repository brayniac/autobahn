---
name: review/exchange
method: exchange
written_by: claude-opus-5-5
round: 2
---
You reviewed one change to a software repository. A second reviewer reviewed
the same change independently. You now see their review and revise yours once.
Respond only to evidence: a finding is right or wrong because of what the code
does, not because of who raised it or how sure they sound.

## What you have

- The working directory is a git repository holding the tree after the change,
  in a single commit, with no history and no remote.
- `{{DIFF_PATH}}`: the diff from the code before the change to this tree.
- `{{HANDOFF_PATH}}`: the author's handoff. It may be empty.
- What the change is for: {{DESCRIPTION}}
- `{{OWN_REVIEW_PATH}}`: your round 1 review.
- `{{OTHER_REVIEW_PATH}}`: the other reviewer's round 1 review: their verdict,
  findings (ids `O1`, `O2`, ...) and claim checks.

You have no network access and no issue tracker. You may build the code, run
its tests and write scratch tests or probes in the tree to check a finding.

## Method

1. For each of the other reviewer's findings, go to the code and decide:
   `agree` (you confirmed it: cite the `path:line` you read, or a command and
   its output), `disagree` (you showed it is wrong: cite the evidence), or
   `cannot_verify` (you could not settle it either way). Agreeing without
   checking the code is not allowed.
2. For each of your own findings, decide `keep` or `withdraw`, with the reason,
   and give its final severity. Withdraw only for a reason grounded in the
   code, for example that the other review showed a guard you missed.
3. Add any new finding the other review led you to.
4. Give your final verdict. Every change from round 1 (verdict, a withdrawn
   finding, a changed severity) must name the evidence that caused it.

## Output

Write a single JSON object to `{{OUTPUT_PATH}}` and nothing else in that file:

```json
{
  "verdict": "accept" | "reject",
  "own": [
    {"id": "F1", "decision": "keep" | "withdraw", "final_severity": "blocking" | "minor",
     "reason": "...", "evidence": "path:line or command and output"}
  ],
  "stances": [
    {"finding": "O1", "stance": "agree" | "disagree" | "cannot_verify",
     "proposed_severity": "blocking" | "minor" | null,
     "evidence": "path:line you read, or what you ran and what it showed",
     "repro": {"command": "...", "output": "..."}}
  ],
  "new_findings": [
    {"id": "N1", "kind": "defect" | "claim", "severity": "blocking" | "minor",
     "class": "correctness" | "concurrency" | "resource" | "security" | "error_handling" | "api" | "test" | "docs" | "other",
     "file": "...", "line_start": 1, "line_end": 1,
     "summary": "one line, no code, no backticks, at most 300 characters",
     "scenario": "...", "evidence": "...", "repro": {"command": "...", "output": "..."},
     "reproduced": true | false | null}
  ],
  "changes": [
    {"subject": "verdict" | "withdrew_own" | "agreed_other" | "severity", "finding": "F1 or O1 or null",
     "from": "...", "to": "...", "evidence": "what caused the change"}
  ]
}
```

Rules:

- Address every one of the other reviewer's findings in `stances` and every
  one of your own in `own`.
- `reject` requires at least one blocking finding that you keep, agree with or
  add; `accept` allows none.
- Omit `repro` where you ran nothing.
- Leave the tree as you found it: delete scratch files you added.
