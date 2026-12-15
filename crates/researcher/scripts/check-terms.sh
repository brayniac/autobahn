#!/usr/bin/env bash
# Report every line of a tree that matches a term from a terms file, so a
# tree can be checked before it is published.
#
#   bash scripts/check-terms.sh TERMS [TREE]
#
# TERMS holds one extended regular expression (grep -E) per line, matched
# ignoring case where the characters on either side of the match are not
# letters or digits. "_" counts as a boundary, so foo_TERM_bar matches; grep
# -w would not match it. A line starting with "exact:" is matched with case
# and the same boundaries. A line starting with "sub:" is matched ignoring
# case anywhere, with no boundary, which also catches CamelCase forms such
# as TermHash; use it for terms long enough not to occur inside other
# words. Blank lines and lines starting with # are ignored. TREE defaults to the current directory. In a git work tree the
# tracked and untracked files that are not ignored are checked; elsewhere,
# every file under TREE except .git/ and target/. Binary files are skipped.
# So are the gzipped files (*.gz): the only ones are the OAI-PMH fixtures in
# tests/fixtures/, which hold verbatim public arXiv metadata, so a term that
# occurs in a title or abstract there is not reported. The file names are
# checked too.
#
# Prints each match as path:line:text, or path for a matching file name,
# and a count on stderr. Exits 0 with no matches, 1 with any, 2 on a usage
# error.
set -euo pipefail

if [ $# -lt 1 ] || [ $# -gt 2 ]; then
    echo "usage: $0 TERMS [TREE]" >&2
    exit 2
fi
terms=$1
tree=${2:-.}
if [ ! -r "$terms" ]; then
    echo "$0: cannot read the terms file $terms" >&2
    exit 2
fi
if [ ! -d "$tree" ]; then
    echo "$0: $tree is not a directory" >&2
    exit 2
fi

scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
fold=$scratch/fold
exact=$scratch/exact
files=$scratch/files
: >"$fold"
: >"$exact"
# bounded TERM: TERM, with no letter or digit next to it on either side.
bounded() {
    printf '(^|[^[:alnum:]])(%s)([^[:alnum:]]|$)\n' "$1"
}
while IFS= read -r line || [ -n "$line" ]; do
    case $line in
        '' | '#'*) ;;
        exact:*) bounded "${line#exact:}" >>"$exact" ;;
        sub:*) printf '%s\n' "${line#sub:}" >>"$fold" ;;
        *) bounded "$line" >>"$fold" ;;
    esac
done <"$terms"
if [ ! -s "$fold" ] && [ ! -s "$exact" ]; then
    echo "$0: $terms holds no terms" >&2
    exit 2
fi

cd "$tree"
if git rev-parse --is-inside-work-tree >/dev/null 2>&1; then
    git ls-files --cached --others --exclude-standard
else
    find . \( -name .git -o -name target \) -prune -o -type f -print | sed 's|^\./||'
fi | grep -v '\.gz$' | while IFS= read -r f; do
    # A file deleted in the work tree but still in the index.
    [ -f "$f" ] && printf '%s\n' "$f"
done >"$files"

out=$scratch/out
: >"$out"
# grep_files FLAGS PATTERNS: grep the contents of every file, in batches.
# grep exits 1 when a batch has no match, which is not an error here; -H
# names the file even in a batch of one.
grep_files() {
    tr '\n' '\0' <"$files" |
        xargs -0 sh -c 'grep -HnI'"$1"' -f "$0" -- "$@"; [ $? -le 1 ]' "$2" >>"$out" || {
        echo "$0: grep failed" >&2
        exit 2
    }
}
# grep_names FLAGS PATTERNS: grep the file names.
grep_names() {
    grep "$1" -f "$2" "$files" >>"$out" || [ $? -eq 1 ] || {
        echo "$0: grep failed" >&2
        exit 2
    }
}
if [ -s "$files" ]; then
    if [ -s "$fold" ]; then
        grep_files Ei "$fold"
        grep_names -Ei "$fold"
    fi
    if [ -s "$exact" ]; then
        grep_files E "$exact"
        grep_names -E "$exact"
    fi
fi

sort -u "$out"
n=$(sort -u "$out" | wc -l | tr -d ' ')
echo "$n matches" >&2
[ "$n" -eq 0 ]
