use anyhow::{Context, Result, bail};
use chrono::{Duration as Days, NaiveDate, Utc};
use clap::{Parser, Subcommand};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use researcher::atom_fetch::{
    AtomFetchPlan, AtomHarvester, run_atom_fetch, run_fetch_with_atom_fallback,
};
use researcher::autobahn;
use researcher::db::Db;
use researcher::digest;
use researcher::extract::{self, ExtractPlan};
use researcher::fetch_write::FetchWriter;
use researcher::gcs::{DEFAULT_DOWNLOAD_URL, DEFAULT_LIST_URL};
use researcher::harvest::{DEFAULT_BASE_URL, DEFAULT_REFRESH_DAYS, FetchPlan, Harvester};
use researcher::instance::{self, Overrides, Settings, Source};
use researcher::judge;
use researcher::mirror::{self, Bucket, DEFAULT_CATEGORIES, IndexPlan};
use researcher::plan::{
    ANNOUNCE_DAYS, DayState, day_state, gaps, ranges, set_contains, stats_until, unharvested,
};
use researcher::post;
use researcher::profile;
use researcher::rss_fetch::{
    DEFAULT_ATOM_BASE_URL, DEFAULT_ATOM_BATCH_SIZE, DEFAULT_RSS_BASE_URL, MIN_ATOM_DELAY,
    RssFetchPlan, RssFetcher, run_rss_fetch,
};
use researcher::stream;
use researcher::write::{Client, Writes};
use tracing::info;

#[derive(Parser)]
#[command(
    version,
    about = "Harvest arXiv metadata into SQLite and count submissions"
)]
struct Cli {
    /// Instance directory: read <dir>/config.toml and keep the database,
    /// profiles, digests and logs there unless config.toml or a flag says
    /// otherwise. Without it, paths are relative to the current directory
    /// as below.
    #[arg(long, env = "RESEARCHER_INSTANCE", global = true)]
    instance: Option<PathBuf>,
    /// SQLite database file. Default: researcher.db, or the instance's.
    #[arg(long, env = "RESEARCHER_DB", global = true)]
    db: Option<PathBuf>,
    /// Profiles directory. Default: profiles, or the instance's.
    #[arg(
        long = "profiles",
        id = "profiles_dir",
        value_name = "DIR",
        global = true
    )]
    profiles_dir: Option<PathBuf>,
    /// Digest directory, printed by `instance get digest` for the scripts.
    /// Default: the instance's.
    #[arg(long, global = true)]
    digest_dir: Option<PathBuf>,
    /// Log directory, printed by `instance get logs` for the scripts.
    /// Default: the instance's.
    #[arg(long, global = true)]
    log_dir: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Harvest paper metadata from arXiv (over OAI-PMH or RSS + Atom API) into
    /// the database, or, with --from <URL> or an instance whose config.toml
    /// sets `from`, pull it from another researcher's `serve`.
    ///
    /// RSS daily ingest (`--source rss`, or `source = "rss"` in config.toml):
    /// Fetches `https://rss.arxiv.org/rss/<set>` for each `--set`, deduplicates
    /// paper IDs across sets, and enriches them in batches through arXiv's Atom
    /// API (`https://export.arxiv.org/api/query?id_list=...`) paced at least
    /// `--delay-secs` (minimum 3 s against live arXiv) between requests. If the
    /// Atom API fails or times out, RSS metadata is still persisted (with a
    /// warning) so daily judging continues to run. Existing non-null `license`,
    /// `submitted`, and `comments` columns are preserved on upsert.
    ///
    /// Pulling: requests <URL>/stream after the cursor stored for that URL
    /// until the producer reports no more rows. A page is written in parts
    /// of at most 1,000 papers or 1 MiB, the new cursor with the last part
    /// (one transaction with RESEARCHER_WRITES=direct), so an interrupted
    /// pull resumes after the last page whose cursor was stored, and writes
    /// again any papers of the page it stopped in. The harvest options below
    /// (--set, --until, a date --from, ...) do not apply to a pull.
    ///
    /// Harvesting (OAI-PMH, `--source oai` or default):
    /// Works one datestamp day at a time (the day a record last changed, which
    /// includes revisions of old papers). A set with category sets under it
    /// in arXiv's ListSets answer is harvested one category at a time: for
    /// cs, 40 requests per day (one page each) instead of 2 or 3 for the
    /// whole set, about 2.5 minutes per day at the 3 s delay. For a day on
    /// which no category has records stored, the whole set's first page is
    /// requested first; if it has no records (a weekend day), the day is
    /// complete after that one request. A first harvest of 60 days takes
    /// about 2.5 hours, less about 2.5 minutes for each day without records.
    /// A daily run harvests again every day less than --refresh-days old
    /// plus the day that becomes final: with the
    /// defaults 4 days, about 160 requests and 10 minutes when all 4 have
    /// records. The day is complete when every category is, and a later run
    /// requests only the categories that are not. The ListSets answer is
    /// stored and asked for again after 24 hours; if that request fails, the
    /// stored answer is used however old it is.
    /// A day already harvested is skipped
    /// unless its oldest stored responseDate is less than --refresh-days after
    /// the day. The responseDate is used, not the time of the request, because
    /// arXiv serves OAI-PMH through a CDN that returns responses generated
    /// hours or weeks earlier.
    ///
    /// A day that fails is recorded as incomplete and the remaining days are
    /// still harvested; the command then exits non-zero. The run stops at a
    /// day if the endpoint is unreachable after retries, answers 401, 403 or
    /// 404, or asks (Retry-After) for a wait over 600 s. The days are
    /// requested newest first, from --until back to --from, one day at a time,
    /// each written before the next starts: a run stopped early therefore
    /// leaves the newest days done. A run that stops at a day as above records
    /// the older days it did not try, so the next fetch without --from reaches
    /// them. A process killed outright records nothing for them: run it again
    /// with the same --from.
    /// Atom API date-window backfill (`--source atom`, or automatic fallback
    /// when OAI-PMH aborts with Unreachable under default / `--source auto`):
    /// Queries `https://export.arxiv.org/api/query` by category and UTC v1
    /// `submittedDate` day (`[YYYYMMDD0000 TO YYYYMMDD2359]`), paginating and
    /// splitting days into narrower minute windows if needed, paced at least
    /// `--delay-secs` (minimum 3 s against live `export.arxiv.org`) between
    /// requests and retries. Existing non-null `license`, `submitted`, and
    /// `comments` columns are preserved on upsert. Pass `--source oai` or
    /// `--no-fallback` to disable automatic fallback.
    ///
    /// Takes a lock on <db>.fetch-lock: one fetch at a time per database.
    Fetch {
        /// Metadata source: `auto` (OAI-PMH with automatic Atom fallback),
        /// `oai` (OAI-PMH only), `atom` (Atom API date-window backfill), or
        /// `rss` (daily RSS announcement with Atom API enrichment).
        #[arg(long, value_enum)]
        source: Option<FetchSource>,
        /// Disable automatic fallback to the Atom API when OAI-PMH is
        /// unreachable.
        #[arg(long)]
        no_fallback: bool,
        /// arXiv set, e.g. `cs` or `cs:cs:DC` (or `cs.DC` / `stat` for RSS).
        /// Repeat for several. Under OAI-PMH, a set with sets under it is
        /// harvested as the ones with none under them (`cs`: `cs:cs:AI` ...
        /// `cs:cs:SY`).
        #[arg(long = "set", default_value = "cs")]
        sets: Vec<String>,
        /// First datestamp day (YYYY-MM-DD). Default: 7 days before --until,
        /// or the earliest stored day that is incomplete, not yet refreshed,
        /// or recorded as not attempted by an aborted run, if that is earlier. Or an http(s) base URL of a `researcher serve`
        /// to pull from instead of harvesting.
        #[arg(long, value_parser = parse_fetch_from)]
        from: Option<FetchFrom>,
        /// Last datestamp day (YYYY-MM-DD). Default: today (UTC).
        #[arg(long)]
        until: Option<NaiveDate>,
        /// Re-harvest a day if its oldest stored responseDate is less than
        /// this many days after it.
        #[arg(long, default_value_t = DEFAULT_REFRESH_DAYS)]
        refresh_days: i64,
        /// Record a day as complete even if some of its records failed to
        /// parse. Without this, such a day stays incomplete and is harvested
        /// again on every run.
        #[arg(long)]
        accept_skipped: bool,
        /// Seconds to wait between requests (OAI-PMH requests and Atom API
        /// enrichment batches; minimum 3 s against live `export.arxiv.org`).
        #[arg(long, default_value_t = 3)]
        delay_secs: u64,
        /// Number of paper IDs to enrich per Atom API `id_list` request when
        /// fetching from RSS (`1..=100`).
        #[arg(long, default_value_t = DEFAULT_ATOM_BATCH_SIZE)]
        atom_batch_size: usize,
        #[arg(long, default_value = DEFAULT_BASE_URL, hide = true)]
        base_url: String,
        #[arg(long, default_value = DEFAULT_RSS_BASE_URL, hide = true)]
        rss_url: String,
        #[arg(long, default_value = DEFAULT_ATOM_BASE_URL, hide = true)]
        atom_url: String,
        /// Rows to request per page when pulling (the server caps it at
        /// 10000).
        #[arg(long, default_value_t = stream::MAX_LIMIT)]
        page_size: u64,
        /// When pulling, forget the cursor stored for the source and pull
        /// every row from seq 0. Needed after the producer's database was
        /// created again or restored from an earlier copy. Fetch reports it
        /// when the producer's id changed or its counter is behind the
        /// cursor; a restored copy that has written past the cursor is not
        /// detected (see the README).
        /// Rows this database has that the producer no longer has are kept.
        #[arg(long)]
        restart: bool,
    },
    /// Serve the papers table as a stream for other researcher instances,
    /// and progress pages for a browser.
    ///
    /// GET /stream?after=<seq>&limit=<n> returns JSON lines: one paper per
    /// line (every papers column and its categories) in seq order after
    /// <seq>, then {"end":{"last":<seq>,"more":<bool>}}. limit defaults to
    /// 1000 and is capped at 10000.
    ///
    /// GET / (or /days) shows the judge's activity; papers, flags and flags
    /// with a task for the last 7 and 30 days and all time; heatmaps of
    /// papers and flags per submission day over the last weeks=<n> weeks
    /// (default 26) to until=<YYYY-MM-DD> (default today, UTC); and a table
    /// of every strong and weak flag with its project and task, sorted by
    /// sort=<project|verdict|title|submitted|task> and order=<asc|desc>,
    /// filtered by project=, verdict=<strong|weak>,
    /// task=<posted|awaiting|none> and q=<title text>, 200 rows per
    /// page=<n>. GET /day/<YYYY-MM-DD> lists every strong and weak flag of
    /// that day by profile. GET /papers lists stored papers newest
    /// submission first (50 per page, excluding deleted and untitled rows)
    /// with their verdicts and arXiv links, filtered by title=, author=,
    /// category=, since=<YYYY-MM-DD>, until=<YYYY-MM-DD> and page=<n>, with
    /// no auto-reload. The other pages reload every 30 s, except a filtered,
    /// sorted or paged /. All pages read profiles from the profiles directory
    /// on every request, and answer 503 when no model is set.
    ///
    /// The database must already be at this binary's schema version. Pages
    /// read it on read-only connections. Unless --read-only, serve also
    /// listens on the Unix socket <db>.write.sock (mode 0600, not reachable
    /// from the LAN) and writes the verdicts `match judge` sends there.
    ///
    /// GET /api/v1/papers/search?q=<words> searches titles and abstracts
    /// (k=, category=, since=, until=). GET /api/v1/papers/<id>/text
    /// returns a paper's extracted text by page; one with none yet has its
    /// newest PDF fetched into --mirror and extracted, one paper at a time,
    /// and recorded on a read-write connection (not with --read-only).
    /// Runs until killed.
    Serve {
        /// Address to listen on. Anyone who can reach it can read /stream
        /// and the HTML pages, and, without --token-file, the JSON API.
        #[arg(long, default_value = stream::DEFAULT_LISTEN)]
        listen: String,
        /// File holding the API's bearer token, read once at start. With
        /// it, every /api/v1 route but /api/v1/health answers 401 unless
        /// the request sends Authorization: Bearer <token>. Without it the
        /// API has no authentication.
        #[arg(long, env = "RESEARCHER_API_TOKEN_FILE")]
        token_file: Option<PathBuf>,
        /// Model whose verdicts the progress pages count. Default: the
        /// instance's [judge] model.
        #[arg(long, env = "RESEARCHER_LLM_MODEL")]
        model: Option<String>,
        /// Open no read-write connection and no write socket: the judge
        /// then writes its verdicts directly.
        #[arg(long)]
        read_only: bool,
        /// Mirror root (the mounted share), for GET
        /// /api/v1/papers/<id>/text: a paper with no extracted text has its
        /// newest PDF fetched into the mirror and extracted on that request,
        /// one paper at a time. Without it that route answers 503.
        #[arg(long = "mirror", env = "RESEARCHER_MIRROR")]
        mirror_root: Option<PathBuf>,
        /// The pdftotext program the text route runs.
        #[arg(long, default_value = "pdftotext")]
        pdftotext: PathBuf,
        /// PDFs larger than this many MB (10^6 bytes) are not fetched on
        /// demand.
        #[arg(long, default_value_t = 50)]
        text_max_size_mb: u64,
    },
    /// Print the resolved settings of the instance (or of the flags and
    /// defaults without --instance), for scripts.
    #[command(subcommand)]
    Instance(InstanceCommand),
    /// Count new submissions per day, by v1 submission date (UTC).
    ///
    /// Counts papers in the database whose v1 date falls in the range, so
    /// revisions of older papers are excluded. A paper submitted on day D gets
    /// datestamp D+1 or later. Of the cs papers submitted 2026-11-02 to
    /// 2026-11-06 that still had only a v1, 96.6% had a datestamp by D+4. The
    /// command warns about datestamp days in [--from + 1, --until + 4] that
    /// are not harvested, incomplete, or not yet refreshed.
    ///
    /// A paper listed under an aliased category (cs.SY and eess.SY, cs.NA and
    /// math.NA, cs.IT and math.IT, ...) is counted under both names.
    Stats {
        /// First submission day. Default: 30 days before --until.
        #[arg(long)]
        from: Option<NaiveDate>,
        /// Last submission day. Default: the latest day D for which datestamp
        /// days D+1 through D+4 are harvested and refreshed in every set.
        #[arg(long)]
        until: Option<NaiveDate>,
        /// Category to report, e.g. cs.DC. Repeat for several. Default: every
        /// category inside the harvested sets (for set `cs`, the cs.*
        /// categories). A category outside the harvested sets would count only
        /// the papers cross-listed into a harvested set.
        #[arg(long = "category")]
        categories: Vec<String>,
        /// Count each paper only under its primary category (both names for an
        /// aliased primary), not cross-lists.
        #[arg(long)]
        primary: bool,
        /// Print a day-by-category table as well as the summary.
        #[arg(long)]
        daily: bool,
        /// Set whose harvests decide the default --until and the warnings.
        /// Repeat for several. Default: every harvested set with at least one
        /// complete, refreshed day. The default --until needs 4 refreshed days
        /// in every chosen set, so a set harvested on few days moves it.
        #[arg(long = "set")]
        sets: Vec<String>,
        /// The --refresh-days value fetch used; decides which days count as
        /// refreshed.
        #[arg(long, default_value_t = DEFAULT_REFRESH_DAYS)]
        refresh_days: i64,
    },
    /// Print the datestamp days from --from through --until on which a set
    /// has no successful harvest, one YYYY-MM-DD per line, oldest first.
    ///
    /// A day is listed when any --set has no row in `harvests` for it, has
    /// a row an aborted fetch wrote without trying the day, or whose last
    /// attempt did not complete (including an RSS fetch whose Atom
    /// enrichment failed). A day with a completed harvest is not listed,
    /// final or not, so a day fetched only from RSS, and a weekend or
    /// holiday harvested once with no records, is not listed again. Sends
    /// no request. scripts/daily.sh fetches the days it prints.
    Missing {
        /// First day (YYYY-MM-DD).
        #[arg(long)]
        from: NaiveDate,
        /// Last day (YYYY-MM-DD). Default: yesterday (UTC).
        #[arg(long)]
        until: Option<NaiveDate>,
        /// Set to check, as passed to fetch --set. Repeat for several.
        #[arg(long = "set", default_value = "cs")]
        sets: Vec<String>,
    },
    /// Work with research profiles (profiles/*.toml).
    #[command(subcommand)]
    Profile(ProfileCommand),
    /// Mirror the PDFs of chosen categories from arXiv's public GCS bucket
    /// (gs://arxiv-dataset).
    #[command(subcommand)]
    Mirror(MirrorCommand),
    /// Judge papers against the research profiles with a language model.
    #[command(subcommand)]
    Match(MatchCommand),
    /// Record the start and finish of a scripted run in the `runs` table.
    #[command(subcommand)]
    Run(RunCommand),
}

