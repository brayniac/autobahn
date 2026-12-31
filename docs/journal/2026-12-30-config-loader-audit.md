---
status: shipped
opened: 2026-12-30
updated: 2026-12-31
task: AB-4316
branch: task/ab-4316
prs: []
---

# Audit: client.toml keys, switches and environment variables through the loader

## Goal

The tracker doc `research/ab-4070-mingbird-local-harness` (arXiv 2610.02001,
Section 4; "What to try", item 2) carries over a method from that paper. Its
authors walked 49 configuration surfaces and found a config section dropped
by a whitelist while 625 tests passed, because the tests injected the config
dict and skipped the loader (their A1). They also found an ablation switch
that turned off only one branch of what it named (A2). This task applies the
method to autobahn-client:

- list every client.toml key, project switch and environment variable that
  changes dispatch, supervisor or worker behaviour;
- for each, name a test that reaches it by parsing real text or a real
  environment, or say "none";
- add a loader-level test for each gap, or report a dropped setting;
- check that each on/off switch turns off all it is documented to.

This applies a method. It did not start from a known bug. The refuting
result would be that every surface already had a loader-level test. That is
not the outcome: 23 keys, two copy paths, the 12 `BASE_ENV` names other
than `PATH` and `HOME`, and 11 other environment variables had none
(below). Five of those variables still have none, and neither has the
default location of client.toml ("Left to do").

"Tested" here means that a test fails when the loader drops the key: it
sets the key in text to a value other than the default and asserts on that
value or its effect. A test that parses the key and asserts nothing about
it, or asserts only the default, does not count.

## Outcome

- No setting is dropped between client.toml and the code that acts on it.
  Every struct under `Config` derives `Deserialize` with
  `deny_unknown_fields` (`crates/autobahn-client/src/config.rs`). None uses
  `skip_deserializing` or a hand-written `Deserialize` (search below). So an
  unknown key is refused, and a known key is read.
- Two places copy the config after the parse, and those are where an A1 can
  happen here:
  1. The sandboxed worker's client reads a copy of client.toml
     (`Config::worker_view`, written as TOML by `Dispatcher::dispatch_job`).
     `toml` leaves out each `skip_serializing` field of `WorkerConfig`
     (`subscription`, `api_credit`, `idle_timeout_minutes`,
     `result_grace_seconds`, `gateway`, `needs_lease`,
     `autobahn_mcp_servers`). The doc comment said "every field but
     `token`, `set_env` and `set_env_from_file`". The test
     `worker_view_names_the_dispatched_server_and_drops_secrets` compared
     the views with `serde_json::to_value`, which skips the same fields, so
     it could not see the loss. Nothing a worker's client does reads those
     fields: it serves `list_workers` (agent, model, billing, notes and
     `WorkerConfig::check`, which reads none of them;
     `Dispatcher::current_workers`), `job_status`, `wait_job` and
     `extend_job` (job files, not the config), and `review_tier`
     (`[review]`, left out by design). So the drop changes no behaviour
     today. The new test
     `config_worker_view_file_reads_back_what_list_workers_shows` writes
     the file as dispatch does, reads it back with `Config::parse`, checks
     that `list_workers` shows the same thing, and pins the dropped fields.
     The doc comment of `WorkerConfig::worker_view` now names them.
  2. The supervisor reads `spec.json` (`jobfiles::Spec`), which
     `Dispatcher::dispatch_job` builds from the config. The skipped worker
     fields reach the supervisor as their own spec fields
     (`idle_timeout_ms`, `result_grace_ms`, `gateway`,
     `autobahn_mcp_servers`, `api_credit`). Every test in
     `tests/dispatch.rs` and `tests/supervisor.rs` builds the `Config` and
     `WorkerConfig` structs (`fn worker`, `fn dispatcher_cfg`) or sets the
     spec through hooks (`h.idle_timeout_ms`), so client.toml text to spec
     had no test. The new test
     `client_toml_keys_the_supervisor_reads_reach_spec_json` writes
     client.toml, loads it with `Config::load`, dispatches, and checks each
     key it sets in spec.json, `api_credit` and `trajectory_stdout`
     included.
- Keys no test reached through the loader, before this change (23):
  `allow_api_billing`, `[leads] tmux` and `credentials_warn_hours`,
  `[leads.projects.*] max_sessions_per_day` and `suspend_grace_minutes`
  (only the defaults were asserted), `[isolation] deny_read`, `[gateway]
  lease_wait_s` and `lease_ttl_s`,
  `[subscriptions.*.api_credit] workspace_id`, `allow_over_credit`,
  `poll_minutes` and `stale_minutes` (the tests used the default values),
  `[push] urls`, `ssh_commands` and `receive_packs`, `[gc] build_dirs`,
  `[maintain] interval_minutes` and `worker`, and the worker keys
  `token`, `max_jobs`, `model_name`, `attribution` and
  `set_env_from_file` (parsed, never asserted). Each now has a test (the
  "Keys" table).
- `needs_lease`, `lease_wait_s` and `lease_ttl_s` are read by nothing outside
  `config.rs`. That is as documented: "parsed and have no effect yet"
  (`README.md`, the `[gateway]` section; the doc comment of
  `WorkerConfig::needs_lease`). They are inert, not dropped.
