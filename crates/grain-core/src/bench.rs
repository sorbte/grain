//! Built-in deterministic benchmark (`docs/architecture.md` §9.3).
//!
//! Uses only temporary directories and never touches user data. Emits the
//! versioned JSON schema v1; schema fields are only ever added, never removed.
//!
//! Measurement conditions (stated in the report's `notes`/`rssMethod` fields):
//! - deterministic synthetic corpus (LCG seeded by `seed`), or the operator's
//!   real Markdown corpus in read-only mode (`--corpus <dir>`, `§7.1`/§9.3): the
//!   corpus files are read (never copied/modified) and parsed with the same
//!   production frontmatter/index-doc path, and the report records only a
//!   provenance label, document count and byte count — never note content or
//!   absolute corpus paths;
//! - the real `§5.6` design schema via `index::IndexManager` (11 fields);
//! - query latency = main path only (`Count` + `TopDocs(limit=20)` + stored-field
//!   reads; snippet/object reads excluded), 10 fixed queries x 5 samples;
//! - `cliHotP50Ms` is a placeholder `0` until a daemon-based CLI measurement
//!   exists (this process-local bench cannot measure IPC round trips);
//! - object bytes are the raw bytes actually written into the temporary
//!   content-addressed object directory (`storage.zstdObjects=false` default).
//!   Real-corpus mode does not write objects (the corpus is never copied), so
//!   `objectBytes` is `0` there.
//!
//! Missing/unreadable/non-directory `--corpus` paths are rejected with
//! `E_INVALID` *before* any measurement work starts (`§7.1`).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::config::Settings;
use crate::error::{GrainError, Result};
use crate::index::{BuiltWith, IndexDoc, IndexHealth, IndexManager};
use crate::layout::{now_rfc3339, DataDir};
use crate::types::IndexHealthState;

const DEFAULT_SEED: u64 = 20261205;
const DEFAULT_DOCS: usize = 2_000;
const QUERY_LIMIT: usize = 20;
const QUERY_SAMPLES: usize = 5;
const QUERY_WARMUP: usize = 3;
const SAMPLE_QUERIES: [&str; 10] = [
    "连接",
    "数据库连接",
    "缓存穿透",
    "链路追踪",
    "throughput",
    "GetNamedSecurityInfo",
    "kb_store",
    "v1.2.3",
    "GORM连接池",
    "HTTP/2",
];
/// Default baseline tolerance **multiplier** (`§9.3`: baseline × 1.20).
///
/// The tolerance is a factor, never an absolute allowance: a metric is a
/// regression when `current > baseline × tolerance`. Any value `<= 1.0` is
/// invalid and rejected with `E_INVALID` instead of being silently replaced.
pub const DEFAULT_TOLERANCE: f64 = 1.20;
const TANTIVY_VERSION: &str = "0.27.0";

/// Options for `grain bench`.
#[derive(Debug, Clone)]
pub struct BenchOptions {
    pub docs: usize,
    pub seed: u64,
    pub out: Option<PathBuf>,
    pub baseline: Option<PathBuf>,
    /// Operator-supplied real Markdown corpus (`--corpus <dir>`, `§7.1`).
    ///
    /// When set, `docs`/`seed` are ignored and the corpus is used read-only: no
    /// file is created, modified or copied into the repository/data directory
    /// and the report never records note content or absolute corpus paths.
    pub corpus: Option<PathBuf>,
    /// Baseline comparison multiplier (`§9.3`, default 1.20). Must be finite
    /// and strictly greater than 1.0; invalid values yield `E_INVALID`.
    pub tolerance: f64,
    /// `--corpus-source-kind`: `synthetic`|`public`|`operator` provenance class
    /// (design D5, only-add JSON fields). Requires `--corpus` except for an
    /// explicit `synthetic`; `public` also requires a source label and a license
    /// note.
    pub source_kind: Option<String>,
    /// `--corpus-source-label`: human-readable corpus source label (<=200
    /// characters, no control characters).
    pub source_label: Option<String>,
    /// `--corpus-license-note`: license/usage note for the corpus (<=200
    /// characters, no control characters).
    pub license_note: Option<String>,
}

impl Default for BenchOptions {
    /// Defaults use the documented multiplier so a programmatically-built
    /// option set is valid; explicit invalid values are still rejected.
    fn default() -> Self {
        Self {
            docs: 0,
            seed: 0,
            out: None,
            baseline: None,
            corpus: None,
            tolerance: DEFAULT_TOLERANCE,
            source_kind: None,
            source_label: None,
            license_note: None,
        }
    }
}

/// Allowed provenance source classes (`§7.1`/§9.3, design D5).
pub const CORPUS_SOURCE_KINDS: [&str; 3] = ["synthetic", "public", "operator"];
/// Max characters for a provenance label/license note (paths/content excluded).
const MAX_CORPUS_PROVENANCE_CHARS: usize = 200;

/// Corpus provenance (`§7.1`/§9.3): synthetic vs real (public/operator) corpus.
///
/// Only aggregated metadata is recorded. In particular this never contains note
/// content or an absolute corpus path — `conditions` is a fixed description of
/// how the corpus was consumed, and `docs`/`bytes` are measured totals. The
/// `source_kind`/`source_label`/`license_note` fields are only-add provenance
/// (design D5); older reports without them still deserialize with defaults.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CorpusSource {
    /// `synthetic` (deterministic LCG corpus) or `real` (operator `--corpus`).
    pub kind: String,
    /// Provenance class: `synthetic`|`public`|`operator` (design D5).
    #[serde(default)]
    pub source_kind: String,
    /// Human-readable source label; never an absolute path or note content.
    #[serde(default)]
    pub source_label: String,
    /// License/usage note ("not recorded" when unknown).
    #[serde(default)]
    pub license_note: String,
    pub docs: usize,
    pub bytes: u64,
    pub conditions: String,
}

/// Benchmark report, schema v1 (`§9.3`). Fields may only be added.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BenchReport {
    pub v: u32,
    pub os: String,
    pub arch: String,
    pub rust_version: String,
    pub tantivy_version: String,
    pub docs: usize,
    pub seed: u64,
    pub corpus_bytes: u64,
    /// Tantivy index directory bytes (`index/<gen>/tantivy/`); the scan sidecar
    /// is reported separately in `sidecarBytes` (`§9.1` distinguishes them).
    pub index_bytes: u64,
    /// Bytes of the scan sidecar `index/<gen>/meta.db` (`notes_scan` + meta).
    #[serde(default)]
    pub sidecar_bytes: u64,
    /// Tantivy directory + sidecar bytes: the `§9.1` index/corpus numerator.
    #[serde(default)]
    pub index_total_bytes: u64,
    /// `indexTotalBytes / corpusBytes` (`§9.1` target ≤2.0×).
    #[serde(default)]
    pub index_total_ratio: f64,
    pub object_bytes: u64,
    pub insert_ms: u64,
    pub query_p50_ms: f64,
    pub query_p95_ms: f64,
    pub cli_hot_p50_ms: f64,
    pub rss_mb: f64,
    pub built_at: String,
    /// Segment count of the built generation (`§9.1` requires recording it).
    #[serde(default)]
    pub segments: usize,
    /// How RSS was measured (`§9.3` platform method).
    #[serde(default)]
    pub rss_method: String,
    /// Measurement conditions / caveats of this run.
    #[serde(default)]
    pub notes: String,
    /// Corpus provenance (`§7.1`): synthetic vs operator-supplied real corpus.
    /// Only added field — older schema-v1 reports deserialize with `None`.
    #[serde(default)]
    pub corpus_source: Option<CorpusSource>,
    /// Measured process boundary (`§9.3`): always `bench` for this report. The
    /// daemon steady-state RSS / CLI hot / startup-ready / commit-p95 numbers
    /// come from the independent daemon harness and MUST NOT be mixed with this
    /// process-local report.
    #[serde(default)]
    pub process_boundary: String,
    /// Raw query latency samples in milliseconds, in measurement order
    /// (`QUERY_SAMPLES` rounds x fixed queries); traceability for `queryP50Ms`/
    /// `queryP95Ms` (`§9.3` only-add field).
    #[serde(default)]
    pub samples: Vec<f64>,
    /// Medians derived from `samples` (`§9.3` only-add field):
    /// `{"queryP50Ms": .., "queryP95Ms": ..}`.
    #[serde(default)]
    pub medians: BTreeMap<String, f64>,
    #[serde(default)]
    pub regression: Vec<Regression>,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Regression {
    pub field: String,
    pub baseline: f64,
    pub current: f64,
    pub ratio: f64,
}