#[derive(Subcommand)]
enum InstanceCommand {
    /// Print one setting: db, profiles, digest or logs, source (`oai` or
    /// the URL pulled from), or post-from (the [autobahn] post_from date, or
    /// an empty line when posting is not configured). A path taken from config.toml or an instance
    /// default is absolute; a path given by a flag or environment variable
    /// (--db, RESEARCHER_DB, --profiles, ...) is printed as given, relative
    /// to the current directory if it was relative.
    Get {
        #[arg(value_enum)]
        key: InstanceKey,
    },
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum InstanceKey {
    Db,
    Profiles,
    Digest,
    Logs,
    Source,
    PostFrom,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
enum FetchSource {
    Auto,
    Oai,
    Atom,
    Rss,
}

#[derive(Debug, PartialEq, Eq)]
enum FetchMode {
    Stream(String),
    Rss,
    Atom,
    Oai { allow_atom_fallback: bool },
}

#[derive(Clone, Debug)]
enum FetchFrom {
    Date(NaiveDate),
    Url(String),
}

fn parse_fetch_from(s: &str) -> Result<FetchFrom, String> {
    let lower = s.get(..8).unwrap_or(s).to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        stream::normalise_source(s)
            .map(FetchFrom::Url)
            .map_err(|e| format!("{e:#}"))
    } else {
        NaiveDate::parse_from_str(s, "%Y-%m-%d")
            .map(FetchFrom::Date)
            .map_err(|_| format!("not a date (YYYY-MM-DD) or an http(s) URL: {s:?}"))
    }
}

/// Where the model is served and what it is called.
#[derive(clap::Args)]
struct ModelArgs {
    /// OpenAI-compatible API root (llama-server, vLLM).
    /// Default: the instance's [judge] url, else the inference gateway,
    /// http://127.0.0.1:8090/v1, which requires a token (see `match judge`).
    #[arg(long, env = "RESEARCHER_LLM_URL")]
    url: Option<String>,
    /// Model name to request; verdicts are stored under it. Default: the
    /// instance's [judge] model.
    #[arg(long, env = "RESEARCHER_LLM_MODEL")]
    model: Option<String>,
    /// Profiles to use, by name. Default: every *.toml in the profiles
    /// directory.
    #[arg(long = "profile")]
    profiles: Vec<String>,
}

#[derive(Subcommand)]
enum MatchCommand {
    /// Ask the model, for each paper and profile, whether the paper would
    /// help the project, and store the verdict (strong, weak or none) with
    /// the matching problem and implementation names and a reason.
    ///
    /// Judges papers first posted between --since and --until, or the pairs
    /// listed in --labels. With `profile_categories = true` in the instance's
    /// [judge] table, a date range skips a paper for a profile when the paper
    /// is in none of the profile's categories. A pair already judged by this
    /// model with the current profile is skipped; editing a profile changes
    /// its prompt, so its pairs are judged again. A failed request is sent
    /// once more within the run, as a single request — after a reply cut
    /// off at max_tokens with a larger reply budget, after a transport
    /// failure or persistent 5xx/429 unchanged — at most 5 retries per
    /// run. Stops after 10 consecutive failed requests. At the end it
    /// prints each pair still failed when there are at most 5, then a
    /// summary line with the pairs attempted, judged and failed; on
    /// failure an error follows it. It exits 0 when the failed pairs are
    /// at most 5 and at most 0.1% of the pairs attempted: a later run
    /// whose window includes the paper tries it again. So a run of fewer
    /// than 1,000 pairs exits 1 on any failed pair.
    /// If the environment variable RESEARCHER_LLM_TOKEN is set
    /// and not blank, its trimmed value is sent as a bearer token, as the
    /// inference gateway requires; otherwise the contents of the instance's
    /// [judge] token_file, if set. Against the default URL, the gateway, a
    /// run with no token fails before its first request.
    ///
    /// When the serve the run writes through answers its first request
    /// (a refused connect is tried again for 60 s), the run takes claims
    /// from it: each pair is claimed before its request, 512 pairs at a
    /// time, and a pair another judge holds is judged after the rest, once
    /// it is free, or skipped if that judge wrote it. The run fails if
    /// those pairs stay held for an hour without their number falling.
    /// With claims, the run holds <db>.judge-lock shared, so several judges
    /// with claims run at once; without them (--writes direct, no serve
    /// listening, or a serve that cannot take claims) it holds it
    /// exclusive. The run fails at its start, with "another judge run is
    /// using this database", when another judge holds the lock exclusive,
    /// or when this run needs it exclusive and another judge holds it.
    Judge {
        #[command(flatten)]
        model: ModelArgs,
        /// First posting day (YYYY-MM-DD). Default: 7 days before --until.
        #[arg(long)]
        since: Option<NaiveDate>,
        /// Day after the last posting day (YYYY-MM-DD). Default: tomorrow (UTC).
        #[arg(long)]
        until: Option<NaiveDate>,
        /// Judge the (paper, profile) pairs in this labels file instead of a
        /// date range. Format: see `match eval`.
        #[arg(long, conflicts_with_all = ["since", "until"])]
        labels: Option<PathBuf>,
        /// Requests in parallel.
        #[arg(long, default_value_t = 1)]
        jobs: usize,
        /// Stop after this many pairs. Pairs are taken profile by profile
        /// within each batch of up to 500 papers, skipping pairs already
        /// judged, so a small limit may judge only the first profile. With
        /// --labels, pairs are taken in file order.
        #[arg(long)]
        limit: Option<usize>,
        /// Where verdicts and the run's `runs` row are written, and whether
        /// the run takes claims. serve: in batches through the `researcher
        /// serve` listening on <db>.write.sock, retried for up to 10
        /// minutes while serve is busy or does not answer, and written
        /// directly when no serve listens or the one listening cannot take
        /// them; each write is decided on its own. The run takes claims
        /// when that serve answers its first request. direct: each verdict
        /// on this process's own connection, with no claims and the judge
        /// lock exclusive. Default: RESEARCHER_WRITES, else serve.
        #[arg(long, value_enum, env = "RESEARCHER_JUDGE_WRITES")]
        writes: Option<JudgeWrites>,
    },
    /// Compare stored verdicts from one model with hand labels.
    ///
    /// The labels file has one `<paper id> <profile> <yes|no>` per line;
    /// `#` starts a comment. Only verdicts made with the current profiles
    /// count; run `match judge --labels` first.
    Eval {
        #[command(flatten)]
        model: ModelArgs,
        #[arg(long)]
        labels: PathBuf,
    },
    /// Write a markdown digest of the papers flagged strong or weak that no
    /// earlier digest reported. With --out, record them as reported;
    /// without it, print the digest and record nothing.
    ///
    /// Reports every stored verdict from --model, whatever its profile or
    /// submission date. A (paper, profile) pair is reported once as weak,
    /// and again if a later verdict is strong. Only the model's most recent
    /// verdict on a pair counts. Papers with a strong verdict come first,
    /// with each of their pairs in this digest; the rest are grouped by
    /// profile and by the first problem or implementation the verdict names.
    /// The pairs are recorded once the files are written: through serve in
    /// one request, or, with RESEARCHER_WRITES=direct or no serve listening,
    /// in a transaction that commits after the files are written. If a file
    /// cannot be written, or the pairs are refused and were not recorded,
    /// the files this run wrote are removed and the pairs are reported in
    /// the next digest. If serve may still record them (a request that
    /// timed out), the files are kept and the command fails. A digest of
    /// more than 20,000 pairs fails before it writes a file, with or without
    /// a serve listening; run it with RESEARCHER_WRITES=direct. Takes a lock on
    /// <db>.digest-lock, waiting up to 10 minutes for another digest run.
    Digest {
        /// Model whose verdicts to report. Default: the instance's [judge]
        /// model.
        #[arg(long, env = "RESEARCHER_LLM_MODEL")]
        model: Option<String>,
        /// Write the digest to this file (its directory is created) and
        /// record its pairs. An existing file is an error, and nothing is
        /// recorded. If the pairs are refused, the file is removed; if
        /// serve may still record them, it is kept.
        #[arg(long)]
        out: Option<PathBuf>,
        /// Also write each profile's flags to <dir>/<profile>/<name>, where
        /// <dir> and <name> are --out's directory and file name. Only
        /// profiles with flags get a file. Requires --out. An existing
        /// profile file is an error: the files this run wrote, --out's
        /// included, are removed and nothing is recorded.
        #[arg(long, requires = "out")]
        by_profile: bool,
        /// With --out: when there is nothing to report, write no file and
        /// record nothing.
        #[arg(long, requires = "out")]
        skip_empty: bool,
    },
    /// Create an autobahn task for each strong or weak verdict the model
    /// gave under its profile's current prompt, in the project named by the
    /// profile's `autobahn` key, from the instance's [autobahn] post_from
    /// (a UTC date) on.
    ///
    /// Profiles without the key get no tasks. A pair a digest dated before
    /// post_from reported, at its verdict or a stronger one, gets none. A
    /// flag under an earlier prompt, or from another model, is not posted;
    /// the summary line counts the other models' flags. A posted (paper,
    /// profile) pair gets a `backlog` task labelled `research-flag` and
    /// `research-<profile>`, priority 2 for a strong flag and 3 for a weak
    /// one. The body has the arXiv link, the title, the abstract and how to
    /// answer, and nothing the judge wrote. A pair is posted at most once,
    /// provided that a task whose create_task response was lost can still
    /// be found in its project by its `research: ` title prefix and its
    /// arXiv link; one that was retitled, had the link edited out or was
    /// relabelled with another profile's `research-<profile>` label is
    /// created again. A weak flag whose pair is later judged strong
    /// under the current prompt has its task raised to priority 2 if it is at 3, unless
    /// `match feedback` has recorded the task's answer; a priority a lead
    /// set to 2 or lower is left alone, and a task is not raised until 30
    /// minutes after it was created, found or last tried. When two profiles
    /// post to one project and both flag a paper, the second gets no task
    /// of its own: its pair links to the first's task (also one whose
    /// create_task response was lost, found by search first), which gets a
    /// progress note naming the second profile and is raised if the second
    /// flag is strong and the task is not answered. A task autobahn reports
    /// gone does not hold the paper. A second profile on its first attempt
    /// that finds no task while the first's row with no ref is under 30
    /// minutes old creates none and is tried again 30 minutes later: that
    /// create_task may still commit. A failed call skips the pair, which is
    /// tried again by a run 30 minutes or more later, not sooner; the
    /// command then exits 1. A pair whose judgement is more than 7 days old
    /// does not make the command exit 1 when its call fails, unless
    /// autobahn is unreachable. Three consecutive pairs that fail because
    /// autobahn is unreachable end the run, which exits 1. Requires an instance with [autobahn] url,
    /// token_file and post_from. Takes a lock on <db>.post-lock; if another
    /// run holds it, the command does nothing and exits 1, or 3 with
    /// --if-free. Without the judgements_flags index, which opening the
    /// database creates, it warns and reads every judgement. The `posted`
    /// rows are written through serve (RESEARCHER_WRITES). No pair starts
    /// once 3 minutes have passed since the command started, and no write
    /// but recording a created task's ref, which has 180 s of its own; the
    /// run prints how many pairs it left, and exits 0 if nothing failed.
    Post {
        /// Model whose flags to post: the one the judge uses. Flags from
        /// other models are counted in the summary line and not posted.
        /// Default: the instance's [judge] model.
        #[arg(long, env = "RESEARCHER_LLM_MODEL")]
        model: Option<String>,
        /// Print what the run would create, link, wait on, search for and
        /// raise, and make no call to autobahn and no change to the
        /// database.
        #[arg(long)]
        dry_run: bool,
        /// Do not retry or raise a pair whose judgement is more than 7 days
        /// old. A pair never attempted before is attempted whatever its age.
        #[arg(long)]
        skip_old: bool,
        /// Exit 3, not 1, if another match post run holds the lock. For
        /// the timer and daily.sh, which treat it as a skipped run.
        #[arg(long)]
        if_free: bool,
    },
    /// Read each posted task that has no answer recorded with autobahn's
    /// get_task, and record the answer of each one that has been answered.
    ///
    /// An open proposed task is waiting and read again next run. Otherwise,
    /// the newest `task_accepted` event is `relevant` and the newest
    /// `task_updated` event with `declined: true` is `not-relevant` (with or
    /// without the `not-relevant` label), using that actor's newest `progress`
    /// note at or before the event as the reason. A done or canceled task with
    /// neither event falls back to the old label/completion rules: a done task
    /// labelled `relevant` or `not-relevant` is that answer with its
    /// completion summary as the reason; one with neither label (or both), and
    /// a canceled task, is recorded as no answer (`none`). Open non-proposed
    /// tasks with neither event are read again next run. A task is read until
    /// its first answer is recorded, and after that only when it carries the
    /// label verdict-revised and changed since its answer (one search_tasks
    /// per project with recorded answers, then one get_task per such task; a
    /// merged project's recorded tasks are each read too, for their current
    /// refs). Then the newest accept, decline or revision is the answer: a
    /// lead's label edit that adds verdict-revised and swaps relevant and
    /// not-relevant, with that lead's newest note as the reason, and a later
    /// accept or decline too. A change to a task without the label is not
    /// read. A task autobahn reports `not found` in a project
    /// the token can read is recorded as no answer from `missing`. A task
    /// that cannot be read for another reason, or whose project cannot be
    /// read either, or whose answer cannot be recorded, is skipped and the
    /// command exits 1. Three consecutive tasks that fail
    /// because autobahn is unreachable end the run. Requires an instance with
    /// [autobahn] url and token_file (post_from is not needed). Takes a lock
    /// on <db>.feedback-lock, so it can run beside match post; if another run
    /// holds it, the command does nothing and exits 1, or 3 with --if-free.
    /// The answers are written through serve (RESEARCHER_WRITES); once the
    /// run's writes have taken 10 minutes, it stops and exits 1.
    Feedback {
        /// Exit 3, not 1, if another match feedback run holds the lock.
        /// For the timer and daily.sh, which treat it as a skipped run.
        #[arg(long)]
        if_free: bool,
    },
    /// Write answered pairs as a labels file (`<paper id> <profile> <yes|no>`)
    /// for `match eval --labels` and `match judge --labels`.
    ///
    /// Uses each pair's latest answer that is not `none`; pairs with only
    /// `none` answers are omitted. Answers for profiles without a profile file
    /// are left out and named on stderr (an empty profiles directory is an
    /// error). Lines are ordered by profile, then paper id.
    Labels {
        /// Read answered pairs from the database's `feedback` table.
        #[arg(long)]
        from_feedback: bool,
        /// Write the labels to this file (creating its directory) and report
        /// the count on stderr. Refuses an existing file. Without this, lines
        /// go to stdout.
        #[arg(long)]
        out: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum MirrorCommand {
    /// List the bucket folders that hold wanted papers into the database.
    ///
    /// A paper is wanted when the database has it, not deleted, in one of
    /// the mirror categories. A month folder is listed whole the first time,
    /// and again once its listing is --relist-days old if that listing was
    /// made less than 60 days after the month ended. Once a month's listing
    /// was made 60 or more days after the month ended, a wanted paper in it
    /// whose metadata names a version the listings lack, posted no more than
    /// 45 days before the later of the month's and the paper's last listing,
    /// has its own versions listed, at most once per --relist-days.
    ///
    /// Takes a lock on <db>.mirror-lock: one index or fetch at a time per
    /// database.
    Index {
        /// Mirror category. Repeat for several. Default: cs.AI, cs.AR,
        /// cs.CL, cs.CR, cs.DB, cs.DC, cs.DS, cs.LG, cs.NI, cs.OS, cs.PF.
        #[arg(long = "category")]
        categories: Vec<String>,
        #[arg(long, default_value_t = 6)]
        relist_days: i64,
        /// List again every month folder that holds a wanted paper, however
        /// recently listed.
        #[arg(long)]
        all: bool,
        #[arg(long, default_value = DEFAULT_LIST_URL, hide = true)]
        list_url: String,
    },
    /// Count wanted papers, the bytes of their newest listed versions, and
    /// how many the mirror holds.
    Status {
        /// Mirror category. Repeat for several. Default as for index.
        #[arg(long = "category")]
        categories: Vec<String>,
    },
    /// Download the newest listed version of each wanted paper the mirror
    /// does not hold, newest submissions first.
    ///
    /// Each file is written beside its final name with a `.part.<pid>` suffix and
    /// renamed when its length and MD5 match the listing. When the bucket
    /// answers 404 or has another generation of an object, the paper's
    /// versions are listed again and its newest version tried once more.
    /// The root must contain a `.researcher-mirror` file, so that an
    /// unmounted share is not mistaken for the mirror. The run stops after
    /// 20 consecutive failed or missing downloads, and exits non-zero if any
    /// download failed. Takes the same lock as index.
    Fetch {
        /// Mirror root: the mounted share.
        #[arg(long, env = "RESEARCHER_MIRROR")]
        root: PathBuf,
        /// Mirror category. Repeat for several. Default as for index.
        #[arg(long = "category")]
        categories: Vec<String>,
        /// Downloads in parallel.
        #[arg(long, default_value_t = 4)]
        jobs: usize,
        /// Stop after this many downloads.
        #[arg(long)]
        limit: Option<usize>,
        /// Skip PDFs larger than this many MB (10^6 bytes).
        #[arg(long)]
        max_size_mb: Option<u64>,
        #[arg(long, default_value = DEFAULT_DOWNLOAD_URL, hide = true)]
        download_url: String,
    },
    /// Extract the text of mirrored PDFs with poppler's pdftotext.
    ///
    /// For the newest stored version of each paper not yet extracted (or
    /// stored again since), newest submissions first, writes pdftotext's
    /// UTF-8 output to `<root>/text/<pdf path>.txt` (one form feed after
    /// each page) and records the result in the database: ok, empty (the
    /// file is written but has fewer than 200 non-whitespace characters per
    /// page) or failed (no file). Stops with an error if the first 20
    /// results all fail, not counting PDFs that failed before. Takes a lock
    /// on <db>.extract-lock, so it can run beside a fetch.
    Extract {
        /// Mirror root: the mounted share.
        #[arg(long, env = "RESEARCHER_MIRROR")]
        root: PathBuf,
        /// Extractions in parallel. Default: the number of CPUs.
        #[arg(long)]
        jobs: Option<usize>,
        /// Stop after this many PDFs.
        #[arg(long)]
        limit: Option<usize>,
        /// Kill pdftotext after this many seconds and record the PDF as
        /// failed.
        #[arg(long, default_value_t = 120)]
        timeout_secs: u64,
        /// Try again the PDFs recorded as failed or empty.
        #[arg(long)]
        retry: bool,
        /// The pdftotext program to run.
        #[arg(long, default_value = "pdftotext")]
        pdftotext: PathBuf,
    },
}

fn mirror_categories(given: Vec<String>) -> Vec<String> {
    if given.is_empty() {
        DEFAULT_CATEGORIES.iter().map(|c| c.to_string()).collect()
    } else {
        given
    }
}

#[derive(Subcommand)]
enum ProfileCommand {
    /// Validate profiles and print a summary of each. Exits non-zero if any
    /// profile fails.
    Check {
        /// Profile files. Default: every *.toml in the profiles directory.
        files: Vec<PathBuf>,
    },
}

#[derive(Subcommand)]
enum RunCommand {
    /// Record the start of a run in `runs` (status `running`) and print its id.
    Start {
        /// Run kind (`daily`, `judge`, or `mirror`).
        #[arg(value_enum)]
        kind: RunKindArg,
        /// Initial completed count.
        #[arg(long)]
        done: Option<i64>,
        /// Target total count.
        #[arg(long)]
        total: Option<i64>,
        /// Optional service URL (userinfo is stripped before storing).
        #[arg(long)]
        url: Option<String>,
    },
    /// Record the end of a run in `runs` (`finished_at`, `updated_at`, and `status`).
    Finish {
        /// Row id printed by `run start`.
        id: i64,
        /// Final run status (e.g. `ok` or `failed`).
        #[arg(long, default_value = "ok")]
        status: String,
        /// Final completed count.
        #[arg(long)]
        done: Option<i64>,
        /// Final target total count.
        #[arg(long)]
        total: Option<i64>,
    },
}

/// `match judge --writes`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
enum JudgeWrites {
    Serve,
    Direct,
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum RunKindArg {
    Daily,
    Judge,
    Mirror,
}

impl RunKindArg {
    fn as_str(self) -> &'static str {
        match self {
            RunKindArg::Daily => "daily",
            RunKindArg::Judge => "judge",
            RunKindArg::Mirror => "mirror",
        }
    }
}

/// Exit status of `match post --if-free` and `match feedback --if-free`
/// when another run holds the lock. The post and feedback units and
/// daily.sh do not treat it as a failure.
const EXIT_LOCK_HELD: i32 = 3;

/// The lock `match post` or `match feedback` runs under. With `if_free`, a
/// lock another run holds ends the process with [`EXIT_LOCK_HELD`]; any
/// other lock error is returned either way.
fn post_lock(db_path: &Path, what: &str, if_free: bool) -> Result<std::fs::File> {
    if !if_free {
        return mirror::lock_runs(db_path, what);
    }
    match mirror::try_lock_runs(db_path, what)? {
        Some(file) => Ok(file),
        None => {
            eprintln!(
                "another {what} run is using this database ({} is locked); \
                 skipping",
                mirror::lock_path(db_path, what)?.display()
            );
            std::process::exit(EXIT_LOCK_HELD);
        }
    }
}

/// How long `match digest` waits for another digest run's lock.
const DIGEST_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(10 * 60);

fn main() -> Result<()> {
    // `match post`'s deadline counts from here, so opening the database,
    // taking the post lock and loading profiles count against it.
    let started = std::time::Instant::now();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "researcher=info".into()),
        )
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();
    let settings = instance::resolve(
        cli.instance.as_deref(),
        Overrides {
            db: cli.db,
            profiles: cli.profiles_dir,
            digest: cli.digest_dir,
            logs: cli.log_dir,
        },
    )?;
    match &cli.command {
        Command::Profile(ProfileCommand::Check { files }) => {
            return profile_check(&settings.profiles, files);
        }
        Command::Instance(InstanceCommand::Get { key }) => {
            return instance_get(&settings, *key);
        }
        Command::Serve {
            listen,
            token_file,
            model,
            read_only,
            mirror_root,
            pdftotext,
            text_max_size_mb,
        } => {
            let portal = researcher::portal::Portal {
                profiles: settings.profiles.clone(),
                model: model.clone().or_else(|| settings.judge_model.clone()),
                post_from: settings.autobahn.as_ref().and_then(|a| a.post_from),
                autobahn_url: settings.autobahn.as_ref().map(|a| a.url.clone()),
            };
            // Fewer, shorter retries than a mirror run: a client waits.
            let bucket = Bucket::new(DEFAULT_LIST_URL, DEFAULT_DOWNLOAD_URL)?
                .with_max_retries(2)
                .with_retry_base(std::time::Duration::from_secs(2));
            let mut text = researcher::fulltext::FullText::new(
                settings.db.clone(),
                mirror_root.clone(),
                bucket,
            );
            text.pdftotext = pdftotext.clone();
            text.max_pdf_bytes = text_max_size_mb.saturating_mul(1_000_000);
            text.read_only = *read_only;
            let api_token = token_file
                .as_deref()
                .map(instance::read_token)
                .transpose()?;
            let server = stream::Server::start_with_token(
                &settings.db,
                listen,
                Some(portal),
                Some(text),
                api_token,
            )?;
            if let Some(f) = token_file {
                eprintln!("the API requires the bearer token in {}", f.display());
            }
            eprintln!(
                "serving {} on http://{1}/stream and progress pages on http://{1}/",
                settings.db.display(),
                server.addr()
            );
            // Held until the process exits. Without a write socket, the judge
            // writes its verdicts directly.
            let _writes = if *read_only {
                None
            } else {
                match researcher::write::Listener::start(&settings.db) {
                    Ok(Some(l)) => {
                        eprintln!("taking writes on {}", l.socket().display());
                        Some(l)
                    }
                    Ok(None) => {
                        tracing::warn!(
                            "another serve holds {}; serving without a write socket",
                            mirror::lock_path(&settings.db, "serve")?.display()
                        );
                        None
                    }
                    Err(e) => {
                        tracing::warn!("serving without a write socket: {e:#}");
                        None
                    }
                }
            };
            server.join();
            return Ok(());
        }
        _ => {}
    }
    let db_path = settings.db.clone();
    let mut db = Db::open(&db_path)?;
    let today = Utc::now().date_naive();

