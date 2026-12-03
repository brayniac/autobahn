# Changelog

Changes to autobahn-server and autobahn-client. Both are versioned together,
and a `v<digit>` tag builds the server's Debian package.

## Unreleased

### Added

- `autobahn-client notices` prints the jobs dispatched from this machine that
  failed, timed out, were canceled, are still running past their deadline,
  or whose supervisor is gone without a final state. Each one is printed once
  per `--session`; `--all` prints them all. It needs no token and always
  exits 0. `--hook claude` reads a Claude Code hook's input and prints the
  hook's reply. (AB-78)
- The autobahn-skills plugin (0.4.0) runs `notices` from Claude Code's
  `SessionStart`, `UserPromptSubmit` and `Stop` hooks. A `Stop` with a new
  notice is blocked once. The pi package adds an extension that runs it
  before each run, at the end of each run, and every 60 s while the session
  is idle. See docs/agents.md, "Notices of failed jobs". (AB-78)
- A job's `state.json` records `deadline_ms`, when the supervisor will kill
  the worker for running too long. (AB-78)

## 0.1.7 - 2026-12-02

### Upgrading from 0.1.6

- Installing the package restarts autobahn-server, and that start applies
  migrations 0005 (usage columns on `attempts`), 0006 (prompt template
  columns on `attempts` and `reviews`), 0007 (a new `catchup_marks` table)
  and 0008 (a new `project_key_aliases` table). Any `autobahn-admin` command
  run with the 0.1.7 binary applies them too. They add columns and tables
  and change no existing rows. (#33, #2, #10, #11)
- After those migrations, every 0.1.6 subcommand, `serve` included, exits 1
  against that database with `migration 5 was previously applied but is
  missing in the resolved migrations`. Rolling back needs a backup taken
  before the upgrade.
- To back up, install the `sqlite3` package (autobahn-server does not depend
  on it) and run the following as root before installing 0.1.7. It works
  with the service running or stopped. If a backup already exists, it prints
  a message and leaves the file alone; move an old backup aside first. Do
  not copy `autobahn.db` alone: the server does not checkpoint on stop, so
  recent writes stay in `autobahn.db-wal`, and a copy of `autobahn.db`
  without it can be missing them all.

  ```sh
  if [ -e /root/autobahn-0.1.6.db ]; then
    echo "/root/autobahn-0.1.6.db exists; not overwritten" >&2
  else
    sqlite3 /var/lib/autobahn/autobahn.db ".backup /root/autobahn-0.1.6.db"
  fi
  ```

- To roll back, run the following as root. Without a backup it does
  nothing. Otherwise it stops the service, deletes `autobahn.db-wal` and
  `autobahn.db-shm`, restores the backup, installs 0.1.6 and starts the
  service. Writes made after the backup are lost.

  ```sh
  if [ ! -e /root/autobahn-0.1.6.db ]; then
    echo "no backup at /root/autobahn-0.1.6.db" >&2
  else
    systemctl stop autobahn-server &&
      rm -f /var/lib/autobahn/autobahn.db-wal /var/lib/autobahn/autobahn.db-shm &&
      install -o autobahn -g autobahn -m 0640 /root/autobahn-0.1.6.db /var/lib/autobahn/autobahn.db &&
      apt install --allow-downgrades autobahn-server=0.1.6-1 &&
      systemctl start autobahn-server
  fi
  ```

- 0.1.7 serves `GET /metrics` without a token on the existing listener (see
  Added). Its output includes the key of every project that has attempts,
  worker model and agent names, token counts and cost. Before upgrading a
  server reachable from other machines, directly or through a proxy, set
  `AUTOBAHN_METRICS_EXCLUDE_PROJECTS` in `/etc/autobahn/server.env` for
  projects that must not appear. Entries are project keys (2-10 characters,
  A-Z then A-Z or 0-9, case-insensitive). An invalid entry makes the server
  exit at startup after it has applied the migrations, and the package
  install still succeeds. (#33)

### Removed

- The `recent_activity` MCP tool is removed, and calling it returns an
  error. `GET /api/activity?customer=&project=&limit=` returns the same events,
  newest first with progress notes, and `project_brief` includes a project's
  20 newest. `catch_up` covers a time window but leaves out progress notes
  and has no customer filter. (#10)

### Changed

- `write_handoff` refuses a task in state `done` or `canceled` with
  `conflict: <KEY-N> is <state>; a closed task takes no handoff. Reopen it
  with update_task`. 0.1.6 recorded it if the caller held the lease or was
  the task's last holder. (#4)
- `log_progress` from a holder whose lease has expired is refused with
  `conflict: your lease on <KEY-N> expired; claim_task again` until the
  lease sweeper clears the lease. The sweeper runs every 60 seconds. 0.1.6
  extended the expired lease. After the sweep, the call records the note and
  does not take the lease, as in 0.1.6. (#4)
- autobahn-client: dispatch refuses a branch name longer than 120 bytes.
  The branch can come from a handoff's `code.branch`. (#34)
- autobahn-client: a dispatched job's push remote and branch are fixed when
  the job starts, and finish refuses to push if that remote's URL has
  changed since. 0.1.6 chose the push target at finish. (#34)
- autobahn-client: when another client process's dispatch in the same
  repository sets or removes its job branch's upstream during a job, the
  job's warnings list it on a separate informational line instead of as
  `config: changed`. This needs both processes on 0.1.7, which records job
  branches in `.git/autobahn-job-branches/`. (#34)
- autobahn-client: dispatch names the job, the prompt and a new branch with
  the task's ref as the server returns it, so a task given by a former
  project key (see `project-rename`) runs under its current ref. 0.1.6 used
  the ref as typed. A task with a handoff branch continues on that branch,
  as in 0.1.6. (#11)

### Added

- `GET /metrics`: Prometheus text of attempt outcomes, reviews and usage,
  labelled by model, agent and project key. It needs no token. It answers a
  request whose `Host` is an IP address, a loopback name or a host listed in
  `--allowed-host` / `AUTOBAHN_ALLOWED_HOSTS`, and returns 403 otherwise.
  With an existing config no project is excluded.
  `AUTOBAHN_METRICS_EXCLUDE_PROJECTS` and `--metrics-exclude-project` (comma
  separated; the two lists are combined) leave projects out; an entry that is
  not a valid project key stops the server from starting. (#33)
- Usage: the server stores input, output and cache tokens, turns, API time
  and the agent's reported cost for each attempt, read from
  `claude-stream-json` and `pi-session-jsonl` trajectories when the attempt
  is recorded. Only `/metrics` serves them, as totals.
  `autobahn-admin training-backfill-usage` fills them for earlier attempts
  whose trajectory was stored (opted-in customers only). (#33)
- Attempts and reviews record `prompt_template` and `prompt_template_version`.
  `review_attempt` and the attempt upload accept both; 0.1.6 ignored them.
  The server refuses a version that is not 64 lowercase hex characters or is
  the sha256 of empty input, and refuses an empty or whitespace-padded name.
  autobahn-client 0.1.7's dispatch sends them for every attempt. Training
  exports include them. Rows recorded before the upgrade, or by a 0.1.6
  client, have neither. (#2)
- `attention` MCP tool and `GET /api/attention`: tasks waiting on a person
  (in review, a failed attempt not followed by a claim, open questions in the
  latest handoff, an expired lease, blocked), across every visible project or
  one. (#10)
- `catch_up` MCP tool and `GET /api/catchup`: events in a window for one,
  several or all visible projects, and who holds which task now. Without
  `since` or `after_event`, the window starts after the caller's mark: the
  last event id returned to that actor, shared by all its sessions. If there
  is no mark, the window is the last 24 hours. A call over all projects
  without `since` or `after_event` moves the mark, over MCP or HTTP alike.
  `after_event` continues a truncated result. (#10)
- `autobahn-admin project-rename OLD NEW [--force]` changes a project's key,
  and every task ref with it (`AB-12` becomes `AUTOBAHN-12`). The old key
  stays an alias: `OLD` and `OLD-N` keep resolving in every MCP tool and API
  route, and responses use `NEW`. `export` writes the project's docs under
  the new key, and `training-export` gives earlier attempts their new ref in
  the `task` field. Old refs in text (task and handoff bodies, docs, attempt
  prompts and trajectories, commit messages), git branches and external
  config are not rewritten. `/metrics` labels series with the
  current key, so a renamed project's series change label; an exclusion by
  a former key still applies. The rename is refused while a task in the
  project holds a live lease, unless `--force`. `create_project` and a
  rename refuse a key that is another project's former key. `catch_up`
  reports `project_renamed` events. (#11)
- Licensed under MIT OR Apache-2.0, stated in every crate's manifest and in
  `LICENSE-MIT` and `LICENSE-APACHE`. (#35)
