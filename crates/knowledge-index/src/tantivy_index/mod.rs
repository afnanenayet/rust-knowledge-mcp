//! Tantivy-backed index build and retrieval.
//!
//! Indexing is the expensive preprocessing step; search re-opens the
//! persistent index and never touches cargo, rustdoc, or the corpus sources.

pub mod retriever;
pub mod schema;

use std::collections::HashSet;
use std::io::Write as _;
use std::path::Path;

use tantivy::Index;

use crate::error::IndexError;
use crate::store::{CURRENT_FILE, GENERATION_PREFIX, IndexMeta};
pub use retriever::TantivyRetriever;

/// Builds (or rebuilds) the index at `index_dir` from a corpus.
///
/// # Errors
///
/// Returns an error when the index directory cannot be prepared or Tantivy
/// cannot write the index.
pub fn build_index(
    index_dir: &Path,
    documents: &[knowledge_core::KnowledgeDocument],
    meta: &IndexMeta,
) -> Result<(), IndexError> {
    let span = tracing::info_span!("index_build", documents = documents.len());
    let _enter = span.enter();

    let mut ids = HashSet::with_capacity(documents.len());
    for document in documents {
        if !ids.insert(&document.id) {
            return Err(IndexError::Engine(format!(
                "duplicate document id {} ({})",
                document.id,
                document.context()
            )));
        }
    }

    std::fs::create_dir_all(index_dir).map_err(|e| IndexError::io(index_dir, e))?;
    let generation = tempfile::Builder::new()
        .prefix(GENERATION_PREFIX)
        .tempdir_in(index_dir)
        .map_err(|e| IndexError::io(index_dir, e))?;
    let tantivy_dir = IndexMeta::tantivy_dir(generation.path());
    std::fs::create_dir_all(&tantivy_dir).map_err(|e| IndexError::io(&tantivy_dir, e))?;

    let schema = schema::build_schema();
    let index = Index::create_in_dir(&tantivy_dir, schema).map_err(IndexError::from)?;
    let fields = schema::IndexFields::from_schema(&index.schema())?;
    let mut writer = index.writer(50 * 1024 * 1024).map_err(IndexError::from)?;
    for doc in documents {
        let tantivy_doc = schema::to_tantivy_doc(&fields, doc);
        writer.add_document(tantivy_doc).map_err(IndexError::from)?;
    }
    writer.commit().map_err(IndexError::from)?;
    writer.wait_merging_threads().map_err(IndexError::from)?;

    crate::store::write_corpus(generation.path(), documents)?;
    meta.save(&IndexMeta::meta_path(generation.path()))?;

    let current = index_dir.join(CURRENT_FILE);
    let mut pointer =
        tempfile::NamedTempFile::new_in(index_dir).map_err(|e| IndexError::io(index_dir, e))?;
    let name = generation
        .path()
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| IndexError::Engine("missing index generation name".into()))?;
    writeln!(pointer, "{name}").map_err(|e| IndexError::io(&current, e))?;
    pointer
        .as_file()
        .sync_all()
        .map_err(|e| IndexError::io(&current, e))?;
    pointer
        .persist(&current)
        .map_err(|e| IndexError::io(&current, e.error))?;
    // Existing readers may still need their old generation.
    let _published = generation.keep();

    tracing::info!(index_dir = %index_dir.display(), documents = documents.len(), "index built");
    Ok(())
}