    match cli.command {
        Command::Serve { .. } | Command::Instance(_) => unreachable!("handled above"),
        Command::Fetch {
            source: cli_source,
            no_fallback,
            sets,
            from,
            until,
            refresh_days,
            accept_skipped,
            delay_secs,
            atom_batch_size,
            base_url,
            rss_url,
            atom_url,
            page_size,
            restart,
        } => {
            let _lock = mirror::lock_runs(&db_path, "fetch")?;
            let writes = Writes::from_env(None)?.target(&db_path)?;
            let (mode, from) = match (cli_source, from) {
                (Some(_), Some(FetchFrom::Url(_))) => {
                    bail!("cannot combine --source with a stream URL in --from");
                }
                (None, Some(FetchFrom::Url(u))) => (FetchMode::Stream(u), None),
                (Some(FetchSource::Rss), Some(FetchFrom::Date(d))) => (FetchMode::Rss, Some(d)),
                (Some(FetchSource::Rss), None) => (FetchMode::Rss, None),
                (Some(FetchSource::Atom), Some(FetchFrom::Date(d))) => (FetchMode::Atom, Some(d)),
                (Some(FetchSource::Atom), None) => (FetchMode::Atom, None),
                (Some(FetchSource::Oai), Some(FetchFrom::Date(d))) => (
                    FetchMode::Oai {
                        allow_atom_fallback: false,
                    },
                    Some(d),
                ),
                (Some(FetchSource::Oai), None) => (
                    FetchMode::Oai {
                        allow_atom_fallback: false,
                    },
                    None,
                ),
                (Some(FetchSource::Auto), Some(FetchFrom::Date(d))) => (
                    FetchMode::Oai {
                        allow_atom_fallback: !no_fallback,
                    },
                    Some(d),
                ),
                (Some(FetchSource::Auto), None) => (
                    FetchMode::Oai {
                        allow_atom_fallback: !no_fallback,
                    },
                    None,
                ),
                (None, from_opt) => {
                    let from_date = match from_opt {
                        Some(FetchFrom::Date(d)) => Some(d),
                        Some(FetchFrom::Url(_)) => unreachable!("handled above"),
                        None => None,
                    };
                    let mode = match &settings.source {
                        Source::Stream(u) => FetchMode::Stream(u.clone()),
                        Source::Rss => FetchMode::Rss,
                        Source::Atom => FetchMode::Atom,
                        Source::Oai => FetchMode::Oai {
                            allow_atom_fallback: !no_fallback,
                        },
                    };
                    (mode, from_date)
                }
            };
            if let FetchMode::Stream(url) = mode {
                if from.is_some() || until.is_some() {
                    bail!(
                        "this fetch pulls from {url}; a date --from or --until applies only to \
                         OAI or Atom harvests"
                    );
                }
                if no_fallback {
                    bail!("--no-fallback applies only to OAI-PMH harvests");
                }
                let mut w = FetchWriter::new(writes.clone());
                let forgot = restart && {
                    let r = w.stream_forget(&db, &url);
                    w.log_counts_on_error(r)?
                };
                if forgot {
                    eprintln!("forgot the cursor for {url}; pulling from seq 0");
                }
                let started = std::time::Instant::now();
                let plan = stream::PullPlan {
                    source: url.clone(),
                    limit: page_size,
                    max_pages: None,
                    writes,
                };
                let r = stream::pull_to(&mut db, &mut w, &plan)?;
                info!("{}", r.writes.summary());
                println!(
                    "pulled {} papers in {} page(s), {} bytes, from {url} (seq {} to {}) in {:.1} s; \
                     database holds {} papers",
                    r.papers,
                    r.pages,
                    r.bytes,
                    r.from,
                    r.to,
                    started.elapsed().as_secs_f64(),
                    db.paper_count()?
                );
                return Ok(());
            }
            if restart {
                bail!("--restart applies only to a pull from another instance's serve");
            }
            if matches!(mode, FetchMode::Rss) {
                if from.is_some() || until.is_some() {
                    bail!(
                        "RSS fetch serves today's announcement only; pass --source auto, \
                         --source oai, or --source atom for a date range"
                    );
                }
                if no_fallback {
                    bail!("--no-fallback applies only to OAI-PMH harvests");
                }
                let delay = Duration::from_secs(delay_secs);
                if atom_url == DEFAULT_ATOM_BASE_URL && delay < MIN_ATOM_DELAY {
                    bail!(
                        "--delay-secs must be at least {} when querying {DEFAULT_ATOM_BASE_URL}",
                        MIN_ATOM_DELAY.as_secs()
                    );
                }
                let fetcher = RssFetcher::new(&rss_url, &atom_url, delay)?;
                let plan = RssFetchPlan {
                    sets: sets.clone(),
                    atom_batch_size,
                    accept_skipped,
                    writes,
                };
                let report = run_rss_fetch(&mut db, &fetcher, &plan, Utc::now())?;
                info!("{}", report.writes.summary());
                println!(
                    "ingested {} unique papers ({} enriched via Atom, {} from RSS fallback) from \
                     {} RSS item(s) across {} set(s); database holds {} papers",
                    report.unique_papers,
                    report.enriched,
                    report.fallback,
                    report.rss_items,
                    sets.len(),
                    db.paper_count()?
                );
                if report.fallback > 0 {
                    eprintln!(
                        "warning: Atom enrichment unavailable for {} paper(s) ({} of {} batch(es) \
                         failed); persisted RSS metadata",
                        report.fallback, report.atom_failed_batches, report.atom_batches
                    );
                }
                for f in &report.failed_sets {
                    eprintln!("failed set: {f}");
                }
                if !report.failed_sets.is_empty() {
                    bail!("{} RSS set(s) failed", report.failed_sets.len());
                }
                if report.skipped > 0 && !accept_skipped {
                    bail!(
                        "{} RSS item(s) could not be parsed; pass --accept-skipped to accept",
                        report.skipped
                    );
                }
                return Ok(());
            }
            if matches!(mode, FetchMode::Atom) {
                if no_fallback {
                    bail!("--no-fallback applies only to OAI-PMH harvests");
                }
                let delay = Duration::from_secs(delay_secs);
                if atom_url == DEFAULT_ATOM_BASE_URL && delay < MIN_ATOM_DELAY {
                    bail!(
                        "--delay-secs must be at least {} when querying {DEFAULT_ATOM_BASE_URL}",
                        MIN_ATOM_DELAY.as_secs()
                    );
                }
                let harvester = AtomHarvester::new(&atom_url, delay)?;
                let plan = AtomFetchPlan {
                    sets,
                    from,
                    until: until.unwrap_or(today),
                    refresh_days,
                    accept_skipped,
                    skip_days: BTreeSet::new(),
                    writes,
                };
                let report = run_atom_fetch(&mut db, &harvester, &plan, today)?;
                info!("{}", report.writes.summary());
                println!(
                    "harvested {} records over {} set-day(s) via Atom from {}; database holds {} \
                     papers",
                    report.records,
                    report.days_attempted,
                    report.from.map(|d| d.to_string()).unwrap_or_default(),
                    db.paper_count()?
                );
                let mut stale: BTreeMap<&str, Vec<NaiveDate>> = BTreeMap::new();
                for (set, day) in &report.stale {
                    stale.entry(set).or_default().push(*day);
                }
                for (set, days) in stale {
                    eprintln!(
                        "stale: set {set}: {}: feed updated less than --refresh-days after the \
                         day; fetch will try again",
                        ranges(&days)
                    );
                }
                for f in &report.incomplete {
                    eprintln!("incomplete: {f}");
                }
                if let Some(reason) = report.aborted {
                    bail!("stopped early, Atom endpoint unreachable: {reason}");
                }
                if !report.incomplete.is_empty() {
                    bail!(
                        "{} set day(s) incomplete; fetch will try them again",
                        report.incomplete.len()
                    );
                }
                return Ok(());
            }
            let allow_atom_fallback = matches!(
                mode,
                FetchMode::Oai {
                    allow_atom_fallback: true
                }
            );
            let delay = Duration::from_secs(delay_secs);
            let harvester = Harvester::new(&base_url, delay)?;
            let atom_harvester = if allow_atom_fallback {
                let atom_delay = if atom_url == DEFAULT_ATOM_BASE_URL {
                    delay.max(MIN_ATOM_DELAY)
                } else {
                    delay
                };
                Some(AtomHarvester::new(&atom_url, atom_delay)?)
            } else {
                None
            };
            let plan = FetchPlan {
                sets,
                from,
                until: until.unwrap_or(today),
                refresh_days,
                accept_skipped,
                writes,
            };
            let combined = run_fetch_with_atom_fallback(
                &mut db,
                &harvester,
                atom_harvester.as_ref(),
                &plan,
                today,
            )?;
            info!("{}", combined.writes.summary());
            if let Some(atom_report) = &combined.atom {
                if let Some(reason) = &combined.oai.aborted {
                    eprintln!(
                        "warning: OAI-PMH unreachable ({reason}); fell back to Atom API \
                         date-window backfill"
                    );
                }
                println!(
                    "harvested {} records over {} set-day(s) from {} (OAI-PMH: {} records / {} \
                     set-day(s); Atom fallback: {} records / {} set-day(s)); database holds {} \
                     papers",
                    combined.oai.records + atom_report.records,
                    combined.oai.days_attempted + atom_report.days_attempted,
                    combined.oai.from.map(|d| d.to_string()).unwrap_or_default(),
                    combined.oai.records,
                    combined.oai.days_attempted,
                    atom_report.records,
                    atom_report.days_attempted,
                    db.paper_count()?
                );
            } else {
                println!(
                    "harvested {} records over {} set-day(s) from {}; database holds {} papers",
                    combined.oai.records,
                    combined.oai.days_attempted,
                    combined.oai.from.map(|d| d.to_string()).unwrap_or_default(),
                    db.paper_count()?
                );
            }
            let mut stale: BTreeMap<&str, Vec<NaiveDate>> = BTreeMap::new();
            for (set, day) in &combined.oai.stale {
                stale.entry(set).or_default().push(*day);
            }
            if let Some(atom_report) = &combined.atom {
                for (set, day) in &atom_report.stale {
                    stale.entry(set).or_default().push(*day);
                }
            }
            for (set, days) in stale {
                eprintln!(
                    "stale: set {set}: {}: oldest page dated less than --refresh-days after \
                     the day (a cached response, or no responseDate); fetch will try again",
                    ranges(&days)
                );
            }
            for f in combined.effective_incomplete() {
                eprintln!("incomplete: {f}");
            }
            if let Some(reason) = combined.effective_aborted() {
                bail!("stopped early, endpoint unreachable: {reason}");
            }
            if !combined.effective_incomplete().is_empty() {
                bail!(
                    "{} set or category day(s) incomplete; fetch will try them again",
                    combined.effective_incomplete().len()
                );
            }
        }
        Command::Stats {
            from,
            until,
            categories,
            primary,
            daily,
            sets,
            refresh_days,
        } => {
            let sets = if sets.is_empty() {
                let mut chosen = Vec::new();
                for set in db.harvested_sets()? {
                    let finals = db
                        .harvests(&set)?
                        .iter()
                        .any(|r| day_state(Some(r), refresh_days) == DayState::Final);
                    if finals {
                        chosen.push(set);
                    } else {
                        eprintln!("note: set {set} has no complete, refreshed day; ignored");
                    }
                }
                chosen
            } else {
                let harvested = db.harvested_sets()?;
                for set in &sets {
                    if !harvested.contains(set) {
                        bail!("set {set} has no harvests in {}", db_path.display());
                    }
                }
                sets
            };
            if sets.is_empty() && db.harvested_sets()?.is_empty() {
                let sources = stream::sources(&db)?;
                if !sources.is_empty() {
                    bail!(
                        "{} is filled by pulls from {}, which copy papers but not the harvest \
                         log stats needs; run stats on the producer's database",
                        db_path.display(),
                        sources.join(" and ")
                    );
                }
            }
            if sets.is_empty() {
                bail!(
                    "no complete, refreshed harvests in {}; run fetch first",
                    db_path.display()
                );
            }
            let rows = sets
                .iter()
                .map(|s| db.harvests(s))
                .collect::<Result<Vec<_>>>()?;
            let until = match until.or_else(|| stats_until(&rows, refresh_days)) {
                Some(u) => u,
                None => {
                    let last = rows
                        .iter()
                        .filter_map(|r| r.iter().rev().find(|r| r.attempts > 0))
                        .map(|r| r.day)
                        .max();
                    let u = last.unwrap_or(today) - Days::days(ANNOUNCE_DAYS);
                    eprintln!(
                        "warning: no day has {ANNOUNCE_DAYS} refreshed datestamp days after it \
                         in every set ({}; choose with --set); using --until {u}",
                        sets.join(" ")
                    );
                    u
                }
            };
            let from = from.unwrap_or(until - Days::days(30));
            if from > until {
                bail!("--from {from} is after --until {until}");
            }
            for (set, set_rows) in sets.iter().zip(&rows) {
                let window_end = until + Days::days(ANNOUNCE_DAYS);
                for (label, days) in gaps(set_rows, from + Days::days(1), window_end, refresh_days)
                {
                    eprintln!(
                        "warning: set {set}: datestamp days {label}: {}",
                        ranges(&days)
                    );
                }
            }
            let categories = if categories.is_empty() {
                db.categories()?
                    .into_iter()
                    .filter(|c| sets.iter().any(|s| set_contains(s, c)))
                    .collect()
            } else {
                categories
            };
            let counts = db.submissions_per_day(from, until, &categories, primary)?;
            println!("sets: {}", sets.join(" "));
            print_stats(from, until, &categories, &counts, daily);
        }
        Command::Missing { from, until, sets } => {
            let until = until.unwrap_or(today - Days::days(1));
            if from > until {
                bail!("--from {from} is after --until {until}");
            }
            let rows = sets
                .iter()
                .map(|s| db.harvests(s))
                .collect::<Result<Vec<_>>>()?;
            for day in unharvested(&rows, from, until) {
                println!("{day}");
            }
        }
        Command::Profile(_) => unreachable!("handled before opening the database"),
        Command::Match(MatchCommand::Judge {
            model,
            since,
            until,
            labels,
            jobs,
            limit,
            writes,
        }) => {
            let writes = Writes::from_env(writes.map(|w| match w {
                JudgeWrites::Direct => Writes::Direct,
                JudgeWrites::Serve => Writes::Serve,
            }))?
            .target(&db_path)?;
            let prompts = judge::load_prompts(&settings.profiles, &model.profiles)?;
            let scope = match labels {
                Some(path) => {
                    let text = std::fs::read_to_string(&path)
                        .with_context(|| format!("reading {}", path.display()))?;
                    let pairs = labels_for(&settings.profiles, &text, &prompts, &model.profiles)?
                        .into_iter()
                        .map(|l| (l.paper_id, l.profile))
                        .collect();
                    judge::Scope::Pairs(pairs)
                }
                None => {
                    let until = until.unwrap_or(today + chrono::Days::new(1));
                    let since = since.unwrap_or(until - chrono::Days::new(7));
                    judge::Scope::Window {
                        since: since.to_string(),
                        until: until.to_string(),
                    }
                }
            };
            let token = match std::env::var("RESEARCHER_LLM_TOKEN")
                .ok()
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty())
            {
                Some(t) => Some(t),
                None => settings
                    .judge_token_file
                    .as_deref()
                    .map(instance::read_token)
                    .transpose()?,
            };
            let url = judge_url(&settings, &model);
            check_token(&url, token.as_deref())?;
            let model_name = judge_model(&settings, model.model.as_deref())?;
            let server = judge::Server::new(&url, &model_name)?.with_token(token);
            // The judge lock is taken in run_judge, shared or exclusive by
            // whether serve takes claims.
            let plan = judge::JudgePlan {
                scope,
                jobs,
                limit,
                profile_categories: settings.judge_profile_categories,
                writes,
                lock: Some(db_path.clone()),
                waits: judge::ClaimWaits::default(),
            };
            let r = judge::run_judge(&mut db, &server, &prompts, &plan)?;
            println!(
                "verdicts written: {} through serve, {} directly; {} retries",
                r.via_serve, r.direct, r.retries
            );
            if r.claims {
                println!(
                    "claims: {} pairs another judge held, {} still held at the end; \
                     {} slices without claims",
                    r.deferred, r.held, r.without_claims
                );
            }
            // A tolerated residue is small, so list it in full at the end,
            // just before the summary, which is the last line on success:
            // the log's tail then names each unjudged pair. A larger
            // failure was already logged pair by pair as it happened, and
            // the summary and the error carry its size.
            if r.failed_pairs.len() <= judge::FAILED_PAIRS_MAX {
                for f in &r.failed_pairs {
                    println!("failed: {} {}: {}", f.paper_id, f.profile, f.error);
                }
            }
            println!("{}", r.summary());
            if let Some(e) = r.error(&url) {
                bail!("{e}");
            }
        }
        Command::Match(MatchCommand::Eval { model, labels }) => {
            let prompts = judge::load_prompts(&settings.profiles, &model.profiles)?;
            let text = std::fs::read_to_string(&labels)
                .with_context(|| format!("reading {}", labels.display()))?;
            let labels = labels_for(&settings.profiles, &text, &prompts, &model.profiles)?;
            let model_name = judge_model(&settings, model.model.as_deref())?;
            let r = judge::evaluate(&db, &prompts, &model_name, &labels)?;
            let [rs, rw, rn] = r.relevant;
            let [is, iw, inone] = r.irrelevant;
            println!(
                "model {}, {} labels, {} not judged",
                model_name,
                labels.len(),
                r.unjudged
            );
            println!(
                "relevant ({}):     {rs} strong, {rw} weak, {rn} none",
                rs + rw + rn
            );
            println!(
                "not relevant ({}): {is} strong, {iw} weak, {inone} none",
                is + iw + inone
            );
            for (id, prof) in &r.missed {
                println!("missed:       {id} {prof}");
            }
            for (id, prof) in &r.false_strong {
                println!("false strong: {id} {prof}");
            }
        }
        Command::Match(MatchCommand::Digest {
            model,
            out,
            by_profile,
            skip_empty,
        }) => {
            let _lock = mirror::lock_runs_waiting(&db_path, "digest", DIGEST_LOCK_WAIT)?;
            let model = judge_model(&settings, model.as_deref())?;
            let writes = Writes::from_env(None)?.target(&db_path)?;
            let flags = digest::run(
                &mut db,
                &model,
                out.as_deref(),
                by_profile,
                skip_empty,
                Utc::now(),
                &writes,
            )?;
            let strong = flags.iter().filter(|f| f.verdict == "strong").count();
            let weak = flags.len() - strong;
            match &out {
                Some(p) if skip_empty && flags.is_empty() => {
                    eprintln!("nothing to report; {} not written", p.display())
                }
                Some(p) => eprintln!(
                    "reported {strong} strong and {weak} weak verdicts in {}",
                    p.display()
                ),
                None => eprintln!("{strong} strong and {weak} weak verdicts; none recorded"),
            }
        }
        Command::Match(MatchCommand::Post {
            model,
            dry_run,
            skip_old,
            if_free,
        }) => {
            let _lock = post_lock(&db_path, "post", if_free)?;
            let ab = autobahn_settings(&settings, "url, token_file and post_from")?;
            let Some(post_from) = ab.post_from else {
                bail!(
                    "[autobahn] post_from is not set in the instance's config.toml; \
                     set it to the first date to post flags from"
                );
            };
            let projects = judge::profile_projects(&settings.profiles)?;
            let prompts = judge::load_prompts(&settings.profiles, &[])?
                .into_iter()
                .map(|p| (p.profile, p.hash))
                .collect();
            let model = judge_model(&settings, model.as_deref())?;
            let token = instance::read_token(&ab.token_file)?;
            let plan = post::PostPlan {
                post_from,
                projects,
                prompts,
                model,
                skip_old,
                dry_run,
                writes: Writes::from_env(None)?.target(&db_path)?,
                deadline: Some(started + post::POST_DEADLINE),
                ref_retry_for: post::REF_RETRY_FOR,
            };
            let connect = || autobahn::Client::connect(&ab.url, &token);
            let r = post::run_post(&mut db, connect, &plan, Utc::now)?;
            if dry_run {
                println!(
                    "would create {} tasks, link {} pairs to another profile's task for the \
                     same paper, wait on {} pairs for another profile's task to show, search \
                     for {} tasks whose create response was lost, and raise {} to priority \
                     2; {} pairs flagged by models other than {} are not posted",
                    r.would_create,
                    r.would_link,
                    r.would_wait,
                    r.would_recover,
                    r.would_raise,
                    r.other_model,
                    plan.model
                );
                return Ok(());
            }
            println!("{}", r.summary(&plan.model));
            info!("{}", r.writes.summary());
            if let Some(e) = r.error(&ab.url) {
                bail!("{e}");
            }
        }
        Command::Match(MatchCommand::Feedback { if_free }) => {
            let _lock = post_lock(&db_path, "feedback", if_free)?;
            let ab = autobahn_settings(&settings, "url and token_file")?;
            let mut client =
                autobahn::Client::connect(&ab.url, &instance::read_token(&ab.token_file)?)?;
            let writes = Writes::from_env(None)?.target(&db_path)?;
            let r = post::run_feedback(
                &mut db,
                &mut client,
                Utc::now(),
                writes,
                post::FEEDBACK_BUDGET,
            )?;
            println!(
                "read {} tasks: {} relevant, {} not relevant, {} no answer, {} still open; \
                 {} not found (recorded as no answer); {} answers revised; {} failed",
                r.read, r.relevant, r.not_relevant, r.none, r.open, r.missing, r.revised, r.failed
            );
            info!("{}", r.writes.summary());
            if let Some(e) = r.error(&ab.url) {
                bail!("{e}");
            }
        }
        Command::Match(MatchCommand::Labels { from_feedback, out }) => {
            if !from_feedback {
                bail!(
                    "no label source: --from-feedback writes the answered pairs in {}'s \
                     feedback table",
                    db_path.display()
                );
            }
            // `match eval` refuses the whole file when a label names a profile
            // it cannot load, so an answer of a profile that no longer has a
            // profile file is left out and named. A profiles directory with
            // nothing in it is the wrong directory, and load_prompts says so
            // before any answer is read.
            let prompts = judge::load_prompts(&settings.profiles, &[])?;
            let answered = post::answered_labels(&db)?;
            let mut labels = Vec::new();
            let mut left_out: BTreeSet<&str> = BTreeSet::new();
            let mut omitted = 0;
            for l in &answered {
                if prompts.iter().any(|p| p.profile == l.profile) {
                    labels.push(l.clone());
                } else {
                    left_out.insert(l.profile.as_str());
                    omitted += 1;
                }
            }
            if omitted > 0 {
                let names: Vec<&str> = left_out.into_iter().collect();
                eprintln!(
                    "left out {} answer(s) naming {} profile(s) with no profile file in \
                     {}: {}",
                    omitted,
                    names.len(),
                    settings.profiles.display(),
                    names.join(", ")
                );
            }
            let text = judge::render_labels(&labels);
            match out {
                Some(path) => {
                    digest::write_file(&path, &text)?;
                    eprintln!(
                        "{} labels in {}; read them with match eval --labels {}",
                        labels.len(),
                        path.display(),
                        path.display()
                    );
                }
                None => print!("{text}"),
            }
        }
        Command::Mirror(MirrorCommand::Index {
            categories,
            relist_days,
            all,
            list_url,
        }) => {
            let _lock = mirror::lock_runs(&db_path, "mirror")?;
            let bucket = Bucket::new(&list_url, DEFAULT_DOWNLOAD_URL)?;
            let plan = IndexPlan {
                categories: mirror_categories(categories),
                relist_days,
                all,
            };
            let r = mirror::run_index(&mut db, &bucket, &plan)?;
            println!(
                "listed {} month folders and {} papers: {} objects ({} not paper PDFs), {} listings failed",
                r.months_listed, r.papers_listed, r.objects, r.other_objects, r.failed
            );
            if r.failed > 0 {
                bail!("{} listings failed; run mirror index again", r.failed);
            }
        }
        Command::Mirror(MirrorCommand::Status { categories }) => {
            let s = mirror::status(&db, &mirror_categories(categories))?;
            let gb = |b: u64| b as f64 / 1e9;
            println!("wanted papers:              {}", s.wanted);
            println!(
                "  in the bucket:            {} ({:.1} GB, newest version each)",
                s.in_bucket,
                gb(s.bucket_bytes)
            );
            println!("  listed folder lacks it:   {}", s.not_in_bucket);
            println!("  folder not listed yet:    {}", s.not_listed);
            println!("  newer version not listed: {}", s.newer_version_pending);
            println!(
                "mirrored:                   {} ({:.1} GB); {:.1} GB to fetch",
                s.fetched,
                gb(s.fetched_bytes),
                gb(s.bucket_bytes - s.fetched_bytes)
            );
            let t = extract::text_status(&db)?;
            println!(
                "text:                       {} ok ({:.1} GB), {} empty, {} failed, {} to extract",
                t.ok,
                gb(t.ok_bytes),
                t.empty,
                t.failed,
                t.pending
            );
        }
        Command::Mirror(MirrorCommand::Extract {
            root,
            jobs,
            limit,
            timeout_secs,
            retry,
            pdftotext,
        }) => {
            let _lock = mirror::lock_runs(&db_path, "extract")?;
            let plan = ExtractPlan {
                root,
                pdftotext,
                jobs: jobs
                    .unwrap_or_else(|| std::thread::available_parallelism().map_or(4, |n| n.get())),
                limit,
                timeout: Duration::from_secs(timeout_secs),
                retry,
            };
            let r = extract::run_extract(&mut db, &plan)?;
            println!(
                "extracted {} ({:.2} GB of text, empty included); {} empty, {} failed",
                r.ok,
                r.bytes as f64 / 1e9,
                r.empty,
                r.failed
            );
        }
        Command::Mirror(MirrorCommand::Fetch {
            root,
            categories,
            jobs,
            limit,
            max_size_mb,
            download_url,
        }) => {
            let _lock = mirror::lock_runs(&db_path, "mirror")?;
            let bucket = Bucket::new(DEFAULT_LIST_URL, &download_url)?;
            let plan = mirror::FetchPlan {
                root,
                categories: mirror_categories(categories),
                jobs,
                limit,
                max_size: max_size_mb.map(|m| m * 1_000_000),
            };
            let r = mirror::run_fetch(&mut db, &bucket, &plan)?;
            println!(
                "fetched {} PDFs ({:.2} GB); {} gone from the bucket, {} changed since listed, {} failed, {} over the size limit",
                r.fetched,
                r.bytes as f64 / 1e9,
                r.missing,
                r.changed,
                r.failed,
                r.too_large
            );
            if r.stopped {
                bail!("stopped after 20 consecutive failed or missing downloads");
            }
            if r.failed > 0 {
                bail!("{} downloads failed; run mirror fetch again", r.failed);
            }
        }
        Command::Run(RunCommand::Start {
            kind,
            done,
            total,
            url,
        }) => {
            let mut client = Client::new(Writes::from_env(None)?.target(&db_path)?);
            let id = researcher::write::run_start(
                &mut client,
                &db,
                kind.as_str(),
                done,
                total,
                url.as_deref(),
                Utc::now(),
            )?;
            info!("{}", client.summary());
            println!("{id}");
        }
        Command::Run(RunCommand::Finish {
            id,
            status,
            done,
            total,
        }) => {
            let mut client = Client::new(Writes::from_env(None)?.target(&db_path)?);
            researcher::write::run_finish(
                &mut client,
                &db,
                id,
                done,
                total,
                &status,
                Utc::now(),
                None,
            )?;
            info!("{}", client.summary());
        }
    }
    Ok(())
}

