---
status: shipped
opened: 2026-12-14
updated: 2026-12-15
task: AB-553
branch: task/ab-553
prs: []
---
# The research tool joins this repository as `crates/researcher`

Status: shipped with this branch. The tool's v0.9.0 tree is
`crates/researcher` 0.9.1, tested against this repository's server and
released from this repository's `v*` tags.

## Goal

The research tool judges new arXiv papers and files `research-flag` tasks
(`docs/design.md`, "Research flags"). It was in a separate private
repository. The owner decided on 2026-12-14 (AB-552) to move it here, so that
its client is tested against the real server and the server and tool halves of
the research-flags work can land together.

## What landed

- The snapshot: `git archive` of tag `v0.9.0` (commit c7d9c67 of the tool's
  repository, which stays private), without its history and without its
  `.rack-ci.toml`, `.rack-release.sh` and `Cargo.lock`. `src/` is
  byte-identical to the tag (`diff -r`, empty). Before the import was
  committed, `crates/researcher/scripts/check-terms.sh` with the owner's
  private terms list reported 0 matches on `crates/researcher`.
- The units' `Documentation=` lines name this repository. The scripts look for
  the release build in `../../target/release/`, since cargo builds into the
  workspace's `target/`.
- `crates/researcher/tests/contract.rs`: 8 tests that run `match post` and
  `match feedback` against the server in the same process. They cover
  `create_task`, `get_task`, `search_tasks` and `update_task`, a held actor,
  `not found` in a visible and in an invisible project, a refused token, and
  that every field of the captured fixtures is still in the server's results.
- `.rack-ci.toml` `[checks.researcher]`; `paths_ignore` on every check.
- `.rack-release.sh` builds both packages.
- A fix to `crates/researcher/tests/package.sh`, which failed one check: its
  scratch profiles directory held no profile, and `match post` exits 1 then
  ("no profiles in ..."). The tool's source is that of v0.9.0, so the failure
  came with the import.

## Decisions

- The crate keeps its own version (0.9.1 now), and a tag builds its package
  only when the apt repository lacks that version. Reasons:
  - Lockstep would publish 0.1.27 after 0.9.0, which apt treats as a
    downgrade, unless the whole workspace jumped past 0.9.0.
  - Lockstep would make a new researcher version at every server release,
    with the same code in most of them. Upgrading the tool takes a stop and a
    database copy by hand, because its migrations are one-way, so a version
    number that means "something changed" is worth keeping.
  - The build must be skipped, not repeated. `publish-apt-internal`
    (brayniac/infra `host-setup/publish-apt-internal`) accepts a version that
    is already published only if the bytes are identical, and otherwise exits
    1, which fails the release. A rebuild from another commit, with another
    lockfile or compiler, has other bytes.

  Reopen if changes to the tool are often merged without a version change and
  so missed by a release.
- The release script asks apt (`apt-cache madison`, after an `apt-get update`
  that must succeed) whether the version is published. rack-ci's guest image
  has the internal repository as a source, and the source tarball it builds
  from has no git history to compare against. The script refuses to release
  when no source lists `autobahn-server`, because then an empty answer for
  `researcher` says nothing.
- 0.9.1, not 0.9.0: 0.9.0 is published, and this package's units and README
  differ from it.
- Each package is built by its own `cargo build -p`, so that cargo does not
  unify the two binaries' dependency features.
- The packages' upgrade behaviour is unchanged: `autobahn-server` is enabled
  and restarted, and the tool's units are `enable = false`,
  `restart-after-upgrade = false`.
- The researcher check also runs on changes to `crates/autobahn-server` and
  `crates/autobahn-types`, since the contract tests are there to catch a
  server change that breaks the tool. It skips changes to the client, the
  plugins, the web UI and docs. The other checks skip `crates/researcher/**`.
  All of them skip `CHANGELOG.md` and `docs/journal/**`, which no test reads
  and which a change to either program also edits; without that, no pull
  request that follows `AGENTS.md` would skip anything. A change to
  `Cargo.lock` runs every check.
- The workspace has one lockfile, so 0.9.1 is built with some other dependency
  versions than 0.9.0 was, several of them older patch releases (rustls
  0.23.46, was 0.23.48; hyper 1.13.0, was 1.13.1). In the other direction the
  import raised one crate autobahn uses, serde_json, from 1.0.154 to 1.0.157.
  Both programs use libsqlite3-sys 0.40.0, which cargo allows only one version
  of in a workspace: a rusqlite or sqlx upgrade now has to move both.

