//! Background indexer: AST parsing, chunking, embedding, graph.

pub mod chunker;
pub mod parser;
pub mod store;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::time::Duration;

use ignore::WalkBuilder;
use indicatif::{ProgressBar, ProgressStyle};
use rayon::prelude::*;
use std::sync::RwLock;

use self::chunker::{CodeChunk, chunk_file};
use self::parser::{AstParser, is_indexable};
use self::store::{ChunkStore, IndexStats, safe_relative_path};
use crate::config::IndexerConfig;
use crate::embedding::Embedder;
use crate::error::{FvaError, Result};
use crate::graph::CallGraphStore;
use crate::query::Bm25Index;
use crate::vector::LanceDbVectorStore;

/// Minimal Rust sample shared by the chunker/parser unit tests.
#[cfg(test)]
pub(crate) const TEST_RUST_SOURCE: &str = r#"
fn hello_world() {
    println!("hello");
}

struct MyStruct {
    field: i32,
}
"#;

/// Shared indexer state.
#[derive(Clone)]
pub struct Indexer {
    root: PathBuf,
    config: IndexerConfig,
    sandbox: bool,
    /// Whether `root` sits in a git repo; outside one, hidden dirs hold caches
    /// (`~/.cargo`, `~/.rustup`) rather than sources, so skip them.
    is_git_repo: bool,
    store: Arc<ChunkStore>,
    parser: Arc<RwLock<AstParser>>,
    scanning: Arc<RwLock<bool>>,
    embedder: Arc<dyn Embedder>,
    vectors: Arc<LanceDbVectorStore>,
    graph: Arc<CallGraphStore>,
    bm25: Arc<Bm25Index>,
    /// Dedicated index pool when `max_threads > 0`; `None` = rayon's global pool.
    pool: Option<Arc<rayon::ThreadPool>>,
}

/// Sync phase result: one entry per indexed file, ready for the async commit phase.
type ParsedFile = (String, blake3::Hash, Vec<CodeChunk>, Vec<Vec<f32>>);

impl Indexer {
    pub fn new(
        root: PathBuf,
        config: IndexerConfig,
        sandbox: bool,
        embedder: Arc<dyn Embedder>,
        vectors: Arc<LanceDbVectorStore>,
        graph: Arc<CallGraphStore>,
        bm25: Arc<Bm25Index>,
    ) -> Self {
        let root = dunce::canonicalize(&root).unwrap_or(root);
        let root = dunce::simplified(&root).to_path_buf();
        let is_git_repo = git2::Repository::discover(&root).is_ok();
        let pool = build_thread_pool(config.max_threads);
        Self {
            root,
            config,
            sandbox,
            is_git_repo,
            store: Arc::new(ChunkStore::new()),
            parser: Arc::new(RwLock::new(AstParser::new())),
            scanning: Arc::new(RwLock::new(false)),
            embedder,
            vectors,
            graph,
            bm25,
            pool,
        }
    }

    pub fn store(&self) -> Arc<ChunkStore> {
        self.store.clone()
    }

    pub fn is_scanning(&self) -> bool {
        *self.scanning.read().unwrap()
    }

    pub fn stats(&self) -> IndexStats {
        self.store.stats()
    }

    /// Full index scan of the project. Set `show_progress` to false when running headless (MCP, tests).
    pub async fn index_all(&self) -> Result<usize> {
        self.index_all_with_progress(should_show_progress()).await
    }

    pub async fn index_all_with_progress(&self, show_progress: bool) -> Result<usize> {
        *self.scanning.write().unwrap() = true;
        let result = self
            .index_all_inner(if show_progress {
                build_progress_bar(0)
            } else {
                None
            })
            .await;
        *self.scanning.write().unwrap() = false;
        // Skip the full-snapshot persist when a rescan found no changes.
        if matches!(result, Ok(n) if n > 0) {
            let _ = self.vectors.persist();
            let _ = self.graph.persist();
        }
        result
    }