/// Parse a labels file and keep the labels for the loaded profiles. A label
/// naming a profile with no file in the profiles directory is an error; one
/// naming a profile left out by --profile is skipped and counted.
fn labels_for(
    dir: &Path,
    text: &str,
    prompts: &[judge::Prompt],
    named: &[String],
) -> Result<Vec<judge::Label>> {
    let all = judge::parse_labels(text)?;
    let total = all.len();
    let mut kept = Vec::new();
    for l in all {
        if prompts.iter().any(|p| p.profile == l.profile) {
            kept.push(l);
        } else if named.is_empty() || !dir.join(format!("{}.toml", l.profile)).exists() {
            bail!(
                "label {} {}: no profile named {:?}",
                l.paper_id,
                l.profile,
                l.profile
            );
        }
    }
    if kept.len() < total {
        eprintln!(
            "skipped {} labels for profiles not given with --profile",
            total - kept.len()
        );
    }
    Ok(kept)
}

/// The instance's [autobahn] table, or an error naming what to set:
/// `keys` is the list the command needs.
fn autobahn_settings(settings: &Settings, keys: &str) -> Result<instance::Autobahn> {
    match &settings.autobahn {
        Some(a) => Ok(a.clone()),
        None if settings.instance.is_none() => {
            bail!("autobahn settings come from an instance: pass --instance")
        }
        None => {
            bail!("the instance's config.toml has no [autobahn] table; this command needs {keys}")
        }
    }
}

