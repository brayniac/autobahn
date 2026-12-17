# arXiv RSS 2.0 captures

Raw responses from `https://rss.arxiv.org/rss/`, captured 2026-12-17 with
`curl -sS -D - -H 'User-Agent: researcher/0.9.5'`. Each file starts with a
`# received` UTC timestamp and `# url`, then the HTTP response headers, then
the XML body. Parser tests strip everything before `<?xml`.

| File | Request |
|---|---|
| `rss_cs_sample_2026-12-17.txt` | `https://rss.arxiv.org/rss/cs` (1,462 items in the full 3.07 MB feed, trimmed verbatim to 8 representative `<item>` elements covering `new`, `cross`, `replace`, `replace-cross`, 1–4 categories, XML entities `&lt;`, `&gt;`, `&amp;`, optional `arxiv:DOI`/`arxiv:journal_reference`, and LaTeX/affiliations in `dc:creator`). |
| `rss_error_bad_archive_2026-12-17.txt` | `https://rss.arxiv.org/rss/bogus_set_xyz`. HTTP 400 returning an RSS `<channel>` error document listing valid archive names. |

## What the captures show

### Capture checklist

- **Is there a terminal state, or does output just stop?** Single-page response:
  an RSS 2.0 document ends with `</channel></rss>`. There is no pagination or
  resumption token. On days with no announcement (weekends, holidays; channel
  declares `<skipDays><day>Saturday</day><day>Sunday</day></skipDays>`), the
  `<channel>` contains zero `<item>` elements.
- **Does state change once, or repeat as a heartbeat?** The feed is regenerated
  once per arXiv announcement day and cached by Fastly (`cache-control:
  max-age=84200`, `age: 37437` in the capture). Re-fetching on the same day
  repeats the same `<item>` set verbatim; upserting by paper id absorbs
  repeats.
- **Is casing consistent?** Mostly lowercase element names (`title`, `link`,
  `description`, `guid`, `category`, `pubDate`, `lastBuildDate`,
  `arxiv:announce_type`, `arxiv:journal_reference`, `dc:rights`, `dc:creator`),
  except `arxiv:DOI` which is uppercase `DOI`. `announce_type` values are
  lowercase (`new`, `replace`, `cross`, `replace-cross`).
- **Does the response shape differ between items or versions?**
  - Four `arxiv:announce_type` values appeared across the 1,462 `cs` items on
    2026-12-17: `new` (870, all `v1`), `replace` (429, all `v2`–`v5`), `cross`
    (106: 103 `v1`, 2 `v2`, 1 `v3`), and `replace-cross` (57, all `v2`–`v5`).
    Notice `replace-cross` is not always mentioned in third-party docs.
  - `<guid isPermaLink="false">` carries `oai:arXiv.org:<id>v<N>` (with a
    version suffix), whereas `<link>` carries `https://arxiv.org/abs/<id>`
    (without a version suffix).
  - `<description>` has a structured header followed by a newline and
    `Abstract: `, e.g. `arXiv:2612.25151v1 Announce Type: new \nAbstract: ...`
    (note the trailing space after the announce type before `\n`).
  - `<category>` repeats once per category (1 to 5 elements observed); the
    first `<category>` matches Atom's `arxiv:primary_category` in all 8
    cross-checked items, and RSS also expands category aliases (e.g.
    `2612.25159` has `eess.SY`, `cs.LG`, `cs.SY`; `2409.05706` has `math.PR`,
    `cs.NA`, `math.AP`, `math.NA`).
  - `<dc:rights>` appeared on all 1,462/1,462 items with the exact license URI
    (`http://arxiv.org/licenses/nonexclusive-distrib/1.0/`,
    `http://creativecommons.org/licenses/by/4.0/`, etc.).
  - `<dc:creator>` appears once per item with comma-separated authors, which
    can include LaTeX accents (`Khoa L\^e`) or parenthetical affiliations.
  - `<arxiv:DOI>` and `<arxiv:journal_reference>` appear on a subset of items.
  - Comments (`arxiv:comment`) are NOT present in RSS items; Atom enrichment
    supplies them.
- **Do any values freeze or lie?**
  - `<pubDate>` on every item and on `<channel>` is the announcement date at
    Eastern midnight (`Thu, 17 Dec 2026 00:00:00 -0500`), NOT the paper's v1
    submission time (`submitted`) or revision time (`updated`). For example,
    `2612.25151v1` (`new` on 2026-12-17) was actually submitted `2026-10-09`,
    and `2010.06356v1` (`cross` on 2026-12-17) was submitted `2020-10-05`.
    Atom enrichment provides exact `submitted` and `latest_posted`.
  - `<lastBuildDate>` (`Thu, 17 Dec 2026 05:36:38 +0000`) is UTC (`+0000`)
    while `<pubDate>` is `-0500` (Eastern).
- **Are there sub-second pulses?** No. Feeds update once per announcement day.
- **What does it report when disconnected / given an invalid set?** An invalid
  set returns HTTP 400 with `content-type: application/rss+xml` and a valid
  RSS `<channel>` whose `<title>` starts with `Feed error for query:` and whose
  `<description>` lists the valid archive names.

### Live set-naming probe (2026-12-17)

Probed live against `https://rss.arxiv.org/rss/<spec>`:

| Spec | HTTP | Items | Notes |
|---|---|---|---|
| `cs` | 200 | 1,462 | Archive feed |
| `stat` | 200 | 168 | Archive feed |
| `math` | 200 | 967 | Archive feed |
| `cs.DC` | 200 | 51 | Single-category feed (dot syntax) |
| `physics` | 200 | 238 | `physics.*` archive only, NOT the OAI-PMH `physics` group |
| `astro-ph` | 200 | 179 | Separate archive feed (not included in `physics`) |
| `cs+stat` | 200 | 1,560 | Combined `+`-joined feed (deduplicated server-side) |
| `cs:cs:DC` | 400 | 0 | OAI-PMH colon syntax is rejected |
| `physics:astro-ph` | 400 | 0 | OAI-PMH colon syntax is rejected |
| `bogus_set_xyz` | 400 | 0 | Lists valid archive names: `astro-ph`, `cond-mat`, `cs`, `econ`, `eess`, `gr-qc`, `hep-ex`, `hep-lat`, `hep-ph`, `hep-th`, `math`, `math-ph`, `nlin`, `nucl-ex`, `nucl-th`, `physics`, `q-bio`, `q-fin`, `quant-ph`, `stat`, `test` |

## Not captured

- An empty weekend/holiday RSS feed (`<channel>` with zero `<item>` elements);
  covered by synthetic unit tests.
- Old-style arXiv identifiers (`cs/0701001v2`) in RSS items (none appeared in
  the 2026-12-17 `cs` feed); covered by synthetic unit tests.
