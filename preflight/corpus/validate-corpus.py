#!/usr/bin/env python3
"""Assert the public-corpus bench reports (task 5.3 acceptance checks).

Checks, for both `corpus/windows-public-corpus.json` and
`corpus/linux-public-corpus.json`:
  - docs == 14, corpusBytes == 477875, processBoundary == "bench"
  - corpusSource.sourceKind == "public", sourceLabel/licenseNote non-empty
  - samples/medians present
  - no absolute corpus path and no corpus file content appears in the
    serialized report text
and that the corpus content sha256 snapshots before/after are identical
(14 files / 477,875 bytes).

Writes a machine-checkable assertion report plus the parsed key values.
Usage: python preflight/corpus/validate-corpus.py
"""
import hashlib
import json
import re
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
EVID = REPO / "preflight" / "results" / "p0-residual-hardening" / "corpus"
CONTENT = REPO / ".buildtmp" / "public-corpus"

EXPECT_DOCS = 14
EXPECT_BYTES = 477875
ABS_PATH_PATTERNS = [
    re.compile(r"[A-Za-z]:[\\/]"),          # Windows drive-absolute path
    re.compile(r"/(?:root|home|mnt|tmp|var)/"),  # Unix absolute path prefix
]
FORBIDDEN_LITERALS = [
    "/root/public-corpus",
    ".buildtmp/public-corpus",
    ".buildtmp\\public-corpus",
]

checks = []


def check(name, ok, detail):
    checks.append({"name": name, "ok": bool(ok), "detail": str(detail)})
    return ok


def load_snapshot(path):
    return json.loads(path.read_text(encoding="utf-8"))


before = load_snapshot(EVID / "content-sha256-before.json")
after = load_snapshot(EVID / "content-sha256-after.json")
check("snapshot.before.count", before["count"] == EXPECT_DOCS, before["count"])
check("snapshot.before.totalBytes", before["totalBytes"] == EXPECT_BYTES, before["totalBytes"])
check("snapshot.after.count", after["count"] == EXPECT_DOCS, after["count"])
check("snapshot.after.totalBytes", after["totalBytes"] == EXPECT_BYTES, after["totalBytes"])
check("snapshot.before_equals_after", before["files"] == after["files"], "sha256 content unchanged")

# Content probes: distinct fragments from each stored corpus document.
content_probes = []
for path in sorted(p for p in CONTENT.iterdir() if p.is_file()):
    text = path.read_text(encoding="utf-8", errors="replace")
    # First line of >=40 chars, stripped, is a distinctive fragment for this doc.
    probe = next((ln.strip() for ln in text.splitlines() if len(ln.strip()) >= 40), None)
    if probe:
        content_probes.append({"file": path.name, "probe_len": len(probe),
                               "probe_sha256": hashlib.sha256(probe.encode()).hexdigest()})

report = {
    "v": 1,
    "schema": "grain-public-corpus-bench-assertions-v1",
    "kind": "public-corpus-bench-report-assertions",
    "generator": "preflight/corpus/validate-corpus.py",
    "checks": checks,
    "reports": {},
    "contentProbeCount": len(content_probes),
}

for platform in ("windows", "linux"):
    path = EVID / f"{platform}-public-corpus.json"
    check(f"{platform}.file_exists", path.is_file(), path.relative_to(REPO).as_posix())
    raw = path.read_text(encoding="utf-8")
    j = json.loads(raw)
    src = j.get("corpusSource") or {}
    check(f"{platform}.docs", j.get("docs") == EXPECT_DOCS, j.get("docs"))
    check(f"{platform}.corpusBytes", j.get("corpusBytes") == EXPECT_BYTES, j.get("corpusBytes"))
    check(f"{platform}.processBoundary", j.get("processBoundary") == "bench", j.get("processBoundary"))
    check(f"{platform}.sourceKind_public", src.get("sourceKind") == "public", src.get("sourceKind"))
    check(f"{platform}.sourceLabel_nonempty", bool(str(src.get("sourceLabel") or "").strip()), src.get("sourceLabel"))
    check(f"{platform}.licenseNote_nonempty", bool(str(src.get("licenseNote") or "").strip()), src.get("licenseNote"))
    samples = j.get("samples") or []
    medians = j.get("medians") or {}
    check(f"{platform}.samples_present", len(samples) >= 10, len(samples))
    check(f"{platform}.medians_present",
          "queryP50Ms" in medians and "queryP95Ms" in medians, sorted(medians))
    abs_hits = [p.pattern for p in ABS_PATH_PATTERNS if p.search(raw)]
    lit_hits = [lit for lit in FORBIDDEN_LITERALS if lit in raw]
    check(f"{platform}.no_absolute_path", not abs_hits and not lit_hits,
          {"regex_hits": abs_hits, "literal_hits": lit_hits})
    leaked = [p["file"] for p in content_probes
              if next((ln.strip() for ln in (CONTENT / p["file"]).read_text(encoding="utf-8", errors="replace").splitlines()
                       if len(ln.strip()) >= 40), "") in raw]
    check(f"{platform}.no_content_leak", not leaked, leaked)
    report["reports"][platform] = {
        "path": f"preflight/results/p0-residual-hardening/corpus/{platform}-public-corpus.json",
        "os": j.get("os"),
        "docs": j.get("docs"),
        "corpusBytes": j.get("corpusBytes"),
        "processBoundary": j.get("processBoundary"),
        "corpusSource": {
            "kind": src.get("kind"),
            "sourceKind": src.get("sourceKind"),
            "sourceLabel": src.get("sourceLabel"),
            "licenseNote": src.get("licenseNote"),
        },
        "insertMs": j.get("insertMs"),
        "queryP50Ms": j.get("queryP50Ms"),
        "queryP95Ms": j.get("queryP95Ms"),
        "indexTotalBytes": j.get("indexTotalBytes"),
        "indexTotalRatio": j.get("indexTotalRatio"),
        "rssMb": j.get("rssMb"),
        "sampleCount": len(samples),
    }

failures = [c for c in checks if not c["ok"]]
report["result"] = {"totalChecks": len(checks), "failures": len(failures),
                    "ok": not failures, "failedChecks": failures}
out = EVID / "assertions.json"
out.write_text(json.dumps(report, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
print(f"wrote {out.relative_to(REPO).as_posix()} checks={len(checks)} failures={len(failures)}")
for c in checks:
    print(("PASS " if c["ok"] else "FAIL ") + c["name"] + ("" if c["ok"] else f"  -> {c['detail']}"))
raise SystemExit(0 if not failures else 1)