/// The judge URL when neither --url, RESEARCHER_LLM_URL nor the instance
/// sets one: the inference gateway on this host.
const GATEWAY_URL: &str = "http://127.0.0.1:8090/v1";

/// The judge URL: --url or RESEARCHER_LLM_URL, else the instance's, else
/// the inference gateway.
fn judge_url(settings: &Settings, model: &ModelArgs) -> String {
    model
        .url
        .clone()
        .or_else(|| settings.judge_url.clone())
        .unwrap_or_else(|| GATEWAY_URL.to_string())
}

/// Refuse to judge against the gateway without a token: every request would
/// get HTTP 401.
fn check_token(url: &str, token: Option<&str>) -> Result<()> {
    if token.is_none() && url.trim_end_matches('/') == GATEWAY_URL {
        bail!(
            "{GATEWAY_URL} is the inference gateway, which requires a token: set \
             RESEARCHER_LLM_TOKEN or the instance's [judge] token_file, or pass --url"
        );
    }
    Ok(())
}

/// The model name: --model or RESEARCHER_LLM_MODEL, else the instance's.
fn judge_model(settings: &Settings, given: Option<&str>) -> Result<String> {
    match given
        .map(str::to_string)
        .or_else(|| settings.judge_model.clone())
    {
        Some(m) => Ok(m),
        None => bail!(
            "no model: pass --model, set RESEARCHER_LLM_MODEL, or set [judge] model in the instance's config.toml"
        ),
    }
}