    async fn index_all_inner(&self, progress: Option<ProgressBar>) -> Result<usize> {
        let files = self.collect_files()?;
        if let Some(ref pb) = progress {
            pb.set_length(files.len() as u64);
        }

        // Drop files deleted since the last scan so stale chunks don't linger.
        // shortcut: call graph keeps stale edges for deleted files; per-file graph
        // removal needed if deleted-file hits become a problem.
        let live: std::collections::HashSet<String> = files
            .iter()
            .filter_map(|p| safe_relative_path(&self.root, p))
            .collect();
        for rel in self.store.indexed_paths() {
            if !live.contains(&rel) {
                tracing::info!("removed from index (deleted): {rel}");
                self.store.remove_file(&rel);
                let _ = self.vectors.remove_file(&rel).await;
                let _ = self.bm25.remove_file(&rel);
            }
        }

        tracing::info!("indexing {} source files", files.len());

        // Phase 1 (rayon, sync, CPU-bound): read -> parse -> chunk -> embed
        let counter = AtomicUsize::new(0);
        let parsed = match &self.pool {
            Some(pool) => {
                pool.install(|| self.parse_files_parallel(&files, progress.as_ref(), &counter))
            }
            None => self.parse_files_parallel(&files, progress.as_ref(), &counter),
        };
        if let Some(ref pb) = progress {
            pb.set_position(files.len() as u64);
        }

        // Phase 2 (async): per-file vector upserts, sequential
        let commit_pb = if progress.is_some() && !parsed.is_empty() {
            let pb = build_progress_bar(parsed.len() as u64);
            if let Some(ref pb) = pb {
                pb.set_message("committing");
            }
            pb
        } else {
            None
        };
        if let Some(ref pb) = progress {
            pb.finish_and_clear();
        }
        for (i, (relative, hash, chunks, vectors)) in parsed.iter().enumerate() {
            self.commit_file(relative, hash, chunks, vectors).await;
            if let Some(ref pb) = commit_pb {
                pb.set_position((i + 1) as u64);
            }
        }
        if let Some(pb) = commit_pb {
            pb.finish_and_clear();
        }

        tracing::info!(
            "indexed {} files, {} chunks, {} symbols, {} vectors, {} graph edges",
            self.store.stats().indexed_files,
            self.store.stats().total_chunks,
            self.store.stats().total_symbols,
            self.vectors.stats().total_vectors,
            self.graph.stats().edges
        );

        Ok(parsed.iter().map(|(_, _, c, _)| c.len()).sum())
    }

    fn parse_and_embed(&self, file_path: &Path) -> Result<Option<ParsedFile>> {
        if !is_indexable(file_path) {
            return Ok(None);
        }

        if self.sandbox && !file_path.starts_with(&self.root) {
            return Err(FvaError::Indexer(format!(
                "sandbox violation: {} outside {}",
                file_path.display(),
                self.root.display()
            )));
        }

        let relative = safe_relative_path(&self.root, file_path).ok_or_else(|| {
            FvaError::Indexer(format!("path outside root: {}", file_path.display()))
        })?;

        let source = match std::fs::read_to_string(file_path) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::InvalidData => return Ok(None),
            Err(e) => return Err(e.into()),
        };

        let content_hash = blake3::hash(source.as_bytes());
        if !self.store.needs_reindex(&relative, &content_hash) {
            return Ok(None);
        }

