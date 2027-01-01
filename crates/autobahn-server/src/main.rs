use std::path::PathBuf;
use std::time::Duration;

use clap::{Parser, Subcommand, ValueEnum};

use autobahn_server::api;
use autobahn_server::model::{MemoryAuthority, MemoryScope, MemoryType, ProjectMerge, Role, ts};
use autobahn_server::notify::NotifyConfig;
use autobahn_server::service::notifications::PayloadMode;
use autobahn_server::service::{
    MemoryImpact, MemoryReview, MemoryReviewAction, MemoryRoute, MergeOptions, ProposeTasksReport,
    RetractActorReport, Service,
};

#[derive(Parser)]
#[command(
    version,
    about = "Project tracker and knowledge base for people and agents"
)]
struct Cli {
    /// SQLite database file.
    #[arg(
        long,
        env = "AUTOBAHN_DB",
        default_value = "autobahn.db",
        global = true
    )]
    db: PathBuf,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Clone, Copy, ValueEnum)]
enum TrainingMode {
    In,
    Out,
    Inherit,
}

#[derive(Clone, Copy, ValueEnum)]
enum Intake {
    Trusted,
    Held,
}

impl Intake {
    fn as_str(self) -> &'static str {
        match self {
            Intake::Trusted => autobahn_server::model::INTAKE_TRUSTED,
            Intake::Held => autobahn_server::model::INTAKE_HELD,
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum Accept {
    Allow,
    Deny,
}

#[derive(Clone, Copy, ValueEnum)]
enum Claim {
    Allow,
    Deny,
}

fn claim_word(can_claim: bool) -> &'static str {
    if can_claim {
        "can claim tasks"
    } else {
        "cannot claim tasks"
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum OnOff {
    On,
    Off,
}

#[derive(Clone, Copy, ValueEnum)]
enum MemoryScopeArg {
    User,
    Customer,
    Project,
    Repository,
}

impl From<MemoryScopeArg> for MemoryScope {
    fn from(v: MemoryScopeArg) -> Self {
        match v {
            MemoryScopeArg::User => MemoryScope::User,
            MemoryScopeArg::Customer => MemoryScope::Customer,
            MemoryScopeArg::Project => MemoryScope::Project,
            MemoryScopeArg::Repository => MemoryScope::Repository,
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum MemoryTypeArg {
    User,
    Feedback,
    Project,
    Reference,
}

impl From<MemoryTypeArg> for MemoryType {
    fn from(v: MemoryTypeArg) -> Self {
        match v {
            MemoryTypeArg::User => MemoryType::User,
            MemoryTypeArg::Feedback => MemoryType::Feedback,
            MemoryTypeArg::Project => MemoryType::Project,
            MemoryTypeArg::Reference => MemoryType::Reference,
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum MemoryAuthorityArg {
    Owner,
    Agent,
}

impl From<MemoryAuthorityArg> for MemoryAuthority {
    fn from(v: MemoryAuthorityArg) -> Self {
        match v {
            MemoryAuthorityArg::Owner => MemoryAuthority::Owner,
            MemoryAuthorityArg::Agent => MemoryAuthority::Agent,
        }
    }
}

fn flags_word(files_flags: bool) -> &'static str {
    if files_flags {
        "files research flags"
    } else {
        "does not file research flags"
    }
}

fn accept_word(can_accept: bool) -> &'static str {
    if can_accept {
        "can accept tasks"
    } else {
        "cannot accept tasks"
    }
}

/// `serve --config`'s path. Unlike clap's own `PathBuf` parser it accepts
/// an empty value, which `serve` then treats as no config, so that an empty
/// AUTOBAHN_SERVER_CONFIG in an environment file means unset.
fn parse_config_path(s: &str) -> Result<PathBuf, String> {
    Ok(PathBuf::from(s))
}

fn parse_k(s: &str) -> Result<usize, String> {
    let k: usize = s.parse().map_err(|_| format!("invalid integer: {s:?}"))?;
    let max = autobahn_server::search_eval::MAX_K;
    if (1..=max).contains(&k) {
        Ok(k)
    } else {
        Err(format!("k must be between 1 and {max}, got {k}"))
    }
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the HTTP server (MCP at /mcp, JSON API at /api, read-only web UI at /).
    Serve {
        #[arg(long, env = "AUTOBAHN_LISTEN", default_value = "127.0.0.1:7400")]
        listen: String,
        /// TOML file that turns web sign-in on (AB-3948): public_origin,
        /// cookie_secure, [oidc] issuer/client_id/client_secret_file,
        /// [session] ttl_hours/state_file, and [[web.users]] entries mapping
        /// a Google account email to a user's human actor. Omit it and the
        /// server behaves as before: the web inbox answers with a pasted
        /// answer token and the sign-in routes stay unrouted. The variable
        /// is not AUTOBAHN_CONFIG, which names the client's own config file;
        /// an empty value counts as unset.
        #[arg(long, env = "AUTOBAHN_SERVER_CONFIG", value_parser = parse_config_path)]
        config: Option<PathBuf>,
        /// Extra hostnames accepted on /mcp, /metrics and the web UI, e.g. autobahn.internal. Repeatable.
        #[arg(
            long = "allowed-host",
            env = "AUTOBAHN_ALLOWED_HOSTS",
            value_delimiter = ','
        )]
        allowed_hosts: Vec<String>,
        /// Project keys left out of the unauthenticated /metrics output.
        /// Takes comma-separated keys and may be repeated. Adds to the keys
        /// in AUTOBAHN_METRICS_EXCLUDE_PROJECTS; it does not replace them.
        /// Keys are trimmed and upper-cased; an entry that is not a valid
        /// project key stops the server from starting.
        #[arg(long = "metrics-exclude-project", value_delimiter = ',')]
        metrics_exclude_projects: Vec<String>,
        /// Project keys the web UI hides. Takes comma-separated keys and may
        /// be repeated; adds to AUTOBAHN_UI_EXCLUDE_PROJECTS. When neither
        /// is given, the UI hides the projects left out of /metrics. Setting
        /// AUTOBAHN_UI_EXCLUDE_PROJECTS to an empty value hides none.
        #[arg(long = "ui-exclude-project", value_delimiter = ',')]
        ui_exclude_projects: Vec<String>,
        /// Base URL of a `researcher serve` instance for the `/research` web UI
        /// pages (e.g. `http://127.0.0.1:8095`). Omit to keep `/research*`
        /// unmounted and hide the Research nav tab.
        #[arg(long = "researcher-url", env = "AUTOBAHN_RESEARCHER_URL")]
        researcher_url: Option<String>,
        /// File holding the bearer token sent to the researcher of
        /// --researcher-url, for a researcher started with `serve
        /// --token-file`. Read once at start; it must be mode 0600 and hold
        /// one value. Needs --researcher-url. An empty value counts as
        /// unset; unset, requests carry no token.
        #[arg(long = "researcher-token-file", env = "AUTOBAHN_RESEARCHER_TOKEN_FILE")]
        researcher_token_file: Option<PathBuf>,
        /// Program run, with no shell and no arguments, for each push
        /// notification (owner questions, lead alerts): the payload as JSON
        /// on stdin, a 10 s timeout, output logged; exit 0 means sent.
        #[arg(long = "notify-command", env = "AUTOBAHN_NOTIFY_COMMAND")]
        notify_command: Option<PathBuf>,
        /// URL each push notification is POSTed to as JSON; a 2xx status
        /// means sent. With --notify-command too, both are used.
        #[arg(long = "notify-url", env = "AUTOBAHN_NOTIFY_URL")]
        notify_url: Option<String>,
        /// The server's public base URL, e.g. https://autobahn.example, for
        /// the links in notifications. Without it they carry paths only.
        #[arg(long = "public-url", env = "AUTOBAHN_PUBLIC_URL")]
        public_url: Option<String>,
        /// What a notification carries: full (the question's first 200
        /// characters and option labels, never its context) or minimal
        /// (kind, project, task and url only).
        #[arg(
            long = "notify-payload",
            env = "AUTOBAHN_NOTIFY_PAYLOAD",
            default_value = "full",
            value_parser = parse_notify_payload
        )]
        notify_payload: PayloadMode,
        /// Minutes a project with lead.enabled may need a lead, with no
        /// lead lease held and no capable client alive, before the server
        /// raises its no-capable-client alert (inbox and lead_alert
        /// notification).
        #[arg(
            long = "no-lead-alert-minutes",
            env = "AUTOBAHN_NO_LEAD_ALERT_MINUTES",
            default_value_t = autobahn_server::service::clients::DEFAULT_NO_LEAD_ALERT_MINUTES,
            value_parser = clap::value_parser!(i64).range(1..=10080)
        )]
        no_lead_alert_minutes: i64,
        /// Minutes between stuck-state scans (docs/stuck-scan.md); 0 turns
        /// the scan off.
        #[arg(
            long = "stuck-scan-minutes",
            env = "AUTOBAHN_STUCK_SCAN_MINUTES",
            default_value_t = autobahn_server::service::stuck::DEFAULT_SCAN_MINUTES,
            value_parser = clap::value_parser!(u32).range(0..=1440)
        )]
        stuck_scan_minutes: u32,
        /// A stuck detector's threshold in minutes, as DETECTOR=MINUTES
        /// (demand_unserved 120, ready_undemanded 360, attempt_untouched
        /// 720, group_idle 30 by default). Repeat for several.
        #[arg(
            long = "stuck-threshold",
            env = "AUTOBAHN_STUCK_THRESHOLDS",
            value_delimiter = ',',
            value_name = "DETECTOR=MINUTES"
        )]
        stuck_thresholds: Vec<String>,
    },
    /// Print the last stuck-state scan, its open findings and the silenced
    /// detectors (docs/stuck-scan.md), from the local database.
    Stuck {
        /// Only this project.
        #[arg(long)]
        project: Option<String>,
        /// Also list the newest 50 cleared findings.
        #[arg(long)]
        cleared: bool,
        /// Print the report as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Create a user.
    UserAdd {
        handle: String,
        #[arg(long)]
        name: String,
        #[arg(long)]
        admin: bool,
    },
    /// Issue a bearer token for a user, or for one of their agents.
    TokenCreate {
        handle: String,
        /// Agent name, e.g. claude-code. Omit for the user's own token.
        #[arg(long)]
        agent: Option<String>,
        #[arg(long, default_value = "")]
        label: String,
        /// Create the actor held: tasks it creates are proposed and wait
        /// for a trusted actor's accept_task. Without it a new actor is
        /// trusted. Refused if the actor already exists as trusted; use
        /// actor-intake to change an existing actor.
        #[arg(long)]
        held: bool,
        /// Create the actor as a worker: accept_task is refused for it.
        /// Use for the token autobahn-client's dispatch runs a worker with.
        /// Without it a new actor can accept. Refused if the actor already
        /// exists and can accept; use actor-accept to change it.
        #[arg(long)]
        worker: bool,
        /// Create the actor unable to claim: claim_task is refused for it,
        /// so it can propose tasks but not work on them. Without it a new
        /// actor can claim. Refused if the actor already exists and can
        /// claim; use actor-claim to change it.
        #[arg(long)]
        no_claim: bool,
        /// Create the actor with a factory role, e.g. integrator, which
        /// decides its intake and what it may do. Refused if the actor
        /// already exists without that role; use actor-role to change it.
        #[arg(long, value_parser = parse_role, conflicts_with_all = ["held", "worker", "no_claim"])]
        role: Option<Role>,
        /// Issue an answer token for the user: accepted only to answer owner
        /// questions (answer_question, `POST /api/questions/<id>/answer`),
        /// read them and whoami; refused for everything else. Paste it once
        /// on the web UI's /inbox/token page to answer from the inbox.
        #[arg(long, conflicts_with_all = ["agent", "held", "worker", "no_claim", "role"])]
        answer: bool,
    },
    /// Set an actor's factory role: lead, researcher, maintainer,
    /// security_auditor, worker, reviewer, security_reviewer, integrator,
    /// experimenter, perf_engineer, planner, release_operator or auditor. The
    /// role decides the actor's intake, whether it may accept, claim, review
    /// and complete, and whether it files flags; actor-intake, actor-accept,
    /// actor-claim and actor-flags are refused for it. none takes the role
    /// away and keeps the settings as they are. A change revokes the tokens
    /// of the actor's dispatched jobs.
    ActorRole {
        handle: String,
        /// Agent name, e.g. claude-code. Omit for the user's own actor.
        #[arg(long)]
        agent: Option<String>,
        /// The role, or none.
        role: String,
    },
    /// Set whether an actor may take a task's lease with claim_task: allow,
    /// or deny (for an actor that only proposes tasks). Leases it holds are
    /// kept until they end.
    ActorClaim {
        handle: String,
        /// Agent name, e.g. claude-code. Omit for the user's own actor.
        #[arg(long)]
        agent: Option<String>,
        #[arg(value_enum)]
        claim: Claim,
    },
    /// Set whether an actor files research flags: on, and a proposed task it
    /// created that carries the research-flag label, and whose title, body,
    /// acceptance and labels no other actor has changed, is a flag, left out
    /// of attention and the "Needs you" badge and counted in the brief's inbox
    /// and the overview's research flags column. Off by default. Takes
    /// effect on the next request; turning it off returns the actor's open
    /// flags to attention as ordinary proposed tasks.
    ActorFlags {
        handle: String,
        /// Agent name, e.g. claude-code. Omit for the user's own actor.
        #[arg(long)]
        agent: Option<String>,
        #[arg(value_enum)]
        flags: OnOff,
    },
    /// Mark existing open tasks carrying `--label` proposed (in backlog) so
    /// they enter the intake inbox (docs/design.md, "Research flags" ->
    /// "Existing flags"). Selects tasks carrying `--label`, created by an
    /// actor with `files_flags` on, in `backlog` or `ready`, with
    /// `proposed = 0`, no `task_accepted` event, and neither `relevant` nor
    /// `not-relevant`. Tasks with a live lease are skipped and reported. Runs
    /// one transaction per project and is safe to repeat. Run with `--dry-run`
    /// first.
    ProposeTasks {
        /// Task label to match (e.g. `research-flag`).
        #[arg(long, required = true, value_name = "LABEL")]
        label: String,
        /// Limit to one project (current key or former key alias).
        #[arg(long, value_name = "KEY")]
        project: Option<String>,
        /// Report what would change and any skipped leased tasks without
        /// writing to the database.
        #[arg(long)]
        dry_run: bool,
    },
    /// Set whether an actor may accept proposed tasks with accept_task:
    /// allow, or deny (for worker actors).
    ActorAccept {
        handle: String,
        /// Agent name, e.g. claude-code. Omit for the user's own actor.
        #[arg(long)]
        agent: Option<String>,
        #[arg(value_enum)]
        accept: Accept,
    },
    /// Set an actor's intake: trusted (its tasks are created as asked) or
    /// held (its tasks are proposed, in backlog, until a trusted actor
    /// accepts them). Tasks it already proposed stay proposed.
    ActorIntake {
        handle: String,
        /// Agent name, e.g. claude-code. Omit for the user's own actor.
        #[arg(long)]
        agent: Option<String>,
        #[arg(value_enum)]
        intake: Intake,
    },
    /// List active tokens: id, user, agent, label and times. A job token that
    /// has expired is left out, though its job's next claim makes it valid
    /// again. Never prints a token.
    TokenList {
        /// Only this user's tokens.
        #[arg(long)]
        user: Option<String>,
        /// Include revoked and expired tokens.
        #[arg(long, conflicts_with = "holders")]
        all: bool,
        /// For each active token, how long it has been idle and the lead
        /// sessions and jobs whose lease it renewed in the last 30 minutes.
        /// A token used but held by no lease is shown with holder `none`:
        /// an attended session, a subagent or a script.
        #[arg(long)]
        holders: bool,
        /// With --holders, only the token with this id.
        #[arg(long, requires = "holders")]
        id: Option<String>,
    },
    /// Revoke a bearer token, given the token itself, its id or its label.
    #[command(group(clap::ArgGroup::new("which").required(true).args(["token", "id", "label"])))]
    TokenRevoke {
        token: Option<String>,
        /// The token's id, from token-list.
        #[arg(long)]
        id: Option<String>,
        /// The token's label; refused if more than one unrevoked token has it.
        #[arg(long)]
        label: Option<String>,
        /// Revoke only if the token has not been used for this long (e.g.
        /// 30m, 2h, 1h30m; at least 5m). Otherwise revoke nothing, print
        /// when it was last used and what holds it, and exit with status 3.
        /// Bare --when-idle is --when-idle=30m.
        #[arg(
            long,
            value_name = "DURATION",
            num_args = 0..=1,
            require_equals = true,
            default_missing_value = DEFAULT_WHEN_IDLE,
            value_parser = parse_duration_ms,
        )]
        when_idle: Option<i64>,
    },
    /// Create a customer.
    CustomerAdd {
        slug: String,
        #[arg(long)]
        name: String,
    },
    /// Give a user access to a customer.
    MemberAdd { customer: String, handle: String },
    /// Opt a customer in to training (or out, with --off). This is the
    /// default for the customer's projects; a project's own project-training
    /// setting overrides it. Worker attempts' prompts, trajectories and diffs
    /// are stored and exported only for projects whose effective setting is in.
    TrainingOptIn {
        customer: String,
        #[arg(long)]
        off: bool,
    },
    /// Set a project's training setting: in, out, or inherit (follow its
    /// customer). A project's own setting overrides the customer's in either
    /// direction. PROJECT may be a former key. Prints the effective value.
    ProjectTraining {
        project: String,
        #[arg(value_enum)]
        mode: TrainingMode,
    },
    /// Write reviewed attempts from opted-in projects as fine-tuning data
    /// (JSON Lines) to a directory.
    TrainingExport {
        dir: PathBuf,
        /// Drop records containing text written by a model matching this
        /// glob, e.g. 'claude-*'. Repeatable.
        #[arg(long = "exclude-model")]
        exclude_models: Vec<String>,
        /// Keep records whose prompt (the task body, or a handoff it
        /// carries) was written by an excluded model, as long as no
        /// completion was. By default they are dropped too.
        #[arg(long)]
        prompts_may_contain_excluded: bool,
        /// File of model label renames, one `OLD=NEW` per line. Records
        /// name the attempt's model as NEW where it is stored as OLD.
        /// Without it /etc/autobahn/label-map is read if it exists.
        #[arg(long, env = "AUTOBAHN_LABEL_MAP", value_name = "FILE")]
        label_map_file: Option<PathBuf>,
        /// One more rename, `OLD=NEW`, repeatable. Replaces the file's
        /// entry for the same OLD.
        #[arg(long = "map-label", value_name = "OLD=NEW")]
        map_labels: Vec<String>,
    },
    /// Recompute token, turn and timing columns and the per-turn breakdown
    /// for attempts that have a stored trajectory and no usage or no
    /// breakdown recorded yet (every attempt recorded before the breakdown
    /// existed). Run once after upgrading.
    TrainingBackfillUsage,
    /// Compress every attempt trajectory and diff still stored as plain
    /// text (recorded before 0.1.26) with zstd, 16 rows per transaction.
    /// `serve` does the same in the background at startup; this runs it in
    /// the foreground and prints what it did. The database file does not
    /// shrink until `VACUUM`.
    AttemptsCompress,
    /// Change an attempt's model. Sets `attempts.model`, which
    /// `list_attempts`, the training export's model fields and the metrics
    /// labels read. Models named on trajectory turns and the attempt's
    /// handoff (`handoffs.model`) keep their stored values, so
    /// `--exclude-model` still matches a corrected attempt whose turns name
    /// the old model. Records a `model_changed` event with the old and new
    /// model, the reason and the caller, in the same transaction.
    AttemptSetModel {
        /// Attempt id, the `id` in a training-export record, or one from the
        /// MCP tool `list_attempts`.
        attempt: String,
        /// The new model identifier.
        model: String,
        /// Human-readable reason for the change.
        #[arg(long, required = true)]
        reason: String,
    },
    /// Backfill token usage on attempts that currently have none, matching
    /// each job id to its attempt. Reads either a directory of job
    /// subdirectories (`--jobs-dir`, parsing `trajectory/stdout.jsonl` or
    /// `worker.log` as `antigravity-stream-json`) or a JSON-lines file
    /// (`--jsonl`, or `-` for stdin) of `{job, model, conversation_id,
    /// duration_seconds, turns, usage}` (`turns` may also be inside `usage`;
    /// records without `turns` print a warning because `turns` cannot be
    /// filled later once usage is set). With `--jobs-dir DIR --print-jsonl`,
    /// emits that JSONL on stdout (holding only counts and ids, no transcript
    /// text) without opening the database, for piping to a remote server.
    /// Refuses to overwrite any attempt that already has usage recorded, skips
    /// records with invalid counts so they can be corrected and rerun, is safe
    /// to repeat, and records a `usage_backfilled` event per filled attempt.
    /// Run with `--dry-run` first.
    #[command(group(clap::ArgGroup::new("source").required(true).args(["jobs_dir", "jsonl"])))]
    AttemptBackfillUsage {
        /// Directory of `<job-id>/` subdirectories (`worker.log` or
        /// `trajectory/stdout.jsonl`), parsed as `antigravity-stream-json`.
        #[arg(long, value_name = "DIR")]
        jobs_dir: Option<PathBuf>,
        /// JSON-lines file of `{job, model, conversation_id, duration_seconds,
        /// turns, usage}`, or `-` for stdin.
        #[arg(long, value_name = "FILE")]
        jsonl: Option<PathBuf>,
        /// Check matches and report what would change without writing to the
        /// database.
        #[arg(long)]
        dry_run: bool,
        /// Extract counts from `--jobs-dir` and print JSON-lines records to
        /// stdout (no transcript text, opens no database) for `--jsonl -`.
        #[arg(long, requires = "jobs_dir", conflicts_with_all = ["jsonl", "dry_run"])]
        print_jsonl: bool,
    },
    /// Change a project's key, e.g. AB to AUTOBAHN. Every task ref changes
    /// with it (AB-12 becomes AUTOBAHN-12). The old key stays an alias: OLD
    /// and OLD-N keep resolving in every tool and endpoint, and responses
    /// use NEW. Text that mentions OLD-N, git branches and external config
    /// are not rewritten. Refused while a task in the project holds a live
    /// lease, unless --force.
    ProjectRename {
        old: String,
        new: String,
        /// Rename even though tasks in the project hold live leases.
        #[arg(long)]
        force: bool,
    },
    /// Move SOURCE's tasks, docs, workstreams, events and usage into DEST,
    /// and leave SOURCE empty and done. Moved tasks get new numbers from
    /// DEST's sequence. SOURCE and SOURCE-N keep resolving, to DEST and to
    /// the moved task, in every tool and endpoint; responses use the new
    /// ref. Docs move to SOURCE/<path> in lower case. Text that mentions
    /// SOURCE-N, git branches and external config are not rewritten. There
    /// is no undo: back up the database, then run it with --dry-run first.
    /// Refused while a task in SOURCE holds a live lease or has an attempt
    /// group that can still run jobs, and across customers.
    ProjectMerge {
        source: String,
        dest: String,
        /// Put moved tasks that have no workstream into this one. It must
        /// exist in DEST, or move there from SOURCE.
        #[arg(long, value_name = "SLUG")]
        workstream: Option<String>,
        /// Path prefix for moved docs [default: SOURCE in lower case].
        #[arg(long, value_name = "PREFIX")]
        doc_prefix: Option<String>,
        /// Merge although the projects' effective training settings differ.
        /// New attempts at moved tasks follow DEST's setting, except that
        /// content of tasks from an opted-out SOURCE is never stored or
        /// exported.
        #[arg(long)]
        force_training: bool,
        /// Make the same checks and print the same report; applies pending
        /// migrations, fills the doc search index if an upgrade left it
        /// empty, and changes nothing else.
        #[arg(long)]
        dry_run: bool,
    },
    /// Write all docs to a directory as markdown.
    Export {
        dir: PathBuf,
        /// Commit the result (initialises a git repo if needed).
        #[arg(long)]
        commit: bool,
    },
    /// Measure `search_knowledge` retrieval (recall@1, recall@k and MRR@k)
    /// against a TOML question file, running as `--user` so customer
    /// visibility applies. Does not write to the database itself, though
    /// opening the database runs any pending migrations (and sets WAL mode),
    /// so run this on a copy of a live database.
    SearchEval {
        /// Path to the TOML question file.
        #[arg(long, value_name = "FILE")]
        questions: PathBuf,
        /// Handle of the user to search as (determines admin status and customer visibility).
        #[arg(long, value_name = "HANDLE")]
        user: String,
        /// Cutoff rank k for recall@k and MRR@k (1..=100).
        #[arg(long, default_value_t = 5, value_name = "N", value_parser = parse_k)]
        k: usize,
        /// Print per-question results and totals as one JSON object.
        #[arg(long)]
        json: bool,
    },
    /// Approve (activate) one or more proposed memories on the local database
    /// as a human actor (docs/memory.md Section 3). Calls Service::review_memory
    /// with route `autobahn-admin`, so each activation is listed in the 14-day
    /// audit notice.
    MemoryApprove {
        /// Memory UUIDs to approve.
        #[arg(required = true)]
        ids: Vec<String>,
        /// Human user handle to approve as. Default: AUTOBAHN_ADMIN_BY,
        /// SUDO_USER, or USER when it matches a user handle.
        #[arg(long, value_name = "HANDLE")]
        user: Option<String>,
        /// Optional override of scope (user, customer, project, repository).
        #[arg(long, value_enum)]
        scope: Option<MemoryScopeArg>,
        /// Optional override of customer slug (for customer/repository scope).
        #[arg(long)]
        customer: Option<String>,
        /// Optional override of project key (for project scope).
        #[arg(long)]
        project: Option<String>,
        /// Optional override of repository URL or owner/name (for repository scope).
        #[arg(long)]
        repo: Option<String>,
        /// Optional override of memory type (user, feedback, project, reference).
        #[arg(long = "mem-type", value_enum)]
        mem_type: Option<MemoryTypeArg>,
        /// Optional override of authority (owner, agent).
        #[arg(long, value_enum)]
        authority: Option<MemoryAuthorityArg>,
        /// Confirm replacing an active owner memory.
        #[arg(long)]
        confirm_supersede_owner: bool,
        /// Override a near-duplicate or (with --distinct-reason) contradiction
        /// or retracted re-introduction conflict.
        #[arg(long)]
        allow_similar: bool,
        /// Why both memories hold; requires --allow-similar.
        #[arg(long)]
        distinct_reason: Option<String>,
    },
    /// Retract one or more active or proposed memories on the local database
    /// as a human actor (docs/memory.md Section 4). Refuses already-superseded
    /// memories.
    MemoryRetract {
        /// Memory UUIDs to retract.
        #[arg(required = true)]
        ids: Vec<String>,
        /// Why the memory is retracted (1-1024 bytes).
        #[arg(long, required = true)]
        reason: String,
        /// Human user handle to retract as. Default: AUTOBAHN_ADMIN_BY,
        /// SUDO_USER, or USER when it matches a user handle.
        #[arg(long, value_name = "HANDLE")]
        user: Option<String>,
    },
    /// Retract every active and proposed memory authored by an actor since
    /// `--since` in one transaction, and report any superseded rows authored by
    /// that actor without mutating their `superseded_by` chain links
    /// (docs/memory.md Section 4).
    MemoryRetractActor {
        /// User handle of the actor whose memories are retracted.
        handle: String,
        /// Agent name, e.g. claude-code. Omit for the user's human actor.
        #[arg(long)]
        agent: Option<String>,
        /// Retract memories created at or after this RFC 3339 timestamp.
        #[arg(long, required = true, value_name = "RFC3339")]
        since: String,
        /// Why these memories are retracted (1-1024 bytes).
        #[arg(long, required = true)]
        reason: String,
        /// Human user handle recorded as the retracting actor. Default:
        /// AUTOBAHN_ADMIN_BY, SUDO_USER, or USER when it matches a user handle.
        #[arg(long, value_name = "HANDLE")]
        user: Option<String>,
    },
    /// Audit the downstream impact of a memory in any status (active,
    /// proposed, superseded or retracted): every attempt that received it
    /// (`delivered = 1`) and every second-order memory written at or after the
    /// first affected attempt's start time from an affected task or actor
    /// (docs/memory.md Section 4).
    MemoryImpact {
        /// Memory UUID to audit.
        id: String,
        /// Print the report as JSON.
        #[arg(long)]
        json: bool,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let cli = Cli::parse();
    if let Cmd::SearchEval {
        questions,
        user,
        k,
        json,
    } = cli.cmd
    {
        let qs = autobahn_server::search_eval::load_questions(&questions)?;
        if !cli.db.exists() {
            anyhow::bail!("database file does not exist: {}", cli.db.display());
        }
        let url = format!("sqlite://{}", cli.db.display());
        let svc = Service::open(&url).await?;
        let report = autobahn_server::search_eval::evaluate(&svc, &user, &qs, k).await?;
        if json {
            println!("{}", serde_json::to_string_pretty(&report)?);
        } else {
            print!("{}", autobahn_server::search_eval::format_text(&report));
        }
        return Ok(());
    }
    if let Cmd::AttemptBackfillUsage {
        jobs_dir: Some(dir),
        print_jsonl: true,
        ..
    } = &cli.cmd
    {
        let entries = autobahn_server::service::read_backfill_jobs_dir(dir)?;
        let stdout = std::io::stdout();
        let out = std::io::BufWriter::new(stdout.lock());
        autobahn_server::service::write_backfill_jsonl(&entries, out)?;
        return Ok(());
    }
    let url = format!("sqlite://{}", cli.db.display());
    let svc = Service::open(&url).await?;

    match cli.cmd {
        Cmd::Serve {
            listen,
            config: signin_config,
            allowed_hosts,
            metrics_exclude_projects,
            ui_exclude_projects,
            researcher_url,
            researcher_token_file,
            notify_command,
            notify_url,
            public_url,
            notify_payload,
            no_lead_alert_minutes,
            stuck_scan_minutes,
            stuck_thresholds,
        } => {
            let stuck =
                autobahn_server::service::stuck::StuckConfig::with_overrides(&stuck_thresholds)?;
            if stuck_scan_minutes == 0 {
                tracing::info!("--stuck-scan-minutes 0: the stuck-state scan is off");
            } else {
                let scanner = svc.clone();
                tokio::spawn(async move {
                    let mut tick = tokio::time::interval(Duration::from_secs(
                        u64::from(stuck_scan_minutes) * 60,
                    ));
                    loop {
                        tick.tick().await;
                        match scanner.stuck_scan(&stuck).await {
                            Ok(r) if r.raised + r.cleared > 0 => tracing::info!(
                                raised = r.raised,
                                cleared = r.cleared,
                                open = r.open,
                                "stuck scan"
                            ),
                            Ok(_) => {}
                            Err(e) => tracing::error!(error = %e, "stuck scan failed"),
                        }
                    }
                });
            }
            let notify = notify_config(notify_command, notify_url, public_url, notify_payload)?;
            match (&notify.command, &notify.url) {
                (None, None) => tracing::info!(
                    "no --notify-command or --notify-url: notifications are recorded only"
                ),
                (c, u) => tracing::info!(command = ?c, url = ?u, "push notifications enabled"),
            }
            // Attempts recorded before 0.1.26 hold trajectory and diff as
            // TEXT. Compress them in batches while serving; reads accept
            // both forms meanwhile.
            let compressor = svc.clone();
            tokio::spawn(async move {
                if let Err(e) = compressor.compress_attempt_content().await {
                    tracing::error!(error = %e, "compressing stored attempt content failed");
                }
            });
            let sweeper = svc.clone();
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_secs(60));
                loop {
                    tick.tick().await;
                    match sweeper.sweep_expired_leases().await {
                        Ok(0) => {}
                        Ok(n) => tracing::info!(cleared = n, "expired leases"),
                        Err(e) => tracing::error!(error = %e, "lease sweep failed"),
                    }
                    match sweeper.sweep_expired_lead_leases().await {
                        Ok(0) => {}
                        Ok(n) => tracing::info!(cleared = n, "expired lead leases"),
                        Err(e) => tracing::error!(error = %e, "lead lease sweep failed"),
                    }
                    match sweeper.sweep_stale_clients().await {
                        Ok(0) => {}
                        Ok(n) => tracing::info!(deleted = n, "clients unseen for 30 days"),
                        Err(e) => tracing::error!(error = %e, "client sweep failed"),
                    }
                    // Before the drain, so a new alert's notification goes
                    // out in the same pass.
                    match sweeper.check_lead_alerts(no_lead_alert_minutes).await {
                        Ok(r) if r.raised + r.cleared > 0 => {
                            tracing::info!(raised = r.raised, cleared = r.cleared, "lead alerts")
                        }
                        Ok(_) => {}
                        Err(e) => tracing::error!(error = %e, "lead alert check failed"),
                    }
                    match autobahn_server::notify::drain(&sweeper, &notify).await {
                        Ok(r) if r.unsent > 0 => {
                            tracing::info!(count = r.unsent, "notifications recorded, not sent")
                        }
                        Ok(_) => {}
                        Err(e) => tracing::error!(error = %e, "notification drain failed"),
                    }
                }
            });
            let mut config = serve_config(
                allowed_hosts,
                &metrics_exclude_projects,
                env_exclude(
                    "AUTOBAHN_METRICS_EXCLUDE_PROJECTS",
                    std::env::var("AUTOBAHN_METRICS_EXCLUDE_PROJECTS"),
                )?
                .as_deref(),
                &ui_exclude_projects,
                env_exclude(
                    "AUTOBAHN_UI_EXCLUDE_PROJECTS",
                    std::env::var("AUTOBAHN_UI_EXCLUDE_PROJECTS"),
                )?
                .as_deref(),
                researcher_url.as_deref(),
            )?;
            config.researcher_token = researcher_token(
                config.researcher_url.as_deref(),
                researcher_token_file.as_deref(),
            )?;
            // An empty AUTOBAHN_SERVER_CONFIG counts as unset.
            let signin_config = signin_config.filter(|p| !p.as_os_str().is_empty());
            config.web_auth = match &signin_config {
                Some(path) => {
                    let cfg = autobahn_server::signin::Config::load(path)?;
                    let secret =
                        autobahn_server::signin::read_client_secret(&cfg.oidc.client_secret_file)?;
                    let auth =
                        std::sync::Arc::new(autobahn_server::signin::WebAuth::new(&cfg, secret)?);
                    // A typo here is refused at sign-in; say so now, too.
                    for user in &cfg.web.users {
                        if let Err(e) = svc.human_actor(&user.actor).await {
                            tracing::warn!(
                                actor = %user.actor,
                                error = %e,
                                "a [[web.users]] actor names no user with a human actor; \
                                 that person will be refused at sign-in"
                            );
                        }
                    }
                    tracing::info!(
                        issuer = %cfg.oidc.issuer,
                        users = cfg.web.users.len(),
                        state_file = ?cfg.session.state_file,
                        "web sign-in enabled"
                    );
                    // Expired sessions leave the store and the state file
                    // without waiting for the next request.
                    tokio::spawn(
                        auth.sessions
                            .clone()
                            .sweep_periodically(Duration::from_secs(300)),
                    );
                    Some(auth)
                }
                None => {
                    tracing::info!(
                        "no --config: web sign-in off; the inbox answers with a pasted \
                         answer token"
                    );
                    None
                }
            };
            tracing::info!(excluded = ?config.metrics_exclude_projects, "projects left out of /metrics");
            tracing::info!(excluded = ?config.ui_exclude_projects, "projects hidden by the web UI");
            if let Some(url) = &config.researcher_url {
                tracing::info!(
                    url = %url,
                    token = config.researcher_token.is_some(),
                    "research portal enabled"
                );
            }
            if let Some(w) = researcher_url_warning(&config) {
                tracing::warn!(url = ?config.researcher_url, "{w}");
            }
            if let Some(w) = ui_exclusion_warning(&config) {
                tracing::warn!(metrics_excluded = ?config.metrics_exclude_projects, "{w}");
            }
            let known: Vec<String> = sqlx_keys(&svc).await?;
            for k in &config.metrics_exclude_projects {
                if !known.contains(k) {
                    tracing::warn!(project = %k, "metrics exclusion matches no existing project");
                }
            }
            for k in &config.ui_exclude_projects {
                if !known.contains(k) {
                    tracing::warn!(project = %k, "web UI exclusion matches no existing project");
                }
            }
            let app = api::router(svc, config);
            let listener = tokio::net::TcpListener::bind(&listen).await?;
            tracing::info!(%listen, "serving");
            axum::serve(listener, app).await?;
        }
        Cmd::UserAdd {
            handle,
            name,
            admin,
        } => {
            svc.create_user(&handle, &name, admin).await?;
            println!("created user {handle}");
        }
        Cmd::TokenCreate {
            handle,
            agent,
            label,
            held,
            worker,
            no_claim,
            role,
            answer,
        } => {
            if answer {
                let (actor, token) = svc.create_answer_token(&handle, &label).await?;
                eprintln!(
                    "answer token for {} (answers owner questions only, shown once):",
                    actor.display
                );
                println!("{token}");
                return Ok(());
            }
            let settings = autobahn_server::service::ActorSettings {
                held,
                can_accept: !worker,
                can_claim: !no_claim,
            };
            let (actor, token) = match role {
                Some(role) => {
                    svc.create_role_token(&handle, agent.as_deref(), &label, role)
                        .await?
                }
                None => {
                    svc.create_token_with(&handle, agent.as_deref(), &label, settings)
                        .await?
                }
            };
            eprintln!(
                "token for {} ({}{}, {}, {}, shown once):",
                actor.display,
                role_word(actor.role),
                actor.intake,
                accept_word(actor.can_accept),
                claim_word(actor.can_claim)
            );
            println!("{token}");
        }
        Cmd::ActorRole {
            handle,
            agent,
            role,
        } => {
            let role = match role.as_str() {
                "none" => None,
                r => Some(Role::parse(r)?),
            };
            let actor = svc.set_actor_role(&handle, agent.as_deref(), role).await?;
            println!(
                "{} has {} ({}, {}, {})",
                actor.display,
                actor
                    .role
                    .map_or("no role".into(), |r| format!("the role {}", r.as_str())),
                actor.intake,
                accept_word(actor.can_accept),
                claim_word(actor.can_claim)
            );
        }
        Cmd::ActorAccept {
            handle,
            agent,
            accept,
        } => {
            let actor = svc
                .set_actor_can_accept(&handle, agent.as_deref(), matches!(accept, Accept::Allow))
                .await?;
            println!("{} {}", actor.display, accept_word(actor.can_accept));
        }
        Cmd::ActorClaim {
            handle,
            agent,
            claim,
        } => {
            let actor = svc
                .set_actor_can_claim(&handle, agent.as_deref(), matches!(claim, Claim::Allow))
                .await?;
            println!("{} {}", actor.display, claim_word(actor.can_claim));
        }
        Cmd::ActorFlags {
            handle,
            agent,
            flags,
        } => {
            let (actor, on) = svc
                .set_actor_files_flags(&handle, agent.as_deref(), matches!(flags, OnOff::On))
                .await?;
            println!("{} {}", actor.display, flags_word(on));
        }
        Cmd::ProposeTasks {
            label,
            project,
            dry_run,
        } => {
            let report = svc
                .propose_tasks(&label, project.as_deref(), dry_run)
                .await?;
            print!("{}", format_propose_tasks(&report));
        }
        Cmd::ActorIntake {
            handle,
            agent,
            intake,
        } => {
            let actor = svc
                .set_actor_intake(&handle, agent.as_deref(), intake.as_str())
                .await?;
            println!("{} is {}", actor.display, actor.intake);
        }
        Cmd::TokenList {
            user,
            all,
            holders,
            id,
        } => {
            if holders {
                let now = svc.clock().now();
                let report = svc.token_holders(user.as_deref(), id.as_deref()).await?;
                print!("{}", format_holders(&report, now));
            } else {
                print!(
                    "{}",
                    format_tokens(&svc.list_tokens(user.as_deref(), all).await?)
                );
            }
        }
        Cmd::TokenRevoke {
            token,
            id,
            label,
            when_idle: Some(idle_ms),
        } => {
            use autobahn_server::model::ts;
            use autobahn_server::service::token_holders::{IdleRevoke, TokenRef};
            let which = match (&token, &id, &label) {
                (Some(t), _, _) => TokenRef::Value(t),
                (_, Some(i), _) => TokenRef::Id(i),
                (_, _, Some(l)) => TokenRef::Label(l),
                _ => unreachable!("clap requires one of the three"),
            };
            match svc.revoke_token_when_idle(which, idle_ms).await? {
                IdleRevoke::Revoked(t) => {
                    let used = t
                        .last_used_at
                        .map_or("never used".into(), |u| format!("last used {}", ts::fmt(u)));
                    println!(
                        "revoked {} ({}/{}, {}): {used}, idle for more than {}",
                        t.id,
                        t.handle,
                        t.actor,
                        label_text(&t.label),
                        fmt_duration(idle_ms)
                    );
                }
                IdleRevoke::InUse { token, last_active } => {
                    let now = svc.clock().now();
                    let used = match token.last_used_at {
                        Some(_) => "last used",
                        None => "never used; created",
                    };
                    println!(
                        "not revoked {} ({}/{}, {}): {used} {} ({} ago), less than {} ago",
                        token.id,
                        token.handle,
                        token.actor,
                        label_text(&token.label),
                        ts::fmt(last_active),
                        fmt_duration(now - last_active),
                        fmt_duration(idle_ms)
                    );
                    // A token that has expired, or that someone else just
                    // revoked, is not in the report: it is still not
                    // revoked by this call, so the status stays 3.
                    match svc.token_holders(None, Some(&token.id)).await {
                        Ok(report) => print!("{}", format_holders(&report, now)),
                        Err(autobahn_server::error::Error::NotFound(_)) => {}
                        Err(e) => return Err(e.into()),
                    }
                    use std::io::Write;
                    std::io::stdout().flush()?;
                    std::process::exit(EXIT_IN_USE);
                }
            }
        }
        Cmd::TokenRevoke {
            token, id, label, ..
        } => {
            if let Some(token) = token {
                svc.revoke_token(&token).await?;
                println!("revoked");
            } else if let Some(id) = id {
                svc.revoke_token_by_id(&id).await?;
                println!("revoked {id}");
            } else if let Some(label) = label {
                let t = svc.revoke_token_by_label(&label).await?;
                println!("revoked {} ({}/{}, {label})", t.id, t.handle, t.actor);
            }
        }
        Cmd::CustomerAdd { slug, name } => {
            svc.create_customer(None, &slug, &name).await?;
            println!("created customer {slug}");
        }
        Cmd::MemberAdd { customer, handle } => {
            svc.add_member(&customer, &handle).await?;
            println!("{handle} can now see {customer}");
        }
        Cmd::TrainingOptIn { customer, off } => {
            svc.set_training_opt_in(&customer, !off).await?;
            let state = if off { "opted out of" } else { "opted in to" };
            println!("{customer} is {state} training");
        }
        Cmd::ProjectTraining { project, mode } => {
            let setting = match mode {
                TrainingMode::In => Some(true),
                TrainingMode::Out => Some(false),
                TrainingMode::Inherit => None,
            };
            let p = svc.set_project_training(&project, setting).await?;
            let state = if p.training { "in" } else { "out" };
            println!("{} training: {state} (from {})", p.key, p.training_source);
        }
        Cmd::TrainingExport {
            dir,
            exclude_models,
            prompts_may_contain_excluded,
            label_map_file,
            map_labels,
        } => {
            let opts = autobahn_server::dataset::Options {
                exclude_models,
                check_prompts: !prompts_may_contain_excluded,
                map_labels: autobahn_server::dataset::label_map(
                    label_map_file.as_deref(),
                    &map_labels,
                )?,
            };
            let c = autobahn_server::dataset::export(&svc, &dir, &opts).await?;
            println!(
                "{} attempts: {} sft, {} model mismatch, {} dpo_attempts, {} dpo_handoff, {} claims, {} groups ({} group pairs) written to {}",
                c.attempts,
                c.sft,
                c.model_mismatch,
                c.dpo_attempts,
                c.dpo_handoff,
                c.claims,
                c.groups,
                c.dpo_group_pairs,
                dir.display()
            );
            for (why, n) in &c.skipped {
                println!("  skipped {n}: {why}");
            }
        }
        Cmd::AttemptsCompress => {
            let started = std::time::Instant::now();
            let s = svc.compress_attempt_content().await?;
            println!(
                "{} attempts compressed: {} bytes of text stored in {} bytes, in {:.1} s; \
                 run VACUUM to shrink the file",
                s.rows,
                s.bytes_before,
                s.bytes_after,
                started.elapsed().as_secs_f64()
            );
        }
        Cmd::TrainingBackfillUsage => {
            let (seen, filled) = svc.backfill_usage().await?;
            println!("{filled} of {seen} attempts without usage filled");
        }
        Cmd::AttemptSetModel {
            attempt,
            model,
            reason,
        } => {
            let by = ["AUTOBAHN_ADMIN_BY", "SUDO_USER", "USER"]
                .iter()
                .find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()))
                .unwrap_or_else(|| "admin".into());
            svc.set_attempt_model(&attempt, &model, &reason, &by)
                .await?;
            println!("attempt {attempt} model: {model}");
        }
        Cmd::AttemptBackfillUsage {
            jobs_dir,
            jsonl,
            dry_run,
            print_jsonl: _,
        } => {
            let entries = match (jobs_dir, jsonl) {
                (Some(dir), None) => autobahn_server::service::read_backfill_jobs_dir(&dir)?,
                (None, Some(path)) => {
                    if path.as_os_str() == "-" {
                        let stdin = std::io::stdin();
                        autobahn_server::service::parse_backfill_jsonl(stdin.lock())?
                    } else {
                        let f = std::fs::File::open(&path)
                            .map_err(|e| anyhow::anyhow!("opening {}: {e}", path.display()))?;
                        autobahn_server::service::parse_backfill_jsonl(std::io::BufReader::new(f))?
                    }
                }
                _ => unreachable!("clap enforces exactly one source"),
            };
            let by = ["AUTOBAHN_ADMIN_BY", "SUDO_USER", "USER"]
                .iter()
                .find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()))
                .unwrap_or_else(|| "admin".into());
            let r = svc.backfill_attempt_usage(&entries, dry_run, &by).await?;
            print!("{}", format_backfill(&r));
        }
        Cmd::ProjectRename { old, new, force } => {
            let r = svc.rename_project(&old, &new, force).await?;
            println!("renamed project {} to {}", r.from, r.to);
            println!("former keys, still resolving: {}", r.aliases.join(", "));
            if !r.leased.is_empty() {
                println!("forced past live leases on: {}", r.leased.join(", "));
            }
        }
        Cmd::ProjectMerge {
            source,
            dest,
            workstream,
            doc_prefix,
            force_training,
            dry_run,
        } => {
            let opts = MergeOptions {
                workstream,
                doc_prefix,
                force_training,
                dry_run,
            };
            let m = svc.merge_project(&source, &dest, &opts).await?;
            print!("{}", format_merge(&m));
        }
        Cmd::Export { dir, commit } => {
            let n = autobahn_server::export::export(&svc, &dir, commit).await?;
            println!("exported {n} docs to {}", dir.display());
        }
        Cmd::MemoryApprove {
            ids,
            user,
            scope,
            customer,
            project,
            repo,
            mem_type,
            authority,
            confirm_supersede_owner,
            allow_similar,
            distinct_reason,
        } => {
            let actor = resolve_admin_human(&svc, user.as_deref()).await?;
            let mut failed = 0usize;
            for id in ids {
                let res = async {
                    let detail = svc.get_memory(&actor, &id).await?;
                    let review = MemoryReview {
                        updated_at: Some(ts::fmt(detail.memory.updated_at)),
                        scope: scope.map(Into::into),
                        customer: customer.clone(),
                        project: project.clone(),
                        repo: repo.clone(),
                        mem_type: mem_type.map(Into::into),
                        authority: authority.map(Into::into),
                        confirm_supersede_owner,
                        allow_similar,
                        distinct_reason: distinct_reason.clone(),
                        route: MemoryRoute::Admin,
                        ..MemoryReview::new(&id, MemoryReviewAction::Accept)
                    };
                    svc.review_memory(&actor, review).await
                }
                .await;
                match res {
                    Ok(ack) => println!(
                        "approved {} (status={}, scope={}, authority={})",
                        ack.id, ack.status, ack.scope, ack.authority
                    ),
                    Err(e) => {
                        eprintln!("memory-approve {id}: {e}");
                        failed += 1;
                    }
                }
            }
            if failed > 0 {
                anyhow::bail!("{failed} memory approval(s) failed");
            }
        }
        Cmd::MemoryRetract { ids, reason, user } => {
            let actor = resolve_admin_human(&svc, user.as_deref()).await?;
            let mut failed = 0usize;
            for id in ids {
                let review = MemoryReview {
                    reason: Some(reason.clone()),
                    route: MemoryRoute::Admin,
                    ..MemoryReview::new(&id, MemoryReviewAction::Retract)
                };
                match svc.review_memory(&actor, review).await {
                    Ok(ack) => {
                        if let Some(prev) = ack.previously_superseded_id {
                            println!(
                                "retracted {} (previously superseded {prev}, which remains superseded)",
                                ack.id
                            );
                        } else {
                            println!("retracted {}", ack.id);
                        }
                    }
                    Err(e) => {
                        eprintln!("memory-retract {id}: {e}");
                        failed += 1;
                    }
                }
            }
            if failed > 0 {
                anyhow::bail!("{failed} memory retraction(s) failed");
            }
        }
        Cmd::MemoryRetractActor {
            handle,
            agent,
            since,
            reason,
            user,
        } => {
            let since_ms =
                autobahn_server::mcp::parse_since(&since).map_err(|e| anyhow::anyhow!("{e}"))?;
            let actor = resolve_admin_human(&svc, user.as_deref()).await?;
            let report = svc
                .retract_memories_by_actor(&actor, &handle, agent.as_deref(), since_ms, &reason)
                .await?;
            print!("{}", format_retract_actor(&report));
        }
        Cmd::MemoryImpact { id, json } => {
            let report = svc.memory_impact(&id).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print!("{}", format_memory_impact(&report));
            }
        }
        Cmd::Stuck {
            project,
            cleared,
            json,
        } => {
            let report = svc.stuck_report_admin(project.as_deref(), cleared).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print!(
                    "{}",
                    autobahn_server::service::stuck::format_report(&report)
                );
            }
        }
        Cmd::SearchEval { .. } => unreachable!("handled above"),
    }
    Ok(())
}

