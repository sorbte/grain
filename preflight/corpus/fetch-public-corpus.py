#!/usr/bin/env python3
"""P0 residual hardening task 5.1 — curated public (non-synthetic) corpus fetcher.

Builds a small mixed CJK+English corpus from genuinely public/redistributable
sources (Project Gutenberg public-domain books, the MIT/Apache-2.0 Rust Book and
its Chinese translation, NASA public-domain news/blog items), stores the
Markdown content OUTSIDE git (default `.buildtmp/public-corpus/`, which is
gitignored) and commits only a provenance manifest
(`preflight/corpus/public-corpus-manifest.json`) with per-document
id/url/license/licenseNote/sourceKind/fetchedAt/sha256/bytes/title/language and
the distribution summary.

Manifest rules: no note content, no absolute paths (only relative file names),
one entry per stored document; `--verify` re-downloads, re-applies the recorded
transform and hash-checks the stored files.

Sources (all verified reachable for this fetch; recorded with their licenses):
  - Project Gutenberg (public domain in the US): English + Chinese classics.
  - The Rust Book (rust-lang/book, MIT OR Apache-2.0) — English chapters via
    doc.rust-lang.org and the Chinese translation (kaisery/trpl-zh-cn).
  - NASA news feed items (US Government work, public domain).

Modes:
  # default: fetch everything, write content + manifest
  python preflight/corpus/fetch-public-corpus.py [--out DIR] [--force]
  # re-download and hash-check against the committed/pointed manifest
  python preflight/corpus/fetch-public-corpus.py --verify [--manifest PATH]
  # custom manifest location / size cap / per-source timeout
  python preflight/corpus/fetch-public-corpus.py --manifest PATH --max-bytes 100000

Options:
  --out <dir>        content directory (default <repo>/.buildtmp/public-corpus)
  --force            clear the content dir before fetching (removes stale docs)
  --manifest <path>  manifest path (default preflight/corpus/public-corpus-manifest.json;
                     for --verify this is the manifest to verify)
  --max-bytes <n>    per-document content cap (default 100000)
  --timeout <sec>    per-request timeout (default 60)
  --verify           verify mode: re-download + transform + sha256 compare
  --keep-going       fetch mode: keep docs that succeeded (default: same; exit
                     nonzero only if zero documents were produced)
  -h, --help         print this help and exit 0

Failure handling: each failed source is recorded (error) and does not abort the
other sources; fetch mode exits nonzero only when zero documents could be
produced. Content never includes secrets/user data; only public documents.
"""

from __future__ import annotations

import argparse
import hashlib
import html as html_module
import json
import os
import re
import shutil
import statistics
import sys
import urllib.parse
import urllib.request
import xml.etree.ElementTree as ElementTree
from datetime import datetime, timezone
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
CORPUS_DIR = Path(__file__).resolve().parent
DEFAULT_CONTENT_DIR = REPO_ROOT / ".buildtmp" / "public-corpus"
DEFAULT_MANIFEST = CORPUS_DIR / "public-corpus-manifest.json"
USER_AGENT = "grain-public-corpus-fetcher/1.0 (preflight; public-domain/redistributable sources)"
SCHEMA = "grain-public-corpus-manifest-v1"
GUTENBERG_START = "*** START OF THE PROJECT GUTENBERG EBOOK"
GUTENBERG_END = "*** END OF THE PROJECT GUTENBERG EBOOK"

