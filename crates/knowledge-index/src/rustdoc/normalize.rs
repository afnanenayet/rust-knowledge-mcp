//! Normalizing a parsed rustdoc JSON artifact into `KnowledgeDocuments`.
//!
//! Walks the local crate from the root module, keeping the fully qualified
//! path of every public item. Item documentation stays attached to its
//! symbol; the crate-level and module docs become `RustdocModule` documents.
//! Derive-generated/synthetic impls and impls of foreign traits are skipped
//! as compiler noise; trait items and local-trait impl methods are kept.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use knowledge_core::{DocumentId, KnowledgeDocument, PackageIdentity, SourceKind, SourceSpan};
use rustdoc_types::{Crate, Id, Item, ItemEnum, Visibility};
use serde::{Deserialize as _, Serialize};
use serde_json::Value;
use tracing::{debug, info, info_span};

use crate::error::IndexError;
use crate::rustdoc::render::render_function;

/// Result of normalizing one rustdoc artifact.
pub struct RustdocNormalized {
    pub format_version: u32,
    pub documents: Vec<KnowledgeDocument>,
    pub warnings: Vec<String>,
}

/// Parses and normalizes one rustdoc JSON artifact.
///
/// # Errors
///
/// Returns an error when the artifact cannot be read, parsed, or does not
/// match the supported rustdoc JSON format.
pub fn normalize(
    package: &PackageIdentity,
    artifact: &Path,
    workspace_root: &Path,
) -> Result<RustdocNormalized, IndexError> {
    let span = info_span!("rustdoc_normalize", package = %package.display());
    let _enter = span.enter();

    let raw = std::fs::read_to_string(artifact).map_err(|e| IndexError::io(artifact, e))?;

    // The JSON is a versioned external format: check before parsing fully,
    // and produce a precise diagnostic when versions mismatch. The flat
    // top-level field is scanned out of the raw text: probing with
    // serde_json::Value would itself hit serde's recursion limit on crates
    // with deeply nested const-generic types (e.g. typenum).
    let got = extract_format_version(&raw);
    let expected = rustdoc_types::FORMAT_VERSION;

    let parsed: Crate = match parse_crate(&raw) {
        Ok(krate) => krate,
        Err(cause) => {
            if got != expected {
                // Version mismatch is the likely cause; say so explicitly.
                return Err(IndexError::RustdocFormatVersion {
                    package: package.display(),
                    got,
                    expected,
                    artifact: artifact.to_path_buf(),
                });
            }
            return Err(IndexError::RustdocParse {
                package: package.display(),
                got,
                expected,
                artifact: artifact.to_path_buf(),
                cause,
            });
        }
    };

    let mut warnings = Vec::new();
    if got != expected {
        let warning = format!(
            "rustdoc JSON for {} has format_version {got}, parser supports {expected};              parsing succeeded, but results may be inaccurate",
            package.display()
        );
        debug!("{warning}");
        warnings.push(warning);
    }

    let mut walker = Walker {
        krate: &parsed,
        package,
        workspace_root,
        active: HashSet::new(),
        emitted: HashSet::new(),
        docs: Vec::new(),
    };
    let root_path = parsed
        .index
        .get(&parsed.root)
        .and_then(|item| item.name.clone())
        .unwrap_or_else(|| package.name.replace('-', "_"));
    walker.walk_item(parsed.root, &root_path, Context::Root);

    let documents = walker.finish();
    info!(
        documents = documents.len(),
        format_version = got,
        "normalized rustdoc artifact"
    );

    Ok(RustdocNormalized {
        format_version: got,
        documents,
        warnings,
    })
}

/// Scans the flat top-level "`format_version`" number out of the raw JSON
/// without parsing the whole document (deeply nested crates can exceed
/// serde's recursion limit even for probe parses). The real field is the
/// last top-level key and is colon-adjacent; occurrences inside documented
/// text (this crate's own docs mention `format_version`!) are escaped and
/// lack the colon, so scanning from the end avoids them.
fn extract_format_version(raw: &str) -> u32 {
    let needle = "\"format_version\":";
    let Some(pos) = raw.rfind(needle) else {
        return 0;
    };
    let after = raw.get(pos + needle.len()..).unwrap_or_default();
    let digits: String = after
        .chars()
        .skip_while(|c| c.is_whitespace())
        .take_while(char::is_ascii_digit)
        .collect();
    if digits.is_empty() {
        return 0;
    }
    digits.parse().unwrap_or(0)
}