async fn resolve_admin_human(
    svc: &Service,
    user: Option<&str>,
) -> anyhow::Result<autobahn_server::model::Actor> {
    if let Some(handle) = user {
        return Ok(svc.human_actor(handle).await?);
    }
    for var in ["AUTOBAHN_ADMIN_BY", "SUDO_USER", "USER"] {
        if let Ok(candidate) = std::env::var(var)
            && !candidate.is_empty()
            && let Ok(actor) = svc.human_actor(&candidate).await
        {
            return Ok(actor);
        }
    }
    anyhow::bail!("could not determine which user's human actor to act as; pass --user <HANDLE>")
}

fn format_retract_actor(r: &RetractActorReport) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    for m in &r.retracted {
        let prev = match &m.previously_superseded_id {
            Some(id) => format!(", previously_superseded={id}"),
            None => String::new(),
        };
        let _ = writeln!(
            out,
            "retracted {} (was {}, scope={}{prev}): {}",
            m.id, m.from_status, m.scope, m.description
        );
    }
    for m in &r.superseded {
        let _ = writeln!(
            out,
            "superseded (unchanged) {} (scope={}, superseded_by={}): {}",
            m.id, m.scope, m.superseded_by, m.description
        );
    }
    let _ = writeln!(
        out,
        "summary ({}): {} retracted, {} superseded (unchanged)",
        r.target_actor,
        r.retracted.len(),
        r.superseded.len()
    );
    out
}