# Curated sources. `fetch` selects the transform:
#   gutenberg-text   plain text file with Gutenberg header/footer markers
#   html-text        HTML page -> plain text (prefers <main>)
#   nasa-feed        RSS feed -> first N items -> their article pages (html-text)
STATIC_SOURCES = [
    {
        "id": "rust-book-en-ownership",
        "title": "The Rust Programming Language - What Is Ownership? (chapter 4.1)",
        "url": "https://doc.rust-lang.org/book/ch04-01-what-is-ownership.html",
        "fetch": "html-text",
        "kind": "technical",
        "language": "en",
        "sourceLabel": "The Rust Book (rust-lang/book, doc.rust-lang.org)",
        "license": "MIT OR Apache-2.0",
        "licenseNote": "The Rust Programming Language book (rust-lang/book), dual MIT/Apache-2.0; attribution to the Rust Book authors.",
    },
    {
        "id": "rust-book-en-collections",
        "title": "The Rust Programming Language - Using Vectors (chapter 8.1)",
        "url": "https://doc.rust-lang.org/book/ch08-01-vectors.html",
        "fetch": "html-text",
        "kind": "technical",
        "language": "en",
        "sourceLabel": "The Rust Book (rust-lang/book, doc.rust-lang.org)",
        "license": "MIT OR Apache-2.0",
        "licenseNote": "The Rust Programming Language book (rust-lang/book), dual MIT/Apache-2.0; attribution to the Rust Book authors.",
    },
    {
        "id": "rust-book-en-generics",
        "title": "The Rust Programming Language - Traits (chapter 10.2)",
        "url": "https://doc.rust-lang.org/book/ch10-02-traits.html",
        "fetch": "html-text",
        "kind": "technical",
        "language": "en",
        "sourceLabel": "The Rust Book (rust-lang/book, doc.rust-lang.org)",
        "license": "MIT OR Apache-2.0",
        "licenseNote": "The Rust Programming Language book (rust-lang/book), dual MIT/Apache-2.0; attribution to the Rust Book authors.",
    },
    {
        "id": "rust-book-zh-ownership",
        "title": "Rust 程序设计语言 - 什么是所有权？（第 4.1 章，中文译本）",
        "url": "https://kaisery.github.io/trpl-zh-cn/ch04-01-what-is-ownership.html",
        "fetch": "html-text",
        "kind": "technical",
        "language": "zh",
        "sourceLabel": "Rust 程序设计语言中文版 (kaisery/trpl-zh-cn)",
        "license": "MIT OR Apache-2.0",
        "licenseNote": "Chinese translation of the Rust Book (kaisery/trpl-zh-cn); translation derived from rust-lang/book (dual MIT/Apache-2.0); attribution to the Rust Book authors and translators.",
    },
    {
        "id": "rust-book-zh-collections",
        "title": "Rust 程序设计语言 - 使用 Vector（第 8.1 章，中文译本）",
        "url": "https://kaisery.github.io/trpl-zh-cn/ch08-01-vectors.html",
        "fetch": "html-text",
        "kind": "technical",
        "language": "zh",
        "sourceLabel": "Rust 程序设计语言中文版 (kaisery/trpl-zh-cn)",
        "license": "MIT OR Apache-2.0",
        "licenseNote": "Chinese translation of the Rust Book (kaisery/trpl-zh-cn); translation derived from rust-lang/book (dual MIT/Apache-2.0); attribution to the Rust Book authors and translators.",
    },
    {
        "id": "gutenberg-en-the-yellow-wallpaper",
        "title": "The Yellow Wallpaper",
        "url": "https://www.gutenberg.org/cache/epub/1952/pg1952.txt",
        "fetch": "gutenberg-text",
        "kind": "literature",
        "language": "en",
        "sourceLabel": "Project Gutenberg",
        "license": "public-domain (Project Gutenberg)",
        "licenseNote": "Project Gutenberg eBook #1952 (Charlotte Perkins Gilman, 1892); public domain in the United States. Gutenberg header/footer stripped; base URL gutenberg.org.",
    },
    {
        "id": "gutenberg-en-a-modest-proposal",
        "title": "A Modest Proposal",
        "url": "https://www.gutenberg.org/cache/epub/1080/pg1080.txt",
        "fetch": "gutenberg-text",
        "kind": "literature",
        "language": "en",
        "sourceLabel": "Project Gutenberg",
        "license": "public-domain (Project Gutenberg)",
        "licenseNote": "Project Gutenberg eBook #1080 (Jonathan Swift, 1729); public domain in the United States. Gutenberg header/footer stripped; base URL gutenberg.org.",
    },
    {
        "id": "gutenberg-en-the-metamorphosis",
        "title": "The Metamorphosis",
        "url": "https://www.gutenberg.org/cache/epub/5200/pg5200.txt",
        "fetch": "gutenberg-text",
        "kind": "literature",
        "language": "en",
        "sourceLabel": "Project Gutenberg",
        "license": "public-domain (Project Gutenberg)",
        "licenseNote": "Project Gutenberg eBook #5200 (Franz Kafka, English translation by David Wyllie); public domain in the United States. Gutenberg header/footer stripped; truncated to the per-doc cap.",
    },
    {
        "id": "gutenberg-zh-doupeng-xianhua",
        "title": "豆棚閒話",
        "url": "https://www.gutenberg.org/cache/epub/25328/pg25328.txt",
        "fetch": "gutenberg-text",
        "kind": "literature",
        "language": "zh",
        "sourceLabel": "Project Gutenberg",
        "license": "public-domain (Project Gutenberg)",
        "licenseNote": "Project Gutenberg eBook #25328 (艾衲居士, 清); public domain in the United States. Gutenberg header/footer stripped; truncated to the per-doc cap.",
    },
    {
        "id": "gutenberg-zh-bimuyu",
        "title": "比目魚",
        "url": "https://www.gutenberg.org/cache/epub/24185/pg24185.txt",
        "fetch": "gutenberg-text",
        "kind": "literature",
        "language": "zh",
        "sourceLabel": "Project Gutenberg",
        "license": "public-domain (Project Gutenberg)",
        "licenseNote": "Project Gutenberg eBook #24185 (李漁, 清); public domain in the United States. Gutenberg header/footer stripped.",
    },
    {
        "id": "gutenberg-zh-xizhongxi",
        "title": "戲中戲",
        "url": "https://www.gutenberg.org/cache/epub/24225/pg24225.txt",
        "fetch": "gutenberg-text",
        "kind": "literature",
        "language": "zh",
        "sourceLabel": "Project Gutenberg",
        "license": "public-domain (Project Gutenberg)",
        "licenseNote": "Project Gutenberg eBook #24225 (清); public domain in the United States. Gutenberg header/footer stripped.",
    },
]

