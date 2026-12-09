//! FVA engine — orchestrates all subsystems.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use fff_search::{WatchEvent, WatchEventKind, WatchOptions};

use crate::config::Config;
use crate::embedding::{Embedder, build_embedder};
use crate::error::{FvaError, Result};
use crate::fff::FffEngine;
use crate::graph::CallGraphStore;
use crate::indexer::Indexer;
use crate::query::{Bm25Index, ContextBuilder, HybridQueryEngine};
use crate::vector::LanceDbVectorStore;
use crate::wiki::WikiStore;

/// Central FVA engine holding all subsystems.
pub struct FvaEngine {
    pub root: PathBuf,
    pub config: Config,
    pub fff: FffEngine,
    pub indexer: Arc<Indexer>,
    pub embedder: Arc<dyn Embedder>,
    pub vectors: Arc<LanceDbVectorStore>,
    pub graph: Arc<CallGraphStore>,
    pub query: HybridQueryEngine,
    pub context: ContextBuilder,
    pub wiki: Arc<WikiStore>,
}

impl FvaEngine {
    pub async fn new(config: Config, root: PathBuf) -> Result<Self> {
        let data_dir = config.resolve_data_dir(&root);
        Self::new_in(config, root, data_dir, false).await
    }

    /// Like [`FvaEngine::new`] but stores per-project state under `data_dir`, so a
    /// server can fall back to a writable location when the default one is protected.
    /// With `allow_degraded`, a refused root (HOME / filesystem root) yields a
    /// degraded engine instead of an error — for the MCP server, which must stay up.
    pub async fn new_in(
        mut config: Config,
        root: PathBuf,
        data_dir: PathBuf,
        allow_degraded: bool,
    ) -> Result<Self> {
        // FFF writes its frecency/history DBs during normal use. Keep them with
        // the rest of the state so nothing lands inside the project tree when
        // the data dir lives elsewhere (non-git roots, protected dirs).
        if data_dir != root.join(".fva") {
            for db in [&mut config.fff.frecency_db, &mut config.fff.history_db] {
                let path = std::path::Path::new(db);
                if !path.is_absolute() {
                    let name = path.file_name().unwrap_or_default();
                    *db = data_dir.join(name).to_string_lossy().into_owned();
                }
            }
        }

        let fff = match FffEngine::new(&root, &config.fff) {
            Ok(fff) => fff,
            Err(FvaError::Fff(fff_search::Error::FilesystemRoot(path))) if allow_degraded => {
                tracing::warn!(
                    "refusing to index {} (home or filesystem root); the server stays up but search tools return nothing",
                    path.display()
                );
                FffEngine::degraded(&root.to_string_lossy())
            }
            Err(e) => return Err(e),
        };
        let embedder = build_embedder(&config.embedding)?;
        let vectors = Arc::new(
            LanceDbVectorStore::open(
                if std::path::Path::new(&config.vector.db_path).is_absolute() {
                    std::path::PathBuf::from(&config.vector.db_path)
                } else {
                    data_dir.join(&config.vector.db_path)
                },
                embedder.dimensions(),
            )
            .await?,
        );
        let graph = Arc::new(CallGraphStore::open(&data_dir)?);
        let bm25 = Arc::new(Bm25Index::new()?);

        let indexer = Arc::new(Indexer::new(
            root.clone(),
            config.indexer.clone(),
            config.sandbox_indexing,
            embedder.clone(),
            vectors.clone(),
            graph.clone(),
            bm25.clone(),
        ));

        let store = indexer.store();
        let query = HybridQueryEngine::new(
            fff.clone(),
            store.clone(),
            vectors.clone(),
            graph.clone(),
            bm25,
            embedder.clone(),
            config.query.clone(),
        );
        let context = ContextBuilder::new(store, graph.clone(), config.query.max_context_tokens);

        let wiki_dir = data_dir.join("wiki");
        let wiki = Arc::new(WikiStore::open(wiki_dir, embedder.clone())?);

        Ok(Self {
            root,
            config,
            fff,
            indexer,
            embedder,
            vectors,
            graph,
            query,
            context,
            wiki,
        })
    }

    pub async fn shutdown(&self) {
        let _ = self.vectors.persist();
        let _ = self.graph.persist();
        let _ = self.wiki.persist();
        self.fff.shutdown();
    }

    /// Subscribe to FFF's filesystem watcher and reindex changed files as soon as
    /// they change (vite-style), instead of waiting for the periodic rescan.
    /// Returns `false` when the watcher is disabled or never became ready.
    pub fn spawn_watch(self: &Arc<Self>) -> bool {
        let indexer = Arc::clone(&self.indexer);
        let handle = tokio::runtime::Handle::current();

        let make_callback = {
            let indexer = Arc::clone(&indexer);
            let handle = handle.clone();
            move || {
                let indexer = Arc::clone(&indexer);
                let handle = handle.clone();
                move |_id, events: &[WatchEvent]| {
                    let mut changed = HashSet::new();
                    let mut removed = HashSet::new();
                    let mut full_rescan = false;
                    for event in events {
                        match event.kind {
                            WatchEventKind::Created | WatchEventKind::Modified => {
                                changed.insert(event.path.clone());
                            }
                            WatchEventKind::Removed => {
                                removed.insert(event.path.clone());
                            }
                            WatchEventKind::Renamed => {
                                changed.insert(event.path.clone());
                                if let Some(from) = &event.from {
                                    removed.insert(from.clone());
                                }
                            }
                            WatchEventKind::Rescan => full_rescan = true,
                        }
                    }

                    let indexer = Arc::clone(&indexer);
                    handle.spawn(async move {
                        let result = if full_rescan {
                            if indexer.is_scanning() {
                                return; // the periodic rescan is already covering it
                            }
                            indexer.index_all_with_progress(false).await
                        } else {
                            let changed: Vec<PathBuf> = changed.into_iter().collect();
                            let removed: Vec<PathBuf> = removed.into_iter().collect();
                            indexer.reindex_paths(&changed, &removed).await
                        };
                        if let Err(e) = result {
                            tracing::warn!("watcher reindex failed: {e}");
                        }
                    });
                }
            }
        };

        // FFF creates its watcher right after the initial scan; subscribing the
        // instant wait_for_scan returns usually races that setup.
        let mut last_error = None;
        for attempt in 0..20 {
            match self
                .fff
                .picker
                .watch("", WatchOptions::default(), make_callback())
            {
                Ok(_) => return true,
                Err(e) => {
                    last_error = Some(e);
                    if attempt < 19 {
                        std::thread::sleep(std::time::Duration::from_millis(500));
                    }
                }
            }
        }
        tracing::warn!(
            error = ?last_error,
            "file watcher unavailable; relying on periodic rescan"
        );
        false
    }
}