fn instance_get(settings: &Settings, key: InstanceKey) -> Result<()> {
    let path = |p: &Option<PathBuf>, what: &str, flag: &str| -> Result<String> {
        match p {
            Some(p) => Ok(p.display().to_string()),
            None => bail!("no {what} directory: give --instance or {flag}"),
        }
    };
    let value = match key {
        InstanceKey::Db => settings.db.display().to_string(),
        InstanceKey::Profiles => settings.profiles.display().to_string(),
        InstanceKey::Digest => path(&settings.digest, "digest", "--digest-dir")?,
        InstanceKey::Logs => path(&settings.logs, "log", "--log-dir")?,
        InstanceKey::Source => match &settings.source {
            Source::Oai => "oai".to_string(),
            Source::Rss => "rss".to_string(),
            Source::Atom => "atom".to_string(),
            Source::Stream(url) => url.clone(),
        },
        InstanceKey::PostFrom => settings
            .autobahn
            .as_ref()
            .and_then(|a| a.post_from)
            .map(|d| d.to_string())
            .unwrap_or_default(),
    };
    println!("{value}");
    Ok(())
}

fn profile_check(dir: &Path, files: &[PathBuf]) -> Result<()> {
    let files = if files.is_empty() {
        judge::toml_files(dir)?
    } else {
        files.to_vec()
    };
    if files.is_empty() {
        bail!("no profiles given and none in {}", dir.display());
    }
    let mut failed = 0;
    for path in &files {
        let errors = match profile::load(path) {
            Ok(p) => {
                let stem = path.file_stem().and_then(|s| s.to_str());
                let errors = profile::check(&p, stem);
                let keywords: usize = p.problems.iter().map(|pr| pr.keywords.len()).sum::<usize>()
                    + p.implementations
                        .iter()
                        .map(|im| im.keywords.len())
                        .sum::<usize>();
                let follows: usize = p.implementations.iter().map(|im| im.follows.len()).sum();
                println!(
                    "{}: {} problems, {} implementations, {} keywords, categories {}, {} seeds, {} followed papers",
                    path.display(),
                    p.problems.len(),
                    p.implementations.len(),
                    keywords,
                    p.categories.join(" "),
                    p.seeds.len(),
                    follows
                );
                errors
            }
            Err(e) => vec![format!("{e:#}")],
        };
        for e in &errors {
            println!("  error: {e}");
        }
        if !errors.is_empty() {
            failed += 1;
        }
    }
    if failed > 0 {
        bail!("{failed} of {} profile(s) failed", files.len());
    }
    Ok(())
}

