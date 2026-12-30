use crate::extract::{ExtractedDoc, SectionSpan};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::ops::{Bound, Range};
use std::path::Path;
use tantivy::collector::{Collector, Count, SegmentCollector, TopDocs};
use tantivy::query::{BooleanQuery, Occur, Query, QueryClone, QueryParser, RangeQuery, RegexQuery, TermQuery};
use tantivy::schema::{
    Field, IndexRecordOption, Schema, TextFieldIndexing, TextOptions, Value, FAST, STORED, STRING,
};
use tantivy::snippet::SnippetGenerator;
use tantivy::tokenizer::{LowerCaser, RemoveLongFilter, SimpleTokenizer, TextAnalyzer, AsciiFoldingFilter};
use tantivy::{doc, DocAddress, Index, IndexReader, IndexWriter, Order, ReloadPolicy, SegmentReader, TantivyDocument, Term};
use thiserror::Error;

pub const SCHEMA_VERSION: &str = "2";
pub const HANAP_TOKENIZER: &str = "hanap_text";
const FILENAME_BOOST: f32 = 3.0;
const FILENAME_EXACT_BOOST: f32 = 6.0;
const REL_PATH_BOOST: f32 = 1.4;
const SNIPPET_MAX_CHARS: usize = 180;
const FALLBACK_EXCERPT_CHARS: usize = 160;
const DEFAULT_LIMIT: usize = 50;
const MAX_LIMIT: usize = 200;

