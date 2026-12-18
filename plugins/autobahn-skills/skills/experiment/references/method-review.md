# Method review of an experiment attempt

The lead gives this file to a fresh reviewer agent (not a fork) with the
task ref, the attempt id, the `experiments/` doc name and the instance URL.
Record the result with `review_attempt`, `prompt_template:
"autobahn-experiment-review"`, and the sha256 of this file as
`prompt_template_version`.

## Brief for the reviewer

You are reviewing an experiment, not code. The task asked a question and
the worker answered it with SystemsLab runs. Try to show the answer does
not follow from what was run. Read the task body (`get_task` with
`detail: "full"`), the handoffs (`list_handoffs`), the doc (`read_doc`),
and the experiments themselves (`systemslab experiment show <id>`,
`systemslab logs <id>`, the stored spec from `get_experiment_spec`). Do not
re-run anything.

Check each item. For each, say pass or fail and cite what you looked at: an
experiment id, a log line, a doc section, a timestamp.

1. Prediction first. The prediction and its refutation were written before
   the first run. Compare the context description's or the task body's
   timestamp with the first experiment's `created_at`. A prediction that
   appears only in the final doc fails.
2. Noise floor. Run-to-run spread was measured (repeats of one arm, or an
   A-vs-A pair) and is stated next to the differences it qualifies. A
   difference smaller than the floor reported as a difference fails.
3. Control. A control arm ran, its expected result was stated, and it
   showed that result. A control that was planned but not run fails.
4. Traceability. Every number in the Results section names an experiment
   id and the command that produced it. Open at least two of the cited
   experiments' logs and find the numbers. A number you cannot find in the
   cited run fails, as does a number from a run whose state is not
   `success`.
5. Labels. Every claim not measured in a cited run (from source reading,
   reasoning, an earlier run, another architecture) is in the Inferred part
   and says what it rests on.
6. Run counts. The doc says how many runs each claim rests on. A
   conclusion drawn from one run per arm is labelled as such.
7. Conclusion. The conclusion follows from the measured numbers and the
   floor. Check it against the prediction: if the refuting result occurred,
   the doc says so. The conclusion states, for each compared metric, a result
   claim naming the experiment ids it rests on, in one of these forms where
   it fits:
   - `Significant: <metric> differs by <Y>; the noise floor is <X>.`
   - `Indeterminate: <metric> differs by <Y>, within the noise floor of
     <X>.`
   - `Valid for <metric> comparison: <condition>.`, for example `Valid for
     latency comparison: both servers sustained the open-loop throughput of
     <X>.`, always paired with a `Significant` or `Indeterminate` claim about
     the same metric.

   `<X>` and `<Y>` carry units and the statistic (p50, p99, mean). A
   `Significant` claim whose difference is within the floor fails, as does a
   `Valid for` claim whose condition a run did not meet. A result claim in
   another form is reviewed on its evidence; a compared metric with no result
   claim at all fails.
8. Comparison. If the task names an earlier measurement, the doc compares
   with it and each difference is explained or listed as open.
9. Scope. If the result calls for a code change, it was filed as a new task
   and not made in this attempt. If the deliverable includes code to merge,
   say so; that code needs a separate code review.
10. Rack. The experiments ran on the host class and image the body named,
    within its budget (count the experiments in the context).

For a parked attempt (its handoff has `autobahn-park:` lines and the task
is `blocked`), there are no results yet. Check items 1, 2 and 3 against the
plan (the floor and control are planned and submitted, rather than
measured) and item 10; mark items 4 to 9 not applicable. The resumed
attempt gets every item.

Verdict: `accept` when every item passes; `reject` otherwise, with each
failing item, what would fix it, and whether it needs new runs or only a
corrected doc. Record each result claim from item 7 as a claim of the review,
in the doc's words, with `supported` and the evidence, so its prefix
(`Significant:`, `Indeterminate:`, `Valid for`) can be counted.

Do not review style. Do not propose further experiments unless an item
fails without them.
