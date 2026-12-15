# arXiv OAI-PMH captures

Raw responses from `https://oaipmh.arxiv.org/oai`, captured 2026-12-07 with
`curl -D -`. Each file starts with a `# received` timestamp and the request
URL, then the HTTP response headers, then the body. The parser tests strip
everything before `<?xml`.

| File | Request |
|---|---|
| `arxivraw_cs_2026-12-03_page1.txt.gz` | `ListRecords`, `metadataPrefix=arXivRaw`, `set=cs`, one day. 1300 records and a resumption token. |
| `arxivraw_cs_2026-12-03_page2-final.txt` | The same harvest's second page, fetched with the token. 208 records, ends with `<resumptionToken/>`. |
| `arxivraw_cs-PF_2026-12-03_single-page.txt` | `set=cs:cs:PF`, one day. 4 records and no `resumptionToken` element at all. |
| `arxiv-format_cs_2026-12-03_page1.txt.gz` | Page 1 again in the `arXiv` format, kept to show why it is not used. |
| `listsets_2026-12-12.txt` | `ListSets`, captured 2026-12-12. 183 `setSpec` elements on one page, no `resumptionToken`. |
| `error_noRecordsMatch.txt` | A day with no records (Sunday 2026-12-06), requested with `metadataPrefix=arXiv`. |
| `error_badResumptionToken.txt` | `resumptionToken=bogus`. |
| `error_badArgument_decoded-token.txt` | The page-2 token percent-decoded before sending. |

## What the captures show

Is there a terminal state? Yes, but in two forms. A harvest that needed more
than one page ends with an empty `<resumptionToken/>`. A harvest that fits on
one page has no `resumptionToken` element. Both mean "done".

Do errors use HTTP status? No. `noRecordsMatch`, `badResumptionToken` and
`badArgument` all come back as HTTP 200 with an `<error code=...>` element.
`noRecordsMatch` means an empty result for a date range. It is also returned
for a resumption token past the end of the list (a hand-made token with
`skip=5200` for 2026-12-03, checked live, not captured), so after page 1 it
means the list changed between pages.

How is the token sent back? The token text is already percent-encoded
(`verb%3DListRecords%26...%26skip%3D1300`). Sending it as received works.
Percent-encoding it a second time also works (checked by hand, not captured).
Decoding it first fails with `badArgument`, because the server then sees the
token's `verb=`, `set=` etc. as extra arguments.

Is `<created>` the submission date? No. In the `arXiv` format, `<created>`
is the date of the latest version, not the first submission: `2003.03731` (first submitted
2020-03-08) shows `<created>2026-12-02</created>` because v5 was posted that
day. `arXivRaw` lists every version with its own RFC 2822 date, so the v1
date is the real submission time. The harvester uses `arXivRaw`.

What does `datestamp` mean? The date the record last changed, which includes
revisions of old papers. Of the 1508 `cs` records with datestamp 2026-12-03,
946 had only a v1. Their v1 dates were 2026-12-02 for 708, 2026-12-01 for
161 and earlier for 77. Records with later versions go back to 2020.
Counting "papers per day" by datestamp counts revisions too; count by v1
date for new submissions.

Is the response fresh? Not necessarily. Responses come through a CDN. The
captures carry `age:` headers from 0 to 74689 s (about 21 hours). Page 1 and
page 2 of the same harvest were generated 14.5 hours apart (`responseDate`
06:15:21 and 20:47:58 on 2026-12-07). A `Cache-Control: no-cache` request
header did not bypass the cache. The Identify response, checked live, had
`age: 2205953` (25 days), so the cache lifetime can be weeks. `responseDate`
is the time the origin generated the response, so `fetch` stores the oldest
`responseDate` of a day's pages and harvests the day again until that is at
least `--refresh-days` after the day.

Do set membership and categories agree? Yes, in all 1508 records each
`setSpec` matched a category in `<categories>`. Per-category sets exist
(`cs:cs:DC`, `cs:cs:PF`, ...). The first entry in `<categories>` is the
primary category.

Which sets are there? The ListSets capture lists 183 sets, 174 distinct:
nine `physics:` archives with no categories under them (`physics:gr-qc`,
`physics:quant-ph`, ...) appear twice. `cs` has `cs:cs` under it and 40
category sets `cs:cs:AI` ... `cs:cs:SY` under that, including `cs:cs:GL`
and `cs:cs:OH`, which had no records on 2026-12-04. The response was served
from the CDN with `age: 311277` (3.6 days).

Do the category sets cover the group? Checked live on 2026-12-12 for
datestamp day 2026-12-04, not captured. `set=cs` returned 1,481 distinct
identifiers in two pages (1,300 and 181). The 40 category sets returned
2,260 records in one page each, and the union of their identifiers was the
same 1,481, with none missing from either side. Every request used the
parameter order `until, from, set, metadataPrefix, verb` and every response
had `age: 0`; the two `set=cs` pages were generated 7 s apart.

Escaping. Titles and abstracts contain XML entities (`&#39;`,
`&#34;`, `&lt;`, `&gt;`, `&amp;`) and LaTeX. No title in the capture contained
a newline.

Page size. 1300 records per page for this set; the token carries `skip=`.
The token has no `completeListSize` or `cursor` attribute, so the total is
unknown until the last page. It has `expirationDate` set to the next UTC
midnight (`2026-12-08T00:00:00Z` on a token issued 2026-12-07). Its text holds
only the query and `skip`; I don't know whether the server enforces the
expiry. The harvester ignores it.

Does the CDN cache key depend on parameter order? Yes (checked live on
2026-12-07, not captured). Repeating a `cs:cs:OS` request in the same order
returned the earlier response (`age: 15`, the same `responseDate`); the same
request with `set` and `metadataPrefix` swapped returned a new one
(`age: 0`). The same holds for resumption-token requests (checked live
on 2026-12-07 for the cs 2026-12-03 page 2 token): `verb` first returned a
copy 8,477 s old, `resumptionToken` first a fresh one, and the token is the
same whatever order the first page used. The server also accepts `verb` as
the last parameter. The harvester varies both URLs on each re-attempt of a
day (`first_page_query`, `Harvester::token_url`).

Are empty answers cached? Yes (measured 2026-12-14, not captured). The cs
2026-12-14 URLs of attempts 0 and 1 were requested at 00:30Z and 00:45Z,
before the announcement. At 07:14Z both still returned `noRecordsMatch`
(ages 24237 s and 23345 s), though the day had records by 01:47Z. The cached
answer keeps the `responseDate` of the early request. `fetch` therefore asks
again in the next parameter order when a first page's `noRecordsMatch` is more
than 15 minutes older than the request.

## Not captured

- `status="deleted"` records. Identify says `deletedRecord` is `persistent`,
  but none appeared in the capture. The parser keeps a deleted header and
  marks it; that path has no fixture.
- HTTP 503 with `Retry-After` (OAI-PMH flow control). It did not occur. The
  harvester honours `Retry-After` on 503; that path is untested against real
  output.
- Old-style identifiers (`cs/0112017`). None in a 2026 capture. The id is
  stored as an opaque string.
