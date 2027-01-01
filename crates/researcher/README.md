# researcher

Harvests arXiv paper metadata into SQLite and counts new submissions per day
and category, mirrors the PDFs and text of chosen categories, validates
research profiles of the projects papers are matched against, and judges
papers against those profiles with a language model.

## Run

Run the commands in this file from `crates/researcher/`. cargo builds into
`target/` at the root of the repository, two directories up.

```sh
cargo build --release -p researcher

# Harvest today's cs announcement from arXiv RSS with Atom API enrichment.
../../target/release/researcher --db data/researcher.db fetch --source rss

# Harvest the cs set for a date range (prefers OAI-PMH; falls back to the Atom
# API automatically if OAI-PMH is unreachable).
../../target/release/researcher --db data/researcher.db fetch \
    --from 2026-11-01 --until 2026-12-07

# Backfill directly over the Atom API (skipping OAI-PMH).
../../target/release/researcher --db data/researcher.db fetch --source atom \
    --from 2026-12-10 --until 2026-12-17

# New submissions per day by v1 date, for some categories. The default range
# ends at the latest day with 4 harvested and refreshed datestamp days after it.
../../target/release/researcher --db data/researcher.db stats \
    --category cs.DC --category cs.OS --category cs.PF \
    --category cs.DB --category cs.NI --daily
```

`--db` defaults to `researcher.db` in the current directory, or `$RESEARCHER_DB`,
or the database of the instance given with `--instance` (see Instances).

## How harvesting works

`fetch` supports three arXiv metadata modes — daily RSS with Atom API
enrichment (`--source rss`, or `source = "rss"` in an instance's
`config.toml`), date-range OAI-PMH harvesting with automatic Atom API fallback
(`--source auto` / default when `--source` and `source` are omitted; pass
`--source oai` or `--no-fallback` to disable Atom fallback), and direct Atom
API date-window backfill (`--source atom`, or `source = "atom"`) — as well as
pulling from another instance's `serve` (`--from <URL>` or `from = "<URL>"`).

### Daily RSS ingest with Atom API enrichment (`--source rss`)

`fetch --source rss` fetches `https://rss.arxiv.org/rss/<set>` for each
`--set` (default `cs`), deduplicates paper IDs across sets, and enriches them
in batches through arXiv's Atom API
(`https://export.arxiv.org/api/query?id_list=...&max_results=...`, default
`--atom-batch-size 75`, valid `1..=100`). Atom requests are paced by at least
`--delay-secs` (default `3`, enforced `>= 3` against live `export.arxiv.org`),
and retry waits on HTTP 429/503 are floored at that delay even when the server
sends `Retry-After: 0`.

RSS items supply the daily announcement list (`new`, `replace`, `cross`,
`replace-cross`), categories, and license URI (`<dc:rights>`), while Atom
enrichment adds exact v1 submission time (`<published>`), latest revision time
(`<updated>`), comments (`<arxiv:comment>`), and UTF-8 author names without
affiliations. If the Atom API fails or times out, `fetch --source rss` logs a
warning, stops issuing further Atom requests once the endpoint is unreachable,
persists the RSS metadata (giving `new` and `v1` `cross` items the feed's
`pubDate` as a fallback `submitted` timestamp so `match judge` still runs),
and exits 0. Existing non-null `license`, `submitted`, `comments`,
`latest_version`, and `latest_posted` columns are preserved on upsert via
`COALESCE` (and a fallback RSS `submitted` never overwrites an existing
non-null `submitted`), so a richer OAI-PMH row is never downgraded to `NULL`.

RSS set naming follows `rss.arxiv.org`: archive names (`cs`, `stat`, `math`,
`astro-ph`, ...), single categories (`cs.DC`), or `+`-joined specs
(`cs+stat`). OAI-PMH colon specs (`cs:cs:DC`, `physics:astro-ph`) are
translated to RSS syntax automatically. Note that `physics` on `rss.arxiv.org`
selects the `physics.*` archive only, not the full OAI-PMH physics group
(`astro-ph`, `cond-mat`, `quant-ph`, etc. are separate RSS archives).

Interaction with `harvests` and portal heatmaps: each RSS set fetch writes a
row in `harvests` for `(set, announce_day)` with `as_of` set to the feed's
`lastBuildDate` (or `NULL` with an error note if Atom enrichment degraded or
items were skipped), without ever downgrading an existing `DayState::Final`
OAI-PMH row. Because `as_of` is the announcement day itself (0 days after
`day`, less than `--refresh-days 3`), RSS-only days remain `Unrefreshed` in
`harvests`: a subsequent OAI-PMH backfill (`fetch --source oai`) knows to
refresh them (capturing deleted-record tombstones), and `portal.rs` /
`researcher serve` heatmaps report those days as `harvest pending` until
OAI-PMH finalizes them (while still plotting all papers, counts, and flags).

### OAI-PMH date-range harvesting and Atom API fallback (`--source auto`, `--source oai`, `--source atom`)

`fetch` (default, or `--source auto`) prefers arXiv's OAI-PMH endpoint
(`https://oaipmh.arxiv.org/oai`) in the `arXivRaw` format, one datestamp day per
request series, following resumption tokens to the end of each day. Both
OAI-PMH and Atom retry loops honour `Retry-After` (seconds or HTTP-date) on
HTTP 429/503 and floor retry waits at `--delay-secs` (default 3 s) so
`Retry-After: 0` or a past HTTP-date never fires an immediate unpaced retry.

When OAI-PMH `ListSets` or `ListRecords` aborts with `Unreachable` (for example
during an HTTP 429/503 outage), `fetch` automatically falls back to arXiv's
Atom API (`https://export.arxiv.org/api/query`) for the remaining unharvested
set-days (skipping days already `Final` in `harvests` and any days OAI-PMH
already completed in the same run). Pass `--source oai` or `--no-fallback` to
disable automatic fallback, or `--source atom` to backfill directly over the
Atom API without querying OAI-PMH.