/// Validated corpus provenance after applying the documented defaults
/// (design D5). Resolution happens before measurement so invalid provenance
/// flags fail with `E_INVALID` without doing any benchmark work.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CorpusProvenance {
    /// Legacy `CorpusSource.kind`: `synthetic` or `real`.
    kind: String,
    source_kind: String,
    source_label: String,
    license_note: String,
}

/// Resolve/validate `--corpus-source-kind`/`--corpus-source-label`/
/// `--corpus-license-note` (design D5).
///
/// Rules:
/// - the only accepted kinds are `synthetic|public|operator`;
/// - real-corpus kinds (`public`/`operator`) require `--corpus`, and an explicit
///   `synthetic` kind is rejected together with `--corpus` (the synthetic run
///   has no operator corpus);
/// - `public` requires both a non-empty source label and license note;
/// - labels/license notes are trimmed, non-empty, <=200 characters and free of
///   control characters, and are never derived from paths or content.
fn resolve_corpus_provenance(options: &BenchOptions, has_corpus: bool) -> Result<CorpusProvenance> {
    if let Some(kind) = options.source_kind.as_deref() {
        if !CORPUS_SOURCE_KINDS.contains(&kind) {
            return Err(GrainError::invalid_field(
                "corpus-source-kind",
                "corpus-source-kind 必须是 synthetic|public|operator 之一",
            ));
        }
    }
    let source_kind = match options.source_kind.as_deref() {
        Some(kind) => kind.to_string(),
        None if has_corpus => "operator".to_string(),
        None => "synthetic".to_string(),
    };
    if !has_corpus {
        if source_kind != "synthetic" {
            return Err(GrainError::invalid_field(
                "corpus-source-kind",
                "corpus-source-kind=public|operator 需要 --corpus 只读语料",
            ));
        }
        if options.source_label.is_some() || options.license_note.is_some() {
            return Err(GrainError::invalid_field(
                "corpus-source-label",
                "corpus-source-label/corpus-license-note 仅在 --corpus 模式下有效",
            ));
        }
    } else if source_kind == "synthetic" {
        return Err(GrainError::invalid_field(
            "corpus-source-kind",
            "--corpus 模式的语料不是合成语料（synthetic）；请使用 public 或 operator",
        ));
    }

    let source_label = match options.source_label.as_deref() {
        Some(label) => Some(validate_corpus_provenance_text(
            "corpus-source-label",
            label,
        )?),
        None => None,
    };
    let license_note = match options.license_note.as_deref() {
        Some(note) => Some(validate_corpus_provenance_text(
            "corpus-license-note",
            note,
        )?),
        None => None,
    };
    if source_kind == "public" && (source_label.is_none() || license_note.is_none()) {
        return Err(GrainError::invalid_field(
            "corpus-source-kind",
            "corpus-source-kind=public 必须同时提供非空的 --corpus-source-label 与 --corpus-license-note",
        ));
    }

    let source_label = source_label.unwrap_or_else(|| {
        if source_kind == "synthetic" {
            "deterministic synthetic corpus".to_string()
        } else {
            "operator-supplied corpus".to_string()
        }
    });
    let license_note = license_note.unwrap_or_else(|| {
        if source_kind == "synthetic" {
            "synthetic".to_string()
        } else {
            "not recorded".to_string()
        }
    });
    Ok(CorpusProvenance {
        kind: if has_corpus { "real" } else { "synthetic" }.to_string(),
        source_kind,
        source_label,
        license_note,
    })
}

/// Validate one provenance text value: trimmed non-empty, <=200 characters and
/// no control characters. The error never echoes an absolute path.
fn validate_corpus_provenance_text(field: &str, value: &str) -> Result<String> {
    let text = value.trim();
    if text.is_empty() {
        return Err(GrainError::invalid_field(
            field,
            format!("{field} 不能为空"),
        ));
    }
    if text.chars().count() > MAX_CORPUS_PROVENANCE_CHARS {
        return Err(GrainError::invalid_field(
            field,
            format!("{field} 最多 {MAX_CORPUS_PROVENANCE_CHARS} 个字符"),
        ));
    }
    if let Some(control) = text.chars().find(|ch| ch.is_control()) {
        return Err(GrainError::invalid_field(
            field,
            format!("{field} 不能包含控制字符 U+{:04X}", control as u32),
        ));
    }
    Ok(text.to_string())
}

/// Run the benchmark, write the report when `out` is set, compare a baseline
/// when provided, and return the report.
///
/// `options.tolerance` is validated before any measurement work: it is a
/// comparison multiplier and values that cannot express one (`<= 1.0`, NaN,
/// infinity) are actionable `E_INVALID` errors. The old behavior of silently
/// replacing such values with 1.20 hid user mistakes (`§9.3`).
pub fn run(options: BenchOptions) -> Result<BenchReport> {
    let tolerance = validate_tolerance(options.tolerance)?;
    // Provenance flags are validated before any measurement work (design D5):
    // an invalid kind / missing public label+license is an actionable E_INVALID.
    let provenance = resolve_corpus_provenance(&options, options.corpus.is_some())?;
    // `--corpus` validation happens before any measurement work (`§7.1`): a
    // missing, unreadable or non-directory corpus is an actionable `E_INVALID`.
    let corpus = match &options.corpus {
        Some(root) => Some(plan_real_corpus(root)?),
        None => None,
    };
    let docs = if options.docs == 0 {
        DEFAULT_DOCS
    } else {
        options.docs
    };
    let seed = if options.seed == 0 {
        DEFAULT_SEED
    } else {
        options.seed
    };
    let temp = create_temp_dir()?;
    let outcome = run_inner(
        &temp,
        corpus.as_ref(),
        docs,
        seed,
        &options,
        tolerance,
        &provenance,
    );
    // Temporary data never outlives the benchmark (best effort on Windows where
    // mmap handles can delay deletion).
    let _ = fs::remove_dir_all(&temp);
    outcome
}

/// Real-corpus scan plan: the Markdown files to index plus their measured bytes.
///
/// Built and validated *before* any benchmark work starts; only relative paths
/// are kept for diagnostics so the corpus' absolute location cannot leak into
/// reports or error context (the report never records content/paths).
struct CorpusPlan {
    files: Vec<CorpusFile>,
    bytes: u64,
}

struct CorpusFile {
    /// Relative path used as the index document `path` (never absolute).
    relative: String,
    absolute: PathBuf,
}

/// Validate an operator-supplied `--corpus` directory and collect its Markdown
/// files without reading note content.
///
/// Layout: a Grain data directory (`<dir>/notes/**/*.md`) is accepted as well as
/// a plain directory tree of `.md` files. Files are only listed here; every file
/// is opened once to prove readability before the measurement starts. Missing,
/// unreadable, non-directory and empty corpora are `E_INVALID` (`§7.1`).
fn plan_real_corpus(root: &Path) -> Result<CorpusPlan> {
    let metadata = fs::metadata(root).map_err(|error| {
        GrainError::invalid_field(
            "corpus",
            format!(
                "语料目录不存在或不可读（bench --corpus 要求可读目录）：{}（{error}）",
                root.display()
            ),
        )
    })?;
    if !metadata.is_dir() {
        return Err(GrainError::invalid_field(
            "corpus",
            format!(
                "语料路径不是目录（bench --corpus 要求目录）：{}",
                root.display()
            ),
        ));
    }

    // A Grain data directory exposes its notes under `notes/`; scan only that
    // subtree so `.grain/`, trash and secrets are never traversed.
    let notes_dir = root.join("notes");
    let (scan_root, path_prefix) = if notes_dir.is_dir() {
        (notes_dir, "notes/")
    } else {
        (root.to_path_buf(), "")
    };

    let mut files = Vec::new();
    let mut bytes = 0u64;
    let mut stack = vec![scan_root.clone()];
    while let Some(directory) = stack.pop() {
        let entries = fs::read_dir(&directory).map_err(|error| {
            GrainError::invalid_field(
                "corpus",
                format!(
                    "语料目录不可读（测量前校验失败）：{}（{error}）",
                    root.display()
                ),
            )
        })?;
        for entry in entries {
            let entry = entry.map_err(|error| {
                GrainError::invalid_field(
                    "corpus",
                    format!("读取语料目录项失败（测量前校验）：{error}"),
                )
            })?;
            let file_type = entry.file_type().map_err(|error| {
                GrainError::invalid_field(
                    "corpus",
                    format!("读取语料文件类型失败（测量前校验）：{error}"),
                )
            })?;
            // Symlinks are not followed (`§8.6` path safety); hidden entries are
            // skipped so data-dir internals are never traversed.
            if file_type.is_symlink() {
                continue;
            }
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with('.') {
                continue;
            }
            if file_type.is_dir() {
                stack.push(entry.path());
                continue;
            }
            if !file_type.is_file() || !name.to_ascii_lowercase().ends_with(".md") {
                continue;
            }
            let absolute = entry.path();
            let relative = absolute
                .strip_prefix(&scan_root)
                .map(|path| path.to_string_lossy().replace('\\', "/"))
                .unwrap_or_else(|_| name.to_string());
            let relative = format!("{path_prefix}{relative}");
            let size = entry
                .metadata()
                .map_err(|error| {
                    GrainError::invalid_field(
                        "corpus",
                        format!(
                            "读取语料文件元数据失败（测量前校验，相对路径 {relative}）：{error}"
                        ),
                    )
                })?
                .len();
            // Prove readability up front: an unreadable corpus must fail with
            // `E_INVALID` before measurement, not mid-build.
            if let Err(error) = fs::File::open(&absolute) {
                return Err(GrainError::invalid_field(
                    "corpus",
                    format!("语料文件不可读（测量前校验，相对路径 {relative}）：{error}"),
                ));
            }
            bytes = bytes.saturating_add(size);
            files.push(CorpusFile { relative, absolute });
        }
    }
    // Deterministic index build order (also makes repeated runs comparable).
    files.sort_by(|left, right| left.relative.cmp(&right.relative));
    if files.is_empty() {
        return Err(GrainError::invalid_field(
            "corpus",
            format!(
                "语料目录中没有 Markdown (.md) 文件（bench --corpus 要求至少一篇）：{}",
                root.display()
            ),
        ));
    }
    Ok(CorpusPlan { files, bytes })
}