NASA_FEED = {
    "id_prefix": "nasa-news",
    "feedUrl": "https://www.nasa.gov/feed/",
    "items": 3,
    "fetch": "nasa-feed",
    "kind": "news",
    "language": "en",
    "sourceLabel": "NASA (US Government work, public domain)",
    "license": "public-domain (US Government work)",
    "licenseNote": "NASA news feed item (nasa.gov / science.nasa.gov); US Government work generally not subject to copyright in the United States. Content fetched from the linked article page.",
}


def now_iso() -> str:
    return datetime.now(timezone.utc).astimezone().isoformat(timespec="seconds")


def sha256_text(text: str) -> str:
    return hashlib.sha256(text.encode("utf-8")).hexdigest()


def fetch_bytes(url: str, timeout: int) -> tuple[bytes, str]:
    request = urllib.request.Request(url, headers={"User-Agent": USER_AGENT, "Accept": "*/*"})
    with urllib.request.urlopen(request, timeout=timeout) as response:
        return response.read(), response.headers.get("Content-Type", "")


def decode_text(data: bytes, content_type: str) -> str:
    charset = "utf-8"
    match = re.search(r"charset=([\w-]+)", content_type or "", re.I)
    if match:
        charset = match.group(1)
    for candidate in (charset, "utf-8", "utf-16", "gb18030", "latin-1"):
        try:
            return data.decode(candidate)
        except (LookupError, UnicodeDecodeError):
            continue
    return data.decode("utf-8", "replace")


def strip_gutenberg(text: str) -> str:
    start = text.find(GUTENBERG_START)
    end = text.find(GUTENBERG_END)
    if start >= 0 and end > start:
        text = text[start:end]
    # Drop the marker line itself (keep the title/content after it).
    text = re.sub(r"^\*\*\* START OF THE PROJECT GUTENBERG EBOOK[^\n]*\n", "", text)
    return text.strip() + "\n"


