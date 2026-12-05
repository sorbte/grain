#![recursion_limit = "256"]

//! Grain preflight benchmark — **design schema v1** (docs/architecture.md §5.6) on tantivy 0.27.
//!
//! What this measures (Go/No-Go #1 of docs/feasibility-report.md §7):
//!   * index size for the design schema (8 STRING+STORED fields incl. multi-value `tags`,
//!     plus `title`/`keywords`/`body` TEXT+WithFreqsAndPositions, not stored),
//!   * build wall time with 1 writer thread / 200 MiB budget and a commit every 1000 docs,
//!     followed by an explicit merge to 1 segment,
//!   * query p50/p95 (adaptive batch sampling: 25 samples, each a tight loop until ~10 ms),
//!     with `limit=20` TopDocs + `Count` for `totalHits`, field weights title=5 / keywords=4 /
//!     body=1, and `tags` used only as a filter (never in the scoring path),
//!   * process RSS (`VmRSS` / `VmHWM` from /proc/self/status) at three phases.
//!
//! The corpus is deterministic (fixed-seed LCG, no external files) and mixes CJK phrases,
//! English words and identifiers. Query construction follows docs/architecture.md §6.4, including the
//! "1-term PhraseQuery panics in tantivy 0.27" guard: a run that preprocesses to a single
//! token (e.g. the 2-char CJK query `连接`) is emitted as `TermQuery`, never `PhraseQuery`.
//!
//! Usage: grain-schema-bench --docs 50000 --out results/schema-bench-50k.json
//!        [--seed 20261205] [--samples 25] [--target-ms 10] [--index-dir /tmp/...]
//!
//! Notes / scope (also written into the result JSON):
//!   * `corpusBytes` = UTF-8 bytes of the rendered note source (frontmatter + body), same
//!     definition as the prototype corpus ("raw note source bytes").
//!   * `buildMs` = wall time from `Index::create_in_dir` to the final commit after the explicit
//!     merge-to-1-segment (includes preprocessing and the per-1000-doc commits); `mergeMs` is
//!     the tail merge portion.
//!   * ASCII prefix expansion (docs/architecture.md §6.4 "TermQuery + prefix query") is **not**
//!     exercised here: tantivy 0.27 has no `PrefixQuery`, and the benchmark measures the
//!     term/phrase main path only. Recorded as a known scope limit, not silently dropped.
//!   * The corpus is generated in memory for measurement purposes; a real daemon rebuild streams
//!     from object storage, so RSS numbers are indicative and `corpusBytes` worth of heap is
//!     held during build in this harness.

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use tantivy::collector::{Count, TopDocs};
use tantivy::query::{BooleanQuery, BoostQuery, EmptyQuery, Occur, PhraseQuery, Query, TermQuery};
use tantivy::schema::{
    Field, FieldType, IndexRecordOption, Schema, TextFieldIndexing, TextOptions, STORED, STRING,
};
use tantivy::{Index, IndexWriter, Searcher, TantivyDocument, Term};
use unicode_normalization::UnicodeNormalization;

// ---------------------------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------------------------

const DEFAULT_SEED: u64 = 20261205;
const DEFAULT_SAMPLES: usize = 25;
const DEFAULT_TARGET_MS: u64 = 10;
const QUERY_LIMIT: usize = 20;
/// Every latency sample runs at least this many iterations, so that a single scheduler stall
/// (e.g. WSL2 host/IO hiccup) cannot turn a whole sample into one 10 ms data point.
const MIN_ITERATIONS_PER_SAMPLE: u64 = 5;
const COMMIT_EVERY: usize = 1000;
const WRITER_THREADS: usize = 1;
const WRITER_BUDGET: usize = 200 * 1024 * 1024; // 200 MiB, per §9.2 "重建 writer 200 MB"

const TITLE_BOOST: f32 = 5.0;
const KEYWORDS_BOOST: f32 = 4.0;
const BODY_BOOST: f32 = 1.0;

/// Query set required by the P0 plan; all are guaranteed to have hits by corpus construction.
const QUERIES: &[&str] = &[
    "throughput",
    "缓存穿透",
    "链路追踪",
    "连接", // 2-char CJK: must become TermQuery (single bigram) — PhraseQuery would panic
    "GetNamedSecurityInfo",
    "GORM连接池",
    "v1.2.3",
    "kb_store",
];

const ENG_WORDS: &[&str] = &[
    "latency",
    "memory",
    "segment",
    "query",
    "index",
    "cache",
    "tuning",
    "kernel",
    "buffer",
    "allocator",
    "deadlock",
    "transaction",
    "migration",
    "benchmark",
    "vault",
    "daemon",
    "template",
    "render",
    "compile",
    "staleness",
    "parallel",
    "serialize",
    "snapshot",
    "disk",
    "thread",
    "pool",
    "merge",
    "search",
    "storage",
    "checkpoint",
    "substring",
    "isolate",
    "compress",
    "reconcile",
    "journal",
    "immutable",
    "streaming",
    "metadata",
    "positional",
    "tombstone",
];

/// 4-char CJK phrases (the most common CJK chunk shape; the P0 query set also includes 4-char).
const CJK_4: &[&str] = &[
    "缓存策略",
    "索引重建",
    "事务隔离",
    "内存泄漏",
    "线程安全",
    "异步编程",
    "全文检索",
    "分布式锁",
    "磁盘配额",
    "增量同步",
    "垂直扩展",
    "水平扩展",
    "连接池调优",
    "页面置换",
    "冷热分离",
    "查询优化",
    "并发控制",
    "数据校验",
    "异常恢复",
    "日志轮转",
    "权限校验",
    "备份恢复",
    "段合并",
    "指纹计算",
];

/// 6-char CJK phrases.
const CJK_6: &[&str] = &[
    "全文检索方案",
    "索引重建流程",
    "异步编程模型",
    "内存泄漏排查",
    "分布式事务锁",
    "查询优化策略",
    "增量同步机制",
    "冷热数据分离",
    "事务隔离级别",
    "并发控制策略",
    "日志轮转机制",
    "权限校验规则",
];

/// 2-char CJK words.
const CJK_2: &[&str] = &["索引", "缓存", "线程", "内存", "查询", "事务", "磁盘", "同步", "进程", "日志", "恢复", "校验"];

const IDENTS: &[&str] = &[
    "cache_manager",
    "index_writer",
    "search.nfkc",
    "rate-limiter",
    "UTF-8",
    "max_docs",
    "fsync_dirty",
];

const PROJECTS: &[&str] = &["kernel", "notes", "infra", "storage", "security", "bench"];
const TAGS: &[&str] = &["rust", "tantivy", "sqlite", "mcp", "security", "kernel", "notes", "perf", "sync", "storage", "index", "wsl"];

// ---------------------------------------------------------------------------------------------
// Schema (docs/architecture.md §5.6)
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct Fields {
    path: Field,
    project: Field,
    tags: Field,
    title_display: Field,
    keywords_display: Field,
    created: Field,
    updated: Field,
    kind: Field, // frontmatter `type`
    title: Field,
    keywords: Field,
    body: Field,
}

fn positions_text() -> TextOptions {
    TextOptions::default().set_indexing_options(
        TextFieldIndexing::default()
            .set_tokenizer("whitespace") // §5.6: 应用层预处理后用 whitespace tokenizer
            .set_index_option(IndexRecordOption::WithFreqsAndPositions),
    )
}