fn real_corpus_doc(file: &CorpusFile, settings: &Settings) -> Result<IndexDoc> {
    let bytes = fs::read(&file.absolute).map_err(|error| {
        GrainError::io_reason(
            "bench_corpus",
            format!("读取语料文件失败（相对路径 {}）：{error}", file.relative),
        )
    })?;
    crate::search::index_doc_for(&file.relative, &bytes, settings)
}

fn run_inner(
    temp: &Path,
    corpus: Option<&CorpusPlan>,
    docs: usize,
    seed: u64,
    options: &BenchOptions,
    tolerance: f64,
    provenance: &CorpusProvenance,
) -> Result<BenchReport> {
    let data_root = temp.join("data");
    fs::create_dir_all(&data_root)?;
    let data_dir = DataDir::resolve_with(Some(&data_root), None, None)?;
    data_dir.ensure_runtime()?;
    let settings = Settings::new();

    // Corpus source (`§9.3`): deterministic synthetic data, or the operator's
    // real Markdown corpus in read-only mode.
    let mut notes: Vec<BenchNote> = Vec::new();
    let corpus_docs = match corpus {
        Some(plan) => plan.files.len(),
        None => docs,
    };
    let corpus_bytes = match corpus {
        Some(plan) => plan.bytes,
        None => {
            let (generated, bytes) = generate_corpus(docs, seed);
            notes = generated;
            bytes
        }
    };

    // Write the same bytes to the content-addressed object store so
    // `objectBytes` is a measured number, not an estimate. Real-corpus mode
    // never copies note content (§7.1), so no object is written there.
    let object_bytes = if corpus.is_some() {
        0
    } else {
        let objects_root = data_dir.objects_dir();
        fs::create_dir_all(&objects_root)?;
        for note in &notes {
            let bytes = note.render();
            let sha256 = crate::objects::sha256_hex(bytes.as_bytes());
            let directory = objects_root.join(&sha256[..2]);
            fs::create_dir_all(&directory)?;
            fs::write(directory.join(&sha256), bytes.as_bytes())?;
        }
        dir_size(&objects_root)
    };

    // Build the design-schema generation through the production index manager.
    let index = IndexManager::open(&data_dir, &settings)?;
    let built_with = BuiltWith::from_settings(&settings);
    let generation = index.current_generation().unwrap_or(0).saturating_add(1);
    let insert_started = Instant::now();
    let info = if let Some(plan) = corpus {
        // Production parse/normalize path (`search::index_doc_for`); corpus
        // files are only read.
        index.build_generation_streaming(
            generation,
            built_with,
            &settings,
            plan.files
                .iter()
                .map(|file| real_corpus_doc(file, &settings)),
        )?
    } else {
        index.build_generation_streaming(
            generation,
            built_with,
            &settings,
            notes.iter().map(|note| Ok(note.to_index_doc(&settings))),
        )?
    };
    let insert_ms = insert_started.elapsed().as_millis() as u64;
    let mut health = IndexHealth::empty(built_with);
    health.state = IndexHealthState::Ok;
    health.doc_count = info.doc_count;
    health.segments = info.segments;
    health.last_rebuild_at = Some(now_rfc3339());
    health.last_rebuild_result = Some("ok".to_string());
    health.last_rebuild_duration_ms = Some(info.duration_ms);
    index.activate_generation(&info, &health)?;
    // The synthetic in-memory corpus is not part of steady-state RSS. The real
    // corpus was never held in memory (files are streamed one at a time).
    drop(notes);

    // Query latency: main path only, fixed query set, small fixed sample count.
    let mut queries = Vec::with_capacity(SAMPLE_QUERIES.len());
    for text in SAMPLE_QUERIES {
        queries.push(crate::search::build_main_query(&index, text, &settings)?);
    }
    for _ in 0..QUERY_WARMUP {
        for query in &queries {
            let _ = index.query_search(query.as_ref(), QUERY_LIMIT)?;
        }
    }
    let mut latencies = Vec::with_capacity(QUERY_SAMPLES * queries.len());
    for _ in 0..QUERY_SAMPLES {
        for query in &queries {
            let started = Instant::now();
            let (_, _hits) = index.query_search(query.as_ref(), QUERY_LIMIT)?;
            latencies.push(started.elapsed().as_secs_f64() * 1_000.0);
        }
    }
    // Keep the raw sample order for traceability, then sort a copy for the
    // percentiles (`§9.3` only-add `samples`/`medians` fields).
    let query_samples = latencies.clone();
    latencies.sort_by(|left, right| left.partial_cmp(right).unwrap_or(std::cmp::Ordering::Equal));
    let query_p50_ms = percentile(&latencies, 50.0);
    let query_p95_ms = percentile(&latencies, 95.0);

    // Index generation layout (`§5.6`/§5.13): `tantivy/` holds the Tantivy index,
    // `meta.db` the `notes_scan` sidecar. Both are measured on disk from the
    // generation this run built; nothing is estimated.
    let generation_dir = data_dir.index_generation_dir(info.generation);
    let tantivy_bytes = dir_size(&generation_dir.join("tantivy"));
    let sidecar_bytes = fs::metadata(generation_dir.join(crate::constants::INDEX_META_DB_NAME))
        .map(|metadata| metadata.len())
        .unwrap_or(0);
    let index_bytes = tantivy_bytes;
    let index_total_bytes = tantivy_bytes.saturating_add(sidecar_bytes);
    let index_total_ratio = if corpus_bytes > 0 {
        round4(index_total_bytes as f64 / corpus_bytes as f64)
    } else {
        0.0
    };
    let segments = index.segments();
    let (rss_kb, rss_method) = read_process_rss_kb();
    let rss_mb = (rss_kb as f64 / 1024.0 * 100.0).round() / 100.0;
    drop(index);

    let (conditions, notes_text) = match corpus {
        Some(_) if provenance.source_kind == "public" => (
            "publicly-available real Markdown corpus (source/license recorded in \
             sourceLabel/licenseNote), read-only: files are parsed with the production \
             frontmatter/index-doc path and never copied or modified; no note content or \
             absolute corpus path is recorded; objectBytes=0 because the corpus is not \
             copied into a temporary object store"
                .to_string(),
            "real public corpus, read-only; design schema v1 (11 fields); \
             queryP50/P95 = main path only (Count+TopDocs(limit=20)+stored reads, \
             10 fixed queries x 5 samples, snippet/object reads excluded; a corpus that \
             lacks a benchmark term simply returns no hits); cliHotP50Ms not measured \
             in-process (reported as 0 until a daemon-based measurement exists); \
             objectBytes=0 (real corpus is not copied into a temporary object store); \
             indexBytes = Tantivy directory only; sidecarBytes = measured \
             index/<gen>/meta.db bytes (notes_scan + meta); indexTotalBytes = \
             Tantivy directory + meta.db; indexTotalRatio = indexTotalBytes/corpusBytes \
             (all read from the generation directory this run built); \
             Windows RSS is approximated via Get-Process WorkingSet64 because \
             GetProcessMemoryInfo is not exposed by the enabled windows-sys features"
                .to_string(),
        ),
        Some(_) => (
            "operator-supplied real Markdown corpus, read-only: files are \
             parsed with the production frontmatter/index-doc path and never \
             copied or modified; no note content or absolute corpus path is \
             recorded; objectBytes=0 because the corpus is not copied into a \
             temporary object store"
                .to_string(),
            "real operator corpus, read-only; design schema v1 (11 fields); \
             queryP50/P95 = main path only (Count+TopDocs(limit=20)+stored reads, \
             10 fixed queries x 5 samples, snippet/object reads excluded; a corpus that \
             lacks a benchmark term simply returns no hits); cliHotP50Ms not measured \
             in-process (reported as 0 until a daemon-based measurement exists); \
             objectBytes=0 (real corpus is not copied into a temporary object store); \
             indexBytes = Tantivy directory only; sidecarBytes = measured \
             index/<gen>/meta.db bytes (notes_scan + meta); indexTotalBytes = \
             Tantivy directory + meta.db; indexTotalRatio = indexTotalBytes/corpusBytes \
             (all read from the generation directory this run built); \
             Windows RSS is approximated via Get-Process WorkingSet64 because \
             GetProcessMemoryInfo is not exposed by the enabled windows-sys features"
                .to_string(),
        ),
        None => (
            "deterministic synthetic corpus (64-bit LCG seeded by `seed`); \
             no user data is read"
                .to_string(),
            "synthetic deterministic corpus; design schema v1 (11 fields); \
             queryP50/P95 = main path only (Count+TopDocs(limit=20)+stored reads, \
             10 fixed queries x 5 samples, snippet/object reads excluded); \
             cliHotP50Ms not measured in-process (reported as 0 until a daemon-based \
             measurement exists); objectBytes = raw object files written to the \
             temporary object store (storage.zstdObjects=false); \
             indexBytes = Tantivy directory only; sidecarBytes = measured \
             index/<gen>/meta.db bytes (notes_scan + meta); indexTotalBytes = \
             Tantivy directory + meta.db; indexTotalRatio = indexTotalBytes/corpusBytes \
             (all read from the generation directory this run built); \
             Windows RSS is approximated via Get-Process WorkingSet64 because \
             GetProcessMemoryInfo is not exposed by the enabled windows-sys features"
                .to_string(),
        ),
    };
    let corpus_source = CorpusSource {
        kind: provenance.kind.clone(),
        source_kind: provenance.source_kind.clone(),
        source_label: provenance.source_label.clone(),
        license_note: provenance.license_note.clone(),
        docs: corpus_docs,
        bytes: corpus_bytes,
        conditions,
    };
    let mut medians = BTreeMap::new();
    medians.insert("queryP50Ms".to_string(), round4(query_p50_ms));
    medians.insert("queryP95Ms".to_string(), round4(query_p95_ms));

    let mut report = BenchReport {
        v: 1,
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        rust_version: rustc_version(),
        tantivy_version: TANTIVY_VERSION.to_string(),
        docs: corpus_docs,
        // Synthetic runs keep their seed; a real corpus has no seed.
        seed: if corpus.is_some() { 0 } else { seed },
        corpus_bytes,
        index_bytes,
        sidecar_bytes,
        index_total_bytes,
        index_total_ratio,
        object_bytes,
        insert_ms,
        query_p50_ms: round4(query_p50_ms),
        query_p95_ms: round4(query_p95_ms),
        // Not measurable in-process: CLI hot latency requires a running daemon
        // and IPC round trips (§9.1 defines it against `grain daemon`).
        cli_hot_p50_ms: 0.0,
        rss_mb,
        built_at: now_rfc3339(),
        segments,
        rss_method,
        notes: notes_text,
        corpus_source: Some(corpus_source),
        process_boundary: "bench".to_string(),
        samples: query_samples,
        medians,
        regression: Vec::new(),
    };

    // Optional baseline comparison (`§9.3`): any metric above baseline x tolerance
    // is recorded as a regression; the CLI wrapper exits 3 when non-empty.
    if let Some(baseline_path) = &options.baseline {
        let baseline = read_baseline(baseline_path)?;
        report.regression = compare_baseline(&report, &baseline, tolerance);
    }

    if let Some(out) = &options.out {
        if let Some(parent) = out.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let bytes = serde_json::to_vec_pretty(&report).map_err(|error| {
            GrainError::io_reason("bench_report", format!("序列化 bench 报告失败：{error}"))
        })?;
        fs::write(out, bytes)?;
    }
    Ok(report)
}