def html_to_text(markup: str) -> str:
    title_match = re.search(r"<title[^>]*>(.*?)</title>", markup, re.S | re.I)
    title = html_module.unescape(re.sub(r"\s+", " ", title_match.group(1))).strip() if title_match else ""
    main_match = re.search(r"<main[^>]*>(.*?)</main>", markup, re.S | re.I)
    body = main_match.group(1) if main_match else markup
    # Remove non-content blocks entirely before tag stripping.
    for pattern in (
        r"<script[^>]*>.*?</script>",
        r"<style[^>]*>.*?</style>",
        r"<noscript[^>]*>.*?</noscript>",
        r"<svg[^>]*>.*?</svg>",
        r"<nav[^>]*>.*?</nav>",
        r"<header[^>]*>.*?</header>",
        r"<footer[^>]*>.*?</footer>",
        r"<aside[^>]*>.*?</aside>",
        r"<form[^>]*>.*?</form>",
        r"<!--.*?-->",
    ):
        body = re.sub(pattern, " ", body, flags=re.S | re.I)
    # Block-level tags become paragraph breaks, inline tags become spaces.
    body = re.sub(r"</(p|div|section|article|li|tr|h[1-6]|pre|blockquote|main)>", "\n\n", body, flags=re.I)
    body = re.sub(r"<br\s*/?>", "\n", body, flags=re.I)
    body = re.sub(r"<[^>]+>", " ", body)
    body = html_module.unescape(body)
    lines = []
    for line in body.split("\n"):
        collapsed = re.sub(r"[ \t\u00a0]+", " ", line).strip()
        if collapsed:
            lines.append(collapsed)
        elif lines and lines[-1] != "":
            lines.append("")
    text = "\n".join(lines).strip()
    if title and not text.startswith(title):
        text = f"{title}\n\n{text}"
    return text + "\n"


def truncate_content(text: str, max_bytes: int) -> tuple[str, bool, int]:
    encoded = text.encode("utf-8")
    original = len(encoded)
    if original <= max_bytes:
        return text, False, original
    cut = encoded[:max_bytes]
    # Do not split a UTF-8 code point.
    while cut:
        try:
            decoded = cut.decode("utf-8")
            break
        except UnicodeDecodeError:
            cut = cut[:-1]
    # Prefer a paragraph boundary in the trailing 20% of the cap.
    search_from = max(0, int(len(decoded) * 0.8))
    boundary = decoded.rfind("\n\n", search_from)
    if boundary > 0:
        decoded = decoded[:boundary]
    return decoded.rstrip() + "\n", True, original


def build_static_doc(spec: dict, timeout: int, max_bytes: int) -> dict:
    data, content_type = fetch_bytes(spec["url"], timeout)
    raw_text = decode_text(data, content_type)
    if spec["fetch"] == "gutenberg-text":
        text = strip_gutenberg(raw_text)
    elif spec["fetch"] == "html-text":
        text = html_to_text(raw_text)
    else:
        raise ValueError(f"unsupported static fetch mode: {spec['fetch']}")
    content, truncated, original = truncate_content(text, max_bytes)
    doc = {
        "id": spec["id"],
        "title": spec["title"],
        "url": spec["url"],
        "license": spec["license"],
        "licenseNote": spec["licenseNote"],
        "sourceKind": "public",
        "sourceLabel": spec["sourceLabel"],
        "kind": spec["kind"],
        "language": spec["language"],
        "transform": f"{spec['fetch']}+truncate:{max_bytes}",
        "httpStatus": 200,
        "fetchedAt": now_iso(),
        "sha256": sha256_text(content),
        "bytes": len(content.encode("utf-8")),
        "truncated": truncated,
        "originalBytes": original,
        "contentFile": f"{spec['id']}.md",
    }
    return {"doc": doc, "content": content}