fn format_memory_impact(r: &MemoryImpact) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "memory {} (status={}, scope={}, authority={}): {}",
        r.id, r.status, r.scope, r.authority, r.description
    );
    if let Some(by) = &r.superseded_by {
        let _ = writeln!(out, "superseded_by: {by}");
    }
    if let Some(why) = &r.retracted_reason {
        let _ = writeln!(out, "retracted_reason: {why}");
    }
    let _ = writeln!(out, "attempts ({}):", r.attempts.len());
    for a in &r.attempts {
        let _ = writeln!(
            out,
            "  {}\ttask={}\tactor={}\tworker={}\tmodel={}\toutcome={}\tverdict={}\ttraining_eligible={}\tstarted_at={}",
            a.attempt_id,
            a.task_ref,
            a.actor,
            a.worker.as_deref().unwrap_or("-"),
            a.model.as_deref().unwrap_or("-"),
            a.outcome,
            a.verdict.as_deref().unwrap_or("unreviewed"),
            a.training_eligible,
            ts::fmt(a.started_at),
        );
    }
    let _ = writeln!(
        out,
        "second_order_memories ({}):",
        r.second_order_memories.len()
    );
    for m in &r.second_order_memories {
        let _ = writeln!(
            out,
            "  {}\tstatus={}\tscope={}\tauthority={}\tauthor={}\tsource_task={}\tcreated_at={}\t{}",
            m.id,
            m.status,
            m.scope,
            m.authority,
            m.author,
            m.source_task_ref.as_deref().unwrap_or("-"),
            ts::fmt(m.created_at),
            m.description,
        );
    }
    out
}

