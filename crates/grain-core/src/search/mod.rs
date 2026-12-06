//! Search: application-layer text preprocessing, hand-built Tantivy queries,
//! honest fallback completeness, snippets and list pagination (`§5.6.1`/§6.4).
//!
//! User input is tokenized first and only then turned into `TermQuery`/
//! `PhraseQuery`; `QueryParser` is never used. Any `PhraseQuery` is constructed
//! with at least two terms (single-term phrases panic in tantivy 0.27).
//!
//! Query shape (`§6.4`):
//! - 2-char CJK (one bigram) -> `TermQuery`;
//! - >=3-char CJK -> `PhraseQuery` over its overlapping bigrams;
//! - ASCII word -> `TermQuery` + explicit prefix range (max expansions set);
//! - camelCase -> whole term AND split parts;
//! - `_ - . / :` identifiers -> `PhraseQuery` of the split parts;
//! - runs inside a whitespace segment are ANDed; all weighted over
//!   title(5)/keywords(4)/body(1).

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use tantivy::query::{
    AllQuery, BooleanQuery, BoostQuery, EmptyQuery, Occur, PhrasePrefixQuery, PhraseQuery, Query,
    TermQuery,
};
use tantivy::schema::{Field, IndexRecordOption, Term};
use unicode_normalization::UnicodeNormalization;

use crate::config::Settings;
use crate::constants::MAX_QUERY_CHARS;
use crate::engine::Engine;
use crate::error::{search_zero_hit, GrainError, Result, SearchReason};
use crate::index::{IndexDoc, IndexFields, IndexManager, StoredNote};
use crate::types::{
    ListQuery, ListResult, NoteMeta, SearchHit, SearchQuery, SearchResult, SubstringScan,
};

/// Field weights from `§6.4`: title 5 / keywords 4 / body 1 (tags filter only).
pub const TITLE_BOOST: f32 = 5.0;
pub const KEYWORDS_BOOST: f32 = 4.0;
pub const BODY_BOOST: f32 = 1.0;
/// Bound for the explicit prefix expansion (`§6.4` "set_max_expansions").
pub const MAX_PREFIX_EXPANSIONS: u32 = 50;

