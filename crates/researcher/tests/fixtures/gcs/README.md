# GCS captures

Responses from the public bucket `arxiv-dataset`, captured with `curl -D -`
on 2026-12-08. Each file starts with a `# captured` line and a `# GET` (or
`# HEAD`) line, then the HTTP headers and body as received. Listings use the
query `Bucket::list` in `src/mirror.rs` sends: `prefix`, `maxResults`, and
`fields=items(name,size,md5Hash,generation),nextPageToken`.

| File | Request | Shows |
| --- | --- | --- |
| `list_cs-0701_page1.txt` | old-style month `arxiv/cs/pdf/0701/`, 3 per page | old-style file names drop the archive (`0701001v1.pdf` is `cs/0701001`); a page with more to come has `nextPageToken` |
| `list_0704_page1.txt` | first new-style month, 3 per page | 4-digit sequence ids (`0704.0001`) |
| `list_2311-18677_final.txt` | one paper's versions | each version is its own object; the last page has no `nextPageToken` |
| `list_math-0002_2216.txt` | an old-style math paper cross-listed into cs | other archives have their own tree (`arxiv/math/pdf/`) |
| `list_2612_empty.txt` | a month the bucket does not have yet | the body is `{}`: no `items` key |
| `list_badtoken.txt` | an invalid `pageToken` | HTTP 400 with a JSON `error` object and no `items` |
| `head_2611-00001v1.txt` | HEAD of an object's download URL | `x-goog-generation` and `x-goog-hash: md5=...` match the listing |
| `get_missing.txt` | download of an object that does not exist | HTTP 404 with an XML `NoSuchKey` body |

Questions asked of the captures:

- Terminal state: a listing ends at a page without `nextPageToken`; an empty
  prefix is `{}`.
- Numbers: `size` and `generation` are JSON strings.
- Casing and layout: archive names are lowercase. New versions go into the
  month folder of the paper's id, so old months change.
- Duplicates: the tree `arxiv/pdf/` holds the same files (same MD5) up to
  2508 and is not used.
- Freshness, from a full listing of `arxiv/arxiv/pdf/2611/` (46,553 objects,
  167 GB): objects were created on 2026-11-08, 11-15, 11-29 and 12-06, and no
  2612 folder existed on 2026-12-08.
- Not captured: an object without `md5Hash` (the API omits it for composite
  objects; none seen here), and a 429 or 5xx response.
