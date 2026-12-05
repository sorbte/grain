#!/usr/bin/env python3
"""Hash snapshot helper for the public corpus content (task 5.3 evidence).

Emits a JSON snapshot of sha256/bytes for every file under
`.buildtmp/public-corpus/` using repo-relative POSIX names only (no absolute
paths). Used before/after `fetch-public-corpus.py --verify` to prove the corpus
content did not change between the Windows and Linux bench runs.

Usage: python .buildtmp/hash-corpus.py <out.json>
"""
import hashlib
import json
import sys
from datetime import datetime, timezone
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
CONTENT = REPO / ".buildtmp" / "public-corpus"

files = sorted(p for p in CONTENT.rglob("*") if p.is_file())
entries = []
for path in files:
    data = path.read_bytes()
    entries.append({
        "path": path.relative_to(REPO).as_posix(),
        "bytes": len(data),
        "sha256": hashlib.sha256(data).hexdigest(),
    })

payload = {
    "v": 1,
    "schema": "grain-public-corpus-content-sha256-v1",
    "kind": "public-corpus-content-hash-snapshot",
    "generator": "preflight/corpus/hash-corpus.py (python hashlib sha256, repo-relative names)",
    "generatedAt": datetime.now(timezone.utc).isoformat().replace("+00:00", "Z"),
    "contentRoot": ".buildtmp/public-corpus",
    "count": len(entries),
    "totalBytes": sum(e["bytes"] for e in entries),
    "files": entries,
}

out = Path(sys.argv[1])
if not out.is_absolute():
    out = REPO / out
out.parent.mkdir(parents=True, exist_ok=True)
out.write_text(json.dumps(payload, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
print(f"wrote {out.relative_to(REPO).as_posix()} count={payload['count']} totalBytes={payload['totalBytes']}")