def build_nasa_docs(spec: dict, timeout: int, max_bytes: int) -> tuple[list[dict], list[dict]]:
    docs = []
    errors = []
    feed_data, content_type = fetch_bytes(spec["feedUrl"], timeout)
    feed_text = decode_text(feed_data, content_type)
    try:
        root = ElementTree.fromstring(feed_text.encode("utf-8"))
    except ElementTree.ParseError as error:
        return [], [{"id": f"{spec['id_prefix']}-feed", "url": spec["feedUrl"], "error": f"feed parse error: {error}"}]
    items = root.findall(".//item")
    selected = 0
    for item in items:
        if selected >= spec["items"]:
            break
        title = (item.findtext("title") or "").strip()
        link = (item.findtext("link") or "").strip()
        if not title or not link:
            continue
        selected += 1
        doc_id = f"{spec['id_prefix']}-{selected}"
        try:
            article_data, article_type = fetch_bytes(link, timeout)
            article_text = decode_text(article_data, article_type)
            text = html_to_text(article_text)
            content, truncated, original = truncate_content(text, max_bytes)
            docs.append({
                "id": doc_id,
                "title": title,
                "url": link,
                "license": spec["license"],
                "licenseNote": spec["licenseNote"],
                "sourceKind": "public",
                "sourceLabel": spec["sourceLabel"],
                "kind": spec["kind"],
                "language": spec["language"],
                "transform": f"html-text+truncate:{max_bytes}",
                "httpStatus": 200,
                "fetchedAt": now_iso(),
                "sha256": sha256_text(content),
                "bytes": len(content.encode("utf-8")),
                "truncated": truncated,
                "originalBytes": original,
                "contentFile": f"{doc_id}.md",
                "feedUrl": spec["feedUrl"],
                "content": content,
            })
        except Exception as error:  # noqa: BLE001 - recorded per source
            errors.append({"id": doc_id, "url": link, "error": str(error)[:300]})
    if not docs and not errors:
        errors.append({"id": f"{spec['id_prefix']}-feed", "url": spec["feedUrl"], "error": "feed had no usable items"})
    return docs, errors


def distribution_summary(docs: list[dict]) -> dict:
    by_language = {}
    by_kind = {}
    by_source = {}
    by_license = {}
    for doc in docs:
        by_language[doc["language"]] = by_language.get(doc["language"], 0) + 1
        by_kind[doc["kind"]] = by_kind.get(doc["kind"], 0) + 1
        by_source[doc["sourceLabel"]] = by_source.get(doc["sourceLabel"], 0) + 1
        by_license[doc["license"]] = by_license.get(doc["license"], 0) + 1
    sizes = sorted(doc["bytes"] for doc in docs)
    hosts = sorted({urllib.parse.urlparse(doc["url"]).hostname or "" for doc in docs})
    buckets = {"<10KB": 0, "10-50KB": 0, "50-100KB": 0, ">=100KB": 0}
    for size in sizes:
        if size < 10_000:
            buckets["<10KB"] += 1
        elif size < 50_000:
            buckets["10-50KB"] += 1
        elif size < 100_000:
            buckets["50-100KB"] += 1
        else:
            buckets[">=100KB"] += 1
    return {
        "docCount": len(docs),
        "totalBytes": sum(sizes),
        "minBytes": sizes[0] if sizes else None,
        "maxBytes": sizes[-1] if sizes else None,
        "medianBytes": int(statistics.median(sizes)) if sizes else None,
        "sizeBuckets": buckets,
        "byLanguage": dict(sorted(by_language.items())),
        "byKind": dict(sorted(by_kind.items())),
        "bySourceLabel": dict(sorted(by_source.items())),
        "byLicense": dict(sorted(by_license.items())),
        "sourceHosts": hosts,
        "truncatedDocs": sum(1 for doc in docs if doc.get("truncated")),
    }


def build_manifest(docs: list[dict], errors: list[dict], max_bytes: int) -> dict:
    docs = sorted(docs, key=lambda doc: doc["id"])
    public_docs = [{key: value for key, value in doc.items() if key != "content"} for doc in docs]
    return {
        "schema": SCHEMA,
        "kind": "public-corpus-manifest",
        "generator": "preflight/corpus/fetch-public-corpus.py",
        "generatedAt": now_iso(),
        "sourceKind": "public",
        "description": "Curated mixed CJK+English public corpus for `grain bench --corpus` (design D5). Content files are NOT committed (they live under .buildtmp/public-corpus/); only this provenance manifest is committed. Not representative of all users.",
        "maxBytesPerDoc": max_bytes,
        "contentDirNote": "content is written to the gitignored .buildtmp/public-corpus/ (never committed); manifest paths are relative file names only",
        "distribution": distribution_summary(docs),
        "docs": public_docs,
        "errors": errors,
    }


def write_content(content_dir: Path, docs_with_content: list[dict], force: bool) -> list[str]:
    if force and content_dir.exists():
        shutil.rmtree(content_dir)
    content_dir.mkdir(parents=True, exist_ok=True)
    written = []
    for item in docs_with_content:
        doc = item["doc"]
        path = content_dir / doc["contentFile"]
        path.write_text(item["content"], encoding="utf-8", newline="\n")
        written.append(str(path))
    return written