/// The router's configuration from the `serve` arguments. Each exclusion
/// list is its flag's values followed by the comma-separated value of its
/// environment variable (`env_exclude` for AUTOBAHN_METRICS_EXCLUDE_PROJECTS,
/// `env_ui_exclude` for AUTOBAHN_UI_EXCLUDE_PROJECTS), so neither source can
/// drop a key the other lists. The UI list is the metrics list when neither
/// `--ui-exclude-project` nor AUTOBAHN_UI_EXCLUDE_PROJECTS is given. Fails on
/// an entry that is not a valid project key.
fn serve_config(
    allowed_hosts: Vec<String>,
    flag_exclude: &[String],
    env_exclude: Option<&str>,
    flag_ui_exclude: &[String],
    env_ui_exclude: Option<&str>,
    researcher_url: Option<&str>,
) -> anyhow::Result<api::Config> {
    let list = |flag: &[String], env: Option<&str>| {
        let mut raw = flag.to_vec();
        raw.extend(env.unwrap_or("").split(',').map(str::to_string));
        api::normalize_exclude_projects(&raw).map_err(|e| anyhow::anyhow!(e))
    };
    let metrics_exclude_projects = list(flag_exclude, env_exclude)?;
    let ui_exclude_projects = if flag_ui_exclude.is_empty() && env_ui_exclude.is_none() {
        metrics_exclude_projects.clone()
    } else {
        list(flag_ui_exclude, env_ui_exclude).map_err(|e| anyhow::anyhow!("web UI: {e}"))?
    };
    let researcher_url = match researcher_url {
        Some(raw) => Some(
            autobahn_server::web::research_client::validate_researcher_url(raw)
                .map_err(|e| anyhow::anyhow!(e))?
                .base,
        ),
        None => None,
    };
    Ok(api::Config {
        allowed_hosts,
        metrics_exclude_projects,
        ui_exclude_projects,
        researcher_url,
        researcher_token: None,
        web_auth: None,
    })
}

