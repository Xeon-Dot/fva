//! In-memory chunk store with file-hash tracking for incremental updates.

use std::collections::HashMap;
use std::path::Path;

use blake3::Hash;
use std::sync::RwLock;

use super::chunker::CodeChunk;

#[derive(Default)]
struct ChunkStoreInner {
    chunks_by_file: HashMap<String, Vec<CodeChunk>>,
    chunks_by_symbol: HashMap<String, Vec<String>>,
    chunks_by_id: HashMap<String, CodeChunk>,
    file_hashes: HashMap<String, String>,
    search_blobs: HashMap<String, String>,
}

fn make_search_blob(chunk: &CodeChunk) -> String {
    format!(
        "{} {} {}",
        chunk.symbol_name, chunk.relative_path, chunk.content
    )
    .to_lowercase()
}

/// Thread-safe chunk store (Phase 1: in-memory; Phase 2+: persist to LanceDB).
#[derive(Default)]
pub struct ChunkStore {
    inner: RwLock<ChunkStoreInner>,
}

impl ChunkStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn upsert_file(&self, relative_path: &str, chunks: Vec<CodeChunk>, content_hash: &Hash) {
        let hash_str = content_hash.to_hex().to_string();
        let mut inner = self.inner.write().unwrap();
        remove_chunks(&mut inner, relative_path);

        for chunk in &chunks {
            inner
                .chunks_by_symbol
                .entry(chunk.symbol_name.to_lowercase())
                .or_default()
                .push(chunk.id.clone());
            inner
                .search_blobs
                .insert(chunk.id.clone(), make_search_blob(chunk));
            inner.chunks_by_id.insert(chunk.id.clone(), chunk.clone());
        }