Atom date-window backfill queries `submittedDate:[YYYYMMDD0000 TO YYYYMMDD2359]`
sorted ascending (`--delay-secs` enforced `>= 3` against live
`export.arxiv.org`), mapping top-level sets (`cs`, `stat`, `math`, ...) to
`cat:<set>.*`, single-category archives (`quant-ph`, `gr-qc`, ...) to
`cat:<set>`, OAI colon specs (`cs:cs:DC`, `physics:astro-ph`) to their Atom
category clauses, and `physics` to the union of the 13 physics archives. It
paginates until `start + returned >= opensearch:totalResults` and splits a day
into narrower minute sub-windows if `totalResults` exceeds the per-window cap
(10,000, below arXiv's 30,000 offset limit). Live captures
(`tests/fixtures/atom/README.md`) showed that `export.arxiv.org` rewrites
`lastUpdatedDate:[...]` to `submittedDate` server-side, so Atom date-window
backfills cover v1 submissions (including cross-lists) on each UTC day and do
not return revisions of older papers, `status="deleted"` tombstones, or
`<license>` elements. Existing non-null `license`, `submitted`, and `comments`
columns are preserved on upsert via `COALESCE`, and each completed set-day
records the feed's UTC `<updated>` timestamp in `harvests.as_of` so past days
at least `--refresh-days` old become `Final` for portal heatmaps and subsequent
incremental runs while recent days stay `Unrefreshed`.

A set with category sets under it is harvested as those category sets. arXiv
lists them in its `ListSets` answer: for `cs` (the default `--set`) they are
the 40 sets `cs:cs:AI` through `cs:cs:SY`. `fetch` requests each category's
day separately and stores the records as they arrive. A paper listed in
several categories arrives once per category, and the upsert by arXiv id
keeps one row. A set with no sets under it (`cs:cs:PF`, `physics:gr-qc`) is
harvested whole. For one day (2026-12-04) the 40 cs category sets together
held exactly the 1,481 identifiers of `set=cs`, in 2,260 records.

Cost: a cs day is about 40 requests, one per category, where requesting
`set=cs` whole takes 2 or 3. Before the first category request of a day on
which no category has records stored, `fetch` requests the first page of
`set=cs` for that day. If that page has records, they are stored and the
categories are requested as usual, so the day's first harvest takes 41
requests. If it answers `noRecordsMatch` (a weekend day, for example), the
day is recorded complete after that one request and no category is
requested. At the default 3 s delay, 40 requests took 142 s (about 3.5 s
each), so a day with records takes about 2.5 minutes and a first harvest of
60 days about 2.5 hours, less about 2.5 minutes for each day without
records.

A daily run with the default `--refresh-days` of 3 harvests again every day
less than 3 days old, plus the day that becomes final in that run: 4 days.
When all 4 have records that is about 160 requests (40 for each of the
three days harvested before, 41 for the new day) and about 10 minutes; each
of the 4 without records takes 1 request instead.

The `ListSets` answer is one more request. It is stored in the database and
requested again when it is more than 24 hours old and a day needs
harvesting. If that request fails, `fetch` logs a warning and uses the
stored answer however old it is; it fails only when none is stored, and
stops if the endpoint is unreachable.

Each attempted day gets a row in `harvests`; a day harvested as category
sets also gets one row per category in `harvest_subsets`. A category's day is
complete when the last page has arrived and every record on every page
parsed. Otherwise it is recorded as incomplete with the reason, and the next
`fetch` tries it again, however old it is. The set's day is complete only
when every category's day is, and is current as of the oldest of them. The
next `fetch` requests only the categories that are incomplete or not yet
refreshed. `--accept-skipped` records a day as complete despite records that
failed to parse. A failed day does not stop the run, and `fetch` then exits
non-zero. If the endpoint is still unreachable after retries, or answers 401,
403 or 404, or asks for a wait over 600 s, the run stops at that day.

Days harvested by 0.1.0, which requested `set=cs` whole, have only a
`harvests` row for `cs`. Those rows are read as before: a final day is not
harvested again, and `stats` counts it. A day of them that is incomplete or
not yet refreshed is harvested again as category sets, and its `cs` row is
then overwritten (its `attempts` count carries over) by one derived from the
categories. A day recorded complete from an empty first page of `set=cs`
is recorded without requesting any category; rows from earlier attempts at
its categories stay in `harvest_subsets` and take no part.

Paging is by offset. A past day's list only loses records, as revisions
move them to later days, so a page generated after an earlier page can miss
a record that shifted between them. A day whose later page was generated
more than 5 minutes after an earlier page is recorded as incomplete. Once a
day's list has stopped growing, a later page generated before an earlier
one can only repeat records. That a past day's list keeps its order and only
shrinks is inferred, not verified. A page holds 1,300 records. Whole, a cs
day is 1,500 to 3,200 records, and its pages were often generated hours
apart, so such days failed this check. From 2026-11-01 to 2026-12-09 the
largest cs category-day in the database was cs.LG with 979 records. The
database keeps only each paper's latest datestamp, so that is a lower bound
on what the endpoint returned for the day. A category-day over 1,300
records would span two pages and is checked the same way.

The CDN in front of the endpoint caches each URL, and the cache key includes
the parameter order. Every re-attempt of a day uses another of the 120 orders
of the first page's five query parameters, so its first page is fresh unless
another run, from this or another database, requested that order while it is
still cached. A later page cached from before then is older than the first
page and is accepted. The resumption-token request cycles through four forms
(parameter order, and the token as received or encoded again; two when the
token holds `& + =`, or when encoding it again changes nothing); a day whose
token pages are all cached from before D+3 stays unrefreshed until the CDN
drops them.

The CDN also caches `noRecordsMatch` answers for hours. A request for a day
made before its records exist would leave that URL answering empty after the
announcement, and a day was reported with no records for hours after its
announcement because `fetch` trusted the cached empty answer. When a first
page answers `noRecordsMatch` with a `responseDate` more than 15 minutes
before the request, `fetch` asks again in the next parameter order, at most 3
more times in the same run, each counting as an attempt. If all 4 answers are
cached, the day is recorded as empty as of the oldest of them, and is
harvested again while that is less than `--refresh-days` after the day. A
fresh empty answer, as on a weekend, takes one request. A local clock more
than 15 minutes fast makes every empty answer look cached, which costs 3
extra requests for each.

arXiv serves OAI-PMH through a CDN. Captured responses were up to 21 hours
old, and the Identify response was 25 days old. `fetch` records each day's
oldest OAI-PMH `responseDate` and harvests the day again until that is at
least `--refresh-days` (default 3) after the day. Without `--from`, `fetch`
starts early enough to include every stored day that is incomplete, not
yet refreshed, or recorded as not attempted by an aborted run. It reports days at least `--refresh-days` old for which the
endpoint still served an old cached response.

A backfill walks the datestamp days backwards, from `--until` to `--from`, one
day at a time, each day's `harvests` row written before the next day starts. A
run interrupted or stopped early therefore leaves the newest days done, which
are the ones the judge window uses. A run that aborts (the endpoint is
unreachable after retries, answers 401, 403 or 404, or asks for a wait over
600 s) records every set and day from `--from` to the day it stopped at
that has no row, so the next `fetch` without
`--from` reaches them. The day whose whole-set first page ended the run
keeps that error and its attempt count, so the next attempt takes another
parameter order of it. A process killed outright (a signal, a power
loss) records nothing for them: run it again with the same `--from`.

A record's datestamp is the day it last changed, so a harvest includes
revisions of old papers. `stats` counts by the v1 posting date instead. A
paper submitted on day D gets datestamp D+1 or later. Of the 3,597 cs papers
submitted 2026-11-02 to 2026-11-06 that still had only a v1, observed for at
least 31 days (harvest of 2026-12-07), 96.6% had datestamp D+4 or earlier and
98.4% D+7 or earlier; the longest observed lag was 33 days. A metadata change
without a new version also moves the datestamp, so part of that tail may be
later edits. `stats` therefore ends by default at the latest day D whose
datestamp days D+1 through D+4 are harvested and refreshed, and warns about
datestamp days from `--from` + 1 to `--until` + 4 that are not.

arXiv lists some categories under two names (cs.SY and eess.SY, cs.NA and
math.NA, cs.IT and math.IT, math.MP and math-ph, math.ST and stat.TH,
q-fin.EC and econ.GN). A paper listed under either name is stored under
both, so `stats` counts it under both.

`tests/fixtures/oai/README.md` lists what the captured responses showed and
what was not captured.

arXiv's OAI Identify response permits metadata harvesting through OAI-PMH and
says full-content harvesting is not permitted except by special arrangement.
`fetch` harvests metadata only; PDFs come from arXiv's bulk bucket (below).

## PDF mirror

`mirror` copies the PDFs of chosen categories from arXiv's public Google Cloud
Storage bucket, `gs://arxiv-dataset`, into a directory, normally an NFS share.
It reads the bucket anonymously over HTTPS and never fetches from arxiv.org.

```sh
# List the bucket folders that hold wanted papers (about 5 minutes and 3
# million objects the first time).
../../target/release/researcher --db data/researcher.db mirror index

# Wanted papers, their size in the bucket, and how many are mirrored.
../../target/release/researcher --db data/researcher.db mirror status

# Download what is missing, newest submissions first.
../../target/release/researcher --db data/researcher.db mirror fetch \
    --root /Volumes/arxiv --jobs 4
```

A paper is wanted when the database has it, not deleted, in one of the mirror
categories: cs.AI, cs.AR, cs.CL, cs.CR, cs.DB, cs.DC, cs.DS, cs.LG, cs.NI,
cs.OS and cs.PF by default, or those given with `--category`. The mirror
keeps the newest version the bucket has of each; a version stored earlier is
kept when a newer one arrives.

The bucket has one object per paper version, in the month folder of the
paper's id: `arxiv/arxiv/pdf/2611/2611.00001v1.pdf`, and for old-style ids
`arxiv/cs/pdf/0701/0701001v1.pdf` for `cs/0701001`. It is updated in batches
one to two weeks apart (`tests/fixtures/gcs/README.md`). `index` lists a month
folder whole the first time, and again once its listing is `--relist-days`
(default 6) old, until a listing has been made 60 days after the month ended.
After that, a paper in the month whose metadata names a version the listings
lack, posted no more than 45 days before the later of the month's and the
paper's last listing, has its own versions listed. A listing removes the
stored objects under its prefix that the bucket no longer has. `--all` lists
again every month folder that holds a wanted paper.

`fetch` stores each object at its name less the leading `arxiv/` under
`--root`, writing to a `.part.<pid>` file and renaming it once its length and
MD5 match the listing. When the bucket answers 404 or has another generation of
an object, `fetch` lists that paper's versions again and tries its newest
version once more. It refuses a root without a `.researcher-mirror` file,
checked at the start and before each new folder, so that an unmounted share,
which leaves an empty local directory or none, is not filled. It stops after
20 consecutive failed or missing downloads. `index` and `fetch` take a lock
on `<db>.mirror-lock`, so only one runs at a time on a database. A run that
crashed can leave a `.part.<pid>` file, which can be deleted. On macOS
`fetch` deletes the 4 KB `._<name>` file the NFS client writes beside each new
file and folder to hold the `com.apple.provenance` attribute.

### Text

`mirror extract` runs poppler's `pdftotext` (`brew install poppler`) on the
newest stored version of each mirrored paper, newest submissions first, and
writes its output to `<root>/text/<pdf path>.txt`, through a
`.part.<pid>` file that a crashed run can leave behind. A failed extraction
removes any earlier text for that PDF version.

```sh
../../target/release/researcher --db data/researcher.db mirror extract \
    --root /Volumes/arxiv
```

The file is pdftotext's UTF-8 output unchanged: reading order, one form feed
after each page, words broken across lines left hyphenated. Each PDF tried
gets a row in `texts`: `ok`, `empty` (fewer than 200 non-whitespace characters
per page, expected for a scan or for glyphs with no character map; the file is
still written) or `failed` (pdftotext exited non-zero or ran past
`--timeout-secs`, default 120; its stderr is kept, and no file is written).
Each PDF version is tried once; `--retry` tries the `empty` and `failed` ones
again, and a PDF that `fetch` stores again in a new GCS generation is
extracted again. A run whose first 20 results are all failures stops and exits
non-zero; PDFs that failed before do not count. `extract` takes its own lock,
`<db>.extract-lock`, so it can run beside a `fetch`. `mirror status` counts
the newest stored version of each paper, so its text counts add up to the
papers mirrored. `tests/fixtures/pdftotext/README.md` lists what pdftotext
produced on real papers.

The mirror tables are schema version 4, the text table version 5, the
judgements table version 6, the `digested` table version 7, and the judgements
`mechanism` column version 8, and `papers.seq` and the stream tables
version 9. Opening a version 3 to 8 database with this build migrates it in
place, after which an older build refuses to open it.

Upgrading to version 9 numbers every existing paper, under the database's
write lock: it took 14.8 s on a copy of the 1,076,102-paper database. A
command that writes meanwhile waits up to 30 s for the lock.

Upgrading to version 13 builds the abstract search index (`papers_fts`)
from every stored paper in one transaction under the write lock, and then
truncates the WAL it grew. On a synthetic corpus of 1,092,380 papers with
1.55 GB of titles and abstracts, in Python's sqlite3 3.46 on a desktop
x86 machine, the build took 550 s and the index took 777 MB (about half the
text); the WAL grew to 781 MB before it was truncated. The VM's real 1.09M
papers have about 1 GB of text, so expect several minutes and roughly 0.5 to
0.8 GB more, with the same again in the WAL while it runs. Commands that write
meanwhile fail after their 30 s wait, so migrate with every timer stopped.

Upgrading an instance that runs from the Debian package means backing the
database up with `VACUUM INTO`, checking the copy's integrity, and
installing the new package while no researcher unit is running
(`researcher-daily`, `researcher-post`, `researcher-feedback` and
`researcher-serve`). The first command the new binary runs migrates the
database, so run a cheap one, as `researcher`, before starting
`researcher-serve`:

```
sudo -u researcher /usr/bin/researcher --instance /var/lib/researcher \
    missing --from <day> --until <day>
```

This opens the database read-write, migrates it, reads the harvest log and
sends no request. Each migration is one-way: an older binary then refuses the
database. For any other instance, rebuild every binary that opens its
database at the same time.

The package restarts `researcher-serve` on upgrade if it is running, and
no other unit, so the timers' commands write through the new `serve` from
their next run (see "Writes through serve"). Until it is restarted, a write
the older `serve` cannot take goes directly, with one warning a run naming
`researcher-serve`. Run `fetch`,
`match judge`, `match digest`, `match post` and `match feedback` by hand as
the user `serve` runs as, since they write through its socket, which is
mode 0600. A `match judge` from an older release that is still running
holds `<db>.judge-lock` exclusive, so a new judge fails on the lock until
it ends. A judge started while `researcher-serve` is stopped waits 60 s
before it judges without claims, because a stopped `serve` leaves its socket
file; set `RESEARCHER_WRITES=direct` for a judge on such a host to skip the
wait.

`tests/fixtures/gcs/README.md` lists what the captured bucket responses showed.

## Research profiles

A profile is a TOML file describing the open problems of one project a
paper could help with, and the techniques it has built that a newer paper
could improve on (`[[implementations]]`, with the arXiv ids of the papers
each follows). Every `*.toml` in the profiles directory is a profile. The
directory is `--profiles <dir>`, else the instance's `config.toml` key
`profiles` (see Instances), else `profiles/` in the current directory.
This repository holds no real profiles: keep them in a repository of
their own and point the instance at its checkout, for example
`profiles = "profiles-repo/profiles"`. On a packaged instance,
`researcher-daily.service` pulls that checkout before each run (see Debian
package). `profiles/examples/` holds two made-up profiles that show the
format, and the tests use them:

```sh
../../target/release/researcher --profiles profiles/examples profile check
```

`docs/profile-brief.md` says how an agent drafts a profile from a project's
repositories.
`researcher profile check` validates every profile, or the files given.
A profile's optional `autobahn = "<project key>"` names the autobahn project
`match post` creates its flags in; a profile without it gets no tasks. It is
not part of the judge's prompt, so adding it does not re-judge anything.

## Matching

`match judge` asks a language model, for each paper and profile, whether the
paper would help the project. It sends one request per (paper, profile) to an
OpenAI-compatible chat completions API (llama-server, vLLM):
the profile's summary, problems, implementations, exclusions and criteria as
the system prompt, and the paper's title and abstract as the user message. A
JSON schema in the request limits the reply to, in this order: one sentence
naming what the paper builds or measures and the layer where its mechanism
acts, the names of the profile's problems and implementations it bears on,
one sentence of reason, and a verdict (`strong`, `weak` or `none`).
llama-server generates the fields in the schema's order, so the mechanism
sentence comes before the verdict; other servers have not been checked. All four are stored; the digest shows all but the
mechanism. The request turns off Qwen's reasoning block
(`chat_template_kwargs`). llama-server and vLLM accept that
key; a server that rejects unknown request fields answers 400 to every
request, and the run stops after 10 of them.

```sh
# Papers first posted in the last 7 days, against every profile.
../../target/release/researcher --db data/researcher.db match judge \
    --model qwen3.6-35b-a3b

# A date range, one profile, against a llama-server on port 4242.
../../target/release/researcher --db data/researcher.db match judge \
    --url http://127.0.0.1:4242/v1 --model qwen4-35b-a3b \
    --profile netstack --since 2026-11-01 --until 2026-12-01
```

By default a date range is judged whole: every paper against every profile,
whatever the paper's categories. With `profile_categories = true` in an
instance's `[judge]` table, `match judge` skips a (paper, profile) pair when
the paper is in none of the profile's `categories`, primary or cross-listed.
Use it on a machine that cannot keep up with every paper. A relevant paper
filed only under a category the profile leaves out is then missed; add the
category to the profile to judge it. The setting is not in the prompt, so
turning it on or off re-judges nothing, and after it is turned off the next run
over the same dates judges the pairs it skipped. The pairs of a `--labels` file
are all judged. Category names are compared exactly, including case. With the
setting on, a date-range run warns about each category of a profile that no
paper in the database has. The progress and papers pages of `serve` ignore the
setting: they show skipped pairs as not judged, and the progress page counts
them in the pairs and time left.

`--url` defaults to the inference gateway, `http://127.0.0.1:8090/v1`
(`$RESEARCHER_LLM_URL`); the gateway requires a token, so with that URL and
no token the run fails before its first request. `--model` is required
(`$RESEARCHER_LLM_MODEL`). The match commands read profiles from the
profiles directory: `--profiles <dir>`, else the instance's `profiles` key,
else `profiles/` in the current directory (see Research profiles).
Papers are read 500 at a time, newest submissions first, and each batch
is judged profile by profile, so consecutive requests share a system prompt
the server can keep cached. `--limit N` stops after N pairs. Pairs already
judged are skipped before the limit is counted, so a small limit may judge
only the first profile; with `--labels`, pairs are taken in file order. Each
verdict is stored in `judgements` under the model name and a hash of the
request without the model and paper (system prompt, reply schema,
user-message template, sampling settings). A pair already judged by the same
model with the same prompt is skipped, so a run can be repeated; another
model, or an edited profile (summary, problem, implementation, exclusion or
criteria text; keywords are not in the prompt), gets its own rows and leaves the
earlier ones in place. A request is retried on a network error, 5xx or 429; a
reply that does not parse, or that names something not in the profile,
counts as failed and is not stored. A failed pair is sent once more within
the run, as a single request: after a reply cut off at `max_tokens` with a
larger reply budget, and after a request that failed in transit (or kept
answering 5xx or 429 past its retries) unchanged. A run makes at most 5
such retries, fewer than the 10 consecutive failures that stop it, so a
systemic failure (the gateway down) still fails fast. A run stops after 10
consecutive failures and prints the last error. At the end it prints each
pair still failed, when there are at most 5, then a summary line with the
pairs attempted, judged and failed, which is the last line on success; on
failure the error follows it. It exits 0 when the failed pairs are at most
5 and at most 0.1% of the pairs attempted, and exits 1 above that, or when
every pair failed. A failed pair has no verdict, so a later run whose window
includes the paper tries it again; when the residue is tolerated, the run's
`runs` row is `ok`, with `done` equal to `total`, and does not show it.
Because of the share, a run of fewer than 1,000 pairs fails on any failed
pair. So after a green daily run, a second run that judges only a pair that
always fails is red; the packaged `researcher-daily-retry.timer` (20:00,
installed disabled) starts such a second run. `--jobs` (default 1) sets how
many requests are in flight. If `RESEARCHER_LLM_TOKEN` is set and not blank,
each request carries its trimmed value as `Authorization: Bearer <token>`,
which the inference gateway requires; otherwise an instance's
`[judge] token_file` supplies it. At the start the run logs how many pairs
it has to judge, and every 100 pairs it logs the pairs attempted (judged or
failed), that total, pairs per second, and the time left at that rate.

`match eval --labels FILE --model M` compares stored verdicts with labels,
one `<paper id> <profile> <yes|no>` per line (`#` starts a comment; a pair
may appear once; a profile with no file in the profiles directory is an
error; labels for a profile left out by `--profile` are skipped and
counted). Run
`match judge --labels FILE` first; it judges exactly the labelled pairs.
`match eval` counts only verdicts made with the current profiles, and prints
the verdicts of the papers labelled relevant and of those labelled not
relevant, then each relevant paper judged `none` and each irrelevant paper
judged `strong`. Such a file is written by hand, or by
`match labels --from-feedback` from the leads' answers.

Measured on 2026-12-08 with Qwen3.6-35B-A3B (Q4_K_M, llama-server on an M4
Max, one request at a time). A prototype script sending a near-identical
prompt (no name enum in the reply schema, `max_tokens` 400) with reasoning
off measured 0.8 to 5.6 s per request (about 1 s once the profile prefix was
cached) and 51 to 111 reply tokens over 41 requests. With reasoning on it
measured 6.9 to 38.6 s and 723 to 1,887 reply tokens, more than the 512
`match judge` allows. An earlier build of `match judge`, which judged paper
by paper, averaged 1.6 s per request over 20 pairs (4 papers by 5 profiles):
2.7 to 4.3 s for each profile's first request, 0.75 to 1.6 s after.

`match labels --from-feedback` writes answered pairs from `feedback` as a
labels file for `match eval` and `match judge --labels` (one `<paper id>
<profile> <yes|no>` line per pair, using each pair's latest answer that is not
`none`, ordered by profile then paper id). Answers for profiles without a
profile file are left out and named on stderr; an empty profiles directory is
an error. With `--out FILE` it creates the directory, refuses an existing file,
and prints the count on stderr; without it the lines go to stdout. No timer
runs it.

`match digest --model M --out FILE` writes a markdown digest of the pairs
the model flagged `strong` or `weak` that no earlier digest reported, then
records them in `digested`; without `--out` it prints the digest and
records nothing. It reports every stored verdict from the model,
whatever its profile or submission date. A pair is reported once as weak,
and again if a later verdict is strong. Only the model's most recent verdict
on a pair counts, so a pair judged weak and then, after a profile edit,
none is not reported. Papers with a strong verdict come first, each with
its pairs in this digest, the problems and implementations each verdict
names, and its reason; the other papers follow grouped by profile and by
the first problem or implementation named. The files are written first, and then
the pairs are recorded, in one request to `serve`, or in a transaction when no
`serve` listens or with `RESEARCHER_WRITES=direct`. If a file cannot be
written, or the pairs are refused, the files this run wrote are removed and
the pairs are left for the next digest. If `serve` may still record the pairs,
as after a request that timed out, the files are kept and the command fails. A
digest of more than 20,000 pairs fails before it writes a file, unless
`RESEARCHER_WRITES=direct` is set. An existing `--out` file is an error, and
nothing is recorded. `--by-profile` also writes each profile's flags to
`<dir>/<profile>/<name>`, where `<dir>` and `<name>` are `--out`'s directory
and file name, for the profiles with flags. An existing profile file, or a
profile name that is not a valid directory name, fails the run the same
way. With `--skip-empty`, a digest with no flags writes no file and records
nothing; without it, the file is written with no flags in it.

### Posting flags to autobahn

`match post` and `match feedback` need an instance whose `config.toml` has
an `[autobahn]` table (see Instances). They call autobahn's `/mcp` endpoint
at `<url>/mcp` with the token in `token_file`, and implement
`docs/design-feedback.md`.

`match post` runs under `<db>.post-lock` and `match feedback` under
`<db>.feedback-lock`, so each can run while the other does. When another run
holds the command's lock, it does nothing and exits 1, or with `--if-free`
exits 3 with one log line. Only a held lock exits 3: a lock file that cannot
be opened exits 1 with or without the flag. In the Debian package,
`researcher-post.timer` runs `match post --if-free --skip-old` every 2
minutes and `researcher-feedback.timer` runs `match feedback --if-free`
every hour (see Debian package). Since `match post` reads `judgements`, the
post timer posts a flag about 2 minutes after the judge stores it, digested
or not.

Both write through `serve` (see "Writes through serve"). `match post` starts
no pair, and no write but recording a created task's ref, once 3 minutes
have passed since it started; recording the ref has 180 s of retries of its
own. The run prints how many pairs it left for the next run, and exits 0 if
nothing failed. `match feedback` stops, and exits 1, once its writes have
taken 10 minutes, retries and waits included.

From the UTC date `[autobahn] post_from` on, `match post` creates one task
(or links to one, below) for each (paper, profile) pair that has no task
yet, whose profile has an
`autobahn` key, whose paper is not deleted, and whose judgement by the
model (`--model`, else `RESEARCHER_LLM_MODEL`, else `[judge] model`) under
the profile's current prompt hash is `strong` or `weak`. A pair reported in
a digest dated before `post_from` at that verdict or a stronger one is not
posted. A flag under an earlier prompt hash, after a profile edit or a
release that changes the hash, is not posted until the pair is judged under
the current one, and then only if it is still a flag. A flag from another
model is not posted; the summary line counts those pairs, and when some of
them were judged in the last 24 hours the run logs a warning naming the
models. `--dry-run` prints what a run would create, link, wait on, search for
and raise, and makes no call to autobahn and no change to `posted`. Like every
command that opens the database for writing, it creates the
`judgements_flags` index if it is missing.

The candidate query uses a partial index on `judgements`,
`judgements_flags`. There is no manual step: every command that opens the
database for writing creates the index when it is missing (`serve` opens it
read-only and does not). The build holds the write lock; it took 0.06 s on
the VM's database, well under the 30 s a judge's write waits. If the build
fails, the command logs a warning and carries on. While another process
holds a write transaction, the build first waits up to the 30 s busy
timeout, so a database without the index can delay a command by that much.
Without the index `match post` also logs a warning and scans `judgements` instead: on a copy
of the VM's database with 243,000 judgements, a run took about 2 s without
the index and 0.06 s with it.

To recover when the build keeps failing, fix the cause the warning names,
or run the statement by hand. The package does not depend on `sqlite3`, so
install it first if it is missing. Run it as the `researcher` user: run as
root, it can leave root-owned `-wal` and `-shm` files beside the database,
which the researcher units cannot open.

```sh
sudo -u researcher sqlite3 /var/lib/researcher/researcher.db \
  "CREATE INDEX IF NOT EXISTS judgements_flags ON judgements (model, profile, prompt, paper_id, verdict) WHERE verdict IN ('strong', 'weak')"
```

The task is created in state `backlog`, in the profile's project,
titled `research: <paper title>` (or `research: [<profile>] <paper title>` when
more than one profile in the plan posts to that project), labelled
`research-flag` and `research-<profile>`, priority 2 for a strong flag and 3
for a weak one. Its body is the arXiv link, the title, the abstract, the
question (naming ``(profile `<profile>`)`` when the project is shared by more
than one profile) and how to answer; it leaves out everything the judge wrote
(verdict, reason, mechanism sentence, matched problems). Each task is recorded
in `posted`. The row is
committed with `task_ref` NULL before `create_task`, and a row left with
`task_ref` NULL (a run that stopped in between, or a call whose result was
lost) is first looked for in the project: a task titled `research: ...`
whose body has the paper's arXiv link, not recorded for another pair, and
not labelled `research-<profile>` for another profile, where another
profile is one in the run's plan or one with a `posted` row, other than the
pair's own. It is
recorded with the verdict its `create_task` was sent with. So a pair is
posted at most once provided the lost task can still be found: a task that
was retitled, had its link edited out of the body, or was given another
profile's `research-<profile>` label before the search for it, 30 minutes or
more after the last attempt, is created again. A pair whose call fails is
tried again by a run 30 minutes or more after that attempt, not sooner, and
the command exits 1. A pair whose `posted` row cannot be written sends
nothing and leaves no row, so the next run takes it as a pair never
attempted. A row of kind `flag` with a NULL `task_ref` is searched for whatever
the pair's current verdict, and created again only if the pair is still a
flag as above; otherwise the row is kept and searched for again 30 minutes
later. A weak flag judged strong under the current prompt has its task
raised from priority 3 to 2, unless `match feedback` has recorded its
answer; a priority the lead set to 2 or lower is left alone. The raise waits
until 30 minutes after the task was created, found or last tried. A task
autobahn reports `not found` in a project the actor can see is not raised and
not tried again. An actor that autobahn holds gets its tasks created proposed, in backlog; their refs are
recorded the same way.

When two profiles post to one project and both flag a paper, the project
gets one task. Before creating a pair's task, `match post` looks for
another profile's `posted` row of kind `flag` for the paper with a task in
the project: its ref's key is the project, or its profile posts to the
project in the plan (so a renamed or merged key, whose refs come back
under the new key, still matches). The oldest is taken. A holder whose
profile moved from project X to K still matches by that profile, so
another profile's flag for K links to the holder's task in X: one task
stands for the paper, in X, and the log line names that task. If none of
these rows takes the link, other profiles' rows of the paper with a NULL
`task_ref` in the project are searched for as above, oldest first, and a
task found is recorded for that pair first, so a lost `create_task`
response or a run that stopped halfway does not give a second task. If
none is found, the pair is on its first attempt, and one of those rows was
tried less than 30 minutes ago, its `create_task` may have timed out here
and still commit there: the pair creates nothing, keeps its row with no
task ref, and is tried again 30 minutes later, when it may create. The
summary line counts such pairs as waiting, and `--dry-run` as `wait`. The
task found gets a progress note naming the second profile, and the pair's
row becomes kind `link:<profile>`, with no `task_ref`, its own verdict and
prompt hash. If the pair's flag is strong, the task was created weak and has
no answer recorded, the task is raised in the same run; a raise that fails is
retried like any other. A
declined, canceled or done task keeps the paper, and no task is created
for the second profile. A task autobahn reports `not found` (on the note,
or recorded as `missing` by `match feedback`) does not: the second
profile's pair gets a task of its own, and a linked row whose task is
later recorded `missing` is retried as a row with a NULL `task_ref`. The
summary line counts the links. The answer is recorded once, for the pair
whose row has the task; the linked pair has no `feedback` row, since the
question named the first profile. Pairs posted twice before links were
made keep both tasks.

A pair is old when the judgement it was posted for is more than 7 days old,
or is gone: for a row with a NULL `task_ref`, the pair's earliest judgement
under the prompt hash recorded in `posted`; for a raise, its strong
judgement under the current prompt. A call that fails for
an old pair does not make the command exit 1, unless autobahn is unreachable
(no connection, one closed with no response, a timeout, HTTP 5xx, 401, 404
or 429). Three consecutive pairs that fail because autobahn is unreachable
end the run, whatever their age, and it exits 1; the pairs it did not reach
are tried by the next run. A pair that completes resets the count. A pair
that only waits for another profile's task, and any other failure, a failed
database write included, leave it as it is.
`match feedback` stops after three such tasks in the same way. The run
prints one
warning with the number of old pairs left to retry or raise. With
`--skip-old` the run leaves them alone; a pair never attempted before is
attempted whatever its age.

A lead answers a flag by accepting it (relevant) or declining it (not
relevant), after a one-sentence progress note. `match feedback` reads every
posted task that has no answer recorded under its ref with `get_task`. A task
that is open and proposed is waiting and is read again next run. Otherwise
the newest `task_accepted` event, or `task_updated` event with `declined:
true`, is the answer (`relevant` or `not-relevant`, with or without the
`not-relevant` label), its actor is the source, and the reason is the newest
`progress` note by that actor at or before the event. A task that is done or
canceled with neither event is read the old way, so flags answered by label
keep their answers: the label as the answer (`none` with neither label or
both, or for a canceled task), the completion summary as the reason, and the
completing actor as the source. An answer is read once, at the first run
that sees it: a decline reversed by `accept_task` afterwards stays
`not-relevant` in `feedback`. To change a recorded answer, a lead revises
it: a progress note, then a label edit that swaps `relevant` and
`not-relevant` and adds `verdict-revised`. Each run searches the projects of
the recorded tasks for that label, reads each such task changed since its
answer, and replaces the row with the revised answer, the note as its
reason (`docs/design-feedback.md`, "Revising an answer"). The cost is one
search per project plus one read per revised task changed since its
answer, and, for a merged project, one read per recorded answer. The summary
counts them as `answers revised`. Flags filed before the new body keep the
old text, which asks for a label and a completion.
Deploy this reading on every instance before any lead declines a flag
there: the old reading recorded a canceled task as no answer for good. The
new body goes out only after that server's actor is held, because
`accept_task` refuses a flag that is not proposed.
autobahn answers `not found` for a task the token's
actor cannot see as well as for one that does not exist, so on `not found`
the task's project is checked with `search_tasks`. If the project can be
read, the task is absent from it (for example after autobahn's database was
restored) and is recorded as `none` with source `missing` and not read
again. If it cannot, and on any other error, the task is skipped, nothing
is recorded, and the command exits 1. A token for another actor, or a
`url` and `token_file` for another autobahn instance, is caught this way
unless that actor can see a project with the same key; then its tasks are
recorded `missing`. A task whose project is itself gone, for example after
a restore from before the project existed, fails on every run until its
`posted` row is removed by hand. `match feedback` needs `url` and
`token_file`, not `post_from`. A pair may have several answers, for example
a task's and one from a web form.

Deployment hazards:

- `Profile` rejects unknown keys, and a packaged instance pulls its
  profiles checkout before each daily run. A profile that carries
  `autobahn =` fails to load on a researcher release without this key, so
  add the key to profiles only once the instance runs a release that has
  `match post`.
- Opening the database with a binary that has schema v11 migrates it to
  v11. An earlier release refuses to open it ("database schema version 11
  is newer than this binary"), so once that has happened, rolling the
  package back to an earlier version leaves every command that opens the
  database failing.

## Daily run

On Linux, the Debian package's `researcher-daily.timer` starts `daily.sh`
every day at 14:00 UTC against the instance in `/var/lib/researcher`; see
Debian package. `scripts/install-daily.sh` and launchd, described below,
run it on a Mac.

`scripts/daily.sh` runs `fetch`, `match judge` and `match digest`, then, for an
instance with `[autobahn] post_from` set, `match feedback --if-free` and
`match post --if-free`. A feedback skipped because another run holds its
lock is left to that run. A skipped post is tried again every
`POST_RETRY_WAIT` seconds (default 30), 21 tries in all, the last about 10
minutes after the first; a post still skipped then is logged. Neither skip
makes the run fail. `POST_RETRY_WAIT` must be a whole number, or the run
exits 1 before the fetch. For non-stream runs, `daily.sh` defaults to
`fetch --source rss` (`FETCH_SOURCE=rss`, with optional space-separated `SETS`
passed as repeated `--set` flags) so daily announcements are ingested from
`rss.arxiv.org` with Atom enrichment without failing when OAI-PMH is down.
Set `FETCH_SOURCE=auto` (OAI-PMH with automatic Atom fallback),
`FETCH_SOURCE=oai`, or `FETCH_SOURCE=atom` to run a date-range harvest (`fetch
--source <mode> --from <60 days ago>`) instead; instances whose `config.toml`
sets `from = "<URL>"` continue to pull from that stream unchanged.

The RSS feed holds only the current announcement, so after an RSS fetch
`daily.sh` fills the days the feed no longer holds. It runs
`researcher missing --from <BACKFILL_DAYS days ago> --until <yesterday>`,
which reads only the database and prints each day on which a set has no
completed harvest: no row in `harvests`, or a last attempt that failed
(including an RSS fetch whose Atom enrichment failed). Each day it prints
is fetched with `fetch --source oai --from <day> --until <day>`, oldest
first. `BACKFILL_DAYS` defaults to 7; `BACKFILL_DAYS=0` turns the backfill
off.

The backfill uses OAI-PMH only, without the Atom fallback. Atom selects
papers by the day they were submitted, while the papers announced on a day
were submitted on earlier days, so an Atom fetch of a missed day would
store the wrong papers and record the day complete. When OAI-PMH is down
the day stays missing instead. The backfill stops at the first fetch that
fails and logs `== backfill of <day> failed; <day> is still missing` and
`== backfill stopped; not tried, still missing: <days>`. Each later run
tries those days again until they are older than `BACKFILL_DAYS`; after
that, fetch them by hand with `fetch --source oai --from <day> --until
<day>`. A failed backfill does not make the run fail, and the judge and the
digest run after it. A fetch also fails when a category is left
incomplete; one that finds OAI-PMH down ends after one request's retry
series: 6 tries, each with a 300 s timeout, and 5 waits of 10 to 50 s, or
up to 600 s when the server sends `Retry-After`. That is at most 80
minutes; a run of `503` answers without `Retry-After` takes about 2.5
minutes. Days fetched before the failure add about 2.5 minutes each for
`cs`. Requests that succeed only after retries are not limited: if most
requests need several tries, a day of `cs` (about 42 requests) can take
hours, and the judge waits for it.

A day with a completed harvest, final or not, is not listed. On a normal
day every recent day has a row, so `missing` lists nothing and the
backfill sends no request. A day fetched only from RSS therefore stays
`harvest pending` until a date-range fetch covers it. The daily timer runs
on weekends too, and an RSS feed with no items is recorded as a complete
day with no records, on the day of the feed's `pubDate` (else its
`lastBuildDate`, else the day of the run). For a listed weekday of
`cs`, the backfill sends a `ListSets` request (the stored answer is used
for 24 hours, and RSS runs do not refresh it, so it is usually stale), the
whole set's first page, and one request per category, about 42 requests.
A listed weekend day or holiday costs the `ListSets` request and the first
page, which has no records (up to 3 more if that empty answer is a cached
one more than 15 minutes old); the day is then complete and not listed
again.

With the backfill on, each `SETS` entry must be an OAI-PMH set spec: `cs`,
`econ`, `eess`, `math`, `physics`, `q-bio`, `q-fin` or `stat`, or one with
`:` under them, such as `cs:cs:DC` or `physics:quant-ph`. The RSS fetch
translates those to its own names (`cs.DC`, `quant-ph`). An RSS name such
as `cs.DC` or `quant-ph` makes `daily.sh` exit 1 before any command, since
OAI-PMH has no set by that name; with `BACKFILL_DAYS=0` it is accepted.
`physics` means the whole physics group to OAI-PMH but only the `physics.*`
archive to RSS.

The judge
takes papers first posted from 60 days ago, or from `START` if that is
later, through today, and skips pairs already judged. A run therefore
catches up after a host that was off for up to 60 days, and judges papers
whose datestamp arrives a week or more after submission. Of the cs papers
submitted 2026-11-01 to 2026-11-24 that still had only a v1, 244 of 14,480
(1.7%) had a datestamp 7 or more days after submission; the datestamp is the
record's last change, so some of those were first announced earlier.

The digest goes to `data/digest/<UTC date>.md`, and each profile's part of
it to `data/digest/<profile>/` under the same file name; a profile with no
flags gets no file. When that date already has a digest or a profile
digest, the name is `<UTC date>T<HHMMSS>Z.md` instead. The judge runs even
when the fetch fails, and the digest even when the judge fails; the script
exits 1 if any of the three failed. It judges with
`Qwen/Qwen4-35B-A3B/gguf/q4_k_m` (the model's name in the model registry) through the
inference gateway at `http://127.0.0.1:8090/v1`, two requests in
flight, and appends its output
to `data/daily/<UTC date>.log`. The binary, database, URL, model, number of
parallel requests, window, `START`, log directory, digest directory and
token file are environment settings at the top of the script; `START` is
unset by default, and the installed agent sets it. Run by hand without
`START`, the script judges all 60 days, about 535,000 pairs or 10 days, and
holds the judge lock for that long: shared when `serve` gives it claims, so
other judges with claims run beside it, and exclusive when it has none, so
every other judge fails. `fetch` fails at once if another `fetch` holds
`<db>.fetch-lock`, and `match judge` if another judge holds
`<db>.judge-lock` in a mode that excludes it (see "Judge claims and the
judge lock"). The script reads a bearer token from
`TOKEN_FILE` and exports it as `RESEARCHER_LLM_TOKEN`. When `URL` is the
gateway and `TOKEN_FILE` is unset, `TOKEN_FILE` defaults to
`~/.config/researcher/judge-token` if that file exists and
`RESEARCHER_LLM_TOKEN` is not exported. Another `URL` gets no token from the
default file; set `TOKEN_FILE` or `RESEARCHER_LLM_TOKEN` to send one. A
`TOKEN_FILE` that is set replaces `RESEARCHER_LLM_TOKEN`. If `URL` is the
gateway and there is neither a token file nor a `RESEARCHER_LLM_TOKEN`, the
script exits 1 before the fetch, with the message on stderr (under
launchd, in `data/daily/launchd.log`). The model name
is also the gateway's class, so `MODEL` must be a class the gateway serves,
as the default is, and one the token's classes in the gateway's
`tokens.toml` include.

At about 1.66 s per pair with two requests in flight (measured over the 3,965
pairs of 2026-11-27, with a second model server sharing the GPU), a day of
papers (about 686, by 13 profiles) takes about 4.1 h. With the default `START`,
the first run judges the papers from 7 days before the install day through the
day of the run, about 8 days or 33 h. The window grows by a day each day, up to
60 days. Editing a profile re-judges that profile's pairs in the window: about
2.5 h on the first run, up to about 19 h at 60 days. A change to the judge's
instructions re-judges every pair: about 33 h on the first run, up to about 10
days at 60 days. A new profile is judged over the whole window on the next run,
the same cost as editing one. These figures scale the 1.66 s measurement; the
time the mechanism sentence adds per reply has not been measured. While a judge
runs, the next day's judge runs beside it if both have claims from `serve`, and
judges last the pairs the first holds, skipping those the first writes; if
either has none, the next day's judge fails on the lock and the script exits 1.
A judge that is stopped loses only the verdicts it had not yet written (see
"Writes through serve"), and the next run judges those pairs.

```sh
# Run it every day at 06:00 local time (HOUR and MINUTE change the time).
scripts/install-daily.sh
# Stop running it.
scripts/install-daily.sh --uninstall
```

The installer writes a launchd agent, `local.researcher.daily`, to
`~/Library/LaunchAgents`. If the Mac is asleep at the scheduled time,
launchd runs the job when it wakes; if it is off, or no one is logged in,
that run is skipped. Reinstalling stops a run in progress. The agent runs
`daily.sh` with `START` set to the `START` given to
the installer, or else the one an installed agent already has, or else 7
days before the install day (UTC). `URL`, `TOKEN_FILE`, `MODEL` and `JOBS`
are passed to `daily.sh` the same way, given or kept from the installed
agent; when neither sets one, `daily.sh`'s default applies. Uninstalling
forgets these settings and prints them; pass them to the installer again to
keep them. A reinstall cannot drop a kept setting, so uninstall first to
return one to its default. Two exceptions keep the gateway's token away
from other servers: a reinstall that gives `URL` without `TOKEN_FILE`
drops the installed `TOKEN_FILE`, and an installed `TOKEN_FILE` that is
`~/.config/researcher/judge-token` is never kept, since `daily.sh`
uses that file for the gateway by default. Installing that file with a
`URL` other than the gateway is refused. Papers first
posted before `START` are not judged by the daily run;
`scripts/backfill.sh <date> <START>` judges them one day at a time and
writes a digest after each day (see Backfill).

## Backfill

`scripts/backfill.sh SINCE UNTIL` judges the papers first posted from
`SINCE` up to, not including, `UNTIL`, one posted-day at a time, newest day
first. For each day it runs `match judge --since DAY --until DAY+1`, then
`match digest --skip-empty`. A stop or a reboot leaves every finished day
judged and reported. A rerun over the same dates judges only the pairs with
no verdict from the same model and prompt, and writes no digest for a day
with nothing to report. Each day's judge holds the judge lock while it runs:
shared when `serve` gives it claims, so a daily run's judge with claims runs
beside it, and exclusive when it has none (see "Judge claims and the judge
lock"). The lock is released while each day's digest runs, so a judge
without claims that starts in that gap ends the walk.

Each day's digest goes to `data/digest/<UTC date>T<HHMMSS>Z-backfill-<DAY>.md`,
and each flagged profile's part to `data/digest/<profile>/` under the same
file name. Like the daily digest, it includes every flag no earlier digest
reported, from other runs and other dates, so a daily run's flags can land
in a backfill digest, and a day's digest can hold flags from days judged
earlier. A daily run names its digest `<UTC date>.md` unless a file of that
name exists; a backfill digest never has that name, so it does not push the
daily digest to the `T<HHMMSS>Z` name.

`STOP_AFTER` (seconds) is a budget for the whole walk, for a model server
that shuts down at a known time. When it runs out during a day, that day's
judge stops (the verdicts stored before the stop are kept), that day's digest
is still written, and no further day starts. A day whose judge or digest
fails does not end the walk: the walk goes on and the script exits 1 at the
end. A judge that fails because another judge run holds the lock in a mode
that excludes it ends the walk, after that day's digest, since the later
days would fail the same way while that run lasts.
Judge output reaches the log as it is produced.

Output of the whole walk is appended to one log, `data/backfill/<SINCE>.log`.
`URL`, `MODEL`, `JOBS` and `TOKEN_FILE` work as in `daily.sh`, so by default
the judge goes through the gateway with the token in
`~/.config/researcher/judge-token`. On an instance that posts flags as
tasks, run it with the `MODEL` in `/etc/researcher/daily.env` (empty there
means the instance's `[judge] model`): `match post` posts only that model's
flags, so a backfill judged with another model creates no tasks.

```sh
# One day, on another model server, stopping after an hour.
URL=http://gpu-host.example:8081/v1 JOBS=16 STOP_AFTER=3600 \
  scripts/backfill.sh 2026-11-26 2026-11-27
```

## Serving papers to other instances

`researcher serve` makes the papers table available to other researcher
instances, so they can pull metadata from this one instead of harvesting
arXiv themselves.

```sh
# Default address 127.0.0.1:8095; give a LAN address to serve other machines.
../../target/release/researcher --db data/researcher.db serve --listen 192.0.2.20:8095
```

The database must already be at this binary's schema version: `serve` does
not migrate it, so run another command on it (`fetch`, for example) after
upgrading the binary. Pages and `/stream` read it on read-only connections.
`serve` also opens one read-write connection, for the writes of the commands
a timer runs (see "Writes through serve" below), and the database is in WAL
mode, so `serve` needs write access to the database's directory. It has no
authentication; anyone who can reach the address can read the paper metadata
and, through the progress and papers pages, the verdicts, flags and task
refs. It runs until killed and logs one line per request.

Every insert or update of a `papers` row gives the row the next value of a
counter, stored in `papers.seq`, so `seq` orders rows by when this database
last wrote them. Triggers assign it, so every write path does: a harvested
record, a deletion, and a row applied from another instance's stream. When a
database is upgraded to schema version 9, its existing rows are numbered in
`id` order.

### Writes through serve

Unless started with `--read-only`, `serve` listens on a Unix socket at
`<db>.write.sock` beside the database (the path with symlinks resolved), with
mode 0600. The socket is not reachable from the LAN. Every command a timer runs
writes through it: `fetch` (OAI-PMH, RSS, Atom, a pull from another instance,
and the cursor `fetch --restart` forgets), `match judge` (its verdicts and its
`runs` row), `match digest` (the pairs it records), `match post` (its `posted`
rows), `match feedback` (the answers) and `run start` and `run finish`. `serve`
writes each request in one transaction on its one read-write connection, so the
writes of these commands do not contend with each other for the database's write
lock. Run them as the user `serve` runs as (`researcher` for the package): a
socket the user may not open fails the write. The design is
[docs/design-serve-writes.md](docs/design-serve-writes.md), which extends
[docs/design-write-api.md](docs/design-write-api.md).

`match judge` sends its verdicts in batches: 64 rows, or fewer once the oldest
has waited 5 seconds, and whatever is left when a slice of up to 512 claimed
pairs ends (without claims, a round of up to 500 papers, or a whole `--labels`
run). `serve` logs each batch's row count, the time it waited for the write
lock and the time it took. `fetch` sends a page's papers in requests of at most
1,000 papers or 1 MiB of JSON. A pull's cursor goes in the last of them, and a
day's harvest row after its last page (see "Pulling from another instance").

A write that `serve` answers busy, or that gets no reply within 60 s or a
closed connection, is retried with the same request id for up to 10 minutes;
then it fails. A `serve` that has already written a request answers its retry
without writing it again, unless it was restarted in between (see "Replays" in
the design). A failed verdict write ends the judge's run. `match post` and
`match feedback` have shorter limits of their own (see "Posting flags to
autobahn"). Once a `fetch` write has used up its 10 minutes, an OAI-PMH or Atom
fetch stops walking its days, sends each later write once, and fails. A write
goes on the command's own connection only when no `serve` listens (no socket
file, or nothing listening on it, as on a host with no `serve` or after one was
killed; logged once at info level) or the one listening cannot take it, because
it was built for another schema or protocol (logged once as a warning naming
`researcher-serve`). Each write tries `serve` again, and a write that goes
directly is still one transaction. Any other refusal fails the write. A command
that succeeds reports at its end how many writes (for a judge, verdicts) went
through `serve`, how many directly, and how many retries it made; `match
digest` does so only when it sent its pairs to `serve` or tried to. A judge
ended by a signal loses the verdicts it has not yet sent: at most 64, or 5
seconds of them, and while a write is being retried also up to two per worker
(`--jobs`) that wait behind it. The next run judges those pairs again.

`serve` refuses a write when the command's schema version, its own or the
database's differ, so a command and a `serve` from releases with different
schema versions do not share writes. The package restarts a running
`researcher-serve` on upgrade. A `serve` started on a database that has not
been migrated exits with "serve does not migrate", so the pages are down
and systemd restarts it every 5 s until something migrates the database;
its socket opens once it starts. Migrate before starting
`researcher-serve` (see "Upgrading").

`RESEARCHER_WRITES=direct` in the environment (for the package's units, in
`/etc/researcher/daily.env`; `backfill.sh` runs by hand and needs it in its
own environment) makes every command above write on its own connection and
never connect. The judge then writes each verdict as it arrives, takes no
claims and holds the judge lock exclusive; a `fetch` writes each page in one
transaction; and a digest of more than 20,000 pairs, which otherwise fails
before it writes a file, can be written. For the judge, `--writes` and
`RESEARCHER_JUDGE_WRITES` win over it.

#### Judge claims and the judge lock

Several `match judge` runs can judge one database at once, such as a
backfill beside the daily run, when the `serve` they write through hands
out claims. At its start a judge sends `serve` a request for no claims on
its claims connection, which it keeps open for the run. If
`serve` answers it, the judge takes claims; if no `serve` listens, or the
one listening cannot take claims (one from before claims, or a `serve` built
for another schema), it judges without them. A refused connect, as from the
socket file of a `serve` being restarted, is tried again for 60 s first. A
`serve` that answers busy or not at all is tried for up to 10 minutes, and
then the run fails.

With claims, the judge claims each (paper, profile, model, prompt) pair
before it asks the model, 512 pairs at a time, and releases a slice's pairs
once their verdicts are written. A pair another judge holds is set aside
and judged after the rest of the run, once it is free, or skipped if that
judge wrote it. The judge goes back over those pairs at most once a minute,
and updates its `runs` row each time so the runs page does not show it
abandoned. When their number has not fallen for an hour, it stops waiting:
the run ends with an error naming how many pairs it did not judge, and its
`runs` row is `failed`. `serve` keeps claims in memory, by connection, and
frees a connection's claims when it closes, so a judge that exits or is
killed frees its claims, and a `serve` restart frees every claim. If a
claims request fails twice, the judge judges that slice without claims,
logs one warning for the run, and tries claims again at its next slice.
Before the summary line, the judge reports the pairs it found held, the
pairs still held at the end, and the slices it judged without claims.

`match judge` holds `<db>.judge-lock` for its run: shared with claims,
exclusive without (`--writes direct`, `RESEARCHER_WRITES=direct`, no `serve`
listening, or a `serve` that cannot take claims). Judges with claims
therefore run at once, and a judge without claims runs alone. A judge
fails at its start with `another judge run is using this database` when
another judge holds the lock exclusive, or when it needs the lock exclusive
and another judge holds it. A `match judge` from before claims always holds
the lock exclusive.

Two judges can still judge one pair: a judge without claims for a slice
does not see the pairs other judges hold, and a `serve` restart frees
claims while their judges are still judging. The second verdict for a pair
(same model and prompt) keeps the first, through `serve` and directly.

Only one `serve` per database owns the socket: it holds `<db>.serve-lock`. A
second `serve` on the same database starts without a write socket and logs a
warning, as does a `serve` that cannot open the database read-write or bind
the socket.

### The stream

`GET /stream?after=<seq>&limit=<n>` returns the stream. `after` defaults to
0 and `limit` to 1000; a `limit` over 10,000 is reduced to 10,000. The body
is JSON lines (`application/x-ndjson`): one line per paper with `seq`
greater than `after`, in `seq` order, then an end line.

```json
{"paper":{"id":"2612.00001","datestamp":"2026-12-03","submitted":"2026-12-01T18:00:00Z","latest_version":"v1","latest_posted":"2026-12-01T18:00:00Z","primary_category":"cs.DC","title":"...","authors":"...","abstract":"...","comments":null,"license":null,"deleted":0,"harvested_at":"2026-12-04T06:01:12Z","seq":1043211,"categories":[{"category":"cs.DC","is_primary":1}]}}
{"end":{"last":1043211,"more":false,"head":1043211,"producer":"5f0c2a9e41b37d86a1c4e0f29b7d3e58"}}
```

A paper line carries every `papers` column and the paper's
`paper_categories` rows. `last` is the last `seq` sent, or `after` when the
page is empty; `more` says whether rows with a greater `seq` remain; `head`
is the producer's counter, the largest `seq` it has assigned; `producer` is
a random id the producer's database made when its schema was created or
upgraded to version 9. Ask
for the next page with `after=<last>`. A body that does not end with the end
line was cut off. A deleted paper appears as a row with `deleted` 1 and
whatever metadata the producer kept, as it is stored. A row changed several
times between two requests appears once, at its latest `seq`.

### Progress pages

`serve` also answers progress pages for a browser. Open
`http://127.0.0.1:8095/` on the machine running it:

```sh
# The instance's database, profiles, [judge] model and [autobahn] post_from.
researcher --instance /var/lib/researcher serve
# Or name them; --profiles is the profiles directory, such as a checkout of
# the profiles repository, and --model (or RESEARCHER_LLM_MODEL) picks whose
# verdicts count.
../../target/release/researcher --db data/researcher.db \
  --profiles profiles-repo/profiles \
  serve --model Qwen/Qwen4-35B-A3B/gguf/q4_k_m
```

- `/` (also `/days`) has, from the top:
  - the judge's activity, from `judgements.judged_at` of any model:
    verdicts stored in the last 10 minutes and the rate, the latest verdict
    and how long ago it was, and the pairs of the heatmaps' weeks not yet
    judged with the time left at that rate. Under it, the model, the number
    of profiles and the posting rule (below);
  - totals for the last 7 days, the last 30 days and all time: papers,
    flags (strong and weak) and how many of the flags have a task. The 7
    and 30 days are submission days (the UTC date of the v1 posting time)
    ending on `?until=YYYY-MM-DD` (default today). Their papers are those
    `match judge` would judge (not deleted, with a title and an abstract);
    the all-time papers are every row of `papers`, in any state, because
    counting only judgeable papers reads the whole table (1 to 2.7 s on a
    1.08M-paper database);
  - two calendar heatmaps, papers per day and flags per day, as SVG: one
    column per week, Sunday first, 5 levels scaled to the busiest day.
    They cover the last 26 weeks to `until` (`?weeks=N`, at most 156). Each
    square links to `/day/<date>`, and its tooltip gives the papers, the
    pairs judged of pairs expected (papers × profiles), the strong and
    weak flags and the harvest state of that day. The harvest is final
    when datestamp days D+1 to D+4 are complete and refreshed (by the
    default `--refresh-days`, 3) in every harvested set that covers the
    day, else pending with how many are (in the covering set with the
    fewest); "no harvest log" on an instance filled by pulls. A set covers
    day D when its log has a row for any of D+1 to D+4, and a set with no
    final day is left out, as `stats` leaves it out. So a set fetched once
    for the 20th to the 26th covers the 16th to the 25th. It holds the 16th
    to the 18th and the 23rd to the 25th at pending, because it lacks some
    of their D+1 to D+4. Under each heatmap are its total and its busiest
    day;
  - a table of every strong and weak flag, one row per (paper, profile):
    project (the profile's `autobahn` key, else the profile name), verdict,
    title (linked to arXiv), submission day, and task. The task is the
    `posted` task ref, linked to `<[autobahn] url>/t/<ref>` when the
    instance has an `[autobahn] url`; "awaiting" when `match post` would
    create a task for the flag (below); otherwise blank.
- The table sorts by a column with `?sort=project|verdict|title|submitted|task`
  and `&order=asc|desc`. Each column header links to that sort, and the
  current column's link reverses it. The default is submitted, newest
  first; ties go strong before weak, then the most matched problems and
  implementations, then the most recently judged. Ties in any other sort
  fall back to that order. Task refs sort by project prefix first, then
  by number within a prefix (`AB-9` before `AB-10`, and every `AB` ref
  before a `PK` ref), then flags awaiting a task, then the rest.
- The table filters with `?project=` (a project key or a profile name),
  `?verdict=strong|weak`, `?task=posted|awaiting|none` and `?q=`, a
  case-insensitive substring of the title; the form above the table sets
  them, and an empty value filters nothing. The filters change the table
  only, not the totals or the heatmaps. The page shows how many rows match
  and 200 at a time, with `?page=N`. Sort and page links keep every other
  parameter; a new sort or filter starts again at page 1. An unknown
  parameter, or a bad value of any of them, answers 400 saying why; so
  does a `project` that is no profile's key or name, and a name or value
  with a `%` not followed by exactly two ASCII hex digits or one that
  decodes to a NUL.
- A judgement row whose `matches` is not a JSON array of strings is left
  out of the page, the totals and the table. `/` and `/day/<date>` say
  "N flags left out: unreadable `matches`", and the log names the first
  such row; `/api/v1/overview` and `/api/v1/day/{date}` leave it out
  without saying so. The count on `/` covers every day and profile,
  whatever the filters.
- A flag awaits a task when `match post` would create one for it (see
  Posting flags to autobahn): its profile has an `autobahn` key, it has no
  task yet, and no digest dated before `[autobahn] post_from` reported the
  pair at its verdict or a stronger one. A `posted` row of kind `flag`
  with no task ref counts while its pair still meets these rules, however
  old it is; a row linked to another profile's task (kind `link:<profile>`)
  has no task ref of its own and does not, unless that task is recorded
  `missing`. Once a `flag` row is old (more than 7 days, see Posting flags
  to autobahn), the post
  timer, which runs with `--skip-old`, leaves it; a run without
  `--skip-old`, such as the daily run, still retries it. Before
  `post_from` no flag awaits a task. Without `post_from` (serve run without
  an instance that sets it), the page says posting is off.
- `/day/YYYY-MM-DD` lists every strong and weak flag of that day by
  profile, strong first, then the most matches, then the most recently
  judged. Each shows the title linked to arXiv, the profile, the matched
  names, the task ref if posted, and the judge's mechanism sentence (its
  reason, for verdicts stored before the mechanism was asked for).

Judged pairs, verdicts and flags count only verdicts from the model under
each profile's current prompt hash. Profiles are read on every request, so
after a profile edit its pairs show as not judged until the judge runs on
them again. The digest uses each pair's latest verdict from the model under
any prompt, so a day's digest can include pairs the page no longer counts as
flags. `match post` uses the current prompt, as the page does.

The pages reload every 30 seconds (a meta refresh), except `/` with a
filter, sort or page parameter, so a filtered view stays put. Without a
model, they answer 503 saying how to set one; without the profiles
directory, 500. A date outside the years 1000 to 9999, or one that is not
`YYYY-MM-DD`, answers 400. A panic while answering one request answers
that request with 500 and leaves the worker thread serving. `/stream`
works either way.

`/` on a copy of a development database (1.08M papers, 165k judgements, 451
flags under the current prompts, 17 profiles, with `[autobahn] post_from`
and `url` set) took 0.75 to 4.1 s over 20 requests, median 1.06 s, on a
host at load average 53 to 67; the fastest request seen was 0.33 s. In
sqlite3 on that copy, the papers per day of 26 weeks took 0.09 to 0.39 s
and the pairs judged per day 0.22 to 0.43 s. `/?weeks=156` took 2.2 to 6.4 s
under the same load, and `/day/<date>` 0.04 to 0.12 s. The awaiting
count runs `match post`'s candidate query once per profile with a project;
on a copy of the VM's database with 243,000 judgements, that query for 14
profiles took 4.6 to 7.6 ms with the `judgements_flags` index and 0.62 to
1.25 s without it, timed in sqlite3.

### Papers page

`/papers` lists the stored papers, newest submission first, 50 to a page. It
leaves out deleted papers and papers with no title. Each shows its title
(linked to arXiv; `serve` has no PDFs), authors, id, submission day,
categories, abstract, and the verdict of every profile: strong and weak ones
with the judge's mechanism sentence (its reason, for verdicts stored before
the mechanism was asked for), then the profiles whose verdict is none and
those not judged. Verdicts count as they do on the progress pages, and the
page needs a model and the profiles directory as they do. It does not reload
itself.

The form sets these parameters; an empty one filters nothing, and a paper
must pass all that are set:

- `?title=` and `?author=`: words that must each appear, in any order, also
  inside a longer word. At most 200 bytes each. Case is ignored for ASCII
  letters only. arXiv writes accents in author names as TeX (`F\'eraud`), so
  search for the part without one.
- `?category=`: a category the paper is in, primary or not, such as `cs.LG`.
  Case is ignored; `cs` alone matches nothing.
- `?since=` and `?until=`: the first and last submission day, both included.
- `?page=N`. The page does not give the number of matches, since counting
  them would read every paper.

An unknown parameter or a bad value answers 400.

A title or author search uses `LIKE` and reads papers from the newest until
it has a page, so it is slowest when few papers match. Measured on
2026-12-15 over HTTP, release build, on a copy of a database of 1,077,025
papers and 164,847 judgements, on an Apple M4 Max with a warm page cache;
medians of 10 requests:

| Request | Median |
| --- | --- |
| `/papers` | 0.002 s |
| `?title=learning` (many matches) | 0.002 s |
| `?title=` a word in no title | 0.70 s |
| `?author=` a word in no author list | 0.71 s |
| `?title=` a word in no title, `&since=2026-11-01` | 0.015 s |
| `?category=cs.LG` | 0.87 s |
| `?page=20000` | 0.96 s |

Four no-match title searches at once took 1.38 s each. A cold page cache was
not measured.

### JSON API (`/api/v1/*`)

`serve` also exposes a read-only versioned JSON API (`Content-Type:
application/json; charset=utf-8`, every response carrying `"api_version": 1`)
sharing the same query, filter, and sort layer as the HTML pages
(`docs/research-portal.md` Sections 2.1–2.4). autobahn-server's `/research`
pages read it: set `AUTOBAHN_RESEARCHER_URL` there to this server's address
(the repository README, "Research pages"). The API has no login, so let only
the hosts that need it reach the listen address.

- `GET /api/v1/health`: always `200 OK` (reporting `version`, `schema_version`,
  `model`, `profiles_count`, `profiles_error`, `posting_enabled`, `post_from`,
  and `capabilities: ["overview", "day", "papers", "runs", "paper_detail",
  "digest", "feedback", "paper_search", "paper_text"]`), even when no model
  is set or the profiles directory has an error.
- `GET /api/v1/overview`: structured progress data (profiles with nullable
  `project`, posting state, recent judge activity, 7d/30d/all-time totals,
  per-day heatmap rows, and sortable/filterable/paginated flags with latest
  `feedback`). Accepts `weeks`, `until`, `sort`, `order`, `project`, `verdict`,
  `task`, `q` (max 200 bytes), `page`, `page_size` (`1..=200`), and
  `exclude_projects`.
- `GET /api/v1/day/<YYYY-MM-DD>`: day summary, activity, and flags grouped by
  profile (with `task_status` and `feedback`). Accepts `exclude_projects`.
- `GET /api/v1/papers`: stored papers newest first with flagged verdicts
  (including batched `posted.task_ref`), `none_profiles`, and
  `unjudged_profiles`. Accepts `title`, `author`, `category`, `since`, `until`,
  `page`, `page_size` (`1..=100`), `include_categories` (`true|false`), and
  `exclude_projects`.
- `GET /api/v1/runs`: active and last `judge` and `daily` runs, recent runs
  (accepting `limit` `1..=100` default `20`, and optional `kind`
  `judge|daily|mirror`), and a fast SQLite aggregate `mirror` summary over
  `pdfs`, `texts`, and the latest `kind = 'mirror'` row in `runs` (returning
  `mirror: null` when `pdfs` and `gcs_objects` are empty; never calling
  `mirror::wanted`). Unfinished `running` rows whose `updated_at` exceeds the
  staleness threshold (30 minutes for `judge`, 6 hours for `daily`/`mirror`)
  are reported as `abandoned` rather than `current`, and URL userinfo is
  stripped on both write and read. Rows are recorded automatically by `match
  judge`, `mirror index`, `mirror fetch`, and `daily.sh` (via `researcher run
  start|finish`).
- `GET /api/v1/papers/<id>`, `GET /api/v1/digest`, and `GET /api/v1/feedback`:
  paper detail (supporting old-style `cs/0701001` IDs), digested/pending flags,
  and per-profile precision/feedback summaries.

- `GET /api/v1/papers/search?q=<words>`: full-text search of titles and
  abstracts (`papers_fts`, FTS5, bm25 with the title weighted 2 to 1,
  English stemming). `q` is free text: it is split on punctuation, stopwords
  are dropped and every word is quoted, so FTS5 syntax in it is searched as
  words and never errors. Each hit has every word (`"matched": "all"`);
  when no paper has them all, the hits have any of them (`"any"`). Accepts
  `k` (`1..=100`, default 10), `category` (primary or cross-list, case
  ignored), `since` and `until` (`YYYY-MM-DD` of the v1 submission,
  inclusive). Each hit has `id`, `title`, `snippet` (abstract text around
  the matches, each match between `**`), `categories` (primary first),
  `submitted`, `link` (arxiv.org abs page) and `score`. Deleted papers are
  left out.
- `GET /api/v1/papers/<id>/text`: the paper's text by page (`pages`, split
  at the form feeds pdftotext writes), with the PDF `version`, `status`
  (`ok`, or `empty` for a PDF with little text layer), `source` (`stored`
  or `extracted`) and `extractor`. A paper with no extraction yet has the
  newest PDF version its bucket listing has (listing the paper first when
  `gcs_objects` has none) downloaded into the mirror root
  (`serve --mirror`, or `RESEARCHER_MIRROR`; the root needs its
  `.researcher-mirror` file), extracted, and recorded in `pdfs` and `texts`
  as `mirror fetch` and `mirror extract` record them. Only that paper is
  fetched, one at a time (a second meanwhile is `503 busy`), and PDFs over
  `--text-max-size-mb` (default 50) are not. Errors: `404 not_found` (not
  a stored paper, or deleted), `404 not_in_bucket`, `422 too_large`,
  `422 extraction_failed` (pdftotext's stderr in the message; recorded,
  so not tried again by later requests), `502 bucket_error`, and
  `503 no_mirror`, `read_only` (with `--read-only` only stored texts are
  served), `no_extractor` or `text_missing` (the text file is not under the
  root: is the share mounted?). The package's `researcher-serve.service`
  reads `RESEARCHER_MIRROR` from `/etc/researcher/mirror.env` and may write
  under `/srv/arxiv`. Anyone who reaches the listen address can make
  `serve` fetch papers this way, as anyone can read the API.
- autobahn-server's `search_papers` and `get_paper` MCP tools proxy these
  two routes (the repository README, "Research pages").

Non-2xx `/api/v1/*` responses return `{ "api_version": 1, "error": { "code",
"message" } }` (`400 bad_request`, `404 not_found` vs `unknown_route`,
`405 method_not_allowed`, `503 no_model` or `busy` with `Retry-After: 1`,
`504 timeout`, `500 internal`). `serve` runs 8 worker threads and caps
concurrent heavy portal/API queries at 4 so `/stream` and `/api/v1/health`
remain responsive; heavy queries enforce SQLite `progress_handler` deadlines
(`9 s` for overview/papers, `4.5 s` for day/paper detail/runs/digest/feedback)
and a `5 s` `busy_timeout`, both unconditionally cleared and restored to `30 s`
after each request or panic.

## Pulling from another instance

`fetch --from <URL>`, with the base URL of a `serve`, pulls its stream
instead of harvesting arXiv. An instance whose `config.toml` sets `from` does
the same on a plain `fetch`.

```sh
../../target/release/researcher --db work.db fetch --from http://producer.example:8095
```

It requests pages of 10,000 rows (`--page-size`) after the cursor it stored for
that URL, 0 the first time, until the end line says no more rows remain. A page
is written in parts of at most 1,000 papers or 1 MiB of JSON, each in its own
transaction, and the new cursor is written with the last part; with
`RESEARCHER_WRITES=direct` a page is one transaction. Each paper replaces the
stored row of its id, its categories replace the stored ones, and deletions
carry over. A page whose end line is missing is not applied. An interrupted pull
resumes after the last page whose cursor was stored, without gaps. Papers of the
page it stopped in may be stored with the cursor before them; the next pull
writes them again. A pull with nothing new writes nothing. The consumer's
`papers` and `paper_categories` rows equal the producer's in every column but
`seq`: the consumer numbers rows by its own writes, so it could serve a stream
in turn. The cursor is kept per URL in the `stream_cursors` table, so a new URL
for the same producer starts again from 0; applying the same rows again is
harmless. The harvest options (`--set`, `--until`, a date `--from`, ...) do not
apply to a pull, and a date `--from` or `--until` with a stream source is an
error. A pull fills only `papers` and `paper_categories`; `stats` needs the
harvest log, which a pull does not copy, so run it on the producer. Takes the
same `<db>.fetch-lock` as a harvest.

The cursor is stored with the producer's id. A pull fails, and applies
nothing, if the producer's id has changed (its database was created again)
or its `head` is behind the cursor (its database went back to an earlier
copy). Either way the rows it changes next would get `seq` values the
cursor has already passed, and would never be pulled. `fetch --restart`
forgets the cursor and pulls every row from 0. Rows the consumer holds that
the producer no longer has are kept; for an exact copy, start a new consumer
database. A restored copy keeps its id, so if the producer writes past the
consumer's cursor before the consumer next pulls, neither check fires. After
restoring a producer's database from a backup, give it a new id so its
consumers fail and are restarted:

```sh
sqlite3 data/researcher.db "UPDATE papers_seq SET producer = lower(hex(randomblob(16)))"
```

A full pull of 1.08 million synthetic papers (about 1,350 bytes of title,
authors and abstract each, one to three categories) from a `serve` on the
same Mac took 124 s in one run and moved 1.95 GB in 108 pages. Reading the
same pages with curl took 29 s, so most of the time is the consumer parsing
and writing its database. Over a gigabit LAN, 1.95 GB adds about 16 s of
transfer. A second pull with nothing new took 0.5 s. Later pulls move only
the rows changed since.

## Instances

An instance is a directory holding one researcher's settings and data: its
`config.toml`, database, profiles, digests and logs. `--instance <dir>`, or
`RESEARCHER_INSTANCE`, selects one. Without it, the database is `researcher.db` (or `--db`, or
`$RESEARCHER_DB`) and profiles are read from `profiles/`, both relative to
the current directory, and the scripts use `data/`. In `crates/researcher/` that
`profiles/` has no profiles of its own (only `profiles/examples/`, which is
not read), so a judge run there needs `--profiles` or an instance.

`<dir>/config.toml` must exist; every key in it is optional, and an unknown
key is an error. Relative paths are relative to the instance directory.

```toml
db = "researcher.db"   # the defaults
profiles = "profiles"
digest = "digest"
logs = "logs"

# Where fetch gets papers: omitted, or source = "oai", harvests arXiv over
# OAI-PMH (with automatic Atom fallback unless --no-fallback or --source oai
# is passed); source = "rss" ingests daily RSS announcements with Atom API
# enrichment; source = "atom" backfills date windows directly over the Atom
# API; from = "<URL>" pulls another instance's stream instead.
from = "http://producer.example:8095"

[judge]
url = "http://127.0.0.1:8090/v1"
model = "Qwen/Qwen4-35B-A3B/gguf/q4_k_m"
token_file = "judge-token"    # sent as the bearer token
profile_categories = true     # judge only papers in a profile's categories;
                              # default false: every paper, every profile

[autobahn]                    # match post and match feedback
url = "https://autobahn.example"   # requests go to <url>/mcp
token_file = "autobahn-token"      # this instance's autobahn token
post_from = "2026-12-15"      # first UTC date to post flags; unset, nothing
                              # is posted and daily.sh skips both commands
```

A flag or environment variable overrides `config.toml`: `--db` or
`RESEARCHER_DB`, `--profiles`, `--digest-dir`, `--log-dir`, `--url` or
`RESEARCHER_LLM_URL`, `--model` or `RESEARCHER_LLM_MODEL`, a URL given to
`fetch --from`, and `RESEARCHER_LLM_TOKEN` over `token_file`. An exported
`RESEARCHER_DB` therefore wins over the instance's database. The binary
does not choose file names in the digest or log directory; the scripts do.
`researcher --instance <dir> instance get <db|profiles|digest|logs|source|post-from>`
prints a resolved setting (`post-from` prints an empty line when it is not
set), and the scripts use it to find those
directories. A path from `config.toml` or an instance default is printed
absolute; one given by a flag or environment variable is printed as given.

`scripts/daily.sh` and `scripts/backfill.sh` take `INSTANCE`. With it, every
command gets `--instance`; the database, profiles, judge URL, model and token
file come from `config.toml`; digests go to the instance's digest directory
and logs to `<logs>/daily` or `<logs>/backfill`. If `config.toml` sets
`from`, the daily fetch pulls from it. If it sets `[autobahn] post_from`,
`daily.sh` runs `match feedback` and then `match post` after the digest (see
Daily run). `DB`, `URL`, `MODEL`, `TOKEN_FILE`,
`LOG_DIR` and `DIGEST_DIR` still override when set. With an instance,
`TOKEN_FILE` has no default and the scripts do not check for a token, so
`config.toml`'s `token_file` is used; a judge against the gateway with no
token at all fails at the judge step, after the fetch.
`scripts/install-daily.sh`
takes `LABEL` (default `local.researcher.daily`) and `INSTANCE`, so agents
for two instances can be installed side by side at different times.

### Setting up a second instance

This sets up a second instance, for example one on a laptop that judges
papers against a different set of projects, which pulls paper metadata from
the instance that harvests arXiv. Keep the instance directory outside this
repository, so that its profiles, verdicts and digests are never committed
here; data only flows from the producer to it.

1. On the producer, run `serve` on an address the second machine can reach
   (see above).
2. Create the instance directory with its profiles and `config.toml`:

   ```sh
   mkdir -p ~/research-work/profiles
   # Write ~/research-work/profiles/<project>.toml for each project;
   # `researcher --instance ~/research-work profile check` validates them.
   cat > ~/research-work/config.toml <<'TOML'
   from = "http://producer.example:8095"

   [judge]
   url = "http://gateway.example/v1"
   model = "Qwen/Qwen4-35B-A3B/gguf/q4_k_m"
   token_file = "judge-token"

   [autobahn]
   url = "https://tracker.example"
   token_file = "autobahn-token"
   TOML
   ```

   Put the judge's bearer token in `~/research-work/judge-token` and this
   instance's autobahn token in `~/research-work/autobahn-token`. Nothing is
   posted until `[autobahn] post_from` is set.
3. Pull once by hand; the first pull copies every paper:

   ```sh
   ../../target/release/researcher --instance ~/research-work fetch
   ```

4. Install its daily job under its own label, at a time after the
   producer's daily run has fetched, so it pulls that day's papers:

   ```sh
   LABEL=local.researcher.work INSTANCE=~/research-work HOUR=8 MINUTE=0 \
       scripts/install-daily.sh
   ```

   Its digests go to `~/research-work/digest/` and its logs to
   `~/research-work/logs/daily/`. `LABEL=local.researcher.work
   scripts/install-daily.sh --uninstall` removes it.

## Debian package

`cargo deb` builds `researcher_<version>-1_<arch>.deb` on Linux, and
`.rack-release.sh` builds it into `dist/` (see Releasing). It
installs:

- `/usr/bin/researcher`;
- `daily.sh`, `backfill.sh`, `mirror.sh`, `post.sh`, `pull-profiles.sh` and
  `lib.sh` in
  `/usr/share/researcher/scripts`,
  with a file `/usr/share/researcher/packaged` that marks this copy. There,
  `RESEARCHER` defaults to `/usr/bin/researcher` instead of
  `../../target/release/researcher`, and the scripts exit 1 unless
  `INSTANCE` is set (the `data/` defaults of `daily.sh` and `backfill.sh`
  would be under `/usr/share/researcher`);
- `researcher-daily.service`, `researcher-daily.timer`,
  `researcher-daily-retry.timer`, `researcher-mirror.service`,
  `researcher-mirror.timer`, `researcher-post.service`,
  `researcher-post.timer`, `researcher-feedback.service`,
  `researcher-feedback.timer` and `researcher-serve.service` in
  `/usr/lib/systemd/system`.

`postinst` creates the system user and group `researcher` if they do not
exist, and leaves an existing user as it is. It creates
`/var/lib/researcher` if it is missing. On a first install (no version of
the package configured before, including after a purge), an existing
`/var/lib/researcher` gets owner and group `researcher`. Upgrades, and a
reinstall after `dpkg -r`, leave it alone, and nothing under it is changed.
It also creates `/etc/researcher`. The package never enables or starts the
units, on install or upgrade, and restarts only `researcher-serve`, on
upgrade and only if it is running; removing it stops them.

`researcher-daily.service` is a oneshot that runs `daily.sh` as
`researcher` with `INSTANCE=/var/lib/researcher` and
`HOME=/var/lib/researcher`, so git reads its configuration from the
instance directory. ssh takes `~` from the passwd entry, not from `HOME`.
`postinst` sets that to `/var/lib/researcher` when it creates the user, so
a deploy key goes in `/var/lib/researcher/.ssh`. On a host whose passwd
home is elsewhere, set the checkout's `core.sshCommand` to name the key and
`UserKnownHostsFile` under `/var/lib/researcher`; `ProtectHome=yes` hides
`/home`. Before the run it runs `pull-profiles.sh`, stopped after 10
minutes: that runs `git pull --ff-only` in the git checkout holding the
instance's profiles directory (`researcher instance get profiles`), and
does nothing when that directory is not in a git checkout. If the pull
fails, git's error is in the journal and the run goes on with the profiles
the checkout has.
`/etc/researcher/daily.env`, if present, sets `daily.sh`'s variables
(`START`, `JOBS`, `WINDOW_DAYS`, ...); the package does not ship it. The
unit mounts `/var/lib/researcher` before it starts, when fstab or a mount
unit names it, and the start fails if it cannot be mounted. It runs with
`ProtectSystem=strict`, writing only `/var/lib/researcher`.

A digest directory outside the instance directory, such as one on a
network share, needs a drop-in that lets the unit write it and, when it is
a mount, requires it. `match digest` creates its directory, so a run with
the share unmounted would write the digest under the empty mount point and
record its flags as reported; with `RequiresMountsFor` the start fails
instead, after the mount unit's timeout.

```ini
# /etc/systemd/system/researcher-daily.service.d/digest.conf
[Unit]
RequiresMountsFor=/mnt/share

[Service]
ReadWritePaths=/mnt/share
```

Run `systemctl daemon-reload` after adding it. `TimeoutStartSec=23h` stops
a run 23 h after it starts, for example one blocked on a hard-mounted NFS
share, so a run started at
14:00 is stopped before the next day's start. A run started later (the
retry timer, a catch-up at boot, a manual start) that is still going at
14:00 makes that start do nothing. Verdicts stored before the stop are kept,
and the next run's digest reports the flags this one did not. A judge
backlog longer than 23 h is therefore stopped each day before its digest;
set `START` in `daily.env` so the first run's judge window is short (the
fetch still covers `WINDOW_DAYS`).

`researcher-daily.timer` starts the service every day at 14:00 UTC, and,
with `Persistent=true`, at boot if that time passed while the machine was
off. `researcher-daily-retry.timer` starts it again at 20:00 UTC, to judge
pairs left pending when the judge's server was unreachable; the judge skips
pairs already judged, but the retry writes a second digest that day, named
`<date>T<HHMMSS>Z.md` for the UTC time its digest step started, even when it
has no new flags. The retry timer is enabled separately. A start while a
run is in progress does nothing.

A packaged instance's `config.toml` might read:

```toml
# /var/lib/researcher/config.toml
profiles = "profiles-repo/profiles"   # a checkout of the profiles repository
digest = "/mnt/share/digest"          # with the drop-in above

[judge]
url = "https://gateway.example:7420/v1"
model = "Qwen/Qwen4-35B-A3B/gguf/q4_k_m"
token_file = "judge-token"            # mode 0600, owned by researcher

[autobahn]
url = "http://127.0.0.1:7400"
token_file = "autobahn-token"
post_from = "2026-11-27"
```

The profiles checkout is cloned as `researcher` (git refuses a repository
owned by another user), with a deploy key in `/var/lib/researcher/.ssh`
and the git host's key in `/var/lib/researcher/.ssh/known_hosts`: the
service has no terminal to accept it.

`researcher-post.service` and `researcher-feedback.service` are oneshots
that run `post.sh post` and `post.sh feedback` as `researcher`, with the
daily service's `INSTANCE`, `HOME`, `daily.env` and sandbox. `post.sh` exits
0 without running anything while `[autobahn] post_from` is unset, so an
instance that does not post does not fail. Otherwise it runs `match post
--if-free --skip-old` (with `--model "$MODEL"` when `daily.env` sets
`MODEL`) or `match feedback --if-free`, and its exit status is
the unit's; `SuccessExitStatus=3` makes a run skipped on a held lock a
success. Neither unit pulls the profiles, and neither writes the digest
directory, so both run while a digest share is unavailable. An exception is while a digest holds the
database's write lock across a blocked write to the share: their writes
then fail and are tried again after it. `researcher-post.timer` starts the
post service every 2 minutes and `researcher-feedback.timer` the feedback
service every hour, on the hour. `TimeoutStartSec` stops a hung post run
after 10 minutes and a feedback run after 30. The package installs both
timers disabled. On an instance that already posts, install the release,
run `match post` once by hand and then enable them. On a new instance, enable them after its first
judge run.

```sh
sudo -u researcher /usr/bin/researcher --instance /var/lib/researcher match post
sudo systemctl enable --now researcher-post.timer researcher-feedback.timer
journalctl -u researcher-post.service -u researcher-feedback.service
```

`researcher-mirror.service` runs `mirror.sh` as `researcher`: `mirror index`,
then `mirror fetch --root "$RESEARCHER_MIRROR" --jobs 2`, appending to
`/var/lib/researcher/logs/mirror/<UTC date>.log` (the instance's log
directory) and exiting 1 if either failed. `mirror` opens the database
directly, so it runs where the database lives. `/etc/researcher/mirror.env`,
which the package does not ship, must set `RESEARCHER_MIRROR` to the mirror
root, for example `RESEARCHER_MIRROR=/srv/arxiv`; it may set `FETCH_JOBS`.
Without the root, or without a `.researcher-mirror` file in it (an unmounted
share), the script exits 1 before any command and names what is missing.
The unit can write only `/var/lib/researcher` and `/srv/arxiv`; another root
needs a drop-in that adds it to `ReadWritePaths`. Downloads run 2 at a time on
purpose: the root is a dataset on a ZFS pool whose write bursts stall the
VM's own SQLite (`docs/journal/2026-12-19-vm-disk-write-stalls.md`). A run
that stored 25.3 GB at about 19 MB/s with `--jobs 2` produced 4 slow
statements. `researcher-mirror.timer` starts it daily at 06:00 UTC, away from
the 14:00 daily run, and is installed disabled. `mirror extract` is not part
of it.

```sh
echo RESEARCHER_MIRROR=/srv/arxiv | sudo tee /etc/researcher/mirror.env
sudo systemctl enable --now researcher-mirror.timer
journalctl -u researcher-mirror.service
```

`researcher-serve.service` runs `researcher serve` on the instance as
`researcher`, on the address in `/etc/researcher/serve.env`, which the
package does not ship:

```sh
# /etc/researcher/serve.env: the host's LAN address
LISTEN=192.0.2.10:7440
```

Without the file or `LISTEN` the start fails with a message in the journal,
and systemd retries every 5 s (`Restart=on-failure`). The package installs
the unit disabled, and it stays disabled until it is enabled
(`systemctl enable --now researcher-serve`). An upgrade restarts it if it is
running, so it runs the new binary. It runs with
`ProtectSystem=strict`, writing only `/var/lib/researcher`, for the
database's `-shm` and `-wal` files.

```sh
sudo systemctl enable --now researcher-daily.timer        # start the schedule
sudo systemctl enable --now researcher-daily-retry.timer  # optional 20:00 retry
sudo systemctl start researcher-daily.service             # one run now; blocks until it ends
journalctl -u researcher-daily.service                    # git pull and systemd's view
ls /var/lib/researcher/logs/daily/                        # daily.sh's log, one file per day
```

## Test

```sh
cargo test -p researcher
bash tests/scripts.sh
```

`tests/contract.rs` runs `match post` and `match feedback`'s calls against
this repository's autobahn server, in the same process. `tests/autobahn.rs`
runs them against a fake server that answers from captured responses and can
fail in ways the real one does not on request. `tests/labels.rs` runs
`match labels --from-feedback` through the binary and reads what it writes
with `match eval`.

`tests/scripts.sh` runs `daily.sh`, `backfill.sh` and `post.sh` against a
fake `researcher` binary in a scratch directory and checks the arguments each
call gets. It makes no network request and does not touch `data/`.
`daily.sh` and `backfill.sh` run on macOS and Linux; `install-daily.sh`
is macOS only (launchd); on Linux the Debian package's systemd timer
schedules `daily.sh`. rack-ci's `researcher` check (`.rack-ci.toml` at the
root of the repository) runs both, with `cargo fmt` and `cargo clippy`, on
the pi target for each pull request that can affect this crate.

`DISPOSABLE_VM=1 bash tests/package.sh` builds the package with the repository's
`.rack-release.sh`, installs it, and runs `researcher-daily.service`,
`researcher-post.service`, `researcher-feedback.service` and
`researcher-serve.service` against a scratch instance with a fake
`researcher`, a local stub server and a local NFS export. It installs
packages and changes users, `/etc` and `/var/lib/researcher`, so run it
only in a disposable Debian 13 VM.

### Releasing

The crate keeps its own version, apart from the workspace's. A `v*` tag names
the workspace version, and the repository's `.rack-release.sh` builds
`autobahn-server` for every tag and `researcher` only when the apt repository
does not have this crate's version yet. To release a change to this crate,
raise `version` in its `Cargo.toml` (and `Cargo.lock`) in the same pull
request; the next `v*` tag publishes it. Without the new version the tag
publishes nothing for it, and the release log says `researcher <version> is
already published`.

## License

Licensed under either of the [Apache License, Version 2.0](LICENSE-APACHE) or
the [MIT license](LICENSE-MIT), at your option. Unless you explicitly state
otherwise, any contribution intentionally submitted for inclusion in this work
by you, as defined in the Apache-2.0 license, shall be dual licensed as above,
without any additional terms or conditions.