fn build_schema() -> (Schema, Fields) {
    let mut b = Schema::builder();
    let path = b.add_text_field("path", STRING | STORED);
    let project = b.add_text_field("project", STRING | STORED);
    let tags = b.add_text_field("tags", STRING | STORED); // multi-valued at write time
    let title_display = b.add_text_field("title_display", STRING | STORED);
    let keywords_display = b.add_text_field("keywords_display", STRING | STORED);
    let created = b.add_text_field("created", STRING | STORED);
    let updated = b.add_text_field("updated", STRING | STORED);
    let kind = b.add_text_field("type", STRING | STORED);
    let title = b.add_text_field("title", positions_text());
    let keywords = b.add_text_field("keywords", positions_text());
    let body = b.add_text_field("body", positions_text());
    (
        b.build(),
        Fields { path, project, tags, title_display, keywords_display, created, updated, kind, title, keywords, body },
    )
}

fn content_fields(fields: &Fields) -> [(Field, f32); 3] {
    [(fields.title, TITLE_BOOST), (fields.keywords, KEYWORDS_BOOST), (fields.body, BODY_BOOST)]
}

/// Asserts the schema is exactly the design schema and returns a JSON evidence list.
fn validate_schema(schema: &Schema, fields: &Fields) -> Vec<Value> {
    assert_eq!(schema.num_fields(), 11, "design schema must have 11 fields");
    let mut checks = Vec::new();
    let stored: [(Field, &str); 8] = [
        (fields.path, "path"),
        (fields.project, "project"),
        (fields.tags, "tags"),
        (fields.title_display, "title_display"),
        (fields.keywords_display, "keywords_display"),
        (fields.created, "created"),
        (fields.updated, "updated"),
        (fields.kind, "type"),
    ];
    for (field, name) in stored {
        let entry = schema.get_field_entry(field);
        assert!(entry.is_stored(), "field `{name}` must be STORED");
        assert!(entry.is_indexed(), "field `{name}` must be indexed (STRING)");
        checks.push(json!({"field": name, "indexedType": "STRING", "stored": true}));
    }
    let texts: [(Field, &str); 3] = [(fields.title, "title"), (fields.keywords, "keywords"), (fields.body, "body")];
    for (field, name) in texts {
        let entry = schema.get_field_entry(field);
        assert!(!entry.is_stored(), "field `{name}` must NOT be stored");
        let opts = match entry.field_type() {
            FieldType::Str(opts) => opts,
            _ => panic!("field `{name}` must be a text field"),
        };
        let indexing = opts.get_indexing_options().expect("text field must be indexed");
        assert_eq!(indexing.tokenizer(), "whitespace");
        assert!(matches!(indexing.index_option(), IndexRecordOption::WithFreqsAndPositions));
        checks.push(json!({
            "field": name,
            "indexedType": "TEXT(whitespace)",
            "stored": false,
            "indexOption": "WithFreqsAndPositions"
        }));
    }
    checks
}

// ---------------------------------------------------------------------------------------------
// §5.6.1 preprocessing (simplified but checkable)
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
enum OtherKind {
    /// Plain ASCII/other word: lowercase term.
    Plain(String),
    /// camelCase/PascalCase: whole term + camel-hump parts (all lowercased).
    Camel { whole: String, parts: Vec<String> },
    /// Identifier containing `_ - . / :`: only the split parts, in order (phrase candidate).
    Separator(Vec<String>),
}

#[derive(Debug, Clone, PartialEq)]
enum Run {
    /// CJK run split into overlapping bigrams (a 1-char run stays a single-char token).
    Cjk(Vec<String>),
    Other(OtherKind),
}

fn is_cjk(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3040..=0x30FF        // Hiragana + Katakana
            | 0x3400..=0x4DBF   // CJK ext A
            | 0x4E00..=0x9FFF   // CJK unified ideographs
            | 0xF900..=0xFAFF   // CJK compatibility ideographs
            | 0x20000..=0x2FA1F // CJK ext B..F + compatibility supplement
    )
}

fn is_separator(ch: char) -> bool {
    matches!(ch, '_' | '-' | '.' | '/' | ':')
}

/// NFKC + collapse consecutive whitespace (including newlines) to a single space + trim.
fn nfkc_collapse_ws(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut pending_space = false;
    for ch in input.nfkc() {
        if ch.is_whitespace() {
            if !out.is_empty() {
                pending_space = true;
            }
        } else {
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(ch);
        }
    }
    out
}

/// Splits one whitespace-delimited word into maximal CJK / non-CJK runs.
fn split_word_runs(word: &str) -> Vec<(bool, String)> {
    let mut out: Vec<(bool, String)> = Vec::new();
    for ch in word.chars() {
        let cjk = is_cjk(ch);
        match out.last_mut() {
            Some((k, buf)) if *k == cjk => buf.push(ch),
            _ => out.push((cjk, ch.to_string())),
        }
    }
    out
}

/// Overlapping bigrams; a 1-char run keeps the single char as its own token.
fn cjk_bigrams(run: &str) -> Vec<String> {
    let chars: Vec<char> = run.chars().collect();
    if chars.len() <= 1 {
        return chars.iter().map(|c| c.to_string()).collect();
    }
    chars
        .windows(2)
        .map(|w| {
            let mut s = String::with_capacity(8);
            s.push(w[0]);
            s.push(w[1]);
            s
        })
        .collect()
}

