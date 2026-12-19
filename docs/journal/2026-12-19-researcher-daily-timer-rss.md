---
status: open
opened: 2026-12-19
updated: 2026-12-19
task: AB-572
branch: task/ab-572
prs: []
---

# researcher: move the daily timer to just after the RSS feed is complete

## Goal

Start `researcher-daily.timer` soon after arXiv's new RSS feed is complete, in
New York time, instead of at 14:00 UTC. This is task 2b of
`crates/researcher/docs/design-realtime.md`. Since AB-1238
([RSS ingest](2026-12-17-researcher-rss-ingest.md)) the daily run reads
`https://rss.arxiv.org/rss/cs`, so the OAI-PMH lag measured for task 2a does
not give the time.

## Current result

Outcome open. No unit, script or README has changed. The task requires feed
samples from two announcement evenings first, and its times go to the lead
before the units change. It was picked up on Saturday 2026-12-19; the next
weekday feeds are Monday's and Tuesday's (evenings of 2026-12-20 and
2026-12-21, New York).

Restart when the samples from `experiments/rss-feed-timing/sample.py` exist.

## What the feed does

Requests made on 2026-12-19 between 23:44Z and 23:46Z:

| Request | lastBuildDate | Items | max-age | Cache |
| --- | --- | --- | --- | --- |
| `rss/cs` | 2026-12-19 05:00:00Z | 0 | 86399 | HIT, age 67489 |
| `rss/cs?probe=ab572` | 23:44:54Z | 0 | 18905 | MISS |
| the same again, 4 s later | 23:44:54Z | 0 | 18905 | HIT, age 4 |
| `rss/cs?probe=ab572b` | 23:45:02Z | 0 | 18897 | MISS |

- `lastBuildDate` is the time arXiv rendered that response, after a CDN cache
  miss. It is not the time an announcement was published.
- `max-age` ends at the next New York midnight: 23:44:54Z plus 18905 s is
  04:59:59Z. The 2026-12-17 capture agrees: 05:36:38Z plus 84200 s is
  04:59:58Z.
- So the copy rendered first after midnight is normally served until the next
  midnight. By its `max-age`, a response cached before midnight expires at
  midnight.
- A query string that has not been requested before bypasses the cached copy.
- The 16:02:37Z `lastBuildDate` of 2026-12-17 quoted in the task is from the
  error document for `bogus_set_xyz`
  (`crates/researcher/tests/fixtures/rss/rss_error_bad_archive_2026-12-17.txt`),
  a cache miss. It is not a second build of the `cs` feed.
- The Saturday feed has no items, so nothing here shows when a weekday's items
  appear.

Eight weekday copies of `rss/cs` in the Wayback Machine, read on 2026-12-19:

| Capture (UTC) | lastBuildDate (UTC) | After New York midnight | Items |
| --- | --- | --- | --- |
| 2024-02-28 05:35:10 | 05:00:13 | 13 s | 759 |
| 2024-03-26 05:03:23 | 04:00:06 | 6 s | 1430 |
| 2024-04-09 06:28:16 | 04:00:06 | 6 s | 1281 |
| 2025-04-15 07:53:02 | 04:00:04 | 4 s | 1526 |
| 2025-11-13 07:00:49 | 05:00:02 | 2 s | 856 |
| 2026-03-09 05:49:32 | 04:00:03 | 3 s | 908 |
| 2026-05-12 12:29:43 | 04:00:04 | 4 s | 1450 |
| 2026-08-10 22:51:57 | 04:00:07 | 7 s | 905 |

All eight carry that day's `pubDate` and hundreds of items, so on those days
the new announcement was already being served within 13 s of midnight. They do
not show whether a later render had more items. The 2026-12-17 copy was
rendered at 00:36:38 New York; I do not know why it was not rendered at
midnight.

## Provisional times

00:45 for the daily timer and 06:45 for the retry, America/New_York. This is a
proposal for the lead, to be confirmed or changed by the samples. 00:45 is
after every `cs` render time above, including 00:36:38, and before the 02:00 to
03:00 hour that is skipped when daylight saving begins. The retry keeps the
design's 6 hours.

It is refuted if, on either evening, an `origin` sample after 00:45 has a
different item count or guid hash from the one before it, or if the `cached`
sample at 00:45 still has the previous day's `pubDate`. If `origin` gains items
while `cached` does not, a later timer would not help, because the early copy
stays cached until the next midnight; the fetch would have to bypass it.

## Infra

Checked at brayniac/infra `8755fe81`: `host-setup/install-researcher` writes no
drop-in for either daily timer, and does not enable or start them. It does
state the 14:00 and 20:00 UTC times in comments, as does
`host-setup/autobahn-vm/README.md`. `researcher-backup.timer` runs at 10:00 UTC
and its comment places it before the 14:00 start and cites the 23 h limit. At
00:45 New York the daily run starts at 05:45 UTC in winter and 04:45 UTC in
summer, so the backup would come after that start.

## Decisions

- The sampler makes two requests per slot, one of the cached URL and one with a
  query string. The cached copy does not change until it expires, so sampling
  only that URL could not show a change in the announcement.
- The sampler was not left running by the worker that wrote it. Its job ends
  after at most 8 hours and the second evening ends more than two days later.

## Ruled out

- 03:00 and 09:00 New York, the times first proposed: they come from the
  OAI-PMH lag. Reopen if the daily run goes back to `FETCH_SOURCE=oai`.

## Left to do

1. Run the sampler for both evenings and add its table here.
2. Report the times to the lead, then make the changes in design task 2b: both
   timers, `TimeoutStartSec` 22h and its comment, `install-daily.sh`'s default,
   the README, `tests/package.sh` and `tests/scripts.sh`.
3. Correct the design for the RSS source: section 3, "Where the time goes
   today", task 2b's "about 11 hours earlier" (00:45 New York is 8.25 hours
   before 14:00 UTC in winter and 9.25 in summer), and section 8's "within
   about 3 hours of the announcement" (the feed changes 4 hours after the 20:00
   announcement).
4. Update the infra comments listed above.
