---
status: shipped
opened: 2027-01-01
updated: 2027-01-01
task: AB-5491
branch: task/ab-5491
prs: []
---
# gc's ref check of an own clone: remarks from the AB-4850 review

## Goal

Settle five remarks from the last review of AB-4850 (PR #349) on
`check_loose_refs` (`crates/autobahn-client/src/git.rs`), which reads a
sandboxed job's clone's loose branch, tag and stash refs before gc decides
whether the clone holds work
(`docs/journal/2026-12-31-job-tree-git-checks-rest.md`).
The safe direction is to keep a clone: a file the check newly lets through
must be one git skips too, shown against real git.

## What landed

`crates/autobahn-client/src` unless named otherwise:

1. `.DS_Store`: `git::check_loose_refs` skips an entry named `.DS_Store`, as
   it skips a name that ends in `.lock` (now any such name, a directory
   too, as git's `loose_fill_ref_dir` skips them before it looks at the
   type; before, only a file whose extension was `lock`).
2. Names git refuses: every other entry's path under the git directory must
   pass `git::is_ref_name` (the rules of `git check-ref-format`: no `..`,
   `@{`, control character, space or `~^:?*[\`, no part that is empty,
   starts with a dot or ends in `.lock`, no trailing dot), or the check
   fails and the clone is kept. `is_branch_link` uses the same function.
   Test: `git::tests::loose_refs_git_skips_are_refused_but_ds_store_and_locks`,
   which shows with git that `for-each-ref` lists none of those files and
   exits 0.
3. reftable: `supervisor::add_job_clone` runs
   `git init --quiet --template= --ref-format=files`, and on any failure
   runs it again without the option (a git before 2.45 has neither the
   option nor reftable). Test:
   `supervisor::tests::a_job_clone_has_files_refs_whatever_the_default`,
   which runs `add_job_clone` in a child of the test binary with
   `GIT_DEFAULT_REF_FORMAT=reftable`; it skips on a git whose plain `init`
   with that variable is not reftable. A first version set
   `GIT_CONFIG_GLOBAL` to a config with `init.defaultRefFormat=reftable`
   and passed without the fix: the test hygiene scrub
   (`test-support/hygiene.rs`, `GIT_VARS`) removes that variable in the
   child. git takes the environment variable over the config, and
   `--ref-format` over both (checked by hand with git 2.47.3).
4. One test per call site: `gc::confirm_on_remote` is public, and
   `gc_keeps_a_sandboxed_clone_with_an_unpushed_branch_or_a_stash`
   (`crates/autobahn-client/tests/dispatch.rs`) asserts that
   `gc::unpushed_work` returns `Unknown` and `confirm_on_remote` returns
   `Err(Unknown)` for a truncated branch and stash, each alone. It also
   asserts that a `.DS_Store` in `refs/heads` leaves `gc::check_work` at
   `None` (`unpushed_work` alone counts the pushed commit, as the clone's
   remote-tracking refs are stale; `check_work` then asks the remote).
5. Timing: measured, nothing changed (below).

`docs/design.md` (gc, own clone) says all of this.

## Measurement (item 5)

A repository made with `git fast-import` holding 20,000 loose branches
`refs/heads/b/NNNNN`, each on its own commit of one chain, no
`packed-refs`; git 2.47.3, 8 CPUs, load average 82 to 84 during the run,
warm page cache, three runs each. Not in the tree; the commands were run by
hand.

| Step | Time |
| --- | --- |
| The walk, in Python with the same calls per file as `check_loose_refs` (lstat, open with `O_NOFOLLOW`, fstat, read) | 2.3 to 3.0 s |
| `git for-each-ref --format='%(objectname) %(refname)' refs/heads refs/tags` (`own_clone_tips`) | 1.7 to 2.0 s |
| `git rev-list --count --stdin --not --remotes` on the 20,000 tips | 0.6 s |

So neither the walk (the Rust one does the same calls with less overhead
than Python) nor git on the refs takes the 157 s of the review. Not
measured: a cold page cache, and the sandbox starts around each git, which
`docs/journal/2027-01-01-sandboxed-job-wait.md` measured at 0.75 to 3.3 s
each at a similar load. Reopen if gc of a clone with many refs is slow
outside the tests: time `check_loose_refs` and each git command of
`unpushed_work` there.

## Decisions

- Skip `.DS_Store` by name only, not every dotfile: git skips every name
  that starts with a dot, but a dotfile other than that one comes from no
  known program, and keeping the clone is the safe side.
- The `--ref-format=files` retry runs on any failure of the first `init`,
  not on a matched message: git translates "unknown option", and a failure
  for another reason fails the retry too.
- Test `confirm_on_remote` by making it public, as `check_work` runs it only
  after `unpushed_work` passes, so no sweep reaches it with a truncated ref.

## Ruled out

- Reading reftable refs: it would need a reftable reader in the supervisor,
  for a format the supervisor now never makes. Reopen if a clone can be made
  some other way than `add_job_clone`.
- Only documenting reftable in `docs/design.md`: `--ref-format=files` is one
  option and removes the problem for git 2.45 and later.
- `-c init.defaultRefFormat=files` instead of the option: tried by hand,
  `GIT_DEFAULT_REF_FORMAT=reftable` in the environment wins over it, and
  not over `--ref-format`.

## Verification

On git 2.47.3, Linux, with the sandbox able to run
(`AUTOBAHN_TEST_REQUIRE_SANDBOX_RUN=1`, no test skipped):

- `cargo test -p autobahn-client --lib -- git::tests a_job_clone_has_files`:
  15 passed.
- `AUTOBAHN_TEST_REQUIRE_SANDBOX_RUN=1 cargo test -p autobahn-client --test
  dispatch -- gc_`: 7 passed on the final code. An earlier run failed the
  new `.DS_Store` assertion, which asked `unpushed_work` for `None`; it
  now asks `check_work`.
- `.autobahn/pre-handoff`: ok.

Each new test fails without its part (mutations made by hand, not kept):

- without the `.DS_Store` skip, the git test panics at the `.DS_Store`
  case;
- without the name check, it panics at the first name git refuses;
- without `--ref-format=files`, the supervisor test finds `reftable`;
- without the check in `unpushed_work`, the dispatch test's
  `unpushed_work` assertion sees `Unpushed { uncommitted: 0, unpushed: 1 }`;
- without the check in `confirm_on_remote`, its assertion sees `Ok(())`.

## Left to do

- Nothing for this task. CI skips the sandboxed gc tests (AB-6266), so the
  run above is the only one they had.
