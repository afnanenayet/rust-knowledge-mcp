//! Opt-in integration test for the nightly Cargo/rustdoc path.

use std::collections::HashSet;
use std::fs;

use knowledge_core::DocumentId;
use knowledge_index::{CargoUniverse, IndexOptions, TantivyRetriever, index_workspace};

const NIGHTLY: &str = "nightly-2026-09-07";

fn write_dependency(root: &std::path::Path) {
    fs::create_dir_all(root.join("dep/src")).expect("dependency source dir");
    fs::write(
        root.join("dep/Cargo.toml"),
        "[package]\nname = \"dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[features]\nextra = []\n",
    )
    .expect("dependency manifest");
    fs::write(
        root.join("dep/src/lib.rs"),
        "pub fn normal() {}\n#[cfg(feature = \"extra\")]\npub fn dev_api() {}\n",
    )
    .expect("dependency source");
}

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

[workspace]
resolver = "2"
exclude = ["dep"]

[dependencies]
dep = { path = "dep" }

[dev-dependencies]
dep = { path = "dep", features = ["extra"] }
"#,
    )
    .expect("manifest");
    write_dependency(root);
    fs::write(
        root.join("build.rs"),
        r#"fn main() {
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::write(out.join("generated.rs"), "pub fn generated() {}").unwrap();
}"#,
    )
    .expect("build script");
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
pub struct Wrap<T>(T);
impl Wrap<fn()> { pub fn ping(&self) {} }
impl Wrap<unsafe fn()> { pub fn ping(&self) {} }
include!(concat!(env!("OUT_DIR"), "/generated.rs"));
"#,
    )
    .expect("lib source");
    let options = IndexOptions {
        toolchain: Some(NIGHTLY.into()),
        ..IndexOptions::default()
    };
    let outcome = index_workspace(Some(&manifest), None, &options).expect("generate an index");
    let index = TantivyRetriever::open(&outcome.index_dir).expect("open generated index");
    let docs = index.read_corpus().expect("corpus");

    for symbol in [
        "actual_library::extra_api",
        "actual_library::Thing::other",
        "dep::normal",
    ] {
        assert!(
            docs.iter()
                .any(|doc| doc.symbol_path.as_deref() == Some(symbol)),
            "{symbol}"
        );
    }
    assert_eq!(
        docs.iter()
            .filter(|doc| doc.symbol_path.as_deref() == Some("actual_library::Wrap::ping"))
            .count(),
        2
    );
    let generated = docs
        .iter()
        .find(|doc| doc.symbol_path.as_deref() == Some("actual_library::generated"))
        .expect("generated function");
    assert!(generated.source_path.is_none());
    assert!(generated.source_span.is_none());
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
        borrowed.id,
        DocumentId::from_identity(&[
            &borrowed.package.package_id,
            "rustdoc_item",
            "actual_library::borrowed",
            "",
            "",
        ])
    );
    assert_eq!(
        borrowed.signature.as_deref(),
        Some("pub extern \"C\" fn borrowed<'a>(x: &'a i32) -> &'a i32"),
    );
}

#[test]
#[ignore = "requires the pinned nightly Cargo toolchain"]
fn cross_target_universe_includes_host_build_dependencies() {
    let workspace = tempfile::tempdir().expect("temp workspace");
    let root = workspace.path();
    let manifest = root.join("Cargo.toml");
    let host_arch = std::env::consts::ARCH;
    fs::write(
        &manifest,
        format!(
            r#"[package]
name = "cross-target"
version = "0.1.0"
edition = "2021"

[target.'cfg(target_arch = "{host_arch}")'.build-dependencies]
dep = {{ path = "dep" }}
"#
        ),
    )
    .expect("manifest");
    write_dependency(root);
    fs::create_dir(root.join("src")).expect("source dir");
    fs::write(root.join("src/lib.rs"), "").expect("source");
    fs::create_dir(root.join(".cargo")).expect("Cargo config dir");
    fs::write(
        root.join(".cargo/config.toml"),
        "[build]\ntarget = \"wasm32-unknown-unknown\"\n",
    )
    .expect("Cargo config");
    let universe = CargoUniverse::load_for_rustdoc(Some(&manifest), None, Some(NIGHTLY))
        .expect("resolve host and target");
    assert!(
        universe
            .packages()
            .any(|package| package.name.as_str() == "dep")
    );
}