/// The researcher's bearer token from `--researcher-token-file`, read as
/// the OIDC client secret is (mode 0600, one value). An empty path counts as
/// unset. The value never appears in an error.
fn researcher_token(
    researcher_url: Option<&str>,
    file: Option<&std::path::Path>,
) -> anyhow::Result<Option<String>> {
    let Some(file) = file.filter(|p| !p.as_os_str().is_empty()) else {
        return Ok(None);
    };
    if researcher_url.is_none() {
        anyhow::bail!("--researcher-token-file needs --researcher-url");
    }
    autobahn_server::signin::read_client_secret(file)
        .map(Some)
        .map_err(|e| e.context("--researcher-token-file"))
}

fn parse_notify_payload(s: &str) -> Result<PayloadMode, String> {
    s.parse()
}

/// The delivery config from `serve`'s notification flags: both URLs
/// checked, the public URL without a trailing slash.
fn notify_config(
    command: Option<PathBuf>,
    url: Option<String>,
    public_url: Option<String>,
    payload: PayloadMode,
) -> anyhow::Result<NotifyConfig> {
    let check = |what: &str, v: Option<String>| -> anyhow::Result<Option<String>> {
        v.filter(|v| !v.trim().is_empty())
            .map(|v| autobahn_server::notify::validate_url(what, &v))
            .transpose()
            .map_err(|e| anyhow::anyhow!(e))
    };
    Ok(NotifyConfig {
        command: command.filter(|c| !c.as_os_str().is_empty()),
        url: check("--notify-url", url)?,
        public_url: check("--public-url", public_url)?,
        payload,
    })
}