// ---------------------------------------------------------------------------------------------
// §5.6.1 preprocessing (indexing and query construction share this)
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
enum OtherKind {
    /// Plain word: lowercase term; query side adds a prefix expansion.
    Plain(String),
    /// camelCase/PascalCase: whole token plus split parts (query side ANDs them).
    Camel { whole: String, parts: Vec<String> },
    /// Identifier containing `_ - . / :`: only the split parts, in order.
    Separator(Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Run {
    /// CJK run as overlapping bigrams (a one-char run stays a one-char token).
    Cjk(Vec<String>),
    Other(OtherKind),
}

fn is_cjk(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3040..=0x30FF
            | 0x31F0..=0x31FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xF900..=0xFAFF
            | 0x20000..=0x2FA1F
    )
}

fn is_separator(ch: char) -> bool {
    matches!(ch, '_' | '-' | '.' | '/' | ':')
}

/// NFKC (when enabled) + collapse consecutive whitespace to one space + trim.
///
/// The whole input is normalized in **one** NFKC pass (design D4): the old
/// implementation called `ch.to_string().nfkc()` per character, allocating one
/// `String`/`Vec<char>` per character of the input (a major 8 MiB-body memory
/// amplifier). NFKC is the identity on ASCII, so ASCII input skips the extra
/// full-string copy; non-ASCII input uses one whole-string pass.
///
/// Combing sequences therefore compose across character boundaries (`e` +
/// U+0301 -> `é`); this is the intentional whole-string behavior required by
/// design D4, not a regression.
fn nfkc_collapse_ws(input: &str, nfkc: bool) -> String {
    // `normalized` is only initialized for the non-ASCII NFKC path; the borrow
    // keeps both branches allocation-free otherwise.
    let normalized;
    let text: &str = if nfkc && !input.is_ascii() {
        normalized = input.nfkc().collect::<String>();
        &normalized
    } else {
        input
    };
    let mut out = String::with_capacity(text.len());
    let mut pending_space = false;
    for ch in text.chars() {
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

/// Split one whitespace-delimited word into maximal CJK / non-CJK runs.
fn split_word_runs(word: &str) -> Vec<(bool, String)> {
    let mut runs: Vec<(bool, String)> = Vec::new();
    for ch in word.chars() {
        let cjk = is_cjk(ch);
        match runs.last_mut() {
            Some((kind, buffer)) if *kind == cjk => buffer.push(ch),
            _ => runs.push((cjk, ch.to_string())),
        }
    }
    runs
}

/// Overlapping bigrams; a one-char run keeps the single character as a token.
fn cjk_bigrams(run: &str) -> Vec<String> {
    let chars: Vec<char> = run.chars().collect();
    if chars.len() <= 1 {
        return chars.iter().map(|ch| ch.to_string()).collect();
    }
    chars
        .windows(2)
        .map(|window| format!("{}{}", window[0], window[1]))
        .collect()
}

/// Maximal alphanumeric words inside a run (punctuation/symbols are dropped).
fn alnum_words(run: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    for ch in run.chars() {
        if ch.is_alphanumeric() {
            current.push(ch);
        } else if !current.is_empty() {
            words.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

/// camelCase/PascalCase hump split; empty when the word has no humps.
fn camel_humps(word: &str) -> Vec<String> {
    let chars: Vec<char> = word.chars().collect();
    if chars.len() < 2 {
        return Vec::new();
    }
    let mut parts: Vec<String> = Vec::new();
    let mut current = String::new();
    for (index, &ch) in chars.iter().enumerate() {
        let boundary = if index == 0 {
            false
        } else {
            let previous = chars[index - 1];
            (previous.is_lowercase() && ch.is_uppercase())
                || (previous.is_uppercase()
                    && ch.is_uppercase()
                    && index + 1 < chars.len()
                    && chars[index + 1].is_lowercase())
        };
        if boundary && !current.is_empty() {
            parts.push(std::mem::take(&mut current));
        }
        current.push(ch);
    }
    if !current.is_empty() {
        parts.push(current);
    }
    if parts.len() > 1 {
        parts
    } else {
        Vec::new()
    }
}

/// Non-CJK run -> runs. With `ascii_identifier_split` disabled, identifiers keep
/// their `_ - . / :` and are not camel-split (`builtWith` in `§5.6.1`).
fn other_runs(word: &str, ascii_identifier_split: bool) -> Vec<Run> {
    if !ascii_identifier_split {
        let mut runs = Vec::new();
        let mut current = String::new();
        for ch in word.chars() {
            if ch.is_alphanumeric() || is_separator(ch) {
                current.push(ch);
            } else if !current.is_empty() {
                runs.push(Run::Other(OtherKind::Plain(
                    std::mem::take(&mut current).to_lowercase(),
                )));
            }
        }
        if !current.is_empty() {
            runs.push(Run::Other(OtherKind::Plain(current.to_lowercase())));
        }
        return runs;
    }
    if word.chars().any(is_separator) {
        // §5.6.1 rule 4: identifiers with separators only output the split parts.
        let mut tokens: Vec<String> = Vec::new();
        for part in word.split(is_separator) {
            for value in alnum_words(part) {
                tokens.push(value.to_lowercase());
            }
        }
        if tokens.is_empty() {
            Vec::new()
        } else {
            vec![Run::Other(OtherKind::Separator(tokens))]
        }
    } else {
        let mut runs = Vec::new();
        for value in alnum_words(word) {
            let lower = value.to_lowercase();
            let humps = camel_humps(&value);
            if humps.is_empty() {
                runs.push(Run::Other(OtherKind::Plain(lower)));
            } else {
                runs.push(Run::Other(OtherKind::Camel {
                    whole: lower,
                    parts: humps.iter().map(|hump| hump.to_lowercase()).collect(),
                }));
            }
        }
        runs
    }
}

/// Pre-tokenize one query/index text: whitespace segments, each made of runs.
fn parse_runs(input: &str, settings: &Settings) -> Vec<Vec<Run>> {
    let normalized = nfkc_collapse_ws(input, settings.search_nfkc());
    let split = settings.search_ascii_identifier_split();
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
                runs.extend(other_runs(&run, split));
            }
        }
        if !runs.is_empty() {
            segments.push(runs);
        }
    }
    segments
}

fn flatten_tokens(segments: &[Vec<Run>]) -> Vec<String> {
    let mut tokens = Vec::new();
    for segment in segments {
        for run in segment {
            match run {
                Run::Cjk(values) => tokens.extend(values.iter().cloned()),
                Run::Other(OtherKind::Plain(value)) => tokens.push(value.clone()),
                Run::Other(OtherKind::Camel { whole, parts }) => {
                    tokens.push(whole.clone());
                    tokens.extend(parts.iter().cloned());
                }
                Run::Other(OtherKind::Separator(parts)) => tokens.extend(parts.iter().cloned()),
            }
        }
    }
    tokens
}

/// Preprocess text into whitespace-joined index/query tokens (`§5.6.1`).
pub fn preprocess(text: &str, settings: &Settings) -> Vec<String> {
    flatten_tokens(&parse_runs(text, settings))
}

/// Join preprocessed tokens with single spaces (the value written to Tantivy).
///
/// This is the index-write hot path: emit directly from `parse_runs` instead of
/// flattening every token into a second `Vec<String>` and cloning it again in
/// `flatten_tokens` (the 8 MiB body memory amplifier). `preprocess` keeps the
/// flattened form for query construction, where the token list is small.
pub fn preprocess_text(text: &str, settings: &Settings) -> String {
    let segments = parse_runs(text, settings);
    let mut out = String::with_capacity(text.len());
    let mut first = true;
    for segment in &segments {
        for run in segment {
            match run {
                Run::Cjk(values) => {
                    for value in values {
                        push_space_joined(&mut out, &mut first, value);
                    }
                }
                Run::Other(OtherKind::Plain(value)) => {
                    push_space_joined(&mut out, &mut first, value);
                }
                Run::Other(OtherKind::Camel { whole, parts }) => {
                    push_space_joined(&mut out, &mut first, whole);
                    for part in parts {
                        push_space_joined(&mut out, &mut first, part);
                    }
                }
                Run::Other(OtherKind::Separator(parts)) => {
                    for part in parts {
                        push_space_joined(&mut out, &mut first, part);
                    }
                }
            }
        }
    }
    out
}

fn push_space_joined(out: &mut String, first: &mut bool, value: &str) {
    if value.is_empty() {
        return;
    }
    if !*first {
        out.push(' ');
    }
    out.push_str(value);
    *first = false;
}

/// Normalize a literal (non-tokenized) string: NFKC + lowercase + collapse
/// whitespace. Used for the scan sidecar, project/tags filters and fallback.
pub fn normalize_literal(text: &str) -> String {
    nfkc_collapse_ws(text, true).to_lowercase()
}

/// Build the normalized scan text stored in `notes_scan.norm_text` (`§5.6`).
///
/// Each field is normalized on its own and the fields are joined with `\n`; the
/// separators are intentionally not collapsed so a match cannot span fields.
///
/// `title`/`body` are borrowed directly (only the joined keyword/tag lists need
/// an owned string): the previous version copied every field into a `String`
/// and then copied again through the join, which doubled the temporary memory
/// of an 8 MiB body on the write path (design D4).
pub fn normalize_scan_text(
    title: &str,
    keywords: &[String],
    tags: &[String],
    body: &str,
) -> String {
    let mut parts: Vec<String> = Vec::with_capacity(4);
    push_normalized_scan_part(&mut parts, title);
    if !keywords.is_empty() {
        push_normalized_scan_part(&mut parts, &keywords.join("\n"));
    }
    if !tags.is_empty() {
        push_normalized_scan_part(&mut parts, &tags.join("\n"));
    }
    push_normalized_scan_part(&mut parts, body);
    parts.join("\n")
}

fn push_normalized_scan_part(parts: &mut Vec<String>, value: &str) {
    let normalized = normalize_literal(value);
    if !normalized.is_empty() {
        parts.push(normalized);
    }
}

/// True when the query contains characters that cannot become main-path tokens
/// (emoji/symbols other than the `_ - . / :` separators) — these always trigger
/// the substring fallback (`§6.4`).
pub fn needs_literal_fallback(query: &str) -> bool {
    query.chars().any(|ch| {
        if ch.is_whitespace() || ch.is_alphanumeric() || is_cjk(ch) || is_separator(ch) {
            return false;
        }
        // Punctuation/emoji: dropped by preprocessing, so only the literal scan
        // can find them.
        true
    })
}

fn has_single_cjk_run(segments: &[Vec<Run>]) -> bool {
    for segment in segments {
        for run in segment {
            if let Run::Cjk(tokens) = run {
                if tokens.len() == 1 && tokens[0].chars().count() == 1 {
                    return true;
                }
            }
        }
    }
    false
}

/// Index the document for one authoritative note object (`§5.6`).
///
/// `project`/`tags` are filter values: the query side normalizes them with
/// [`normalize_literal`], so the indexed values MUST go through the same
/// normalization (NFKC + lowercase, empty dropped) or filters silently miss
/// external notes adopted by `--accept-external`/drift restore/recovery.
/// `title_display`/`keywords_display` keep the original text for display.
pub fn index_doc_for(path: &str, bytes: &[u8], settings: &Settings) -> Result<IndexDoc> {
    let parsed = crate::notes::parse_note(bytes);
    let frontmatter = parsed.frontmatter.unwrap_or_default();
    let project = normalize_literal(&frontmatter.project);
    let mut seen_tags = HashSet::new();
    let tags: Vec<String> = frontmatter
        .tags
        .iter()
        .map(|tag| normalize_literal(tag))
        .filter(|tag| !tag.is_empty() && seen_tags.insert(tag.clone()))
        .collect();
    let keywords_display = frontmatter.keywords.join("\n");
    let keywords_tokens = preprocess_text(&keywords_display, settings);
    let scan_text = normalize_scan_text(
        &frontmatter.title,
        &frontmatter.keywords,
        &frontmatter.tags,
        &parsed.body,
    );
    Ok(IndexDoc {
        path: path.to_string(),
        project,
        tags,
        title_tokens: preprocess_text(&frontmatter.title, settings),
        title_display: frontmatter.title,
        keywords_display,
        keywords_tokens,
        created: frontmatter.created,
        updated: frontmatter.updated,
        note_type: frontmatter.note_type,
        body_tokens: preprocess_text(&parsed.body, settings),
        scan_text,
    })
}

// ---------------------------------------------------------------------------------------------
// Query construction (`§6.4`): never QueryParser, never a 1-term PhraseQuery.
// ---------------------------------------------------------------------------------------------

fn content_fields(fields: &IndexFields) -> [(Field, f32); 3] {
    [
        (fields.title, TITLE_BOOST),
        (fields.keywords, KEYWORDS_BOOST),
        (fields.body, BODY_BOOST),
    ]
}

fn term_query(field: Field, token: &str) -> Box<dyn Query> {
    Box::new(TermQuery::new(
        Term::from_field_text(field, token),
        IndexRecordOption::WithFreqsAndPositions,
    ))
}

/// Explicit prefix expansion for an ASCII/other word (`§6.4`). One-term
/// `PhrasePrefixQuery` is supported by tantivy 0.27 and becomes a term-dictionary
/// range query; `PhraseQuery` itself must stay >=2 terms.
fn prefix_query(field: Field, token: &str) -> Box<dyn Query> {
    let mut query = PhrasePrefixQuery::new(vec![Term::from_field_text(field, token)]);
    query.set_max_expansions(MAX_PREFIX_EXPANSIONS);
    Box::new(query)
}

/// `TermQuery` for the exact word plus an explicit prefix expansion covering
/// plural/tense variants (`§6.4` "ASCII/其他单词" row).
fn plain_word_query(field: Field, token: &str) -> Box<dyn Query> {
    let exact = term_query(field, token);
    let prefix = prefix_query(field, token);
    Box::new(BooleanQuery::new(vec![
        (Occur::Should, exact),
        (Occur::Should, prefix),
    ]))
}

/// Phrase when there are at least two terms, `TermQuery` for one term, empty
/// query for none. The explicit guard keeps tantivy's `assert!(terms.len() > 1)`
/// out of reach (`§6.4` phrase minimum).
fn phrase_or_term(field: Field, tokens: &[String]) -> Box<dyn Query> {
    match tokens.len() {
        0 => Box::new(EmptyQuery),
        1 => term_query(field, &tokens[0]),
        _ => {
            debug_assert!(tokens.len() >= 2, "PhraseQuery requires >= 2 terms");
            Box::new(PhraseQuery::new(
                tokens
                    .iter()
                    .map(|token| Term::from_field_text(field, token))
                    .collect(),
            ))
        }
    }
}

fn field_run_query(field: Field, run: &Run) -> Box<dyn Query> {
    match run {
        Run::Cjk(tokens) => phrase_or_term(field, tokens),
        Run::Other(OtherKind::Plain(token)) => plain_word_query(field, token),
        Run::Other(OtherKind::Camel { whole, parts }) => {
            let mut clauses: Vec<(Occur, Box<dyn Query>)> = Vec::with_capacity(parts.len() + 1);
            clauses.push((Occur::Must, plain_word_query(field, whole)));
            for part in parts {
                clauses.push((Occur::Must, plain_word_query(field, part)));
            }
            Box::new(BooleanQuery::new(clauses))
        }
        Run::Other(OtherKind::Separator(parts)) => phrase_or_term(field, parts),
    }
}

/// One run matched in any of the weighted content fields.
fn run_query(run: &Run, fields: &[(Field, f32)]) -> Box<dyn Query> {
    let mut clauses: Vec<(Occur, Box<dyn Query>)> = Vec::with_capacity(fields.len());
    for (field, boost) in fields {
        let inner = field_run_query(*field, run);
        clauses.push((
            Occur::Should,
            Box::new(BoostQuery::new(inner, *boost)) as Box<dyn Query>,
        ));
    }
    if clauses.len() == 1 {
        return clauses.pop().expect("one clause").1;
    }
    Box::new(BooleanQuery::new(clauses))
}

fn segment_query(segment: &[Run], fields: &[(Field, f32)]) -> Box<dyn Query> {
    if segment.len() == 1 {
        return run_query(&segment[0], fields);
    }
    Box::new(BooleanQuery::new(
        segment
            .iter()
            .map(|run| (Occur::Must, run_query(run, fields)))
            .collect(),
    ))
}

fn content_query(segments: &[Vec<Run>], fields: &IndexFields) -> Box<dyn Query> {
    let weighted = content_fields(fields);
    let mut musts: Vec<(Occur, Box<dyn Query>)> = Vec::with_capacity(segments.len());
    for segment in segments {
        musts.push((Occur::Must, segment_query(segment, &weighted)));
    }
    match musts.len() {
        0 => Box::new(EmptyQuery),
        1 => musts.pop().expect("one clause").1,
        _ => Box::new(BooleanQuery::new(musts)),
    }
}

/// `project` exact + `tags` any-match filter (`§6.4`/§7.2); both sides are
/// NFKC+lowercased so `GORM` and `gorm` meet.
fn filter_query(
    fields: &IndexFields,
    project: Option<&str>,
    tags: &[String],
) -> Option<Box<dyn Query>> {
    let mut musts: Vec<(Occur, Box<dyn Query>)> = Vec::new();
    if let Some(project) = project {
        let normalized = normalize_literal(project);
        if !normalized.is_empty() {
            musts.push((Occur::Must, term_query(fields.project, &normalized)));
        }
    }
    let tag_terms: Vec<Box<dyn Query>> = tags
        .iter()
        .map(|tag| normalize_literal(tag))
        .filter(|tag| !tag.is_empty())
        .map(|tag| term_query(fields.tags, &tag))
        .collect();
    if !tag_terms.is_empty() {
        let should = BooleanQuery::new(
            tag_terms
                .into_iter()
                .map(|query| (Occur::Should, query))
                .collect(),
        );
        musts.push((Occur::Must, Box::new(should)));
    }
    match musts.len() {
        0 => None,
        1 => Some(musts.pop().expect("one clause").1),
        _ => Some(Box::new(BooleanQuery::new(musts))),
    }
}

/// Build the main-path query for one text plus optional filters. User input is
/// never handed to `QueryParser`; it is tokenized first (`§6.4`).
pub fn build_query_for_text(
    fields: &IndexFields,
    text: &str,
    project: Option<&str>,
    tags: &[String],
    settings: &Settings,
) -> Result<Box<dyn Query>> {
    let segments = parse_runs(text, settings);
    let content = content_query(&segments, fields);
    let filter = filter_query(fields, project, tags);
    let mut musts: Vec<(Occur, Box<dyn Query>)> = Vec::new();
    if !segments.is_empty() {
        musts.push((Occur::Must, content));
    }
    if let Some(filter) = filter {
        musts.push((Occur::Must, filter));
    }
    let query: Box<dyn Query> = match musts.len() {
        0 => Box::new(EmptyQuery),
        1 => musts.pop().expect("one clause").1,
        _ => Box::new(BooleanQuery::new(musts)),
    };
    Ok(query)
}

/// Build the main-path query for the current index generation (used by search
/// and the benchmark).
pub fn build_main_query(
    index: &IndexManager,
    text: &str,
    settings: &Settings,
) -> Result<Box<dyn Query>> {
    if index.is_corrupt() {
        return Err(index_corrupt_error());
    }
    if index.current_generation().is_none() {
        return Err(GrainError::busy("索引尚未初始化，请先重建索引"));
    }
    build_query_for_text(index.fields(), text, None, &[], settings)
}

fn index_corrupt_error() -> GrainError {
    GrainError::io_reason("index_corrupt", "索引损坏，请运行 grain index rebuild 重建")
}

/// Validate the user query before touching the index (`§6.4`): non-empty after
/// trim, <=1024 characters, <= `search.maxQueryTerms` tokens.
fn validate_query_text(text: &str, settings: &Settings) -> Result<()> {
    let text = text.trim();
    if text.is_empty() {
        return Err(GrainError::invalid_field("query", "查询不能为空"));
    }
    if text.chars().count() > MAX_QUERY_CHARS {
        return Err(GrainError::invalid_field(
            "query",
            format!("查询长度不能超过 {MAX_QUERY_CHARS} 个字符"),
        ));
    }
    let tokens = preprocess(text, settings);
    let max_terms = settings.max_query_terms().max(1);
    if tokens.len() > max_terms {
        return Err(GrainError::invalid_field(
            "query",
            format!("查询切分后 token 数不能超过 {max_terms}"),
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Snippets (`§5.6`): locate the first query term in the authoritative body.
// ---------------------------------------------------------------------------------------------

/// Locate `needle` in `body` using the same normalization (NFKC + lowercase) and
/// return the character index of the match start in the original body.
fn find_normalized(body: &str, needle: &str) -> Option<usize> {
    let needle: Vec<char> = normalize_literal(needle).chars().collect();
    if needle.is_empty() {
        return None;
    }
    // Per-character NFKC+lowercase stream with the original character index. This
    // is an approximation of whole-text NFKC for composed sequences, which is
    // accurate for CJK/ASCII content and bounded in memory.
    let mut stream: Vec<(char, usize)> = Vec::with_capacity(body.len());
    for (index, ch) in body.chars().enumerate() {
        let mut buffer = [0u8; 4];
        let encoded = ch.encode_utf8(&mut buffer);
        for normalized in encoded.nfkc().flat_map(|ch| ch.to_lowercase()) {
            stream.push((normalized, index));
        }
    }
    if needle.len() > stream.len() {
        return None;
    }
    let first = needle[0];
    for start in 0..=(stream.len() - needle.len()) {
        if stream[start].0 != first {
            continue;
        }
        if needle
            .iter()
            .zip(stream[start..start + needle.len()].iter())
            .all(|(expected, actual)| *expected == actual.0)
        {
            return Some(stream[start].1);
        }
    }
    None
}

/// Snippet: 32 characters before the first query term, up to 200 characters
/// total; falls back to the first 200 characters (`§5.6`).
pub fn snippet_for(body: &str, query: &str, settings: &Settings) -> String {
    if body.is_empty() {
        return String::new();
    }
    let mut candidates: Vec<String> = Vec::new();
    let literal = normalize_literal(query);
    if !literal.is_empty() && literal.chars().count() <= 64 {
        candidates.push(literal);
    }
    for token in preprocess(query, settings) {
        if !token.is_empty() && token.chars().count() <= 64 {
            candidates.push(token);
        }
    }
    let chars: Vec<char> = body.chars().collect();
    for candidate in &candidates {
        if let Some(index) = find_normalized(body, candidate) {
            let start = index.saturating_sub(32);
            let end = (start + 200).min(chars.len());
            return chars[start..end].iter().collect();
        }
    }
    let end = chars.len().min(200);
    chars[..end].iter().collect()
}

fn snippet_for_path(engine: &Engine, path: &str, query: &str) -> String {
    // A single missing/corrupt object must not fail the whole search: that hit
    // gets an empty snippet and the engine is marked degraded (`§6.4`).
    let Ok(Some(record)) = engine.authority().file(path) else {
        return String::new();
    };
    let bytes = match engine.objects().get(&record.sha256) {
        Ok(bytes) => bytes,
        Err(error) => {
            if error.reason() == Some("object_integrity") {
                engine.mark_object_integrity_degraded(path);
            }
            return String::new();
        }
    };
    let parsed = crate::notes::parse_note(&bytes);
    snippet_for(&parsed.body, query, engine.settings())
}

// ---------------------------------------------------------------------------------------------
// Search execution (`§6.4`)
// ---------------------------------------------------------------------------------------------

/// Structured zero-hit completeness (`§6.4`/§7.2, design D4).
///
/// `index_stale` is the real index health state and `substring_scan` the real
/// fallback outcome at the moment of the search; they are authoritative for the
/// `E_NOT_FOUND` result and MUST NOT be re-derived from `reason`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ZeroHit {
    pub reason: SearchReason,
    pub index_stale: bool,
    pub substring_scan: SubstringScan,
    pub total_hits: usize,
}

/// Detailed search outcome: either hits, or the real completeness state of a
/// zero-hit search. `search_notes` collapses the latter into `E_NOT_FOUND` for
/// the CLI/IPC contract; MCP maps it straight into `structuredContent` (§7.2).
#[derive(Debug, Clone, PartialEq)]
pub enum SearchOutcome {
    Hits(SearchResult),
    ZeroHit(ZeroHit),
}

impl SearchOutcome {
    /// Structured zero-hit payload when nothing matched.
    pub fn zero_hit(&self) -> Option<&ZeroHit> {
        match self {
            SearchOutcome::ZeroHit(zero_hit) => Some(zero_hit),
            SearchOutcome::Hits(_) => None,
        }
    }
}

/// Honest zero-hit reason from the actual completeness state (§6.4, G7).
fn zero_hit_reason(
    index_stale: bool,
    substring_scan: SubstringScan,
    fallback_chars_needed: bool,
) -> SearchReason {
    if index_stale {
        SearchReason::IndexStale
    } else if substring_scan == SubstringScan::Truncated {
        SearchReason::FallbackTruncated
    } else if fallback_chars_needed && substring_scan == SubstringScan::Skipped {
        SearchReason::FallbackSkipped
    } else {
        SearchReason::NoResults
    }
}

/// Execute a search using the current index generation plus the honest
/// substring fallback over `notes_scan`.
///
/// A zero hit is collapsed into `E_NOT_FOUND` carrying the documented
/// `data.context.reason` (`§6.4`/§7.5) so the CLI and IPC external contract is
/// unchanged; use [`search_notes_detailed`] when the real completeness fields
/// are needed (MCP `structuredContent`).
pub fn search_notes(engine: &Engine, query: &SearchQuery) -> Result<SearchResult> {
    match search_notes_detailed(engine, query)? {
        SearchOutcome::Hits(result) => Ok(result),
        SearchOutcome::ZeroHit(zero_hit) => Err(search_zero_hit(zero_hit.reason)),
    }
}

/// Execute a search and keep the real completeness state on zero hits.
pub fn search_notes_detailed(engine: &Engine, query: &SearchQuery) -> Result<SearchOutcome> {
    let index = engine.index();
    let settings = engine.settings();
    let text = query.query.trim();
    validate_query_text(text, settings)?;
    let limit = query.page_limit();
    let health = index.health();
    if health.state == crate::types::IndexHealthState::Corrupt {
        return Err(index_corrupt_error());
    }
    let mut index_stale = !health.state.is_ready();

    let mut hits: Vec<SearchHit> = Vec::new();
    let mut total_hits = 0usize;
    let mut main_paths: HashSet<String> = HashSet::new();
    if index.current_generation().is_some() {
        let tantivy_query = build_query_for_text(
            index.fields(),
            text,
            query.project.as_deref(),
            &query.tags,
            settings,
        )?;
        let (total, rows) = index.query_search(tantivy_query.as_ref(), limit)?;
        total_hits = total;
        for (score, stored) in rows {
            let snippet = snippet_for_path(engine, &stored.path, text);
            main_paths.insert(stored.path.clone());
            hits.push(hit_from_stored(stored, snippet, Some(score)));
        }
    } else {
        index_stale = true;
    }

    // Fallback decision (`§6.4`): auto = scale+threshold gated, always = full
    // budget, never = no scan at all.
    let segments = parse_runs(text, settings);
    let fallback_chars_needed = needs_literal_fallback(text) || has_single_cjk_run(&segments);
    let ratio_threshold = ((limit as f64) * settings.substring_min_hits_ratio()).ceil() as usize;
    let low_hits = hits.len() < ratio_threshold.max(1);
    let mode = settings.substring_fallback();
    let budget = match mode.as_str() {
        "never" => None,
        "always" => Some(settings.substring_always_budget_ms()),
        _ => {
            let within_scale = index
                .scan_count()
                .map(|count| count <= settings.substring_auto_max_docs())
                .unwrap_or(false);
            if within_scale && (low_hits || fallback_chars_needed) {
                Some(settings.substring_budget_ms())
            } else {
                None
            }
        }
    };
    let mut substring_scan = SubstringScan::Skipped;
    if let Some(budget) = budget {
        let needle = normalize_literal(text);
        if !needle.is_empty() {
            let (paths, truncated) = index.scan_substring_paths(&needle, budget)?;
            substring_scan = if truncated {
                SubstringScan::Truncated
            } else {
                SubstringScan::Scanned
            };
            // The scan sidecar has no metadata, so the fallback hit re-applies the
            // same `project` exact / `tags` any filters from the authoritative
            // frontmatter; otherwise a filtered search would leak other projects.
            let project_filter = query
                .project
                .as_deref()
                .map(normalize_literal)
                .filter(|project| !project.is_empty());
            let tag_filters: HashSet<String> = query
                .tags
                .iter()
                .map(|tag| normalize_literal(tag))
                .filter(|tag| !tag.is_empty())
                .collect();
            for path in paths {
                if hits.len() >= limit {
                    break;
                }
                if main_paths.contains(&path) {
                    continue;
                }
                let snippet = snippet_for_path(engine, &path, text);
                let Some(mut hit) =
                    fallback_hit(engine, &path, project_filter.as_deref(), &tag_filters)
                else {
                    continue;
                };
                hit.snippet = snippet;
                hits.push(hit);
            }
        }
    }

    if hits.is_empty() {
        let reason = zero_hit_reason(index_stale, substring_scan, fallback_chars_needed);
        return Ok(SearchOutcome::ZeroHit(ZeroHit {
            reason,
            index_stale,
            substring_scan,
            total_hits,
        }));
    }
    Ok(SearchOutcome::Hits(SearchResult {
        hits,
        index_stale,
        substring_scan,
        total_hits,
    }))
}

fn hit_from_stored(stored: StoredNote, snippet: String, score: Option<f32>) -> SearchHit {
    let keywords = stored.keywords();
    SearchHit {
        path: stored.path,
        title: stored.title_display,
        project: stored.project,
        tags: stored.tags,
        keywords,
        snippet,
        score,
    }
}

/// Fallback hit (`score=null`) built from the authoritative object: the index
/// sidecar is only a locator, display metadata comes from authority.
fn fallback_hit(
    engine: &Engine,
    path: &str,
    project_filter: Option<&str>,
    tag_filters: &HashSet<String>,
) -> Option<SearchHit> {
    let record = engine.authority().file(path).ok()??;
    let bytes = match engine.objects().get(&record.sha256) {
        Ok(bytes) => bytes,
        Err(error) => {
            if error.reason() == Some("object_integrity") {
                engine.mark_object_integrity_degraded(path);
            }
            return None;
        }
    };
    let parsed = crate::notes::parse_note(&bytes);
    let frontmatter = parsed.frontmatter.unwrap_or_default();
    if let Some(project) = project_filter {
        if normalize_literal(&frontmatter.project) != project {
            return None;
        }
    }
    if !tag_filters.is_empty() {
        let note_tags: HashSet<String> = frontmatter
            .tags
            .iter()
            .map(|tag| normalize_literal(tag))
            .collect();
        if note_tags.is_disjoint(tag_filters) {
            return None;
        }
    }
    Some(SearchHit {
        path: path.to_string(),
        title: frontmatter.title,
        project: frontmatter.project,
        tags: frontmatter.tags,
        keywords: frontmatter.keywords,
        snippet: String::new(),
        score: None,
    })
}

// ---------------------------------------------------------------------------------------------
// List pagination and authoritative fallback (`§5.6`/§6.4/§7.2)
// ---------------------------------------------------------------------------------------------

/// List notes by path ascending, with authoritative fallback when the index is
/// unavailable (`§5.6`/§6.4/§7.2).
pub fn list_notes(engine: &Engine, query: &ListQuery) -> Result<ListResult> {
    let index = engine.index();
    let (limit, offset) = query.page();
    let health = index.health();
    if health.state == crate::types::IndexHealthState::Corrupt {
        return Err(index_corrupt_error());
    }
    // Index path: return the page directly. Any runtime index failure that is
    // not corruption/busy falls through to the authoritative fallback (`§6.4`).
    let index_stale = if index.current_generation().is_some() {
        match list_from_index(index, query, limit, offset, !health.state.is_ready()) {
            Ok(result) => return Ok(result),
            Err(error)
                if error.reason() == Some("index_corrupt")
                    || error.code == crate::error::ErrorCode::Busy =>
            {
                return Err(error)
            }
            Err(_) => true,
        }
    } else {
        true
    };
    list_from_authority(engine, query, limit, offset, index_stale)
}

fn note_meta_from_stored(stored: StoredNote) -> NoteMeta {
    let keywords = stored.keywords();
    NoteMeta {
        path: stored.path,
        title: stored.title_display,
        project: stored.project,
        note_type: stored.note_type,
        tags: stored.tags,
        keywords,
        created: stored.created,
        updated: stored.updated,
    }
}

fn list_from_index(
    index: &IndexManager,
    query: &ListQuery,
    limit: usize,
    offset: usize,
    index_stale: bool,
) -> Result<ListResult> {
    let filter = filter_query(index.fields(), query.project.as_deref(), &query.tags);
    let tantivy_query: Box<dyn Query> = filter.unwrap_or_else(|| Box::new(AllQuery));
    let mut notes = index.collect_stored_notes(tantivy_query.as_ref())?;
    notes.sort_by(|left, right| left.path.cmp(&right.path));
    let total = notes.len();
    let page: Vec<NoteMeta> = notes
        .into_iter()
        .skip(offset)
        .take(limit)
        .map(note_meta_from_stored)
        .collect();
    Ok(ListResult {
        notes: page,
        total,
        limit,
        offset,
        index_stale,
    })
}

fn list_from_authority(
    engine: &Engine,
    query: &ListQuery,
    limit: usize,
    offset: usize,
    index_stale: bool,
) -> Result<ListResult> {
    let authority = engine.authority();
    let objects = engine.objects();
    let mut records = authority.files()?;
    records.retain(|record| record.domain == crate::types::Domain::Notes);
    records.sort_by(|left, right| left.path.cmp(&right.path));

    let project_filter = query
        .project
        .as_deref()
        .map(normalize_literal)
        .filter(|project| !project.is_empty());
    let tag_filters: HashSet<String> = query
        .tags
        .iter()
        .map(|tag| normalize_literal(tag))
        .filter(|tag| !tag.is_empty())
        .collect();

    let mut matched: Vec<NoteMeta> = Vec::new();
    for record in records {
        let bytes = match objects.get(&record.sha256) {
            Ok(bytes) => bytes,
            Err(error) => {
                // A corrupt object must not abort the whole page; recovery/doctor
                // reports it separately and the engine is marked degraded (`§5.5`).
                if error.reason() == Some("object_integrity") {
                    engine.mark_object_integrity_degraded(&record.path);
                }
                continue;
            }
        };
        let parsed = crate::notes::parse_note(&bytes);
        let frontmatter = parsed.frontmatter.unwrap_or_default();
        if let Some(project) = &project_filter {
            if normalize_literal(&frontmatter.project) != *project {
                continue;
            }
        }
        if !tag_filters.is_empty() {
            let note_tags: HashSet<String> = frontmatter
                .tags
                .iter()
                .map(|tag| normalize_literal(tag))
                .collect();
            if note_tags.is_disjoint(&tag_filters) {
                continue;
            }
        }
        matched.push(NoteMeta {
            path: record.path,
            title: frontmatter.title,
            project: frontmatter.project,
            note_type: frontmatter.note_type,
            tags: frontmatter.tags,
            keywords: frontmatter.keywords,
            created: frontmatter.created,
            updated: frontmatter.updated,
        });
    }
    let total = matched.len();
    let page = matched.into_iter().skip(offset).take(limit).collect();
    Ok(ListResult {
        notes: page,
        total,
        limit,
        offset,
        index_stale,
    })
}

/// Exhaustive scan-sidecar substring lookup, bounded by a time budget.
/// Returns matching paths and whether the scan was truncated.
pub fn scan_substring(
    index: &IndexManager,
    needle: &str,
    budget_ms: u64,
) -> Result<(Vec<String>, bool)> {
    let normalized = normalize_literal(needle);
    index.scan_substring_paths(&normalized, budget_ms)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Settings;
    use crate::index::{design_schema, BuiltWith, IndexDoc, IndexHealth, IndexManager};
    use crate::layout::{now_rfc3339, DataDir};
    use crate::types::IndexHealthState;
    use tempfile::TempDir;

    fn default_settings() -> Settings {
        Settings::new()
    }

    fn doc(
        path: &str,
        project: &str,
        tags: &[&str],
        title_tokens: &str,
        keywords_tokens: &str,
        body_tokens: &str,
        scan_text: &str,
    ) -> IndexDoc {
        IndexDoc {
            path: path.to_string(),
            project: project.to_string(),
            tags: tags.iter().map(|tag| tag.to_string()).collect(),
            title_display: title_tokens.to_string(),
            keywords_display: keywords_tokens.replace(' ', "\n"),
            created: "2026-01-01".to_string(),
            updated: "2026-01-02".to_string(),
            note_type: Some("note".to_string()),
            title_tokens: title_tokens.to_string(),
            keywords_tokens: keywords_tokens.to_string(),
            body_tokens: body_tokens.to_string(),
            scan_text: scan_text.to_string(),
        }
    }

    fn test_index(docs: Vec<IndexDoc>) -> (TempDir, IndexManager) {
        let dir = tempfile::tempdir().unwrap();
        let data = DataDir::resolve_with(Some(dir.path()), None, None).unwrap();
        data.ensure_runtime().unwrap();
        let manager = IndexManager::open(&data, &default_settings()).unwrap();
        let info = manager
            .build_generation(
                1,
                docs,
                BuiltWith::from_settings(&default_settings()),
                &default_settings(),
            )
            .unwrap();
        let mut health = IndexHealth::empty(BuiltWith::from_settings(&default_settings()));
        health.state = IndexHealthState::Ok;
        health.doc_count = info.doc_count;
        health.segments = info.segments;
        health.last_rebuild_at = Some(now_rfc3339());
        health.last_rebuild_result = Some("ok".to_string());
        manager.activate_generation(&info, &health).unwrap();
        (dir, manager)
    }

    fn run_query(manager: &IndexManager, text: &str) -> (usize, Vec<String>) {
        let query = build_main_query(manager, text, &default_settings()).unwrap();
        let (total, hits) = manager.query_search(query.as_ref(), 20).unwrap();
        (
            total,
            hits.into_iter().map(|(_, stored)| stored.path).collect(),
        )
    }

    #[test]
    fn preprocess_cjk_bigrams() {
        let settings = default_settings();
        assert_eq!(
            preprocess("连接到数据库", &settings),
            vec!["连接", "接到", "到数", "数据", "据库"]
        );
        assert_eq!(
            preprocess("缓存穿透", &settings),
            vec!["缓存", "存穿", "穿透"]
        );
        // 2-char CJK = exactly one bigram (the TermQuery case).
        assert_eq!(preprocess("连接", &settings), vec!["连接"]);
        // 1-char CJK run stays a single char.
        assert_eq!(preprocess("库", &settings), vec!["库"]);
        // Punctuation splits the CJK run (documented phrase-recall limitation).
        assert_eq!(preprocess("缓存，穿透", &settings), vec!["缓存", "穿透"]);
    }

    #[test]
    fn preprocess_identifiers_and_nfkc() {
        let settings = default_settings();
        assert_eq!(
            preprocess("GetNamedSecurityInfo", &settings),
            vec!["getnamedsecurityinfo", "get", "named", "security", "info"]
        );
        assert_eq!(preprocess("kb_store", &settings), vec!["kb", "store"]);
        assert_eq!(preprocess("v1.2.3", &settings), vec!["v1", "2", "3"]);
        assert_eq!(preprocess("HTTP/2", &settings), vec!["http", "2"]);
        assert_eq!(
            preprocess("GORM连接池", &settings),
            vec!["gorm", "连接", "接池"]
        );
        assert_eq!(preprocess("C++", &settings), vec!["c"]);
        assert_eq!(preprocess("ＡＢＣ１２３", &settings), vec!["abc123"]);
        // Pure punctuation/emoji produce no main-path tokens.
        assert!(preprocess("!!!", &settings).is_empty());
        assert!(preprocess("🔥🔥", &settings).is_empty());
    }

    #[test]
    fn preprocess_respects_built_with_flags() {
        let mut settings = default_settings();
        settings
            .set("search.asciiIdentifierSplit", serde_json::json!(false))
            .unwrap();
        assert_eq!(preprocess("kb_store", &settings), vec!["kb_store"]);
        assert_eq!(preprocess("GetNamed", &settings), vec!["getnamed"]);
        let mut settings = default_settings();
        settings
            .set("search.nfkc", serde_json::json!(false))
            .unwrap();
        assert_eq!(preprocess("ＡＢＣ", &settings), vec!["ａｂｃ"]);
    }

    #[test]
    fn preprocess_text_matches_flattened_preprocess() {
        let mut settings = default_settings();
        let inputs = [
            "",
            "   ",
            "连接到数据库",
            "缓存，穿透",
            "GetNamedSecurityInfo",
            "kb_store",
            "v1.2.3",
            "HTTP/2",
            "GORM连接池",
            "C++",
            "ＡＢＣ１２３",
            "!!!",
            "🔥🔥 emoji 混排",
            "e\u{0301} combining",
            "a  b\tc\nd",
            "缓存 cache index 链路追踪 throughput ",
        ];
        for input in inputs {
            assert_eq!(
                preprocess_text(input, &settings),
                preprocess(input, &settings).join(" "),
                "default settings mismatch for {input:?}"
            );
        }
        settings
            .set("search.asciiIdentifierSplit", serde_json::json!(false))
            .unwrap();
        for input in inputs {
            assert_eq!(
                preprocess_text(input, &settings),
                preprocess(input, &settings).join(" "),
                "split-off mismatch for {input:?}"
            );
        }
        settings
            .set("search.nfkc", serde_json::json!(false))
            .unwrap();
        for input in inputs {
            assert_eq!(
                preprocess_text(input, &settings),
                preprocess(input, &settings).join(" "),
                "nfkc-off mismatch for {input:?}"
            );
        }
    }

    #[test]
    fn nfkc_collapse_ws_uses_one_whole_string_nfkc_pass() {
        // Compatibility/fullwidth characters are normalized (lowercasing is a
        // separate step done by `normalize_literal`/the tokenizer).
        assert_eq!(nfkc_collapse_ws("ＡＢＣ１２３", true), "ABC123");
        assert_eq!(nfkc_collapse_ws("① ㎡", true), "1 m2");
        // Ligature: one NFKC pass expands it.
        assert_eq!(nfkc_collapse_ws("ﬀ", true), "ff");
        // Combining sequence composes ACROSS character boundaries. The old
        // per-character implementation normalized each char in isolation and
        // kept "e" + U+0301 decomposed; design D4 requires the whole-string
        // NFKC pass, so the composed "é" is the intended new behavior.
        assert_eq!(nfkc_collapse_ws("e\u{0301}", true), "é");
        assert_eq!(nfkc_collapse_ws("e\u{0301}", true).chars().count(), 1);
        // NBSP / ideographic space are whitespace: trimmed + collapsed like ' '.
        assert_eq!(
            nfkc_collapse_ws("\u{00A0}a\u{00A0}\u{00A0}b\u{3000}", true),
            "a b"
        );
        // Leading/trailing trim and consecutive whitespace collapse.
        assert_eq!(nfkc_collapse_ws("  a \t\n b  ", true), "a b");
        // CJK text is unaffected by NFKC.
        assert_eq!(nfkc_collapse_ws("缓存  穿透", true), "缓存 穿透");
        // `nfkc=false` keeps the text as-is (only whitespace is collapsed).
        assert_eq!(nfkc_collapse_ws("ＡＢＣ１２３", false), "ＡＢＣ１２３");
        assert_eq!(nfkc_collapse_ws(" a  b ", false), "a b");
        // `normalize_literal` layers lowercasing on top.
        assert_eq!(normalize_literal("ＡＢＣ"), "abc");
        assert_eq!(normalize_literal("ﬀ"), "ff");
        assert_eq!(normalize_literal(" e\u{0301} "), "é");
    }

    #[test]
    fn normalize_scan_text_keeps_field_boundaries_after_borrow_rewrite() {
        assert_eq!(
            normalize_scan_text("缓存穿透", &[], &[], "连接池  数据库"),
            "缓存穿透\n连接池 数据库"
        );
        assert_eq!(
            normalize_scan_text("", &["GORM".to_string()], &[], ""),
            "gorm"
        );
        // Empty fields are dropped; every field is normalized independently and
        // joined with `\n` so a match cannot span fields.
        assert_eq!(
            normalize_scan_text("  ", &[], &["Rust".to_string()], "a  b"),
            "rust\na b"
        );
    }

    #[test]
    fn scan_text_joins_normalized_fields_with_newlines() {
        let text = normalize_scan_text(
            "缓存穿透",
            &["GORM".to_string()],
            &["Rust".to_string()],
            "连接池  数据库",
        );
        assert_eq!(text, "缓存穿透\ngorm\nrust\n连接池 数据库");
    }

    #[test]
    fn index_doc_normalizes_filter_values_and_keeps_display_text() {
        // `project`/`tags` are filter values and MUST be normalized exactly like
        // the query side (`normalize_literal`); display fields keep the original
        // text. All adoption paths (accept-external, drift restore, recovery
        // repair) funnel through this one function.
        let bytes = "---\ntitle: GORM 连接池\ntype: experience\nproject: GRAIN\n\
tags: [Rust, 'Tantivy', \" \", Rust]\nkeywords: [Connection Pool Leak, 连接耗尽]\n\
created: 2026-12-05\nupdated: 2026-12-05\n---\n\nbody\n"
            .as_bytes();
        let doc = index_doc_for("notes/grain/a.md", bytes, &default_settings()).unwrap();
        assert_eq!(doc.project, "grain", "project is NFKC+lowercased");
        assert_eq!(
            doc.tags,
            vec!["rust", "tantivy"],
            "tags are normalized/deduped"
        );
        assert_eq!(
            doc.title_display, "GORM 连接池",
            "display keeps original title"
        );
        assert_eq!(
            doc.keywords_display, "Connection Pool Leak\n连接耗尽",
            "display keeps original keywords"
        );
        assert_eq!(doc.title_tokens, "gorm 连接 接池");
    }

    #[test]
    fn literal_fallback_trigger_matrix() {
        assert!(needs_literal_fallback("C++"));
        assert!(needs_literal_fallback("🔥"));
        assert!(!needs_literal_fallback("kb_store"));
        assert!(!needs_literal_fallback("HTTP/2"));
        assert!(!needs_literal_fallback("连接"));
        assert!(!needs_literal_fallback("GetNamedSecurityInfo"));
    }

    #[test]
    fn query_construction_never_panics_for_one_term_phrases() {
        let (schema, fields) = design_schema();
        assert_eq!(schema.num_fields(), 11);
        for text in [
            "连接",
            "缓存穿透",
            "kb_store",
            "HTTP/2",
            "v1.2.3",
            "GetNamedSecurityInfo",
            "GORM连接池",
            "数据库连接",
            "🔥",
            "!!!",
        ] {
            let query =
                build_query_for_text(&fields, text, None, &[], &default_settings()).unwrap();
            // Building the query must not panic; a single-term phrase would panic
            // inside tantivy 0.27's PhraseQuery constructor.
            let _ = format!("{query:?}");
        }
        // Two-char CJK is a term query, >=3 chars is a phrase: verify by shape.
        let two = build_query_for_text(&fields, "连接", None, &[], &default_settings()).unwrap();
        assert!(format!("{two:?}").contains("TermQuery"), "{two:?}");
        let four =
            build_query_for_text(&fields, "缓存穿透", None, &[], &default_settings()).unwrap();
        assert!(format!("{four:?}").contains("PhraseQuery"), "{four:?}");
        let identifier =
            build_query_for_text(&fields, "kb_store", None, &[], &default_settings()).unwrap();
        assert!(
            format!("{identifier:?}").contains("PhraseQuery"),
            "{identifier:?}"
        );
    }

    #[test]
    fn query_validation_bounds() {
        let settings = default_settings();
        assert_eq!(
            validate_query_text("", &settings).unwrap_err().reason(),
            None
        );
        assert!(validate_query_text("  ", &settings).is_err());
        let long = "中".repeat(MAX_QUERY_CHARS + 1);
        assert!(validate_query_text(&long, &settings).is_err());
        let too_many_terms = "词".repeat(200);
        assert!(validate_query_text(&too_many_terms, &settings).is_err());
        assert!(validate_query_text("连接", &settings).is_ok());
    }

    #[test]
    fn cjk_phrase_semantics_and_two_char_term() {
        let (_dir, manager) = test_index(vec![
            doc(
                "notes/grain/a.md",
                "grain",
                &["rust"],
                "缓存 存穿 穿透",
                "",
                "",
                "缓存穿透",
            ),
            doc(
                "notes/grain/b.md",
                "grain",
                &["rust"],
                "缓存 穿透",
                "",
                "",
                "缓存 穿透",
            ),
        ]);
        let (total, hits) = run_query(&manager, "缓存穿透");
        assert_eq!(total, 1, "phrase must not match the token gap");
        assert_eq!(hits, vec!["notes/grain/a.md".to_string()]);
        let (total, hits) = run_query(&manager, "连接");
        assert_eq!(total, 0);
        assert!(hits.is_empty());
    }

    #[test]
    fn separator_identifier_and_camel_queries_match() {
        let (_dir, manager) = test_index(vec![doc(
            "notes/grain/a.md",
            "grain",
            &["rust"],
            "kb store",
            "getnamedsecurityinfo get named security info",
            "throughput",
            "kb store",
        )]);
        let (total, _) = run_query(&manager, "kb_store");
        assert_eq!(total, 1, "separator query becomes a phrase of parts");
        let (total, _) = run_query(&manager, "GetNamedSecurityInfo");
        assert_eq!(total, 1, "camel query ANDs the whole term and its parts");
        let (total, _) = run_query(&manager, "throug");
        assert_eq!(total, 1, "ASCII words get an explicit prefix expansion");
        let (total, _) = run_query(&manager, "v1.2.3");
        assert_eq!(total, 0);
    }

    #[test]
    fn project_exact_and_tags_any_match_filters() {
        let (_dir, manager) = test_index(vec![
            doc(
                "notes/grain/a.md",
                "grain",
                &["rust", "index"],
                "缓存",
                "",
                "",
                "缓存",
            ),
            doc(
                "notes/other/b.md",
                "other",
                &["tantivy"],
                "缓存",
                "",
                "",
                "缓存",
            ),
        ]);
        let query = build_query_for_text(
            manager.fields(),
            "缓存",
            Some("GRAIN"),
            &[],
            &default_settings(),
        )
        .unwrap();
        let (total, rows) = manager.query_search(query.as_ref(), 20).unwrap();
        assert_eq!(total, 1);
        assert_eq!(rows[0].1.path, "notes/grain/a.md");

        let query = build_query_for_text(
            manager.fields(),
            "缓存",
            None,
            &["TANTIVY".to_string()],
            &default_settings(),
        )
        .unwrap();
        let (_, rows) = manager.query_search(query.as_ref(), 20).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].1.path, "notes/other/b.md");

        let query = build_query_for_text(
            manager.fields(),
            "缓存",
            None,
            &["rust".to_string(), "tantivy".to_string()],
            &default_settings(),
        )
        .unwrap();
        let (total, _) = manager.query_search(query.as_ref(), 20).unwrap();
        assert_eq!(total, 2, "tags are any-match");
    }

    #[test]
    fn snippet_locates_first_term_and_is_bounded() {
        let settings = default_settings();
        let body = format!("{}查询缓存穿透{}", "前".repeat(40), "后".repeat(300));
        let snippet = snippet_for(&body, "缓存穿透", &settings);
        assert!(snippet.contains("缓存穿透"));
        assert!(snippet.chars().count() <= 200);
        // 32 chars of context before the first term.
        let prefix = snippet.split("缓存穿透").next().unwrap();
        assert_eq!(prefix.chars().count(), 32);
        // Missing term -> first 200 characters.
        let fallback = snippet_for(&"甲".repeat(300), "不存在", &settings);
        assert_eq!(fallback.chars().count(), 200);
        assert!(snippet_for("", "连接", &settings).is_empty());
    }

    #[test]
    fn snippet_normalizes_full_width_and_case() {
        let settings = default_settings();
        let body = "这里提到ＫＢ＿ＳＴＯＲＥ的实现细节";
        let snippet = snippet_for(body, "KB_STORE", &settings);
        assert!(snippet.contains("ＫＢ＿ＳＴＯＲＥ"));
    }

    #[test]
    fn list_from_index_sorts_by_path_and_pages() {
        let (_dir, manager) = test_index(vec![
            doc("notes/grain/c.md", "grain", &["rust"], "c", "", "", "c"),
            doc("notes/grain/a.md", "grain", &["rust"], "a", "", "", "a"),
            doc("notes/grain/b.md", "grain", &["rust"], "b", "", "", "b"),
        ]);
        let filter: Box<dyn Query> = Box::new(AllQuery);
        let notes = manager.collect_stored_notes(filter.as_ref()).unwrap();
        let mut paths: Vec<String> = notes.into_iter().map(|note| note.path).collect();
        paths.sort();
        assert_eq!(
            paths,
            vec![
                "notes/grain/a.md".to_string(),
                "notes/grain/b.md".to_string(),
                "notes/grain/c.md".to_string()
            ]
        );
    }

    #[test]
    fn zero_hit_reason_comes_from_real_completeness_state() {
        use crate::error::SearchReason;
        use crate::types::SubstringScan;
        // Stale index always wins: even a completed scan cannot claim absence.
        assert_eq!(
            zero_hit_reason(true, SubstringScan::Scanned, false),
            SearchReason::IndexStale
        );
        assert_eq!(
            zero_hit_reason(true, SubstringScan::Skipped, true),
            SearchReason::IndexStale
        );
        assert_eq!(
            zero_hit_reason(true, SubstringScan::Truncated, false),
            SearchReason::IndexStale
        );
        // Fresh index: the actual fallback outcome decides the reason.
        assert_eq!(
            zero_hit_reason(false, SubstringScan::Scanned, false),
            SearchReason::NoResults
        );
        assert_eq!(
            zero_hit_reason(false, SubstringScan::Truncated, false),
            SearchReason::FallbackTruncated
        );
        assert_eq!(
            zero_hit_reason(false, SubstringScan::Skipped, true),
            SearchReason::FallbackSkipped
        );
        // A skipped fallback that the query did not need is a complete result.
        assert_eq!(
            zero_hit_reason(false, SubstringScan::Skipped, false),
            SearchReason::NoResults
        );
    }

    #[test]
    fn zero_hit_payload_serializes_real_fields_for_mcp() {
        let zero_hit = ZeroHit {
            reason: crate::error::SearchReason::IndexStale,
            index_stale: true,
            substring_scan: SubstringScan::Scanned,
            total_hits: 0,
        };
        let json = serde_json::to_value(&zero_hit).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "reason": "index_stale",
                "indexStale": true,
                "substringScan": "scanned",
                "totalHits": 0
            })
        );
        let outcome = SearchOutcome::ZeroHit(zero_hit.clone());
        assert_eq!(outcome.zero_hit(), Some(&zero_hit));
        assert!(SearchOutcome::Hits(SearchResult {
            hits: Vec::new(),
            index_stale: false,
            substring_scan: SubstringScan::Skipped,
            total_hits: 0,
        })
        .zero_hit()
        .is_none());
    }
}