- Switches: none turns off less than it says it does. Two had a path with
  no test. `[memory] enabled = false` in an attempt group:
  `Dispatcher::dispatch_group` reads the switch itself, apart from
  `Dispatcher::dispatch_job`, and only `pickup` and single dispatch had an
  "off" test. New:
  `memory_off_in_client_toml_makes_an_attempt_group_fetch_nothing`.
  `AUTOBAHN_WORKER`: of the eight tools `docs/design.md` ("Headless-worker
  guard") says it refuses, `complete`, `cancel_job` and `record_lead_usage`
  had no test through the binary (`record_lead_usage` had a unit test).
  They are added to `a_dispatched_worker_cannot_pickup_checkpoint_or_dispatch`.
- Environment variables: the earlier list missed the names held in lists
  (`dispatch::BASE_ENV`, `service::CAPTURED_ENV`, `config::BILLING_ENV_VARS`)
  and the names read through helpers (`env_get` in `sandbox.rs`,
  `Dispatcher::env_var`, the `get` closures in `LeadEnv::from_process` and
  `PiSessions::from_env_with`) or in shell text the client writes. The
  method below now finds them. New tests:
  `every_worker_gets_the_base_environment_and_nothing_else` (the 14
  `BASE_ENV` names, written out),
  `install_captures_every_listed_variable_from_its_environment` (the
  `CAPTURED_ENV` names, `SYSTEMSLAB_URL` among them), and, on Linux,
  `an_isolated_job_takes_what_its_sandbox_reads_from_the_environment`
  (`CARGO_HOME`, `PI_CODING_AGENT_DIR`, `AUTOBAHN_GATEWAY_URL`,
  `CARGO_TARGET_DIR`) and
  `an_isolated_claude_worker_needs_its_token_and_links_its_profile`
  (`CLAUDE_CODE_OAUTH_TOKEN`, `CLAUDE_CONFIG_DIR`). Still with no test:
  `GIT_SSH_COMMAND` and `GIT_SSH`, `AUTOBAHN_AGENT`, `AUTOBAHN_MACHINE`'s
  clap read, and `CLAUDE_CODE_OAUTH_TOKEN` in `LeadEnv::from_process`; see
  "Left to do".

## Method (to repeat it)

1. Keys. Every `pub` field of every `pub struct` in `config.rs`, made into a
   list `Struct.field` (`JobIsolation` is not deserialized and is skipped):

   ```sh
   awk '/^pub struct [A-Za-z]+ \{/{s=$3; next} s && /^\}/{s=""} s && /^    pub [a-z_0-9]+:/{f=$2; sub(":","",f); print s"."f}' crates/autobahn-client/src/config.rs > /tmp/keys.txt
   ```

   Then check that nothing bypasses the derive:

   ```sh
   grep -rn 'skip_deserializing\|impl<.de> Deserialize\|deserialize_with' crates/autobahn-client/src
   ```

   (Hits are only in `leads/server.rs`, `jobfiles.rs` and `mcp.rs`, none in a
   config struct.)
2. Tests that parse a key. This script collects the test text of the crate
   (`#[cfg(test)]` onwards in each `src` file, `tests.rs` files, and
   `tests/**`). It prints each key with the tests where it is assigned in
   TOML text (`key =`, `\nkey =`, or a `[table.key]` header) and the
   enclosing function. Run it as
   `python3 -I scan.py crates/autobahn-client /tmp/keys.txt`. The first run
   was on 83191f7, before the tests below were added.

   ```python
   import re, sys, pathlib
   root = pathlib.Path(sys.argv[1])
   keys = [l.strip() for l in open(sys.argv[2]) if l.strip()]
   texts = {}
   for p in sorted((root/'src').rglob('*.rs')):
       t = p.read_text()
       if p.name == 'tests.rs':
           texts[str(p.relative_to(root))] = t
       else:
           i = t.find('#[cfg(test)]')
           if i >= 0: texts[str(p.relative_to(root))] = t[i:]
   for p in sorted((root/'tests').rglob('*.rs')):
       texts[str(p.relative_to(root))] = p.read_text()
   fnpat = re.compile(r'\bfn ([a-z_0-9]+)\s*[(<]')
   for k in keys:
       s, f = k.split('.')
       if s == 'JobIsolation': continue
       pat = re.compile(r'(?:(?<![\w.])|(?<=\\n)|(?<=\\t))(?<!let )(?<!let mut )' + re.escape(f) + r'\s*=\s*[^=]|\[(?:[a-z_]+\.)?' + re.escape(f) + r'[\].]')
       hits = []
       for name, t in texts.items():
           for m in pat.finditer(t):
               fns = fnpat.findall(t[:m.start()])
               hits.append(f"{name}::{fns[-1] if fns else '?'}")
       uniq = list(dict.fromkeys(hits))
       print(f"{k}\t{len(uniq)}\t" + ", ".join(uniq[:6]))
   ```

   A field name shared by several structs (`enabled`, `workers`, `projects`,
   `repo`, `command`, `burn_window_hours`, `interval_minutes`, `worker`)
   matches in every one of them. Every hit was then read by hand: is the
   text under the right table, is the value other than the default, and
   does the test assert on the value or its effect? A hit that fails one of
   these does not count. That check moved `allow_over_credit`, `max_jobs`,
   `[maintain] interval_minutes` and `worker`, `poll_minutes`,
   `stale_minutes`, `token`, `set_env_from_file`, `max_sessions_per_day`
   and `suspend_grace_minutes` to the gap list; the mutation run of step 6
   moved `[leads] tmux`.
3. Copy paths. Every place the config is written out or copied after the
   parse:

   ```sh
   grep -rn 'worker_view\|toml::to_string\|Config::load\|Config::parse\|worker_config' crates/autobahn-client/src --include=*.rs
   ```

   Also every `skip_serializing` field of `WorkerConfig`, matched to the
   `Spec` field that carries it (`jobfiles::Spec`).
4. Environment variables. A name is read in one of six ways, and this
   script finds each in the non-test code of `src` (comment lines are
   blanked, and a `const X: &str = "NAME"` is resolved to its name):
   `std::env::var`, `var_os` (`std`); clap's `env = "..."` (`clap`); a
   helper that looks the name up in a captured environment, `env_get`,
   `env_var`, or a `get`/`set` closure (`helper`); a comparison `k == ...`
   (`compare`); a `&[&str]` list of names (`list`); and `$NAME` in shell
   text the client writes (`shell`), or `{X_ENV}=` read from another
   process's `/proc/<pid>/environ` (`format`). Run it as
   `python3 -I envscan.py crates/autobahn-client`. On this branch it prints
   60 names.

   ```python
   import re, sys, pathlib
   root = pathlib.Path(sys.argv[1])
   consts, srcs = {}, {}
   for p in sorted((root/'src').rglob('*.rs')):
       if p.name == 'tests.rs':
           continue
       t = p.read_text()
       i = t.find('#[cfg(test)]')
       srcs[str(p.relative_to(root))] = t[:i] if i >= 0 else t
   for t in srcs.values():
       for m in re.finditer(r'const ([A-Z_]+): &str = "([A-Z][A-Z0-9_]+)"', t):
           consts[m.group(1)] = m.group(2)
   NAME = r'"([A-Z][A-Z0-9_]+)"|([A-Z][A-Z_]*ENV)\b'
   kinds = [
       ('std', r'(?:env::var(?:_os)?|var_os)\(\s*(?:crate::[a-z_:]+::|autobahn_client::[a-z_:]+::)?(?:' + NAME + ')'),
       ('clap', r'env = (?:' + NAME + ')'),
       ('helper', r'(?:env_get\([^,]+,|env_var\(|get\(|set\()\s*(?:crate::[a-z_:]+::)?(?:' + NAME + ')'),
       ('compare', r'k == (?:' + NAME + ')'),
       ('list', r'&\[&str\] = &\[([^\]]*)\]'),
       ('shell', r'\$\{?([A-Z][A-Z0-9_]+)'),
       ('format', r'\{([A-Z_]*ENV)\}='),
   ]
   seen = {}
   for f, t in srcs.items():
       code = "\n".join("" if l.lstrip().startswith("//") else l for l in t.split("\n"))
       for kind, pat in kinds:
           for m in re.finditer(pat, code):
               line = code[:m.start()].count("\n") + 1
               if kind == 'list':
                   names = re.findall(r'"([A-Z][A-Z0-9_]+)"', m.group(1))
               else:
                   names = [g for g in m.groups() if g]
               for n in names:
                   n = consts.get(n, n)
                   seen.setdefault(n, []).append(f"{kind} {f}:{line}")
   for n in sorted(seen):
       print(n, "; ".join(sorted(set(seen[n]))[:4]))
   ```

   As a cross-check for a seventh way the script does not know, list every
   upper-case string literal with an underscore in the same code and read
   each one the script did not print (about 100; most are
   Landlock right names, git file names such as `MERGE_HEAD`, or names the
   client sets for a child):

   ```sh
   grep -rhoE '"[A-Z][A-Z0-9]*_[A-Z0-9_]*"' crates/autobahn-client/src | sort -u
   ```

   Names that client.toml supplies (a worker's `token_env` and `env`, a
   role's `token_env`, `admin_key_env`, `profile_env`) are read through the
   config, so they are listed by key, not by name. For each name, a test
   reaches it if it starts the binary with `.env(...)`, passes the name in
   the environment a `Dispatcher` is built with (the path `main.rs` uses),
   or sets it with `set_var` before the reading code runs, and asserts on
   the effect of the value.
5. Switches: every `bool` key and every value documented as "0 (or `""`, or
   `[]`) turns it off". Search the non-test code for each read site, compare
   it with what `README.md` and `docs/design.md` say the switch turns off,
   and look for a test of the off side.
6. Mutation check. A temporary patch (not committed) gave each field of
   every deserialized struct in `config.rs` a `deserialize_with` that
   returns the type's default when `AB4316_DROP=<Struct>.<field>` is set
   (and `default` on an `Option` field), and made `AB4316_DROP` drop one
   name from `BASE_ENV` or `CAPTURED_ENV`, one `env_get` name in
   `sandbox.rs`, one tool from the worker guard, the group path's memory
   switch, or `Config::default_path`'s read of `AUTOBAHN_CONFIG`. One build
   then served every run: each cited test was run with one key dropped,
   and first with none (the control). Results:
   - 143 valid runs, of 104 config fields and 17 names or switches, against
     the tests in the tables (two tests failed the control under the first
     patch, which made required keys optional, and the `service install`
     tests clear the child's environment; those were run again with a
     corrected patch). Every cited test failed with its key dropped,
     except five that the tables now mark: `parses_example` (`server`,
     `agent`), `parses_sweep` (`keep`, where the patch's default `[]`
     equals the test's value; a list is now set too),
     `leads_check_prints_the_route` (`tmux`) and
     `subscription_pacing_keys_parse_with_defaults` (`automatic_share`).
     After 5d3f2da the four tests that now assert their key fail with it
     dropped; `tmux` is caught by the spec test. `Config::default_path`'s
     read of `AUTOBAHN_CONFIG` survived
     `print_writes_nothing_and_redacts_secrets`, which reaches
     `service::plan`'s own read instead (the table says so).
   - The `BASE_ENV`, `CAPTURED_ENV`, sandbox and worker-guard tests failed
     with each name dropped that was tried (`USER`, `XDG_STATE_HOME`,
     `LANG`, `SYSTEMSLAB_URL`, `AUTOBAHN_MACHINE`, `AUTOBAHN_URL`, the six
     sandbox names, `complete`, `cancel_job`, `record_lead_usage`), and the
     group memory test with the group's switch ignored.
   - Not mutation-checked: the "file" cells that the review did not sample
     (`[gc]` retention days, `[resume.projects.*] systemslab`, `[memory]
     human_token_cmd`, `[host] job_memory_max_mib`, worker `env`,
     `[roles.*] token_env` in `tests/service_install.rs`), the `roles::tests`
     cells (the module failed with `token_env` dropped, and with
     `extra_mcp_servers` dropped), and the environment rows other than the
     ones named above. The list of runs is in the branch's handoff.

The scope is autobahn-client. The server's settings (for example the
project's `lead.enabled`, enforced in three places per `docs/design.md`,
"Lead settings") are outside it, apart from where the client reads them.

## Keys

"parse" is a unit test that deserializes TOML text into `Config` or into
the sub-table's struct (`toml::from_str`, or `Config::parse` when the test
also needs its checks). "file" is a test that writes client.toml and has the
binary or `Config::load` read it. "new" is a test added in this change; "the
unit test" is
`config::tests::config_keys_without_another_loader_test_reach_their_readers`
and "the spec test" is
`tests/dispatch.rs::client_toml_keys_the_supervisor_reads_reach_spec_json`.
A sub-table parse is enough: the parent only nests it with
`#[serde(default)]`.