// ---------------------------------------------------------------------------------------------
// Baseline comparison
// ---------------------------------------------------------------------------------------------

/// Validate the baseline tolerance multiplier (`§9.3`).
///
/// The value is a factor applied to the baseline (`current > baseline × t`),
/// so it must be a finite number strictly greater than 1.0. Values such as
/// `0`, `0.20` (the old absolute-allowance reading) or `0.9` cannot express a
/// regression gate and are reported as `E_INVALID` with the accepted form;
/// they are never silently replaced with the default 1.20.
fn validate_tolerance(tolerance: f64) -> Result<f64> {
    if !tolerance.is_finite() {
        return Err(GrainError::invalid_field(
            "tolerance",
            format!(
                "bench --tolerance 必须是有限数值（倍率，默认 {DEFAULT_TOLERANCE:.2}），收到 {tolerance}"
            ),
        ));
    }
    if tolerance <= 1.0 {
        return Err(GrainError::invalid_field(
            "tolerance",
            format!(
                "bench --tolerance 是基线比较的倍率（倍率，默认 {DEFAULT_TOLERANCE:.2}），必须大于 1.0：\
                 当前指标 > 基线 × 倍率 才记为 regression；收到 {tolerance}。\
                 例如允许最多 20% 回退用 --tolerance 1.20"
            ),
        ));
    }
    Ok(tolerance)
}

fn read_baseline(path: &Path) -> Result<BenchReport> {
    let bytes = fs::read(path).map_err(|error| {
        GrainError::io_reason(
            "bench_baseline",
            format!("读取基线文件失败 {}: {error}", path.display()),
        )
    })?;
    serde_json::from_slice(&bytes)
        .map_err(|error| GrainError::invalid(format!("基线文件不是 schema v1 JSON：{error}")))
}

fn compare_baseline(
    report: &BenchReport,
    baseline: &BenchReport,
    tolerance: f64,
) -> Vec<Regression> {
    let metrics: [(&str, f64, f64); 8] = [
        (
            "corpusBytes",
            report.corpus_bytes as f64,
            baseline.corpus_bytes as f64,
        ),
        (
            "indexBytes",
            report.index_bytes as f64,
            baseline.index_bytes as f64,
        ),
        (
            "indexTotalBytes",
            report.index_total_bytes as f64,
            baseline.index_total_bytes as f64,
        ),
        (
            "objectBytes",
            report.object_bytes as f64,
            baseline.object_bytes as f64,
        ),
        (
            "insertMs",
            report.insert_ms as f64,
            baseline.insert_ms as f64,
        ),
        ("queryP50Ms", report.query_p50_ms, baseline.query_p50_ms),
        ("queryP95Ms", report.query_p95_ms, baseline.query_p95_ms),
        ("rssMb", report.rss_mb, baseline.rss_mb),
    ];
    let mut regressions = Vec::new();
    for (field, current, baseline_value) in metrics {
        if baseline_value <= 0.0 {
            continue;
        }
        let ratio = current / baseline_value;
        if ratio > tolerance {
            regressions.push(Regression {
                field: field.to_string(),
                baseline: baseline_value,
                current,
                ratio: round4(ratio),
            });
        }
    }
    regressions
}

fn percentile(sorted: &[f64], percentage: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let rank = ((percentage / 100.0) * sorted.len() as f64).ceil() as usize;
    let index = rank.saturating_sub(1).min(sorted.len() - 1);
    sorted[index]
}

fn round4(value: f64) -> f64 {
    (value * 10_000.0).round() / 10_000.0
}

fn dir_size(path: &Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![path.to_path_buf()];
    while let Some(directory) = stack.pop() {
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            if metadata.is_dir() {
                stack.push(entry.path());
            } else if metadata.is_file() {
                total += metadata.len();
            }
        }
    }
    total
}

// ---------------------------------------------------------------------------------------------
// Environment / process introspection (`§9.3`)
// ---------------------------------------------------------------------------------------------

