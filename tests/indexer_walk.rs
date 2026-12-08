use std::path::PathBuf;
use std::sync::Arc;

use fva::config::{Config, IndexerConfig};
use fva::embedding::build_embedder;
use fva::graph::CallGraphStore;
use fva::indexer::Indexer;
use fva::indexer::parser::is_indexable;
use fva::query::Bm25Index;
use fva::vector::LanceDbVectorStore;
use ignore::WalkBuilder;

async fn test_indexer() -> Indexer {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let config = Config::default();
    let embedder = build_embedder(&config.embedding).unwrap();
    let data_dir = root.join(".fva-test");
    let vectors = LanceDbVectorStore::open(data_dir.join("vectors"), embedder.dimensions())
        .await
        .unwrap();
    let graph = Arc::new(CallGraphStore::open(&data_dir).unwrap());
    let bm25 = Arc::new(Bm25Index::new().unwrap());

    Indexer::new(
        root,
        IndexerConfig::default(),
        true,
        embedder,
        Arc::new(vectors),
        graph,
        bm25,
    )
}

async fn indexer_at(root: &std::path::Path) -> Indexer {
    let config = Config::default();
    let embedder = build_embedder(&config.embedding).unwrap();
    let vectors = LanceDbVectorStore::open(root.join(".fva/vectors"), embedder.dimensions())
        .await
        .unwrap();
    let graph = Arc::new(CallGraphStore::open(root).unwrap());
    let bm25 = Arc::new(Bm25Index::new().unwrap());

    Indexer::new(
        root.to_path_buf(),
        IndexerConfig::default(),
        true,
        embedder,
        Arc::new(vectors),
        graph,
        bm25,
    )
}

#[test]
fn ignore_walk_finds_rust_files() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let mut builder = WalkBuilder::new(&root);
    builder.git_ignore(true);
    builder.git_global(true);
    builder.hidden(false);

    let mut rs_files = Vec::new();
    for entry in builder.build().flatten() {
        let path = entry.path();
        if path.is_file() && is_indexable(path) {
            rs_files.push(path.to_path_buf());
        }
    }

    assert!(!rs_files.is_empty(), "ignore walk should find .rs files");
}

#[tokio::test(flavor = "multi_thread")]
async fn indexer_finds_rust_sources() {
    let indexer = test_indexer().await;
    let count = indexer.index_all().await.expect("index_all should succeed");
    let stats = indexer.stats();

    assert!(
        stats.indexed_files > 0,
        "expected indexed files, stats={stats:?}"
    );
    assert!(stats.total_chunks > 0, "expected chunks, count={count}");
}

#[tokio::test(flavor = "multi_thread")]
async fn rescan_picks_up_modification_and_deletion() {
    let dir = tempfile::TempDir::new().unwrap();
    let file = dir.path().join("sample.rs");
    std::fs::write(&file, "fn alpha_function() {\n    let marker = 1;\n}\n").unwrap();

    let indexer = indexer_at(dir.path()).await;

    indexer.index_all().await.unwrap();
    assert_eq!(indexer.store().find_symbol("alpha_function").len(), 1);

    // Edit the file: old symbol gone, new symbol present after re-index.
    std::fs::write(&file, "fn beta_function() {\n    let changed = 2;\n}\n").unwrap();
    indexer.index_all().await.unwrap();
    assert!(
        indexer.store().find_symbol("alpha_function").is_empty(),
        "stale symbol must not survive a rescan"
    );
    assert_eq!(indexer.store().find_symbol("beta_function").len(), 1);

    // Delete the file: nothing left after re-index.
    std::fs::remove_file(&file).unwrap();
    indexer.index_all().await.unwrap();
    assert!(
        indexer.store().find_symbol("beta_function").is_empty(),
        "deleted file must be dropped from the index"
    );
    assert_eq!(
        indexer.stats().indexed_files,
        0,
        "leftover paths: {:?}",
        indexer.store().indexed_paths()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn reindex_paths_updates_only_given_files() {
    let dir = tempfile::TempDir::new().unwrap();
    let a = dir.path().join("a.rs");
    let b = dir.path().join("b.rs");
    std::fs::write(&a, "fn alpha_function() {}\n").unwrap();
    std::fs::write(&b, "fn beta_function() {}\n").unwrap();

    let indexer = indexer_at(dir.path()).await;
    indexer.index_all().await.unwrap();

    // Watcher path: only b.rs changed.
    std::fs::write(&b, "fn gamma_function() {}\n").unwrap();
    indexer.reindex_paths(&[b], &[]).await.unwrap();
    assert!(
        indexer.store().find_symbol("beta_function").is_empty(),
        "stale symbol must not survive a reindex"
    );
    assert_eq!(indexer.store().find_symbol("gamma_function").len(), 1);
    assert_eq!(
        indexer.store().find_symbol("alpha_function").len(),
        1,
        "untouched file must stay indexed"
    );

    // Watcher path: a.rs deleted.
    std::fs::remove_file(&a).unwrap();
    indexer.reindex_paths(&[], &[a]).await.unwrap();
    assert!(indexer.store().find_symbol("alpha_function").is_empty());
    assert_eq!(indexer.store().find_symbol("gamma_function").len(), 1);
}