/// Maximal alphanumeric words inside a run (punctuation/symbols/emoji are dropped).
fn alnum_words(run: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut cur = String::new();
    for ch in run.chars() {
        if ch.is_alphanumeric() {
            cur.push(ch);
        } else if !cur.is_empty() {
            words.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        words.push(cur);
    }
    words
}

/// camelCase/PascalCase hump split. Returns `[]` when the word has no humps.
fn camel_humps(word: &str) -> Vec<String> {
    let chars: Vec<char> = word.chars().collect();
    if chars.len() < 2 {
        return Vec::new();
    }
    let mut parts: Vec<String> = Vec::new();
    let mut cur = String::new();
    for (i, &ch) in chars.iter().enumerate() {
        let boundary = if i == 0 {
            false
        } else {
            let prev = chars[i - 1];
            (prev.is_lowercase() && ch.is_uppercase())
                || (prev.is_uppercase() && ch.is_uppercase() && i + 1 < chars.len() && chars[i + 1].is_lowercase())
        };
        if boundary && !cur.is_empty() {
            parts.push(std::mem::take(&mut cur));
        }
        cur.push(ch);
    }
    if !cur.is_empty() {
        parts.push(cur);
    }
    if parts.len() > 1 {
        parts
    } else {
        Vec::new()
    }
}

/// Non-CJK run -> runs (may be several when punctuation splits alphanumeric words).
fn other_runs(word: &str) -> Vec<Run> {
    if word.chars().any(is_separator) {
        // §5.6.1 rule 4: identifiers containing separators output only the split parts.
        let mut tokens: Vec<String> = Vec::new();
        for part in word.split(is_separator) {
            for w in alnum_words(part) {
                tokens.push(w.to_lowercase());
            }
        }
        if tokens.is_empty() {
            Vec::new()
        } else {
            vec![Run::Other(OtherKind::Separator(tokens))]
        }
    } else {
        let mut runs = Vec::new();
        for word in alnum_words(word) {
            let lower = word.to_lowercase();
            let humps = camel_humps(&word);
            if humps.is_empty() {
                runs.push(Run::Other(OtherKind::Plain(lower)));
            } else {
                runs.push(Run::Other(OtherKind::Camel {
                    whole: lower,
                    parts: humps.iter().map(|h| h.to_lowercase()).collect(),
                }));
            }
        }
        runs
    }
}

/// Query/index-time pre-tokenization: whitespace-split segments, each segment = runs.
fn parse_runs(input: &str) -> Vec<Vec<Run>> {
    let normalized = nfkc_collapse_ws(input);
    let mut segments = Vec::new();
    for word in normalized.split(' ') {
        if word.is_empty() {
            continue;
        }
        let mut runs: Vec<Run> = Vec::new();
        for (cjk, run) in split_word_runs(word) {
            if cjk {
                runs.push(Run::Cjk(cjk_bigrams(&run)));
            } else {
                runs.extend(other_runs(&run));
            }
        }
        if !runs.is_empty() {
            segments.push(runs);
        }
    }
    segments
}

fn flatten_tokens(segments: &[Vec<Run>]) -> Vec<String> {
    let mut out = Vec::new();
    for seg in segments {
        for run in seg {
            match run {
                Run::Cjk(tokens) => out.extend(tokens.iter().cloned()),
                Run::Other(OtherKind::Plain(t)) => out.push(t.clone()),
                Run::Other(OtherKind::Camel { whole, parts }) => {
                    out.push(whole.clone());
                    out.extend(parts.iter().cloned());
                }
                Run::Other(OtherKind::Separator(parts)) => out.extend(parts.iter().cloned()),
            }
        }
    }
    out
}

/// Text written into a Tantivy TEXT field: all tokens joined by single spaces.
fn preprocess_to_string(input: &str) -> String {
    flatten_tokens(&parse_runs(input)).join(" ")
}

fn run_shape(run: &Run) -> String {
    match run {
        Run::Cjk(tokens) if tokens.len() == 1 => format!("cjk-term({})", tokens[0]),
        Run::Cjk(tokens) => format!("cjk-phrase({})", tokens.join(",")),
        Run::Other(OtherKind::Plain(t)) => format!("ascii-term({t})"),
        Run::Other(OtherKind::Camel { whole, parts }) => {
            let mut all = vec![whole.clone()];
            all.extend(parts.iter().cloned());
            format!("camel-and({})", all.join(","))
        }
        Run::Other(OtherKind::Separator(parts)) if parts.len() == 1 => format!("sep-term({})", parts[0]),
        Run::Other(OtherKind::Separator(parts)) => format!("sep-phrase({})", parts.join(",")),
    }
}

fn query_shape(segments: &[Vec<Run>]) -> String {
    segments
        .iter()
        .map(|seg| seg.iter().map(run_shape).collect::<Vec<_>>().join(" & "))
        .collect::<Vec<_>>()
        .join(" AND ")
}

// ---------------------------------------------------------------------------------------------
// Query construction (docs/architecture.md §6.4)
// ---------------------------------------------------------------------------------------------

fn term_in(field: Field, token: &str) -> Box<dyn Query> {
    Box::new(TermQuery::new(
        Term::from_field_text(field, token),
        IndexRecordOption::WithFreqsAndPositions,
    ))
}

/// Builds a phrase query, degrading to a term query for a single token.
/// This is the hard guard for docs/feasibility-report.md P0-09: `PhraseQuery::new` asserts
/// `terms.len() > 1` in tantivy 0.27, so a 1-term phrase **panics** (not an error).
fn phrase_or_term(field: Field, tokens: &[String]) -> Box<dyn Query> {
    match tokens.len() {
        0 => Box::new(EmptyQuery),
        1 => term_in(field, &tokens[0]),
        _ => Box::new(PhraseQuery::new(
            tokens.iter().map(|t| Term::from_field_text(field, t)).collect(),
        )),
    }
}

fn field_run_query(field: Field, run: &Run) -> Box<dyn Query> {
    match run {
        Run::Cjk(tokens) => phrase_or_term(field, tokens),
        Run::Other(OtherKind::Plain(t)) => term_in(field, t),
        Run::Other(OtherKind::Camel { whole, parts }) => {
            let mut clauses: Vec<(Occur, Box<dyn Query>)> = Vec::with_capacity(parts.len() + 1);
            clauses.push((Occur::Must, term_in(field, whole)));
            for part in parts {
                clauses.push((Occur::Must, term_in(field, part)));
            }
            Box::new(BooleanQuery::new(clauses))
        }
        Run::Other(OtherKind::Separator(parts)) => phrase_or_term(field, parts),
    }
}

/// A run matched in any of the weighted content fields: boosted Should clauses.
fn run_query(run: &Run, fields: &[(Field, f32)]) -> Box<dyn Query> {
    let mut should: Vec<(Occur, Box<dyn Query>)> = Vec::with_capacity(fields.len());
    for (field, boost) in fields {
        let inner = field_run_query(*field, run);
        should.push((Occur::Should, Box::new(BoostQuery::new(inner, *boost))));
    }
    if should.len() == 1 {
        should.pop().unwrap().1
    } else {
        Box::new(BooleanQuery::new(should))
    }
}

fn segment_query(seg: &[Run], fields: &[(Field, f32)]) -> Box<dyn Query> {
    if seg.len() == 1 {
        return run_query(&seg[0], fields);
    }
    Box::new(BooleanQuery::new(
        seg.iter().map(|run| (Occur::Must, run_query(run, fields))).collect(),
    ))
}

fn build_query(text: &str, fields: &[(Field, f32)]) -> (Box<dyn Query>, String) {
    let segments = parse_runs(text);
    let shape = query_shape(&segments);
    let mut musts: Vec<(Occur, Box<dyn Query>)> = Vec::with_capacity(segments.len());
    for seg in &segments {
        musts.push((Occur::Must, segment_query(seg, fields)));
    }
    let query: Box<dyn Query> = match musts.len() {
        0 => Box::new(EmptyQuery),
        1 => musts.pop().unwrap().1,
        _ => Box::new(BooleanQuery::new(musts)),
    };
    (query, shape)
}

// ---------------------------------------------------------------------------------------------
// Deterministic synthetic corpus
// ---------------------------------------------------------------------------------------------

/// 64-bit LCG (numerical recipes constants). Deterministic, no external deps.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Rng(seed)
    }
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        if n == 0 {
            0
        } else {
            (self.next_u64() >> 33) as usize % n
        }
    }
}

struct Note {
    path: String,
    project: String,
    tags: Vec<String>,
    title: String,
    keywords: Vec<String>,
    keywords_display: String,
    created: String,
    updated: String,
    kind: String,
    body: String,
}

fn make_dates(i: usize) -> (String, String) {
    let month = 1 + (i % 12) as u32;
    let day = 1 + ((i / 12) % 28) as u32;
    let year = 2025 + ((i / 336) % 2) as u32;
    let created = format!("{:04}-{:02}-{:02}", year, month, day);
    let um = if month == 12 { 1 } else { month + 1 };
    let updated = format!("{:04}-{:02}-{:02}", year, um, day);
    (created, updated)
}

fn make_title(rng: &mut Rng, i: usize) -> String {
    if i % 100 < 15 {
        // High-frequency term also appears in 15% of titles, so it is not body-only.
        return "throughput 优化记录".to_string();
    }
    let n = 1 + rng.below(2);
    let mut parts: Vec<&str> = Vec::with_capacity(n);
    for _ in 0..n {
        if rng.below(100) < 60 {
            parts.push(CJK_4[rng.below(CJK_4.len())]);
        } else {
            parts.push(ENG_WORDS[rng.below(ENG_WORDS.len())]);
        }
    }
    parts.join("")
}