/// A warning for `serve` to log when `--researcher-url` uses cleartext `http`
/// on a non-loopback host (`docs/research-portal.md` Section 4.2).
fn researcher_url_warning(config: &api::Config) -> Option<&'static str> {
    let url = config.researcher_url.as_deref()?;
    let validated = autobahn_server::web::research_client::validate_researcher_url(url).ok()?;
    validated.warn_non_loopback_http.then_some(
        "researcher URL uses cleartext http on a non-loopback host; prefer https or loopback",
    )
}

/// A warning for `serve` to log when the web UI hides nothing while
/// `/metrics` leaves projects out: that happens only when the UI list was
/// given empty (an empty AUTOBAHN_UI_EXCLUDE_PROJECTS), which is easy to set
/// by accident and shows every customer's projects on the UI.
fn ui_exclusion_warning(config: &api::Config) -> Option<&'static str> {
    (config.ui_exclude_projects.is_empty() && !config.metrics_exclude_projects.is_empty())
        .then_some(
            "the web UI hides no project, but /metrics excludes some; \
         AUTOBAHN_UI_EXCLUDE_PROJECTS or --ui-exclude-project replaces the metrics list when given",
        )
}

/// The value of the exclusion variable `name` from `std::env::var`. A value
/// that is not valid UTF-8 is an error rather than an unset variable, so the
/// server does not start with the list missing.
fn env_exclude(
    name: &str,
    var: Result<String, std::env::VarError>,
) -> anyhow::Result<Option<String>> {
    match var {
        Ok(v) => Ok(Some(v)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => {
            anyhow::bail!("{name} is not valid UTF-8")
        }
    }
}

async fn sqlx_keys(svc: &Service) -> anyhow::Result<Vec<String>> {
    let rows: Vec<(String,)> =
        sqlx::query_as("SELECT key FROM projects UNION SELECT key FROM project_key_aliases")
            .fetch_all(svc.pool())
            .await?;
    Ok(rows.into_iter().map(|r| r.0).collect())
}

/// `propose-tasks`'s output: per-project proposed and skipped-leased lists,
/// followed by a summary line.
fn format_propose_tasks(r: &ProposeTasksReport) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let verb = if r.dry_run {
        "would propose"
    } else {
        "proposed"
    };
    if r.dry_run {
        let _ = writeln!(out, "dry run, nothing written");
    }
    for p in &r.projects {
        if !p.proposed.is_empty() {
            let noun = if p.proposed.len() == 1 {
                "task"
            } else {
                "tasks"
            };
            let _ = writeln!(
                out,
                "{}: {verb} {} {noun}: {}",
                p.project,
                p.proposed.len(),
                p.proposed.join(", ")
            );
        }
        if !p.skipped_leased.is_empty() {
            let noun = if p.skipped_leased.len() == 1 {
                "task"
            } else {
                "tasks"
            };
            let _ = writeln!(
                out,
                "{}: skipped {} leased {noun}:",
                p.project,
                p.skipped_leased.len()
            );
            for s in &p.skipped_leased {
                let _ = writeln!(
                    out,
                    "  {} (leased by {} until {})",
                    s.reference,
                    s.lease_holder.as_deref().unwrap_or("?"),
                    ts::fmt(s.lease_expires_at)
                );
            }
        }
    }
    let _ = writeln!(
        out,
        "summary (label={}): {} {verb}, {} skipped (live lease)",
        r.label,
        r.proposed_count(),
        r.skipped_leased_count()
    );
    out
}

