use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{FvaError, Result};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub root: String,
    pub indexer: IndexerConfig,
    pub fff: FffConfig,
    pub embedding: EmbeddingConfig,
    pub vector: VectorConfig,
    pub query: QueryConfig,
    pub mcp: McpConfig,
    pub sandbox_indexing: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            root: default_root(),
            indexer: IndexerConfig::default(),
            fff: FffConfig::default(),
            embedding: EmbeddingConfig::default(),
            vector: VectorConfig::default(),
            query: QueryConfig::default(),
            mcp: McpConfig::default(),
            sandbox_indexing: default_true(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct IndexerConfig {
    pub max_file_size: u64,
    pub respect_gitignore: bool,
    /// Seconds between background rescans while `fva serve` runs (0 = index once).
    pub rescan_secs: u64,
    /// Worker threads for the index phase (0 = all available cores).
    pub max_threads: usize,
}

impl Default for IndexerConfig {
    fn default() -> Self {
        Self {
            max_file_size: default_max_file_size(),
            respect_gitignore: default_true(),
            rescan_secs: default_rescan_secs(),
            max_threads: 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct FffConfig {
    pub frecency_db: String,
    pub history_db: String,
    pub max_cached_files: usize,
    pub enable_warmup: bool,
    pub enable_content_indexing: bool,
}

impl Default for FffConfig {
    fn default() -> Self {
        Self {
            frecency_db: default_frecency_db(),
            history_db: default_history_db(),
            max_cached_files: default_max_cached_files(),
            enable_warmup: default_true(),
            enable_content_indexing: default_true(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct EmbeddingConfig {
    pub provider: String,
    pub voyage_api_key: String,
    pub model: String,
    pub dimensions: usize,
}

impl Default for EmbeddingConfig {
    fn default() -> Self {
        Self {
            provider: default_embedding_provider(),
            voyage_api_key: String::new(),
            model: default_embedding_model(),
            dimensions: default_dimensions(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct VectorConfig {
    pub backend: String,
    pub db_path: String,
}

impl Default for VectorConfig {
    fn default() -> Self {
        Self {
            backend: default_vector_backend(),
            db_path: default_vector_db(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct QueryConfig {
    pub default_max_results: usize,
    pub fff_weight: f32,
    pub vector_weight: f32,
    pub graph_weight: f32,
    pub bm25_weight: f32,
    pub max_context_tokens: usize,
}

impl Default for QueryConfig {
    fn default() -> Self {
        Self {
            default_max_results: default_max_results(),
            fff_weight: default_fff_weight(),
            vector_weight: default_vector_weight(),
            graph_weight: default_graph_weight(),
            bm25_weight: default_bm25_weight(),
            max_context_tokens: default_max_context_tokens(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct McpConfig {
    pub server_name: String,
    pub log_level: String,
    pub log_file: String,
}

impl Default for McpConfig {
    fn default() -> Self {
        Self {
            server_name: default_server_name(),
            log_level: default_log_level(),
            log_file: String::new(),
        }
    }
}

fn default_root() -> String {
    ".".to_string()
}
fn default_true() -> bool {
    true
}
fn default_max_file_size() -> u64 {
    10 * 1024 * 1024
}
fn default_rescan_secs() -> u64 {
    30
}
fn default_frecency_db() -> String {
    ".fva/frecency".to_string()
}
fn default_history_db() -> String {
    ".fva/history".to_string()
}
fn default_max_cached_files() -> usize {
    30_000
}
fn default_embedding_provider() -> String {
    "local".to_string()
}
fn default_embedding_model() -> String {
    "voyage-code-3".to_string()
}
fn default_dimensions() -> usize {
    1024
}
fn default_vector_backend() -> String {
    "lancedb".to_string()
}
fn default_vector_db() -> String {
    "vectors".to_string()
}
fn default_max_results() -> usize {
    20
}
fn default_fff_weight() -> f32 {
    0.3
}
fn default_vector_weight() -> f32 {
    0.5
}
fn default_graph_weight() -> f32 {
    0.2
}
fn default_bm25_weight() -> f32 {
    0.35
}
fn default_max_context_tokens() -> usize {
    8000
}
fn default_server_name() -> String {
    "fva".to_string()
}
fn default_log_level() -> String {
    "warn".to_string()
}

impl Config {
    /// Load config with layered precedence (low → high):
    /// defaults → `~/.config/fva/config.toml` → project `fva.toml` / `.fva.toml` → `--config`.
    pub fn load(explicit: Option<&Path>, cli_root: Option<&str>) -> Result<Self> {
        Self::load_layered(
            Some(Self::global_config_path().as_path()),
            cli_root,
            explicit,
        )
    }

    fn load_layered(
        global: Option<&Path>,
        cli_root: Option<&str>,
        explicit: Option<&Path>,
    ) -> Result<Self> {
        let default_toml = toml::to_string(&Self::default())
            .map_err(|e| FvaError::Config(format!("serialize defaults: {e}")))?;
        let mut value: toml::Value = toml::from_str(&default_toml)
            .map_err(|e| FvaError::Config(format!("parse defaults: {e}")))?;

        if let Some(path) = global {
            Self::merge_file(&mut value, path)?;
        }

        if let Some(root) = Self::tentative_project_root(cli_root, &value)
            && let Some(project_path) = Self::project_config_path(&root)
        {
            Self::merge_file(&mut value, &project_path)?;
        }

        if let Some(path) = explicit {
            Self::merge_file(&mut value, path)?;
        }

        let merged_toml = toml::to_string(&value)
            .map_err(|e| FvaError::Config(format!("serialize merged config: {e}")))?;
        toml::from_str(&merged_toml).map_err(|e| FvaError::Config(format!("invalid config: {e}")))
    }

    /// Global defaults: `~/.config/fva/config.toml` (XDG-style under home).
    pub fn global_config_path() -> PathBuf {
        dirs::home_dir()
            .unwrap_or_default()
            .join(".config")
            .join("fva")
            .join("config.toml")
    }

    /// Project config at root: `fva.toml` preferred, then `.fva.toml`.
    pub fn project_config_path(root: &Path) -> Option<PathBuf> {
        let fva = root.join("fva.toml");
        if fva.is_file() {
            return Some(fva);
        }
        let dot = root.join(".fva.toml");
        if dot.is_file() {
            return Some(dot);
        }
        None
    }

    fn tentative_project_root(cli_root: Option<&str>, merged: &toml::Value) -> Option<PathBuf> {
        if let Some(root) = cli_root {
            return Some(PathBuf::from(root));
        }

        let project_root = merged
            .get("project")
            .and_then(|p| p.get("root"))
            .and_then(|r| r.as_str())
            .unwrap_or(".");

        if project_root != "." {
            return Some(PathBuf::from(project_root));
        }

        std::env::current_dir().ok()
    }

    fn merge_file(base: &mut toml::Value, path: &Path) -> Result<()> {
        if !path.is_file() {
            return Ok(());
        }
        let content = std::fs::read_to_string(path)?;
        let overlay: toml::Value = toml::from_str(&content)
            .map_err(|e| FvaError::Config(format!("parse {}: {e}", path.display())))?;
        merge_toml_values(base, &overlay);
        Ok(())
    }

    pub fn resolve_root(&self, cli_override: Option<&str>) -> Result<PathBuf> {
        let root = cli_override.unwrap_or(&self.root);
        let path = PathBuf::from(root);
        let canonical = dunce::canonicalize(&path)
            .map_err(|e| FvaError::Config(format!("invalid project root '{}': {e}", root)))?;
        Ok(canonical)
    }

    pub fn resolve_data_dir(&self, root: &Path) -> PathBuf {
        // `<root>/.fva` is gitignored inside a repository, but outside one the
        // file watcher does not ignore it: FVA's own writes (vector store,
        // frecency DB, graph) would be reindexed, feeding themselves forever.
        if git2::Repository::discover(root).is_ok() {
            return root.join(".fva");
        }

        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        root.hash(&mut hasher);
        let name = root
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("project");
        dirs::cache_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join("fva")
            .join("projects")
            .join(format!("{name}-{:08x}", hasher.finish() as u32))
    }
}

fn merge_toml_values(base: &mut toml::Value, overlay: &toml::Value) {
    match (base, overlay) {
        (toml::Value::Table(base_table), toml::Value::Table(overlay_table)) => {
            for (key, overlay_value) in overlay_table {
                match base_table.get_mut(key) {
                    Some(base_value) => merge_toml_values(base_value, overlay_value),
                    None => {
                        base_table.insert(key.clone(), overlay_value.clone());
                    }
                }
            }
        }
        (base_slot, overlay_value) => *base_slot = overlay_value.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn global_config_path_is_xdg_home_config() {
        let expected = dirs::home_dir()
            .expect("home dir")
            .join(".config")
            .join("fva")
            .join("config.toml");
        assert_eq!(Config::global_config_path(), expected);
    }

    #[test]
    fn data_dir_moves_outside_non_git_roots() {
        let dir = TempDir::new().expect("tempdir");
        let config = Config::default();
        let root = dir.path();

        // Non-git root: never inside the tree, so the watcher cannot reindex it.
        let outside = config.resolve_data_dir(root);
        assert!(!outside.starts_with(root), "got {}", outside.display());
        assert_eq!(outside, config.resolve_data_dir(root), "must be stable");

        // A git repo keeps the classic in-tree location (gitignored).
        git2::Repository::init(root).expect("git init");
        assert_eq!(config.resolve_data_dir(root), root.join(".fva"));
    }

    #[test]
    fn project_config_prefers_fva_toml_over_dot_fva_toml() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path();
        fs::write(root.join("fva.toml"), "[query]\ndefault_max_results = 7\n").unwrap();
        fs::write(root.join(".fva.toml"), "[query]\ndefault_max_results = 9\n").unwrap();

        let path = Config::project_config_path(root).expect("project config");
        assert_eq!(path, root.join("fva.toml"));
    }

    #[test]
    fn project_config_falls_back_to_dot_fva_toml() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path();
        fs::write(root.join(".fva.toml"), "[query]\ndefault_max_results = 9\n").unwrap();

        let path = Config::project_config_path(root).expect("project config");
        assert_eq!(path, root.join(".fva.toml"));
    }

    #[test]
    fn layered_config_merges_global_and_project() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path();
        let global = root.join("global.toml");
        fs::write(
            &global,
            "[embedding]\nprovider = \"voyage\"\n[query]\nfff_weight = 0.1\n",
        )
        .unwrap();
        fs::write(root.join("fva.toml"), "[query]\nvector_weight = 0.9\n").unwrap();

        let config =
            Config::load_layered(Some(&global), Some(root.to_str().unwrap()), None).expect("load");

        assert_eq!(config.embedding.provider, "voyage");
        assert!((config.query.fff_weight - 0.1).abs() < f32::EPSILON);
        assert!((config.query.vector_weight - 0.9).abs() < f32::EPSILON);
    }

    #[test]
    fn explicit_config_overrides_project_layer() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path();
        fs::write(root.join("fva.toml"), "[query]\nvector_weight = 0.9\n").unwrap();
        let explicit = root.join("override.toml");
        fs::write(&explicit, "[query]\nvector_weight = 0.2\n").unwrap();

        let config = Config::load_layered(None, Some(root.to_str().unwrap()), Some(&explicit))
            .expect("load");

        assert!((config.query.vector_weight - 0.2).abs() < f32::EPSILON);
    }

    #[test]
    fn indexer_max_threads_defaults_to_all_cores_and_parses_from_config() {
        assert_eq!(Config::default().indexer.max_threads, 0);

        let dir = TempDir::new().expect("tempdir");
        let root = dir.path();
        fs::write(root.join("fva.toml"), "[indexer]\nmax_threads = 2\n").unwrap();

        let config = Config::load_layered(None, Some(root.to_str().unwrap()), None).expect("load");
        assert_eq!(config.indexer.max_threads, 2);
    }

    #[test]
    fn default_root_resolves_to_cwd() {
        assert_eq!(Config::default().root, ".");

        let dir = TempDir::new().expect("tempdir");
        let cwd = std::env::current_dir().expect("cwd");
        std::env::set_current_dir(dir.path()).expect("chdir");
        let config = Config::load_layered(None, None, None).expect("load");
        let root = config.resolve_root(None).expect("resolve");
        std::env::set_current_dir(cwd).expect("restore cwd");

        assert_eq!(root, dunce::canonicalize(dir.path()).expect("canonical"));
    }
}