        inner
            .chunks_by_file
            .insert(relative_path.to_string(), chunks);
        inner
            .file_hashes
            .insert(relative_path.to_string(), hash_str);
    }

    pub fn needs_reindex(&self, relative_path: &str, content_hash: &Hash) -> bool {
        let hash_str = content_hash.to_hex().to_string();
        self.inner
            .read()
            .unwrap()
            .file_hashes
            .get(relative_path)
            .map(|h| h != &hash_str)
            .unwrap_or(true)
    }

    /// Remove a file's chunks and hash entry (e.g. the file was deleted on disk).
    pub fn remove_file(&self, relative_path: &str) {
        let mut inner = self.inner.write().unwrap();
        remove_chunks(&mut inner, relative_path);
        inner.chunks_by_file.remove(relative_path);
        inner.file_hashes.remove(relative_path);
    }

    /// All indexed relative paths (used to detect files deleted since the last scan).
    pub fn indexed_paths(&self) -> Vec<String> {
        self.inner
            .read()
            .unwrap()
            .chunks_by_file
            .keys()
            .cloned()
            .collect()
    }

    pub fn chunks_for_file(&self, relative_path: &str) -> Vec<CodeChunk> {
        self.inner
            .read()
            .unwrap()
            .chunks_by_file
            .get(relative_path)
            .cloned()
            .unwrap_or_default()
    }

    pub fn find_symbol(&self, symbol: &str) -> Vec<CodeChunk> {
        let key = symbol.to_lowercase();
        let inner = self.inner.read().unwrap();
        let Some(ids) = inner.chunks_by_symbol.get(&key) else {
            return Vec::new();
        };
        ids.iter()
            .filter_map(|id| inner.chunks_by_id.get(id).cloned())
            .collect()
    }

    /// O(1) chunk lookup by ID.
    pub fn chunk_by_id(&self, chunk_id: &str) -> Option<CodeChunk> {
        self.inner
            .read()
            .unwrap()
            .chunks_by_id
            .get(chunk_id)
            .cloned()
    }

    pub fn search_chunks(&self, query: &str) -> Vec<CodeChunk> {
        let query_lower = query.to_lowercase();
        let inner = self.inner.read().unwrap();

        inner
            .chunks_by_file
            .values()
            .flatten()
            .filter(|c| {
                inner
                    .search_blobs
                    .get(&c.id)
                    .map(|blob| blob.contains(&query_lower))
                    .unwrap_or(false)
            })
            .cloned()
            .collect()
    }

    pub fn all_chunks(&self) -> Vec<CodeChunk> {
        self.inner
            .read()
            .unwrap()
            .chunks_by_file
            .values()
            .flatten()
            .cloned()
            .collect()
    }

    /// Clear content hashes so the next index pass re-processes all files (benchmark only).
    pub fn invalidate_hashes(&self) {
        self.inner.write().unwrap().file_hashes.clear();
    }

    pub fn stats(&self) -> IndexStats {
        let inner = self.inner.read().unwrap();
        let total_chunks: usize = inner.chunks_by_file.values().map(|v| v.len()).sum();
        let total_symbols = inner.chunks_by_symbol.len();

        IndexStats {
            indexed_files: inner.chunks_by_file.len(),
            total_chunks,
            total_symbols,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(id: &str, symbol: &str) -> CodeChunk {
        CodeChunk {
            id: id.to_string(),
            relative_path: "src/a.rs".to_string(),
            symbol_name: symbol.to_string(),
            symbol_kind: "function".to_string(),
            language: "rust".to_string(),
            start_line: 1,
            end_line: 1,
            content: "fn x() {}".to_string(),
            line_count: 1,
        }
    }

    #[test]
    fn remove_file_drops_all_entries() {
        let store = ChunkStore::new();
        let hash = blake3::hash(b"old");
        store.upsert_file(
            "src/a.rs",
            vec![chunk("a:old_fn", "old_fn"), chunk("a:other", "other")],
            &hash,
        );
        assert_eq!(store.stats().indexed_files, 1);

        store.remove_file("src/a.rs");
        assert!(store.chunks_for_file("src/a.rs").is_empty());
        assert!(store.find_symbol("old_fn").is_empty());
        assert!(store.find_symbol("other").is_empty());
        assert!(store.indexed_paths().is_empty());
        assert_eq!(store.stats().total_chunks, 0);
    }

    #[test]
    fn upsert_replaces_symbols_from_previous_version() {
        let store = ChunkStore::new();
        store.upsert_file(
            "src/a.rs",
            vec![chunk("a:old_fn", "old_fn")],
            &blake3::hash(b"old"),
        );
        store.upsert_file(
            "src/a.rs",
            vec![chunk("a:new_fn", "new_fn")],
            &blake3::hash(b"new"),
        );
        assert!(store.find_symbol("old_fn").is_empty());
        assert_eq!(store.find_symbol("new_fn").len(), 1);
        assert_eq!(store.stats().total_chunks, 1);
    }
}

#[derive(Debug, Clone)]
pub struct IndexStats {
    pub indexed_files: usize,
    pub total_chunks: usize,
    pub total_symbols: usize,
}

/// Drop all chunk entries belonging to `relative_path` from the maps (not the file entry).
fn remove_chunks(inner: &mut ChunkStoreInner, relative_path: &str) {
    let old_ids: Vec<(String, String)> = inner
        .chunks_by_file
        .get(relative_path)
        .map(|old| {
            old.iter()
                .map(|c| (c.id.clone(), c.symbol_name.to_lowercase()))
                .collect()
        })
        .unwrap_or_default();
    for (id, sym_key) in old_ids {
        if let Some(ids) = inner.chunks_by_symbol.get_mut(&sym_key) {
            ids.retain(|i| i != &id);
            if ids.is_empty() {
                inner.chunks_by_symbol.remove(&sym_key);
            }
        }
        inner.chunks_by_id.remove(&id);
        inner.search_blobs.remove(&id);
    }
}

/// Resolve a relative path safely within the project root.
pub fn safe_relative_path(root: &Path, file: &Path) -> Option<String> {
    let root_canon = dunce::canonicalize(root).ok()?;
    let file_canon = dunce::canonicalize(file).ok()?;
    let root = dunce::simplified(root_canon.as_path());
    let file = dunce::simplified(file_canon.as_path());
    file.strip_prefix(root)
        .ok()
        .map(|p| p.to_string_lossy().replace('\\', "/"))
}