/// `attempt-backfill-usage`'s output: per-job status and a summary line.
fn format_backfill(r: &autobahn_server::service::BackfillReport) -> String {
    use autobahn_server::service::BackfillStatus;
    use std::fmt::Write;
    let mut out = String::new();
    let verb = if r.dry_run { "would fill" } else { "filled" };
    if r.dry_run {
        let _ = writeln!(out, "dry run, nothing written");
    }
    for item in &r.items {
        match &item.status {
            BackfillStatus::Filled { attempt_id } => {
                let u = item.usage.as_ref();
                let mut parts = Vec::new();
                if let Some(u) = u {
                    if let Some(n) = u.input_tokens {
                        parts.push(format!("input={n}"));
                    }
                    if let Some(n) = u.output_tokens {
                        parts.push(format!("output={n}"));
                    }
                    if let Some(n) = u.cache_read_tokens {
                        parts.push(format!("cache_read={n}"));
                    }
                    if let Some(n) = u.cache_write_tokens {
                        parts.push(format!("cache_write={n}"));
                    }
                    if let Some(n) = u.turns {
                        parts.push(format!("turns={n}"));
                    }
                    if let Some(c) = u.cost_usd {
                        parts.push(format!("cost_usd={c:.4}"));
                    }
                }
                let _ = writeln!(
                    out,
                    "{verb} {} (attempt {attempt_id}): {}",
                    item.job_id,
                    parts.join(" ")
                );
            }
            BackfillStatus::AlreadyHasUsage { attempt_id } => {
                let _ = writeln!(
                    out,
                    "skip {} (attempt {attempt_id}): already has usage (not overwritten)",
                    item.job_id
                );
            }
            BackfillStatus::NoAttempt => {
                let _ = writeln!(out, "skip {}: no attempt found", item.job_id);
            }
            BackfillStatus::Ambiguous { attempt_ids } => {
                let _ = writeln!(
                    out,
                    "skip {}: ambiguous ({} attempts: {})",
                    item.job_id,
                    attempt_ids.len(),
                    attempt_ids.join(", ")
                );
            }
            BackfillStatus::InvalidUsage { reasons } => {
                let _ = writeln!(
                    out,
                    "skip {}: invalid usage ({})",
                    item.job_id,
                    reasons.join(", ")
                );
            }
            BackfillStatus::NoUsage => {}
        }
        for w in &item.warnings {
            let _ = writeln!(out, "  warning {}: {w}", item.job_id);
        }
    }
    let _ = writeln!(
        out,
        "summary: {} {}, {} already had usage, {} had no attempt, {} ambiguous, {} invalid, {} without usage",
        r.filled, verb, r.already_has_usage, r.no_attempt, r.ambiguous, r.invalid_usage, r.no_usage
    );
    out
}

/// project-merge's output: what changed, or with --dry-run what would.
fn format_merge(m: &ProjectMerge) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "{} {} into {}",
        if m.dry_run {
            "dry run, nothing written except pending migrations and the doc search index: would merge"
        } else {
            "merged project"
        },
        m.from,
        m.to
    );
    for r in &m.refs {
        let _ = writeln!(out, "refs: {r}");
    }
    let _ = writeln!(out, "keys that resolve to {}: {}", m.to, m.keys.join(", "));
    let _ = writeln!(out, "rows:");
    for (table, n) in [
        ("tasks", m.tasks),
        ("task_ref_aliases", m.ref_aliases),
        ("workstream_slug_aliases", m.workstream_slug_aliases),
        ("docs", m.docs),
        ("workstreams", m.workstreams),
        ("events", m.events),
        ("lead_usage", m.lead_usage),
        ("journal_entries", m.journal_entries),
        ("project_key_aliases", m.keys.len() as u64),
    ] {
        let _ = writeln!(out, "  {table}: {n}");
    }
    if m.docs > 0 {
        let _ = writeln!(out, "docs are under {}/", m.doc_prefix);
    }
    if m.journal_entries_deleted > 0 {
        let _ = writeln!(
            out,
            "journal entries deleted, because {} has a synced journal of its own: {}",
            m.to, m.journal_entries_deleted
        );
    }
    for w in &m.renamed_workstreams {
        let _ = writeln!(out, "workstream {} is now {}", w.from, w.to);
    }
    if let Some(w) = &m.workstream {
        let _ = writeln!(out, "tasks put in workstream {w}: {}", m.workstream_set);
    }
    let [from, to] = &m.training;
    let _ = writeln!(out, "training: {from}; {to}");
    if m.withheld_tasks > 0 {
        let _ = writeln!(
            out,
            "tasks whose content training never stores or exports: {}",
            m.withheld_tasks
        );
    }
    if let [Some(from), to] = &m.repos
        && to.as_ref() != Some(from)
    {
        let _ = writeln!(
            out,
            "note: {}'s repository is {from} and {}'s is {}; to dispatch a moved task with no \
             handoff in the former, pass repo_url",
            m.from,
            m.to,
            to.as_deref().unwrap_or("not set")
        );
    }
    let _ = writeln!(
        out,
        "{} is {} and done",
        if m.dry_run {
            "afterwards the source project"
        } else {
            "the source project"
        },
        m.source_key
    );
    out
}

fn parse_role(s: &str) -> Result<Role, String> {
    Role::parse(s).map_err(|e| e.to_string())
}

/// The role as token-create's summary starts with it, or nothing.
fn role_word(role: Option<Role>) -> String {
    role.map_or(String::new(), |r| format!("role {}, ", r.as_str()))
}

/// `token-revoke --when-idle`'s threshold when given with no value: the lead
/// lease's length, and three times the longest gap between an automatic
/// lead's server calls, bounded from the code (docs/agents.md "Tokens").
const DEFAULT_WHEN_IDLE: &str = "30m";

/// `token-revoke --when-idle`'s exit status when the token is still in use.
/// 0 is revoked; 1 is any error, as for every command.
const EXIT_IN_USE: i32 = 3;

/// A duration such as `30m`, `2h`, `1h30m`, `90s` or `1d`, in milliseconds.
fn parse_duration_ms(s: &str) -> Result<i64, String> {
    let bad = || format!("not a duration: {s:?} (e.g. 30m, 2h, 1h30m)");
    let mut total: i64 = 0;
    let mut num = String::new();
    for c in s.trim().chars() {
        if c.is_ascii_digit() {
            num.push(c);
            continue;
        }
        let unit: i64 = match c {
            's' => 1_000,
            'm' => 60_000,
            'h' => 3_600_000,
            'd' => 86_400_000,
            _ => return Err(bad()),
        };
        let n: i64 = num.parse().map_err(|_| bad())?;
        total = n
            .checked_mul(unit)
            .and_then(|v| total.checked_add(v))
            .ok_or_else(bad)?;
        num.clear();
    }
    if !num.is_empty() || total == 0 {
        return Err(bad());
    }
    Ok(total)
}

/// A duration as `1h05m`, `12m` or `40s`: whole units, rounded down.
fn fmt_duration(ms: i64) -> String {
    let s = ms.max(0) / 1000;
    let (d, h, m) = (s / 86_400, s / 3600 % 24, s / 60 % 60);
    if d > 0 {
        format!("{d}d{h:02}h")
    } else if h > 0 {
        format!("{h}h{m:02}m")
    } else if m > 0 {
        format!("{m}m")
    } else {
        format!("{s}s")
    }
}

fn label_text(label: &str) -> &str {
    if label.is_empty() { "-" } else { label }
}