fn make_keywords(rng: &mut Rng) -> Vec<String> {
    let n = 2 + rng.below(3); // 2..=4
    let mut keywords = Vec::with_capacity(n);
    for _ in 0..n {
        if rng.below(100) < 55 {
            keywords.push(CJK_4[rng.below(CJK_4.len())].to_string());
        } else {
            keywords.push(ENG_WORDS[rng.below(ENG_WORDS.len())].to_string());
        }
    }
    keywords
}

fn chunk_is_cjk(s: &str) -> bool {
    s.chars().all(is_cjk)
}

fn pick_chunk(rng: &mut Rng) -> &'static str {
    let r = rng.below(100);
    if r < 45 {
        ENG_WORDS[rng.below(ENG_WORDS.len())]
    } else if r < 72 {
        CJK_4[rng.below(CJK_4.len())]
    } else if r < 87 {
        CJK_6[rng.below(CJK_6.len())]
    } else if r < 95 {
        CJK_2[rng.below(CJK_2.len())]
    } else {
        IDENTS[rng.below(IDENTS.len())]
    }
}

fn push_sentence(body: &mut String, chunk: &str, prev_cjk: &mut bool) {
    if !body.is_empty() {
        body.push('。');
    }
    body.push_str(chunk);
    *prev_cjk = chunk_is_cjk(chunk);
}

fn append_chunk(body: &mut String, chunk: &str, rng: &mut Rng, prev_cjk: &mut bool) {
    if !body.is_empty() {
        let sep = if *prev_cjk && chunk_is_cjk(chunk) {
            match rng.below(100) {
                0..=29 => "，",
                30..=59 => "", // CJK-CJK without separator: longer CJK runs (realistic bigrams)
                _ => " ",
            }
        } else {
            " "
        };
        body.push_str(sep);
    }
    body.push_str(chunk);
    *prev_cjk = chunk_is_cjk(chunk);
}

/// Body is built from isolated sample sentences (to guarantee query hits) plus a deterministic
/// mixture of English words, CJK 4/6/2-char phrases and identifiers, targeting ~600 B/note.
fn make_body(rng: &mut Rng, i: usize) -> String {
    let mut body = String::with_capacity(768);
    let mut prev_cjk = false;

    // High-frequency term: 50% of docs (mirrors the prototype's 28,385/50,000 hit worst case).
    if i % 1000 < 500 {
        push_sentence(&mut body, "throughput", &mut prev_cjk);
    }
    // Rare samples, exactly every 500th doc (100 docs at 50k, 4 docs at 2k).
    if i % 500 == 0 {
        push_sentence(&mut body, "GetNamedSecurityInfo", &mut prev_cjk);
    }
    if i % 500 == 1 {
        push_sentence(&mut body, "GORM连接池", &mut prev_cjk);
    }
    if i % 500 == 2 {
        push_sentence(&mut body, "v1.2.3", &mut prev_cjk);
    }
    if i % 500 == 3 {
        push_sentence(&mut body, "kb_store", &mut prev_cjk);
    }
    // 4-char CJK phrases.
    if i % 25 == 0 {
        push_sentence(&mut body, "缓存穿透", &mut prev_cjk);
    }
    if i % 40 == 0 {
        push_sentence(&mut body, "链路追踪", &mut prev_cjk);
    }
    // Common 2-char CJK bigram source (`连接`): 20% of docs.
    if i % 5 == 0 {
        push_sentence(&mut body, "数据库连接", &mut prev_cjk);
    }

    let target = 380 + rng.below(120);
    while body.len() < target {
        let chunk = pick_chunk(rng);
        append_chunk(&mut body, chunk, rng, &mut prev_cjk);
    }
    body
}

fn make_note(i: usize, seed: u64) -> Note {
    let mut rng = Rng::new(seed ^ (i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15));
    let project = PROJECTS[rng.below(PROJECTS.len())];
    let mut tags: Vec<String> = Vec::new();
    let n_tags = 1 + rng.below(3);
    for _ in 0..n_tags {
        let tag = TAGS[rng.below(TAGS.len())];
        if !tags.iter().any(|existing| existing.as_str() == tag) {
            tags.push(tag.to_string());
        }
    }
    let kind = if i % 97 == 0 {
        "kb"
    } else if i % 89 == 0 {
        "secret"
    } else {
        "note"
    };
    let title = make_title(&mut rng, i);
    let keywords = make_keywords(&mut rng);
    let keywords_display = keywords.join("\n"); // §5.6: keywords_display is `\n` separated
    let body = make_body(&mut rng, i);
    let (created, updated) = make_dates(i);
    let path = format!(
        "notes/{}/{}-{}/{:05}.md",
        project,
        &created[0..4],
        &created[5..7],
        i
    );
    Note {
        path,
        project: project.to_string(),
        tags,
        title,
        keywords_display,
        keywords,
        created,
        updated,
        kind: kind.to_string(),
        body,
    }
}

/// Corpus bytes = rendered note source bytes (frontmatter + body), same definition as the
/// prototype's "raw note source bytes" denominator.
fn render_note(note: &Note) -> String {
    format!(
        "---\ntitle: {}\nproject: {}\ntags: [{}]\ntype: {}\ncreated: {}\nupdated: {}\nkeywords: [{}]\n---\n{}\n",
        note.title,
        note.project,
        note.tags.join(", "),
        note.kind,
        note.created,
        note.updated,
        note.keywords.join(", "),
        note.body
    )
}

fn generate_corpus(docs: usize, seed: u64) -> (Vec<Note>, u64) {
    let mut notes = Vec::with_capacity(docs);
    let mut corpus_bytes: u64 = 0;
    for i in 0..docs {
        let note = make_note(i, seed);
        corpus_bytes += render_note(&note).len() as u64;
        notes.push(note);
    }
    (notes, corpus_bytes)
}

// ---------------------------------------------------------------------------------------------
// Index build
// ---------------------------------------------------------------------------------------------

struct BuildStats {
    build_ms: f64,
    write_ms: f64,
    preprocess_ms: f64,
    merge_ms: f64,
    segments_before_merge: usize,
    segments: usize,
    index_bytes: u64,
    index_bytes_before_merge: u64,
    index_files: usize,
}