fn create_temp_dir() -> Result<PathBuf> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    let path = std::env::temp_dir().join(format!("grain-bench-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&path)?;
    Ok(path)
}

fn rustc_version() -> String {
    std::process::Command::new("rustc")
        .arg("--version")
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
        .filter(|version| !version.is_empty())
        .unwrap_or_else(|| "unknown".to_string())
}

#[cfg(target_os = "linux")]
fn read_process_rss_kb() -> (u64, String) {
    let status = fs::read_to_string("/proc/self/status").unwrap_or_default();
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            let value: u64 = rest
                .split_whitespace()
                .next()
                .and_then(|value| value.parse().ok())
                .unwrap_or(0);
            return (value, "Linux /proc/self/status VmRSS".to_string());
        }
    }
    (0, "Linux /proc/self/status unavailable".to_string())
}

#[cfg(windows)]
fn read_process_rss_kb() -> (u64, String) {
    // `GetProcessMemoryInfo` lives behind the Win32_System_ProcessStatus feature
    // which is not enabled for this crate; query the current process'
    // WorkingSet64 through PowerShell instead (documented approximation).
    let pid = std::process::id();
    let script = format!("(Get-Process -Id {pid}).WorkingSet64");
    let output = std::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .output();
    if let Ok(output) = output {
        if output.status.success() {
            let value = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if let Ok(bytes) = value.parse::<u64>() {
                return (
                    bytes / 1024,
                    "Windows WorkingSet64 via PowerShell (GetProcessMemoryInfo not available)"
                        .to_string(),
                );
            }
        }
    }
    (0, "Windows RSS measurement unavailable".to_string())
}

#[cfg(not(any(target_os = "linux", windows)))]
fn read_process_rss_kb() -> (u64, String) {
    (0, "unsupported platform: RSS not measured".to_string())
}

// ---------------------------------------------------------------------------------------------
// Deterministic synthetic corpus (same shape as the preflight bench)
// ---------------------------------------------------------------------------------------------

const ENG_WORDS: &[&str] = &[
    "throughput",
    "latency",
    "cache",
    "index",
    "storage",
    "vector",
    "thread",
    "memory",
    "query",
    "transaction",
    "disk",
    "sync",
    "process",
    "log",
    "recovery",
    "checksum",
    "snapshot",
    "segment",
    "merge",
    "commit",
    "lock",
    "journal",
    "buffer",
    "channel",
    "socket",
    "router",
    "client",
    "server",
    "payload",
    "manifest",
    "digest",
    "entropy",
    "compression",
    "replication",
    "shard",
    "cluster",
    "failure",
    "timeout",
    "retry",
    "backoff",
    "benchmark",
    "profile",
    "allocation",
    "garbage",
    "collector",
    "parser",
    "tokenizer",
    "plugin",
    "sandbox",
    "watchdog",
    "scheduler",
];
const CJK_4: &[&str] = &[
    "缓存穿透",
    "数据库连",
    "据库连接",
    "链路追踪",
    "分布式锁",
    "事务隔离",
    "写入放大",
    "段合并",
    "内存泄漏",
    "线程安全",
    "索引重建",
    "对象存储",
    "权威记录",
    "增量更新",
    "冷启动时间",
    "查询计划",
    "全文检索",
    "倒排索引",
    "字节哈希",
    "内容寻址",
    "原子提交",
    "崩溃恢复",
    "审计日志",
    "回收站",
    "漂移留证",
    "权限校验",
    "长路径",
    "非阻塞读",
    "热更新",
];
const CJK_6: &[&str] = &[
    "分布式事务一致性",
    "缓存穿透防护链",
    "索引增量更新策略",
    "对象存储垃圾回收",
    "权威数据一致性校验",
    "崩溃恢复固定顺序",
    "全文检索召回率",
    "段合并内存预算",
];
const CJK_2: &[&str] = &[
    "索引", "缓存", "线程", "内存", "查询", "事务", "磁盘", "同步", "进程", "日志", "恢复", "校验",
];
const IDENTS: &[&str] = &[
    "GetNamedSecurityInfo",
    "kb_store",
    "v1.2.3",
    "GORM连接池",
    "HTTP/2",
    "tantivy0.27",
    "SQLiteWAL",
    "mmap_directory",
    "accept-external",
    "sha256Hex",
    "authToken",
    "rateLimit",
];
const PROJECTS: &[&str] = &["kernel", "notes", "infra", "storage", "security", "bench"];
const TAGS: &[&str] = &[
    "rust", "tantivy", "sqlite", "mcp", "security", "kernel", "notes", "perf", "sync", "storage",
    "index", "wsl",
];

/// Small deterministic 64-bit LCG (no external dependencies).
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0
    }

    fn below(&mut self, bound: usize) -> usize {
        if bound == 0 {
            0
        } else {
            (self.next_u64() >> 33) as usize % bound
        }
    }
}

struct BenchNote {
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

impl BenchNote {
    fn render(&self) -> String {
        format!(
            "---\ntitle: {}\nproject: {}\ntags: [{}]\ntype: {}\ncreated: {}\nupdated: {}\nkeywords: [{}]\n---\n{}\n",
            self.title,
            self.project,
            self.tags.join(", "),
            self.kind,
            self.created,
            self.updated,
            self.keywords.join(", "),
            self.body
        )
    }

    fn to_index_doc(&self, settings: &Settings) -> IndexDoc {
        IndexDoc {
            path: self.path.clone(),
            project: self.project.clone(),
            tags: self.tags.clone(),
            title_display: self.title.clone(),
            keywords_display: self.keywords_display.clone(),
            created: self.created.clone(),
            updated: self.updated.clone(),
            note_type: Some(self.kind.clone()),
            title_tokens: crate::search::preprocess_text(&self.title, settings),
            keywords_tokens: crate::search::preprocess_text(&self.keywords_display, settings),
            body_tokens: crate::search::preprocess_text(&self.body, settings),
            scan_text: crate::search::normalize_scan_text(
                &self.title,
                &self.keywords,
                &self.tags,
                &self.body,
            ),
        }
    }
}

fn is_cjk(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3040..=0x30FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF | 0x20000..=0x2FA1F
    )
}

fn chunk_is_cjk(value: &str) -> bool {
    value.chars().all(is_cjk)
}

fn make_dates(index: usize) -> (String, String) {
    let month = 1 + (index % 12) as u32;
    let day = 1 + ((index / 12) % 28) as u32;
    let year = 2025 + ((index / 336) % 2) as u32;
    let created = format!("{year:04}-{month:02}-{day:02}");
    let updated_month = if month == 12 { 1 } else { month + 1 };
    let updated = format!("{year:04}-{updated_month:02}-{day:02}");
    (created, updated)
}

fn make_title(rng: &mut Rng, index: usize) -> String {
    if index % 100 < 15 {
        // High-frequency term also appears in titles, so it is not body-only.
        return "throughput 优化记录".to_string();
    }
    let count = 1 + rng.below(2);
    let mut parts: Vec<&str> = Vec::with_capacity(count);
    for _ in 0..count {
        if rng.below(100) < 60 {
            parts.push(CJK_4[rng.below(CJK_4.len())]);
        } else {
            parts.push(ENG_WORDS[rng.below(ENG_WORDS.len())]);
        }
    }
    parts.join("")
}

fn make_keywords(rng: &mut Rng) -> Vec<String> {
    let count = 2 + rng.below(3);
    let mut keywords = Vec::with_capacity(count);
    for _ in 0..count {
        if rng.below(100) < 55 {
            keywords.push(CJK_4[rng.below(CJK_4.len())].to_string());
        } else {
            keywords.push(ENG_WORDS[rng.below(ENG_WORDS.len())].to_string());
        }
    }
    keywords
}

fn pick_chunk(rng: &mut Rng) -> &'static str {
    let roll = rng.below(100);
    if roll < 45 {
        ENG_WORDS[rng.below(ENG_WORDS.len())]
    } else if roll < 72 {
        CJK_4[rng.below(CJK_4.len())]
    } else if roll < 87 {
        CJK_6[rng.below(CJK_6.len())]
    } else if roll < 95 {
        CJK_2[rng.below(CJK_2.len())]
    } else {
        IDENTS[rng.below(IDENTS.len())]
    }
}

fn push_sentence(body: &mut String, chunk: &str, previous_cjk: &mut bool) {
    if !body.is_empty() {
        body.push('。');
    }
    body.push_str(chunk);
    *previous_cjk = chunk_is_cjk(chunk);
}