        let chunks = {
            let parser = self.parser.read().unwrap();
            chunk_file(
                &parser,
                file_path,
                &relative,
                &source,
                self.config.max_file_size,
            )?
        };
        if chunks.is_empty() {
            return Ok(None);
        }
        let texts = crate::vector::chunk_texts(&chunks);
        let vectors = self.embedder.embed(&texts)?;
        Ok(Some((relative, content_hash, chunks, vectors)))
    }

    /// CPU-bound stage, run on the index pool (or rayon's global pool).
    fn parse_files_parallel(
        &self,
        files: &[PathBuf],
        progress: Option<&ProgressBar>,
        counter: &AtomicUsize,
    ) -> Vec<ParsedFile> {
        files
            .par_iter()
            .filter_map(|f| {
                let res = match self.parse_and_embed(f) {
                    Ok(Some(v)) => Some(v),
                    Ok(None) => None,
                    Err(e) => {
                        tracing::warn!("failed to index {}: {e}", f.display());
                        None
                    }
                };
                if let Some(pb) = progress {
                    let n = counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                    if n.is_multiple_of(8) || n == files.len() {
                        pb.set_position(n as u64);
                    }
                }
                res
            })
            .collect()
    }

    async fn commit_file(
        &self,
        relative: &str,
        hash: &blake3::Hash,
        chunks: &[CodeChunk],
        vectors: &[Vec<f32>],
    ) {
        let _ = self.vectors.remove_file(relative).await;
        self.store.upsert_file(relative, chunks.to_vec(), hash);
        let _ = self.vectors.upsert_chunks(chunks, vectors).await;
        let _ = self.bm25.upsert_file(relative, chunks);
        let _ = self.graph.index_chunks(chunks);
    }

    pub fn collect_files(&self) -> Result<Vec<PathBuf>> {
        let mut builder = WalkBuilder::new(&self.root);
        builder.git_ignore(self.config.respect_gitignore);
        builder.git_global(self.config.respect_gitignore);
        builder.hidden(!self.is_git_repo);
        builder.follow_links(false);

        // Never index FVA's own data (LanceDB writes JSON manifests, which would
        // otherwise be parsed as source in non-git dirs where .fva/.gitignore is ignored).
        let data_dir = self.root.join(".fva");
        let mut files = Vec::new();
        for entry in builder.build().flatten() {
            let path = entry.path();
            if !path.is_file() || path.starts_with(&data_dir) || !is_indexable(path) {
                continue;
            }
            let size = path.metadata().map(|m| m.len()).unwrap_or(0);
            if size <= self.config.max_file_size {
                files.push(path.to_path_buf());
            }
        }

        Ok(files)
    }

    /// Incrementally reindex exactly the given changed paths and prune the removed ones.
    /// Used by the filesystem watcher so edits are reflected without a full rescan.
    pub async fn reindex_paths(&self, changed: &[PathBuf], removed: &[PathBuf]) -> Result<usize> {
        let data_dir = self.root.join(".fva");
        let is_skipped = |p: &Path| {
            // Outside git repos, hidden paths are caches, not sources.
            !self.is_git_repo
                && p.strip_prefix(&self.root).ok().is_some_and(|rel| {
                    rel.components()
                        .any(|c| c.as_os_str().to_string_lossy().starts_with('.'))
                })
        };
        let parsed: Vec<ParsedFile> = changed
            .iter()
            .filter(|p| {
                p.is_file()
                    && p.starts_with(&self.root)
                    && !p.starts_with(&data_dir)
                    && !is_skipped(p)
                    && is_indexable(p)
            })
            .filter_map(|p| match self.parse_and_embed(p) {
                Ok(Some(v)) => Some(v),
                Ok(None) => None,
                Err(e) => {
                    tracing::warn!("failed to reindex {}: {e}", p.display());
                    None
                }
            })
            .collect();

        for (relative, hash, chunks, vectors) in &parsed {
            self.commit_file(relative, hash, chunks, vectors).await;
        }
        for path in removed {
            self.remove_path(path).await;
        }

        Ok(parsed.iter().map(|(_, _, c, _)| c.len()).sum())
    }

    /// Drop a deleted path from every index (if it is a directory, everything under it).
    async fn remove_path(&self, path: &Path) {
        let Ok(rel) = path.strip_prefix(&self.root) else {
            return;
        };
        let rel = rel.to_string_lossy().replace('\\', "/");
        let prefix = format!("{rel}/");
        for indexed in self.store.indexed_paths() {
            if indexed == rel || indexed.starts_with(&prefix) {
                tracing::info!("removed from index (deleted): {indexed}");
                self.store.remove_file(&indexed);
                let _ = self.vectors.remove_file(&indexed).await;
                let _ = self.bm25.remove_file(&indexed);
            }
        }
    }

    /// Run initial index in background task, then rescan periodically so edits made
    /// while the MCP server is running get picked up (incremental: unchanged files
    /// are skipped by content hash). The watcher path (`reindex_paths`) is the fast
    /// path; this loop is the fallback when the watcher is unavailable.
    pub fn spawn_background_index(self: &Arc<Self>) {
        let indexer = Arc::clone(self);
        tokio::spawn(async move {
            if let Err(e) = indexer.index_all_with_progress(false).await {
                tracing::error!("background index failed: {e}");
            }
            let interval = Duration::from_secs(indexer.config.rescan_secs);
            if interval.is_zero() {
                return;
            }
            loop {
                tokio::time::sleep(interval).await;
                if let Err(e) = indexer.index_all_with_progress(false).await {
                    tracing::error!("background rescan failed: {e}");
                }
            }
        });
    }

    /// Wait for background index to complete.
    pub fn wait_for_index(&self, timeout: Duration) -> bool {
        let start = std::time::Instant::now();
        while self.is_scanning() {
            if start.elapsed() > timeout {
                return false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        true
    }
}

/// Build the dedicated index pool; `None` keeps rayon's global pool (all cores).
fn build_thread_pool(max_threads: usize) -> Option<Arc<rayon::ThreadPool>> {
    if max_threads == 0 {
        return None;
    }
    match rayon::ThreadPoolBuilder::new()
        .num_threads(max_threads)
        .thread_name(|i| format!("fva-index-{i}"))
        .build()
    {
        Ok(pool) => Some(Arc::new(pool)),
        Err(e) => {
            tracing::warn!("cannot build {max_threads}-thread index pool: {e}; using default pool");
            None
        }
    }
}

fn should_show_progress() -> bool {
    use std::io::IsTerminal;
    std::io::stderr().is_terminal() && std::env::var_os("NO_COLOR").is_none()
}

fn build_progress_bar(len: u64) -> Option<ProgressBar> {
    if !should_show_progress() {
        return None;
    }
    let pb = ProgressBar::new(len);
    pb.set_style(
        ProgressStyle::with_template(
            "{spinner:.cyan} [{elapsed_precise}] [{bar:28.cyan/dim}] {pos}/{len} {msg}",
        )
        .unwrap_or_else(|_| ProgressStyle::default_bar())
        .progress_chars("█▉▊▋▌▍▎▏ "),
    );
    Some(pb)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_pool_respects_max_threads() {
        assert!(build_thread_pool(0).is_none(), "0 keeps the global pool");
        let pool = build_thread_pool(2).expect("pool");
        assert_eq!(pool.current_num_threads(), 2);
    }
}