fn build_index(
    notes: &[Note],
    fields: &Fields,
    schema: &Schema,
    index_dir: &Path,
    commit_every: usize,
    writer_threads: usize,
    writer_budget: usize,
) -> Result<(Index, BuildStats), Box<dyn std::error::Error>> {
    fs::create_dir_all(index_dir)?;
    let index = Index::create_in_dir(index_dir, schema.clone())?;
    let mut writer: IndexWriter = index.writer_with_num_threads(writer_threads, writer_budget)?;

    let start = Instant::now();
    let mut preprocess_ns: u128 = 0;
    let mut added: usize = 0;
    for note in notes {
        let t = Instant::now();
        let title_tokens = preprocess_to_string(&note.title);
        let keyword_tokens = preprocess_to_string(&note.keywords_display);
        let body_tokens = preprocess_to_string(&note.body);
        preprocess_ns += t.elapsed().as_nanos();

        let mut doc = TantivyDocument::new();
        doc.add_text(fields.path, &note.path);
        doc.add_text(fields.project, &note.project);
        for tag in &note.tags {
            doc.add_text(fields.tags, tag); // multi-valued
        }
        doc.add_text(fields.title_display, &note.title);
        doc.add_text(fields.keywords_display, &note.keywords_display);
        doc.add_text(fields.created, &note.created);
        doc.add_text(fields.updated, &note.updated);
        doc.add_text(fields.kind, &note.kind);
        doc.add_text(fields.title, title_tokens);
        doc.add_text(fields.keywords, keyword_tokens);
        doc.add_text(fields.body, body_tokens);

        writer.add_document(doc)?;
        added += 1;
        if added % commit_every == 0 {
            writer.commit()?;
        }
    }
    writer.commit()?;
    let write_ms = start.elapsed().as_secs_f64() * 1000.0;

    let segments_before_merge = index.searchable_segment_ids()?.len();
    let (index_bytes_before_merge, _) = dir_bytes(index_dir)?;

    // Explicit merge to 1 segment (per P0 plan; §5.6 merge policy expects ≤ index.maxSegments).
    let merge_start = Instant::now();
    if segments_before_merge > 1 {
        let ids = index.searchable_segment_ids()?;
        writer.merge(&ids).wait()?;
    }
    writer.commit()?;
    writer.wait_merging_threads()?; // only allowed at rebuild end / shutdown
    let merge_ms = merge_start.elapsed().as_secs_f64() * 1000.0;
    let build_ms = start.elapsed().as_secs_f64() * 1000.0;

    let segments = index.searchable_segment_ids()?.len();
    let (index_bytes, index_files) = dir_bytes(index_dir)?;
    Ok((
        index,
        BuildStats {
            build_ms,
            write_ms,
            preprocess_ms: preprocess_ns as f64 / 1_000_000.0,
            merge_ms,
            segments_before_merge,
            segments,
            index_bytes,
            index_bytes_before_merge,
            index_files,
        },
    ))
}

/// Sum of regular-file bytes and file count under a directory (recursive).
fn dir_bytes(path: &Path) -> std::io::Result<(u64, usize)> {
    let mut total: u64 = 0;
    let mut files: usize = 0;
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let meta = entry.metadata()?;
            if meta.is_dir() {
                stack.push(entry.path());
            } else if meta.is_file() {
                total += meta.len();
                files += 1;
            }
        }
    }
    Ok((total, files))
}

// ---------------------------------------------------------------------------------------------
// Query benchmark
// ---------------------------------------------------------------------------------------------

struct QueryStat {
    name: String,
    shape: String,
    p50: f64,
    p95: f64,
    p50_with_count: f64,
    p95_with_count: f64,
    total_hits: u64,
    top_docs_hits: usize,
    avg_iterations: f64,
    samples: usize,
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((p / 100.0) * sorted.len() as f64).ceil() as usize;
    let idx = idx.saturating_sub(1).min(sorted.len() - 1);
    sorted[idx]
}

/// Per query: `totalHits` from a Count collector, then adaptive-batch latency sampling
/// (each sample = tight loop of TopDocs(limit=20) until >= target ms; report per-iteration mean).
/// Also samples TopDocs+Count together, because §6.4 does two searches per query.
fn bench_query(
    searcher: &Searcher,
    name: &str,
    shape: &str,
    query: &dyn Query,
    samples: usize,
    target: Duration,
) -> Result<QueryStat, Box<dyn std::error::Error>> {
    let total_hits = searcher.search(query, &Count)? as u64;
    let top = searcher.search(query, &TopDocs::with_limit(QUERY_LIMIT).order_by_score())?;
    let top_docs_hits = top.len();

    // Warm up caches / segment readers (not measured).
    for _ in 0..3 {
        let _ = searcher.search(query, &TopDocs::with_limit(QUERY_LIMIT).order_by_score())?;
    }

    let mut plain: Vec<f64> = Vec::with_capacity(samples);
    let mut with_count: Vec<f64> = Vec::with_capacity(samples);
    let mut iterations_total: u64 = 0;
    for _ in 0..samples {
        let t = Instant::now();
        let mut iters: u64 = 0;
        loop {
            let _ = searcher.search(query, &TopDocs::with_limit(QUERY_LIMIT).order_by_score())?;
            iters += 1;
            if iters >= MIN_ITERATIONS_PER_SAMPLE && t.elapsed() >= target {
                break;
            }
        }
        plain.push(t.elapsed().as_secs_f64() * 1000.0 / iters as f64);
        iterations_total += iters;

        let t = Instant::now();
        let mut iters: u64 = 0;
        loop {
            let _ = searcher.search(query, &TopDocs::with_limit(QUERY_LIMIT).order_by_score())?;
            let _ = searcher.search(query, &Count)?;
            iters += 1;
            if iters >= MIN_ITERATIONS_PER_SAMPLE && t.elapsed() >= target {
                break;
            }
        }
        with_count.push(t.elapsed().as_secs_f64() * 1000.0 / iters as f64);
    }
    plain.sort_by(|a, b| a.partial_cmp(b).unwrap());
    with_count.sort_by(|a, b| a.partial_cmp(b).unwrap());

    Ok(QueryStat {
        name: name.to_string(),
        shape: shape.to_string(),
        p50: percentile(&plain, 50.0),
        p95: percentile(&plain, 95.0),
        p50_with_count: percentile(&with_count, 50.0),
        p95_with_count: percentile(&with_count, 95.0),
        total_hits,
        top_docs_hits,
        avg_iterations: iterations_total as f64 / samples.max(1) as f64,
        samples,
    })
}

// ---------------------------------------------------------------------------------------------
// Process / environment introspection
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct Rss {
    rss_kb: u64,
    hwm_kb: u64,
}

fn first_number(s: &str) -> u64 {
    s.split_whitespace().next().and_then(|v| v.parse().ok()).unwrap_or(0)
}

/// Linux: read VmRSS / VmHWM from /proc/self/status (docs/architecture.md §9.3).
fn read_rss() -> Rss {
    let status = fs::read_to_string("/proc/self/status").unwrap_or_default();
    let mut rss_kb = 0;
    let mut hwm_kb = 0;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            rss_kb = first_number(rest);
        } else if let Some(rest) = line.strip_prefix("VmHWM:") {
            hwm_kb = first_number(rest);
        }
    }
    Rss { rss_kb, hwm_kb }
}

fn cmd_stdout(program: &str, args: &[&str]) -> Option<String> {
    Command::new(program)
        .args(args)
        .output()
        .ok()
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
}

fn env_info() -> Value {
    let rustc = cmd_stdout("rustc", &["--version"]).unwrap_or_else(|| "unknown".to_string());
    let os = fs::read_to_string("/etc/os-release")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|line| line.starts_with("PRETTY_NAME="))
                .map(|line| line.trim_start_matches("PRETTY_NAME=").trim_matches('"').to_string())
        })
        .unwrap_or_else(|| "unknown".to_string());
    let cpuinfo = fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
    let cpu = cpuinfo
        .lines()
        .find(|line| line.starts_with("model name"))
        .and_then(|line| line.split_once(':'))
        .map(|(_, v)| v.trim().to_string())
        .unwrap_or_else(|| "unknown".to_string());
    let cpu_count = cpuinfo.lines().filter(|line| line.starts_with("processor")).count();
    json!({
        "rustc": rustc,
        "cpu": cpu,
        "cpuCount": cpu_count,
        "os": os,
        "arch": std::env::consts::ARCH,
        "host": "WSL2 Ubuntu-22.04; sources on /mnt/e, target+index on ext4 (/tmp)",
    })
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn utc_now() -> String {
    cmd_stdout("date", &["-u", "+%Y-%m-%dT%H:%M:%SZ"]).unwrap_or_else(|| format!("unix:{}", unix_now()))
}

fn r2(x: f64) -> f64 {
    (x * 100.0).round() / 100.0
}