fn append_chunk(body: &mut String, chunk: &str, rng: &mut Rng, previous_cjk: &mut bool) {
    if !body.is_empty() {
        let separator = if *previous_cjk && chunk_is_cjk(chunk) {
            match rng.below(100) {
                0..=29 => "，",
                30..=59 => "", // CJK-CJK without separator produces realistic bigrams
                _ => " ",
            }
        } else {
            " "
        };
        body.push_str(separator);
    }
    body.push_str(chunk);
    *previous_cjk = chunk_is_cjk(chunk);
}

fn make_body(rng: &mut Rng, index: usize) -> String {
    let mut body = String::with_capacity(768);
    let mut previous_cjk = false;
    // High-frequency term: 50% of docs (worst-case large hit set).
    if index % 1000 < 500 {
        push_sentence(&mut body, "throughput", &mut previous_cjk);
    }
    // Rare samples every 500 docs: guarantee every benchmark query has hits.
    if index.is_multiple_of(500) {
        push_sentence(&mut body, "GetNamedSecurityInfo", &mut previous_cjk);
    }
    if index % 500 == 1 {
        push_sentence(&mut body, "GORM连接池", &mut previous_cjk);
    }
    if index % 500 == 2 {
        push_sentence(&mut body, "v1.2.3", &mut previous_cjk);
    }
    if index % 500 == 3 {
        push_sentence(&mut body, "kb_store", &mut previous_cjk);
    }
    if index % 500 == 4 {
        push_sentence(&mut body, "HTTP/2", &mut previous_cjk);
    }
    // 4-char CJK phrases.
    if index.is_multiple_of(25) {
        push_sentence(&mut body, "缓存穿透", &mut previous_cjk);
    }
    if index.is_multiple_of(40) {
        push_sentence(&mut body, "链路追踪", &mut previous_cjk);
    }
    // 2-char CJK source (`连接`): 20% of docs.
    if index.is_multiple_of(5) {
        push_sentence(&mut body, "数据库连接", &mut previous_cjk);
    }
    let target = 380 + rng.below(120);
    while body.len() < target {
        let chunk = pick_chunk(rng);
        append_chunk(&mut body, chunk, rng, &mut previous_cjk);
    }
    body
}

fn make_note(index: usize, seed: u64) -> BenchNote {
    let mut rng = Rng::new(seed ^ (index as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15));
    let project = PROJECTS[rng.below(PROJECTS.len())];
    let mut tags: Vec<String> = Vec::new();
    let tag_count = 1 + rng.below(3);
    for _ in 0..tag_count {
        let tag = TAGS[rng.below(TAGS.len())];
        if !tags.iter().any(|existing| existing == tag) {
            tags.push(tag.to_string());
        }
    }
    let kind = if index.is_multiple_of(97) {
        "kb"
    } else if index.is_multiple_of(89) {
        "secret"
    } else {
        "note"
    };
    let title = make_title(&mut rng, index);
    let keywords = make_keywords(&mut rng);
    let keywords_display = keywords.join("\n");
    let body = make_body(&mut rng, index);
    let (created, updated) = make_dates(index);
    let path = format!(
        "notes/{project}/{}/{}/{:05}.md",
        &created[0..4],
        &created[5..7],
        index
    );
    BenchNote {
        path,
        project: project.to_string(),
        tags,
        title,
        keywords,
        keywords_display,
        created,
        updated,
        kind: kind.to_string(),
        body,
    }
}

