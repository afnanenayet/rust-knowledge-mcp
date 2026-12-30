//! Opt-in integration test for the nightly Cargo/rustdoc path.

use std::collections::HashSet;
use std::fs;

use knowledge_index::{IndexOptions, TantivyRetriever, index_workspace};

#[test]
#[ignore = "requires the pinned nightly rustdoc toolchain"]
fn generated_rustdoc_preserves_features_paths_and_impl_identity() {
    let workspace = tempfile::tempdir().expect("temp workspace");
    let root = workspace.path();
    let manifest = root.join("Cargo.toml");
    fs::write(
        &manifest,
        r#"[package]
name = "audit-fixture"
version = "0.1.0"
edition = "2024"

[lib]
name = "actual_library"

[features]
extra = []
"#,
    )
    .expect("manifest");
    fs::create_dir(root.join("src")).expect("src dir");
    fs::write(
        root.join("src/lib.rs"),
        r#"//! Fixture with a custom lib name.
#[cfg(feature = "extra")]
pub fn extra_api() {}

pub struct Thing;
impl Later for Thing {
    fn other(&self) {}
}
pub trait Later {
    fn other(&self);
}

pub trait A { fn collide(&self); }
pub trait B { fn collide(&self); }
pub struct Last;
impl A for Last {
    /// Method from A.
    fn collide(&self) {}
}
impl B for Last {
    /// Method from B.
    fn collide(&self) {}
}

pub extern "C" fn borrowed<'a>(x: &'a i32) -> &'a i32 { x }
"#,
    )
    .expect("lib source");
    let options = IndexOptions {
        toolchain: Some("nightly-2026-09-07".into()),
        ..IndexOptions::default()
    };
    let outcome = index_workspace(Some(&manifest), None, &options).expect("generate an index");
    let index = TantivyRetriever::open(&outcome.index_dir).expect("open generated index");
    let docs = index.read_corpus().expect("corpus");

    for symbol in ["actual_library::extra_api", "actual_library::Thing::other"] {
        assert!(
            docs.iter()
                .any(|doc| doc.symbol_path.as_deref() == Some(symbol)),
            "{symbol}"
        );
    }
    let methods: Vec<_> = docs
        .iter()
        .filter(|doc| doc.symbol_path.as_deref() == Some("actual_library::Last::collide"))
        .collect();
    assert_eq!(methods.len(), 2);
    assert_eq!(
        methods
            .iter()
            .map(|doc| &doc.id)
            .collect::<HashSet<_>>()
            .len(),
        2
    );
    assert!(methods.iter().any(|doc| {
        doc.related_symbols
            .iter()
            .any(|path| path == "actual_library::A")
    }));
    assert!(methods.iter().any(|doc| {
        doc.related_symbols
            .iter()
            .any(|path| path == "actual_library::B")
    }));
    let borrowed = docs
        .iter()
        .find(|doc| doc.symbol_path.as_deref() == Some("actual_library::borrowed"))
        .expect("extern function");
    assert_eq!(
        borrowed.signature.as_deref(),
        Some("pub extern \"C\" fn borrowed<'a>(x: &'a i32) -> &'a i32"),
    );
}