fn r4(x: f64) -> f64 {
    (x * 10_000.0).round() / 10_000.0
}

// ---------------------------------------------------------------------------------------------
// CLI
// ---------------------------------------------------------------------------------------------

struct Args {
    docs: usize,
    out: PathBuf,
    seed: u64,
    samples: usize,
    target_ms: u64,
    index_dir: PathBuf,
    commit_every: usize,
    writer_threads: usize,
    writer_budget: usize,
    reps: usize,
}

fn next_val(argv: &[String], i: &mut usize, key: &str) -> Result<String, Box<dyn std::error::Error>> {
    *i += 1;
    argv.get(*i)
        .cloned()
        .ok_or_else(|| format!("missing value for {key}").into())
}

fn parse_args() -> Result<Args, Box<dyn std::error::Error>> {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let mut args = Args {
        docs: 2000,
        out: PathBuf::from("schema-bench.json"),
        seed: DEFAULT_SEED,
        samples: DEFAULT_SAMPLES,
        target_ms: DEFAULT_TARGET_MS,
        index_dir: PathBuf::new(),
        commit_every: COMMIT_EVERY,
        writer_threads: WRITER_THREADS,
        writer_budget: WRITER_BUDGET,
        reps: 1,
    };
    let mut i = 0usize;
    while i < argv.len() {
        let key = argv[i].clone();
        match key.as_str() {
            "--docs" => args.docs = next_val(&argv, &mut i, "--docs")?.parse()?,
            "--out" => args.out = PathBuf::from(next_val(&argv, &mut i, "--out")?),
            "--seed" => args.seed = next_val(&argv, &mut i, "--seed")?.parse()?,
            "--samples" => args.samples = next_val(&argv, &mut i, "--samples")?.parse()?,
            "--target-ms" => args.target_ms = next_val(&argv, &mut i, "--target-ms")?.parse()?,
            "--index-dir" => args.index_dir = PathBuf::from(next_val(&argv, &mut i, "--index-dir")?),
            "--commit-every" => args.commit_every = next_val(&argv, &mut i, "--commit-every")?.parse()?,
            "--reps" => args.reps = next_val(&argv, &mut i, "--reps")?.parse()?,
            "--writer-threads" => args.writer_threads = next_val(&argv, &mut i, "--writer-threads")?.parse()?,
            "--writer-budget-mb" => {
                let mb: usize = next_val(&argv, &mut i, "--writer-budget-mb")?.parse()?;
                args.writer_budget = mb * 1024 * 1024;
            }
            "--help" | "-h" => {
                println!(
                    "grain-schema-bench --docs N --out FILE [--seed N] [--samples N] [--target-ms N]\n\
                     \x20                 [--index-dir DIR] [--commit-every N] [--reps N]\n\
                     \x20                 [--writer-threads N] [--writer-budget-mb N]"
                );
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument: {other}").into()),
        }
        i += 1;
    }
    if args.docs == 0 {
        return Err("--docs must be > 0".into());
    }
    if args.samples < 3 {
        return Err("--samples must be >= 3".into());
    }
    if args.index_dir.as_os_str().is_empty() {
        args.index_dir = PathBuf::from(format!("/tmp/grain-bench-index-{}", args.docs));
    }
    Ok(args)
}

// ---------------------------------------------------------------------------------------------
// main
// ---------------------------------------------------------------------------------------------

struct RepResult {
    rep: usize,
    index_dir: PathBuf,
    corpus_bytes: u64,
    gen_ms: f64,
    build: BuildStats,
    queries: Vec<QueryStat>,
    rss_before_build: Rss,
    rss_after_build: Rss,
    rss_after_query: Rss,
    docs_indexed: u64,
    zero_hits: Vec<String>,
}

/// One full rep: deterministic corpus -> build index -> query benchmark + RSS samples.
fn run_rep(
    rep: usize,
    fields: &Fields,
    schema: &Schema,
    args: &Args,
) -> Result<RepResult, Box<dyn std::error::Error>> {
    let index_dir = PathBuf::from(format!("{}-rep{rep}", args.index_dir.display()));
    if index_dir.exists() {
        fs::remove_dir_all(&index_dir)?;
    }

    let gen_start = Instant::now();
    let (notes, corpus_bytes) = generate_corpus(args.docs, args.seed);
    let gen_ms = gen_start.elapsed().as_secs_f64() * 1000.0;
    let rss_before_build = read_rss();
    println!(
        "  corpus: {} docs, {} bytes ({:.1} B/doc), gen {:.1} ms",
        args.docs,
        corpus_bytes,
        corpus_bytes as f64 / args.docs as f64,
        gen_ms
    );

    let (index, build) = build_index(
        &notes,
        fields,
        schema,
        &index_dir,
        args.commit_every,
        args.writer_threads,
        args.writer_budget,
    )?;
    let rss_after_build = read_rss();
    drop(notes); // query-phase RSS must not include the in-memory synthetic corpus
    println!(
        "  build: {:.1} ms ({:.4} ms/doc) | preprocess {:.1} ms | merge {:.1} ms | segments {} -> {} | index {} B ({} files, {:.4} x corpus)",
        build.build_ms,
        build.build_ms / args.docs as f64,
        build.preprocess_ms,
        build.merge_ms,
        build.segments_before_merge,
        build.segments,
        build.index_bytes,
        build.index_files,
        build.index_bytes as f64 / corpus_bytes as f64
    );

    let reader = index.reader()?;
    let searcher = reader.searcher();
    let docs_indexed = searcher.num_docs();
    let cfields = content_fields(fields);
    let mut queries: Vec<QueryStat> = Vec::with_capacity(QUERIES.len());
    let mut zero_hits: Vec<String> = Vec::new();
    for name in QUERIES {
        let (query, shape) = build_query(name, &cfields);
        let stat = bench_query(
            &searcher,
            name,
            &shape,
            query.as_ref(),
            args.samples,
            Duration::from_millis(args.target_ms),
        )?;
        if stat.total_hits == 0 {
            zero_hits.push(name.to_string());
        }
        println!(
            "  [rep{rep}] {:<20} hits={:<6} p50={:.4} ms p95={:.4} ms | +Count p50={:.4} p95={:.4} | {shape}",
            stat.name,
            stat.total_hits,
            stat.p50,
            stat.p95,
            stat.p50_with_count,
            stat.p95_with_count
        );
        queries.push(stat);
    }
    let rss_after_query = read_rss();

    Ok(RepResult {
        rep,
        index_dir,
        corpus_bytes,
        gen_ms,
        build,
        queries,
        rss_before_build,
        rss_after_build,
        rss_after_query,
        docs_indexed,
        zero_hits,
    })
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let args = parse_args()?;
    let wall_start = Instant::now();
    println!("== grain preflight: design-schema bench (docs/architecture.md §5.6) ==");
    println!(
        "docs={} seed={} samples={} targetMs/sample={} reps={} commitEvery={} writerThreads={} writerBudgetMB={} indexDir={}",
        args.docs,
        args.seed,
        args.samples,
        args.target_ms,
        args.reps,
        args.commit_every,
        args.writer_threads,
        args.writer_budget / (1024 * 1024),
        args.index_dir.display()
    );

    // ---- preprocessing self-check (also archived in the JSON) ----
    let examples = ["缓存穿透", "GetNamedSecurityInfo", "kb_store", "v1.2.3", "GORM连接池", "连接", "C++", "ＡＢＣ１２３"];
    let mut example_json: Vec<Value> = Vec::new();
    for ex in examples {
        let tokens = preprocess_to_string(ex);
        let shape = query_shape(&parse_runs(ex));
        println!("  preprocess({ex:?}) -> {tokens:?}   query={shape}");
        example_json.push(json!({"input": ex, "tokens": tokens, "queryShape": shape}));
    }

    // ---- schema (design schema v1) ----
    let (schema, fields) = build_schema();
    let schema_checks = validate_schema(&schema, &fields);
    println!(
        "schema: {} fields (8 STRING+STORED incl. multi-value tags; 3 TEXT+WithFreqsAndPositions, not stored)",
        schema.num_fields()
    );

    // ---- reps: each rep regenerates the deterministic corpus and rebuilds from scratch ----
    let mut reps: Vec<RepResult> = Vec::with_capacity(args.reps);
    for rep in 0..args.reps {
        println!("-- rep {}/{} --", rep + 1, args.reps);
        reps.push(run_rep(rep, &fields, &schema, &args)?);
    }

    // Median rep by build wall time (docs/feasibility-report.md §7 #1 asks for 3 runs, median):
    // a single transient WSL hiccup then cannot decide the reported p95 / build time.
    let mut order: Vec<usize> = (0..reps.len()).collect();
    order.sort_by(|&a, &b| reps[a].build.build_ms.partial_cmp(&reps[b].build.build_ms).unwrap());
    let median_idx = order[reps.len() / 2];
    let m = &reps[median_idx];
    let stats = &m.build;
    let corpus_bytes = m.corpus_bytes;
    let gen_ms = m.gen_ms;
    let docs_indexed = m.docs_indexed;
    let query_stats = &m.queries;
    let rss_before_build = m.rss_before_build;
    let rss_after_build = m.rss_after_build;
    let rss_after_query = m.rss_after_query;
    let index_ratio = stats.index_bytes as f64 / corpus_bytes as f64;
    println!(
        "median rep = rep{} of {} (selected by buildMs {:.1} ms): index {:.4} x corpus, segments {} -> {}",
        m.rep,
        reps.len(),
        stats.build_ms,
        index_ratio,
        stats.segments_before_merge,
        stats.segments
    );

    let term_query_2char_cjk = query_stats
        .iter()
        .find(|s| s.name == "连接")
        .map(|s| s.shape.contains("cjk-term"))
        .unwrap_or(false);
    let all_zero: Vec<String> = reps.iter().flat_map(|r| r.zero_hits.iter().cloned()).collect();
    let all_docs_ok = reps.iter().all(|r| r.docs_indexed == args.docs as u64);
    let all_merged = reps.iter().all(|r| r.build.segments == 1);

    // ---- result JSON (top level = median rep; every rep archived under "reps") ----
    let queries_json: Vec<Value> = query_stats
        .iter()
        .map(|s| {
            json!({
                "name": s.name,
                "shape": s.shape,
                "topDocsHits": s.top_docs_hits,
                "totalHits": s.total_hits,
                "p50Ms": r4(s.p50),
                "p95Ms": r4(s.p95),
                "p50MsWithCount": r4(s.p50_with_count),
                "p95MsWithCount": r4(s.p95_with_count),
                "avgIterationsPerSample": r2(s.avg_iterations),
                "samples": s.samples,
            })
        })
        .collect();

    let reps_json: Vec<Value> = reps
        .iter()
        .map(|r| {
            json!({
                "rep": r.rep,
                "indexDir": r.index_dir.display().to_string(),
                "corpusBytes": r.corpus_bytes,
                "genMs": r2(r.gen_ms),
                "buildMs": r2(r.build.build_ms),
                "preprocessMs": r2(r.build.preprocess_ms),
                "mergeMs": r2(r.build.merge_ms),
                "indexBytes": r.build.index_bytes,
                "indexBytesPerCorpusByte": r4(r.build.index_bytes as f64 / r.corpus_bytes as f64),
                "segmentsBeforeMerge": r.build.segments_before_merge,
                "segments": r.build.segments,
                "docsIndexed": r.docs_indexed,
                "rssKb": {
                    "beforeBuild": r.rss_before_build.rss_kb,
                    "afterBuild": r.rss_after_build.rss_kb,
                    "afterQuery": r.rss_after_query.rss_kb
                },
                "rssHwmKb": {
                    "beforeBuild": r.rss_before_build.hwm_kb,
                    "afterBuild": r.rss_after_build.hwm_kb,
                    "afterQuery": r.rss_after_query.hwm_kb
                },
                "queries": r.queries.iter().map(|q| json!({
                    "name": q.name,
                    "totalHits": q.total_hits,
                    "p50Ms": r4(q.p50),
                    "p95Ms": r4(q.p95),
                    "p50MsWithCount": r4(q.p50_with_count),
                    "p95MsWithCount": r4(q.p95_with_count),
                })).collect::<Vec<Value>>(),
            })
        })
        .collect();

    let result = json!({
        "v": 1,
        "note": "synthetic corpus; design schema v1; WSL4vCPU",
        "corpusKind": "synthetic",
        "designSchema": "docs/architecture.md §5.6: 11 fields = 8 STRING+STORED (path/project/tags/title_display/keywords_display/created/updated/type; tags multi-value) + 3 TEXT+WithFreqsAndPositions not stored (title/keywords/body); whitespace tokenizer on preprocessed tokens",
        "docs": args.docs,
        "docsIndexed": docs_indexed,
        "corpusBytes": corpus_bytes,
        "corpusBytesPerDoc": r2(corpus_bytes as f64 / args.docs as f64),
        "corpusDefinition": "rendered note source bytes = frontmatter (title/project/tags/type/created/updated/keywords) + '---' + body + newline (same definition as the prototype's raw note source bytes)",
        "indexBytes": stats.index_bytes,
        "indexBytesPerCorpusByte": r4(index_ratio),
        "indexBytesPerDoc": r2(stats.index_bytes as f64 / args.docs as f64),
        "indexFileCount": stats.index_files,
        "buildMs": r2(stats.build_ms),
        "buildMsPerDoc": r4(stats.build_ms / args.docs as f64),
        "writeMs": r2(stats.write_ms),
        "preprocessMs": r2(stats.preprocess_ms),
        "preprocessShare": r4(stats.preprocess_ms / stats.build_ms),
        "mergeMs": r2(stats.merge_ms),
        "genMs": r2(gen_ms),
        "segments": stats.segments,
        "segmentsBeforeMerge": stats.segments_before_merge,
        "indexBytesBeforeMerge": stats.index_bytes_before_merge,
        "schemaFieldCount": schema.num_fields(),
        "storedFieldCount": 8,
        "positionsTextFieldCount": 3,
        "builtWith": {
            "nfkc": true,
            "asciiIdentifierSplit": true,
            "cjkBigram": true,
            "tokenizer": "whitespace",
            "fieldWeights": {"title": TITLE_BOOST, "keywords": KEYWORDS_BOOST, "body": BODY_BOOST},
            "tagsScoring": false,
            "tagsFilterOnly": true
        },
        "generatedSeed": args.seed,
        "queryLimit": QUERY_LIMIT,
        "queries": queries_json,
        "querySampling": {
            "samples": args.samples,
            "targetPerSampleMs": args.target_ms,
            "minIterationsPerSample": MIN_ITERATIONS_PER_SAMPLE,
            "method": "adaptive batch: tight TopDocs(limit=20) loop until each sample >= target ms (and >= 5 iterations); latency per sample = elapsed/iterations; p50/p95 over samples (nearest-rank)",
            "tagsInScoringPath": false,
            "asciiPrefixExpansion": "not exercised (tantivy 0.27 has no PrefixQuery; design allows PhrasePrefixQuery/RangeQuery; expected term-dict scan cost not measured)"
        },
        "repsCount": args.reps,
        "medianRep": {
            "index": median_idx,
            "rep": m.rep,
            "selectedBy": "median buildMs across reps (docs/feasibility-report.md §7 #1: 3 runs, median)"
        },
        "reps": reps_json,
        "rssKb": {
            "beforeBuild": rss_before_build.rss_kb,
            "afterBuild": rss_after_build.rss_kb,
            "afterQuery": rss_after_query.rss_kb
        },
        "rssHwmKb": {
            "beforeBuild": rss_before_build.hwm_kb,
            "afterBuild": rss_after_build.hwm_kb,
            "afterQuery": rss_after_query.hwm_kb
        },
        "rssNote": "VmRSS/VmHWM from /proc/self/status (Linux). beforeBuild/afterBuild include the in-memory synthetic corpus (≈corpusBytes + Vec overhead) because this harness generates it; a real daemon rebuild streams from object storage. afterQuery measures after the corpus Vec was dropped, but still includes allocator/mmap memory retained by the rebuild writer, so it is NOT the daemon steady-state number of §9.1. Tantivy index pages are mmap page cache and belong to VmRSS only once touched.",
        "indexSettings": {
            "directory": "MmapDirectory",
            "indexDir": m.index_dir.display().to_string(),
            "writerThreads": args.writer_threads,
            "writerBudgetBytes": args.writer_budget,
            "commitEveryDocs": args.commit_every,
            "mergedToOneSegment": all_merged
        },
        "env": env_info(),
        "timingDefinition": "buildMs = wall time from Index::create_in_dir through final commit after explicit merge-to-1-segment and wait_merging_threads (includes preprocessing and per-1000-doc commits); mergeMs = tail merge portion; writeMs = add_document + commits before merge",
        "checks": {
            "schema": schema_checks,
            "schemaFieldCountIsEleven": schema.num_fields() == 11,
            "docCountMatches": all_docs_ok,
            "segmentsAfterMergeIsOne": all_merged,
            "twoCharCjkQueryUsesTermQuery": term_query_2char_cjk,
            "zeroHitQueries": all_zero,
        },
        "preprocessExamples": example_json,
        "wallMs": r2(wall_start.elapsed().as_secs_f64() * 1000.0),
        "builtAtUnix": unix_now(),
        "builtAtUtc": utc_now(),
    });

    if let Some(parent) = args.out.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let mut file = File::create(&args.out)?;
    serde_json::to_writer_pretty(&mut file, &result)?;
    file.write_all(b"\n")?;
    println!("wrote {}", args.out.display());
    println!(
        "RSS (median rep): beforeBuild={} kB afterBuild={} kB afterQuery={} kB | HWM afterBuild={} kB",
        rss_before_build.rss_kb, rss_after_build.rss_kb, rss_after_query.rss_kb, rss_after_build.hwm_kb
    );

    // ---- honest failure: zero hits in any required query / doc count mismatch / schema drift /
    //      segments not merged / the 2-char CJK query did not become a TermQuery ----
    if !all_zero.is_empty() || !all_docs_ok || !term_query_2char_cjk || !all_merged {
        eprintln!(
            "FAIL: zeroHits={all_zero:?} docsOk={all_docs_ok} termQuery2CharCjk={term_query_2char_cjk} merged={all_merged}"
        );
        std::process::exit(2);
    }
    Ok(())
}


fn main() {
    if let Err(err) = run() {
        eprintln!("ERROR: {err}");
        std::process::exit(1);
    }
}

// ---------------------------------------------------------------------------------------------
// Unit tests (self-check of §5.6.1 preprocessing + §6.4 query-shape guards)
// ---------------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preprocess_cjk_bigrams() {
        assert_eq!(preprocess_to_string("缓存穿透"), "缓存 存穿 穿透");
        assert_eq!(preprocess_to_string("数据库连接"), "数据 据库 库连 连接");
        // 1-char run stays a single char token
        assert_eq!(preprocess_to_string("库"), "库");
        // 2-char run = exactly 1 bigram (this is the TermQuery case)
        assert_eq!(preprocess_to_string("连接"), "连接");
        // punctuation breaks the CJK run (known phrase-recall limitation, §5.6.1)
        assert_eq!(preprocess_to_string("缓存，穿透"), "缓存 穿透");
    }

    #[test]
    fn preprocess_identifiers() {
        assert_eq!(
            preprocess_to_string("GetNamedSecurityInfo"),
            "getnamedsecurityinfo get named security info"
        );
        assert_eq!(preprocess_to_string("kb_store"), "kb store");
        assert_eq!(preprocess_to_string("v1.2.3"), "v1 2 3");
        assert_eq!(preprocess_to_string("GORM连接池"), "gorm 连接 接池");
        assert_eq!(preprocess_to_string("C++"), "c");
        // NFKC: full-width -> ASCII, then lowercase
        assert_eq!(preprocess_to_string("ＡＢＣ１２３"), "abc123");
    }

    #[test]
    fn two_char_cjk_query_is_term_not_phrase() {
        let (schema, fields) = build_schema();
        validate_schema(&schema, &fields);
        assert_eq!(schema.num_fields(), 11);
        let cfields = content_fields(&fields);
        // Building this query must not panic: PhraseQuery::new asserts terms.len() > 1 in 0.27.
        let (_, shape) = build_query("连接", &cfields);
        assert!(shape.starts_with("cjk-term(连接)"), "shape was {shape}");
        // >=3 char CJK becomes a phrase of bigrams
        let (_, shape) = build_query("缓存穿透", &cfields);
        assert_eq!(shape, "cjk-phrase(缓存,存穿,穿透)");
        // mixed query = AND of runs
        let (_, shape) = build_query("GORM连接池", &cfields);
        assert_eq!(shape, "ascii-term(gorm) & cjk-phrase(连接,接池)");
        // separator identifier = phrase; camel = whole + parts AND
        assert_eq!(build_query("kb_store", &cfields).1, "sep-phrase(kb,store)");
        assert_eq!(build_query("v1.2.3", &cfields).1, "sep-phrase(v1,2,3)");
        assert_eq!(
            build_query("GetNamedSecurityInfo", &cfields).1,
            "camel-and(getnamedsecurityinfo,get,named,security,info)"
        );
    }

    #[test]
    fn corpus_is_deterministic_and_has_all_query_samples() {
        let (a, bytes_a) = generate_corpus(64, DEFAULT_SEED);
        let (b, bytes_b) = generate_corpus(64, DEFAULT_SEED);
        assert_eq!(bytes_a, bytes_b);
        assert_eq!(a.len(), 64);
        for (x, y) in a.iter().zip(b.iter()) {
            assert_eq!(x.path, y.path);
            assert_eq!(x.body, y.body);
        }
        // doc 0 gets GetNamedSecurityInfo; docs 1..3 get the other rare samples.
        assert!(a[0].body.contains("GetNamedSecurityInfo"));
        assert!(a[1].body.contains("GORM连接池"));
        assert!(a[2].body.contains("v1.2.3"));
        assert!(a[3].body.contains("kb_store"));
        // `throughput` injected for i%1000<500, i.e. all 64 docs in this small sample.
        let hits = a
            .iter()
            .filter(|n| n.body.contains("throughput") || n.title.contains("throughput"))
            .count();
        assert_eq!(hits, 64);
    }
}