fn print_stats(
    from: NaiveDate,
    until: NaiveDate,
    categories: &[String],
    rows: &[(NaiveDate, String, i64)],
    daily: bool,
) {
    let days: Vec<NaiveDate> = from.iter_days().take_while(|d| *d <= until).collect();
    let mut by_cat: BTreeMap<&str, BTreeMap<NaiveDate, i64>> = BTreeMap::new();
    // Every requested category gets a row, zero or not.
    for c in categories {
        by_cat.entry(c.as_str()).or_default();
    }
    for (d, c, n) in rows {
        by_cat.entry(c.as_str()).or_default().insert(*d, *n);
    }

    println!(
        "new submissions per day by v1 date, {from} to {until} ({} days)",
        days.len()
    );
    println!(
        "{:<12} {:>8} {:>8} {:>6} {:>6}",
        "category", "total", "mean/day", "min", "max"
    );
    let mut summary: Vec<(&str, i64, f64, i64, i64)> = by_cat
        .iter()
        .map(|(c, m)| {
            let counts: Vec<i64> = days.iter().map(|d| *m.get(d).unwrap_or(&0)).collect();
            let total: i64 = counts.iter().sum();
            (
                *c,
                total,
                total as f64 / days.len() as f64,
                *counts.iter().min().unwrap_or(&0),
                *counts.iter().max().unwrap_or(&0),
            )
        })
        .collect();
    summary.sort_by_key(|s| std::cmp::Reverse(s.1));
    for (c, total, mean, min, max) in &summary {
        println!("{c:<12} {total:>8} {mean:>8.1} {min:>6} {max:>6}");
    }

    if daily {
        let cats: BTreeSet<&str> = by_cat.keys().copied().collect();
        println!();
        print!("{:<14}", "day");
        for c in &cats {
            print!(" {c:>8}");
        }
        println!();
        for d in &days {
            print!(
                "{:<14}",
                format!("{d} {}", &d.format("%a").to_string()[..2])
            );
            for c in &cats {
                print!(" {:>8}", by_cat[c].get(d).unwrap_or(&0));
            }
            println!();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_gateway_needs_a_token_and_other_urls_do_not() {
        assert!(check_token(GATEWAY_URL, None).is_err());
        assert!(check_token("http://127.0.0.1:8090/v1/", None).is_err());
        assert!(check_token(GATEWAY_URL, Some("t")).is_ok());
        assert!(check_token("http://127.0.0.1:8081/v1", None).is_ok());
    }

    fn judge_profiles(cli: &Cli) -> &[String] {
        match &cli.command {
            Command::Match(MatchCommand::Judge { model, .. })
            | Command::Match(MatchCommand::Eval { model, .. }) => &model.profiles,
            _ => panic!("not match judge or eval"),
        }
    }

    // `--profiles DIR` (global) and `--profile NAME` (match judge/eval)
    // are separate arguments; reading one must not touch the other's value.
    #[test]
    fn profiles_dir_and_profile_names_parse_together() {
        let cli = Cli::try_parse_from([
            "researcher",
            "match",
            "judge",
            "--profile",
            "a",
            "--model",
            "m",
        ])
        .unwrap();
        assert_eq!(judge_profiles(&cli), ["a"]);
        assert_eq!(cli.profiles_dir, None);

        let cli = Cli::try_parse_from([
            "researcher",
            "--profiles",
            "d",
            "match",
            "eval",
            "--profile",
            "a",
            "--profile",
            "b",
            "--labels",
            "l",
        ])
        .unwrap();
        assert_eq!(judge_profiles(&cli), ["a", "b"]);
        assert_eq!(cli.profiles_dir, Some(PathBuf::from("d")));

        let cli = Cli::try_parse_from([
            "researcher",
            "match",
            "judge",
            "--profiles",
            "d",
            "--profile",
            "a",
        ])
        .unwrap();
        assert_eq!(judge_profiles(&cli), ["a"]);
        assert_eq!(cli.profiles_dir, Some(PathBuf::from("d")));
    }

    #[test]
    fn fetch_from_accepts_a_url_scheme_in_any_case() {
        for s in ["HTTP://host:8095", "Https://host/", "http://host"] {
            assert!(
                matches!(parse_fetch_from(s), Ok(FetchFrom::Url(_))),
                "{s} was not taken as a URL"
            );
        }
        assert!(matches!(
            parse_fetch_from("2026-12-01"),
            Ok(FetchFrom::Date(_))
        ));
        assert!(parse_fetch_from("ftp://host").is_err());
    }

    #[test]
    fn fetch_source_flag_parses_rss_and_oai() {
        let cli = Cli::try_parse_from([
            "researcher",
            "fetch",
            "--source",
            "rss",
            "--set",
            "cs",
            "--set",
            "stat",
            "--atom-batch-size",
            "50",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::Fetch {
                source: Some(FetchSource::Rss),
                ref sets,
                atom_batch_size: 50,
                ..
            } if sets == &["cs", "stat"]
        ));

        let cli = Cli::try_parse_from([
            "researcher",
            "fetch",
            "--source",
            "oai",
            "--from",
            "2026-12-01",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::Fetch {
                source: Some(FetchSource::Oai),
                from: Some(FetchFrom::Date(_)),
                ..
            }
        ));

        let cli = Cli::try_parse_from([
            "researcher",
            "fetch",
            "--source",
            "atom",
            "--from",
            "2026-12-01",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::Fetch {
                source: Some(FetchSource::Atom),
                from: Some(FetchFrom::Date(_)),
                no_fallback: false,
                ..
            }
        ));

        let cli = Cli::try_parse_from([
            "researcher",
            "fetch",
            "--source",
            "auto",
            "--no-fallback",
            "--from",
            "2026-12-01",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::Fetch {
                source: Some(FetchSource::Auto),
                no_fallback: true,
                from: Some(FetchFrom::Date(_)),
                ..
            }
        ));

        assert!(Cli::try_parse_from(["researcher", "fetch", "--source", "bogus"]).is_err());
    }

    #[test]
    fn run_start_and_finish_cli_arguments_parse() {
        let cli = Cli::try_parse_from([
            "researcher",
            "run",
            "start",
            "daily",
            "--url",
            "http://user:pass@127.0.0.1:8090/v1",
            "--done",
            "0",
            "--total",
            "10",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::Run(RunCommand::Start {
                kind: RunKindArg::Daily,
                done: Some(0),
                total: Some(10),
                url: Some(_),
            })
        ));

        let cli = Cli::try_parse_from([
            "researcher",
            "run",
            "finish",
            "42",
            "--status",
            "failed",
            "--done",
            "7",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::Run(RunCommand::Finish {
                id: 42,
                ref status,
                done: Some(7),
                total: None,
            }) if status == "failed"
        ));

        assert!(Cli::try_parse_from(["researcher", "run", "start", "bogus"]).is_err());
    }
}