fn generate_corpus(docs: usize, seed: u64) -> (Vec<BenchNote>, u64) {
    let mut notes = Vec::with_capacity(docs);
    let mut corpus_bytes = 0u64;
    for index in 0..docs {
        let note = make_note(index, seed);
        corpus_bytes += note.render().len() as u64;
        notes.push(note);
    }
    (notes, corpus_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corpus_is_deterministic_and_has_query_samples() {
        let (first, bytes_first) = generate_corpus(64, DEFAULT_SEED);
        let (second, bytes_second) = generate_corpus(64, DEFAULT_SEED);
        assert_eq!(bytes_first, bytes_second);
        assert!(bytes_first > 0);
        for (left, right) in first.iter().zip(second.iter()) {
            assert_eq!(left.path, right.path);
            assert_eq!(left.body, right.body);
        }
        assert!(first[0].body.contains("GetNamedSecurityInfo"));
        assert!(first[1].body.contains("GORM连接池"));
        assert!(first[2].body.contains("v1.2.3"));
        assert!(first[3].body.contains("kb_store"));
        assert!(first[4].body.contains("HTTP/2"));
        assert_eq!(first.len(), 64);
    }

    #[test]
    fn tolerance_is_a_validated_multiplier() {
        // Rejected values: 0, negative, 0< t <=1.0 (old absolute-allowance
        // reading) cannot express "baseline × factor" and must not be silently
        // replaced by 1.20 (`§9.3`).
        for invalid in [0.0, -0.2, 0.9, 1.0] {
            let error = run(BenchOptions {
                docs: 2,
                tolerance: invalid,
                ..Default::default()
            })
            .expect_err("invalid tolerance must be rejected");
            assert_eq!(
                error.code,
                crate::error::ErrorCode::Invalid,
                "tolerance={invalid} 应返回 E_INVALID：{error}"
            );
            assert!(
                error.message.contains("倍率") && error.message.contains("1.20"),
                "错误信息应可操作（倍率/默认 1.20）：{}",
                error.message
            );
            assert_eq!(
                error.context().and_then(|context| context.field.as_deref()),
                Some("tolerance"),
                "错误 context.field 应为 tolerance：{error}"
            );
        }

        // 1.20 (the default multiplier) is accepted; no baseline => no regression.
        let report = run(BenchOptions {
            docs: 2,
            tolerance: DEFAULT_TOLERANCE,
            ..Default::default()
        })
        .expect("1.20 must be accepted");
        assert!(report.regression.is_empty());
        assert_eq!(report.docs, 2);

        // Arbitrary valid factors are kept verbatim (never clamped/normalized).
        let report = run(BenchOptions {
            docs: 2,
            tolerance: 1.5,
            ..Default::default()
        })
        .expect("1.5 must be accepted");
        assert!(report.regression.is_empty());
    }

    #[test]
    fn baseline_comparison_flags_only_over_tolerance() {
        let baseline = BenchReport {
            v: 1,
            os: "test".to_string(),
            arch: "test".to_string(),
            rust_version: "test".to_string(),
            tantivy_version: TANTIVY_VERSION.to_string(),
            docs: 2000,
            seed: 1,
            corpus_bytes: 1000,
            index_bytes: 1000,
            sidecar_bytes: 100,
            index_total_bytes: 1100,
            index_total_ratio: 1.1,
            object_bytes: 1000,
            insert_ms: 1000,
            query_p50_ms: 1.0,
            query_p95_ms: 2.0,
            cli_hot_p50_ms: 0.0,
            rss_mb: 50.0,
            built_at: "2026-01-01T00:00:00Z".to_string(),
            segments: 1,
            rss_method: String::new(),
            notes: String::new(),
            corpus_source: None,
            process_boundary: String::new(),
            samples: Vec::new(),
            medians: BTreeMap::new(),
            regression: Vec::new(),
        };
        let mut current = baseline.clone();
        current.index_bytes = 1300; // 1.3x > 1.2
        current.query_p50_ms = 1.1; // 1.1x ok
        let regressions = compare_baseline(&current, &baseline, 1.2);
        assert_eq!(regressions.len(), 1);
        assert_eq!(regressions[0].field, "indexBytes");
        assert!((regressions[0].ratio - 1.3).abs() < 1e-9);
    }

    #[test]
    fn bench_runs_in_temp_dir_and_emits_schema_v1_json() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("bench.json");
        let report = run(BenchOptions {
            docs: 24,
            seed: DEFAULT_SEED,
            out: Some(out.clone()),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(report.v, 1);
        assert_eq!(report.docs, 24);
        assert!(report.corpus_bytes > 0);
        assert!(report.index_bytes > 0);
        assert!(report.object_bytes > 0);
        assert!(report.query_p50_ms >= 0.0);
        assert!(report.query_p95_ms >= report.query_p50_ms);
        assert!(report.segments >= 1);
        assert!(report.rss_mb >= 0.0);
        assert!(!report.built_at.is_empty());
        assert!(report.regression.is_empty());
        assert_eq!(report.cli_hot_p50_ms, 0.0);
        // §9.3 process boundary / provenance / raw samples (only-add fields).
        assert_eq!(report.process_boundary, "bench");
        let json = serde_json::to_value(&report).unwrap();
        let source = report.corpus_source.as_ref().expect("corpusSource present");
        assert_eq!(source.kind, "synthetic");
        // Only-add provenance fields (design D5): synthetic defaults.
        assert_eq!(source.source_kind, "synthetic");
        assert_eq!(source.source_label, "deterministic synthetic corpus");
        assert_eq!(source.license_note, "synthetic");
        assert_eq!(source.docs, 24);
        assert_eq!(source.bytes, report.corpus_bytes);
        assert!(!source.conditions.is_empty());
        // camelCase names are the JSON contract.
        assert_eq!(
            json["corpusSource"]["sourceKind"],
            serde_json::json!("synthetic")
        );
        assert_eq!(
            json["corpusSource"]["sourceLabel"],
            serde_json::json!("deterministic synthetic corpus")
        );
        assert_eq!(
            json["corpusSource"]["licenseNote"],
            serde_json::json!("synthetic")
        );
        assert!(json["corpusSource"].get("kind").is_some());
        assert_eq!(
            report.samples.len(),
            QUERY_SAMPLES * SAMPLE_QUERIES.len(),
            "raw query samples must be recorded"
        );
        assert_eq!(
            report.medians.get("queryP50Ms").copied(),
            Some(report.query_p50_ms)
        );
        assert_eq!(
            report.medians.get("queryP95Ms").copied(),
            Some(report.query_p95_ms)
        );
        // §9.1 measurement split: Tantivy vs `notes_scan` sidecar, both measured
        // on disk from the generation directory the bench built.
        assert!(report.sidecar_bytes > 0, "meta.db must be measured");
        assert!(report.index_total_bytes > 0);
        assert!(report.index_total_ratio > 0.0);
        assert!(
            report.index_total_bytes >= report.index_bytes,
            "indexTotalBytes = Tantivy + sidecar must be >= Tantivy bytes"
        );
        assert_eq!(
            report.index_total_bytes,
            report.index_bytes + report.sidecar_bytes,
            "indexTotalBytes must be the exact sum"
        );
        let expected_ratio = report.index_total_bytes as f64 / report.corpus_bytes as f64;
        assert!(
            (report.index_total_ratio - (expected_ratio * 10_000.0).round() / 10_000.0).abs()
                < 1e-9
        );

        let written: BenchReport = serde_json::from_slice(&std::fs::read(&out).unwrap()).unwrap();
        assert_eq!(written.docs, report.docs);
        assert_eq!(written.sidecar_bytes, report.sidecar_bytes);
        assert_eq!(written.index_total_bytes, report.index_total_bytes);
        assert_eq!(written.index_total_ratio, report.index_total_ratio);
        for key in [
            "v",
            "os",
            "arch",
            "rustVersion",
            "tantivyVersion",
            "docs",
            "seed",
            "corpusBytes",
            "indexBytes",
            "sidecarBytes",
            "indexTotalBytes",
            "indexTotalRatio",
            "objectBytes",
            "insertMs",
            "queryP50Ms",
            "queryP95Ms",
            "cliHotP50Ms",
            "rssMb",
            "builtAt",
            "segments",
            "rssMethod",
            "notes",
            "corpusSource",
            "processBoundary",
            "samples",
            "medians",
            "regression",
        ] {
            assert!(json.get(key).is_some(), "bench JSON 缺少字段 {key}");
        }
    }

    // ---------------------------------------------------------------------------------------
    // Real-corpus mode (`grain bench --corpus <dir>`, §7.1/§9.3)
    // ---------------------------------------------------------------------------------------

    fn write_corpus_note(root: &Path, relative: &str, body: &str) -> PathBuf {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let bytes = format!(
            "---\ntitle: Corpus {relative}\nproject: corpus\ntags: [bench, corpus]\n\
             type: note\ncreated: 2026-01-01\nupdated: 2026-01-02\nkeywords: [连接, 缓存]\n\
             ---\n{body}\n"
        );
        fs::write(&path, bytes).unwrap();
        path
    }

    fn file_fingerprint(path: &Path) -> (String, std::time::SystemTime) {
        let bytes = fs::read(path).unwrap();
        (
            crate::objects::sha256_hex(&bytes),
            fs::metadata(path).unwrap().modified().unwrap(),
        )
    }

    #[test]
    fn corpus_mode_is_read_only_and_reports_provenance() {
        let temp = tempfile::tempdir().unwrap();
        // Data-directory layout: only `<corpus>/notes/**/*.md` is measured; the
        // data-dir internals (`.grain/`, secrets, trash) must never be scanned.
        let corpus = temp.path().join("corpus");
        let body = "正文标记 BENCH_BODY_SENTINEL_XYZ 不得出现在报告里";
        let paths = [
            write_corpus_note(&corpus, "notes/a/2026/01/one.md", body),
            write_corpus_note(&corpus, "notes/b/2026/02/two.md", body),
            write_corpus_note(&corpus, "notes/b/2026/02/three.md", body),
        ];
        fs::create_dir_all(corpus.join(".grain")).unwrap();
        fs::write(corpus.join(".grain/settings.json"), "{}").unwrap();
        write_corpus_note(&corpus, "secrets/skip.md", body);

        let before: Vec<(String, std::time::SystemTime)> =
            paths.iter().map(|path| file_fingerprint(path)).collect();
        let expected_bytes: u64 = paths
            .iter()
            .map(|path| fs::metadata(path).unwrap().len())
            .sum();

        let out = temp.path().join("reports/corpus-bench.json");
        let report = run(BenchOptions {
            docs: 50_000, // ignored in corpus mode
            seed: DEFAULT_SEED,
            out: Some(out.clone()),
            corpus: Some(corpus.clone()),
            ..Default::default()
        })
        .expect("corpus bench must run");

        // Read-only: the corpus files are byte-identical and have the same mtime.
        for (path, fingerprint) in paths.iter().zip(before.iter()) {
            assert_eq!(
                file_fingerprint(path),
                *fingerprint,
                "corpus file must not be modified: {}",
                path.display()
            );
        }

        // Provenance: aggregate metadata only.
        assert_eq!(report.docs, 3, "only notes/**/*.md are measured");
        assert_eq!(report.corpus_bytes, expected_bytes);
        assert_eq!(report.seed, 0, "real corpus has no synthetic seed");
        assert_eq!(report.object_bytes, 0, "corpus is never copied to objects");
        assert_eq!(report.process_boundary, "bench");
        let source = report.corpus_source.as_ref().expect("corpusSource present");
        assert_eq!(source.kind, "real");
        assert_eq!(source.docs, 3);
        assert_eq!(source.bytes, expected_bytes);
        assert!(!source.conditions.is_empty());

        // The report must not leak note content, relative/absolute file paths or
        // the absolute corpus location.
        let written = fs::read_to_string(&out).unwrap();
        let absolute = corpus.to_string_lossy().replace('\\', "/");
        for needle in [
            "BENCH_BODY_SENTINEL_XYZ".to_string(),
            absolute,
            "secrets".to_string(),
            "one.md".to_string(),
        ] {
            assert!(
                !written.contains(&needle),
                "bench report must not contain {needle:?}"
            );
        }
        let written_report: BenchReport = serde_json::from_str(&written).unwrap();
        assert_eq!(written_report.docs, 3);
        assert_eq!(written_report.corpus_bytes, expected_bytes);
    }

    #[test]
    fn corpus_mode_accepts_plain_markdown_directory() {
        let temp = tempfile::tempdir().unwrap();
        let corpus = temp.path().join("plain");
        fs::create_dir_all(corpus.join("nested")).unwrap();
        fs::write(corpus.join("a.md"), "# note\ntext 连接 缓存\n").unwrap();
        fs::write(corpus.join("nested/b.md"), "---\ntitle: b\n---\nbody\n").unwrap();
        fs::write(corpus.join("skip.txt"), "not markdown\n").unwrap();
        fs::create_dir_all(corpus.join(".hidden")).unwrap();
        fs::write(corpus.join(".hidden/c.md"), "hidden\n").unwrap();

        let report = run(BenchOptions {
            corpus: Some(corpus),
            ..Default::default()
        })
        .expect("plain Markdown tree must be accepted");
        assert_eq!(report.docs, 2);
        assert_eq!(report.corpus_source.as_ref().unwrap().kind, "real");
    }

    #[test]
    fn corpus_provenance_defaults_and_overrides_are_recorded() {
        let temp = tempfile::tempdir().unwrap();
        let corpus = temp.path().join("corpus");
        write_corpus_note(&corpus, "notes/a/one.md", "正文 body");

        // `--corpus` default: legacy `kind=real` stays unchanged; provenance is
        // operator (design D5).
        let report = run(BenchOptions {
            corpus: Some(corpus.clone()),
            ..Default::default()
        })
        .expect("operator default provenance");
        let source = report.corpus_source.as_ref().expect("corpusSource");
        assert_eq!(source.kind, "real");
        assert_eq!(source.source_kind, "operator");
        assert_eq!(source.source_label, "operator-supplied corpus");
        assert_eq!(source.license_note, "not recorded");
        assert!(!source.conditions.is_empty());

        // Public corpus with explicit (trimmed) label + license.
        let report = run(BenchOptions {
            corpus: Some(corpus.clone()),
            source_kind: Some("public".to_string()),
            source_label: Some("  public docs set A  ".to_string()),
            license_note: Some("CC-BY-4.0".to_string()),
            ..Default::default()
        })
        .expect("public provenance with label+license");
        let source = report.corpus_source.as_ref().expect("corpusSource");
        assert_eq!(source.kind, "real");
        assert_eq!(source.source_kind, "public");
        assert_eq!(source.source_label, "public docs set A");
        assert_eq!(source.license_note, "CC-BY-4.0");
        assert!(
            source.conditions.contains("publicly-available"),
            "public conditions must describe the source class: {}",
            source.conditions
        );

        // Operator override keeps the operator default license when omitted.
        let report = run(BenchOptions {
            corpus: Some(corpus.clone()),
            source_label: Some("team wiki export".to_string()),
            ..Default::default()
        })
        .expect("operator provenance override");
        let source = report.corpus_source.as_ref().expect("corpusSource");
        assert_eq!(source.source_kind, "operator");
        assert_eq!(source.source_label, "team wiki export");
        assert_eq!(source.license_note, "not recorded");
        assert!(
            source.conditions.contains("operator-supplied"),
            "operator conditions kept: {}",
            source.conditions
        );

        // The serialized camelCase provenance never contains corpus paths or
        // content.
        let written = serde_json::to_string(&report).unwrap();
        assert!(written.contains("\"sourceKind\":\"operator\""));
        assert!(written.contains("\"sourceLabel\":\"team wiki export\""));
        assert!(written.contains("\"licenseNote\":\"not recorded\""));
        let absolute = corpus.to_string_lossy().replace('\\', "/");
        assert!(
            !written.contains(&absolute),
            "provenance must not leak the absolute corpus path"
        );
        assert!(!written.contains("正文 body"));
    }

    #[test]
    fn corpus_provenance_rejects_invalid_or_incomplete_flags() {
        let temp = tempfile::tempdir().unwrap();
        let corpus = temp.path().join("corpus");
        write_corpus_note(&corpus, "notes/a/one.md", "body");
        let corpus_text = corpus.to_string_lossy().into_owned();

        let assert_invalid = |error: crate::error::GrainError, field: &str, case: &str| {
            assert_eq!(
                error.code,
                crate::error::ErrorCode::Invalid,
                "{case} 应为 E_INVALID：{error}"
            );
            assert_eq!(
                error.context().and_then(|context| context.field.as_deref()),
                Some(field),
                "{case} 的 context.field：{error}"
            );
            // Provenance errors never echo the corpus location.
            assert!(
                !error.message.contains(&corpus_text),
                "{case} 错误信息不得包含语料绝对路径：{error}"
            );
        };

        // Unknown source kind.
        let error = run(BenchOptions {
            corpus: Some(corpus.clone()),
            source_kind: Some("private".to_string()),
            ..Default::default()
        })
        .unwrap_err();
        assert_invalid(error, "corpus-source-kind", "unknown kind");

        // public requires BOTH a non-empty label and a license note.
        for (case, label, license) in [
            ("missing label", None, Some("CC0-1.0".to_string())),
            ("missing license", Some("docs".to_string()), None),
        ] {
            let error = run(BenchOptions {
                corpus: Some(corpus.clone()),
                source_kind: Some("public".to_string()),
                source_label: label,
                license_note: license,
                ..Default::default()
            })
            .unwrap_err();
            assert_invalid(error, "corpus-source-kind", case);
        }

        // Blank / too long / control-character labels are rejected.
        for (case, label) in [
            ("blank label", "   ".to_string()),
            (
                "oversize label",
                "x".repeat(MAX_CORPUS_PROVENANCE_CHARS + 1),
            ),
            ("control label", "bad\u{0007}label".to_string()),
        ] {
            let error = run(BenchOptions {
                corpus: Some(corpus.clone()),
                source_label: Some(label),
                license_note: Some("CC0-1.0".to_string()),
                ..Default::default()
            })
            .unwrap_err();
            assert_invalid(error, "corpus-source-label", case);
        }

        // Real-corpus provenance flags require `--corpus`; only synthetic is
        // accepted without one.
        let error = run(BenchOptions {
            source_kind: Some("public".to_string()),
            ..Default::default()
        })
        .unwrap_err();
        assert_invalid(error, "corpus-source-kind", "public without --corpus");
        let error = run(BenchOptions {
            source_label: Some("docs".to_string()),
            ..Default::default()
        })
        .unwrap_err();
        assert_invalid(error, "corpus-source-label", "label without --corpus");
        assert!(
            run(BenchOptions {
                source_kind: Some("synthetic".to_string()),
                ..Default::default()
            })
            .is_ok(),
            "explicit synthetic without --corpus is allowed (documented default)"
        );
        // An explicit synthetic kind contradicts a real `--corpus`.
        let error = run(BenchOptions {
            corpus: Some(corpus),
            source_kind: Some("synthetic".to_string()),
            ..Default::default()
        })
        .unwrap_err();
        assert_invalid(error, "corpus-source-kind", "synthetic with --corpus");
    }

    #[test]
    fn legacy_reports_without_provenance_fields_deserialize() {
        // Only-add contract (design D5): older schema-v1 `corpusSource` objects
        // have no sourceKind/sourceLabel/licenseNote and must still deserialize.
        let legacy = r#"{"kind":"real","docs":3,"bytes":99,"conditions":"operator-supplied"}"#;
        let source: CorpusSource = serde_json::from_str(legacy).expect("legacy corpusSource");
        assert_eq!(source.kind, "real");
        assert_eq!(source.docs, 3);
        assert_eq!(source.bytes, 99);
        assert_eq!(source.source_kind, "");
        assert_eq!(source.source_label, "");
        assert_eq!(source.license_note, "");

        // A full old report (new provenance keys stripped) still round-trips.
        let report = run(BenchOptions {
            docs: 4,
            ..Default::default()
        })
        .expect("small synthetic bench");
        let mut value = serde_json::to_value(&report).unwrap();
        let source = value
            .get_mut("corpusSource")
            .and_then(|source| source.as_object_mut())
            .expect("corpusSource object");
        source.remove("sourceKind");
        source.remove("sourceLabel");
        source.remove("licenseNote");
        let legacy_report: BenchReport =
            serde_json::from_value(value).expect("legacy report without provenance fields");
        let source = legacy_report.corpus_source.expect("corpusSource");
        assert_eq!(source.kind, "synthetic");
        assert_eq!(source.source_kind, "");
        assert_eq!(source.source_label, "");
        assert_eq!(source.license_note, "");
        // Missing `corpusSource` entirely also stays valid (existing contract).
        let mut value = serde_json::to_value(&report).unwrap();
        value.as_object_mut().unwrap().remove("corpusSource");
        let without_source: BenchReport = serde_json::from_value(value).unwrap();
        assert!(without_source.corpus_source.is_none());
    }

    #[test]
    fn corpus_invalid_paths_fail_with_e_invalid_before_measurement() {
        let temp = tempfile::tempdir().unwrap();
        let missing = temp.path().join("does-not-exist");
        let file = temp.path().join("not-a-dir.md");
        fs::write(&file, "x").unwrap();
        let empty = temp.path().join("empty");
        fs::create_dir_all(&empty).unwrap();

        for (case, path) in [
            ("missing", missing),
            ("non-directory", file),
            ("no markdown", empty),
        ] {
            let error = run(BenchOptions {
                corpus: Some(path),
                ..Default::default()
            })
            .expect_err(&format!("corpus case {case} must be E_INVALID"));
            assert_eq!(
                error.code,
                crate::error::ErrorCode::Invalid,
                "{case} 应返回 E_INVALID：{error}"
            );
            assert_eq!(
                error.context().and_then(|context| context.field.as_deref()),
                Some("corpus"),
                "{case} 错误的 context.field 应为 corpus：{error}"
            );
        }
    }
}
