use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs;
use std::ops::Range;
use std::path::Path;
use tantivy::collector::{Count, TopDocs};
use tantivy::query::{BooleanQuery, Occur, Query, QueryParser, TermQuery};
use tantivy::schema::{
    Field, IndexRecordOption, Schema, Value, FAST, STORED, STRING, TEXT,
};
use tantivy::snippet::SnippetGenerator;
use tantivy::{doc, Index, IndexReader, IndexWriter, ReloadPolicy, Term};
use thiserror::Error;

const FILENAME_BOOST: f32 = 2.5;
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
    pub snippet: Vec<SnippetFragment>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResult {
    pub total: usize,
    pub hits: Vec<SearchHit>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocumentDetail {
    pub rel_path: String,
    pub abs_path: String,
    pub filename: String,
    pub ext: String,
    pub mtime_ns: u64,
    pub size_bytes: u64,
    pub body: String,
}

#[derive(Clone, Copy)]
pub struct HanapFields {
    pub rel_path: Field,
    pub abs_path: Field,
    pub filename: Field,
    pub ext: Field,
    pub mtime_ns: Field,
    pub size_bytes: Field,
    pub body: Field,
}

pub fn build_schema() -> (Schema, HanapFields) {
    let mut builder = Schema::builder();
    let rel_path = builder.add_text_field("rel_path", STRING | STORED);
    let abs_path = builder.add_text_field("abs_path", STORED);
    let filename = builder.add_text_field("filename", TEXT | STORED);
    let ext = builder.add_text_field("ext", STRING | STORED);
    let mtime_ns = builder.add_u64_field("mtime_ns", FAST | STORED);
    let size_bytes = builder.add_u64_field("size_bytes", STORED);
    let body = builder.add_text_field("body", TEXT | STORED);

    let schema = builder.build();
    let fields = HanapFields {
        rel_path,
        abs_path,
        filename,
        ext,
        mtime_ns,
        size_bytes,
        body,
    };
    (schema, fields)
}

pub struct SearchIndex {
    index: Index,
    reader: IndexReader,
    fields: HanapFields,
}

impl SearchIndex {
    pub fn open_or_create(store_dir: &Path) -> Result<Self, IndexError> {
        let index_dir = store_dir.join("tantivy");
        fs::create_dir_all(&index_dir)?;

        let (schema, fields) = build_schema();
        let index = if index_dir.join("meta.json").exists() {
            Index::open_in_dir(&index_dir)?
        } else {
            Index::create_in_dir(&index_dir, schema)?
        };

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
        let f = self.fields;
        let _ = writer.add_document(doc!(
            f.rel_path => rel_path,
            f.abs_path => abs_path,
            f.filename => filename,
            f.ext => ext,
            f.mtime_ns => mtime_ns,
            f.size_bytes => size_bytes,
            f.body => body,
        ));
    }

    pub fn delete_by_rel_path(&self, writer: &IndexWriter, rel_path: &str) {
        let term = Term::from_field_text(self.fields.rel_path, rel_path);
        writer.delete_term(term);
    }

    pub fn search(
        &self,
        query: &str,
        exts: &[String],
        limit: usize,
    ) -> Result<SearchResult, IndexError> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Ok(SearchResult {
                total: 0,
                hits: Vec::new(),
            });
        }

        let effective_limit = if limit == 0 {
            DEFAULT_LIMIT
        } else {
            limit.min(MAX_LIMIT)
        };

        let f = self.fields;
        let mut parser = QueryParser::for_index(&self.index, vec![f.filename, f.body]);
        parser.set_field_boost(f.filename, FILENAME_BOOST);
        parser.set_field_boost(f.body, 1.0);
        parser.set_conjunction_by_default();

        let (text_query, _errors) = parser.parse_query_lenient(trimmed);

        let normalized_exts: BTreeSet<String> = exts
            .iter()
            .map(|s| s.trim().trim_start_matches('.').to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();

        let combined_query: Box<dyn Query> = if normalized_exts.is_empty() {
            text_query.box_clone()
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
                (Occur::Must, text_query.box_clone()),
                (Occur::Must, ext_query),
            ]))
        };

        let searcher = self.reader.searcher();
        let (total, top_docs) =
            searcher.search(&combined_query, &(Count, TopDocs::with_limit(effective_limit)))?;

        let mut snippet_gen = SnippetGenerator::create(&searcher, &text_query, f.body)?;
        snippet_gen.set_max_num_chars(SNIPPET_MAX_CHARS);

        let mut hits = Vec::with_capacity(top_docs.len());
        for (score, addr) in top_docs {
            let doc: tantivy::TantivyDocument = searcher.doc(addr)?;
            let rel_path = get_text(&doc, f.rel_path);
            let abs_path = get_text(&doc, f.abs_path);
            let filename = get_text(&doc, f.filename);
            let ext = get_text(&doc, f.ext);
            let mtime_ns = doc.get_first(f.mtime_ns).and_then(|v| v.as_u64()).unwrap_or(0);
            let size_bytes = doc
                .get_first(f.size_bytes)
                .and_then(|v| v.as_u64())
                .unwrap_or(0);

            let snippet_obj = snippet_gen.snippet_from_doc(&doc);
            let mut snippet =
                build_snippet_fragments(snippet_obj.fragment(), snippet_obj.highlighted());
            if snippet.is_empty() {
                let body = get_text(&doc, f.body);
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
                snippet,
            });
        }

        Ok(SearchResult { total, hits })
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
        let doc: tantivy::TantivyDocument = searcher.doc(addr)?;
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
            body: get_text(&doc, f.body),
        }))
    }
}

fn get_text(doc: &tantivy::TantivyDocument, field: Field) -> String {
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
            // Merge/skip overlapping ranges cleanly.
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