/// Parses a rustdoc JSON artifact. serde's default recursion limit (128) is
/// too small for crates with deeply nested const-generic types (typenum's
/// type trees recurse hundreds of levels), so the parse runs with the limit
/// disabled on a dedicated big-stack thread: a pathological input aborts
/// the process instead of the whole pipeline silently dying mid-run.
fn parse_crate(raw: &str) -> Result<Crate, String> {
    let raw = raw.to_owned();
    std::thread::Builder::new()
        .stack_size(64 * 1024 * 1024)
        .name("rustdoc-parse".into())
        .spawn(move || {
            let mut de = serde_json::Deserializer::from_str(&raw);
            de.disable_recursion_limit();
            Crate::deserialize(&mut de).map_err(|e| e.to_string())
        })
        .map_err(|e| e.to_string())?
        .join()
        .unwrap_or_else(|_| Err("rustdoc JSON parse thread panicked (possibly a stack overflow on pathological nesting)".to_string()))
}

/// Where an item sits, driving inclusion policy.
#[derive(Clone, Copy)]
enum Context<'a, 'path> {
    /// Module tree: only public items count.
    Module,
    /// Inside a trait declaration: items are API even though rustdoc marks
    /// them with default visibility.
    Trait,
    /// Inherent methods must still be public.
    InherentImpl(&'a rustdoc_types::Impl),
    /// Trait methods inherit their visibility from the trait.
    TraitImpl {
        implementation: &'a rustdoc_types::Impl,
        trait_path: &'path str,
    },
    /// The crate root module itself.
    Root,
}

impl Context<'_, '_> {
    fn requires_public(self) -> bool {
        matches!(self, Self::Module | Self::InherentImpl(_))
    }
}

fn structural_key(krate: &Crate, value: impl Serialize) -> String {
    fn resolve_paths(krate: &Crate, value: &mut Value) {
        match value {
            Value::Object(fields) => {
                if let Some(id) = fields.remove("id")
                    && let Some(id) = id.as_u64().and_then(|id| u32::try_from(id).ok())
                    && let Some(summary) = krate.paths.get(&Id(id))
                {
                    fields.insert("path".into(), Value::String(summary.path.join("::")));
                }
                for value in fields.values_mut() {
                    resolve_paths(krate, value);
                }
            }
            Value::Array(items) => {
                for value in items {
                    resolve_paths(krate, value);
                }
            }
            _ => {}
        }
    }

    // Preserve all qualifiers and type arguments, while eliminating rustdoc's
    // artifact-local numeric IDs.
    let mut value = serde_json::to_value(value).expect("rustdoc types serialize to JSON");
    resolve_paths(krate, &mut value);
    value.to_string()
}

struct Walker<'a> {
    krate: &'a Crate,
    package: &'a PackageIdentity,
    workspace_root: &'a Path,
    active: HashSet<Id>,
    emitted: HashSet<(Id, DocumentId)>,
    docs: Vec<(KnowledgeDocument, Option<&'a rustdoc_types::Impl>)>,
}

impl<'a> Walker<'a> {
    fn walk_item(&mut self, id: Id, path: &str, ctx: Context<'a, '_>) {
        // A re-export may point back to a module on the current path.
        if self.active.insert(id) {
            self.walk_item_inner(id, path, ctx);
            self.active.remove(&id);
        }
    }

