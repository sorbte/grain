#!/usr/bin/env python3
"""Deterministic 50k-note synthetic corpus generator for the §9.1 daemon 50k RSS run.

Writes notes/<project>/<year>/<month>/note-<index>.md, ~600 B each, on the local
filesystem: frontmatter (title/project/tags/created/updated/keywords) plus a
CJK+ASCII body. Same corpus shape as `grain bench`'s deterministic synthetic
corpus (fixed-seed LCG, no external files), but as real files on disk so a real
daemon can adopt and index them.

Cross-platform single source: called by gen-50k.ps1 (Windows) and gen-50k.sh
(Linux/WSL). Python 3 only, no third-party packages.

Usage: python3 gen-50k.py <data-dir> [docs] [seed]
"""

import json
import os
import sys
import time

ENG_WORDS = [
    "throughput", "latency", "cache", "index", "storage", "vector", "thread",
    "memory", "query", "transaction", "disk", "sync", "process", "log",
    "recovery", "checksum", "snapshot", "segment", "merge", "commit", "lock",
    "journal", "buffer", "channel", "socket", "router", "client", "server",
    "payload", "manifest", "digest", "entropy", "compression", "replication",
    "shard", "cluster", "failure", "timeout", "retry", "backoff", "benchmark",
    "profile", "allocation", "garbage", "collector", "parser", "tokenizer",
    "plugin", "sandbox", "watchdog", "scheduler",
]
CJK4 = [
    "缓存穿透", "数据库连", "据库连接", "链路追踪", "分布式锁", "事务隔离",
    "写入放大", "段合并", "内存泄漏", "线程安全", "索引重建", "对象存储",
    "权威记录", "增量更新", "冷启动时间", "查询计划", "全文检索", "倒排索引",
    "字节哈希", "内容寻址", "原子提交", "崩溃恢复", "审计日志", "回收站",
    "漂移留证", "权限校验", "长路径", "非阻塞读", "热更新",
]
CJK6 = [
    "分布式事务一致性", "缓存穿透防护链", "索引增量更新策略", "对象存储垃圾回收",
    "权威数据一致性校验", "崩溃恢复固定顺序", "全文检索召回率", "段合并内存预算",
]
CJK2 = ["索引", "缓存", "线程", "内存", "查询", "事务", "磁盘", "同步", "进程", "日志", "恢复", "校验"]
IDENTS = [
    "GetNamedSecurityInfo", "kb_store", "v1.2.3", "GORM连接池", "HTTP/2",
    "tantivy0.27", "SQLiteWAL", "mmap_directory", "accept-external",
    "sha256Hex", "authToken", "rateLimit",
]
PROJECTS = ["kernel", "notes", "infra", "storage", "security", "bench"]
TAGS = ["rust", "tantivy", "sqlite", "mcp", "security", "kernel", "notes",
        "perf", "sync", "storage", "index", "wsl"]
MASK64 = (1 << 64) - 1


class Rng:
    """64-bit LCG, identical constants to crates/grain-core/src/bench.rs."""

    def __init__(self, state):
        self.state = state & MASK64

    def next_u64(self):
        self.state = (self.state * 6364136223846793005 + 1442695040888963407) & MASK64
        return self.state

    def below(self, bound):
        return 0 if bound <= 0 else (self.next_u64() >> 33) % bound


def is_cjk(ch):
    code = ord(ch)
    return (0x3040 <= code <= 0x30FF or 0x3400 <= code <= 0x4DBF
            or 0x4E00 <= code <= 0x9FFF or 0xF900 <= code <= 0xFAFF
            or 0x20000 <= code <= 0x2FA1F)


def chunk_is_cjk(value):
    return all(is_cjk(ch) for ch in value)


def pick_chunk(rng):
    roll = rng.below(100)
    if roll < 45:
        return ENG_WORDS[rng.below(len(ENG_WORDS))]
    if roll < 72:
        return CJK4[rng.below(len(CJK4))]
    if roll < 87:
        return CJK6[rng.below(len(CJK6))]
    if roll < 95:
        return CJK2[rng.below(len(CJK2))]
    return IDENTS[rng.below(len(IDENTS))]


def append_chunk(parts, chunk, rng, prev_cjk):
    """Append `chunk` with the same separators as bench.rs; returns
    (new_prev_cjk, utf8_bytes_added) so the caller can track the byte target."""
    added = 0
    if parts:
        if prev_cjk and chunk_is_cjk(chunk):
            roll = rng.below(100)
            if roll <= 29:
                parts.append("，")
                added += len("，".encode("utf-8"))
            elif roll <= 59:
                pass
            else:
                parts.append(" ")
                added += 1
        else:
            parts.append(" ")
            added += 1
    parts.append(chunk)
    added += len(chunk.encode("utf-8"))
    return chunk_is_cjk(chunk), added


