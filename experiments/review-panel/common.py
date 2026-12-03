"""Shared paths and loaders for the review-panel experiment (AB-53).

Everything that holds code, handoffs or transcripts lives in the data
directory, $AB53_DATA (default ~/.local/state/autobahn/ab-53). The originals
come from private repositories, so none of it is committed here.
"""

import json
import os
import re
import subprocess
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO_ROOT = HERE.parent.parent
PROMPTS = REPO_ROOT / "prompts" / "review"
DATA = Path(os.environ.get("AB53_DATA", Path.home() / ".local/state/autobahn/ab-53"))
MIRRORS = DATA / "mirrors"
CHANGES = DATA / "changes"
RUNS = DATA / "runs"

# A repository URL from an attempt, normalised to owner/name.
def repo_slug(url):
    if not url:
        return None
    m = re.search(r"github\.com[:/]([^/]+)/([^/]+?)(?:\.git)?/?$", url)
    return f"{m.group(1)}/{m.group(2)}" if m else None


# Extra remotes fetched into a mirror, for attempts whose commits exist only
# in another copy of the repository (for example one made before a history
# rewrite). AB53_EXTRA_REMOTES is JSON: {"owner/repo": ["owner/other", ...]}.
EXTRA_REMOTES = json.loads(os.environ.get("AB53_EXTRA_REMOTES", "{}"))


def load_attempts():
    rows = json.loads((DATA / "attempts.json").read_text())
    for a in rows:
        revs = json.loads(a["reviews"]) if a["reviews"] else []
        a["reviews"] = sorted((r for r in revs if r.get("verdict")), key=lambda r: r["at"])
        a["latest"] = a["reviews"][-1]["verdict"] if a["reviews"] else None
        a["slug"] = repo_slug(a["repo"])
    return rows


def git(args, cwd=None, check=True, input=None, env=None):
    p = subprocess.run(["git", *args], cwd=cwd, capture_output=True, text=True,
                       input=input, env=env)
    if check and p.returncode != 0:
        raise RuntimeError(f"git {' '.join(args)}: {p.stderr.strip()}")
    return p


def sha256_file(path):
    import hashlib
    return hashlib.sha256(Path(path).read_bytes()).hexdigest()