def fetch_mode(args) -> int:
    content_dir = Path(args.out).resolve() if args.out else DEFAULT_CONTENT_DIR
    manifest_path = Path(args.manifest).resolve() if args.manifest else DEFAULT_MANIFEST
    docs = []
    errors = []
    docs_with_content = []
    for spec in STATIC_SOURCES:
        try:
            built = build_static_doc(spec, args.timeout, args.max_bytes)
            docs.append(built["doc"])
            docs_with_content.append(built)
            print(f"fetched {built['doc']['id']} ({built['doc']['bytes']} bytes, {built['doc']['language']})")
        except Exception as error:  # noqa: BLE001 - recorded per source
            errors.append({"id": spec["id"], "url": spec["url"], "error": str(error)[:300]})
            print(f"FAILED {spec['id']}: {error}", file=sys.stderr)
    nasa_docs, nasa_errors = build_nasa_docs(NASA_FEED, args.timeout, args.max_bytes)
    errors.extend(nasa_errors)
    for item in nasa_docs:
        content = item.pop("content")
        docs.append(item)
        docs_with_content.append({"doc": item, "content": content})
        print(f"fetched {item['id']} ({item['bytes']} bytes, {item['language']})")
    for error in nasa_errors:
        print(f"FAILED {error['id']}: {error['error']}", file=sys.stderr)

    written = write_content(content_dir, docs_with_content, args.force)
    manifest = build_manifest(docs, errors, args.max_bytes)
    manifest_path.parent.mkdir(parents=True, exist_ok=True)
    tmp = manifest_path.with_suffix(manifest_path.suffix + ".tmp")
    with open(tmp, "w", encoding="utf-8") as handle:
        json.dump(manifest, handle, ensure_ascii=False, indent=2)
        handle.write("\n")
    os.replace(tmp, manifest_path)
    distribution = manifest["distribution"]
    print(f"wrote {len(written)} content files under {content_dir}")
    print(f"wrote manifest {manifest_path}")
    print(
        "RESULT public-corpus fetch: docs={docCount} bytes={totalBytes} languages={byLanguage} "
        "kinds={byKind} truncated={truncatedDocs} errors={error_count}".format(
            error_count=len(errors), **distribution
        )
    )
    if not docs:
        print("ERROR: zero documents fetched; the public corpus is empty", file=sys.stderr)
        return 1
    return 0