/// `token-list --holders`' output: a header, then for each active token one
/// tab-separated line per lease that holds it, or one line with holder
/// `none`. `idle` is the time since the token was last used (or created, if
/// never used). Never prints a token.
fn format_holders(
    report: &[autobahn_server::service::token_holders::TokenHolders],
    now: i64,
) -> String {
    use autobahn_server::model::ts;
    let mut out = String::from(
        "id\tuser\tagent\tlabel\tlast_used\tidle\tholder\tsession\trenewed\tlease_expires\n",
    );
    for r in report {
        let t = &r.token;
        let head = format!(
            "{}\t{}\t{}\t{}\t{}\t{}",
            t.id,
            t.handle,
            t.actor,
            label_text(&t.label),
            t.last_used_at.map(ts::fmt).unwrap_or_else(|| "-".into()),
            fmt_duration(now - t.last_used_at.unwrap_or(t.created_at)),
        );
        if r.holders.is_empty() {
            out.push_str(&format!("{head}\tnone\t-\t-\t-\n"));
        }
        for h in &r.holders {
            let what = match &h.task {
                Some(task) => format!("{} {task}", h.kind),
                None => format!("{} {}", h.kind, h.project),
            };
            out.push_str(&format!(
                "{head}\t{what}\t{}\t{}\t{}\n",
                if h.session.is_empty() {
                    "-"
                } else {
                    &h.session
                },
                ts::fmt(h.renewed_at),
                ts::fmt(h.lease_expires_at),
            ));
        }
    }
    out
}

/// token-list's output: a header and one tab-separated line per token.
/// Every field is non-empty: `-` stands for no label, for a time that has not
/// happened and for a token that does not expire.
fn format_tokens(tokens: &[autobahn_server::service::TokenInfo]) -> String {
    use autobahn_server::model::ts;
    let opt = |t: Option<i64>| t.map(ts::fmt).unwrap_or_else(|| "-".into());
    let mut out = String::from("id\tuser\tagent\tlabel\tcreated\tlast_used\texpires\trevoked\n");
    for t in tokens {
        out.push_str(&format!(
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
            t.id,
            t.handle,
            t.actor,
            if t.label.is_empty() { "-" } else { &t.label },
            ts::fmt(t.created_at),
            opt(t.last_used_at),
            opt(t.expires_at),
            opt(t.revoked_at),
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Parses `serve` arguments and builds the config the way the `Serve`
    /// arm does, with `env` standing in for AUTOBAHN_METRICS_EXCLUDE_PROJECTS.
    /// The arm also passes the `std::env::var` result through `env_exclude`.
    fn excluded(args: &[&str], env: Option<&str>) -> Vec<String> {
        let mut v = vec!["autobahn-admin", "serve"];
        v.extend(args);
        match Cli::try_parse_from(v).unwrap().cmd {
            Cmd::Serve {
                allowed_hosts,
                metrics_exclude_projects,
                ..
            } => {
                serve_config(
                    allowed_hosts,
                    &metrics_exclude_projects,
                    env,
                    &[],
                    None,
                    None,
                )
                .unwrap()
                .metrics_exclude_projects
            }
            _ => panic!("not serve"),
        }
    }

    #[test]
    fn a_non_utf8_exclusion_env_refuses_to_start() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        let bad = std::env::VarError::NotUnicode(OsString::from_vec(b"SECRET\xff".to_vec()));
        let n = "AUTOBAHN_UI_EXCLUDE_PROJECTS";
        let e = env_exclude(n, Err(bad)).unwrap_err();
        assert!(e.to_string().contains(n), "{e}");
        assert_eq!(
            env_exclude(n, Err(std::env::VarError::NotPresent)).unwrap(),
            None
        );
        assert_eq!(
            env_exclude(n, Ok("SECRET".into())).unwrap().as_deref(),
            Some("SECRET")
        );
    }

    #[test]
    fn exclude_flag_is_comma_separated_repeatable_and_normalised() {
        assert_eq!(
            excluded(&["--metrics-exclude-project", "web, secret"], None),
            ["WEB", "SECRET"]
        );
        assert_eq!(
            excluded(
                &[
                    "--metrics-exclude-project",
                    "web",
                    "--metrics-exclude-project",
                    " secret ,,"
                ],
                None
            ),
            ["WEB", "SECRET"]
        );
    }

    #[test]
    fn exclude_env_and_flag_are_combined() {
        assert_eq!(excluded(&[], Some("SECRET, web")), ["SECRET", "WEB"]);
        assert_eq!(
            excluded(&["--metrics-exclude-project", "web"], Some("SECRET")),
            ["WEB", "SECRET"]
        );
        assert_eq!(
            excluded(&["--metrics-exclude-project", "web,secret"], Some("secret")),
            ["WEB", "SECRET"]
        );
    }

    /// The web UI's hidden list from `serve` arguments, with `metrics_env`
    /// and `ui_env` standing in for the two environment variables.
    fn ui_hidden(args: &[&str], metrics_env: Option<&str>, ui_env: Option<&str>) -> Vec<String> {
        let mut v = vec!["autobahn-admin", "serve"];
        v.extend(args);
        match Cli::try_parse_from(v).unwrap().cmd {
            Cmd::Serve {
                allowed_hosts,
                metrics_exclude_projects,
                ui_exclude_projects,
                ..
            } => {
                serve_config(
                    allowed_hosts,
                    &metrics_exclude_projects,
                    metrics_env,
                    &ui_exclude_projects,
                    ui_env,
                    None,
                )
                .unwrap()
                .ui_exclude_projects
            }
            _ => panic!("not serve"),
        }
    }

    #[test]
    fn ui_exclusion_defaults_to_the_metrics_list() {
        assert_eq!(
            ui_hidden(
                &["--metrics-exclude-project", "secret"],
                Some("other"),
                None
            ),
            ["SECRET", "OTHER"]
        );
        assert!(ui_hidden(&[], None, None).is_empty());
    }

    #[test]
    fn ui_exclusion_when_given_replaces_the_metrics_list() {
        assert_eq!(
            ui_hidden(
                &[
                    "--metrics-exclude-project",
                    "secret",
                    "--ui-exclude-project",
                    "web"
                ],
                None,
                Some("x1, web")
            ),
            ["WEB", "X1"]
        );
        // An empty variable is a choice to hide nothing.
        assert!(ui_hidden(&["--metrics-exclude-project", "secret"], None, Some("")).is_empty());
    }

    #[test]
    fn an_empty_ui_exclusion_with_a_metrics_exclusion_warns() {
        let config = |m: &[&str], u: Option<&str>| {
            serve_config(
                vec![],
                &m.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
                None,
                &[],
                u,
                None,
            )
            .unwrap()
        };
        assert!(ui_exclusion_warning(&config(&["secret"], Some(""))).is_some());
        // Defaulted to the metrics list, both empty, or a UI list given.
        assert!(ui_exclusion_warning(&config(&["secret"], None)).is_none());
        assert!(ui_exclusion_warning(&config(&[], Some(""))).is_none());
        assert!(ui_exclusion_warning(&config(&["secret"], Some("web"))).is_none());
    }

    #[test]
    fn invalid_exclude_entry_is_refused() {
        for bad in ["\"web\"", "a", "WE B", "1AB", "TOOLONGKEY12"] {
            assert!(
                serve_config(vec![], &[bad.to_string()], None, &[], None, None).is_err(),
                "{bad}"
            );
            assert!(
                serve_config(vec![], &[], Some(bad), &[], None, None).is_err(),
                "{bad}"
            );
            assert!(
                serve_config(vec![], &[], None, &[bad.to_string()], None, None).is_err(),
                "{bad}"
            );
            assert!(
                serve_config(vec![], &[], None, &[], Some(bad), None).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn researcher_token_file_is_read_only_with_a_url() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("researcher-token");
        // A fixture value, not a deployed token.
        std::fs::write(&file, "fixture-researcher-token\n").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        let url = Some("http://127.0.0.1:7440");
        assert_eq!(
            researcher_token(url, Some(&file)).unwrap().as_deref(),
            Some("fixture-researcher-token")
        );
        assert_eq!(researcher_token(url, None).unwrap(), None);
        assert_eq!(
            researcher_token(url, Some(std::path::Path::new(""))).unwrap(),
            None
        );
        let e = researcher_token(None, Some(&file)).unwrap_err();
        assert!(format!("{e:#}").contains("--researcher-url"), "{e:#}");
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        let e = format!("{:#}", researcher_token(url, Some(&file)).unwrap_err());
        assert!(e.contains("0600"), "{e}");
        assert!(!e.contains("fixture-researcher-token"), "{e}");
    }

    #[test]
    fn researcher_url_flag_validates_and_warns_on_non_loopback_http() {
        let cfg =
            serve_config(vec![], &[], None, &[], None, Some("http://127.0.0.1:8095/")).unwrap();
        assert_eq!(cfg.researcher_url.as_deref(), Some("http://127.0.0.1:8095"));
        assert!(researcher_url_warning(&cfg).is_none());

        let cfg = serve_config(
            vec![],
            &[],
            None,
            &[],
            None,
            Some("http://research.internal:8095"),
        )
        .unwrap();
        assert!(researcher_url_warning(&cfg).is_some());

        let cfg = serve_config(
            vec![],
            &[],
            None,
            &[],
            None,
            Some("https://research.internal:8443"),
        )
        .unwrap();
        assert!(researcher_url_warning(&cfg).is_none());

        for bad in [
            "http://user:pass@127.0.0.1:8095",
            "http://169.254.169.254",
            "http://[::ffff:169.254.169.254]:8095",
            "http://[fe80::1]:8095",
            "http://[fd00:ec2::254]:8095",
            "http://0.0.0.0:8095",
            "http://[::]:8095",
            "http://127.0.0.1:8095/path",
            "http://127.0.0.1:8095?a=1",
            "http://127.0.0.1:8095#frag",
        ] {
            assert!(
                serve_config(vec![], &[], None, &[], None, Some(bad)).is_err(),
                "expected refusal for {bad}"
            );
        }
    }
}

#[cfg(test)]
#[path = "../../../test-support/hygiene.rs"]
mod hygiene;