| Key | Test through the loader before this change | Added |
| --- | --- | --- |
| `server` | file: `tests/sandbox/linux.rs::a_workers_client_starts_when_client_toml_is_denied`, `mcp::tests::the_tools_use_the_current_server` (`parses_example` set it and did not assert it) | `parses_example` now asserts it |
| `allow_api_billing` | none (struct: `tests/dispatch.rs::api_worker_gets_its_key_when_allowed`) | new: the unit test |
| `dispatch_policy` | parse: `config::tests::dispatch_policy_parses_and_is_optional`; file: `tests/worker_guard.rs::initialize_instructions_send_a_non_worker_to_list_workers` | |
| `autobahn_mcp_servers` (top and worker) | parse: `config::tests::autobahn_mcp_servers_per_worker_top_level_and_default` | new: the spec test (worker's list) |
| `[roles.*] token_env`, `extra_mcp_servers` | parse: `roles::tests` helper `t`; file: `tests/service_install.rs::install_writes_every_roles_token` (`token_env`) | |
| `[gc] worktree_retention_days`, `job_dir_retention_days` | file: `tests/supervisor.rs::gc_dry_run_changes_nothing_and_lists_what_gc_removes` | |
| `[gc] uploaded_retention_days` | file: `tests/supervisor.rs::gc_dry_run_lists_uploaded_job_dirs_with_their_size` | |
| `[gc] build_dirs` | none (spec set directly in `tests/supervisor.rs`) | new: the unit test and the spec test |
| `[maintain] worker` | none (`maintain::tests::maintain_refuses_an_unrestricted_worker_before_sweeping` passes with it dropped: the default worker is refused too) | new: the unit test |
| `[maintain] interval_minutes` | none | new: the unit test |
| `[resume] interval_minutes` | parse: `config::tests::resume_takes_its_worker_per_project`; file: `tests/supervisor.rs::service_once_leaves_resume_off_when_its_interval_is_0` | |
| `[resume.projects.*] worker`, `repo`, `systemslab_url` | parse: `config::tests::resume_takes_its_worker_per_project` | |
| `[resume.projects.*] systemslab` | file: `tests/supervisor.rs` helper `resume_config` | |
| `[gateway] url`, `token_file` | parse: `config::tests::parses_gateway` | new: the spec test |
| `[gateway] lease_wait_s`, `lease_ttl_s` | none (default only, `parses_gateway`); inert by design | new: the unit test |
| `[push] urls`, `ssh_commands`, `receive_packs` | none (struct: `tests/dispatch.rs` helper `dispatcher_push`) | new: the unit test and the spec test |
| `[sweep] keep`, `engines` | parse: `config::tests::parses_sweep` (`keep = []`, which is not the default list) | new: the spec test; `parses_sweep` also sets a list |
| `[review] tiers`, `t1_model` | parse: `config::tests::review_tiers_are_off_by_default` | |
| `[memory] enabled` | parse: `config::tests::memory_delivery_is_off_by_default` (sets `enabled = true`) | |
| `[memory] human_token_cmd` | file: `tests/memory_cli.rs::memory_cli_binary_token_handling_and_end_to_end` | |
| `[isolation] enabled`, `[isolation.workers.*]`, `[isolation.projects.*]` (`enabled`, `read`, `ports`) | parse: `config::tests::isolation_for_job` | |
| `[isolation] tcp_ports` | parse: `config::tests::isolation_tcp_ports_parse_and_default_to_http_and_https` | |
| `[isolation] deny_read` | none | new: the unit test |
| `[leads] enabled`, `projects` | parse: `config::tests::leads_tables_parse_with_defaults_and_case_insensitive_keys`; file: `leads::tests` test ending "[leads] turned off winds every lead down" | |
| `[leads] max_concurrent` | parse: `leads::tests::max_concurrent_counts_every_project`, `a_lowered_max_concurrent_winds_the_newest_down` | |
| `[leads] tmux` | none (`leads::tests::leads_check_prints_the_route` passes with it dropped) | new: the spec test (`leads_tmux`) |
| `[leads] labels` | parse: `leads::registry::tests::tags_name_headless_workers_isolation_and_labels` | |
| `[leads] allow_unsandboxed_workers` | parse: `leads::registry::tests::unsandboxed_workers_refuse_leads_unless_allowed`, `leads::tests::unsandboxed_workers_refuse_launches_unless_opted_in` | |
| `[leads] subscription`, `subscriptions` | parse: `config::tests::lead_subscriptions_route_by_profile_and_are_checked` | |
| `[leads] credentials_warn_hours` | none (struct: `leads::tests`) | new: the unit test |
| `[leads] stale_demand_minutes` | parse: `leads::decide::tests::a_huge_stale_demand_window_never_expires`, `leads::tests::the_loop_expires_the_suppression_after_the_configured_window` | |
| `[leads.projects.*] repo`, `enabled`, `research_inbox`, `ready_aged`, `ready_aged_minutes` | parse: `config::tests::leads_tables_parse_with_defaults_and_case_insensitive_keys`, `leads::tests::demand_asks_carry_each_projects_opt_ins`, `config::tests::ready_aged_minutes_out_of_range_is_refused_on_load` | |
| `[leads.projects.*] command`, `start_after_minutes`, `min_gap_minutes` | file: `tests/leads.rs` (each lead test writes them, with 0 for the two timings); parse: `leads::tests` (`min_gap_minutes = 5`, `command`) | the parse test now asserts each, off its default |
| `[leads.projects.*] max_sessions_per_day`, `suspend_grace_minutes` | none (the parse test set them and asserted only the defaults of another project) | new: the parse test asserts each |
| `[leads.projects.*] idle_minutes` | parse: `config::tests::leads_tables_parse_with_defaults_and_case_insensitive_keys` (5, asserted as 300 s) | |
| `[host] min_available_mib`, `max_agent_jobs` | parse: `config::tests::host_values_that_cannot_gate_are_refused`, `host::tests::the_gate_names_the_limit_it_holds_on` | |
| `[host] admission_settle_secs` | parse: `host::tests::an_admission_holds_the_floor_for_the_settle_time` | |
| `[host] lead_memory_high_mib`, `lead_memory_max_mib` | parse: `leads::tests::the_host_floor_defers_a_launch_until_memory_frees` | |
| `[host] job_memory_high_mib` | parse: `config::tests::host_values_that_cannot_gate_are_refused` (`job_properties`) | |
| `[host] job_memory_max_mib` | file: `tests/interrupt.rs::a_client_whose_binary_was_deleted_still_starts_scoped_jobs` | |
| `[subscriptions.*] vendor`, `profile`, `profile_env` | parse: `config::tests::lead_subscriptions_route_by_profile_and_are_checked` | |
| `[subscriptions.*] pacing`, `burn_window_hours`, `burn_share` | parse: `config::tests::subscription_pacing_keys_parse_with_defaults`; `budget::tests` helper `sub` | |
| `[subscriptions.*] automatic_share` | parse: `budget::tests::share_zero_always_pauses_and_share_one_never_does` | `subscription_pacing_keys_parse_with_defaults` now asserts 0.25 |
| `[subscriptions.*] credentials`, `keychain_service` | parse: `budget::tests::a_missing_credentials_file_reads_the_profiles_keychain_item` | |
| `[subscriptions.*] usage_url` | parse: `budget::tests::the_budget_reads_usage_with_the_keychains_token` | |
| `[subscriptions.*.api_credit] grant_usd`, `cycle_day`, `reserve_usd` | parse: `config::tests::api_credit_tables_parse_and_are_checked`; `credit::tests` helper `credit` | |
| `[subscriptions.*.api_credit] admin_key_env`, `api_key_id`, `cost_url` | parse: `credit::tests::the_spend_is_read_with_the_admin_key_and_the_filter` | |
| `[subscriptions.*.api_credit] burn_window_hours` | parse: the `burn_window_hours = 0` case in `credit::tests` | |
| `[subscriptions.*.api_credit] poll_minutes`, `stale_minutes` | none (`credit::tests::readings_are_cached_for_poll_minutes` and `a_failed_read_fails_closed_after_the_stale_bound` set the defaults, 30 and 120) | new: the unit test (7 and 11) |
| `[subscriptions.*.api_credit] workspace_id` | none | new: the unit test (parse and check; the query parameter in `CreditBudget::fetch` is still untested) |
| `[subscriptions.*.api_credit] allow_over_credit` | none (default only; struct: `tests/dispatch.rs` helper `credit_cfg`) | new: the unit test |
| worker `agent`, `model`, `billing`, `headless`, `command`, `token_env` | parse: `config::tests::parses_example` (`billing` and `token_env` through `check_dispatch` and `resolve_token`; `agent` was set and not asserted) | `parses_example` now asserts `agent`, `model`, `headless` and `command` |
| worker `subscription` | parse: `config::tests::subscriptions_resolve_and_bad_references_are_refused` | |
| worker `api_credit` | parse: `config::tests::api_credit_tables_parse_and_are_checked` | new: the spec test |
| worker `token` | none (the isolated tests write it to a scratch client.toml the worker must not read; `worker_view_names_the_dispatched_server_and_drops_secrets` passes with it dropped) | new: the unit test (`resolve_token`) |
| worker `env` | file: `tests/require_env.rs` helper `write_config` | |
| worker `set_env` | file: `config::tests::set_env_needs_a_private_file_and_is_not_serialized` (the mode check) | the same test now reads the value back with `fixed_env` |
| worker `set_env_from_file` | none (parsed in the same test, never asserted) | new: the same test reads the file's value with `fixed_env` |
| worker `max_minutes`, `idle_timeout_minutes` | parse: `config::tests::max_minutes_takes_the_old_name_and_writes_it` | new: the spec test |
| worker `result_grace_seconds` | parse: `config::tests::result_grace_defaults_clamps_and_applies_to_claude_stream_json_only` | new: the spec test |
| worker `max_jobs` | none (struct: `tests/supervisor.rs`) | new: the worker-view test asserts `Some(2)` |
| worker `gateway`, `needs_lease` | parse: `config::tests::parses_gateway` | new: the spec test (`gateway`) |
| worker `notes` | file: `tests/worker_guard.rs::initialize_instructions_send_a_non_worker_to_list_workers` | |
| worker `trajectory_format`, `trajectory_stdout` | parse: `config::tests::antigravity_stream_requires_trajectory_stdout`; file: `tests/require_env.rs` | new: the spec test |
| worker `model_name`, `attribution` | none (struct: `tests/dispatch.rs` helper `with_attribution`) | new: the unit test |

Project opt-in outside client.toml: `.autobahn/review-tiers.toml`
(`review_tier::load`). Its rules are parsed from text in
`review_tier::tests`.

## Environment variables

Left out, each with its reason:

- Test-only hooks: `AUTOBAHN_TEST_*`, `AUTOBAHN_SANDBOX_RUN_MUTANT` and
  `SWEEP_TEST_ORPHAN_KIND`. Each is read only under `cfg!(debug_assertions)`
  or inside a test.
- Names the client sets for a child and never reads itself:
  `AUTOBAHN_SANDBOX`, `AUTOBAHN_TASK`, `AUTOBAHN_JOB_DIR`,
  `AUTOBAHN_HANDOFF_PATH` and `AUTOBAHN_GATEWAY_TOKEN` (for a worker;
  `assemble_worker_env`), `AUTOBAHN_LEAD_SESSION` and `AUTOBAHN_LEAD_CLIENT`
  (for a lead; `leads/mod.rs`), and the sandbox's `CLOUDSDK_CONFIG`,
  `AWS_CONFIG_FILE`, `GH_CONFIG_DIR`, `GIT_CONFIG_GLOBAL`, `SCCACHE_*` and
  `CLAUDE_CODE_TMPDIR` (`sandbox::prepare_job`). The worker's own client
  reads `AUTOBAHN_STATE_DIR` and `AUTOBAHN_WORKER` from that set; they are
  in the table.
- Read by shell text the client writes, not by the client:
  `AUTOBAHN_ATTRIBUTION_HOOK` (a re-entry guard inside the prepare-commit-msg
  hook, `shared_state::write_attribution_hook`), `DBUS_SESSION_BUS_ADDRESS` and
  `XDG_RUNTIME_DIR` (how long the lead wrapper waits for its systemd scope,
  `leads::tmux::WRAPPER`; the tmux tests remove both to get the no-systemd
  path), `PPID`.
- Named in a text for an agent, not read: `PI_SESSION_ID` (the
  `record_lead_usage` description).
- Logging only: `RUST_LOG`, read by `tracing_subscriber::EnvFilter` in
  `main.rs`, `supervisor.rs` and `service.rs`. It changes what is logged,
  not what is done.
- `CARGO_PKG_VERSION`: compile time (`env!`).

| Variable | Read at | Test through the real environment |
| --- | --- | --- |
| `AUTOBAHN_URL` | clap `env` (`main.rs` and each subcommand) | `tests/journal_sync.rs::the_command_lists_changes_with_dry_run_and_sends_nothing` |
| `AUTOBAHN_TOKEN` | clap `env` | `tests/journal_sync.rs::the_command_lists_changes_with_dry_run_and_sends_nothing` |
| `AUTOBAHN_STATE_DIR` | clap `env` | `tests/service_install.rs`, `tests/sandbox/linux.rs` |
| `AUTOBAHN_AGENT` | clap `env` (`main.rs`) | none (tests pass `--agent`) |
| `AUTOBAHN_MACHINE` | clap `env` (`main.rs`, `service.rs`); `CAPTURED_ENV` | captured: new `install_captures_every_listed_variable_from_its_environment`; the clap read: none (tests pass `--machine`) |
| `AUTOBAHN_SESSION` | clap `env` (`notices.rs`) | `tests/notices.rs` |
| `AUTOBAHN_CONFIG` | `service::plan` (service install's own lookup); `CAPTURED_ENV` | `tests/service_install.rs::print_writes_nothing_and_redacts_secrets` (the worker's `token_env` and `env` come from the file it names) |
| `AUTOBAHN_CONFIG` | `Config::default_path` (every other command; a worker's own client finds its copy through it) | `tests/dispatch.rs::an_isolated_workers_own_client_calls_the_dispatching_server` (macOS) and `an_isolated_linux_worker_runs_sandboxed_and_still_hands_off` (Linux): the worker's client answers from the copy; `print_writes_nothing_and_redacts_secrets` passes with this read dropped |
| `XDG_CONFIG_HOME`, `HOME` | `memory_cli::default_human_token_path` | `tests/memory_cli.rs` |
| `XDG_CONFIG_HOME`, `HOME` | `Config::default_path` (client.toml's default location) | none |
| `AUTOBAHN_WORKER` | `main.rs` (`serve`), `notices.rs`, `service::run_main`, `gc.rs`, `Mcp::refuse_in_worker` | `tests/worker_guard.rs` (and `complete`, `cancel_job`, `record_lead_usage` now) |
| `AUTOBAHN_LEAD_UNATTENDED`, `AUTOBAHN_LEAD_SUBSCRIPTION` | `dispatch::scope::check` (captured environment) | `tests/dispatch.rs` (`dispatcher_env`), `tests/supervisor/groups.rs` |
| `AUTOBAHN_SUPERVISOR` | `procs::kill_owner_group` (`/proc/<pid>/environ`) | `tests/supervisor.rs` |
| `CLAUDE_CONFIG_DIR` | `Budget::fetch`, `notices.rs`, `Mcp::record_lead_usage_with`, `LeadEnv::from_process`, `Dispatcher::profile` | `tests/lead_usage.rs`, `tests/leads.rs`, `tests/notices.rs` |
| `CLAUDE_CONFIG_DIR` (the worker's) | `sandbox::prepare_job`: the profile the job's config directory links to | new: `an_isolated_claude_worker_needs_its_token_and_links_its_profile` |
| `CLAUDE_CODE_OAUTH_TOKEN` (the worker's) | `sandbox::prepare_job` refuses a Claude Code worker without it; `Dispatcher::dispatch_job` finds its file in `set_env_from_file` | new: the same test (the refusal); the token file: `tests/supervisor/roles.rs` |
| `CLAUDE_CODE_OAUTH_TOKEN` (the lead's) | `LeadEnv::from_process` | none: `tests/leads.rs` runs `from_process` through the `service` binary but never sets the variable |
| `CLAUDE_CODE_SESSION_ID`, `PI_CODING_AGENT` | `Mcp::record_lead_usage` | `tests/lead_usage.rs` |
| `CLAUDE_CODE_SESSION_ID`, `CLAUDE_CODE_MESSAGING_SOCKET` | `Dispatcher::dispatcher_id` (the job's dispatcher) | `tests/supervisor.rs` |
| `CLAUDE_CODE_MESSAGING_SOCKET` | `notices.rs` | `tests/notices.rs` |
| `PI_CODING_AGENT_DIR`, `PI_CODING_AGENT_SESSION_DIR` | `PiSessions::from_env_with` | `tests/lead_usage.rs` (`PI_CODING_AGENT_SESSION_DIR`); `PI_CODING_AGENT_DIR` through `from_env_with` in unit tests only |
| `PI_CODING_AGENT_DIR` (the worker's) | `sandbox::prepare_job`: the models copied into the job | new: `an_isolated_job_takes_what_its_sandbox_reads_from_the_environment` |
| `CARGO_HOME` (the worker's) | `sandbox::prepare_job`: the cargo config copied into the job | new: the same test |
| `AUTOBAHN_GATEWAY_URL` (set by dispatch from `[gateway] url`) | `sandbox::prepare_job`: a port the sandbox allows | new: the same test (the port in spec.json's ruleset) |
| `CARGO_TARGET_DIR` (set by dispatch, or the worker's `env`) | `sandbox::prepare_job`: a tree the worker may write | new: the same test; the value: `tests/supervisor.rs` (the worker's `env` passes the client's) |
| `GIT_SSH_COMMAND`, `GIT_SSH` | `Repo::open_checked_job_tree`, `Repo::open_with`, `Repo::open_bare` | none (`core.sshCommand` is tested, `tests/push_transport.rs`) |
| `BASE_ENV`: `PATH`, `HOME`, `USER`, `LOGNAME`, `SHELL`, `LANG`, `LC_ALL`, `LC_CTYPE`, `TERM`, `TMPDIR`, `XDG_CONFIG_HOME`, `XDG_DATA_HOME`, `XDG_CACHE_HOME`, `XDG_STATE_HOME` | `Dispatcher::worker_env`: the only names every worker gets; `service install` captures them | new: `every_worker_gets_the_base_environment_and_nothing_else`, `install_captures_every_listed_variable_from_its_environment` |
| `SYSTEMSLAB_URL` | read by no client code; the SystemsLab CLI that experiment resume starts inherits it; `CAPTURED_ENV` | new: `install_captures_every_listed_variable_from_its_environment` |
| billing variables (`BILLING_ENV_VARS` and `is_billing_var`) | dropped by `Dispatcher::worker_env` and `Repo::without_billing_env`; refused in a worker's `env` by `WorkerConfig::check` | `tests/dispatch.rs::billing_keys_are_dropped_even_if_a_config_lists_them` (`worker_runs_and_hands_off_for_review` also passes without the filter: the allowlist leaves the key out) |
| a worker's `token_env` name | `WorkerConfig::resolve_token` (captured environment) | `tests/dispatch.rs` (`WORKER_TOKEN`) |
| a role's `token_env` name | `roles.rs` | `tests/supervisor/roles.rs` |
| a worker's `env` names | `Dispatcher::worker_env` | `tests/require_env.rs` |
| the `admin_key_env` name | `CreditBudget::fetch` | `credit::tests::the_spend_is_read_with_the_admin_key_and_the_filter` (`set_var`) |
| `PATH` (the client's) | `service::own_path` (service install) | `tests/service_install.rs` |

## Switches

| Switch | Read sites outside tests | Off turns off all it says? |
| --- | --- | --- |
| `allow_api_billing` | `WorkerConfig::check` only, through `Config::check_dispatch` (dispatch, `groups.rs`, `experiment.rs`, `require_env`), `Dispatcher::current_workers` and `leads/registry.rs` | yes |
| worker `headless` | `WorkerConfig::check`; `leads/cli.rs` lists | yes |
| worker `trajectory_stdout` | `Sup::stdout_file` (stdout to `trajectory/stdout.jsonl`, else `worker.log`), gc rule 7 (`gc.rs`), the handoff fallback in `dispatch.rs` | yes; on from text reaches spec.json (the spec test); off is what most supervisor tests run |
| `[leads] enabled` | `LeadsConfig::enabled_projects`, `leads/mod.rs` | yes; off winds leads down, tested from a file (`leads::tests`) |
| `[leads.projects.*] enabled` | `LeadProject::enabled` through `enabled_projects`, `leads/mod.rs`, `leads/cli.rs` | yes |
| `allow_unsandboxed_workers` | `leads/registry.rs`, `leads/cli.rs` | yes |
| `research_inbox`, `ready_aged` | `leads/mod.rs`, into the demand ask | yes |
| `[isolation] enabled` and per-worker/project `enabled` | one function, `IsolationConfig::for_job`, read by `Dispatcher::dispatch_job` and `leads/registry.rs` | yes |
| `[review] tiers` | `review_tier.rs` | yes |
| `[memory] enabled` | `Dispatcher::dispatch_job` (with the `JobOptions` override), `Dispatcher::dispatch_group`, `Mcp::pickup` into `Client::pickup` | yes; the group path had no "off" test (new) |
| `allow_over_credit` | `Dispatcher::dispatch_job`; group slots, resume and maintain go through `dispatch_opts` | yes |
| worker `gateway` | `Dispatcher::dispatch_job`, `Dispatcher::check_group_worker` | yes |
| `needs_lease`, `lease_wait_s`, `lease_ttl_s` | none | inert, as documented |
| `AUTOBAHN_WORKER` | `Mcp::refuse_in_worker` refuses the eight tools `docs/design.md` names; `serve` in `main.rs` starts no recovery, upload or sweep | yes; `complete`, `cancel_job` and `record_lead_usage` now tested through the binary |
| `[resume] interval_minutes = 0` | `ResumeConfig::interval`, read by `experiment::resume_configured_every` for both experiment resume and the next slot of every attempt group (`groups::resume_and_log`, in the same branch), by `Dispatcher::needs_lead` (the group's note says no client starts the slot), and by `service.rs` | yes. Experiment resume off: `service_once_leaves_resume_off_when_its_interval_is_0`. Group slots off: no test asserts it; `tests/supervisor/groups.rs::a_lost_add_group_jobs_is_repeated_with_the_same_arguments` relies on it |
| `[host] admission_settle_secs = 0` | `host::Gate` (no settle wait) | yes, `host::tests::an_admission_holds_the_floor_for_the_settle_time` (its `= 0` case) |
| `[sweep] keep = []` | `SweepConfig` into spec.json; the sweep keeps nothing by name | yes, `config::tests::parses_sweep` (`keep = []`) |
| `idle_timeout_minutes = 0`, `result_grace_seconds = 0` | `WorkerConfig::idle_timeout`, `result_grace`, into spec.json | yes (accessor tests) |
| `burn_window_hours = 0` | `budget.rs`, `credit.rs` | yes, `budget::tests::burn_window_hours_zero_disables_the_burn_window` |
| `attribution = ""` | `WorkerConfig::attribution_line` | yes (the unit test) |
| `[gc] build_dirs = []` | `GcConfig::build_dirs` into spec.json | yes (the unit test) |

## Decisions

- The worker-view drop is recorded and pinned, not fixed. Writing those
  fields into the worker's copy would show a sandboxed worker more than it
  needs. No worker-side tool reads them. The test fails first if one comes
  to.
- `[host]` is left out of the spec test. Its memory keys make dispatch start
  the job in a systemd scope, which the test machine may not have.
  `tests/interrupt.rs` already reads `job_memory_max_mib` through the
  binary.
- The spec test cancels the job once spec.json is read. It checks what
  dispatch wrote, not what the supervisor then does: each spec field's
  effect has its own test with the spec set directly.
- The `BASE_ENV` and `CAPTURED_ENV` tests write the names out rather than
  iterate the constant, so a name dropped from the list fails them.
- File and line references are replaced by function names, which outlive
  edits.

## Ruled out

- A test that serializes every `Config` field and compares the round trip.
  It would flag each `skip_serializing` field, all of which are deliberate
  (spec.json and the worker copy carry them some other way or not at all),
  and it would not show that a consumer reads a key. Reopen if a field is
  ever added to `Config` without a parse test, which the scan above would
  find.

## Left to do

- `GIT_SSH_COMMAND` and `GIT_SSH` (`Repo::open_checked_job_tree`,
  `Repo::open_with`, `Repo::open_bare`) decide whether git runs with
  `BatchMode=yes`, and no test sets them. A test needs a child process with
  the variable set and an ssh remote (a fake `ssh` on `PATH` would do).
- `AUTOBAHN_AGENT` and `AUTOBAHN_MACHINE` are read only through clap's `env`
  attribute; no test sets them for that read. `CLAUDE_CODE_OAUTH_TOKEN` is
  read in `LeadEnv::from_process`, and no test sets it.
- The default location of client.toml (`Config::default_path` from
  `XDG_CONFIG_HOME`, else `HOME`): no test was found that reads the file
  there. `tests/memory_cli.rs` passes with either read dropped, and
  `tests/service_install.rs` with the first.
- The `workspace_ids[]` query parameter (`CreditBudget::fetch`) has no
  test; the key is now parsed, but the request it shapes is not checked.
- `[resume] interval_minutes = 0` stopping an attempt group's next slot has
  no test that asserts it.

## Verification

See "How to verify" in the branch's handoff; the commands are
`cargo test --locked -p autobahn-client config`, the integration tests
named above, and `.autobahn/pre-handoff`.