    fn walk_item_inner(&mut self, id: Id, path: &str, ctx: Context<'a, '_>) {
        let Some(item) = self.krate.index.get(&id) else {
            return;
        };
        if item.crate_id != 0 {
            return; // external crate item (std/core etc.)
        }

        match &item.inner {
            ItemEnum::Module(m) => {
                self.emit_module(item, path);
                for child in &m.items {
                    if let Some(name) = self.item_name(*child) {
                        let child_path = format!("{path}::{name}");
                        self.walk_item(*child, &child_path, Context::Module);
                    } else {
                        debug!(id = ?child, "skipping nameless module child");
                    }
                }
            }
            ItemEnum::Struct(s) => {
                self.emit_item(item, path, "struct", ctx);
                for impl_id in &s.impls {
                    self.walk_impl(*impl_id, path);
                }
            }
            ItemEnum::Enum(e) => {
                self.emit_item(item, path, "enum", ctx);
                for variant_id in &e.variants {
                    if let Some(name) = self.item_name(*variant_id) {
                        let variant_path = format!("{path}::{name}");
                        self.walk_item(*variant_id, &variant_path, Context::Module);
                    }
                }
                for impl_id in &e.impls {
                    self.walk_impl(*impl_id, path);
                }
            }
            ItemEnum::Union(u) => {
                self.emit_item(item, path, "union", ctx);
                for impl_id in &u.impls {
                    self.walk_impl(*impl_id, path);
                }
            }
            ItemEnum::Trait(t) => {
                self.emit_item(item, path, "trait", ctx);
                for child in &t.items {
                    if let Some(name) = self.item_name(*child) {
                        let child_path = format!("{path}::{name}");
                        self.walk_item(*child, &child_path, Context::Trait);
                    }
                }
                // Implementations of this trait elsewhere are intentionally
                // not walked in v1 (their methods duplicate trait docs).
            }
            ItemEnum::Function(f) => {
                self.emit_function(item, path, f, ctx);
            }
            ItemEnum::TypeAlias(_) => {
                self.emit_item(item, path, "type_alias", ctx);
            }
            ItemEnum::Constant { .. } => {
                self.emit_item(item, path, "constant", ctx);
            }
            ItemEnum::Static(_) => {
                self.emit_item(item, path, "static", ctx);
            }
            ItemEnum::Variant(_) => {
                self.emit_item(item, path, "variant", ctx);
            }
            ItemEnum::Macro(_) => {
                self.emit_item(item, path, "macro", ctx);
            }
            ItemEnum::ProcMacro(pm) => {
                let kind = match pm.kind {
                    rustdoc_types::MacroKind::Bang => "macro",
                    rustdoc_types::MacroKind::Attr => "attribute_macro",
                    rustdoc_types::MacroKind::Derive => "derive_macro",
                };
                self.emit_item(item, path, kind, ctx);
            }
            // Re-exports are part of the public API surface: re-export-heavy
            // crates (tokio-style) expose most items through pub use. Follow
            // the use to its target and index it under the re-export path,
            // which is the path callers actually write. External targets
            // (foreign crates) are skipped by walk_item's crate_id == 0
            // check; glob re-exports carry no target id.
            ItemEnum::Use(u) => {
                if let Some(target) = u.id {
                    self.walk_item(target, path, Context::Module);
                } else {
                    debug!(path = %path, glob = u.is_glob, "unresolvable re-export");
                }
            }
            // Extern crates, struct fields (v1: skipped as noise), and
            // impl containers reached outside walk_impl.
            ItemEnum::ExternCrate { .. }
            | ItemEnum::StructField(_)
            | ItemEnum::Impl(_)
            | ItemEnum::ExternType
            | ItemEnum::TraitAlias(_)
            | ItemEnum::AssocConst { .. }
            | ItemEnum::AssocType { .. }
            | ItemEnum::Primitive(_) => {}
        }
    }

    /// Walks one impl block for the given owner (the qualified path of the
    /// type the impl is for, when known).
    fn walk_impl(&mut self, impl_id: Id, owner_path: &str) {
        let Some(item) = self.krate.index.get(&impl_id) else {
            return;
        };
        if item.crate_id != 0 {
            return;
        }
        let ItemEnum::Impl(imp) = &item.inner else {
            return;
        };
        if imp.is_synthetic {
            return; // derive/autotrait-generated noise
        }
        // Impl blocks of foreign traits on local types (Debug, From, ...) are
        // boilerplate for every type in existence: skip them. Inherent impls
        // and impls of local traits are the interesting ones.
        let trait_path;
        let context =
            if let Some(trait_) = &imp.trait_ {
                if !self.krate.index.get(&trait_.id).is_some_and(|item| {
                    item.crate_id == 0 && matches!(item.inner, ItemEnum::Trait(_))
                }) {
                    return;
                }
                trait_path = self
                    .symbol_path_of(trait_.id)
                    .unwrap_or_else(|| trait_.path.clone());
                Context::TraitImpl {
                    implementation: imp,
                    trait_path: &trait_path,
                }
            } else {
                Context::InherentImpl(imp)
            };
        for child in &imp.items {
            if let Some(name) = self.item_name(*child) {
                let child_path = format!("{owner_path}::{name}");
                self.walk_item(*child, &child_path, context);
            }
        }
    }

    fn item_name(&self, id: Id) -> Option<String> {
        self.krate
            .index
            .get(&id)
            .and_then(|item| match &item.inner {
                // Re-export (use) items carry name: null on the Item in
                // format 61; the effective name (after any rename) lives on
                // the Use struct itself.
                ItemEnum::Use(u) => Some(u.name.clone()),
                _ => item.name.clone(),
            })
    }

    fn is_public(item: &Item) -> bool {
        matches!(item.visibility, Visibility::Public)
    }

    fn emit_module(&mut self, item: &Item, path: &str) {
        // Modules without docs carry no retrieval value by themselves.
        if item.docs.as_deref().unwrap_or("").trim().is_empty() {
            return;
        }
        self.push_doc(
            item,
            path,
            SourceKind::RustdocModule,
            None,
            None,
            Context::Root,
        );
    }