#[derive(Debug, Error)]
pub enum IndexError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("tantivy error: {0}")]
    Tantivy(#[from] tantivy::TantivyError),
    #[error("open directory error: {0}")]
    OpenDir(#[from] tantivy::directory::error::OpenDirectoryError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchMode {
    #[default]
    Normal,
    Fuzzy,
    Regex,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SortBy {
    #[default]
    Relevance,
    Newest,
    Largest,
    Name,
}

#[derive(Debug, Clone, Default)]
pub struct SearchOptions {
    pub query: String,
    pub exts: Vec<String>,
    pub modified_days: Option<u64>,
    pub min_size_bytes: Option<u64>,
    pub max_size_bytes: Option<u64>,
    pub mode: SearchMode,
    pub sort: SortBy,
    pub limit: usize,
    pub offset: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnippetFragment {
    pub text: String,
    pub hit: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchHit {
    pub rel_path: String,
    pub abs_path: String,
    pub filename: String,
    pub ext: String,
    pub score: f32,
    pub mtime_ns: u64,
    pub size_bytes: u64,
    pub index_kind: String,
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub section_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    pub snippet: Vec<SnippetFragment>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResult {
    pub total: usize,
    pub hits: Vec<SearchHit>,
    #[serde(default)]
    pub facets: BTreeMap<String, usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub syntax_warning: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocumentDetail {
    pub rel_path: String,
    pub abs_path: String,
    pub filename: String,
    pub ext: String,
    pub mtime_ns: u64,
    pub size_bytes: u64,
    pub index_kind: String,
    pub truncated: bool,
    #[serde(default)]
    pub sections: Vec<SectionSpan>,
    pub body: String,
}

#[derive(Clone, Copy)]
pub struct HanapFields {
    pub rel_path: Field,
    pub rel_path_text: Field,
    pub abs_path: Field,
    pub filename: Field,
    pub filename_exact: Field,
    pub ext: Field,
    pub mtime_ns: Field,
    pub size_bytes: Field,
    pub index_kind: Field,
    pub truncated: Field,
    pub sections_json: Field,
    pub body: Field,
}

fn hanap_text_options(stored: bool) -> TextOptions {
    let indexing = TextFieldIndexing::default()
        .set_tokenizer(HANAP_TOKENIZER)
        .set_index_option(IndexRecordOption::WithFreqsAndPositions);
    let opts = TextOptions::default().set_indexing_options(indexing);
    if stored { opts.set_stored() } else { opts }
}

pub fn build_schema() -> (Schema, HanapFields) {
    let mut builder = Schema::builder();
    let rel_path = builder.add_text_field("rel_path", STRING | STORED);
    let rel_path_text = builder.add_text_field("rel_path_text", hanap_text_options(false));
    let abs_path = builder.add_text_field("abs_path", STORED);
    let filename = builder.add_text_field("filename", hanap_text_options(true));
    let filename_exact = builder.add_text_field("filename_exact", STRING);
    let ext = builder.add_text_field("ext", STRING | FAST | STORED);
    let mtime_ns = builder.add_u64_field("mtime_ns", tantivy::schema::INDEXED | FAST | STORED);
    let size_bytes = builder.add_u64_field("size_bytes", tantivy::schema::INDEXED | FAST | STORED);
    let index_kind = builder.add_text_field("index_kind", STRING | FAST | STORED);
    let truncated = builder.add_u64_field("truncated", STORED);
    let sections_json = builder.add_text_field("sections_json", STORED);
    let body = builder.add_text_field("body", hanap_text_options(true));

    let schema = builder.build();
    let fields = HanapFields {
        rel_path,
        rel_path_text,
        abs_path,
        filename,
        filename_exact,
        ext,
        mtime_ns,
        size_bytes,
        index_kind,
        truncated,
        sections_json,
        body,
    };
    (schema, fields)
}

fn register_tokenizers(index: &Index) {
    let analyzer = TextAnalyzer::builder(SimpleTokenizer::default())
        .filter(RemoveLongFilter::limit(60))
        .filter(LowerCaser)
        .filter(AsciiFoldingFilter)
        .build();
    index.tokenizers().register(HANAP_TOKENIZER, analyzer);
}

/// Fast-field extension facet collector counting all matching docs without allocating strings in the hot loop.
struct ExtFacetCollector;

impl Collector for ExtFacetCollector {
    type Fruit = BTreeMap<String, usize>;
    type Child = ExtFacetSegmentCollector;

    fn for_segment(
        &self,
        _segment_local_id: tantivy::SegmentOrdinal,
        segment: &SegmentReader,
    ) -> tantivy::Result<Self::Child> {
        let col = segment.fast_fields().str("ext")?;
        Ok(ExtFacetSegmentCollector {
            col,
            counts: BTreeMap::new(),
        })
    }

    fn requires_scoring(&self) -> bool {
        false
    }

    fn merge_fruits(&self, fruits: Vec<Self::Fruit>) -> tantivy::Result<Self::Fruit> {
        let mut merged = BTreeMap::new();
        for map in fruits {
            for (k, v) in map {
                *merged.entry(k).or_insert(0) += v;
            }
        }
        Ok(merged)
    }
}

struct ExtFacetSegmentCollector {
    col: Option<tantivy::columnar::StrColumn>,
    counts: BTreeMap<u64, usize>,
}

impl SegmentCollector for ExtFacetSegmentCollector {
    type Fruit = BTreeMap<String, usize>;

    fn collect(&mut self, doc: tantivy::DocId, _score: tantivy::Score) {
        if let Some(ref col) = self.col {
            for ord in col.term_ords(doc) {
                *self.counts.entry(ord).or_insert(0) += 1;
            }
        }
    }

    fn harvest(self) -> Self::Fruit {
        let mut out = BTreeMap::new();
        if let Some(col) = self.col {
            let mut buf = String::new();
            for (ord, count) in self.counts {
                buf.clear();
                if col.ord_to_str(ord, &mut buf).is_ok() && !buf.is_empty() {
                    *out.entry(buf.clone()).or_insert(0) += count;
                }
            }
        }
        out
    }
}

pub struct SearchIndex {
    index: Index,
    reader: IndexReader,
    fields: HanapFields,
}

impl SearchIndex {
    pub fn open_or_create(store_dir: &Path) -> Result<Self, IndexError> {
        let index_dir = store_dir.join("tantivy");
        let version_file = store_dir.join("schema_version.txt");

        let stored_ver = fs::read_to_string(&version_file).unwrap_or_default();
        if index_dir.exists() && stored_ver.trim() != SCHEMA_VERSION {
            let _ = fs::remove_dir_all(&index_dir);
            let _ = fs::remove_file(store_dir.join("manifest.json"));
        }

        fs::create_dir_all(&index_dir)?;

        let (schema, fields) = build_schema();
        let index = if index_dir.join("meta.json").exists() {
            Index::open_in_dir(&index_dir)?
        } else {
            let idx = Index::create_in_dir(&index_dir, schema)?;
            fs::write(&version_file, SCHEMA_VERSION)?;
            idx
        };

        register_tokenizers(&index);

        let reader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::Manual)
            .try_into()?;

        Ok(Self {
            index,
            reader,
            fields,
        })
    }

    pub fn fields(&self) -> HanapFields {
        self.fields
    }

    pub fn writer(&self, heap_bytes: usize) -> Result<IndexWriter, IndexError> {
        Ok(self.index.writer(heap_bytes)?)
    }

    pub fn reload(&self) -> Result<(), IndexError> {
        Ok(self.reader.reload()?)
    }

    pub fn doc_count(&self) -> u64 {
        self.reader.searcher().num_docs()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn add_document(
        &self,
        writer: &IndexWriter,
        rel_path: &str,
        abs_path: &str,
        filename: &str,
        ext: &str,
        mtime_ns: u64,
        size_bytes: u64,
        body: &str,
    ) {
        self.add_document_v2(
            writer,
            rel_path,
            abs_path,
            filename,
            ext,
            mtime_ns,
            size_bytes,
            "text",
            false,
            &[],
            body,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn add_document_v2(
        &self,
        writer: &IndexWriter,
        rel_path: &str,
        abs_path: &str,
        filename: &str,
        ext: &str,
        mtime_ns: u64,
        size_bytes: u64,
        index_kind: &str,
        truncated: bool,
        sections: &[SectionSpan],
        body: &str,
    ) {
        let f = self.fields;
        let sections_str = if sections.is_empty() {
            String::new()
        } else {
            serde_json::to_string(sections).unwrap_or_default()
        };
        let _ = writer.add_document(doc!(
            f.rel_path => rel_path,
            f.rel_path_text => rel_path,
            f.abs_path => abs_path,
            f.filename => filename,
            f.filename_exact => filename.to_ascii_lowercase(),
            f.ext => ext,
            f.mtime_ns => mtime_ns,
            f.size_bytes => size_bytes,
            f.index_kind => index_kind,
            f.truncated => if truncated { 1u64 } else { 0u64 },
            f.sections_json => sections_str,
            f.body => body,
        ));
    }

    pub fn delete_by_rel_path(&self, writer: &IndexWriter, rel_path: &str) {
        let term = Term::from_field_text(self.fields.rel_path, rel_path);
        writer.delete_term(term);
    }

    /// Back-compat simple search wrapper.
    pub fn search(
        &self,
        query: &str,
        exts: &[String],
        limit: usize,
    ) -> Result<SearchResult, IndexError> {
        self.search_with_options(&SearchOptions {
            query: query.to_owned(),
            exts: exts.to_vec(),
            limit,
            ..Default::default()
        })
    }

    pub fn search_with_options(&self, opts: &SearchOptions) -> Result<SearchResult, IndexError> {
        let raw_q = opts.query.trim();
        if raw_q.is_empty() {
            return Ok(SearchResult {
                total: 0,
                hits: Vec::new(),
                facets: BTreeMap::new(),
                syntax_warning: None,
            });
        }

        let effective_limit = if opts.limit == 0 {
            DEFAULT_LIMIT
        } else {
            opts.limit.min(MAX_LIMIT)
        };

        let f = self.fields;
        let parsed_dirs = extract_directives(raw_q);
        let text_str = parsed_dirs.cleaned_query.trim();
        let mut syntax_warning: Option<String> = None;

        // Build the text query (Normal with trailing live-prefix, Fuzzy, or Regex).
        let text_query: Box<dyn Query> = if text_str.is_empty() {
            Box::new(tantivy::query::AllQuery)
        } else {
            match opts.mode {
                SearchMode::Regex => match build_regex_query(text_str, f.filename, f.body) {
                    Ok(q) => q,
                    Err(msg) => {
                        syntax_warning = Some(format!("Invalid regex: {msg}"));
                        return Ok(SearchResult {
                            total: 0,
                            hits: Vec::new(),
                            facets: BTreeMap::new(),
                            syntax_warning,
                        });
                    }
                },
                SearchMode::Fuzzy | SearchMode::Normal => {
                    let mut parser =
                        QueryParser::for_index(&self.index, vec![f.filename, f.body, f.rel_path_text]);
                    parser.set_field_boost(f.filename, FILENAME_BOOST);
                    parser.set_field_boost(f.body, 1.0);
                    parser.set_field_boost(f.rel_path_text, REL_PATH_BOOST);
                    parser.set_conjunction_by_default();
                    if opts.mode == SearchMode::Fuzzy {
                        parser.set_field_fuzzy(f.filename, true, 1, true);
                        parser.set_field_fuzzy(f.body, true, 1, true);
                    }

                    let (mut base_q, errs) = parser.parse_query_lenient(text_str);
                    if !errs.is_empty() {
                        syntax_warning = Some("Query syntax adjusted automatically".into());
                    }

                    let mut clauses: Vec<(Occur, Box<dyn Query>)> = vec![(Occur::Should, base_q.box_clone())];

                    // Boost exact filename match when the user types a filename.
                    let exact_term = Term::from_field_text(f.filename_exact, &text_str.to_ascii_lowercase());
                    clauses.push((
                        Occur::Should,
                        Box::new(tantivy::query::BoostQuery::new(
                            Box::new(TermQuery::new(exact_term, IndexRecordOption::Basic)),
                            FILENAME_EXACT_BOOST,
                        )),
                    ));

                    // Live prefix matching on trailing partial word in Normal mode.
                    if opts.mode == SearchMode::Normal {
                        if let Some(prefix_q) = build_trailing_prefix_query(text_str, f.filename, f.body, f.rel_path_text) {
                            // Combine exact + prefix cleanly when the query is a single partial word;
                            // otherwise require the preceding terms or let base_q match.
                            if !text_str.contains(' ') && !text_str.contains('"') && !text_str.starts_with('-') {
                                clauses.push((Occur::Should, prefix_q));
                            } else {
                                // Swap just the trailing word for (word OR prefix) via phrase-free Must+Should
                                let words: Vec<&str> = text_str.split_whitespace().collect();
                                if words.len() > 1 {
                                    let head = words[..words.len() - 1].join(" ");
                                    let (head_q, _) = parser.parse_query_lenient(&head);
                                    let mut combo = vec![(Occur::Must, head_q)];
                                    let tail_word = words[words.len() - 1];
                                    let (tail_exact, _) = parser.parse_query_lenient(tail_word);
                                    combo.push((
                                        Occur::Must,
                                        Box::new(BooleanQuery::new(vec![
                                            (Occur::Should, tail_exact),
                                            (Occur::Should, prefix_q),
                                        ])),
                                    ));
                                    clauses.push((Occur::Should, Box::new(BooleanQuery::new(combo))));
                                }
                            }
                        }
                    }

                    base_q = Box::new(BooleanQuery::new(clauses));
                    base_q
                }
            }
        };

        // Base filter clauses (path, date, size) — WITHOUT ext filter so facets reflect true counts!
        let mut base_clauses: Vec<(Occur, Box<dyn Query>)> = vec![(Occur::Must, text_query.box_clone())];

        if let Some(ref seg) = parsed_dirs.path_filter {
            let mut p_parser = QueryParser::for_index(&self.index, vec![f.rel_path_text]);
            p_parser.set_conjunction_by_default();
            let (pq, _) = p_parser.parse_query_lenient(seg);
            base_clauses.push((Occur::Must, pq));
        }

        let effective_days = opts.modified_days.or(parsed_dirs.modified_days);
        if let Some(days) = effective_days.filter(|&d| d > 0) {
            let now_ns = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos().min(u64::MAX as u128) as u64)
                .unwrap_or(0);
            let span_ns = days.saturating_mul(86_400).saturating_mul(1_000_000_000);
            let cutoff_ns = now_ns.saturating_sub(span_ns);
            base_clauses.push((
                Occur::Must,
                Box::new(RangeQuery::new_u64_bounds(
                    "mtime_ns".into(),
                    Bound::Included(cutoff_ns),
                    Bound::Unbounded,
                )),
            ));
        }

        let min_sz = opts.min_size_bytes.or(parsed_dirs.min_size_bytes);
        let max_sz = opts.max_size_bytes.or(parsed_dirs.max_size_bytes);
        if min_sz.is_some() || max_sz.is_some() {
            let lo = min_sz.map(Bound::Included).unwrap_or(Bound::Unbounded);
            let hi = max_sz.map(Bound::Included).unwrap_or(Bound::Unbounded);
            base_clauses.push((
                Occur::Must,
                Box::new(RangeQuery::new_u64_bounds("size_bytes".into(), lo, hi)),
            ));
        }

        let base_query = BooleanQuery::new(base_clauses);

        // Merge explicit ext filter + inline `ext:` directive.
        let mut normalized_exts: BTreeSet<String> = opts
            .exts
            .iter()
            .chain(parsed_dirs.exts.iter())
            .map(|s| s.trim().trim_start_matches('.').to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        // Expand virtual "text" filter if someone passes it.
        if normalized_exts.remove("text") {
            for e in ["txt", "md", "csv", "tsv", "json", "log", "html", "htm", "xml", "yaml", "yml", "toml", "rtf"] {
                normalized_exts.insert(e.to_owned());
            }
        }

        let combined_query: Box<dyn Query> = if normalized_exts.is_empty() {
            base_query.box_clone()
        } else {
            let ext_query: Box<dyn Query> = if normalized_exts.len() == 1 {
                let ext = normalized_exts.iter().next().unwrap();
                Box::new(TermQuery::new(
                    Term::from_field_text(f.ext, ext),
                    IndexRecordOption::Basic,
                ))
            } else {
                let clauses = normalized_exts
                    .iter()
                    .map(|ext| {
                        (
                            Occur::Should,
                            Box::new(TermQuery::new(
                                Term::from_field_text(f.ext, ext),
                                IndexRecordOption::Basic,
                            )) as Box<dyn Query>,
                        )
                    })
                    .collect();
                Box::new(BooleanQuery::new(clauses))
            };
            Box::new(BooleanQuery::new(vec![
                (Occur::Must, base_query.box_clone()),
                (Occur::Must, ext_query),
            ]))
        };

        let searcher = self.reader.searcher();

        // Compute true format facet counts across ALL matching docs (fixes v1 200-hit bug!).
        let facets = searcher.search(&base_query, &ExtFacetCollector)?;

        let (total, ranked): (usize, Vec<(f32, DocAddress)>) = match opts.sort {
            SortBy::Relevance => searcher.search(
                &combined_query,
                &(
                    Count,
                    TopDocs::with_limit(effective_limit).and_offset(opts.offset),
                ),
            )?,
            SortBy::Newest => {
                let (cnt, docs) = searcher.search(
                    &combined_query,
                    &(
                        Count,
                        TopDocs::with_limit(effective_limit)
                            .and_offset(opts.offset)
                            .order_by_u64_field("mtime_ns", Order::Desc),
                    ),
                )?;
                (cnt, docs.into_iter().map(|(_, addr)| (0.0, addr)).collect())
            }
            SortBy::Largest => {
                let (cnt, docs) = searcher.search(
                    &combined_query,
                    &(
                        Count,
                        TopDocs::with_limit(effective_limit)
                            .and_offset(opts.offset)
                            .order_by_u64_field("size_bytes", Order::Desc),
                    ),
                )?;
                (cnt, docs.into_iter().map(|(_, addr)| (0.0, addr)).collect())
            }
            SortBy::Name => {
                let (cnt, docs) = searcher.search(
                    &combined_query,
                    &(
                        Count,
                        TopDocs::with_limit((opts.offset + effective_limit).min(2_000)),
                    ),
                )?;
                let mut pairs: Vec<(String, f32, DocAddress)> = Vec::with_capacity(docs.len());
                for (score, addr) in docs {
                    if let Ok(doc) = searcher.doc::<TantivyDocument>(addr) {
                        pairs.push((get_text(&doc, f.filename).to_ascii_lowercase(), score, addr));
                    }
                }
                pairs.sort_by(|a, b| a.0.cmp(&b.0));
                let sliced = pairs
                    .into_iter()
                    .skip(opts.offset)
                    .take(effective_limit)
                    .map(|(_, s, a)| (s, a))
                    .collect();
                (cnt, sliced)
            }
        };

        let snippet_query: Box<dyn Query> = if opts.mode == SearchMode::Regex || text_str.is_empty() {
            text_query.box_clone()
        } else {
            let mut sp = QueryParser::for_index(&self.index, vec![f.body]);
            sp.set_conjunction_by_default();
            sp.parse_query_lenient(text_str).0
        };
        let mut snippet_gen = SnippetGenerator::create(&searcher, &snippet_query, f.body)?;
        snippet_gen.set_max_num_chars(SNIPPET_MAX_CHARS);

        let highlight_terms = extract_plain_terms(text_str);

        let mut hits = Vec::with_capacity(ranked.len());
        for (score, addr) in ranked {
            let doc: TantivyDocument = searcher.doc(addr)?;
            let rel_path = get_text(&doc, f.rel_path);
            let abs_path = get_text(&doc, f.abs_path);
            let filename = get_text(&doc, f.filename);
            let ext = get_text(&doc, f.ext);
            let mtime_ns = doc.get_first(f.mtime_ns).and_then(|v| v.as_u64()).unwrap_or(0);
            let size_bytes = doc
                .get_first(f.size_bytes)
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let index_kind = get_text(&doc, f.index_kind);
            let truncated = doc.get_first(f.truncated).and_then(|v| v.as_u64()).unwrap_or(0) != 0;
            let sections: Vec<SectionSpan> = {
                let raw_sec = get_text(&doc, f.sections_json);
                if raw_sec.is_empty() {
                    Vec::new()
                } else {
                    serde_json::from_str(&raw_sec).unwrap_or_default()
                }
            };

            let body_for_section = if !sections.is_empty() || opts.mode == SearchMode::Regex {
                get_text(&doc, f.body)
            } else {
                String::new()
            };

            let section_label = if !sections.is_empty() && !body_for_section.is_empty() {
                find_first_term_offset(&body_for_section, &highlight_terms)
                    .and_then(|off| ExtractedDoc::section_at(&sections, off))
                    .map(str::to_owned)
                    .or_else(|| sections.first().map(|s| s.label.clone()))
            } else {
                None
            };

            let mut snippet = if index_kind == "filename_only" {
                Vec::new()
            } else {
                let snippet_obj = snippet_gen.snippet_from_doc(&doc);
                build_snippet_fragments(snippet_obj.fragment(), snippet_obj.highlighted())
            };
            if snippet.is_empty() && index_kind != "filename_only" {
                let body = if body_for_section.is_empty() {
                    get_text(&doc, f.body)
                } else {
                    body_for_section
                };
                let excerpt = take_chars(&body, FALLBACK_EXCERPT_CHARS);
                if !excerpt.is_empty() {
                    snippet.push(SnippetFragment {
                        text: excerpt,
                        hit: false,
                    });
                }
            }

            hits.push(SearchHit {
                rel_path,
                abs_path,
                filename,
                ext,
                score,
                mtime_ns,
                size_bytes,
                index_kind,
                truncated,
                section_label,
                workspace_id: None,
                snippet,
            });
        }

        Ok(SearchResult {
            total,
            hits,
            facets,
            syntax_warning,
        })
    }

    pub fn get_document(&self, rel_path: &str) -> Result<Option<DocumentDetail>, IndexError> {
        let f = self.fields;
        let query = TermQuery::new(
            Term::from_field_text(f.rel_path, rel_path),
            IndexRecordOption::Basic,
        );
        let searcher = self.reader.searcher();
        let top_docs = searcher.search(&query, &TopDocs::with_limit(1))?;
        let Some((_score, addr)) = top_docs.into_iter().next() else {
            return Ok(None);
        };
        let doc: TantivyDocument = searcher.doc(addr)?;
        let raw_sec = get_text(&doc, f.sections_json);
        let sections: Vec<SectionSpan> = if raw_sec.is_empty() {
            Vec::new()
        } else {
            serde_json::from_str(&raw_sec).unwrap_or_default()
        };
        Ok(Some(DocumentDetail {
            rel_path: get_text(&doc, f.rel_path),
            abs_path: get_text(&doc, f.abs_path),
            filename: get_text(&doc, f.filename),
            ext: get_text(&doc, f.ext),
            mtime_ns: doc.get_first(f.mtime_ns).and_then(|v| v.as_u64()).unwrap_or(0),
            size_bytes: doc
                .get_first(f.size_bytes)
                .and_then(|v| v.as_u64())
                .unwrap_or(0),
            index_kind: get_text(&doc, f.index_kind),
            truncated: doc.get_first(f.truncated).and_then(|v| v.as_u64()).unwrap_or(0) != 0,
            sections,
            body: get_text(&doc, f.body),
        }))
    }
}

struct ParsedDirectives {
    cleaned_query: String,
    exts: Vec<String>,
    path_filter: Option<String>,
    modified_days: Option<u64>,
    min_size_bytes: Option<u64>,
    max_size_bytes: Option<u64>,
}

fn parse_size_bytes(raw: &str) -> Option<u64> {
    let low = raw.trim().to_ascii_lowercase();
    let (num_str, mult) = if let Some(s) = low.strip_suffix("gb") {
        (s, 1024 * 1024 * 1024)
    } else if let Some(s) = low.strip_suffix("mb") {
        (s, 1024 * 1024)
    } else if let Some(s) = low.strip_suffix("kb") {
        (s, 1024)
    } else if let Some(s) = low.strip_suffix('b') {
        (s, 1)
    } else {
        (low.as_str(), 1)
    };
    let n = num_str.trim().parse::<u64>().ok()?;
    Some(n.saturating_mul(mult))
}

fn parse_days(raw: &str) -> Option<u64> {
    let low = raw.trim().to_ascii_lowercase();
    if let Some(d) = low.strip_suffix('d') {
        d.parse::<u64>().ok()
    } else if let Some(w) = low.strip_suffix('w') {
        w.parse::<u64>().ok().map(|n| n * 7)
    } else if let Some(y) = low.strip_suffix('y') {
        y.parse::<u64>().ok().map(|n| n * 365)
    } else {
        None
    }
}

/// Extract structured inline directives (`ext:pdf`, `path:contracts`, `size:>2mb`, `modified:7d`).
fn extract_directives(raw: &str) -> ParsedDirectives {
    let mut keep = Vec::new();
    let mut exts = Vec::new();
    let mut path_parts = Vec::new();
    let mut modified_days = None;
    let mut min_size_bytes = None;
    let mut max_size_bytes = None;

    let mut in_quotes = false;
    let mut buf = String::new();
    let mut tokens = Vec::new();
    for ch in raw.chars() {
        if ch == '"' {
            in_quotes = !in_quotes;
            buf.push(ch);
        } else if ch.is_whitespace() && !in_quotes {
            if !buf.is_empty() {
                tokens.push(std::mem::take(&mut buf));
            }
        } else {
            buf.push(ch);
        }
    }
    if !buf.is_empty() {
        tokens.push(buf);
    }

    for tok in tokens {
        if let Some(val) = tok.strip_prefix("ext:") {
            for part in val.split(',') {
                let p = part.trim().trim_start_matches('.').to_ascii_lowercase();
                if !p.is_empty() {
                    exts.push(p);
                }
            }
        } else if let Some(val) = tok.strip_prefix("path:") {
            if !val.trim().is_empty() {
                path_parts.push(val.trim().to_owned());
            }
        } else if let Some(val) = tok.strip_prefix("modified:") {
            if let Some(days) = parse_days(val) {
                modified_days = Some(days);
            } else {
                keep.push(tok);
            }
        } else if let Some(val) = tok.strip_prefix("size:>") {
            if let Some(sz) = parse_size_bytes(val) {
                min_size_bytes = Some(sz);
            } else {
                keep.push(tok);
            }
        } else if let Some(val) = tok.strip_prefix("size:<") {
            if let Some(sz) = parse_size_bytes(val) {
                max_size_bytes = Some(sz);
            } else {
                keep.push(tok);
            }
        } else {
            keep.push(tok);
        }
    }

    ParsedDirectives {
        cleaned_query: keep.join(" "),
        exts,
        path_filter: if path_parts.is_empty() {
            None
        } else {
            Some(path_parts.join(" "))
        },
        modified_days,
        min_size_bytes,
        max_size_bytes,
    }
}

fn build_regex_query(pattern: &str, filename: Field, body: Field) -> Result<Box<dyn Query>, String> {
    let cleaned = pattern.strip_prefix('/').and_then(|s| s.strip_suffix('/')).unwrap_or(pattern);
    let lower_pat = format!(".*{}.*", cleaned.to_lowercase());
    let q_file = RegexQuery::from_pattern(&lower_pat, filename).map_err(|e| e.to_string())?;
    let q_body = RegexQuery::from_pattern(&lower_pat, body).map_err(|e| e.to_string())?;
    Ok(Box::new(BooleanQuery::new(vec![
        (Occur::Should, Box::new(q_file)),
        (Occur::Should, Box::new(q_body)),
    ])))
}

fn build_trailing_prefix_query(
    text: &str,
    filename: Field,
    body: Field,
    rel_path_text: Field,
) -> Option<Box<dyn Query>> {
    let trimmed = text.trim_end();
    let last = trimmed.split_whitespace().last()?;
    if last.len() < 2
        || last.starts_with('-')
        || last.contains('"')
        || last.contains(':')
        || last.contains('*')
        || last.contains('?')
    {
        return None;
    }
    let clean: String = last
        .chars()
        .filter(|c| c.is_alphanumeric())
        .collect::<String>()
        .to_lowercase();
    if clean.len() < 2 {
        return None;
    }
    let folded = fold_ascii(&clean);
    let pat = format!("{folded}.*");
    let q_file = RegexQuery::from_pattern(&pat, filename).ok()?;
    let q_body = RegexQuery::from_pattern(&pat, body).ok()?;
    let q_path = RegexQuery::from_pattern(&pat, rel_path_text).ok()?;
    Some(Box::new(BooleanQuery::new(vec![
        (
            Occur::Should,
            Box::new(tantivy::query::BoostQuery::new(Box::new(q_file), FILENAME_BOOST)),
        ),
        (Occur::Should, Box::new(q_body)),
        (Occur::Should, Box::new(q_path)),
    ])))
}

/// Minimal ASCII-folding helper matching Tantivy's `AsciiFoldingFilter` for common Latin accents.
fn fold_ascii(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        let mapped = match ch {
            'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' => 'a',
            'ç' => 'c',
            'è' | 'é' | 'ê' | 'ë' => 'e',
            'ì' | 'í' | 'î' | 'ï' => 'i',
            'ñ' => 'n',
            'ò' | 'ó' | 'ô' | 'õ' | 'ö' => 'o',
            'ù' | 'ú' | 'û' | 'ü' => 'u',
            'ý' | 'ÿ' => 'y',
            other => other,
        };
        out.push(mapped);
    }
    out
}

fn extract_plain_terms(q: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_quotes = false;
    let mut buf = String::new();
    for ch in q.chars() {
        if ch == '"' {
            if in_quotes && !buf.trim().is_empty() {
                out.push(buf.trim().to_lowercase());
            }
            buf.clear();
            in_quotes = !in_quotes;
        } else if ch.is_whitespace() && !in_quotes {
            let t = buf.trim();
            if t.len() >= 2 && !t.starts_with('-') {
                out.push(t.to_lowercase());
            }
            buf.clear();
        } else {
            buf.push(ch);
        }
    }
    let t = buf.trim();
    if t.len() >= 2 && !t.starts_with('-') {
        out.push(t.to_lowercase());
    }
    out
}

fn find_first_term_offset(body: &str, terms: &[String]) -> Option<usize> {
    if terms.is_empty() {
        return None;
    }
    let lower = body.to_lowercase();
    let mut best: Option<usize> = None;
    for t in terms {
        if let Some(pos) = lower.find(t.as_str()) {
            best = Some(best.map_or(pos, |b| b.min(pos)));
        }
    }
    best
}

fn get_text(doc: &TantivyDocument, field: Field) -> String {
    doc.get_first(field)
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_owned()
}

fn take_chars(s: &str, max_chars: usize) -> String {
    let normalized = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = normalized.chars();
    let collected: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{collected}…")
    } else {
        collected
    }
}

/// Convert Tantivy byte-range highlights into safe structured fragments (no HTML escaping bugs).
pub fn build_snippet_fragments(fragment: &str, highlighted: &[Range<usize>]) -> Vec<SnippetFragment> {
    if fragment.is_empty() {
        return Vec::new();
    }

    let mut ranges: Vec<Range<usize>> = highlighted
        .iter()
        .filter(|r| {
            r.start < r.end
                && r.end <= fragment.len()
                && fragment.is_char_boundary(r.start)
                && fragment.is_char_boundary(r.end)
        })
        .cloned()
        .collect();
    ranges.sort_by_key(|r| (r.start, r.end));

    let mut out = Vec::new();
    let mut cursor = 0usize;

    for r in ranges {
        if r.start < cursor {
            if r.end > cursor {
                out.push(SnippetFragment {
                    text: fragment[cursor..r.end].to_owned(),
                    hit: true,
                });
                cursor = r.end;
            }
            continue;
        }
        if r.start > cursor {
            out.push(SnippetFragment {
                text: fragment[cursor..r.start].to_owned(),
                hit: false,
            });
        }
        out.push(SnippetFragment {
            text: fragment[r.start..r.end].to_owned(),
            hit: true,
        });
        cursor = r.end;
    }

    if cursor < fragment.len() {
        out.push(SnippetFragment {
            text: fragment[cursor..].to_owned(),
            hit: false,
        });
    }

    out
}
