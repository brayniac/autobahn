# pdftotext captures

`two-pages.pdf` is written by `make_two_pages.py` (two pages of Helvetica
text, about 430 non-whitespace characters each), so the repository carries
no third-party paper. `extract::tests::real_pdftotext_on_the_fixture` runs
the installed pdftotext on it.

What pdftotext 26.12.0 (Homebrew poppler, macOS) produced on 2026-12-08, on
local copies of 15 papers from `arxiv/arxiv/pdf/2611/`, three old-style
papers (`cs/9301101`, `cs/0001001`, `cmp-lg/9404001`) and one truncated
PDF. The texts themselves are not committed.

| Question | Answer |
| --- | --- |
| Exit status | 0 for all 18 whole PDFs. 1 for the PDF truncated to 300,000 bytes, with `Syntax Error: Couldn't find trailer dictionary` and similar on stderr and no output file. |
| stderr on success | All 15 2611 papers printed `Syntax Warning: Mismatch between font type and embedded font file` (one paper 8 times) and exited 0; the three old-style papers printed nothing. stderr is not a failure signal. |
| Encoding | UTF-8 (`-enc UTF-8`, also the default here). |
| Pages | One form feed after each page: the count equalled `pdfinfo`'s page count for all 18 (4 to 97 pages). |
| Time per paper | 0.02 to 0.35 s wall (median 0.07) for the 15 2611 papers, one process, M4 Max, local file. The old-style runs were not timed. |
| Text size | 0.6% to 34% of the PDF size (14,793 to 293,501 bytes). The 25 MB PDF gave 293 KB. |
| Characters per page | 1,774 to 5,568 non-whitespace characters per page across the 18 (the `empty` threshold is 200). |
| Hyphenation | Words broken at line ends keep the hyphen (`compa-`, `incom-`). |
| Layout | Body text comes out in reading order. A two-author header can interleave: in `cmp-lg/9404001` each author's email landed under the other's name. |
| Old PDFs | The 1984, 1994 and 2000 papers (PDF 1.2 and 1.4) gave readable text. |
| Not captured | A scanned PDF with no text layer, an encrypted PDF, and a PDF that makes pdftotext run for minutes. |