    fn emit_item(&mut self, item: &Item, path: &str, kind: &str, ctx: Context<'a, '_>) {
        if ctx.requires_public() && !Self::is_public(item) {
            return;
        }
        self.push_doc(item, path, SourceKind::RustdocItem, Some(kind), None, ctx);
    }

    fn emit_function(
        &mut self,
        item: &Item,
        path: &str,
        f: &rustdoc_types::Function,
        ctx: Context<'a, '_>,
    ) {
        if ctx.requires_public() && !Self::is_public(item) {
            return;
        }
        let title = path.rsplit("::").next().unwrap_or(path);
        let signature = render_function(title, f, Self::is_public(item));
        self.push_doc(
            item,
            path,
            SourceKind::RustdocItem,
            Some("function"),
            Some(signature),
            ctx,
        );
    }

    fn push_doc(
        &mut self,
        item: &Item,
        path: &str,
        source_kind: SourceKind,
        item_kind: Option<&str>,
        signature: Option<String>,
        context: Context<'a, '_>,
    ) {
        let (implementation, trait_path) = match context {
            Context::InherentImpl(implementation) => (Some(implementation), ""),
            Context::TraitImpl {
                implementation,
                trait_path,
            } => (Some(implementation), trait_path),
            _ => (None, ""),
        };
        let id = DocumentId::from_identity(&[
            &self.package.package_id,
            source_kind.as_str(),
            path,
            "",
            "",
        ]);
        if !self.emitted.insert((item.id, id.clone())) {
            return;
        }

        let mut related = self.related_symbols(item, path);
        if !trait_path.is_empty() && !related.iter().any(|path| path == trait_path) {
            related.insert(0, trait_path.to_owned());
            related.truncate(8);
        }

        let (source_path, source_span) = self.resolve_span(item);

        let document = KnowledgeDocument {
            id,
            package: self.package.clone(),
            source_kind,
            title: path.rsplit("::").next().unwrap_or(path).to_owned(),
            symbol_path: Some(path.to_string()),
            item_kind: item_kind.map(std::string::ToString::to_string),
            section_path: Vec::new(),
            text: item.docs.clone().unwrap_or_default(),
            source_path,
            source_span,
            related_symbols: related,
            signature,
        };
        self.docs.push((document, implementation));
    }

    fn finish(self) -> Vec<KnowledgeDocument> {
        let mut counts = HashMap::new();
        for (doc, _) in &self.docs {
            *counts.entry(doc.id.clone()).or_insert(0) += 1;
        }
        self.docs
            .into_iter()
            .map(|(mut doc, implementation)| {
                // Keep previously issued IDs for symbols that have one declaration.
                if counts.get(&doc.id).is_some_and(|count| *count > 1) {
                    let key = implementation
                        .map(|imp| structural_key(self.krate, (&imp.for_, &imp.trait_)))
                        .unwrap_or_default();
                    doc.id = DocumentId::from_identity(&[
                        &doc.package.package_id,
                        doc.source_kind.as_str(),
                        doc.symbol_path.as_deref().unwrap_or_default(),
                        doc.item_kind.as_deref().unwrap_or_default(),
                        &key,
                    ]);
                }
                doc
            })
            .collect()
    }

    /// Resolves intra-doc link targets of this item to symbol paths.
    fn related_symbols(&self, item: &Item, self_path: &str) -> Vec<String> {
        let mut out: Vec<String> = item
            .links
            .values()
            .filter_map(|target| self.symbol_path_of(*target))
            .filter(|path| path != self_path)
            .collect();
        out.sort_unstable();
        out.dedup();
        out.truncate(8);
        out
    }

    /// Resolves an item id through rustdoc's order-independent path summary.
    fn symbol_path_of(&self, id: Id) -> Option<String> {
        self.krate
            .paths
            .get(&id)
            .map(|summary| summary.path.join("::"))
    }

    /// rustdoc spans are relative to the invocation directory (the cargo
    /// workspace root); resolve them there.
    fn resolve_span(&self, item: &Item) -> (Option<PathBuf>, Option<SourceSpan>) {
        let Some(span) = &item.span else {
            return (None, None);
        };
        let mut path = PathBuf::from(&span.filename);
        if path.is_relative() {
            path = self.workspace_root.join(path);
        }
        let source_span = SourceSpan {
            start_line: u32::try_from(span.begin.0).unwrap_or(u32::MAX),
            start_col: u32::try_from(span.begin.1).unwrap_or(u32::MAX),
            end_line: u32::try_from(span.end.0).unwrap_or(u32::MAX),
            end_col: u32::try_from(span.end.1).unwrap_or(u32::MAX),
        };
        (Some(path), Some(source_span))
    }
}