def verify_mode(args) -> int:
    manifest_path = Path(args.manifest).resolve() if args.manifest else DEFAULT_MANIFEST
    if not manifest_path.is_file():
        print(f"ERROR: manifest not found: {manifest_path}", file=sys.stderr)
        return 1
    manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    if manifest.get("schema") != SCHEMA:
        print(f"ERROR: unexpected manifest schema {manifest.get('schema')!r}", file=sys.stderr)
        return 1
    content_dir = None
    if args.content_dir:
        content_dir = Path(args.content_dir).resolve()
    elif manifest.get("contentDirNote"):
        content_dir = DEFAULT_CONTENT_DIR
    docs = manifest.get("docs") or []
    if not docs:
        print("ERROR: manifest has no documents", file=sys.stderr)
        return 1
    results = []
    failures = 0
    for doc in docs:
        item = {"id": doc.get("id"), "url": doc.get("url"), "ok": False, "error": None,
                "expectedSha256": doc.get("sha256"), "expectedBytes": doc.get("bytes")}
        try:
            data, content_type = fetch_bytes(doc["url"], args.timeout)
            raw_text = decode_text(data, content_type)
            transform = str(doc.get("transform") or "")
            if transform.startswith("gutenberg-text"):
                text = strip_gutenberg(raw_text)
            elif transform.startswith("html-text"):
                text = html_to_text(raw_text)
            else:
                raise ValueError(f"unsupported transform {transform!r}")
            cap_match = re.search(r"truncate:(\d+)", transform)
            cap = int(cap_match.group(1)) if cap_match else args.max_bytes
            content, truncated, original = truncate_content(text, cap)
            refreshed = {
                "sha256": sha256_text(content),
                "bytes": len(content.encode("utf-8")),
                "truncated": truncated,
                "originalBytes": original,
            }
            item.update(refreshed)
            item["ok"] = refreshed["sha256"] == doc.get("sha256")
            if not item["ok"]:
                item["error"] = "re-downloaded/transformed content hash differs from the manifest"
            if content_dir is not None and doc.get("contentFile"):
                content_path = content_dir / doc["contentFile"]
                if content_path.is_file():
                    # Read exact bytes: read_text() would translate CRLF and change the hash.
                    stored = content_path.read_bytes().decode("utf-8")
                    item["storedFileOk"] = sha256_text(stored) == doc.get("sha256")
                    if not item["storedFileOk"]:
                        item["ok"] = False
                        item["error"] = (item["error"] or "") + " stored content file hash differs"
                else:
                    item["storedFileOk"] = False
                    item["ok"] = False
                    item["error"] = (item["error"] or "") + f" stored content file missing: {doc['contentFile']}"
        except Exception as error:  # noqa: BLE001 - recorded per document
            item["error"] = str(error)[:300]
        if not item["ok"]:
            failures += 1
        results.append(item)
        print(("OK   " if item["ok"] else "FAIL ") + str(item.get("id")) + ("" if item["ok"] else f" ({item.get('error')})"))

    absolute_paths = [doc.get("contentFile") for doc in docs
                      if isinstance(doc.get("contentFile"), str) and (doc["contentFile"].startswith("/") or re.match(r"^[A-Za-z]:", doc["contentFile"]))]
    payload = {
        "schema": SCHEMA + "-verify",
        "kind": "public-corpus-manifest-verification",
        "generator": "preflight/corpus/fetch-public-corpus.py --verify",
        "verifiedAt": now_iso(),
        "manifest": try_rel(manifest_path),
        "manifestDocCount": len(docs),
        "okCount": len(docs) - failures,
        "failureCount": failures,
        "absolutePathViolations": absolute_paths,
        "docs": results,
        "note": "Re-download + transform + sha256 comparison against the committed manifest; failures are reported, never assumed OK.",
    }
    if args.out:
        out_dir = Path(args.out).resolve()
        out_dir.mkdir(parents=True, exist_ok=True)
        verification_path = out_dir / "public-corpus-verify.json"
    else:
        verification_path = None
    text = json.dumps(payload, ensure_ascii=False, indent=2) + "\n"
    if verification_path:
        verification_path.write_text(text, encoding="utf-8")
        print(f"wrote {verification_path}")
    else:
        print(text)
    print("RESULT public-corpus verify: docs={} ok={} failures={} absolutePathViolations={}".format(
        len(docs), len(docs) - failures, failures, len(absolute_paths)))
    return 0 if failures == 0 and not absolute_paths else 1


def try_rel(path: Path) -> str:
    try:
        return path.resolve().relative_to(REPO_ROOT).as_posix()
    except ValueError:
        return str(path)


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(
        prog="fetch-public-corpus.py",
        description="Fetch the curated public (non-synthetic) corpus for `grain bench --corpus` (task 5.1).",
    )
    parser.add_argument("--out", help="fetch mode: content directory (default <repo>/.buildtmp/public-corpus); verify mode: directory for the verification JSON report")
    parser.add_argument("--content-dir", help="verify mode: stored content directory to hash-check (default <repo>/.buildtmp/public-corpus)")
    parser.add_argument("--force", action="store_true", help="clear the content directory before fetching")
    parser.add_argument("--manifest", help="manifest path (default preflight/corpus/public-corpus-manifest.json)")
    parser.add_argument("--max-bytes", type=int, default=100_000, help="per-document content cap in bytes (default 100000)")
    parser.add_argument("--timeout", type=int, default=60, help="per-request timeout seconds (default 60)")
    parser.add_argument("--verify", action="store_true", help="verify mode: re-download + transform + sha256 compare")
    parser.add_argument("--keep-going", action="store_true", help="fetch mode: already continues past failed sources (kept for scripting symmetry)")
    args = parser.parse_args(argv)
    if args.max_bytes < 1000:
        parser.error("--max-bytes must be >= 1000")
    if args.timeout < 5:
        parser.error("--timeout must be >= 5")
    if args.verify:
        return verify_mode(args)
    return fetch_mode(args)


if __name__ == "__main__":
    sys.exit(main())