def add_sentence(parts, chunk, prev):
    """Append a sentence separator + chunk; returns (new_prev_cjk, bytes_added)."""
    added = len(chunk.encode("utf-8"))
    if parts:
        parts.append("。")
        added += len("。".encode("utf-8"))
    parts.append(chunk)
    return chunk_is_cjk(chunk), added


def make_note(index, seed):
    rng = Rng(seed ^ ((index * 0x9E3779B97F4A7C15) & MASK64))
    project = PROJECTS[rng.below(len(PROJECTS))]
    tag_count = 1 + rng.below(3)
    if index % 100 < 15:
        title = "throughput 优化记录"
    else:
        count = 1 + rng.below(2)
        title_parts = []
        for _ in range(count):
            if rng.below(100) < 60:
                title_parts.append(CJK4[rng.below(len(CJK4))])
            else:
                title_parts.append(ENG_WORDS[rng.below(len(ENG_WORDS))])
        title = "".join(title_parts)
    keywords = []
    for _ in range(2 + rng.below(3)):
        if rng.below(100) < 55:
            keywords.append(CJK4[rng.below(len(CJK4))])
        else:
            keywords.append(ENG_WORDS[rng.below(len(ENG_WORDS))])
    month = 1 + index % 12
    day = 1 + (index // 12) % 28
    year = 2025 + (index // 336) % 2
    created = f"{year:04d}-{month:02d}-{day:02d}"
    updated_month = 1 if month == 12 else month + 1
    updated = f"{year:04d}-{updated_month:02d}-{day:02d}"

    parts = []
    prev = False
    body_bytes = 0

    def add_sentence_tracked(chunk):
        nonlocal prev, body_bytes
        prev, added = add_sentence(parts, chunk, prev)
        body_bytes += added

    if index % 1000 < 500:
        add_sentence_tracked("throughput")
    if index % 500 == 0:
        add_sentence_tracked("GetNamedSecurityInfo")
    if index % 500 == 1:
        add_sentence_tracked("GORM连接池")
    if index % 500 == 2:
        add_sentence_tracked("v1.2.3")
    if index % 500 == 3:
        add_sentence_tracked("kb_store")
    if index % 500 == 4:
        add_sentence_tracked("HTTP/2")
    if index % 25 == 0:
        add_sentence_tracked("缓存穿透")
    if index % 40 == 0:
        add_sentence_tracked("链路追踪")
    if index % 5 == 0:
        add_sentence_tracked("数据库连接")
    # Target in UTF-8 *bytes* (bench.rs uses String::len, i.e. bytes), so the
    # generated note stays ~600 B like the crate bench corpus.
    target = 380 + rng.below(120)
    while body_bytes < target:
        chunk = pick_chunk(rng)
        prev, added = append_chunk(parts, chunk, rng, prev)
        body_bytes += added
    body = "".join(parts)

    tags = []
    for _ in range(tag_count):
        tag = TAGS[rng.below(len(TAGS))]
        if tag not in tags:
            tags.append(tag)

    content = (
        f"---\ntitle: {title}\nproject: {project}\ntags: [{', '.join(tags)}]\n"
        f"type: note\ncreated: {created}\nupdated: {updated}\n"
        f"keywords: [{', '.join(keywords)}]\n---\n{body}\n"
    )
    return project, year, month, content


def main():
    if len(sys.argv) < 2:
        print("usage: gen-50k.py <data-dir> [docs] [seed]", file=sys.stderr)
        return 2
    data_dir = sys.argv[1]
    docs = int(sys.argv[2]) if len(sys.argv) > 2 else 50000
    seed = int(sys.argv[3]) if len(sys.argv) > 3 else 20261205

    notes_root = os.path.join(data_dir, "notes")
    os.makedirs(notes_root, exist_ok=True)
    started = time.time()
    total_bytes = 0
    for index in range(docs):
        project, year, month, content = make_note(index, seed)
        directory = os.path.join(notes_root, project, f"{year:04d}", f"{month:02d}")
        os.makedirs(directory, exist_ok=True)
        path = os.path.join(directory, f"note-{index:05d}.md")
        with open(path, "w", encoding="utf-8", newline="\n") as f:
            f.write(content)
        total_bytes += len(content.encode("utf-8"))
        if (index + 1) % 10000 == 0:
            print(f"generated {index + 1}/{docs} notes", flush=True)

    print(json.dumps({
        "docs": docs,
        "seed": seed,
        "notesDir": notes_root,
        "contentBytes": total_bytes,
        "bytesPerNote": round(total_bytes / docs, 1) if docs else 0,
        "elapsedMs": int((time.time() - started) * 1000),
    }, ensure_ascii=False))
    return 0


if __name__ == "__main__":
    sys.exit(main())