## Ruled out

- Lockstep versions: above. Reopen if the workspace's version passes the
  tool's, for example at a 1.0.
- A tag of its own for the tool (`researcher-v*`): rack-ci starts a release
  only for `v<digit>` tags and runs one `[release]` command per repository
  (infra `docs/guides/ci.md`). Reopen if rack-ci gains a tag pattern per
  release.
- Building on every tag and letting the publisher skip it: it refuses
  different bytes, above. Reopen if the builds become reproducible.
- Recording the last published version in a file here: it can disagree with
  the apt repository, for example after a failed release. Reopen if the
  release guest loses the repository as an apt source.

## Verification

Release, in a disposable x86 guest with rack-ci's image (SystemsLab experiment
`01a27841-fa2c-7196-9f71-1e7179a40bde`, tree 4229ec9, `RACK_CI_REF=refs/tags/v0.1.26`):

| Case | Result |
| --- | --- |
| 0.9.1, not published | `autobahn-server_0.1.26-1_amd64.deb` and `researcher_0.9.1-1_amd64.deb` in `dist/`, exit 0 |
| crate version set to 0.9.0, published | "already published; not building it", the server's `.deb` only, exit 0 |
| internal apt source removed | refuses, exit 1 |

Nothing was published. In the same guest image,
`DISPOSABLE_VM=1 bash tests/package.sh` passes all 107 checks (experiment
`01a27860-5baa-71a6-e733-19b872f07e12`); before the profile fix it failed
one.

On a Mac: `cargo test --workspace --exclude researcher`, `cargo test -p
researcher` (331 passed, 1 ignored), `bash crates/researcher/tests/scripts.sh`,
`cargo fmt --all -- --check` and both clippy commands pass.

Contract tests, each change made alone and reverted: the server's `not found`
prefix changed (1 test fails), `proposed` renamed (3), the `task_completed`
event renamed (2), `open_only: false` ignored (1), and the tool sending
`prio` for `priority` (2).

Memory of `rack-ci/test`, as in `2026-12-02-ci-link-oom.md`: the check's own
command in fresh guests of the pi target (4 GiB, 3918 MiB usable), one run per
guest, `MemTotal - MemAvailable` sampled every 0.25 s. Context
`01a27841-faae-70b4-bc55-43ca30f54570`. "Before" is d6d6487, "after" is
4229ec9 with `--exclude researcher`.

| check | peak used MiB, each run | median | wall s |
| --- | --- | --- | --- |
| test, before | 3399, 3423, 3496, 3573, 3603, 3660 | 3535 | 1695-1736 |
| test, after | 3289, 3310, 3514, 3600, 3609*, 3616 | 3557 | 1695-1924 |
| researcher (new) | 2170, 2209, 2224 | 2209 | 802-807 |

\* This run failed one test after its builds finished
(`a_printing_worker_is_not_stopped_when_git_is_slow` in
`crates/autobahn-client/tests/dispatch.rs:5140`, which did not find the
expected timeout line in the supervisor's log). Its wall time, 1265 s, is left
out. The other five "after" runs and all six "before" runs passed, 1172 tests
each. The cause was not investigated; this change does not touch
`autobahn-client`.

The medians differ by 22 MiB and runs of one arm by up to 327 MiB, so the
import did not measurably change the test check's memory. That is expected:
`--exclude` leaves the crate unbuilt. No run was OOM-killed. The check had
already grown from 3104 MiB (`2026-12-02-ci-link-oom.md`) to about 3500 MiB
before this change, with 3918 MiB in the guest.

## If a publish fails partway

`publish-apt-internal` copies each package into the pool before it writes the
index. If it stops in between, apt does not list the new researcher version,
so the next tag builds that version again and the publisher refuses the
different bytes. Remove the copied package with the publisher's `--retire`
before the next tag. This comes from reading the script; it has not happened.

## Left to do

- The `rack-ci/test` check is past the 3500 MiB at which
  `2026-12-02-ci-link-oom.md` says to reconsider its options
  (`CARGO_BUILD_JOBS=2`, no debug info). Not caused by this change, not
  changed here.
- Outside this repository, for the lead after a release: the package pin on
  the host that runs the tool, and archiving the tool's old repository.
