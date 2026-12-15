//! Public, disk-backed collection operations. Markdown and originals are authoritative.
pub mod boolean;
pub mod collection;
pub mod comparison;
pub mod gaps;
mod index_stage;
mod long_text;
pub(crate) mod migration_backup;
mod publication;
pub mod reconciliation;
pub mod repositories;
mod source_version_stage;
pub mod trails;
mod trusted_pages;
pub mod views;
mod visual;
pub use visual::VisualClaim;
pub mod watched;
use crate::extraction::{LocalExtractor, SourceExtractor};
use crate::meaning::{EmbeddingJob, MeaningFilters, MeaningSearch, PreparedEmbedding};
use crate::media::{
    AudioInfo, AudioProcessingInfo, AudioProcessor, MediaGap, MediaInfo, NativeAudioProcessor,
    VideoFrameEvidence, MAX_AUDIO_SEGMENT_MS,
};
use crate::office::{CoveragePart, CoverageScope, CoverageStatus, OfficeProjection};
use crate::semantic::{
    CorrectionCandidateDraft, EntityDraft, EvidenceDraft, KnowledgeDraft, KnowledgePage,
    KnowledgePageSummary, ProviderError, SemanticDecision, SemanticJob, SemanticProvider,
    SourceUpdateRole,
};
use fs2::FileExt;
use long_text::{MAX_RECONCILIATION_BYTES, PROVIDER_CHUNK_BYTES};
use publication::{
    commit_publication, commit_publication_with_originals, commit_publication_with_removals,
    recover_publications, retain_version_original, validate_real_collection_ancestors,
    OriginalPublication,
};
use rusqlite::{params, params_from_iter, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
use thiserror::Error;
use uuid::Uuid;

#[cfg(test)]
thread_local! { static VERIFIED_SNAPSHOT_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }

const MAX_URL_ATTEMPTS: u32 = 8;
const CONTROLLED_EXIT_RECEIPT: &str = "knowledge-garden-controlled-exit-v1\n";

pub const MAX_TEXT_BYTES: usize = 2 * 1024 * 1024;

pub(crate) fn is_audio_format(format: &str) -> bool {
    matches!(
        format,
        "wav" | "wave" | "aiff" | "aif" | "caf" | "m4a" | "mp3" | "aac"
    )
}
pub(crate) fn is_video_format(format: &str) -> bool {
    matches!(format, "mp4" | "mov" | "m4v")
}

/// Audio recordings and saved videos share one bounded, resumable time-window queue.
pub(crate) fn is_timed_media_format(format: &str) -> bool {
    is_audio_format(format) || is_video_format(format)
}
const MAX_PAGE_BYTES: u64 = (MAX_TEXT_BYTES * 3 + 64 * 1024) as u64;
const PAGE_SIZE: usize = 50;
const MAX_RETRYABLE_PROVIDER_FAILURES: u32 = 3;
const MAX_AUDIO_FAILED_ATTEMPTS: u32 = 3;
const MAX_AUDIO_INTERRUPTION_ATTEMPTS: u32 = 3;
const MAX_PATH_WORK_BUDGET: usize = 50;
const MAX_PATH_CURSOR_BYTES: usize = 128;
const PATH_QUERY_IDLE_TTL_MS: i64 = 24 * 60 * 60 * 1_000;
const PATH_CURSOR_PREFIX: &str = "kg-path-v2:";
const PATH_DETAIL_CURSOR_PREFIX: &str = "kg-path-detail-v1:";

#[derive(Debug, Error)]
pub enum GardenError {
    #[error("Collection I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("Collection index failed: {0}")]
    Index(#[from] rusqlite::Error),
    #[error("Source page metadata is unreadable: {0}")]
    Metadata(#[from] serde_yaml_ng::Error),
    #[error("A recoverable publication record is unreadable: {0}")]
    Publication(#[from] serde_json::Error),
    #[error("{0}")]
    Invalid(String),
    #[error("Recovery copy is unavailable: {0}")]
    Recovery(String),
}

pub type Result<T> = std::result::Result<T, GardenError>;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AcquisitionMethod {
    Picker,
    Drop,
    Url,
    Repository,
    Watch,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RepositorySourceContext {
    pub repository_id: String,
    pub repository_path: String,
    pub relative_path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepositorySourceSummary {
    pub source_id: String,
    pub relative_path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RepositoryExclusion {
    pub relative_path: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepositoryImportResult {
    pub repository_id: String,
    pub sources: Vec<RepositorySourceSummary>,
    pub exclusions: Vec<RepositoryExclusion>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ExtractionState {
    TextPreserved,
    Empty,
    StructuredText,
    PartialText,
    InvalidContainer,
    Encrypted,
    Unsupported,
    InvalidUtf8,
    TooLarge,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Acquisition {
    pub path: String,
    pub method: AcquisitionMethod,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registration_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path_encoding: Option<AcquisitionPathEncoding>,
    /// Milliseconds since the Unix epoch, stored as a string to avoid JS precision loss.
    pub received_at: String,
    #[serde(default)]
    pub requested_url: Option<String>,
    #[serde(default)]
    pub final_url: Option<String>,
    #[serde(default)]
    pub http_status: Option<u16>,
    #[serde(default)]
    pub content_type: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AcquisitionPathEncoding {
    Raw,
    PercentEncoded,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UrlAcquisitionStatus {
    pub url: String,
    pub attempts: u32,
    pub state: String,
    pub retry_at: Option<u64>,
    pub last_error: String,
    pub previous_source_available: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AcquisitionOwner {
    pub origin: PathBuf,
    pub method: AcquisitionMethod,
    pub registration_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceVersion {
    pub source_version_id: String,
    #[serde(default)]
    pub acquisition_owners: Vec<AcquisitionOwner>,
    #[serde(default)]
    pub withdrawn: bool,
    pub sha256: String,
    pub bytes: u64,
    pub original_name: String,
    pub asset: String,
    pub format: String,
    pub received_at: String,
    #[serde(default)]
    pub source_date: Option<String>,
    #[serde(default)]
    pub source_revision: Option<u64>,
    #[serde(default)]
    pub order_basis: String,
    #[serde(default)]
    pub update_role: String,
    #[serde(default)]
    pub update_evidence: Option<EvidenceDraft>,
    #[serde(default)]
    pub update_confidence: Option<f64>,
    #[serde(default)]
    pub source_date_evidence: Option<EvidenceDraft>,
    #[serde(default)]
    pub source_date_confidence: Option<f64>,
    #[serde(default)]
    pub source_revision_evidence: Option<EvidenceDraft>,
    #[serde(default)]
    pub source_revision_confidence: Option<f64>,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub coverage: String,
    #[serde(default)]
    pub extraction_attempts: u32,
    #[serde(default)]
    pub semantic_integrity_failures: u32,
    #[serde(default)]
    pub semantic_policy_revision: u32,
    #[serde(default)]
    pub retryable_provider_failures: u32,
    /// Known service outages do not consume the malformed/integrity failure budget.
    #[serde(default)]
    pub availability_attempts: u32,
    #[serde(default)]
    pub provider_availability: Option<crate::semantic::ProviderAvailability>,
    #[serde(default)]
    pub processing_interruptions: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VisualJob {
    pub source_version_id: String,
    #[serde(default)]
    pub generation: String,
    /// None means the photo; otherwise this is a sampled video frame request time.
    pub frame_ms: Option<u64>,
    pub attempts: u32,
    pub retry_at_ms: u64,
    pub state: String,
    pub detail: String,
    pub result: Option<crate::visual_inference::VisualInterpretation>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceInfo {
    #[serde(flatten)]
    pub owner_metadata: std::collections::BTreeMap<String, serde_yaml_ng::Value>,
    pub schema: u32,
    pub source_id: String,
    pub page_id: String,
    pub title: String,
    pub original_name: String,
    pub asset: String,
    pub sha256: String,
    pub bytes: u64,
    pub format: String,
    #[serde(default)]
    pub repository: Option<RepositorySourceContext>,
    pub extraction: ExtractionState,
    pub extraction_detail: String,
    /// Version that produced extraction detail and coverage; old records may omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extraction_version_id: Option<String>,
    #[serde(default)]
    pub extraction_coverage: Option<Vec<CoveragePart>>,
    pub line_count: usize,
    pub acquisitions: Vec<Acquisition>,
    #[serde(default)]
    pub current_version_id: Option<String>,
    #[serde(default)]
    pub pending_version_id: Option<String>,
    #[serde(default)]
    pub versions_seen: Vec<SourceVersion>,
    #[serde(default)]
    pub update_status: Option<String>,
    #[serde(default)]
    pub ordering_uncertain: bool,
    #[serde(default = "semantic_pending")]
    pub semantic_state: String,
    #[serde(default)]
    pub semantic_error: Option<String>,
    #[serde(default)]
    pub semantic_attempts: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub semantic_claim: Option<String>,
    #[serde(default)]
    pub semantic_retry_at: Option<String>,
    #[serde(default)]
    pub provider_availability: Option<crate::semantic::ProviderAvailability>,
    #[serde(default)]
    pub knowledge_pages: Vec<KnowledgePageSummary>,
    #[serde(default)]
    pub semantic_decisions: Vec<SemanticDecision>,
    #[serde(default)]
    pub audio_processing: Option<AudioProcessingInfo>,
    /// In-progress recording replacement; the published audio transcript remains separate.
    #[serde(default)]
    pub pending_audio_processing: Option<AudioProcessingInfo>,
    #[serde(default)]
    pub visual_jobs: Vec<VisualJob>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceSummary {
    pub source_id: String,
    pub page_id: String,
    pub title: String,
    pub extraction: ExtractionState,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourcePage {
    #[serde(skip)]
    disk_markdown: String,
    pub info: SourceInfo,
    pub markdown: String,
    pub body: String,
    #[serde(default)]
    pub knowledge_pages: Vec<KnowledgePageSummary>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SourceList {
    pub sources: Vec<SourceSummary>,
    pub next_offset: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PageSearchRequest {
    #[serde(default)]
    pub query: String,
    #[serde(default)]
    pub mode: PageSearchMode,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub date_from: Option<String>,
    #[serde(default)]
    pub date_to: Option<String>,
    #[serde(default)]
    pub format: Option<String>,
    #[serde(default)]
    pub processing_status: Option<String>,
    #[serde(default)]
    pub offset: usize,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PageSearchMode {
    #[default]
    Keyword,
    Meaning,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PageSearchResults {
    pub pages: Vec<PageResult>,
    pub next_offset: Option<usize>,
    pub available_tags: Vec<String>,
    pub available_formats: Vec<String>,
    pub available_statuses: Vec<String>,
    pub meaning_search_status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PageResult {
    pub page_id: String,
    pub source_id: String,
    pub page_type: String,
    pub title: String,
    pub kind: String,
    pub excerpt: String,
    pub tags: Vec<String>,
    pub format: String,
    pub event_date: Option<String>,
    pub extraction: ExtractionState,
    pub processing_status: String,
    pub matched_by: String,
    #[serde(default)]
    pub meaning_score: Option<f32>,
    pub match_location: Option<SearchMatchLocation>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PathExploreRequest {
    pub start_page_id: String,
    /// Owner-selected relationship depth. This is not an implementation cap.
    pub max_hops: usize,
    pub page_size: usize,
    /// Maximum frontier/adjacency advancement units during this request.
    pub relationship_work_budget: usize,
    #[serde(default)]
    pub continuation: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PathExploreResponse {
    pub start_page_id: String,
    pub max_hops: usize,
    pub graph_revision: String,
    pub paths: Vec<ExploredPath>,
    pub complete: bool,
    pub next_cursor: Option<String>,
    /// Actual relationship rows loaded; frontier-only pruning also consumes the request budget.
    pub relationships_examined: usize,
    pub diagnostics: Vec<PathExploreDiagnostic>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExploredPath {
    pub target_page_id: String,
    pub target_title: String,
    pub target_kind: String,
    pub detail_token: String,
    pub step_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PathDetailsRequest {
    pub detail_token: String,
    #[serde(default)]
    pub continuation: Option<String>,
    pub work_budget: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PathDetailsResponse {
    pub target_page_id: String,
    pub target_title: String,
    pub steps: Vec<ExploredPathStep>,
    pub complete: bool,
    pub next_cursor: Option<String>,
    pub work_units: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExploredPathStep {
    pub relationship_id: String,
    pub from_page_id: String,
    pub from_title: String,
    pub to_page_id: String,
    pub to_title: String,
    pub kind: String,
    pub qualifier: Option<String>,
    pub traversal_direction: TraversalDirection,
    pub evidence_quote: String,
    pub evidence_location: String,
    pub evidence_origin: String,
    pub evidence_qualifier: Option<String>,
    pub original_guidance: String,
    pub source_id: String,
    pub source_version_id: String,
    pub original_asset: String,
    pub source_is_current: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TraversalDirection {
    WithArrow,
    AgainstArrow,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PathExploreDiagnostic {
    pub kind: PathExploreDiagnosticKind,
    pub relationship_id: String,
    pub endpoint_page_id: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PathExploreDiagnosticKind {
    MissingEndpoint,
    MissingSupport,
}

fn path_edge_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<(String, String, String, String)> {
    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
}

fn prune_expired_path_state(index: &Connection, cutoff: i64) -> Result<()> {
    let batch = MAX_PATH_WORK_BUDGET as i64;
    index.execute(
        "DELETE FROM path_detail_cursors WHERE rowid IN (
             SELECT c.rowid FROM path_detail_cursors c
             JOIN path_detail_sessions s USING(detail_token)
             JOIN path_exploration_queries q USING(query_id)
             WHERE q.updated_at < ?1 ORDER BY q.updated_at, c.rowid LIMIT ?2
         )",
        params![cutoff, batch],
    )?;
    index.execute(
        "DELETE FROM path_detail_sessions WHERE detail_token IN (
             SELECT s.detail_token FROM path_detail_sessions s
             JOIN path_exploration_queries q USING(query_id)
             WHERE q.updated_at < ?1
               AND NOT EXISTS (
                   SELECT 1 FROM path_detail_cursors c WHERE c.detail_token=s.detail_token
               )
             ORDER BY q.updated_at, s.detail_token LIMIT ?2
         )",
        params![cutoff, batch],
    )?;
    index.execute(
        "DELETE FROM path_query_nodes WHERE rowid IN (
             SELECT n.rowid FROM path_query_nodes n
             JOIN path_exploration_queries q USING(query_id)
             WHERE q.updated_at < ?1 ORDER BY q.updated_at, n.rowid LIMIT ?2
         )",
        params![cutoff, batch],
    )?;
    index.execute(
        "DELETE FROM path_query_visited WHERE rowid IN (
             SELECT v.rowid FROM path_query_visited v
             JOIN path_exploration_queries q USING(query_id)
             WHERE q.updated_at < ?1 ORDER BY q.updated_at, v.rowid LIMIT ?2
         )",
        params![cutoff, batch],
    )?;
    index.execute(
        "DELETE FROM path_query_frontier WHERE rowid IN (
             SELECT f.rowid FROM path_query_frontier f
             JOIN path_exploration_queries q USING(query_id)
             WHERE q.updated_at < ?1 ORDER BY q.updated_at, f.rowid LIMIT ?2
         )",
        params![cutoff, batch],
    )?;
    index.execute(
        "DELETE FROM path_exploration_queries WHERE query_id IN (
             SELECT q.query_id FROM path_exploration_queries q
             WHERE q.updated_at < ?1
               AND NOT EXISTS (SELECT 1 FROM path_detail_sessions s WHERE s.query_id=q.query_id)
               AND NOT EXISTS (SELECT 1 FROM path_query_nodes n WHERE n.query_id=q.query_id)
               AND NOT EXISTS (SELECT 1 FROM path_query_visited v WHERE v.query_id=q.query_id)
               AND NOT EXISTS (SELECT 1 FROM path_query_frontier f WHERE f.query_id=q.query_id)
               AND NOT EXISTS (SELECT 1 FROM boolean_queries b WHERE b.query_id=q.query_id)
             ORDER BY q.updated_at, q.query_id LIMIT ?2
         )",
        params![cutoff, batch],
    )?;
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchMatchLocation {
    pub record_id: String,
    pub source_id: String,
    #[serde(default)]
    pub source_version_id: Option<String>,
    pub quote: String,
    pub byte_start: usize,
    pub byte_end: usize,
    pub line_start: usize,
    pub line_end: usize,
    #[serde(default = "preserved_text_basis")]
    pub offset_basis: String,
    #[serde(default)]
    pub source_location: Option<String>,
}

/// A verified private file kept alive for one exact source version.
pub(crate) struct VerifiedVersionSnapshot {
    file: tempfile::NamedTempFile,
    source_id: String,
    version_id: String,
    asset: String,
    digest: String,
    format: String,
}

impl VerifiedVersionSnapshot {
    pub(crate) fn path(&self) -> &Path {
        self.file.path()
    }
}

struct IntegrityRecoveryGuard(Arc<std::sync::atomic::AtomicBool>);
impl Drop for IntegrityRecoveryGuard {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::Release);
    }
}

pub struct Application {
    root: PathBuf,
    integrity_recovering: Arc<std::sync::atomic::AtomicBool>,
    startup_recovering: Arc<std::sync::atomic::AtomicBool>,
    startup_recovery_pending: bool,
    startup_storage_prepared: bool,
    startup_cutover_prepared: bool,
    startup_external_prepared: bool,
    startup_ready_for_finish: bool,
    startup_reconciled: bool,
    startup_urls_recovered: bool,
    startup_url_directory: Option<fs::ReadDir>,
    startup_url_identity: Option<(u64, u64, i64, i64)>,
    startup_url_index: Option<(tempfile::TempDir, Connection)>,
    startup_url_after: String,
    startup_url_discovered: bool,
    startup_jobs: Option<fs::ReadDir>,
    startup_jobs_identity: Option<(u64, u64, i64, i64)>,
    startup_meaning_assets: Option<PathBuf>,
    index: Connection,
    semantic_provider: Arc<dyn SemanticProvider>,
    extractor: Arc<dyn SourceExtractor>,
    audio_processor: Arc<dyn AudioProcessor>,
    staged_publication: Vec<(PathBuf, Vec<u8>)>,
    staged_originals: Vec<OriginalPublication>,
    publication_bases: std::cell::RefCell<Option<HashMap<PathBuf, Vec<u8>>>>,
    migration_import: bool,
    fail_after_publication_files: Option<usize>,
    source_recovery_failpoint: Option<String>,
    meaning_search: Option<MeaningSearch>,
    watch_embedding: WatchEmbedding,
    meaning_search_status: String,
    watch_readers: HashMap<String, fs::ReadDir>,
    watch_cursor: usize,
    continuing_watch_cursor: usize,
    recent_revision: Option<String>,
    semantic_scan: WorkScan,
    visual_scan: WorkScan,
    audio_scan: WorkScan,
    collection_scan: Option<reconciliation::Scan>,
    collection_reconcile_pending: bool,
    #[cfg(test)]
    before_reconciliation_publication: Option<Box<dyn FnOnce() + Send>>,
    #[cfg(test)]
    interrupt_page_lookup_after_batch: bool,
    #[cfg(test)]
    interrupt_source_versions_after_batch: bool,
    #[cfg(test)]
    interrupt_source_summaries_after_batch: bool,
    #[cfg(test)]
    before_source_version_indexing: Option<Box<dyn FnOnce() + Send>>,
    #[cfg(test)]
    before_final_source_validation: Option<Box<dyn FnOnce() + Send>>,
    #[cfg(test)]
    before_source_index_commit: Option<Box<dyn FnOnce() + Send>>,
    collection_digest: Option<String>,
    collection_revision: u64,
    collection_diagnostics: Vec<reconciliation::CollectionDiagnostic>,
    // Declared last so the collection lock releases after the index and providers drop.
    _lock: CollectionLock,
}

struct CollectionLock(File);

impl Drop for CollectionLock {
    fn drop(&mut self) {
        let _ = FileExt::unlock(&self.0);
    }
}

fn semantic_pending() -> String {
    "pending".into()
}

fn initialize_collection_index(index: &Connection) -> Result<()> {
    index.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA foreign_keys=ON;
             CREATE TABLE IF NOT EXISTS sources (
                 source_id TEXT PRIMARY KEY, summary TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS source_origins (
                 path TEXT PRIMARY KEY, source_id TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS ambiguous_source_origins (
                 path TEXT PRIMARY KEY
             );
             CREATE TABLE IF NOT EXISTS source_versions (
                 source_id TEXT NOT NULL, source_version_id TEXT NOT NULL, format TEXT NOT NULL,
                 PRIMARY KEY(source_id, source_version_id)
             );
             CREATE TABLE IF NOT EXISTS collection_source_pages (
                 source_page_id TEXT NOT NULL, source_id TEXT NOT NULL, knowledge_page_id TEXT NOT NULL,
                 PRIMARY KEY(source_page_id,knowledge_page_id)
             );
             CREATE INDEX IF NOT EXISTS collection_source_pages_knowledge ON collection_source_pages(knowledge_page_id,source_page_id);
             CREATE INDEX IF NOT EXISTS collection_source_pages_source ON collection_source_pages(source_id,knowledge_page_id);
             CREATE TABLE IF NOT EXISTS collection_group_meta(singleton INTEGER PRIMARY KEY,revision TEXT NOT NULL);
             INSERT OR IGNORE INTO collection_group_meta VALUES(1,'initial');
             CREATE TABLE IF NOT EXISTS page_tags (
                 page_id TEXT NOT NULL,
                 normalized TEXT NOT NULL,
                 label TEXT NOT NULL,
                 source_id TEXT NOT NULL,
                 source_version_id TEXT NOT NULL,
                 support_json TEXT NOT NULL,
                 PRIMARY KEY (page_id, normalized, source_id, source_version_id, support_json)
             );
             CREATE INDEX IF NOT EXISTS page_tags_normalized ON page_tags(normalized, page_id);
             CREATE TABLE IF NOT EXISTS knowledge_pages (
                 page_id TEXT PRIMARY KEY, title TEXT NOT NULL, kind TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS relationship_edges (
                 relationship_id TEXT PRIMARY KEY,
                 from_page_id TEXT NOT NULL,
                 to_page_id TEXT NOT NULL,
                 relationship_json TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS relationship_edges_from_ordered
                 ON relationship_edges(from_page_id, relationship_id);
             CREATE INDEX IF NOT EXISTS relationship_edges_to_ordered
                 ON relationship_edges(to_page_id, relationship_id);
             CREATE TABLE IF NOT EXISTS relationship_graph_meta (
                 singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
                 revision TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS path_exploration_queries (
                 query_id TEXT PRIMARY KEY,
                 graph_revision TEXT NOT NULL,
                 start_page_id TEXT NOT NULL,
                 max_hops INTEGER NOT NULL,
                 next_sequence INTEGER NOT NULL,
                 updated_at INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS path_query_frontier (
                 query_id TEXT NOT NULL REFERENCES path_exploration_queries(query_id) ON DELETE CASCADE,
                 sequence INTEGER NOT NULL,
                 page_id TEXT NOT NULL,
                 depth INTEGER NOT NULL,
                 last_relationship_id TEXT,
                 path_node_id TEXT,
                 PRIMARY KEY (query_id, sequence)
             );
             CREATE TABLE IF NOT EXISTS path_query_visited (
                 query_id TEXT NOT NULL REFERENCES path_exploration_queries(query_id) ON DELETE CASCADE,
                 page_id TEXT NOT NULL,
                 path_node_id TEXT,
                 PRIMARY KEY (query_id, page_id)
             );
             CREATE TABLE IF NOT EXISTS path_query_nodes (
                 query_id TEXT NOT NULL REFERENCES path_exploration_queries(query_id) ON DELETE CASCADE,
                 node_id TEXT NOT NULL,
                 parent_node_id TEXT,
                 page_id TEXT NOT NULL,
                 depth INTEGER NOT NULL,
                 step_json TEXT NOT NULL,
                 PRIMARY KEY (query_id, node_id)
             );
             CREATE TABLE IF NOT EXISTS path_detail_sessions (
                 detail_token TEXT PRIMARY KEY,
                 query_id TEXT NOT NULL REFERENCES path_exploration_queries(query_id) ON DELETE CASCADE,
                 target_page_id TEXT NOT NULL,
                 target_title TEXT NOT NULL,
                 current_node_id TEXT,
                 cursor_token TEXT,
                 complete INTEGER NOT NULL DEFAULT 0,
                 updated_at INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS path_detail_cursors (
                 cursor_token TEXT PRIMARY KEY,
                 detail_token TEXT NOT NULL REFERENCES path_detail_sessions(detail_token) ON DELETE CASCADE,
                 next_node_id TEXT
             );
             CREATE INDEX IF NOT EXISTS path_query_frontier_ordered
                 ON path_query_frontier(query_id, sequence);
             CREATE INDEX IF NOT EXISTS path_query_nodes_parent
                 ON path_query_nodes(query_id, parent_node_id);
             CREATE INDEX IF NOT EXISTS path_detail_sessions_query
                 ON path_detail_sessions(query_id, detail_token);
             CREATE INDEX IF NOT EXISTS path_detail_cursors_session
                 ON path_detail_cursors(detail_token, cursor_token);
             CREATE INDEX IF NOT EXISTS path_exploration_queries_expiry
                 ON path_exploration_queries(updated_at, query_id);
             CREATE TABLE IF NOT EXISTS timeline_entries (
                 entry_id TEXT PRIMARY KEY, date_meaning TEXT NOT NULL,
                 date_start TEXT, date_end TEXT, entry TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS timeline_dates ON timeline_entries(date_meaning, date_start, date_end, entry_id);
             CREATE TABLE IF NOT EXISTS search_rowids (
                 page_id TEXT PRIMARY KEY, fts_rowid INTEGER NOT NULL
             ) WITHOUT ROWID;
             CREATE VIRTUAL TABLE IF NOT EXISTS page_search USING fts5(
                 page_id UNINDEXED,
                 source_id UNINDEXED,
                 page_type UNINDEXED,
                 title,
                 kind UNINDEXED,
                 content,
                 tags,
                 format UNINDEXED,
                 extraction UNINDEXED,
                 processing_status UNINDEXED,
                 event_date UNINDEXED,
                 doc_kind UNINDEXED,
                 match_location UNINDEXED,
                 tokenize = 'unicode61 remove_diacritics 2'
             );",
        )?;
    index.execute_batch(boolean::SCHEMA)?;
    index.execute_batch(
        "CREATE INDEX IF NOT EXISTS query_page_format ON query_page_metadata(format);",
    )?;
    Ok(())
}

// These are scheduling hints only. Leases and results stay in the source
// records. Reopening the application always starts a fresh directory walk.
#[derive(Default)]
struct WorkScan {
    entries: Option<fs::ReadDir>,
}

const SOURCE_PROBES_PER_TURN: usize = 32;

impl WorkScan {
    // Resume after the last probe, including when the caller filled its job
    // budget mid-directory. Wrap at most once and never claim a source twice.
    fn next(
        &mut self,
        root: &Path,
        seen: &mut HashSet<std::ffi::OsString>,
    ) -> Result<Option<fs::DirEntry>> {
        if seen.len() >= SOURCE_PROBES_PER_TURN {
            return Ok(None);
        }
        let continuing = self.entries.is_some();
        if !continuing {
            self.entries = Some(fs::read_dir(root.join("sources"))?);
        }
        let mut entry = self.entries.as_mut().unwrap().next().transpose()?;
        if continuing && entry.is_none() {
            self.entries = Some(fs::read_dir(root.join("sources"))?);
            entry = self.entries.as_mut().unwrap().next().transpose()?;
        }
        if entry.as_ref().is_none_or(|e| !seen.insert(e.file_name())) {
            self.entries = None;
            return Ok(None);
        }
        Ok(entry)
    }
}

impl Application {
    /// Restore a verified migration backup into a new directory. Existing
    /// collections are never overwritten, including when verification fails.
    pub fn restore_verified_backup(
        saved: impl AsRef<Path>,
        destination: impl AsRef<Path>,
    ) -> Result<()> {
        migration_backup::restore_to_new_directory(saved.as_ref(), destination.as_ref())
    }

    fn ensure_running(&self) -> Result<()> {
        if crate::processes::stopping() {
            return Err(GardenError::Invalid(
                "Processing paused for application Quit; retained work remains resumable.".into(),
            ));
        }
        Ok(())
    }
    fn extract_while_running(
        &self,
        path: &Path,
        format: &str,
        title: &str,
    ) -> Result<std::result::Result<crate::office::OfficeProjection, String>> {
        let result = self
            .extractor
            .extract(path, format, title)
            .map(|mut projection| {
                if projection.semantic_text.trim().is_empty() {
                    projection.partial = true;
                    projection
                        .detail
                        .push_str(" No extractable text was found; the original is retained.");
                    for part in &mut projection.coverage {
                        if part.status == CoverageStatus::Complete {
                            part.status = CoverageStatus::Partial;
                            part.detail.push_str(" No extractable text was found.");
                        }
                    }
                }
                projection
            });
        self.ensure_running()?;
        Ok(result)
    }
    /// Persist an explicit-stop receipt without waiting for a long extraction lock.
    /// The next exclusive collection opener consumes it only after recovery succeeds.
    pub fn record_controlled_shutdown(root: &Path) -> Result<()> {
        if !root.is_dir() {
            return Err(GardenError::Invalid(
                "The collection is unavailable; controlled shutdown could not be recorded.".into(),
            ));
        }
        let path = root.join(".runtime/controlled-exit");
        validate_real_collection_ancestors(root, &path)?;
        fs::create_dir_all(path.parent().unwrap())?;
        let mut temporary = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
        temporary.write_all(CONTROLLED_EXIT_RECEIPT.as_bytes())?;
        temporary.as_file().sync_all()?;
        temporary
            .persist(&path)
            .map_err(|e| GardenError::Io(e.error))?;
        sync_directory(path.parent().unwrap())?;
        Ok(())
    }
    pub fn timeline(
        &self,
        request: crate::timeline::TimelineRequest,
    ) -> Result<crate::timeline::TimelineResults> {
        self.require_integrity_recovered()?;
        use crate::timeline::{DateMeaning, DateOrder, TimelineEntry, TimelineResults};
        if request.query.len() > 1024 || request.tags.len() > 32 {
            return Err(GardenError::Invalid(
                "Timeline filters are too large.".into(),
            ));
        }
        let meaning = match request.date_meaning {
            DateMeaning::SourceEvent => "source_event",
            DateMeaning::ReasoningEvent => "reasoning_event",
            DateMeaning::CollectionActivity => "collection_activity",
        };
        let tags = request
            .tags
            .iter()
            .map(|tag| normalize_tag(tag))
            .collect::<Result<Vec<_>>>()?;
        let order = match request.order {
            DateOrder::Ascending => "ASC",
            DateOrder::Descending => "DESC",
        };
        let offset = i64::try_from(request.offset)
            .map_err(|_| GardenError::Invalid("Timeline offset is too large.".into()))?;
        let mut filters = vec!["t.date_meaning = ?".to_string(), "(? = '' OR instr(lower(json_extract(t.entry,'$.title') || ' ' || json_extract(t.entry,'$.date_label') || ' ' || coalesce(json_extract(t.entry,'$.qualifier'),'')), lower(?)) > 0 OR EXISTS (SELECT 1 FROM page_search p WHERE p.page_id=json_extract(t.entry,'$.page_id') AND instr(lower(p.content),lower(?))>0))".to_string()];
        let mut values: Vec<rusqlite::types::Value> = vec![
            meaning.to_string().into(),
            request.query.trim().to_string().into(),
            request.query.trim().to_string().into(),
            request.query.trim().to_string().into(),
        ];
        for tag in tags {
            filters.push("EXISTS (SELECT 1 FROM page_tags pt WHERE (pt.page_id=json_extract(t.entry,'$.page_id') OR (t.date_meaning='collection_activity' AND pt.source_id=json_extract(t.entry,'$.source_id'))) AND pt.normalized=?)".into());
            values.push(tag.into());
        }
        values.push(((PAGE_SIZE + 1) as i64).into());
        values.push(offset.into());
        let mut statement = self.index.prepare(&format!("SELECT t.entry FROM timeline_entries t WHERE {} ORDER BY t.date_start IS NULL, t.date_start {order}, t.date_end {order}, t.entry_id ASC LIMIT ? OFFSET ?",filters.join(" AND ")))?;
        let rows = statement.query_map(rusqlite::params_from_iter(values), |row| {
            row.get::<_, String>(0)
        })?;
        let mut entries = rows
            .map(|row| Ok(serde_json::from_str::<TimelineEntry>(&row?)?))
            .collect::<Result<Vec<_>>>()?;
        let next_offset =
            (entries.len() > PAGE_SIZE).then_some(request.offset.saturating_add(PAGE_SIZE));
        entries.truncate(PAGE_SIZE);
        Ok(TimelineResults {
            entries,
            next_offset,
        })
    }
    /// Injects a one-shot failure after the specified number of destination
    /// files have been atomically replaced. Intended for public-application
    /// recovery verification.
    pub fn set_publication_failpoint_for_test(&mut self, after_files: usize) {
        self.fail_after_publication_files = Some(after_files);
    }

    pub fn set_source_recovery_failpoint_for_test(&mut self, point: &str) {
        self.source_recovery_failpoint = Some(point.to_owned());
    }

    fn source_recovery_checkpoint(&mut self, point: &str) -> Result<()> {
        if self.source_recovery_failpoint.as_deref() == Some(point) {
            self.source_recovery_failpoint = None;
            return Err(GardenError::Invalid(format!(
                "Injected source recovery interruption at {point}."
            )));
        }
        Ok(())
    }

    pub fn open(root: impl AsRef<Path>) -> Result<Self> {
        let meaning_assets = std::env::var_os("KNOWLEDGE_GARDEN_MEANING_ASSETS").map(PathBuf::from);
        Self::open_with_all_providers_and_meaning_assets(
            root,
            Arc::new(UnavailableProvider),
            Arc::new(LocalExtractor),
            Arc::new(NativeAudioProcessor),
            meaning_assets,
        )
    }

    pub fn open_with_meaning_assets(
        root: impl AsRef<Path>,
        meaning_assets: Option<impl AsRef<Path>>,
    ) -> Result<Self> {
        Self::open_with_all_providers_and_meaning_assets(
            root,
            Arc::new(UnavailableProvider),
            Arc::new(LocalExtractor),
            Arc::new(NativeAudioProcessor),
            meaning_assets,
        )
    }

    pub fn open_with_semantic_provider(
        root: impl AsRef<Path>,
        semantic_provider: Arc<dyn SemanticProvider>,
    ) -> Result<Self> {
        let meaning_assets = std::env::var_os("KNOWLEDGE_GARDEN_MEANING_ASSETS").map(PathBuf::from);
        Self::open_with_all_providers_and_meaning_assets(
            root,
            semantic_provider,
            Arc::new(LocalExtractor),
            Arc::new(NativeAudioProcessor),
            meaning_assets,
        )
    }

    pub fn open_with_semantic_provider_and_meaning_assets(
        root: impl AsRef<Path>,
        semantic_provider: Arc<dyn SemanticProvider>,
        meaning_assets: Option<impl AsRef<Path>>,
    ) -> Result<Self> {
        Self::open_with_all_providers_and_meaning_assets(
            root,
            semantic_provider,
            Arc::new(LocalExtractor),
            Arc::new(NativeAudioProcessor),
            meaning_assets,
        )
    }

    pub fn open_with_providers(
        root: impl AsRef<Path>,
        semantic_provider: Arc<dyn SemanticProvider>,
        extractor: Arc<dyn SourceExtractor>,
    ) -> Result<Self> {
        let meaning_assets = std::env::var_os("KNOWLEDGE_GARDEN_MEANING_ASSETS").map(PathBuf::from);
        Self::open_with_all_providers_and_meaning_assets(
            root,
            semantic_provider,
            extractor,
            Arc::new(NativeAudioProcessor),
            meaning_assets,
        )
    }

    pub fn open_with_providers_and_meaning_assets(
        root: impl AsRef<Path>,
        semantic_provider: Arc<dyn SemanticProvider>,
        extractor: Arc<dyn SourceExtractor>,
        meaning_assets: Option<impl AsRef<Path>>,
    ) -> Result<Self> {
        Self::open_with_all_providers_and_meaning_assets(
            root,
            semantic_provider,
            extractor,
            Arc::new(NativeAudioProcessor),
            meaning_assets,
        )
    }

    pub fn open_with_all_providers(
        root: impl AsRef<Path>,
        semantic_provider: Arc<dyn SemanticProvider>,
        extractor: Arc<dyn SourceExtractor>,
        audio_processor: Arc<dyn AudioProcessor>,
    ) -> Result<Self> {
        let meaning_assets = std::env::var_os("KNOWLEDGE_GARDEN_MEANING_ASSETS").map(PathBuf::from);
        Self::open_inner(
            root,
            semantic_provider,
            extractor,
            audio_processor,
            meaning_assets,
            false,
        )
    }

    pub fn open_with_all_providers_and_meaning_assets(
        root: impl AsRef<Path>,
        semantic_provider: Arc<dyn SemanticProvider>,
        extractor: Arc<dyn SourceExtractor>,
        audio_processor: Arc<dyn AudioProcessor>,
        meaning_assets: Option<impl AsRef<Path>>,
    ) -> Result<Self> {
        Self::open_inner(
            root,
            semantic_provider,
            extractor,
            audio_processor,
            meaning_assets.map(|path| path.as_ref().to_path_buf()),
            false,
        )
    }

    pub fn open_pending_with_all_providers_and_meaning_assets(
        root: impl AsRef<Path>,
        semantic_provider: Arc<dyn SemanticProvider>,
        extractor: Arc<dyn SourceExtractor>,
        audio_processor: Arc<dyn AudioProcessor>,
        meaning_assets: Option<impl AsRef<Path>>,
    ) -> Result<Self> {
        Self::open_inner(
            root,
            semantic_provider,
            extractor,
            audio_processor,
            meaning_assets.map(|path| path.as_ref().to_path_buf()),
            true,
        )
    }

    fn open_inner(
        root: impl AsRef<Path>,
        semantic_provider: Arc<dyn SemanticProvider>,
        extractor: Arc<dyn SourceExtractor>,
        audio_processor: Arc<dyn AudioProcessor>,
        meaning_assets: Option<PathBuf>,
        pending: bool,
    ) -> Result<Self> {
        fs::create_dir_all(root.as_ref())?;
        let root = fs::canonicalize(root)?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(root.join(".collection.lock"))?;
        lock.try_lock_exclusive().map_err(|_| {
            GardenError::Invalid("This collection is already open in another process.".into())
        })?;
        let index = Connection::open_in_memory()?;
        initialize_collection_index(&index)?;
        let mut app = Self {
            root,
            integrity_recovering: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            startup_recovering: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            startup_recovery_pending: true,
            startup_storage_prepared: false,
            startup_cutover_prepared: false,
            startup_external_prepared: false,
            startup_ready_for_finish: false,
            startup_reconciled: false,
            startup_urls_recovered: false,
            startup_url_directory: None,
            startup_url_identity: None,
            startup_url_index: None,
            startup_url_after: String::new(),
            startup_url_discovered: false,
            startup_jobs: None,
            startup_jobs_identity: None,
            startup_meaning_assets: meaning_assets,
            index,
            semantic_provider,
            extractor,
            audio_processor,
            collection_scan: None,
            collection_reconcile_pending: false,
            #[cfg(test)]
            before_reconciliation_publication: None,
            #[cfg(test)]
            interrupt_page_lookup_after_batch: false,
            #[cfg(test)]
            interrupt_source_versions_after_batch: false,
            #[cfg(test)]
            interrupt_source_summaries_after_batch: false,
            #[cfg(test)]
            before_source_version_indexing: None,
            #[cfg(test)]
            before_final_source_validation: None,
            #[cfg(test)]
            before_source_index_commit: None,
            collection_digest: None,
            collection_revision: 0,
            collection_diagnostics: Vec::new(),
            staged_publication: Vec::new(),
            staged_originals: Vec::new(),
            publication_bases: Default::default(),
            migration_import: false,
            fail_after_publication_files: None,
            source_recovery_failpoint: None,
            meaning_search: None,
            watch_embedding: WatchEmbedding::Inline,
            meaning_search_status: "Startup recovery is pending.".into(),
            watch_readers: HashMap::new(),
            watch_cursor: 0,
            continuing_watch_cursor: 0,
            recent_revision: None,
            semantic_scan: WorkScan::default(),
            visual_scan: WorkScan::default(),
            audio_scan: WorkScan::default(),
            _lock: CollectionLock(lock),
        };
        if !pending {
            if let Err(error) = app.resume_pending_startup() {
                if matches!(error, GardenError::Recovery(_))
                    || app.has_pending_integrity_exclusions().unwrap_or(true)
                {
                    app.defer_integrity_recovery(&error);
                    return Ok(app);
                }
                return Err(error);
            }
        }
        Ok(app)
    }

    fn initialize_startup_storage(&mut self) -> Result<()> {
        fs::create_dir_all(self.root.join(".derived"))?;
        let index = Connection::open(self.root.join(".derived/lookup.sqlite"))?;
        initialize_collection_index(&index)?;
        self.index = index;
        let path = self.root.join(".derived/meaning.usearch");
        (self.meaning_search, self.meaning_search_status) = match self.startup_meaning_assets.take()
        {
            Some(assets) => match MeaningSearch::open(assets, &path) {
                Ok(engine) => (Some(engine), "ready".to_owned()),
                Err(error) => (None, format!("missing_assets: {error}")),
            },
            None => (
                None,
                "missing_assets: the app bundle did not provide meaning-search assets".to_owned(),
            ),
        };
        self.startup_storage_prepared = true;
        Ok(())
    }
    pub(crate) fn accept_verified_startup(
        &mut self,
        proof: &migration_backup::final_verify::Proof,
    ) -> Result<()> {
        let post = proof
            .post()
            .ok_or_else(|| GardenError::Recovery("Migration verification is incomplete.".into()))?;
        let state_path = self.root.join(".recovery/migration/state.json");
        validate_real_collection_ancestors(&self.root, &state_path)?;
        let state: serde_json::Value =
            serde_json::from_slice(&migration_backup::read_bounded_nofollow(
                &self.root,
                Path::new(".recovery/migration/state.json"),
                4096,
            )?)?;
        if state.get("phase").and_then(|value| value.as_str()) != Some("authority_retired")
            || state.get("backup").and_then(|value| value.as_str()) != Some(post)
        {
            return Err(GardenError::Recovery(
                "Migration state changed after verification.".into(),
            ));
        }
        let pre_path = self.root.join(".recovery/migration/pre-recovery.json");
        validate_real_collection_ancestors(&self.root, &pre_path)?;
        let pre: String = serde_json::from_slice(&migration_backup::read_bounded_nofollow(
            &self.root,
            Path::new(".recovery/migration/pre-recovery.json"),
            4096,
        )?)?;
        if pre != proof.pre() {
            return Err(GardenError::Recovery(
                "Pre-recovery identity changed after verification.".into(),
            ));
        }
        self.initialize_startup_storage()?;
        self.startup_cutover_prepared = true;
        self.startup_external_prepared = true;
        Ok(())
    }
    pub(crate) fn startup_ready_for_finish(&self) -> bool {
        self.startup_ready_for_finish
    }
    pub(crate) fn finish_verified_startup(
        &mut self,
        proof: &migration_backup::final_verify::Proof,
    ) -> Result<()> {
        if !self.startup_external_prepared || !self.startup_ready_for_finish {
            return Err(GardenError::Recovery(
                "Startup is not ready for final verification.".into(),
            ));
        }
        migration_backup::finish_pre_recovery_verified(&self.root, proof)?;
        self.startup_recovery_pending = false;
        self.startup_ready_for_finish = false;
        self.collection_diagnostics
            .retain(|item| item.kind != "integrity_recovery_blocked");
        Ok(())
    }

    pub(crate) fn startup_collection_root(&self) -> PathBuf {
        self.root.clone()
    }

    pub(crate) fn resume_pending_startup(&mut self) -> Result<()> {
        while !self.resume_pending_startup_step()? {
            if self.startup_ready_for_finish {
                return Err(GardenError::Recovery(
                    "Startup requires final background verification.".into(),
                ));
            }
        }
        Ok(())
    }

    pub(crate) fn resume_pending_startup_step(&mut self) -> Result<bool> {
        if self.startup_ready_for_finish {
            return Ok(false);
        }
        if !self.startup_recovery_pending
            || self
                .startup_recovering
                .load(std::sync::atomic::Ordering::Acquire)
        {
            return Ok(true);
        }
        if self
            .startup_recovering
            .swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            return Err(GardenError::Invalid(
                "Startup recovery is already in progress.".into(),
            ));
        }
        let _guard = IntegrityRecoveryGuard(Arc::clone(&self.startup_recovering));
        let outcome = (|| -> Result<bool> {
            if !self.startup_storage_prepared {
                migration_backup::prepare_pre_recovery(&self.root)?;
                fs::create_dir_all(self.root.join("sources"))?;
                fs::create_dir_all(self.root.join(".staging"))?;
                recover_publications(&self.root)?;
                migration_backup::prepare(&self.root)?;
                self.initialize_startup_storage()?;
            }
            if !self.startup_cutover_prepared {
                self.validate_integrity_intent_snapshot()?;
                migration_backup::import_pending_authored_sources(self)?;
                migration_backup::retire_manual_authority(self)?;
                trusted_pages::recover_abandoned_original_copies(&self.root, 16)?;
                self.recover_integrity_exclusions()?;
                self.startup_cutover_prepared = true;
            }
            if !self.startup_reconciled {
                self.recover_source_removals()?;
                self.recover_unregistering_watches()?;
                self.recover_unregistering_repositories()?;
                if !self.reconcile_collection(256)?.complete {
                    return Ok(false);
                }
                self.startup_reconciled = true;
            }
            let receipt = self.root.join(".runtime/controlled-exit");
            let orderly = validate_real_collection_ancestors(&self.root, &receipt).is_ok()
                && fs::symlink_metadata(&receipt).is_ok_and(|m| m.file_type().is_file())
                && read_bounded_text(&receipt, 128)
                    .is_ok_and(|value| value == CONTROLLED_EXIT_RECEIPT);
            if !self.startup_urls_recovered {
                if self.startup_external_prepared {
                    match self.recover_interrupted_url_step(orderly) {
                        Ok(false) => return Ok(false),
                        Ok(true) => (),
                        Err(error) => {
                            self.startup_url_directory = None;
                            self.startup_url_identity = None;
                            self.startup_url_index = None;
                            self.startup_url_after.clear();
                            self.startup_url_discovered = false;
                            return Err(error);
                        }
                    }
                } else {
                    self.recover_interrupted_url_acquisitions(orderly)?;
                }
                self.startup_urls_recovered = true;
            }
            if self.startup_external_prepared {
                use std::os::unix::fs::MetadataExt;
                let path = self.root.join("sources");
                let metadata = fs::symlink_metadata(&path)?;
                if !metadata.file_type().is_dir() {
                    return Err(GardenError::Recovery(
                        "Source recovery directory is not a real directory.".into(),
                    ));
                }
                let identity = (
                    metadata.dev(),
                    metadata.ino(),
                    metadata.mtime(),
                    metadata.mtime_nsec(),
                );
                if let Some(expected) = self.startup_jobs_identity {
                    if expected != identity {
                        return Err(GardenError::Recovery(
                            "Source directory changed during job recovery.".into(),
                        ));
                    }
                } else {
                    self.startup_jobs_identity = Some(identity);
                    self.startup_jobs = Some(fs::read_dir(&path)?);
                }
                if let Some(entry) = self.startup_jobs.as_mut().unwrap().next() {
                    let result = entry
                        .map_err(GardenError::from)
                        .and_then(|entry| self.recover_interrupted_job_entry(&entry, orderly));
                    if let Err(error) = result {
                        self.startup_jobs = None;
                        self.startup_jobs_identity = None;
                        return Err(error);
                    }
                    return Ok(false);
                }
                self.startup_jobs = None;
            } else {
                self.recover_interrupted_jobs(orderly)?;
            }
            if orderly {
                match fs::remove_file(&receipt) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e.into()),
                };
                sync_directory(receipt.parent().unwrap())?;
            }
            if self.startup_external_prepared {
                self.startup_ready_for_finish = true;
                return Ok(false);
            }
            migration_backup::finish_pre_recovery(&self.root)?;
            Ok(true)
        })();
        let complete = match outcome {
            Ok(complete) => complete,
            Err(error) => {
                self.defer_integrity_recovery(&error);
                return Err(error);
            }
        };
        if !complete {
            return Ok(false);
        }
        self.startup_recovery_pending = false;
        self.collection_diagnostics
            .retain(|item| item.kind != "integrity_recovery_blocked");
        Ok(true)
    }

    pub fn import_source(
        &mut self,
        path: impl AsRef<Path>,
        method: AcquisitionMethod,
    ) -> Result<SourcePage> {
        self.require_integrity_recovered()?;
        self.recover_source_removals()?;
        let path = path.as_ref();
        let readd = self.origin_is_suppressed(path);
        let page = self.import_source_with_acquisition(path, method, None, None)?;
        if method != AcquisitionMethod::Watch {
            if readd {
                self.set_source_generation(&page.info.source_id, &Uuid::new_v4().to_string())?;
            }
            self.clear_origin_suppression(path)?;
        }
        Ok(page)
    }

    /// Imports files from an owner-supplied directory through the ordinary source pipeline.
    /// Repository members are read as bytes and are never executed.
    pub fn import_repository(
        &mut self,
        supplied_path: impl AsRef<Path>,
    ) -> Result<RepositoryImportResult> {
        self.require_integrity_recovered()?;
        self.recover_source_removals()?;
        self.recover_registration_removals()?;
        let root = fs::canonicalize(supplied_path)?;
        if !root.is_dir() {
            return Err(GardenError::Invalid("Choose a repository folder.".into()));
        }
        let repository_id = format!(
            "repository-{}",
            hex::encode(Sha256::digest(root.as_os_str().as_encoded_bytes()))
        );
        self.register_repository(&repository_id, &root)?;
        let mut paths = Vec::new();
        let mut exclusions = Vec::new();
        fn collect(
            root: &Path,
            directory: &Path,
            paths: &mut Vec<PathBuf>,
            exclusions: &mut Vec<RepositoryExclusion>,
        ) -> Result<()> {
            let entries = match fs::read_dir(directory) {
                Ok(entries) => entries,
                Err(error)
                    if directory != root
                        && error.kind() == std::io::ErrorKind::PermissionDenied =>
                {
                    let relative_path = repository_path_text(
                        directory
                            .strip_prefix(root)
                            .map_err(|error| GardenError::Invalid(error.to_string()))?,
                    );
                    exclusions.push(RepositoryExclusion {
                        relative_path,
                        reason: "unreadable_member".into(),
                    });
                    return Ok(());
                }
                Err(error) => return Err(error.into()),
            };
            for entry in entries {
                let entry = entry?;
                let path = entry.path();
                let kind = fs::symlink_metadata(&path)?.file_type();
                if kind.is_symlink() {
                    let relative_path = repository_path_text(
                        path.strip_prefix(root)
                            .map_err(|error| GardenError::Invalid(error.to_string()))?,
                    );
                    exclusions.push(RepositoryExclusion {
                        relative_path,
                        reason: "symbolic_link_not_followed".into(),
                    });
                    continue;
                }
                if kind.is_dir() {
                    if entry.file_name() == ".git" {
                        let relative_path = repository_path_text(
                            path.strip_prefix(root)
                                .map_err(|error| GardenError::Invalid(error.to_string()))?,
                        );
                        exclusions.push(RepositoryExclusion {
                            relative_path,
                            reason: "repository_metadata_not_imported".into(),
                        });
                    } else {
                        collect(root, &path, paths, exclusions)?;
                    }
                } else if kind.is_file() {
                    paths.push(path);
                } else {
                    let relative_path = repository_path_text(
                        path.strip_prefix(root)
                            .map_err(|error| GardenError::Invalid(error.to_string()))?,
                    );
                    exclusions.push(RepositoryExclusion {
                        relative_path,
                        reason: "special_files_not_imported".into(),
                    });
                }
            }
            Ok(())
        }
        collect(&root, &root, &mut paths, &mut exclusions)?;
        paths.sort();
        exclusions.sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
        let mut sources = Vec::with_capacity(paths.len());
        for path in paths {
            let relative_path = repository_path_text(
                path.strip_prefix(&root)
                    .map_err(|error| GardenError::Invalid(error.to_string()))?,
            );
            match File::open(&path) {
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                    exclusions.push(RepositoryExclusion {
                        relative_path,
                        reason: "unreadable_member".into(),
                    });
                    continue;
                }
                Err(error) => return Err(error.into()),
            }
            let mut page = self.import_source_with_identity(
                &path,
                AcquisitionMethod::Repository,
                None,
                None,
                Some(format!("repository-file:{repository_id}:{relative_path}")),
                Some(repository_id.clone()),
            )?;
            page.info.repository = Some(RepositorySourceContext {
                repository_id: repository_id.clone(),
                repository_path: repository_path_text(&root),
                relative_path: relative_path.clone(),
            });
            self.write_source_page(&mut page)?;
            self.index_page(&page.info)?;
            sources.push(RepositorySourceSummary {
                source_id: page.info.source_id,
                relative_path,
            });
        }
        exclusions.sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
        Ok(RepositoryImportResult {
            repository_id,
            sources,
            exclusions,
        })
    }

    pub fn import_url(&mut self, input: &str) -> Result<SourcePage> {
        self.require_integrity_recovered()?;
        let url = reqwest::Url::parse(input)
            .map_err(|_| GardenError::Invalid("Enter a valid HTTP or HTTPS URL.".into()))?
            .to_string();
        let mut status = self.read_url_status(&url)?.unwrap_or(UrlAcquisitionStatus {
            url: url.clone(),
            attempts: 0,
            state: "pending".into(),
            retry_at: None,
            last_error: String::new(),
            previous_source_available: self.source_for_origin(&url)?.is_some(),
        });
        status.attempts = status.attempts.saturating_add(1);
        status.state = "processing".into();
        status.retry_at = None;
        self.write_url_status(&status)?;
        let result = self.fetch_and_import_url(&url);
        self.ensure_running()?;
        match result {
            Ok(page) => {
                self.remove_url_status(&url)?;
                Ok(page)
            }
            Err(error) => {
                let msg = error.to_string();
                status.last_error = msg.clone();
                status.previous_source_available |= self.source_for_origin(&url)?.is_some();
                let http_status = msg
                    .split("HTTP ")
                    .nth(1)
                    .and_then(|rest| rest.get(..3))
                    .and_then(|value| value.parse::<u16>().ok());
                let restricted = matches!(http_status, Some(401 | 403));
                let retryable =
                    http_status.is_none_or(|code| matches!(code, 408 | 425 | 429) || code >= 500);
                if restricted {
                    status.state = "restricted".into();
                } else if !retryable || status.attempts >= MAX_URL_ATTEMPTS {
                    status.state = "failed".into();
                } else {
                    status.state = "pending".into();
                    let delay = (5u64
                        .saturating_mul(1u64 << status.attempts.saturating_sub(1).min(10)))
                    .min(3600);
                    status.retry_at = Some(
                        (now_millis()?.min(u128::from(u64::MAX)) as u64)
                            .saturating_add(delay * 1000),
                    );
                }
                self.write_url_status(&status)?;
                Err(GardenError::Invalid(format!(
                    "{msg}{}",
                    if status.state == "pending" {
                        " Retry scheduled automatically; previous material remains available when present."
                    } else if restricted {
                        " Access is restricted; automatic retry stopped."
                    } else if retryable {
                        " Automatic retries exhausted; previous material remains available when present."
                    } else {
                        " Automatic retry stopped because this response is permanent; previous material remains available when present."
                    }
                )))
            }
        }
    }

    fn fetch_and_import_url(&mut self, input: &str) -> Result<SourcePage> {
        let requested = reqwest::Url::parse(input)
            .map_err(|_| GardenError::Invalid("Enter a valid HTTP or HTTPS URL.".into()))?;
        if !matches!(requested.scheme(), "http" | "https")
            || requested.host_str().is_none()
            || !requested.username().is_empty()
            || requested.password().is_some()
        {
            return Err(GardenError::Invalid(
                "Enter a valid HTTP or HTTPS URL.".into(),
            ));
        }
        let requested = requested.to_string();
        let client = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::limited(8))
            .build()
            .map_err(|_| GardenError::Invalid("Could not prepare the URL request.".into()))?;
        let mut response = client
            .get(&requested)
            .header(reqwest::header::ACCEPT, "text/html,application/xhtml+xml,text/plain,application/vnd.openxmlformats-officedocument.*,application/octet-stream;q=0.5,*/*;q=0.1")
            .send()
            .map_err(|_| GardenError::Invalid("The URL could not be retrieved. Check it and retry.".into()))?;
        let status = response.status();
        if !status.is_success() {
            return Err(GardenError::Invalid(format!(
                "URL acquisition returned HTTP {}; no source material was added.",
                status.as_u16()
            )));
        }
        let final_url = response.url().to_string();
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(|value| {
                value
                    .split(';')
                    .next()
                    .unwrap_or(value)
                    .trim()
                    .to_ascii_lowercase()
            });
        let disposition_name = response
            .headers()
            .get(reqwest::header::CONTENT_DISPOSITION)
            .and_then(|value| value.to_str().ok())
            .and_then(content_disposition_filename);
        let (original_name, format) = url_name_and_format(
            &final_url,
            content_type.as_deref(),
            disposition_name.as_deref(),
        );
        let staging = tempfile::tempdir_in(self.root.join(".staging"))?;
        let remote_file = staging.path().join(&original_name);
        let mut output = File::create(&remote_file)?;
        let mut chunk = [0_u8; 64 * 1024];
        loop {
            let read = response.read(&mut chunk).map_err(|_| {
                GardenError::Invalid(
                    "The URL response could not be read completely; no source material was added."
                        .into(),
                )
            })?;
            if read == 0 {
                break;
            }
            output.write_all(&chunk[..read])?;
        }
        output.sync_all()?;
        let mut received_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|e| GardenError::Invalid(e.to_string()))?
            .as_millis();
        if let Some(source_id) = self.source_for_origin(&requested)? {
            if let Some(latest) = self
                .open_source(&source_id)?
                .info
                .acquisitions
                .iter()
                .filter_map(|acquisition| acquisition.received_at.parse::<u128>().ok())
                .max()
            {
                received_at = received_at.max(latest.saturating_add(1));
            }
        }
        let acquisition = Acquisition {
            path: requested.clone(),
            method: AcquisitionMethod::Url,
            registration_id: None,
            path_encoding: None,
            received_at: received_at.to_string(),
            requested_url: Some(requested),
            final_url: Some(final_url),
            http_status: Some(status.as_u16()),
            content_type,
        };
        self.import_source_with_acquisition(
            &remote_file,
            AcquisitionMethod::Url,
            Some(acquisition),
            Some(format),
        )
    }

    fn url_status_path(&self, url: &str) -> PathBuf {
        let digest = Sha256::digest(url.as_bytes());
        self.root
            .join("url-acquisitions")
            .join(format!("{}.json", hex::encode(digest)))
    }

    fn read_url_status(&self, url: &str) -> Result<Option<UrlAcquisitionStatus>> {
        let path = self.url_status_path(url);
        if !path.exists() {
            return Ok(None);
        }
        Ok(Some(serde_json::from_slice(&fs::read(path)?)?))
    }

    fn write_url_status(&self, status: &UrlAcquisitionStatus) -> Result<()> {
        let path = self.url_status_path(&status.url);
        fs::create_dir_all(path.parent().unwrap())?;
        let temp = path.with_extension("tmp");
        let mut file = File::create(&temp)?;
        file.write_all(&serde_json::to_vec_pretty(status)?)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, &path)?;
        sync_directory(path.parent().unwrap())?;
        Ok(())
    }

    fn remove_url_status(&self, url: &str) -> Result<()> {
        let path = self.url_status_path(url);
        if path.exists() {
            fs::remove_file(path)?;
        }
        Ok(())
    }

    pub fn list_url_acquisitions(&self) -> Result<Vec<UrlAcquisitionStatus>> {
        self.require_integrity_recovered()?;
        let dir = self.root.join("url-acquisitions");
        if !dir.exists() {
            return Ok(Vec::new());
        }
        let mut records = fs::read_dir(dir)?
            .filter_map(|entry| match entry {
                Ok(entry) if entry.path().extension().is_some_and(|ext| ext == "json") => {
                    Some(Ok::<PathBuf, GardenError>(entry.path()))
                }
                Ok(_) => None,
                Err(error) => Some(Err(error.into())),
            })
            .map(|path| Ok(serde_json::from_slice(&fs::read(path?)?)?))
            .collect::<Result<Vec<UrlAcquisitionStatus>>>()?;
        records.sort_by(|a, b| a.url.cmp(&b.url));
        Ok(records)
    }

    fn recover_interrupted_url_acquisitions(&self, orderly: bool) -> Result<()> {
        for status in self.list_url_acquisitions()? {
            self.recover_interrupted_url_entry(status, orderly)?;
        }
        Ok(())
    }

    fn recover_interrupted_url_step(&mut self, orderly: bool) -> Result<bool> {
        use std::os::unix::fs::MetadataExt;
        let directory = self.root.join("url-acquisitions");
        if self.startup_url_index.is_none() {
            let metadata = match fs::symlink_metadata(&directory) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(true),
                Err(error) => return Err(error.into()),
                Ok(metadata) if metadata.file_type().is_dir() => metadata,
                Ok(_) => {
                    return Err(GardenError::Recovery(
                        "URL recovery directory is not a real directory.".into(),
                    ))
                }
            };
            let work = tempfile::tempdir()?;
            let index = Connection::open(work.path().join("urls.sqlite"))?;
            index.execute_batch("CREATE TABLE entries (name TEXT PRIMARY KEY)")?;
            self.startup_url_identity = Some((
                metadata.dev(),
                metadata.ino(),
                metadata.mtime(),
                metadata.mtime_nsec(),
            ));
            self.startup_url_directory = Some(fs::read_dir(&directory)?);
            self.startup_url_index = Some((work, index));
        }
        if !self.startup_url_discovered {
            let metadata = fs::symlink_metadata(&directory)?;
            let identity = (
                metadata.dev(),
                metadata.ino(),
                metadata.mtime(),
                metadata.mtime_nsec(),
            );
            if !metadata.file_type().is_dir() || Some(identity) != self.startup_url_identity {
                return Err(GardenError::Recovery(
                    "URL recovery directory changed during discovery.".into(),
                ));
            }
            if let Some(entry) = self.startup_url_directory.as_mut().unwrap().next() {
                let entry = entry?;
                if entry.path().extension().is_some_and(|ext| ext == "json") {
                    let name = entry.file_name().into_string().map_err(|_| {
                        GardenError::Recovery("URL recovery entry has an invalid name.".into())
                    })?;
                    self.startup_url_index
                        .as_ref()
                        .unwrap()
                        .1
                        .execute("INSERT INTO entries(name) VALUES (?1)", [&name])?;
                }
                return Ok(false);
            }
            self.startup_url_directory = None;
            self.startup_url_discovered = true;
            return Ok(false);
        }
        let name: Option<String> = self
            .startup_url_index
            .as_ref()
            .unwrap()
            .1
            .query_row(
                "SELECT name FROM entries WHERE name > ?1 ORDER BY name LIMIT 1",
                [&self.startup_url_after],
                |row| row.get(0),
            )
            .optional()?;
        let Some(name) = name else {
            self.startup_url_index = None;
            return Ok(true);
        };
        let path = directory.join(&name);
        let metadata = fs::symlink_metadata(&path)?;
        if !metadata.file_type().is_file() || metadata.len() > MAX_PAGE_BYTES {
            return Err(GardenError::Recovery(
                "URL recovery entry is not a bounded regular file.".into(),
            ));
        }
        let status: UrlAcquisitionStatus =
            serde_json::from_slice(&migration_backup::read_bounded_nofollow(
                &self.root,
                &PathBuf::from("url-acquisitions").join(&name),
                MAX_PAGE_BYTES,
            )?)?;
        if self.url_status_path(&status.url) != path {
            return Err(GardenError::Recovery(
                "URL recovery identity does not match its filename.".into(),
            ));
        }
        self.recover_interrupted_url_entry(status, orderly)?;
        self.startup_url_after = name;
        Ok(false)
    }

    fn recover_interrupted_url_entry(
        &self,
        mut status: UrlAcquisitionStatus,
        orderly: bool,
    ) -> Result<()> {
        if status.state == "processing" {
            if orderly {
                status.attempts = status.attempts.saturating_sub(1);
                status.state = "pending".into();
                status.retry_at = Some(0);
                status.last_error = "Retrieval paused on Quit; automatic retry is queued.".into();
            } else if status.attempts >= MAX_URL_ATTEMPTS {
                status.state = "failed".into();
                status.retry_at = None;
                status.last_error = "The application restarted during the final permitted retrieval attempt; the retry budget is exhausted.".into();
            } else {
                status.state = "pending".into();
                status.retry_at = Some(0);
                status.last_error =
                    "The application restarted during retrieval; retry is queued.".into();
            }
            self.write_url_status(&status)?;
        }
        Ok(())
    }

    pub fn resume_due_url_acquisitions(&mut self) -> Result<()> {
        self.require_integrity_recovered()?;
        let now = now_millis()?.min(u128::from(u64::MAX)) as u64;
        self.resume_due_url_acquisitions_at(now)
    }

    pub fn resume_due_url_acquisitions_at(&mut self, now: u64) -> Result<()> {
        self.require_integrity_recovered()?;
        let due = self
            .list_url_acquisitions()?
            .into_iter()
            .filter(|item| item.state == "pending" && item.retry_at.is_some_and(|at| at <= now))
            .map(|item| item.url)
            .collect::<Vec<_>>();
        for url in due {
            let _ = self.import_url(&url);
        }
        Ok(())
    }

    fn import_source_with_acquisition(
        &mut self,
        path: impl AsRef<Path>,
        method: AcquisitionMethod,
        acquisition_override: Option<Acquisition>,
        format_override: Option<String>,
    ) -> Result<SourcePage> {
        self.import_source_with_identity(
            path,
            method,
            acquisition_override,
            format_override,
            None,
            None,
        )
    }

    fn import_source_with_identity(
        &mut self,
        path: impl AsRef<Path>,
        method: AcquisitionMethod,
        acquisition_override: Option<Acquisition>,
        format_override: Option<String>,
        source_identity_scope: Option<String>,
        registration_id: Option<String>,
    ) -> Result<SourcePage> {
        self.recover_pending_publications()?;
        let supplied_path = if path.as_ref().is_absolute() {
            path.as_ref().to_path_buf()
        } else {
            std::env::current_dir()?.join(path)
        };
        let path = fs::canonicalize(&supplied_path)?;
        if !fs::metadata(&path)?.is_file() {
            return Err(GardenError::Invalid(
                "Choose a regular file, rather than a directory or device.".into(),
            ));
        }
        let mut input = File::open(&path)?;
        let original_name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let extension = path.extension().and_then(|s| s.to_str()).unwrap_or("");
        let format = format_override.unwrap_or_else(|| extension.to_lowercase());
        let audio_format = is_timed_media_format(&format);
        let asset = if extension.len() <= 16
            && !extension.is_empty()
            && extension.chars().all(|c| c.is_ascii_alphanumeric())
        {
            format!("original.{extension}")
        } else {
            "original".into()
        };
        let staging = tempfile::tempdir_in(self.root.join(".staging"))?;
        let mut output = File::create(staging.path().join(&asset))?;
        let mut hasher = Sha256::new();
        let mut text_bytes = Vec::new();
        let mut count = 0_u64;
        let mut chunk = [0_u8; 64 * 1024];
        loop {
            let read = input.read(&mut chunk)?;
            if read == 0 {
                break;
            }
            output.write_all(&chunk[..read])?;
            hasher.update(&chunk[..read]);
            count += read as u64;
            if count <= MAX_TEXT_BYTES as u64 {
                text_bytes.extend_from_slice(&chunk[..read]);
            }
        }
        output.sync_all()?;
        let digest = hex::encode(hasher.finalize());
        // A format label changes extraction coverage and the retained asset name.
        // Keep exact-byte imports together only when that label also agrees.
        let received_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|e| GardenError::Invalid(e.to_string()))?
            .as_millis()
            .to_string();
        let acquisition = acquisition_override.unwrap_or_else(|| Acquisition {
            path: if method == AcquisitionMethod::Repository {
                repository_path_text(&supplied_path)
            } else {
                supplied_path.to_string_lossy().into_owned()
            },
            method,
            registration_id,
            path_encoding: (method == AcquisitionMethod::Repository)
                .then_some(AcquisitionPathEncoding::PercentEncoded),
            received_at,
            requested_url: None,
            final_url: None,
            http_status: None,
            content_type: None,
        });
        let path_key = acquisition.path.clone();
        let mut identity = Sha256::new();
        identity.update(format.as_bytes());
        identity.update([0]);
        identity.update(digest.as_bytes());
        let content_source_id = format!("source-{}", hex::encode(identity.finalize()));
        let source_origin = acquisition_origin(&acquisition)?;
        let source_owner = AcquisitionOwner {
            origin: source_origin.clone(),
            method: acquisition.method,
            registration_id: acquisition.registration_id.clone(),
        };
        let existing_origin = self.source_for_origin(source_origin.clone())?;
        let source_id = if method == AcquisitionMethod::Url {
            existing_origin.unwrap_or_else(|| {
                let identity = format!("url-origin:{path_key}");
                format!(
                    "source-{}",
                    hex::encode(Sha256::digest(identity.as_bytes()))
                )
            })
        } else if let Some(scope) = source_identity_scope {
            let identity = format!("repository-source:{format}:{scope}");
            format!(
                "source-{}",
                hex::encode(Sha256::digest(identity.as_bytes()))
            )
        } else {
            existing_origin
                .or(self.source_for_version(&digest, &format)?)
                .unwrap_or(content_source_id)
        };
        let destination = self.source_dir(&source_id)?;
        if destination.exists() {
            let mut existing = self.open_source(&source_id)?;
            let (inspected_audio, inspected_media) =
                self.inspect_timed_media(audio_format, &staging.path().join(&asset));
            self.ensure_running()?;
            let acquisition_exists = existing.info.acquisitions.iter().any(|old| {
                old.path == acquisition.path
                    && old.method == acquisition.method
                    && old.registration_id == acquisition.registration_id
                    && old.path_encoding == acquisition.path_encoding
                    && old.requested_url == acquisition.requested_url
                    && old.final_url == acquisition.final_url
            });
            if existing
                .info
                .versions_seen
                .iter()
                .any(|version| version.source_version_id == digest)
            {
                let mut ownership_changed = false;
                for version in &mut existing.info.versions_seen {
                    if version.source_version_id == digest {
                        if !version.acquisition_owners.contains(&source_owner) {
                            version.acquisition_owners.push(source_owner.clone());
                            version.withdrawn = false;
                            ownership_changed = true;
                        }
                    } else {
                        let previous = version.acquisition_owners.len();
                        version
                            .acquisition_owners
                            .retain(|owner| owner != &source_owner);
                        ownership_changed |= previous != version.acquisition_owners.len();
                    }
                }
                if ownership_changed {
                    let has_owner = |id: &str| {
                        existing.info.versions_seen.iter().any(|version| {
                            version.source_version_id == id
                                && !version.acquisition_owners.is_empty()
                        })
                    };
                    let unsupported_current = existing
                        .info
                        .current_version_id
                        .as_deref()
                        .is_some_and(|id| !has_owner(id));
                    let unsupported_pending = existing
                        .info
                        .pending_version_id
                        .as_deref()
                        .is_some_and(|id| !has_owner(id));
                    if unsupported_current || unsupported_pending {
                        self.reconcile_reacquired_version(&source_id, &source_owner, &digest)?;
                    } else {
                        self.write_source_page(&mut existing)?;
                    }
                }
                if !acquisition_exists {
                    write_acquisition(&destination, &acquisition)?;
                }
                self.index_acquisition(&acquisition, &source_id)?;
                return self.open_source(&source_id);
            }
            let version = source_version(
                &digest,
                count,
                &original_name,
                &asset,
                &format,
                &acquisition.received_at,
                "pending",
                Some(&source_owner),
            );
            for previous in &mut existing.info.versions_seen {
                previous
                    .acquisition_owners
                    .retain(|owner| owner != &source_owner);
            }
            let previous_original = destination.join(&existing.info.asset);
            if let Some(previous) = existing
                .info
                .versions_seen
                .iter()
                .find(|previous| previous.source_version_id == existing.info.sha256)
            {
                let previous_path = self.version_original_path(&source_id, previous)?;
                if previous_original.exists() && !previous_path.exists() {
                    write_atomic_from_file(&previous_path, &previous_original)?;
                }
            }
            let version_path = self.version_original_path(&source_id, &version)?;
            write_atomic_from_file(&version_path, &staging.path().join(&asset))?;
            existing.info.versions_seen.push(version);
            existing.info.pending_version_id = Some(digest.clone());
            existing.info.update_status = Some("pending".into());
            if existing.info.current_version_id.is_none() {
                existing.info.semantic_state = "pending".into();
            }
            if !acquisition_exists {
                write_acquisition(&destination, &acquisition)?;
            }
            self.index_acquisition(&acquisition, &source_id)?;
            let (extraction, extraction_detail, extraction_coverage) = if audio_format {
                if let Some(media) = inspected_media.as_ref() {
                    (
                        ExtractionState::PartialText,
                        video_extraction_detail(media, true),
                        Some(video_coverage(media)),
                    )
                } else if let Some(audio) = inspected_audio.as_ref() {
                    (
                        ExtractionState::PartialText,
                        "The changed audio original is retained as a new source version. Its transcript is reset and queued for bounded processing; the previous version's transcript is not evidence for this recording.".into(),
                        Some(vec![CoveragePart {
                            scope: CoverageScope::AudioRecording,
                            status: CoverageStatus::Partial,
                            source_location: Some("timeline".into()),
                            detail: format!("The new recording is {} ms long. No transcript from a different source version is reused.", audio.duration_ms),
                        }]),
                    )
                } else {
                    (
                        ExtractionState::Unsupported,
                        "The changed audio original is retained, but the installed local media decoder could not inspect it.".into(),
                        Some(vec![CoveragePart {
                            scope: CoverageScope::AudioRecording,
                            status: CoverageStatus::Failed,
                            source_location: Some("audio decoder".into()),
                            detail: "The changed source version could not be inspected for duration or audio segments.".into(),
                        }]),
                    )
                }
            } else if method == AcquisitionMethod::Url && format == "html" {
                match crate::web::project(
                    &text_bytes,
                    acquisition.final_url.as_deref().unwrap_or(""),
                ) {
                    Ok(web) if web.semantic_text.trim().is_empty() => (
                        ExtractionState::PartialText,
                        format!(
                            "{} No extractable text was found; the original is retained.",
                            web.detail
                        ),
                        None,
                    ),
                    Ok(web) if count > MAX_TEXT_BYTES as u64 => {
                        (ExtractionState::PartialText, web.detail, None)
                    }
                    Ok(web) => (ExtractionState::StructuredText, web.detail, None),
                    Err(detail) => (ExtractionState::InvalidUtf8, detail, None),
                }
            } else if crate::extraction::is_structured_source(&staging.path().join(&asset), &format)
            {
                existing.info.semantic_error = None;
                existing.info.semantic_retry_at = None;
                existing.info.provider_availability = None;
                self.write_source_page(&mut existing)?;
                match self.extract_while_running(
                    &staging.path().join(&asset),
                    &format,
                    path.file_stem()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .as_ref(),
                )? {
                    Ok(projection) => (
                        if projection.partial {
                            ExtractionState::PartialText
                        } else {
                            ExtractionState::StructuredText
                        },
                        projection.detail,
                        Some(projection.coverage),
                    ),
                    Err(detail) => {
                        existing.info.update_status = Some("pending".into());
                        existing.info.semantic_error = Some(format!(
                            "The changed Office version was retained, but extraction failed: {detail}"
                        ));
                        self.write_source_page(&mut existing)?;
                        self.index_page(&existing.info)?;
                        return self.open_source(&source_id);
                    }
                }
            } else {
                let (extraction, detail, _) = classify_source(&format, count, text_bytes);
                (extraction, detail.to_owned(), None)
            };
            if !matches!(
                extraction,
                ExtractionState::TextPreserved
                    | ExtractionState::StructuredText
                    | ExtractionState::PartialText
            ) {
                existing.info.update_status = Some("incomplete".into());
                existing.info.semantic_error = Some(format!(
                    "The changed source version was retained, but {} prevented a complete replacement.",
                    extraction_detail
                ));
                self.write_source_page(&mut existing)?;
                self.index_page(&existing.info)?;
                return self.open_source(&source_id);
            }
            existing.info.extraction_version_id = Some(digest.clone());
            existing.info.extraction = extraction;
            existing.info.extraction_detail = extraction_detail;
            existing.info.extraction_coverage = extraction_coverage;
            if let Some(audio) = inspected_audio {
                let candidate_audio = audio_processing_info(audio, &digest, inspected_media);
                if existing.info.current_version_id.is_some() {
                    existing.info.pending_audio_processing = Some(candidate_audio);
                } else {
                    existing.info.audio_processing = Some(candidate_audio);
                }
            } else if existing
                .info
                .pending_audio_processing
                .as_ref()
                .is_some_and(|audio| audio.source_version_id.as_deref() != Some(&digest))
            {
                existing.info.pending_audio_processing = None;
            }
            existing.info.semantic_error = None;
            existing.info.semantic_retry_at = None;
            existing.info.provider_availability = None;
            self.write_source_page(&mut existing)?;
            self.index_page(&existing.info)?;
            self.recent_revision = Some(source_id.clone());
            return self.open_source(&source_id);
        }
        let web_result = if method == AcquisitionMethod::Url && format == "html" {
            let mut projection_bytes = text_bytes.clone();
            if count > MAX_TEXT_BYTES as u64 {
                if let Err(error) = std::str::from_utf8(&projection_bytes) {
                    if error.error_len().is_none() {
                        projection_bytes.truncate(error.valid_up_to());
                    }
                }
            }
            Some(crate::web::project(
                &projection_bytes,
                acquisition.final_url.as_deref().unwrap_or(""),
            ))
        } else {
            None
        };
        let web_projection = web_result.as_ref().and_then(|result| result.as_ref().ok());
        let (inspected_audio, inspected_media) =
            self.inspect_timed_media(audio_format, &staging.path().join(&asset));
        self.ensure_running()?;
        let page_id = format!("page-{}", Uuid::new_v4());
        let mut initial_structured_published = false;
        let (extraction, extraction_detail, text, office_projection, extraction_coverage) =
            if let (Some(media), true) = (inspected_media.as_ref(), audio_format) {
                (
                    ExtractionState::PartialText,
                    video_extraction_detail(media, false),
                    String::new(),
                    None,
                    Some(video_coverage(media)),
                )
            } else if audio_format && inspected_audio.is_some() {
                (ExtractionState::PartialText,
                 "The exact audio original is retained. Pinned local Whisper transcription is queued in resumable segments; silence, overlap, speaker identity, and uncertain wording require review against playback.".into(),
                String::new(), None, Some(vec![CoveragePart { scope: CoverageScope::AudioRecording, status: CoverageStatus::Partial, source_location: Some("timeline".into()), detail: "Automatic transcription is not complete or word-for-word verified; no diarization, silence detection, noise classification, or overlap attribution is available.".into() }]))
            } else if audio_format && is_video_format(&format) {
                (ExtractionState::Unsupported,
                 "The exact video original is retained, but its container could not be inspected by the installed local media decoder.".into(),
                 String::new(), None, Some(vec![
                    CoveragePart { scope: CoverageScope::VideoFrames, status: CoverageStatus::Failed, source_location: Some("video container".into()), detail: "The container could not be inspected with this native decoder.".into() },
                    CoveragePart { scope: CoverageScope::AudioRecording, status: CoverageStatus::Failed, source_location: Some("video container".into()), detail: "The container could not be inspected with this native decoder.".into() },
                 ]))
            } else if audio_format {
                (ExtractionState::Unsupported,
                 "The exact audio original is retained, but this audio codec could not be inspected by the installed local media decoder.".into(),
                 String::new(), None, Some(vec![CoveragePart { scope: CoverageScope::AudioRecording, status: CoverageStatus::Failed, source_location: Some("audio decoder".into()), detail: "The original format could not be inspected with this native decoder.".into() }]))
            } else if let Some(Err(_)) = &web_result {
                (ExtractionState::InvalidUtf8, "The downloaded HTML is not valid UTF-8. The exact original is retained without lossy extraction.".into(), String::new(), None, None)
            } else if let Some(web) = web_projection {
                if web.semantic_text.trim().is_empty() {
                    (
                        ExtractionState::PartialText,
                        format!(
                            "{} No extractable text was found; the original is retained.",
                            web.detail
                        ),
                        String::new(),
                        None,
                        None,
                    )
                } else if count > MAX_TEXT_BYTES as u64 {
                    (
                        ExtractionState::PartialText,
                        format!(
                            "{} Only the first 2 MiB of the response was projected; the complete original is retained.",
                            web.detail
                        ),
                        web.semantic_text.clone(),
                        None,
                        None,
                    )
                } else {
                    (
                        ExtractionState::StructuredText,
                        web.detail.clone(),
                        web.semantic_text.clone(),
                        None,
                        None,
                    )
                }
            } else if method == AcquisitionMethod::Url
                && acquisition.content_type.as_deref() == Some("text/plain")
                && count <= MAX_TEXT_BYTES as u64
            {
                match String::from_utf8(text_bytes.clone()) {
                Err(_) => (ExtractionState::InvalidUtf8, "The source is not valid UTF-8. The original is retained without lossy decoding.".into(), String::new(), None, None),
                Ok(text) if text.trim_start_matches('\u{feff}').trim().is_empty() => (ExtractionState::Empty, "The response contains no extractable text. The original is retained.".into(), String::new(), None, None),
                Ok(text) => (ExtractionState::TextPreserved, "The complete UTF-8 response text is preserved; the original remains available.".into(), text.trim_start_matches('\u{feff}').to_owned(), None, None),
            }
            } else if crate::extraction::is_structured_source(&staging.path().join(&asset), &format)
            {
                let pending = SourceInfo {
                    owner_metadata: Default::default(),
                    schema: 1,
                    source_id: source_id.clone(),
                    page_id: page_id.clone(),
                    title: path
                        .file_stem()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned(),
                    original_name: original_name.clone(),
                    asset: asset.clone(),
                    sha256: digest.clone(),
                    bytes: count,
                    format: format.clone(),
                    repository: None,
                    extraction: ExtractionState::PartialText,
                    extraction_detail: "The retained original is awaiting extraction.".into(),
                    extraction_version_id: None,
                    extraction_coverage: None,
                    line_count: 0,
                    acquisitions: vec![acquisition.clone()],
                    current_version_id: None,
                    pending_version_id: Some(digest.clone()),
                    versions_seen: vec![source_version(
                        &digest,
                        count,
                        &original_name,
                        &asset,
                        &format,
                        &acquisition.received_at,
                        "pending",
                        Some(&source_owner),
                    )],
                    update_status: Some("pending".into()),
                    ordering_uncertain: false,
                    semantic_state: "pending".into(),
                    semantic_error: None,
                    semantic_attempts: 0,
                    semantic_claim: None,
                    semantic_retry_at: None,
                    provider_availability: None,
                    knowledge_pages: Vec::new(),
                    semantic_decisions: Vec::new(),
                    audio_processing: None,
                    pending_audio_processing: None,
                    visual_jobs: Vec::new(),
                };
                let body = source_body(&pending, "", None);
                let markdown = serialize_page(&pending, &body)?;
                let mut page_file = File::create(staging.path().join("index.md"))?;
                page_file.write_all(markdown.as_bytes())?;
                page_file.sync_all()?;
                sync_directory(staging.path())?;
                if trusted_pages::active(&self.root)? {
                    trusted_pages::write_bundle_seed(staging.path(), markdown.as_bytes())?;
                }
                fs::rename(staging.path(), &destination)?;
                sync_directory(&self.root.join("sources"))?;
                self.index_acquisition(&acquisition, &source_id)?;
                self.index_version(&source_id, &digest, &format)?;
                self.index_page(&pending)?;
                initial_structured_published = true;
                let retained = destination.join(&asset);
                let verified_snapshot =
                    match self.verified_asset_snapshot(&retained, &digest, &format) {
                        Ok(snapshot) => snapshot,
                        Err(error) => {
                            self.record_original_integrity_failure(&source_id, &digest, &error)?;
                            return Err(error);
                        }
                    };
                let extraction_result = self.extract_while_running(
                    verified_snapshot.path(),
                    &format,
                    path.file_stem()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .as_ref(),
                )?;
                if let Err(error) = self.verified_asset_snapshot(&retained, &digest, &format) {
                    self.record_original_integrity_failure(&source_id, &digest, &error)?;
                    return Err(error);
                }
                match extraction_result {
                    Ok(projection) => {
                        let extraction = if projection.partial {
                            ExtractionState::PartialText
                        } else {
                            ExtractionState::StructuredText
                        };
                        (
                            extraction,
                            projection.detail.clone(),
                            projection.semantic_text.clone(),
                            Some(projection.clone()),
                            Some(projection.coverage.clone()),
                        )
                    }
                    Err(detail) => {
                        let scope = if crate::photo::is_photo(&format) {
                            CoverageScope::ImagePixels
                        } else if crate::conversation::is_conversation(&format) {
                            CoverageScope::ConversationMessages
                        } else if format == "pdf" {
                            CoverageScope::PdfPages
                        } else if format == "xlsx" {
                            CoverageScope::SpreadsheetCells
                        } else if format == "docx" {
                            CoverageScope::MainDocument
                        } else {
                            CoverageScope::SlideText
                        };
                        (
                            if format == "xlsx"
                                && crate::office::detect_xlsx_container(&destination.join(&asset))
                                    == crate::office::OfficeContainer::Encrypted
                            {
                                ExtractionState::Encrypted
                            } else {
                                ExtractionState::InvalidContainer
                            },
                            format!("Source container could not be read. {detail}"),
                            String::new(),
                            None,
                            Some(vec![CoveragePart {
                                scope,
                                status: CoverageStatus::Failed,
                                source_location: Some(
                                    if format == "pdf" {
                                        "PDF document"
                                    } else {
                                        "package"
                                    }
                                    .into(),
                                ),
                                detail,
                            }]),
                        )
                    }
                }
            } else if !is_text_format(&format) {
                (
                    ExtractionState::Unsupported,
                    "This format is not supported by the text importer. The original is retained."
                        .into(),
                    String::new(),
                    None,
                    None,
                )
            } else if count > MAX_TEXT_BYTES as u64 {
                (
                    if count <= MAX_RECONCILIATION_BYTES { ExtractionState::PartialText } else { ExtractionState::TooLarge },
                    if count <= MAX_RECONCILIATION_BYTES { "The complete original is retained. Resumable UTF-8 semantic processing is queued; the readable preview is limited to 2 MiB." } else { "Text exceeds the 32 MiB reconciliation limit. The complete original is retained; semantic coverage is incomplete." }.into(),
                    String::new(),
                    None,
                    None,
                )
            } else {
                match String::from_utf8(text_bytes) {
                Err(_) => (ExtractionState::InvalidUtf8, "The source is not valid UTF-8. The original is retained without lossy decoding.".into(), String::new(), None, None),
                Ok(text) if text.chars().any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t')) =>
                    (ExtractionState::Unsupported, "The source contains binary control characters. The original is retained.".into(), String::new(), None, None),
                Ok(text) if text.trim_start_matches('\u{feff}').trim().is_empty() => (ExtractionState::Empty, "The source contains no extractable text. The original is retained.".into(), String::new(), None, None),
                Ok(text) => (ExtractionState::TextPreserved, "The complete UTF-8 source text is preserved; the original remains available.".into(), text.trim_start_matches('\u{feff}').to_owned(), None, None),
            }
            };
        let line_count = if text.is_empty() {
            0
        } else {
            text.lines().count()
        };
        let mut info = SourceInfo {
            owner_metadata: Default::default(),
            schema: 1,
            source_id,
            page_id,
            title: web_projection
                .as_ref()
                .map(|web| {
                    if web.title.is_empty() {
                        original_name.clone()
                    } else {
                        web.title.clone()
                    }
                })
                .unwrap_or_else(|| {
                    path.file_stem()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned()
                }),
            original_name: original_name.clone(),
            asset: asset.clone(),
            sha256: digest.clone(),
            bytes: count,
            format: format.clone(),
            repository: None,
            extraction,
            extraction_detail,
            extraction_version_id: Some(digest.clone()),
            extraction_coverage,
            line_count,
            acquisitions: vec![acquisition.clone()],
            current_version_id: None,
            pending_version_id: matches!(
                extraction,
                ExtractionState::TextPreserved
                    | ExtractionState::StructuredText
                    | ExtractionState::PartialText
            )
            .then(|| digest.clone()),
            versions_seen: vec![source_version(
                &digest,
                count,
                &original_name,
                &asset,
                &format,
                &acquisition.received_at,
                if matches!(
                    extraction,
                    ExtractionState::TextPreserved
                        | ExtractionState::StructuredText
                        | ExtractionState::PartialText
                ) {
                    "pending"
                } else {
                    "unavailable"
                },
                Some(&source_owner),
            )],
            update_status: matches!(
                extraction,
                ExtractionState::TextPreserved
                    | ExtractionState::StructuredText
                    | ExtractionState::PartialText
            )
            .then(|| "pending".into()),
            ordering_uncertain: false,
            semantic_state: if matches!(
                extraction,
                ExtractionState::TextPreserved
                    | ExtractionState::StructuredText
                    | ExtractionState::PartialText
            ) {
                "pending".into()
            } else {
                "unavailable".into()
            },
            semantic_error: None,
            semantic_attempts: 0,
            semantic_claim: None,
            semantic_retry_at: None,
            provider_availability: None,
            knowledge_pages: Vec::new(),
            semantic_decisions: Vec::new(),
            audio_processing: inspected_audio
                .map(|audio| audio_processing_info(audio, &digest, inspected_media)),
            pending_audio_processing: None,
            visual_jobs: Vec::new(),
        };
        let mut body = web_projection
            .as_ref()
            .map(|web| web.markdown.replace("ORIGINAL_ASSET", &info.asset))
            .unwrap_or_else(|| source_body(&info, &text, office_projection.as_ref()));
        let mut markdown = serialize_page(&info, &body)?;
        if initial_structured_published {
            let mut pending = read_page(&destination.join("index.md"))?;
            let placeholder = source_body(&pending.info, "", None);
            body = if let Some(suffix) = pending.body.strip_prefix(&placeholder) {
                format!("{body}{suffix}")
            } else {
                format!("{}\n\n{body}", pending.body)
            };
            info.owner_metadata = pending.info.owner_metadata.clone();
            info.title = pending.info.title.clone();
            pending.info = info.clone();
            pending.body = body.clone();
            self.write_source_page(&mut pending)?;
            markdown = serialize_page(&info, &body)?;
        } else {
            let mut page_file = File::create(staging.path().join("index.md"))?;
            page_file.write_all(markdown.as_bytes())?;
            page_file.sync_all()?;
            sync_directory(staging.path())?;
            if trusted_pages::active(&self.root)? {
                trusted_pages::write_bundle_seed(staging.path(), markdown.as_bytes())?;
            }
            fs::rename(staging.path(), &destination)?;
            sync_directory(&self.root.join("sources"))?;
        }
        let page = SourcePage {
            disk_markdown: markdown.clone(),
            info,
            markdown,
            body,
            knowledge_pages: Vec::new(),
        };
        let fresh = !initial_structured_published
            && is_text_format(&page.info.format)
            && !self.index.query_row(
                "SELECT EXISTS(SELECT 1 FROM sources WHERE source_id=?1) OR EXISTS(SELECT 1 FROM source_versions WHERE source_id=?1)",
                [&page.info.source_id], |row| row.get::<_,bool>(0))?;
        if fresh {
            self.index_fresh_source(&page.info)?;
        } else {
            self.index_acquisition(&page.info.acquisitions[0], &page.info.source_id)?;
            self.index_version(&page.info.source_id, &digest, &page.info.format)?;
            self.index_page(&page.info)?;
        }
        Ok(page)
    }

    // A damaged or mismatched durable source is reported by reconciliation.
    // It must not prevent unrelated sources from being recovered or scheduled.
    fn readable_source_entry(&self, entry: &fs::DirEntry) -> Option<SourcePage> {
        let page = read_page(&entry.path().join("index.md")).ok()?;
        if entry.path() != self.source_dir(&page.info.source_id).ok()? {
            return None;
        }
        self.open_source(&page.info.source_id).ok()
    }

    pub fn open_source(&self, source_id: &str) -> Result<SourcePage> {
        self.require_integrity_recovered()?;
        recover_publications(&self.root)?;
        let mut page = read_page(&self.page_path(source_id)?)?;
        if page.info.source_id != source_id {
            return Err(GardenError::Invalid("Source metadata identity does not match its directory; retained content is preserved.".into()));
        }
        let contexts = self.source_dir(source_id)?.join("acquisitions");
        if contexts.exists() {
            for entry in fs::read_dir(contexts)? {
                let entry = entry?;
                if entry.path().extension().and_then(|v| v.to_str()) != Some("md") {
                    continue;
                }
                let acquisition = read_acquisition_record(&entry.path())?;
                if !page.info.acquisitions.iter().any(|old| {
                    old.path == acquisition.path
                        && old.method == acquisition.method
                        && old.registration_id == acquisition.registration_id
                        && old.path_encoding == acquisition.path_encoding
                        && old.requested_url == acquisition.requested_url
                        && old.final_url == acquisition.final_url
                }) {
                    page.info.acquisitions.push(acquisition);
                }
            }
            page.info
                .acquisitions
                .sort_by(|a, b| a.received_at.cmp(&b.received_at).then(a.path.cmp(&b.path)));
        }
        page.knowledge_pages = page.info.knowledge_pages.clone();
        Ok(page)
    }

    pub fn retained_source_exists(&self, source_id: &str) -> Result<bool> {
        self.require_integrity_recovered()?;
        match fs::metadata(self.page_path(source_id)?) {
            Ok(metadata) => Ok(metadata.is_file()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    pub fn open_knowledge_page(&self, page_id: &str) -> Result<KnowledgePage> {
        self.require_integrity_recovered()?;
        recover_publications(&self.root)?;
        if !valid_knowledge_id(page_id) {
            return Err(GardenError::Invalid(
                "Invalid knowledge page identity.".into(),
            ));
        }
        if trusted_pages::active(&self.root)? {
            if let Some(path) = self.indexed_reader_path(page_id)? {
                let page = read_knowledge_page(&path)?;
                if page.page_id == page_id {
                    return Ok(page);
                }
            }
        }
        let path = self.knowledge_path(page_id)?;
        let page = read_knowledge_page(&path)?;
        if page.page_id != page_id {
            return Err(GardenError::Invalid(
                "Knowledge identity changed during opening.".into(),
            ));
        }
        Ok(page)
    }

    // Only for reading after cutover. The index contains unique identities,
    // and the reader still verifies the trusted record, digest and header.
    // Never use this shortcut to decide where a publication can write.
    fn indexed_reader_path(&self, page_id: &str) -> Result<Option<PathBuf>> {
        if !valid_knowledge_id(page_id) {
            return Ok(None);
        }
        let indexed: bool = self.index.query_row(
            "SELECT EXISTS(SELECT 1 FROM knowledge_pages WHERE page_id=?1)",
            [page_id],
            |row| row.get(0),
        )?;
        let relative = Path::new("pages").join(format!("{page_id}.md"));
        Ok(
            (indexed && trusted_pages::has_record(&self.root, &relative))
                .then(|| self.root.join(relative)),
        )
    }

    fn reader_locations(&self, wanted: &HashSet<&str>) -> Result<HashMap<String, Option<PathBuf>>> {
        if wanted.is_empty() || !trusted_pages::active(&self.root)? {
            return self.matching_knowledge_paths(wanted);
        }
        let mut locations = HashMap::new();
        for &id in wanted {
            let Some(path) = self.indexed_reader_path(id)? else {
                return self.matching_knowledge_paths(wanted);
            };
            locations.insert(id.to_owned(), Some(path));
        }
        Ok(locations)
    }

    fn visit_knowledge_candidates(
        &self,
        mut visit: impl FnMut(PathBuf) -> Result<()>,
    ) -> Result<()> {
        if trusted_pages::active(&self.root)? {
            return trusted_pages::visit_knowledge_paths(&self.root, visit);
        }
        let mut directories = vec![self.root.join("pages")];
        while let Some(directory) = directories.pop() {
            if !directory.is_dir() {
                continue;
            }
            for entry in fs::read_dir(directory)? {
                let entry = entry?;
                let kind = entry.file_type()?;
                if kind.is_dir() {
                    directories.push(entry.path());
                } else if kind.is_file() && entry.path().extension().is_some_and(|ext| ext == "md")
                {
                    visit(entry.path())?;
                }
            }
        }
        Ok(())
    }

    fn knowledge_paths(&self) -> Result<Vec<PathBuf>> {
        let mut identities = HashMap::<String, Vec<PathBuf>>::new();
        self.visit_knowledge_candidates(|path| {
            if let Ok(header) = read_knowledge_header(&path) {
                identities.entry(header.page_id).or_default().push(path);
            }
            Ok(())
        })?;
        let mut paths = identities
            .into_values()
            .filter(|paths| paths.len() == 1)
            .flatten()
            .collect::<Vec<_>>();
        paths.sort();
        Ok(paths)
    }

    fn matching_knowledge_paths(
        &self,
        wanted: &HashSet<&str>,
    ) -> Result<HashMap<String, Option<PathBuf>>> {
        let mut paths = HashMap::new();
        if !wanted.is_empty() {
            self.visit_knowledge_candidates(|path| {
                let Ok(header) = read_knowledge_header(&path) else {
                    return Ok(());
                };
                if wanted.contains(header.page_id.as_str()) {
                    paths
                        .entry(header.page_id)
                        .and_modify(|existing| *existing = None)
                        .or_insert(Some(path));
                }
                Ok(())
            })?;
        }
        Ok(paths)
    }

    fn publication_paths(
        &self,
        ids: impl Iterator<Item = String>,
    ) -> Result<HashMap<String, PathBuf>> {
        let ids = ids.collect::<Vec<_>>();
        let mut paths = self.matching_knowledge_paths(&ids.iter().map(String::as_str).collect())?;
        ids.into_iter().map(|id| {
            let path = match paths.remove(&id) {
                Some(Some(path)) => path,
                Some(None) => return Err(GardenError::Invalid(format!(
                    "Knowledge identity {id} is ambiguous; original files remain preserved."
                ))),
                None => {
                    let canonical = self.root.join("pages").join(format!("{id}.md"));
                    if canonical.try_exists()? {
                        return Err(GardenError::Invalid(format!(
                            "Knowledge identity {id} is malformed or ambiguous; original files remain preserved."
                        )));
                    }
                    canonical
                }
            };
            Ok((id, path))
        }).collect()
    }

    fn knowledge_path(&self, page_id: &str) -> Result<PathBuf> {
        // Reuse the same ambiguity and malformed-file checks as a batch,
        // including moved pages, without a second scan for missing IDs.
        self.publication_paths(std::iter::once(page_id.to_owned()))?
            .remove(page_id)
            .ok_or_else(|| GardenError::Invalid("Missing knowledge path.".into()))
    }

    /// Cheap freshness check; reads one index row rather than restarting traversal.
    pub fn path_graph_revision(&self) -> Result<String> {
        self.require_integrity_recovered()?;
        Ok(self.index.query_row(
            "SELECT revision FROM relationship_graph_meta WHERE singleton=1",
            [],
            |row| row.get(0),
        )?)
    }

    pub fn explore_paths(&mut self, request: PathExploreRequest) -> Result<PathExploreResponse> {
        self.recover_integrity_exclusions()?;
        if request.max_hops == 0 {
            return Err(GardenError::Invalid(
                "Choose a path depth of at least one relationship.".into(),
            ));
        }
        if !(1..=PAGE_SIZE).contains(&request.page_size) {
            return Err(GardenError::Invalid(format!(
                "Path result pages must contain 1 to {PAGE_SIZE} results."
            )));
        }
        if !(1..=MAX_PATH_WORK_BUDGET).contains(&request.relationship_work_budget) {
            return Err(GardenError::Invalid(format!(
                "Relationship work budget must be between 1 and {MAX_PATH_WORK_BUDGET}."
            )));
        }
        let max_hops = i64::try_from(request.max_hops).map_err(|_| {
            GardenError::Invalid("Path depth is outside the supported range.".into())
        })?;
        let now = i64::try_from(now_millis()?).map_err(|_| {
            GardenError::Invalid("Path query clock is outside the supported range.".into())
        })?;
        let graph_revision: String = self.index.query_row(
            "SELECT revision FROM relationship_graph_meta WHERE singleton=1",
            [],
            |row| row.get(0),
        )?;
        let expiration_cutoff = now.saturating_sub(PATH_QUERY_IDLE_TTL_MS);
        prune_expired_path_state(&self.index, expiration_cutoff)?;
        let query_id = if let Some(encoded) = request.continuation.as_deref() {
            let query_id = parse_opaque_path_token(encoded, PATH_CURSOR_PREFIX)?;
            let state = self
                .index
                .query_row(
                    "SELECT graph_revision, start_page_id, max_hops, updated_at FROM path_exploration_queries WHERE query_id=?1",
                    [&query_id],
                    |row| Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, i64>(3)?,
                    )),
                )
                .optional()?
                .ok_or_else(|| {
                    GardenError::Invalid("Path exploration cursor expired or is invalid; restart the search.".into())
                })?;
            if state.3 < expiration_cutoff {
                return Err(GardenError::Invalid(
                    "Path exploration cursor expired; restart the search.".into(),
                ));
            }
            if state.0 != graph_revision {
                return Err(GardenError::Invalid(
                    "Path exploration cursor is stale because the collection changed.".into(),
                ));
            }
            if state.1 != request.start_page_id || state.2 != max_hops {
                return Err(GardenError::Invalid(
                    "Path exploration cursor does not match this starting page and hop depth."
                        .into(),
                ));
            }
            self.index.execute(
                "UPDATE path_exploration_queries SET updated_at=?1 WHERE query_id=?2",
                params![now, query_id],
            )?;
            query_id
        } else {
            let exists = self.index.query_row(
                "SELECT EXISTS(SELECT 1 FROM knowledge_pages WHERE page_id=?1)",
                [&request.start_page_id],
                |row| row.get::<_, bool>(0),
            )?;
            if !exists {
                return Err(GardenError::Invalid(
                    "The starting knowledge page is unavailable.".into(),
                ));
            }
            let query_id = Uuid::new_v4().to_string();
            self.index.execute(
                "INSERT INTO path_exploration_queries(query_id, graph_revision, start_page_id, max_hops, next_sequence, updated_at)
                 VALUES (?1, ?2, ?3, ?4, 1, ?5)",
                params![query_id, graph_revision, request.start_page_id, max_hops, now],
            )?;
            self.index.execute(
                "INSERT INTO path_query_frontier(query_id, sequence, page_id, depth, last_relationship_id, path_node_id)
                 VALUES (?1, 0, ?2, 0, NULL, NULL)",
                params![query_id, request.start_page_id],
            )?;
            self.index.execute(
                "INSERT INTO path_query_visited(query_id, page_id, path_node_id) VALUES (?1, ?2, NULL)",
                params![query_id, request.start_page_id],
            )?;
            query_id
        };
        let mut paths = Vec::new();
        let mut diagnostics = Vec::new();
        let mut relationships_examined = 0;
        let mut work_units = 0;
        while work_units < request.relationship_work_budget && paths.len() < request.page_size {
            let frontier = self
                .index
                .query_row(
                    "SELECT sequence, page_id, depth, last_relationship_id, path_node_id
                     FROM path_query_frontier WHERE query_id=?1 ORDER BY sequence LIMIT 1",
                    [&query_id],
                    |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, i64>(2)?,
                            row.get::<_, Option<String>>(3)?,
                            row.get::<_, Option<String>>(4)?,
                        ))
                    },
                )
                .optional()?;
            let Some((sequence, page_id, depth, last_relationship_id, path_node_id)) = frontier
            else {
                break;
            };
            // Advancing a frontier row, including retiring a dead end, costs work too.
            work_units += 1;
            if depth >= max_hops {
                self.index.execute(
                    "DELETE FROM path_query_frontier WHERE query_id=?1 AND sequence=?2",
                    params![query_id, sequence],
                )?;
                continue;
            }
            let edge = if let Some(last_id) = last_relationship_id.as_deref() {
                self.index
                    .query_row(
                        "SELECT relationship_id, from_page_id, to_page_id, relationship_json
                         FROM (
                             SELECT relationship_id, from_page_id, to_page_id, relationship_json
                             FROM relationship_edges WHERE from_page_id=?1 AND relationship_id>?2
                             UNION ALL
                             SELECT relationship_id, from_page_id, to_page_id, relationship_json
                             FROM relationship_edges WHERE to_page_id=?1 AND relationship_id>?2
                                 AND from_page_id<>?1
                         ) ORDER BY relationship_id LIMIT 1",
                        params![page_id, last_id],
                        path_edge_row,
                    )
                    .optional()?
            } else {
                self.index
                    .query_row(
                        "SELECT relationship_id, from_page_id, to_page_id, relationship_json
                         FROM (
                             SELECT relationship_id, from_page_id, to_page_id, relationship_json
                             FROM relationship_edges WHERE from_page_id=?1
                             UNION ALL
                             SELECT relationship_id, from_page_id, to_page_id, relationship_json
                             FROM relationship_edges WHERE to_page_id=?1 AND from_page_id<>?1
                         ) ORDER BY relationship_id LIMIT 1",
                        [&page_id],
                        path_edge_row,
                    )
                    .optional()?
            };
            let Some((relationship_id, from_page_id, to_page_id, serialized)) = edge else {
                self.index.execute(
                    "DELETE FROM path_query_frontier WHERE query_id=?1 AND sequence=?2",
                    params![query_id, sequence],
                )?;
                continue;
            };
            relationships_examined += 1;
            self.index.execute(
                "UPDATE path_query_frontier SET last_relationship_id=?1 WHERE query_id=?2 AND sequence=?3",
                params![relationship_id, query_id, sequence],
            )?;
            let relationship: RelationshipRecord = serde_json::from_str(&serialized)?;
            let (neighbor_id, direction) = if from_page_id == page_id {
                (to_page_id.clone(), TraversalDirection::WithArrow)
            } else {
                (from_page_id.clone(), TraversalDirection::AgainstArrow)
            };
            let endpoint = self
                .index
                .query_row(
                    "SELECT title, kind FROM knowledge_pages WHERE page_id=?1",
                    [&neighbor_id],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                )
                .optional()?;
            let Some((neighbor_title, neighbor_kind)) = endpoint else {
                diagnostics.push(PathExploreDiagnostic {
                    kind: PathExploreDiagnosticKind::MissingEndpoint,
                    relationship_id,
                    endpoint_page_id: neighbor_id,
                });
                continue;
            };
            let Some(support) = self.latest_relationship_support(&relationship.supports)? else {
                diagnostics.push(PathExploreDiagnostic {
                    kind: PathExploreDiagnosticKind::MissingSupport,
                    relationship_id,
                    endpoint_page_id: neighbor_id,
                });
                continue;
            };
            let Some((original_asset, source_is_current)) = self.path_support_asset(support)?
            else {
                diagnostics.push(PathExploreDiagnostic {
                    kind: PathExploreDiagnosticKind::MissingSupport,
                    relationship_id,
                    endpoint_page_id: neighbor_id,
                });
                continue;
            };
            let inserted = self.index.execute(
                "INSERT OR IGNORE INTO path_query_visited(query_id, page_id, path_node_id) VALUES (?1, ?2, NULL)",
                params![query_id, neighbor_id],
            )?;
            if inserted == 0 {
                continue;
            }
            let step = ExploredPathStep {
                relationship_id,
                from_page_id: from_page_id.clone(),
                from_title: self.path_page_title(&from_page_id)?,
                to_page_id: to_page_id.clone(),
                to_title: self.path_page_title(&to_page_id)?,
                kind: relationship.kind,
                qualifier: relationship.qualifier,
                traversal_direction: direction,
                evidence_quote: support.evidence.quote.clone(),
                evidence_location: {
                    let (basis, lines, bytes, _) =
                        evidence_display_basis(support.evidence.offset_basis);
                    format!(
                        "{basis} · {lines} {}–{} · {bytes} {}–{}{}",
                        support.evidence.line_start,
                        support.evidence.line_end,
                        support.evidence.byte_start,
                        support.evidence.byte_end,
                        support
                            .evidence
                            .source_location
                            .as_deref()
                            .map(|location| format!(" · {location}"))
                            .unwrap_or_default()
                    )
                },
                evidence_origin: support.evidence.origin.clone(),
                evidence_qualifier: support.evidence.qualifier.clone(),
                original_guidance: evidence_display_basis(support.evidence.offset_basis)
                    .3
                    .into(),
                source_id: support.source_id.clone(),
                source_version_id: support.source_version_id.clone(),
                original_asset,
                source_is_current,
            };
            let next_depth = depth + 1;
            let new_node_id = Uuid::new_v4().to_string();
            self.index.execute(
                "INSERT INTO path_query_nodes(query_id, node_id, parent_node_id, page_id, depth, step_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    query_id,
                    new_node_id,
                    path_node_id,
                    neighbor_id,
                    next_depth,
                    serde_json::to_string(&step)?
                ],
            )?;
            let detail_token = Uuid::new_v4().to_string();
            self.index.execute(
                "UPDATE path_query_visited SET path_node_id=?1 WHERE query_id=?2 AND page_id=?3",
                params![new_node_id, query_id, neighbor_id],
            )?;
            self.index.execute(
                "INSERT INTO path_detail_sessions(detail_token, query_id, target_page_id, target_title, current_node_id, cursor_token, complete, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, NULL, 0, ?6)",
                params![detail_token, query_id, neighbor_id, neighbor_title, new_node_id, now],
            )?;
            paths.push(ExploredPath {
                target_page_id: neighbor_id.clone(),
                target_title: neighbor_title,
                target_kind: neighbor_kind,
                detail_token,
                step_count: next_depth as usize,
            });
            if next_depth < max_hops {
                let next_sequence: i64 = self.index.query_row(
                    "SELECT COALESCE(MAX(sequence) + 1, 0) FROM path_query_frontier WHERE query_id=?1",
                    [&query_id],
                    |row| row.get(0),
                )?;
                self.index.execute(
                    "INSERT INTO path_query_frontier(query_id, sequence, page_id, depth, last_relationship_id, path_node_id)
                     VALUES (?1, ?2, ?3, ?4, NULL, ?5)",
                    params![query_id, next_sequence, neighbor_id, next_depth, new_node_id],
                )?;
            }
        }
        let frontier_remaining: bool = self.index.query_row(
            "SELECT EXISTS(SELECT 1 FROM path_query_frontier WHERE query_id=?1)",
            [&query_id],
            |row| row.get(0),
        )?;
        let complete = !frontier_remaining;
        Ok(PathExploreResponse {
            start_page_id: request.start_page_id,
            max_hops: request.max_hops,
            graph_revision,
            paths,
            complete,
            next_cursor: (!complete).then(|| format!("{PATH_CURSOR_PREFIX}{query_id}")),
            relationships_examined,
            diagnostics,
        })
    }

    pub fn explore_path_details(
        &mut self,
        request: PathDetailsRequest,
    ) -> Result<PathDetailsResponse> {
        self.recover_integrity_exclusions()?;
        if !(1..=MAX_PATH_WORK_BUDGET).contains(&request.work_budget) {
            return Err(GardenError::Invalid(format!(
                "Path detail work budget must be between 1 and {MAX_PATH_WORK_BUDGET}."
            )));
        }
        let detail_token = parse_uuid_token(&request.detail_token)?;
        let current_revision: String = self.index.query_row(
            "SELECT revision FROM relationship_graph_meta WHERE singleton=1",
            [],
            |row| row.get(0),
        )?;
        let now = i64::try_from(now_millis()?).map_err(|_| {
            GardenError::Invalid("Path query clock is outside the supported range.".into())
        })?;
        let expiration_cutoff = now.saturating_sub(PATH_QUERY_IDLE_TTL_MS);
        prune_expired_path_state(&self.index, expiration_cutoff)?;
        let session = self
            .index
            .query_row(
                "SELECT s.query_id, s.target_page_id, s.target_title, s.current_node_id,
                        s.cursor_token, s.complete, q.graph_revision, q.updated_at
                 FROM path_detail_sessions s
                 JOIN path_exploration_queries q USING(query_id)
                 WHERE s.detail_token=?1",
                [&detail_token],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, Option<String>>(4)?,
                        row.get::<_, bool>(5)?,
                        row.get::<_, String>(6)?,
                        row.get::<_, i64>(7)?,
                    ))
                },
            )
            .optional()?
            .ok_or_else(|| {
                GardenError::Invalid(
                    "Selected path detail expired or is invalid; select the stop again.".into(),
                )
            })?;
        if session.7 < expiration_cutoff {
            return Err(GardenError::Invalid(
                "Selected path detail expired; restart the search.".into(),
            ));
        }
        if session.6 != current_revision {
            return Err(GardenError::Invalid(
                "Selected path detail is stale because the collection changed.".into(),
            ));
        }
        if session.5 {
            return Ok(PathDetailsResponse {
                target_page_id: session.1,
                target_title: session.2,
                steps: Vec::new(),
                complete: true,
                next_cursor: None,
                work_units: 0,
            });
        }
        let current_node = if let Some(encoded) = request.continuation.as_deref() {
            let cursor_token = parse_opaque_path_token(encoded, PATH_DETAIL_CURSOR_PREFIX)?;
            if session.4.as_deref() != Some(cursor_token.as_str()) {
                return Err(GardenError::Invalid(
                    "Path detail cursor is no longer current; use the latest cursor or restart the search.".into(),
                ));
            }
            self.index
                .query_row(
                    "SELECT next_node_id FROM path_detail_cursors WHERE cursor_token=?1 AND detail_token=?2",
                    params![cursor_token, detail_token],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()?
                .ok_or_else(|| GardenError::Invalid("Path detail cursor expired or is invalid.".into()))?
        } else {
            if session.4.is_some() {
                return Err(GardenError::Invalid(
                    "Path detail cursor is required to continue this route.".into(),
                ));
            }
            session.3.clone()
        };
        let mut next_node = current_node;
        let mut steps = Vec::new();
        let mut work_units = 0;
        while work_units < request.work_budget {
            let Some(node_id) = next_node.clone() else {
                break;
            };
            let node = self
                .index
                .query_row(
                    "SELECT parent_node_id, step_json FROM path_query_nodes WHERE query_id=?1 AND node_id=?2",
                    params![session.0, node_id],
                    |row| Ok((row.get::<_, Option<String>>(0)?, row.get::<_, String>(1)?)),
                )
                .optional()?
                .ok_or_else(|| GardenError::Invalid("Selected path detail is incomplete; restart the search.".into()))?;
            steps.push(serde_json::from_str(&node.1)?);
            next_node = node.0;
            work_units += 1;
        }
        let complete = next_node.is_none();
        let next_cursor = if complete {
            self.index.execute(
                "UPDATE path_detail_sessions SET current_node_id=NULL, cursor_token=NULL, complete=1, updated_at=?1 WHERE detail_token=?2",
                params![now, detail_token],
            )?;
            self.index.execute(
                "UPDATE path_exploration_queries SET updated_at=?1 WHERE query_id=?2",
                params![now, session.0],
            )?;
            None
        } else {
            let cursor_token = Uuid::new_v4().to_string();
            self.index.execute(
                "INSERT INTO path_detail_cursors(cursor_token, detail_token, next_node_id) VALUES (?1, ?2, ?3)",
                params![cursor_token, detail_token, next_node],
            )?;
            self.index.execute(
                "UPDATE path_detail_sessions SET current_node_id=?1, cursor_token=?2, updated_at=?3 WHERE detail_token=?4",
                params![next_node, cursor_token, now, detail_token],
            )?;
            self.index.execute(
                "UPDATE path_exploration_queries SET updated_at=?1 WHERE query_id=?2",
                params![now, session.0],
            )?;
            Some(format!("{PATH_DETAIL_CURSOR_PREFIX}{cursor_token}"))
        };
        Ok(PathDetailsResponse {
            target_page_id: session.1,
            target_title: session.2,
            steps,
            complete,
            next_cursor,
            work_units,
        })
    }

    fn path_page_title(&self, page_id: &str) -> Result<String> {
        Ok(self.index.query_row(
            "SELECT title FROM knowledge_pages WHERE page_id=?1",
            [page_id],
            |row| row.get(0),
        )?)
    }

    fn path_support_asset(&self, support: &SupportRecord) -> Result<Option<(String, bool)>> {
        let Ok(source_dir) = self.source_dir(&support.source_id) else {
            return Ok(None);
        };
        let path = source_dir.join("index.md");
        if !path.is_file() {
            return Ok(None);
        }
        let Ok(source) = self.open_source(&support.source_id) else {
            return Ok(None);
        };
        if let Some(version) = source
            .info
            .versions_seen
            .iter()
            .find(|version| version.source_version_id == support.source_version_id)
        {
            let current = source.info.current_version_id.as_deref()
                == Some(support.source_version_id.as_str());
            return Ok(Some((version.asset.clone(), current)));
        }
        if support.source_version_id == "legacy" || support.source_version_id == source.info.sha256
        {
            return Ok(Some((source.info.asset, true)));
        }
        Ok(None)
    }

    /// Claim persisted work under the collection lock. Provider I/O happens after this returns,
    /// so the desktop can keep import and navigation responsive during a slow service call.
    pub fn claim_due_semantic_jobs(&mut self, max_jobs: usize) -> Result<Vec<SemanticJob>> {
        self.require_integrity_recovered()?;
        let now = now_millis()?;
        self.claim_due_semantic_jobs_at(max_jobs, now)
    }

    /// Claim persisted work at an explicit scheduler time for deterministic lifecycle checks.
    /// Production callers should use claim_due_semantic_jobs.
    pub fn claim_due_semantic_jobs_at(
        &mut self,
        max_jobs: usize,
        now: u128,
    ) -> Result<Vec<SemanticJob>> {
        self.require_integrity_recovered()?;
        self.recover_pending_publications()?;
        self.recover_source_removals()?;
        let mut due = Vec::new();
        let mut seen = HashSet::new();
        // The worker claims two jobs. Reserve at most one for a recent change,
        // always leaving capacity for the older directory backlog.
        let recent = if max_jobs > 1 {
            self.recent_revision.take()
        } else {
            None
        };
        let mut priority = recent.as_deref();
        while due.len() < max_jobs {
            let mut page = if let Some(id) = priority.take() {
                let Ok(page) = self.open_source(id) else {
                    continue;
                };
                page
            } else {
                let Some(entry) = self.semantic_scan.next(&self.root, &mut seen)? else {
                    break;
                };
                if !entry.file_type()?.is_dir() {
                    continue;
                }
                let Some(page) = self.readable_source_entry(&entry) else {
                    continue;
                };
                if Some(page.info.source_id.as_str()) == recent.as_deref() {
                    continue;
                }
                page
            };
            self.discover_visual_jobs(&mut page)?;
            let policy = self.semantic_provider.policy_revision();
            let unsupported_prose = page.info.semantic_error.as_deref().is_some_and(|error| {
                error.starts_with("No supported event identity or acquired reference was found")
                    || error.starts_with("Jev has no grounded candidate spans for this text yet")
            });
            if (page.info.semantic_state == "failed"
                || page.info.update_status.as_deref() == Some("failed"))
                && unsupported_prose
                && is_text_format(&page.info.format)
            {
                if let Some(version) = page.info.versions_seen.iter_mut().find(|version| {
                    Some(version.source_version_id.as_str())
                        == page.info.pending_version_id.as_deref()
                        && version.semantic_policy_revision < policy
                }) {
                    version.semantic_policy_revision = policy;
                    version.semantic_integrity_failures = 0;
                    version.retryable_provider_failures = 0;
                    version.state = "pending".into();
                    if page.info.current_version_id.is_none() {
                        page.info.semantic_state = "pending".into();
                    }
                    page.info.update_status = Some("pending".into());
                    page.info.semantic_error = None;
                    page.info.semantic_retry_at = None;
                    self.write_source_page(&mut page)?;
                    self.index_page(&page.info)?;
                }
            }
            if page.info.semantic_state == "processing"
                || page.info.update_status.as_deref() == Some("processing")
            {
                let mut interrupted = page;
                let active_version = interrupted.info.pending_version_id.clone();
                let interruptions = interrupted
                    .info
                    .versions_seen
                    .iter_mut()
                    .find(|version| Some(&version.source_version_id) == active_version.as_ref())
                    .map(|version| {
                        version.processing_interruptions =
                            version.processing_interruptions.saturating_add(1);
                        version.state = if version.processing_interruptions >= 3 {
                            "failed"
                        } else {
                            "pending"
                        }
                        .into();
                        version.processing_interruptions
                    });
                let exhausted = interruptions.is_none_or(|count| count >= 3);
                let state = if exhausted { "failed" } else { "pending" };
                interrupted.info.update_status = Some(state.into());
                if interrupted.info.current_version_id.is_none() {
                    interrupted.info.semantic_state = state.into();
                }
                interrupted.info.semantic_error = Some(if interruptions.is_none() {
                    "Interrupted processing has no retained version identity; recovery failed without changing the prior content or original.".into()
                } else if exhausted {
                    "Semantic recovery failed after three interrupted attempts without new evidence; retained originals and the prior successful content remain available.".into()
                } else {
                    "A previous semantic run was interrupted; automatic retry is scheduled within this version's finite interruption budget.".into()
                });
                let delay_seconds = (1_u64 << interrupted.info.semantic_attempts.min(12)).min(3600);
                interrupted.info.semantic_retry_at =
                    (!exhausted).then(|| (now + u128::from(delay_seconds * 1000)).to_string());
                self.write_source_page(&mut interrupted)?;
                self.index_page(&interrupted.info)?;
                continue;
            }
            let retry_at = page
                .info
                .semantic_retry_at
                .as_deref()
                .and_then(|value| value.parse::<u128>().ok())
                .unwrap_or(0);
            let has_pending_version = page.info.pending_version_id.is_some();
            let pending_version_id = page.info.pending_version_id.as_deref();
            let pending_is_audio = page
                .info
                .versions_seen
                .iter()
                .find(|version| Some(version.source_version_id.as_str()) == pending_version_id)
                .is_some_and(|version| is_timed_media_format(&version.format));
            let audio_ready = if pending_is_audio {
                pending_version_id.is_some_and(|version_id| {
                    candidate_audio_processing(&page.info, version_id).is_some_and(|audio| {
                        audio.state == "complete"
                            && (page.info.current_version_id.is_none() || audio.has_evidence())
                    })
                })
            } else {
                true
            };
            if (page.info.semantic_state == "pending"
                || (has_pending_version && page.info.update_status.as_deref() == Some("pending")))
                && audio_ready
                && !page.info.visual_jobs.iter().any(|job| {
                    Some(job.source_version_id.as_str()) == pending_version_id
                        && (job.state == "pending" || job.state == "processing")
                })
                && retry_at <= now
            {
                due.push(page.info.source_id);
            }
        }
        let mut jobs = Vec::new();
        for source_id in due {
            let mut page = read_page(&self.page_path(&source_id)?)?;
            let Some(source_version_id) = page.info.pending_version_id.clone() else {
                continue;
            };
            let initial = page.info.current_version_id.is_none();
            let version = page
                .info
                .versions_seen
                .iter()
                .find(|version| version.source_version_id == source_version_id)
                .cloned()
                .ok_or_else(|| GardenError::Invalid("Pending source version is missing.".into()))?;
            let version_received_at = version.received_at.clone();
            let version_path = self
                .source_dir(&source_id)?
                .join("versions")
                .join(&source_version_id)
                .join(&version.asset);
            let candidate_path = if version_path.exists() {
                version_path
            } else if initial {
                self.source_dir(&source_id)?.join(&version.asset)
            } else {
                version_path
            };
            let structured_candidate =
                crate::extraction::is_structured_source(&candidate_path, &version.format);
            if (!structured_candidate
                && !matches!(
                    page.info.extraction,
                    ExtractionState::TextPreserved
                        | ExtractionState::StructuredText
                        | ExtractionState::PartialText
                ))
                || (initial && page.info.semantic_state != "pending")
                || (!initial && page.info.update_status.as_deref() != Some("pending"))
            {
                continue;
            }
            let acquisition_history = if page.info.format == "html"
                && page
                    .info
                    .acquisitions
                    .iter()
                    .any(|acquisition| acquisition.method == AcquisitionMethod::Url)
            {
                self.open_source(&source_id)?.info.acquisitions
            } else {
                page.info.acquisitions.clone()
            };
            let mut text_chunk = None;
            let text = if is_timed_media_format(&version.format) {
                let Some(audio) = candidate_audio_processing(&page.info, &source_version_id) else {
                    continue;
                };
                if audio.state != "complete" {
                    continue;
                }
                audio_semantic_text(audio)
            } else if page.info.format == "html"
                && page
                    .info
                    .acquisitions
                    .iter()
                    .any(|acquisition| acquisition.method == AcquisitionMethod::Url)
            {
                let bytes = match self.verified_original_bytes(&candidate_path, &version.sha256) {
                    Ok(bytes) => bytes,
                    Err(error) => {
                        self.record_original_integrity_failure(
                            &source_id,
                            &source_version_id,
                            &error,
                        )?;
                        return Err(error);
                    }
                };
                if !initial && bytes.len() > MAX_TEXT_BYTES {
                    self.record_extraction_recovery(
                        &mut page,
                        &source_version_id,
                        "The retained HTML extends beyond the supported projection region; complete replacement coverage is unavailable.".into(),
                    )?;
                    continue;
                }
                let final_url = acquisition_history
                    .iter()
                    .find(|acquisition| acquisition.received_at == version_received_at)
                    .and_then(|acquisition| acquisition.final_url.as_deref())
                    .or_else(|| {
                        acquisition_history
                            .iter()
                            .rev()
                            .find_map(|acquisition| acquisition.final_url.as_deref())
                    })
                    .unwrap_or("");
                let mut prefix = bytes[..bytes.len().min(MAX_TEXT_BYTES)].to_vec();
                if let Err(error) = std::str::from_utf8(&prefix) {
                    if error.error_len().is_none() {
                        prefix.truncate(error.valid_up_to());
                    }
                }
                crate::web::project(&prefix, final_url)
                    .map_err(GardenError::Invalid)?
                    .semantic_text
            } else if structured_candidate {
                let verified_snapshot = match self.verified_asset_snapshot(
                    &candidate_path,
                    &version.sha256,
                    &version.format,
                ) {
                    Ok(snapshot) => snapshot,
                    Err(error) => {
                        self.record_original_integrity_failure(
                            &source_id,
                            &source_version_id,
                            &error,
                        )?;
                        return Err(error);
                    }
                };
                let mut projection = match self.extract_while_running(
                    verified_snapshot.path(),
                    &version.format,
                    &page.info.title,
                )? {
                    Ok(projection) => projection,
                    Err(detail) if !initial => {
                        self.record_extraction_recovery(&mut page, &source_version_id, detail)?;
                        continue;
                    }
                    Err(detail)
                        if page.info.extraction_version_id.as_deref()
                            != Some(source_version_id.as_str()) =>
                    {
                        let prior_placeholder = source_body(&page.info, "", None);
                        let scope = if crate::photo::is_photo(&version.format) {
                            CoverageScope::ImagePixels
                        } else if crate::conversation::is_conversation(&version.format) {
                            CoverageScope::ConversationMessages
                        } else if version.format == "pdf" {
                            CoverageScope::PdfPages
                        } else if version.format == "xlsx" {
                            CoverageScope::SpreadsheetCells
                        } else if version.format == "docx" {
                            CoverageScope::MainDocument
                        } else {
                            CoverageScope::SlideText
                        };
                        page.info.extraction = if version.format == "xlsx"
                            && crate::office::detect_xlsx_container(&candidate_path)
                                == crate::office::OfficeContainer::Encrypted
                        {
                            ExtractionState::Encrypted
                        } else {
                            ExtractionState::InvalidContainer
                        };
                        page.info.extraction_detail =
                            format!("Source container could not be read. {detail}");
                        page.info.extraction_version_id = Some(source_version_id.clone());
                        page.info.extraction_coverage = Some(vec![CoveragePart {
                            scope,
                            status: CoverageStatus::Failed,
                            source_location: Some(
                                if version.format == "pdf" {
                                    "PDF document"
                                } else {
                                    "package"
                                }
                                .into(),
                            ),
                            detail,
                        }]);
                        page.info.semantic_state = "unavailable".into();
                        page.info.pending_version_id = None;
                        page.info.update_status = None;
                        if let Some(version) = page
                            .info
                            .versions_seen
                            .iter_mut()
                            .find(|version| version.source_version_id == source_version_id)
                        {
                            version.state = "unavailable".into();
                        }
                        let unavailable_body = source_body(&page.info, "", None);
                        if let Some(suffix) = page.body.strip_prefix(&prior_placeholder) {
                            page.body = format!("{unavailable_body}{suffix}");
                        }
                        self.write_source_page(&mut page)?;
                        self.index_page(&page.info)?;
                        continue;
                    }
                    Err(detail) => return Err(GardenError::Invalid(detail)),
                };
                if let Err(error) =
                    self.verified_asset_snapshot(&candidate_path, &version.sha256, &version.format)
                {
                    self.record_original_integrity_failure(&source_id, &source_version_id, &error)?;
                    return Err(error);
                }
                if crate::photo::is_photo(&version.format) {
                    if let Some(result) = page
                        .info
                        .visual_jobs
                        .iter()
                        .find(|job| {
                            job.source_version_id == source_version_id
                                && job.frame_ms.is_none()
                                && job.state == "complete"
                        })
                        .and_then(|job| job.result.as_ref())
                    {
                        crate::photo::append_qwen(&mut projection, result);
                    } else if page.info.visual_jobs.iter().any(|job| {
                        job.source_version_id == source_version_id
                            && job.frame_ms.is_none()
                            && job.state == "failed"
                    }) {
                        projection.partial = true;
                        projection.detail = "Local Qwen visual interpretation failed after bounded retries; native channels and the original remain available.".into();
                        for part in projection
                            .coverage
                            .iter_mut()
                            .filter(|part| part.scope == CoverageScope::ImageInterpretation)
                        {
                            part.status = CoverageStatus::Partial;
                            part.detail = projection.detail.clone();
                        }
                    }
                }
                if !initial
                    && (projection.partial
                        || projection.semantic_text.trim().is_empty()
                        || projection
                            .coverage
                            .iter()
                            .any(|part| part.status != CoverageStatus::Complete))
                {
                    self.record_extraction_recovery(
                        &mut page,
                        &source_version_id,
                        projection.detail,
                    )?;
                    continue;
                }
                let recovering_initial_extraction = initial
                    && (page.info.extraction_version_id.is_none()
                        || page.info.extraction == ExtractionState::InvalidContainer);
                let prior_placeholder =
                    recovering_initial_extraction.then(|| source_body(&page.info, "", None));
                page.info.extraction_version_id = Some(source_version_id.clone());
                page.info.extraction_detail = projection.detail.clone();
                page.info.extraction_coverage = Some(projection.coverage.clone());
                page.info.extraction = if projection.partial {
                    ExtractionState::PartialText
                } else {
                    ExtractionState::StructuredText
                };
                if recovering_initial_extraction {
                    page.info.line_count = projection.semantic_text.lines().count();
                    let projection_body =
                        source_body(&page.info, &projection.semantic_text, Some(&projection));
                    page.body = if let Some(suffix) = page
                        .body
                        .strip_prefix(prior_placeholder.as_deref().unwrap())
                    {
                        format!("{projection_body}{suffix}")
                    } else {
                        format!("{}\n\n{projection_body}", page.body)
                    };
                }
                projection.semantic_text
            } else if version.bytes > PROVIDER_CHUNK_BYTES as u64 && is_text_format(&version.format)
            {
                match self.claim_text_chunk(&page, &version, &candidate_path) {
                    Ok((text, range)) => {
                        text_chunk = Some(range);
                        text
                    }
                    Err(error) => {
                        if matches!(error, GardenError::Recovery(_)) {
                            return Err(error);
                        }
                        self.record_semantic_failure(&mut page, error.to_string(), false, true)?;
                        self.write_source_page(&mut page)?;
                        self.index_page(&page.info)?;
                        continue;
                    }
                }
            } else {
                let bytes = match self.verified_original_bytes(&candidate_path, &version.sha256) {
                    Ok(bytes) => bytes,
                    Err(error) => {
                        self.record_original_integrity_failure(
                            &source_id,
                            &source_version_id,
                            &error,
                        )?;
                        return Err(error);
                    }
                };
                String::from_utf8(bytes).map_err(|_| {
                    GardenError::Invalid("The retained text source is no longer UTF-8.".into())
                })?
            };
            let prior_source_text = if text_chunk.is_some() {
                None
            } else if initial {
                if text.starts_with("[PHOTO ") {
                    None
                } else {
                    let correction_candidates =
                        crate::providers::correction_candidates_from_text(&text);
                    self.correction_prior_context(&correction_candidates)?
                }
            } else if let Some(current_id) = page.info.current_version_id.as_deref() {
                page.info
                    .versions_seen
                    .iter()
                    .find(|version| version.source_version_id == current_id)
                    .and_then(|version| {
                        let root_path = self.source_dir(&source_id).ok()?.join(&page.info.asset);
                        let version_path = self.version_original_path(&source_id, version).ok()?;
                        let path = if root_path.is_file() {
                            root_path
                        } else {
                            version_path
                        };
                        if crate::extraction::is_structured_source(&path, &version.format) {
                            let snapshot = self
                                .verified_asset_snapshot(&path, &version.sha256, &version.format)
                                .ok()?;
                            self.extractor
                                .extract(snapshot.path(), &version.format, &page.info.title)
                                .ok()
                                .map(|projection| projection.semantic_text)
                        } else if version.bytes > PROVIDER_CHUNK_BYTES as u64 {
                            // Prior context is a bounded provider input, not another
                            // whole-source reconciliation buffer (including legacy sources).
                            None
                        } else {
                            self.verified_original_bytes(&path, &version.sha256)
                                .ok()
                                .and_then(|bytes| String::from_utf8(bytes).ok())
                        }
                    })
            } else {
                None
            };
            self.ensure_running()?;
            if initial {
                page.info.semantic_state = "processing".into();
            } else {
                page.info.update_status = Some("processing".into());
            }

            page.info.semantic_attempts = page.info.semantic_attempts.saturating_add(1);
            page.info.semantic_error = None;
            page.info.semantic_retry_at = None;
            let attempt = page.info.semantic_attempts;
            let generation = self.source_generation(&source_id)?;
            let claim = Uuid::new_v4().to_string();
            page.info.semantic_claim = Some(claim.clone());
            if let Some(version) = page
                .info
                .versions_seen
                .iter_mut()
                .find(|version| version.source_version_id == source_version_id)
            {
                version.state = "processing".into();
                version.semantic_policy_revision = self.semantic_provider.policy_revision();
            }
            self.write_source_page(&mut page)?;
            if text_chunk.is_some() {
                self.index_text_chunk_progress(&page.info)?;
            } else if !initial || !self.index_first_text_projection(&page.info, false)? {
                self.index_page(&page.info)?;
            }
            jobs.push(SemanticJob {
                source_id,
                source_version_id,
                source_format: version.format,
                attempt,
                claim,
                generation,
                source_text: text,
                prior_source_text: prior_source_text
                    .filter(|text| text.len() <= PROVIDER_CHUNK_BYTES),
                text_chunk,
            });
        }
        Ok(jobs)
    }

    fn record_extraction_recovery(
        &mut self,
        page: &mut SourcePage,
        version_id: &str,
        detail: String,
    ) -> Result<()> {
        let version = page
            .info
            .versions_seen
            .iter_mut()
            .find(|version| version.source_version_id == version_id)
            .ok_or_else(|| {
                GardenError::Invalid("The recovery source version is missing.".into())
            })?;
        version.extraction_attempts = version.extraction_attempts.saturating_add(1);
        let exhausted = version.extraction_attempts >= 3;
        version.coverage = "partial".into();
        version.state = if exhausted { "failed" } else { "pending" }.into();
        page.info.update_status = Some(version.state.clone());
        if page.info.current_version_id.is_none() {
            page.info.semantic_state = version.state.clone();
        }
        page.info.semantic_error = Some(format!(
            "Update {}: extraction has not established complete coverage. {}",
            if exhausted { "failed" } else { "pending" },
            detail.chars().take(200).collect::<String>()
        ));
        page.info.semantic_retry_at = if exhausted {
            None
        } else {
            Some((now_millis()? + 2000).to_string())
        };
        self.write_source_page(page)?;
        self.index_page(&page.info)?;
        Ok(())
    }

    fn correction_prior_context(
        &self,
        candidates: &[CorrectionCandidateDraft],
    ) -> Result<Option<String>> {
        let mut labels = candidates
            .iter()
            .map(|candidate| candidate.event_label.as_str())
            .collect::<HashSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        labels.sort_unstable();
        let mut context = String::new();
        let pages_dir = self.root.join("pages");
        if !pages_dir.try_exists()? {
            return Ok(None);
        }
        for label in labels {
            let mut matching_events = Vec::new();
            for path in self.knowledge_paths()? {
                if path.extension().and_then(|value| value.to_str()) != Some("md") {
                    continue;
                }
                let header = read_knowledge_header(&path)?;
                if header.kind == "event" && header.title == label && !header.facts.is_empty() {
                    matching_events.push(header);
                }
            }
            if matching_events.is_empty() {
                continue;
            }
            context.push_str(&format!(
                "Current published event candidates for label `{label}` ({} separate page(s); label alone does not identify the target):\n",
                matching_events.len()
            ));
            for header in matching_events {
                context.push_str(&format!("- page `{}`:\n", header.page_id));
                for fact in &header.facts {
                    let current = self.latest_support(&fact.supports)?;
                    context.push_str(&format!(
                        "  - property `{}` = `{}`; current support: “{}”\n",
                        fact.property,
                        current
                            .as_ref()
                            .map_or(fact.value.as_str(), |support| support.value.as_str()),
                        current
                            .as_ref()
                            .map_or(fact.evidence.quote.as_str(), |support| support
                                .evidence
                                .quote
                                .as_str())
                    ));
                }
            }
        }
        Ok((!context.is_empty()).then_some(context))
    }

    fn apply_field_aligned_corrections(
        &self,
        source: &SourcePage,
        source_version_id: &str,
        source_text: &str,
        draft: &mut KnowledgeDraft,
    ) -> Result<HashMap<String, String>> {
        if source_text.starts_with("[PHOTO ") || source_text.starts_with("[CONVERSATION ") {
            // Native provenance guards admit only qualified projection facts.
            // Printed or attributed corrections do not authenticate an event update.
            return Ok(HashMap::new());
        }
        let recognized_candidates = crate::providers::correction_candidates_from_text(source_text);
        if recognized_candidates.is_empty() && draft.correction_candidates.is_empty() {
            return Ok(HashMap::new());
        }
        let uncertain = || {
            GardenError::Invalid(
                "An explicit correction could not be aligned to current event evidence; semantic processing will retry automatically.".into(),
            )
        };
        let Some(update) = draft.source_update.as_ref() else {
            return Err(uncertain());
        };
        if update.role != SourceUpdateRole::TargetedCorrection
            || !update.certainty.is_finite()
            || update.certainty < 0.8
        {
            return Err(uncertain());
        }
        if recognized_candidates.len() != draft.correction_candidates.len() {
            return Err(uncertain());
        }
        let mut identity_overrides = HashMap::new();
        for candidate in draft.correction_candidates.clone() {
            if !recognized_candidates.iter().any(|recognized| {
                recognized.event_label == candidate.event_label
                    && recognized.property == candidate.property
                    && recognized.previous_value == candidate.previous_value
                    && recognized.corrected_value == candidate.corrected_value
                    && recognized.evidence.quote == candidate.evidence.quote
                    && recognized.evidence.byte_start == candidate.evidence.byte_start
                    && recognized.evidence.byte_end == candidate.evidence.byte_end
            }) {
                return Err(uncertain());
            }
            let alignment = draft
                .correction_alignments
                .iter()
                .find(|alignment| {
                    alignment.candidate.event_label == candidate.event_label
                        && alignment.candidate.property == candidate.property
                        && alignment.candidate.previous_value == candidate.previous_value
                        && alignment.candidate.corrected_value == candidate.corrected_value
                        && alignment.candidate.evidence.quote == candidate.evidence.quote
                        && alignment.candidate.evidence.byte_start == candidate.evidence.byte_start
                        && alignment.candidate.evidence.byte_end == candidate.evidence.byte_end
                })
                .ok_or_else(uncertain)?;
            if alignment.outcome != crate::semantic::FieldAlignmentOutcome::SameFieldCorrection
                || !alignment.certainty.is_finite()
                || alignment.certainty < 0.9
            {
                return Err(uncertain());
            }
            if candidate.property != "visit_count"
                || validate_evidence(source_text, &candidate.evidence).is_err()
            {
                return Err(uncertain());
            }
            draft
                .entities
                .iter()
                .find(|entity| entity.kind == "event" && entity.label == candidate.event_label)
                .ok_or_else(uncertain)?;
            let (page_id, prior_fact) = self
                .unique_current_event_for_correction(&candidate)?
                .ok_or_else(uncertain)?;
            let current_support = self
                .latest_support(&prior_fact.supports)?
                .ok_or_else(uncertain)?;
            let prior_source = read_page(&self.page_path(&current_support.source_id)?)?;
            let prior_version = prior_source
                .info
                .versions_seen
                .iter()
                .find(|version| version.source_version_id == current_support.source_version_id)
                .ok_or_else(uncertain)?;
            let incoming_version = source
                .info
                .versions_seen
                .iter()
                .find(|version| version.source_version_id == source_version_id)
                .ok_or_else(uncertain)?;
            if compare_source_order(prior_version, incoming_version)
                != Some(std::cmp::Ordering::Greater)
            {
                return Err(uncertain());
            }
            if identity_overrides
                .insert(candidate.event_label.clone(), page_id.clone())
                .is_some_and(|existing| existing != page_id)
            {
                return Err(uncertain());
            }
            if !draft.facts.iter().any(|fact| {
                fact.subject == candidate.event_label
                    && fact.property == candidate.property
                    && fact.value == candidate.corrected_value
            }) {
                draft.facts.push(crate::semantic::FactDraft {
                    subject: candidate.event_label.clone(),
                    property: candidate.property.clone(),
                    value: candidate.corrected_value.clone(),
                    evidence: candidate.evidence.clone(),
                    record_key: None,
                });
            }
            draft.decisions.push(SemanticDecision {
                question: format!(
                    "field_alignment:{}:{}",
                    candidate.event_label, candidate.property
                ),
                model: alignment.model.clone(),
                outcome: "same_field_correction".into(),
                probability: Some(alignment.certainty),
            });
        }
        Ok(identity_overrides)
    }

    fn unique_current_event_for_correction(
        &self,
        candidate: &CorrectionCandidateDraft,
    ) -> Result<Option<(String, FactRecord)>> {
        let pages_dir = self.root.join("pages");
        if !pages_dir.try_exists()? {
            return Ok(None);
        }
        let mut targets = Vec::new();
        for path in self.knowledge_paths()? {
            if path.extension().and_then(|value| value.to_str()) != Some("md") {
                continue;
            }
            let header = read_knowledge_header(&path)?;
            if header.kind != "event" || header.title != candidate.event_label {
                continue;
            }
            for fact in header.facts.iter().filter(|fact| {
                fact.property == candidate.property
                    && normalized_visit_count(&fact.value)
                        == normalized_visit_count(&candidate.previous_value)
            }) {
                let Some(current) = self.latest_support(&fact.supports)? else {
                    continue;
                };
                if normalized_visit_count(&current.value)
                    == normalized_visit_count(&candidate.previous_value)
                {
                    targets.push((header.page_id.clone(), fact.clone()));
                }
            }
        }
        Ok((targets.len() == 1).then(|| targets.remove(0)))
    }

    fn align_same_event_pages(
        &self,
        source: &SourcePage,
        source_version_id: &str,
        source_text: &str,
        draft: &KnowledgeDraft,
        mut identity_overrides: HashMap<String, String>,
    ) -> Result<HashMap<String, String>> {
        let Some(incoming_version) = source
            .info
            .versions_seen
            .iter()
            .find(|version| version.source_version_id == source_version_id)
        else {
            return Err(GardenError::Invalid(
                "The active source version is missing its retained update role.".into(),
            ));
        };
        if incoming_version
            .update_confidence
            .is_none_or(|confidence| confidence < 0.8)
            || incoming_version.update_evidence.is_none()
            || !matches!(
                incoming_version.update_role.as_str(),
                "supplement" | "complete_replacement"
            )
        {
            return Ok(identity_overrides);
        }

        let pages_dir = self.root.join("pages");
        if !pages_dir.exists() {
            return Ok(identity_overrides);
        }
        for entity in draft
            .entities
            .iter()
            .filter(|entity| entity.kind.eq_ignore_ascii_case("event"))
        {
            if identity_overrides.contains_key(&entity.label)
                || explicitly_distinct_event_text(source_text, &entity.evidence)
            {
                continue;
            }
            let incoming_date = draft
                .facts
                .iter()
                .filter(|fact| {
                    fact.subject == entity.label
                        && fact.property.eq_ignore_ascii_case("occurred_on")
                })
                .collect::<Vec<_>>();
            let incoming_date = match incoming_date.as_slice() {
                [fact] if validate_evidence(source_text, &fact.evidence).is_ok() => {
                    parse_date_value(&fact.value)
                        .or_else(|| event_date_from_evidence(&entity.evidence.quote))
                }
                [] => event_date_from_evidence(&entity.evidence.quote),
                _ => continue,
            };
            if incoming_date.is_none() && incoming_version.update_role != "supplement" {
                continue;
            }

            let mut matching_pages = Vec::<(String, SourceVersion)>::new();
            for path in self.knowledge_paths()? {
                if path.extension().and_then(|value| value.to_str()) != Some("md") {
                    continue;
                }
                let header = read_knowledge_header(&path)?;
                if header.kind != "event" || header.title != entity.label {
                    continue;
                }
                let prior_version = if let Some(incoming_date) = &incoming_date {
                    let date_facts = header
                        .facts
                        .iter()
                        .filter(|fact| fact.property.eq_ignore_ascii_case("occurred_on"))
                        .collect::<Vec<_>>();
                    let current_date = match date_facts.as_slice() {
                        [fact] => self
                            .latest_support(&fact.supports)?
                            .and_then(|support| parse_date_value(&support.value)),
                        [] => event_date_from_evidence(&header.evidence.quote)
                            .or(self.retained_event_date(&header, &entity.label)?),
                        _ => None,
                    };
                    if current_date.as_deref() != Some(incoming_date.as_str()) {
                        continue;
                    }
                    let current_support = if let [fact] = date_facts.as_slice() {
                        self.latest_support(&fact.supports)?
                    } else {
                        None
                    };
                    let prior_source_id = current_support
                        .as_ref()
                        .map(|support| support.source_id.as_str())
                        .unwrap_or(header.source_id.as_str());
                    let prior_version_id = current_support
                        .as_ref()
                        .map(|support| support.source_version_id.as_str());
                    let prior_source = read_page(&self.page_path(prior_source_id)?)?;
                    let target_version_id = prior_version_id
                        .map(str::to_owned)
                        .or_else(|| prior_source.info.current_version_id.clone());
                    prior_source.info.versions_seen.into_iter().find(|version| {
                        Some(version.source_version_id.as_str()) == target_version_id.as_deref()
                    })
                } else if incoming_version.update_role == "supplement" {
                    let prior_source = read_page(&self.page_path(&header.source_id)?)?;
                    let current_id = prior_source.info.current_version_id.as_deref();
                    prior_source
                        .info
                        .versions_seen
                        .into_iter()
                        .find(|version| Some(version.source_version_id.as_str()) == current_id)
                } else {
                    None
                };
                if let Some(prior_version) = prior_version {
                    matching_pages.push((header.page_id, prior_version));
                }
            }
            if matching_pages.is_empty() {
                continue;
            }
            if matching_pages.len() != 1 {
                return Err(GardenError::Invalid(
                    "A source update names multiple same-date events; event identity remains uncertain and will retry automatically.".into(),
                ));
            }
            let (page_id, prior_version) = matching_pages.remove(0);
            let order = compare_source_order(&prior_version, incoming_version);
            let explicit_same_record = source_text
                .to_ascii_lowercase()
                .contains("same observation record")
                || source_text.to_ascii_lowercase().contains("same-record");
            if order.is_none()
                && !explicit_same_record
                && incoming_version.update_role != "supplement"
                && !(incoming_version.update_role == "complete_replacement"
                    && incoming_version.source_date.is_none()
                    && incoming_version.source_revision.is_none())
            {
                return Err(GardenError::Invalid(
                    "A cross-source event update lacks reliable identity or ordering evidence; processing will retry automatically.".into(),
                ));
            }
            identity_overrides.insert(entity.label.clone(), page_id);
        }
        Ok(identity_overrides)
    }

    fn retained_event_date(
        &self,
        page: &KnowledgePageHeader,
        label: &str,
    ) -> Result<Option<String>> {
        let mut dates = HashSet::new();
        for fact in &page.facts {
            for support in &fact.supports {
                let source = read_page(&self.page_path(&support.source_id)?)?;
                let Some(version) = source
                    .info
                    .versions_seen
                    .iter()
                    .find(|version| version.source_version_id == support.source_version_id)
                else {
                    continue;
                };
                let path = if source.info.current_version_id.as_deref()
                    == Some(version.source_version_id.as_str())
                {
                    self.source_dir(&support.source_id)?
                        .join(&source.info.asset)
                } else {
                    self.version_original_path(&support.source_id, version)?
                };
                let bytes = self.verified_original_bytes(&path, &version.sha256)?;
                let Ok(text) = String::from_utf8(bytes) else {
                    continue;
                };
                if let Some(date) = event_date_for_label(&text, label) {
                    dates.insert(date);
                }
            }
        }
        Ok((dates.len() == 1).then(|| dates.into_iter().next().unwrap()))
    }

    pub fn finish_semantic_job(
        &mut self,
        job: SemanticJob,
        result: std::result::Result<KnowledgeDraft, ProviderError>,
    ) -> Result<()> {
        self.require_integrity_recovered()?;
        let outcome = self.finish_semantic_job_inner(job, result);
        self.publication_bases.borrow_mut().take();
        outcome
    }

    fn finish_semantic_job_inner(
        &mut self,
        mut job: SemanticJob,
        mut result: std::result::Result<KnowledgeDraft, ProviderError>,
    ) -> Result<()> {
        recover_publications(&self.root)?;
        self.recover_source_removals()?;
        if self.source_generation(&job.source_id)? != job.generation {
            return Err(GardenError::Invalid(
                "The source generation changed while semantic work was running.".into(),
            ));
        }
        self.staged_publication.clear();
        self.staged_originals.clear();
        *self.publication_bases.borrow_mut() = Some(HashMap::new());
        let source_path = self.page_path(&job.source_id)?;
        let mut page = read_page(&source_path)?;
        self.remember_publication_base(&source_path, page.markdown.as_bytes());
        let initial = page.info.current_version_id.is_none();
        let active = if initial {
            page.info.semantic_state == "processing"
        } else {
            page.info.update_status.as_deref() == Some("processing")
        };
        if !active
            || page.info.pending_version_id.as_deref() != Some(&job.source_version_id)
            || page.info.semantic_attempts != job.attempt
            || page.info.semantic_claim.as_deref() != Some(&job.claim)
        {
            return Err(GardenError::Invalid(
                "The semantic job is no longer the active source attempt.".into(),
            ));
        }
        if job.text_chunk.is_some() {
            result = match result {
                Ok(draft) => match self.stage_text_chunk(&mut page, &mut job, draft) {
                    Ok(Some(complete)) => Ok(complete),
                    Ok(None) => return Ok(()),
                    Err(error) => {
                        if matches!(error, GardenError::Recovery(_)) {
                            return Err(error);
                        }
                        self.record_semantic_failure(&mut page, error.to_string(), true, true)?;
                        self.write_source_page(&mut page)?;
                        self.index_page(&page.info)?;
                        return Ok(());
                    }
                },
                Err(error) => Err(error),
            };
        }
        let web_projection = page.info.format == "html"
            && page
                .info
                .acquisitions
                .iter()
                .any(|acquisition| acquisition.method == AcquisitionMethod::Url);
        let repository_location = page
            .info
            .repository
            .as_ref()
            .map(|repository| repository.relative_path.clone());
        let result = result.map(|mut draft| {
            if web_projection {
                mark_web_projection_evidence(&mut draft);
            }
            if let Some(relative_path) = repository_location.as_deref() {
                mark_repository_evidence(&mut draft, relative_path);
            }
            draft
        });
        match result {
            Ok(mut draft) => {
                let source_format = page
                    .info
                    .versions_seen
                    .iter()
                    .find(|version| version.source_version_id == job.source_version_id)
                    .map(|version| version.format.clone())
                    .ok_or_else(|| {
                        GardenError::Invalid(
                            "The active source version is missing its retained format.".into(),
                        )
                    })?;
                let candidate_audio =
                    candidate_audio_processing(&page.info, &job.source_version_id);
                let version_audio =
                    is_timed_media_format(&source_format) && candidate_audio.is_some();
                if draft_has_audio_provenance(&draft) && !version_audio {
                    self.record_semantic_failure(
                        &mut page,
                        "Audio transcript evidence is not bound to retained audio processing for this source version; semantic coverage remains incomplete and will retry automatically.".into(),
                        true,
                        true,
                    )?;
                } else if version_audio
                    && !candidate_audio.is_some_and(|audio| {
                        draft_audio_evidence_is_segment_grounded(&draft, &job.source_text, audio)
                    })
                {
                    self.record_semantic_failure(
                        &mut page,
                        "Audio evidence does not point to an accepted transcript segment for this source version; semantic coverage remains incomplete and will retry automatically.".into(),
                        true,
                        true,
                    )?;
                } else if version_audio
                    && video_draft_promotes_capture_time(&draft, &job.source_text)
                {
                    self.record_semantic_failure(
                        &mut page,
                        "A date or time read from a video frame cannot establish the recording's capture time; semantic coverage remains incomplete and will retry automatically.".into(),
                        true,
                        true,
                    )?;
                } else if candidate_audio.is_some_and(|audio| audio.is_video())
                    && crate::video_provenance::validate(&job.source_text, &draft).is_err()
                {
                    self.record_semantic_failure(
                        &mut page,
                        "Video claims require support from one retained frame or transcript item, and relationships require an explicit statement in that item; semantic coverage remains incomplete.".into(),
                        true,
                        true,
                    )?;
                } else if version_audio && draft_claims_audio_speaker_identity(&draft) {
                    self.record_semantic_failure(
                        &mut page,
                        "Speaker identity is unavailable for this audio version; semantic coverage remains incomplete and the original recording is retained.".into(),
                        true,
                        true,
                    )?;
                } else {
                    if version_audio {
                        qualify_audio_evidence(&mut draft, &job.source_text);
                    }
                    let is_office =
                        matches!(page.info.format.as_str(), "docx" | "pptx" | "xlsx" | "pdf");
                    let office_facts = draft
                        .facts
                        .iter()
                        .filter(|fact| !fact.property.eq_ignore_ascii_case("acquired_content"))
                        .collect::<Vec<_>>();
                    let mut office_keys = HashMap::<(&str, &str), Vec<Option<&str>>>::new();
                    if is_office {
                        for fact in &office_facts {
                            office_keys
                                .entry((&fact.subject, &fact.property))
                                .or_default()
                                .push(fact.record_key.as_deref());
                        }
                    }
                    let office_identity_is_unambiguous = !is_office
                        || office_keys.values().all(|keys| {
                            keys.len() == 1
                                || (keys
                                    .iter()
                                    .all(|key| key.is_some_and(|key| !key.trim().is_empty()))
                                    && keys.iter().flatten().collect::<HashSet<_>>().len()
                                        == keys.len())
                        });
                    let has_office_content = !is_office || !office_facts.is_empty();
                    if !has_office_content || !office_identity_is_unambiguous {
                        self.record_semantic_failure(
                            &mut page,
                            if has_office_content {
                                "Office semantic processing could not assign distinct stable record identities to repeated facts; coverage remains incomplete and will retry automatically.".into()
                            } else {
                                "Office semantic processing selected no content-bearing facts; coverage remains incomplete and will retry automatically.".into()
                            },
                            true,
                            true,
                        )?;
                    } else {
                        let prior_page = page.clone();
                        let update = draft.source_update.clone();
                        let acquired_conversation = page
                            .info
                            .extraction_coverage
                            .as_ref()
                            .is_some_and(|coverage| {
                                coverage.iter().any(|part| {
                                    part.scope == CoverageScope::ConversationMessages
                                        && matches!(
                                            part.status,
                                            CoverageStatus::Complete | CoverageStatus::Partial
                                        )
                                })
                            });
                        let result =
                            crate::photo::validate_draft(&job.source_text, &source_format, &draft)
                                .map_err(GardenError::Invalid)
                                .and_then(|()| {
                                    crate::pdf::validate_draft(
                                        &job.source_text,
                                        &source_format,
                                        &draft,
                                    )
                                    .map_err(GardenError::Invalid)
                                })
                                .and_then(|()| {
                                    crate::conversation::validate_draft(
                                        &job.source_text,
                                        acquired_conversation,
                                        &draft,
                                    )
                                    .map_err(GardenError::Invalid)
                                })
                                .and_then(|()| {
                                    self.store_source_update(
                                        &mut page,
                                        &job.source_version_id,
                                        &job.source_text,
                                        update.as_ref(),
                                    )
                                })
                                .and_then(|()| {
                                    if initial {
                                        let identity_overrides = self
                                            .apply_field_aligned_corrections(
                                                &page,
                                                &job.source_version_id,
                                                &job.source_text,
                                                &mut draft,
                                            )?;
                                        let identity_overrides = self.align_same_event_pages(
                                            &page,
                                            &job.source_version_id,
                                            &job.source_text,
                                            &draft,
                                            identity_overrides,
                                        )?;
                                        if !draft.correction_candidates.is_empty() {
                                            // Knowledge reconciliation ranks support through persisted
                                            // source versions. Persist this still-pending source's
                                            // validated date/order before it selects the current value.
                                            self.write_source_page(&mut page)?;
                                        }
                                        // A first acquisition has no existing facts to withdraw. Even
                                        // an unknown/conditional relationship can publish the grounded
                                        // evidence it contains; the role only limits replacement scope.
                                        self.publish_knowledge(
                                            &mut page,
                                            &job.source_text,
                                            draft,
                                            &identity_overrides,
                                        )
                                    } else {
                                        self.apply_replacement(
                                            &mut page,
                                            &job.source_version_id,
                                            &job.source_text,
                                            draft,
                                        )
                                    }
                                });
                        match result {
                            Ok(()) => {
                                if page.info.current_version_id.as_deref()
                                    == Some(job.source_version_id.as_str())
                                {
                                    let promoting_audio =
                                        page.info.pending_audio_processing.as_ref().is_some_and(
                                            |audio| {
                                                audio.source_version_id.as_deref()
                                                    == Some(job.source_version_id.as_str())
                                            },
                                        );
                                    promote_candidate_audio(&mut page.info, &job.source_version_id);
                                    // Initial audio already has its version-bound transcript.
                                    // Rebuilding it here would discard the owner's latest prose.
                                    // A promoted replacement needs a new current transcript body.
                                    if promoting_audio {
                                        page.body = replace_semantic_section(
                                            &source_body(&page.info, "", None),
                                            &page.info.knowledge_pages,
                                        );
                                    }
                                }
                                page.info.semantic_state = "complete".into();
                                page.info.semantic_error = None;
                                page.info.semantic_retry_at = None;
                                page.info.provider_availability = None;
                                if let Some(version) =
                                    page.info.versions_seen.iter_mut().find(|version| {
                                        version.source_version_id == job.source_version_id
                                    })
                                {
                                    version.provider_availability = None;
                                }
                            }
                            Err(error) => {
                                // A cancelled native projection is not an invalid draft.
                                // Leave the processing lease for controlled-exit recovery.
                                self.ensure_running()?;
                                self.staged_publication.clear();
                                self.staged_originals.clear();
                                page = prior_page;
                                self.record_semantic_failure(
                                    &mut page,
                                    error.to_string(),
                                    true,
                                    true,
                                )?
                            }
                        }
                    }
                }
            }
            Err(error) => {
                self.record_provider_failure(&mut page, error)?;
            }
        }
        if self.staged_publication.is_empty() && self.staged_originals.is_empty() {
            self.write_source_page(&mut page)?;
            // A provider outage changes the initial lease and retry deadline
            // only. Keep unrelated pages searchable while this source waits.
            if initial
                && page.info.current_version_id.is_none()
                && matches!(page.info.semantic_state.as_str(), "pending" | "failed")
                && self.index_first_text_projection(&page.info, false)?
            {
                return Ok(());
            }
        } else {
            let markdown = serialize_page(&page.info, &page.body)?;
            self.staged_publication
                .push((self.page_path(&page.info.source_id)?, markdown.into_bytes()));
            // A first publication can add its own pages without retracting
            // anything. Any shared, moved or replaced record needs reconciliation.
            let first_publication = initial
                && self.staged_publication.len() == page.info.knowledge_pages.len() + 1
                && self.staged_publication.iter().all(|(path, _)| {
                    path == &source_path
                        || (path.parent() == Some(self.root.join("pages").as_path())
                            && !path.exists())
                });
            let files = std::mem::take(&mut self.staged_publication);
            let fail_after = self.fail_after_publication_files.take();
            let bases = self
                .publication_bases
                .borrow_mut()
                .take()
                .unwrap_or_default();
            let originals = std::mem::take(&mut self.staged_originals);
            commit_publication_with_originals(&self.root, files, originals, &bases, fail_after)?;
            if first_publication && self.index_first_text_projection(&page.info, true)? {
                return Ok(());
            }
        }
        // A full reconciliation covers every changed source in this commit.
        self.index_page(&page.info)?;
        Ok(())
    }

    fn store_source_update(
        &self,
        page: &mut SourcePage,
        version_id: &str,
        source_text: &str,
        decision: Option<&crate::semantic::SourceUpdateDraft>,
    ) -> Result<()> {
        let Some(version) = page
            .info
            .versions_seen
            .iter_mut()
            .find(|version| version.source_version_id == version_id)
        else {
            return Err(GardenError::Invalid(
                "The semantic result references a source version that is no longer retained."
                    .into(),
            ));
        };
        let Some(decision) = decision else {
            version.update_role = "unknown".into();
            version.update_evidence = None;
            version.update_confidence = None;
            version.source_date = None;
            version.source_revision = None;
            version.source_date_evidence = None;
            version.source_date_confidence = None;
            version.source_revision_evidence = None;
            version.source_revision_confidence = None;
            version.order_basis = "arrival_fallback".into();
            return Ok(());
        };
        if !decision.certainty.is_finite() || !(0.0..=1.0).contains(&decision.certainty) {
            return Err(GardenError::Invalid(
                "Jev returned an invalid source-update confidence.".into(),
            ));
        }
        for confidence in [
            decision.source_date_certainty,
            decision.source_revision_certainty,
        ] {
            if !confidence.is_finite() || !(0.0..=1.0).contains(&confidence) {
                return Err(GardenError::Invalid(
                    "Jev returned an invalid source-order confidence.".into(),
                ));
            }
        }
        validate_evidence(source_text, &decision.evidence)?;
        let judged_source_date_evidence = decision
            .source_date_evidence
            .as_ref()
            .map(|evidence| validate_evidence(source_text, evidence))
            .transpose()?;
        let judged_source_revision_evidence = decision
            .source_revision_evidence
            .as_ref()
            .map(|evidence| validate_evidence(source_text, evidence))
            .transpose()?;
        let judged_source_date = decision
            .source_date
            .as_deref()
            .map(validate_iso_date)
            .transpose()?;
        if judged_source_date.is_some() != judged_source_date_evidence.is_some()
            || decision.source_revision.is_some() != judged_source_revision_evidence.is_some()
            || decision.source_revision == Some(0)
        {
            return Err(GardenError::Invalid(
                "Jev returned incomplete source-order evidence.".into(),
            ));
        }
        let accept_source_date = decision.source_date_certainty >= 0.8;
        let accept_source_revision = decision.source_revision_certainty >= 0.8;
        version.update_role = decision.role.as_str().into();
        version.update_evidence = Some(decision.evidence.clone());
        version.update_confidence = Some(decision.certainty);
        version.source_date = accept_source_date.then_some(judged_source_date).flatten();
        version.source_revision = accept_source_revision
            .then_some(decision.source_revision)
            .flatten();
        version.source_date_evidence = if version.source_date.is_some() {
            decision.source_date_evidence.clone()
        } else {
            None
        };
        version.source_date_confidence = version
            .source_date
            .is_some()
            .then_some(decision.source_date_certainty);
        version.source_revision_evidence = if version.source_revision.is_some() {
            decision.source_revision_evidence.clone()
        } else {
            None
        };
        version.source_revision_confidence = version
            .source_revision
            .is_some()
            .then_some(decision.source_revision_certainty);
        version.order_basis = if version.source_date.is_some() {
            "provider_judged_source_date".into()
        } else if version.source_revision.is_some() {
            "provider_judged_revision".into()
        } else {
            "arrival_fallback".into()
        };
        Ok(())
    }

    fn retain_non_authoritative_update(
        &self,
        page: &mut SourcePage,
        version_id: &str,
        decision: Option<&crate::semantic::SourceUpdateDraft>,
    ) -> Result<()> {
        let role = decision
            .map(|decision| decision.role.as_str())
            .unwrap_or("unknown");
        page.info.pending_version_id = None;
        page.info.update_status = Some("uncertain".into());
        page.info.semantic_error = Some(format!(
            "The new source was classified as {role}; its retained text and update evidence were recorded, while current knowledge remains unchanged."
        ));
        if let Some(version) = page
            .info
            .versions_seen
            .iter_mut()
            .find(|version| version.source_version_id == version_id)
        {
            version.state = "retained_without_current_change".into();
        }
        Ok(())
    }

    pub fn resume_due_semantic_jobs(&mut self) -> Result<()> {
        self.require_integrity_recovered()?;
        self.resume_due_semantic_jobs_at(now_millis()?)
    }

    /// Resume work at an explicit scheduler time for deterministic retry tests.
    /// Production callers should use resume_due_semantic_jobs.
    pub fn resume_due_semantic_jobs_at(&mut self, now: u128) -> Result<()> {
        self.require_integrity_recovered()?;
        let jobs = self.claim_due_semantic_jobs_at(4, now)?;
        for job in jobs {
            let result = if job.needs_provider() {
                self.semantic_provider.form_knowledge_for_source(
                    &job.source_text,
                    job.prior_source_text.as_deref(),
                    &job.source_format,
                )
            } else {
                Ok(KnowledgeDraft::default())
            };
            self.finish_semantic_job(job, result)?;
        }
        Ok(())
    }

    /// Audio is inspected as a recording; a saved video also reports its decodable tracks.
    fn inspect_timed_media(
        &self,
        timed: bool,
        path: &Path,
    ) -> (Option<AudioInfo>, Option<MediaInfo>) {
        if !timed {
            return (None, None);
        }
        let video = crate::media::is_video_path(path);
        let media = if video {
            self.audio_processor.inspect_media(path).ok()
        } else {
            None
        };
        if video && media.is_none() {
            return (None, None);
        }
        let audio = if video {
            media
                .clone()
                .and_then(|media| crate::media::video_audio_info(media).ok())
        } else {
            self.audio_processor.inspect(path).ok()
        };
        (audio, media.filter(|_| video))
    }

    /// One bounded frame every three seconds of the window. A frame that cannot be decoded or read
    /// becomes a disclosed gap; it never blocks speech or other frames.
    fn sample_window_frames(
        &self,
        path: &Path,
        version_id: &str,
        start: u64,
        duration: u64,
        tracks: Option<&MediaInfo>,
    ) -> (Vec<VideoFrameEvidence>, Vec<MediaGap>) {
        let mut frames = Vec::new();
        let mut gaps = Vec::new();
        if tracks.is_some_and(|tracks| !tracks.video.present) {
            return (frames, gaps);
        }
        let end = start + duration;
        let mut at = start;
        while at < end {
            match self.frame_evidence(path, version_id, at) {
                Ok(frame) => frames.push(frame),
                Err(detail) => gaps.push(MediaGap {
                    track: "video".into(),
                    start_ms: at,
                    end_ms: (at + VIDEO_FRAME_INTERVAL_MS).min(end),
                    detail,
                }),
            }
            at += VIDEO_FRAME_INTERVAL_MS;
        }
        (frames, gaps)
    }

    fn frame_evidence(
        &self,
        path: &Path,
        version_id: &str,
        at_ms: u64,
    ) -> std::result::Result<VideoFrameEvidence, String> {
        let workspace = tempfile::tempdir()
            .map_err(|error| format!("A private frame workspace could not be created: {error}"))?;
        let jpeg = workspace.path().join("frame.jpg");
        let frame = self.audio_processor.extract_frame(path, at_ms, &jpeg)?;
        let vision = crate::photo::frame_vision(&jpeg)?;
        Ok(VideoFrameEvidence {
            frame_id: stable_frame_id(version_id, at_ms),
            requested_ms: at_ms,
            time_ms: frame.actual_ms,
            width: frame.width,
            height: frame.height,
            ocr: vision.ocr,
            classifications: vision.classifications,
            gaps: vision.gaps,
            ocr_revision: vision.ocr_revision,
            classification_revision: vision.classification_revision,
            qwen_interpretation: None,
        })
    }

    fn recover_interrupted_jobs(&mut self, orderly: bool) -> Result<()> {
        for entry in fs::read_dir(self.root.join("sources"))? {
            self.recover_interrupted_job_entry(&entry?, orderly)?;
        }
        Ok(())
    }

    fn recover_interrupted_job_entry(&mut self, entry: &fs::DirEntry, orderly: bool) -> Result<()> {
        if !entry.file_type()?.is_dir() {
            return Ok(());
        }
        let Some(mut page) = self.readable_source_entry(entry) else {
            return Ok(());
        };
        let Some(pending) = page.info.pending_version_id.clone() else {
            return Ok(());
        };
        let mut changed = false;
        if orderly
            && (page.info.semantic_state == "processing"
                || page.info.update_status.as_deref() == Some("processing"))
        {
            if let Some(version) = page
                .info
                .versions_seen
                .iter_mut()
                .find(|v| v.source_version_id == pending && v.state == "processing")
            {
                version.state = "pending".into();
                if page.info.current_version_id.is_none() {
                    page.info.semantic_state = "pending".into();
                } else {
                    page.info.update_status = Some("pending".into());
                }
                page.info.semantic_error = None;
                page.info.semantic_retry_at = None;
                changed = true;
            }
        }
        if let Some(audio) = candidate_audio_processing_mut(&mut page.info, &pending) {
            if audio.state == "processing" {
                audio.retry_at_ms = None;
                if orderly {
                    audio.state = "pending".into();
                    audio.detail="A bounded media window was paused on Quit. Its stable time range remains queued without consuming the crash-recovery budget.".into();
                } else {
                    audio.processing_interruptions =
                        audio.processing_interruptions.saturating_add(1);
                    if audio.processing_interruptions >= MAX_AUDIO_INTERRUPTION_ATTEMPTS {
                        audio.state = "failed".into();
                        audio.detail="Audio transcription stopped after three interrupted segment attempts for this source version. The exact retained original and any previously published transcript remain available; a new source version has an independent recovery budget.".into();
                    } else {
                        audio.state = "pending".into();
                        audio.detail=format!("A bounded audio segment was interrupted ({}/{}). The same time range remains queued within this source version's interruption budget; the retained original remains available.",audio.processing_interruptions,MAX_AUDIO_INTERRUPTION_ATTEMPTS);
                    }
                }
                changed = true;
            }
        }
        if changed {
            self.write_source_page(&mut page)?;
            self.index_page(&page.info)?;
        }
        Ok(())
    }

    /// Process at most one durable 30-second audio window. Native/model work is
    /// deliberately performed after persisting `processing`; opening the collection
    /// converts an interrupted window back to pending and retries its stable range.
    pub fn resume_due_audio_jobs(&mut self) -> Result<()> {
        self.require_integrity_recovered()?;
        self.recover_source_removals()?;
        self.recover_pending_publications()?;
        let now = now_millis()? as u64;
        let mut candidate = None;
        let mut seen = HashSet::new();
        while let Some(entry) = self.audio_scan.next(&self.root, &mut seen)? {
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let Some(page) = self.readable_source_entry(&entry) else {
                continue;
            };
            let source_id = page.info.source_id.clone();
            if let Some(pending_version_id) = page.info.pending_version_id.as_deref() {
                if let Some(audio) = candidate_audio_processing(&page.info, pending_version_id) {
                    if audio.state == "pending" && audio.retry_at_ms.unwrap_or(0) <= now {
                        candidate = Some((
                            source_id,
                            page.info.pending_version_id.clone(),
                            audio.clone(),
                        ));
                        break;
                    }
                }
            }
        }
        let Some((source_id, version_id, snapshot)) = candidate else {
            return Ok(());
        };
        let Some(version_id) = version_id else {
            return Ok(());
        };
        let start = snapshot.next_start_ms;
        let duration = snapshot
            .segment_duration_ms
            .min(MAX_AUDIO_SEGMENT_MS)
            .min(snapshot.duration_ms.saturating_sub(start));
        if duration == 0 {
            self.finish_audio_collection(&source_id, &version_id)?;
            return Ok(());
        }
        {
            let mut page = self.open_source(&source_id)?;
            let audio =
                candidate_audio_processing_mut(&mut page.info, &version_id).ok_or_else(|| {
                    GardenError::Invalid("Pending audio processing state disappeared.".into())
                })?;
            if audio.state != "pending" || audio.next_start_ms != start {
                return Ok(());
            }
            audio.state = "processing".into();
            audio.attempts = audio.attempts.saturating_add(1);
            audio.detail = format!(
                "Transcribing original audio from {start} to {} ms with the pinned local Whisper model. Speaker identity is unavailable.",
                start + duration
            );
            self.write_source_page(&mut page)?;
            self.index_page(&page.info)?;
        }
        let current_page = self.open_source(&source_id)?;
        let version = current_page
            .info
            .versions_seen
            .iter()
            .find(|version| version.source_version_id == version_id)
            .cloned()
            .ok_or_else(|| {
                GardenError::Invalid("Pending audio source version is missing.".into())
            })?;
        let root_asset = self.source_dir(&source_id)?.join(&version.asset);
        let version_asset = self.version_original_path(&source_id, &version)?;
        let path = if current_page.info.current_version_id.as_deref() == Some(version_id.as_str())
            || current_page.info.current_version_id.is_none()
        {
            if version_asset.is_file() {
                version_asset
            } else {
                root_asset
            }
        } else {
            version_asset
        };
        let verified_snapshot =
            match self.verified_asset_snapshot(&path, &version.sha256, &version.format) {
                Ok(snapshot) => snapshot,
                Err(error) => {
                    self.record_original_integrity_failure(&source_id, &version_id, &error)?;
                    return Err(error);
                }
            };
        let original_path = path;
        let path = verified_snapshot.path().to_path_buf();
        let video = snapshot.is_video();
        let audio_usable = snapshot
            .tracks
            .as_ref()
            .is_none_or(|tracks| tracks.audio.present && tracks.audio.decodable);
        let (frames, frame_gaps) = if video {
            self.sample_window_frames(
                &path,
                &version_id,
                start,
                duration,
                snapshot.tracks.as_ref(),
            )
        } else {
            (Vec::new(), Vec::new())
        };
        let visuals = WindowVisuals {
            start_ms: start,
            end_ms: start + duration,
            frames,
            gaps: frame_gaps,
        };
        let outcome = if video && !audio_usable {
            // No decodable speech track: the window still resolves, and the track's own
            // coverage state records why. Visual evidence is not held back by it.
            Ok(crate::media::TranscriptionBatch {
                schema: 1,
                requested_start_ms: start,
                requested_duration_ms: duration,
                processed_duration_ms: duration,
                media_duration_ms: snapshot.duration_ms,
                state: "no_recognized_speech".into(),
                coverage: "partial".into(),
                detail: "This video has no decodable audio track.".into(),
                segments: Vec::new(),
            })
        } else {
            self.audio_processor.install_assets().and_then(|()| {
                self.audio_processor
                    .transcribe_segment(&path, start, duration)
            })
        };
        if crate::processes::stopping() {
            return Err(GardenError::Invalid("Media processing paused for application Quit; its durable window remains resumable.".into()));
        }
        if let Err(error) =
            self.verified_asset_snapshot(&original_path, &version.sha256, &version.format)
        {
            self.record_original_integrity_failure(&source_id, &version_id, &error)?;
            return Err(error);
        }
        match outcome {
            Ok(batch)
                if batch.schema == 1
                    && matches!(batch.state.as_str(), "complete" | "no_recognized_speech")
                    && (batch.state != "no_recognized_speech" || batch.segments.is_empty())
                    && batch.requested_start_ms == start
                    && batch.requested_duration_ms == duration
                    && batch.media_duration_ms.abs_diff(snapshot.duration_ms) <= 2
                    && batch.processed_duration_ms > 0
                    && batch.processed_duration_ms <= duration =>
            {
                let mut page = self.open_source(&source_id)?;
                if page.info.pending_version_id.as_deref() != Some(&version_id) { return Ok(()); }
                let replacement = page.info.current_version_id.is_some();
                let (complete, no_evidence) = {
                    let audio = candidate_audio_processing_mut(&mut page.info, &version_id)
                        .ok_or_else(|| GardenError::Invalid("Pending audio processing state disappeared.".into()))?;
                    let window_end = start.saturating_add(batch.processed_duration_ms);
                    audio.segments.retain(|segment| segment.end_ms <= start || segment.start_ms >= window_end);
                    for (index, mut segment) in batch.segments.into_iter().enumerate() {
                        if segment.start_ms < start || segment.start_ms >= window_end || segment.end_ms <= segment.start_ms {
                            continue;
                        }
                        segment.end_ms = segment.end_ms.min(window_end);
                        segment.segment_id = stable_audio_segment_id(&version_id, start, index);
                        segment.speaker = None;
                        segment.speaker_state = "unidentified".into();
                        audio.segments.push(segment);
                    }
                    audio.segments.sort_by_key(|segment| (segment.start_ms, segment.end_ms, segment.segment_id.clone()));
                    if video {
                        audio.failed_attempts = 0;
                        if snapshot.tracks.as_ref().is_some_and(|tracks| tracks.audio.present) && !audio_usable {
                            audio.gaps.retain(|gap| !(gap.track == "audio" && gap.start_ms == start));
                            audio.gaps.push(MediaGap {
                                track: "audio".into(),
                                start_ms: start,
                                end_ms: window_end,
                                detail: "The audio track could not be decoded, so this interval has no speech evidence.".into(),
                            });
                        }
                        attach_window_visuals(audio, visuals);
                    }
                    audio.next_start_ms = window_end;
                    audio.state = if window_end >= audio.duration_ms { "complete" } else { "pending" }.into();
                    audio.retry_at_ms = None;
                    audio.detail = if video {
                        format!("{} ms examined. Speech is a best-guess Whisper transcript without calibrated confidence; sampled frames carry local OCR and an uncertain classifier. Speech and frame evidence keep separate origins, and intervals between sampled frames are not examined. Compare the original.", audio.next_start_ms)
                    } else {
                        format!("{} ms examined. Local large-v3-turbo Whisper output is a best-guess transcript without calibrated confidence or alternatives. Silence, overlap, accent/noise effects, and unrecognized speech are not distinguishable from omitted words; timestamps are estimates and speakers remain unidentified. Compare the original.", audio.next_start_ms)
                    };
                    if audio.state == "complete" && !audio.has_evidence() && replacement {
                        audio.detail = format!("{} ms examined. No speech passage or frame evidence was recognized in this replacement. This does not distinguish silence, background noise, overlap, or unintelligible speech. The prior published evidence and original remain current; compare this exact candidate original.", audio.next_start_ms);
                    }
                    (audio.state == "complete", !audio.has_evidence())
                };
                settle_completed_media(&mut page, &version_id, replacement, complete, no_evidence);
                let body = source_body(&page.info, "", None);
                page.body = body.clone();
                page.markdown = serialize_page(&page.info, &body)?;
                self.publish_updated_page(&page)?;
            }
            Ok(batch) => self.fail_audio_attempt(&source_id, &version_id, format!("The local recognizer returned an incomplete or misaligned result for {start}–{} ms (reported request {}–{} ms, media duration {} ms, examined {} ms). The same range remains resumable.", start + duration, batch.requested_start_ms, batch.requested_start_ms.saturating_add(batch.requested_duration_ms), batch.media_duration_ms, batch.processed_duration_ms), visuals)?,
            Err(error) => self.fail_audio_attempt(&source_id, &version_id, error, visuals)?,
        }
        Ok(())
    }

    fn fail_audio_attempt(
        &mut self,
        source_id: &str,
        version_id: &str,
        error: String,
        visuals: WindowVisuals,
    ) -> Result<()> {
        let mut page = self.open_source(source_id)?;
        if page.info.pending_version_id.as_deref() != Some(version_id) {
            return Ok(());
        }
        let replacement = page.info.current_version_id.is_some();
        let Some(audio) = candidate_audio_processing_mut(&mut page.info, version_id) else {
            return Ok(());
        };
        audio.failed_attempts = audio.failed_attempts.saturating_add(1);
        if audio.is_video() && audio.failed_attempts >= MAX_AUDIO_FAILED_ATTEMPTS {
            // A damaged window must not discard the rest of the video: record the gap, keep this
            // window's frames, and give the next window its own retry budget.
            let window_end = visuals.end_ms.min(audio.duration_ms);
            audio
                .gaps
                .retain(|gap| !(gap.track == "audio" && gap.start_ms == visuals.start_ms));
            audio.gaps.push(MediaGap {
                track: "audio".into(),
                start_ms: visuals.start_ms,
                end_ms: window_end,
                detail: format!(
                    "Speech for this interval could not be decoded after {} attempts: {error}",
                    audio.failed_attempts
                ),
            });
            attach_window_visuals(audio, visuals);
            audio.failed_attempts = 0;
            audio.next_start_ms = window_end;
            audio.state = if window_end >= audio.duration_ms {
                "complete"
            } else {
                "pending"
            }
            .into();
            audio.retry_at_ms = None;
            audio.detail = format!("{} ms examined. One or more intervals could not be decoded and are listed as gaps; evidence from other intervals and from the other track is retained.", audio.next_start_ms);
            let complete = audio.state == "complete";
            let no_evidence = !audio.has_evidence();
            settle_completed_media(&mut page, version_id, replacement, complete, no_evidence);
        } else if audio.failed_attempts >= MAX_AUDIO_FAILED_ATTEMPTS {
            audio.state = "failed".into();
            audio.retry_at_ms = None;
            audio.detail = format!(
                "Local transcription stopped after {} failed attempts for this source version: {error}. The exact retained original and any previously published transcript remain available; a new source version has an independent retry budget.",
                audio.failed_attempts
            );
        } else {
            let seconds = (1_u64 << audio.attempts.min(10)).min(3600);
            audio.state = "pending".into();
            audio.retry_at_ms = Some(now_millis()? as u64 + seconds * 1000);
            audio.detail = format!(
                "Local transcription could not finish this range ({}/{} failed attempts): {error}. It will retry automatically within this source version's bounded budget; the retained original remains playable.",
                audio.failed_attempts, MAX_AUDIO_FAILED_ATTEMPTS
            );
        }
        let body = source_body(&page.info, "", None);
        page.body = body.clone();
        page.markdown = serialize_page(&page.info, &body)?;
        self.publish_updated_page(&page)
    }

    fn finish_audio_collection(&mut self, source_id: &str, version_id: &str) -> Result<()> {
        let mut page = self.open_source(source_id)?;
        if page.info.pending_version_id.as_deref() != Some(version_id) {
            return Ok(());
        }
        page.info.current_version_id = Some(version_id.into());
        page.info.pending_version_id = None;
        page.info.update_status = None;
        page.info.semantic_state = "unavailable".into();
        if let Some(audio) = candidate_audio_processing_mut(&mut page.info, version_id) {
            audio.state = "complete".into();
        }
        promote_candidate_audio(&mut page.info, version_id);
        let body = source_body(&page.info, "", None);
        page.body = body.clone();
        page.markdown = serialize_page(&page.info, &body)?;
        self.publish_updated_page(&page)
    }

    fn publish_updated_page(&mut self, page: &SourcePage) -> Result<()> {
        let path = self.page_path(&page.info.source_id)?;
        commit_publication(
            &self.root,
            vec![(path.clone(), page.markdown.as_bytes().to_vec())],
            &HashMap::from([(path, page.disk_markdown.as_bytes().to_vec())]),
            None,
        )?;
        self.index_page(&page.info)
    }

    fn publish_knowledge(
        &mut self,
        source: &mut SourcePage,
        source_text: &str,
        draft: KnowledgeDraft,
        identity_overrides: &HashMap<String, String>,
    ) -> Result<()> {
        let prior_pages = source.info.knowledge_pages.clone();
        if source.info.current_version_id.is_none() {
            if let Some(version_id) = source.info.pending_version_id.as_deref() {
                if let Some(version) = source
                    .info
                    .versions_seen
                    .iter()
                    .find(|version| version.source_version_id == version_id)
                    .cloned()
                {
                    let candidate = self.version_original_path(&source.info.source_id, &version)?;
                    if candidate.exists() {
                        self.staged_originals.push(OriginalPublication {
                            destination: self
                                .source_dir(&source.info.source_id)?
                                .join(generation_asset(&version.asset, &version.sha256)),
                            source: candidate,
                            proposed_digest: version.sha256.clone(),
                        });
                        source.info.original_name = version.original_name.clone();
                        source.info.asset = generation_asset(&version.asset, &version.sha256);
                        source.info.sha256 = version.sha256.clone();
                        source.info.bytes = version.bytes;
                        source.info.format = version.format.clone();
                        source.info.line_count = source_text.lines().count();
                    }
                }
            }
        }
        let source_version_id = source
            .info
            .pending_version_id
            .as_deref()
            .unwrap_or(&source.info.sha256);
        if draft.entities.len() > 500
            || draft.facts.len() > 2_000
            || draft.relationships.len() > 2_000
        {
            return Err(GardenError::Invalid(
                "Semantic result exceeded its safe record limit.".into(),
            ));
        }
        let pages_dir = self.root.join("pages");
        fs::create_dir_all(&pages_dir)?;
        let mut by_label = std::collections::HashMap::new();
        let mut page_records = Vec::new();
        for entity in &draft.entities {
            let evidence = validate_evidence(source_text, &entity.evidence)?;
            if entity.kind.trim().is_empty() || entity.label.trim().is_empty() {
                return Err(GardenError::Invalid(
                    "Semantic entity has no type or label.".into(),
                ));
            }
            let page_id = identity_overrides
                .get(&entity.label)
                .cloned()
                .unwrap_or_else(|| {
                    stable_page_id(entity, &source.info.source_id, Some(source_text))
                });
            let summary = KnowledgePageSummary {
                page_id: page_id.clone(),
                title: entity.label.clone(),
                kind: entity.kind.clone(),
                path: format!("pages/{page_id}.md"),
            };
            by_label
                .entry(entity.label.as_str())
                .or_insert_with(Vec::new)
                .push(summary.clone());
            page_records.push((entity, summary, evidence));
        }
        let page_for = |label: &str| -> Result<&KnowledgePageSummary> {
            match by_label.get(label).map(Vec::as_slice) {
                Some([page]) => Ok(page),
                Some(_) => Err(GardenError::Invalid(format!(
                    "Semantic identity is ambiguous for `{label}`."
                ))),
                None => Err(GardenError::Invalid(format!(
                    "Semantic item refers to missing entity `{label}`."
                ))),
            }
        };
        let mut contents = std::collections::HashMap::<String, String>::new();
        for (entity, summary, evidence) in &page_records {
            let facts = draft
                .facts
                .iter()
                .filter(|fact| fact.subject == entity.label)
                .collect::<Vec<_>>();
            let relationships = draft
                .relationships
                .iter()
                .filter(|rel| rel.from == entity.label || rel.to == entity.label)
                .collect::<Vec<_>>();
            let fact_records = facts
                .iter()
                .map(|fact| {
                    let evidence = validate_evidence(source_text, &fact.evidence)?;
                    Ok(FactRecord {
                        fact_id: stable_fact_id(
                            &summary.page_id,
                            &fact.property,
                            fact.record_key.as_deref(),
                        ),
                        subject_page_id: summary.page_id.clone(),
                        property: fact.property.clone(),
                        record_key: fact.record_key.clone(),
                        value: fact.value.clone(),
                        qualifier: evidence.qualifier.clone(),
                        origin: evidence.origin.clone(),
                        evidence,
                        supports: vec![SupportRecord {
                            source_id: source.info.source_id.clone(),
                            source_version_id: source
                                .info
                                .pending_version_id
                                .clone()
                                .unwrap_or_else(|| source.info.sha256.clone()),
                            value: fact.value.clone(),
                            qualifier: fact.evidence.qualifier.clone(),
                            origin: fact.evidence.origin.clone(),
                            evidence: validate_evidence(source_text, &fact.evidence)?,
                        }],
                        manual_correction: None,
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            let relationship_records = relationships
                .iter()
                .map(|relationship| {
                    let from = page_for(&relationship.from)?;
                    let to = page_for(&relationship.to)?;
                    let evidence = validate_evidence(source_text, &relationship.evidence)?;
                    Ok(RelationshipRecord {
                        relationship_id: stable_relationship_id(
                            &from.page_id,
                            &to.page_id,
                            &relationship.kind,
                        ),
                        from_page_id: from.page_id.clone(),
                        to_page_id: to.page_id.clone(),
                        kind: relationship.kind.clone(),
                        qualifier: relationship.qualifier.clone(),
                        origin: evidence.origin.clone(),
                        evidence,
                        supports: vec![SupportRecord {
                            source_id: source.info.source_id.clone(),
                            source_version_id: source
                                .info
                                .pending_version_id
                                .clone()
                                .unwrap_or_else(|| source.info.sha256.clone()),
                            value: relationship.kind.clone(),
                            qualifier: relationship.qualifier.clone(),
                            origin: relationship.evidence.origin.clone(),
                            evidence: validate_evidence(source_text, &relationship.evidence)?,
                        }],
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            let mut tag_records = Vec::<TagRecord>::new();
            {
                let mut add_tag = |label: &str, evidence: EvidenceLocation| -> Result<()> {
                    let normalized = normalize_tag(label)?;
                    let support = TagSupport {
                        source_id: source.info.source_id.clone(),
                        source_version_id: source
                            .info
                            .pending_version_id
                            .clone()
                            .unwrap_or_else(|| source.info.sha256.clone()),
                        value: label.trim().trim_start_matches('#').to_owned(),
                        qualifier: evidence.qualifier.clone(),
                        origin: evidence.origin.clone(),
                        evidence,
                    };
                    if let Some(existing) = tag_records
                        .iter_mut()
                        .find(|tag| tag.normalized == normalized)
                    {
                        if !existing.supports.iter().any(|old| {
                            old.source_id == support.source_id
                                && old.source_version_id == support.source_version_id
                                && old.evidence.byte_start == support.evidence.byte_start
                        }) {
                            existing.supports.push(support);
                        }
                    } else {
                        tag_records.push(TagRecord {
                            normalized,
                            label: label.trim().trim_start_matches('#').to_owned(),
                            supports: vec![support],
                        });
                    }
                    Ok(())
                };
                for tag in draft.tags.iter().filter(|tag| tag.subject == entity.label) {
                    add_tag(&tag.label, validate_evidence(source_text, &tag.evidence)?)?;
                }
                for fact in fact_records
                    .iter()
                    .filter(|fact| fact.property.eq_ignore_ascii_case("location"))
                {
                    add_tag(&fact.value, fact.evidence.clone())?;
                }
            }
            tag_records.sort_by(|left, right| left.normalized.cmp(&right.normalized));
            let mut body = format!("# {}\n\n## Facts\n", escape_heading(&entity.label));
            if facts.is_empty() {
                body.push_str("\nNo facts were selected for this page.\n");
            }
            for fact in &fact_records {
                let basis = match fact.evidence.offset_basis {
                    EvidenceOffsetBasis::PreservedText => "preserved source text",
                    EvidenceOffsetBasis::ExtractedOfficeProjection => {
                        "extracted Office projection; offsets are not original package byte offsets"
                    }
                    EvidenceOffsetBasis::ExtractedContainerProjection => "extracted container projection; offsets are not original container byte offsets",
                    EvidenceOffsetBasis::ExtractedPdfProjection => "extracted PDF projection; offsets are not original PDF byte offsets",
                    EvidenceOffsetBasis::ExtractedImageProjection => "extracted image projection; offsets are not original image byte offsets",
                    EvidenceOffsetBasis::ExtractedConversationProjection => "extracted conversation projection; offsets are not original export byte offsets",
                    EvidenceOffsetBasis::WebVisibleText => {
                        "extracted web visible-text projection; offsets are not downloaded HTML byte offsets"
                    }
                    EvidenceOffsetBasis::ExtractedVideoProjection => "extracted video frame projection; offsets are not original video byte offsets; frame text is unverified OCR, not an authenticated capture time",
                    EvidenceOffsetBasis::AudioTranscript => {
                        "machine-generated transcript; audio wording and speaker remain unverified"
                    }
                };
                let locator = fact
                    .evidence
                    .source_location
                    .as_deref()
                    .map(|value| format!(" · original locator: {value}"))
                    .unwrap_or_default();
                let audio_link = if matches!(
                    fact.evidence.offset_basis,
                    EvidenceOffsetBasis::AudioTranscript
                        | EvidenceOffsetBasis::ExtractedVideoProjection
                ) {
                    fact.evidence
                        .source_location
                        .as_deref()
                        .and_then(audio_start_from_locator)
                        .map(|start_ms| {
                            format!(
                                " · [{}]({})",
                                if matches!(
                                    fact.evidence.offset_basis,
                                    EvidenceOffsetBasis::ExtractedVideoProjection
                                ) {
                                    "Open retained media at this timestamp"
                                } else {
                                    "Open audio at this timestamp"
                                },
                                audio_seek_href(
                                    &source.info.source_id,
                                    Some((source_version_id, &source.info.asset)),
                                    start_ms,
                                )
                            )
                        })
                        .unwrap_or_default()
                } else {
                    String::new()
                };
                let (line_basis, byte_basis) = match fact.evidence.offset_basis {
                    EvidenceOffsetBasis::PreservedText => ("source lines", "source bytes"),
                    EvidenceOffsetBasis::ExtractedOfficeProjection => {
                        ("extracted projection lines", "extracted projection bytes")
                    }
                    EvidenceOffsetBasis::ExtractedContainerProjection => {
                        ("container projection lines", "container projection bytes")
                    }
                    EvidenceOffsetBasis::ExtractedPdfProjection => {
                        ("PDF projection lines", "PDF projection bytes")
                    }
                    EvidenceOffsetBasis::ExtractedImageProjection => {
                        ("image projection lines", "image projection bytes")
                    }
                    EvidenceOffsetBasis::ExtractedConversationProjection => {
                        ("message projection lines", "message projection bytes")
                    }
                    EvidenceOffsetBasis::WebVisibleText => (
                        "visible-text projection lines",
                        "visible-text projection bytes",
                    ),
                    EvidenceOffsetBasis::ExtractedVideoProjection => (
                        "video frame projection lines",
                        "video frame projection bytes",
                    ),
                    EvidenceOffsetBasis::AudioTranscript => {
                        ("transcript lines", "transcript bytes")
                    }
                };
                let guidance = if fact.evidence.offset_basis == EvidenceOffsetBasis::AudioTranscript
                {
                    "The offsets refer to the transcript text. Open the retained original and seek manually to the timestamp; precise seeking is unavailable."
                } else if fact.evidence.offset_basis != EvidenceOffsetBasis::PreservedText {
                    "The retained original opens as a fallback; the offsets above refer to the stated extracted projection."
                } else {
                    "Original opens at the beginning; use these source lines and byte offsets to locate this passage."
                };
                let container_link = if fact.evidence.offset_basis
                    == EvidenceOffsetBasis::ExtractedContainerProjection
                {
                    fact.evidence
                        .source_location
                        .as_deref()
                        .map(|location| {
                            format!(
                                " · [View retained part](?container_source={}&version={}&asset={}&locator={})",
                                source.info.source_id, source_version_id, source.info.asset,
                                percent_encoding::utf8_percent_encode(
                                    location,
                                    percent_encoding::NON_ALPHANUMERIC
                                )
                            )
                        })
                        .unwrap_or_default()
                } else {
                    String::new()
                };
                body.push_str(&format!(
                    "\n- **{}:** {}{}\n  - Fact identity: `{}`\n  - Evidence: “{}”\n  - Origin: {} · {} {}–{}, {} {}–{} · {}{}\n  - {}\n  - Links: [Source page](../sources/{}/index.md) · [Retained original](../sources/{}/{}){}\n",
                    escape_markdown(&fact.property.replace('_', " ")), escape_markdown(&fact.value), fact.qualifier.as_deref().map(|q| format!(" ({})", escape_markdown(q))).unwrap_or_default(), fact.fact_id,
                    escape_markdown(&fact.evidence.quote), escape_markdown(&fact.origin), line_basis, fact.evidence.line_start, fact.evidence.line_end,
                    byte_basis, fact.evidence.byte_start, fact.evidence.byte_end, basis, locator, guidance, &source.info.source_id["source-".len()..],
                    &source.info.source_id["source-".len()..], source.info.asset, format_args!("{audio_link}{container_link}")
                ));
            }
            body.push_str("\n## Relationships\n");
            if relationships.is_empty() {
                body.push_str("\nNo relationships were selected for this page.\n");
            }
            for relationship in &relationship_records {
                let from = page_records
                    .iter()
                    .find(|(_, page, _)| page.page_id == relationship.from_page_id)
                    .map(|(entity, page, _)| (entity, page))
                    .unwrap();
                let to = page_records
                    .iter()
                    .find(|(_, page, _)| page.page_id == relationship.to_page_id)
                    .map(|(entity, page, _)| (entity, page))
                    .unwrap();
                let (line_basis, byte_basis, locator, guidance) = match relationship
                    .evidence
                    .offset_basis
                {
                    EvidenceOffsetBasis::PreservedText => (
                        "source lines",
                        "source bytes",
                        String::new(),
                        "Original opens at the beginning; use these source lines and byte offsets to locate this passage.",
                    ),
                    EvidenceOffsetBasis::ExtractedOfficeProjection => (
                        "extracted projection lines",
                        "extracted projection bytes",
                        relationship
                            .evidence
                            .source_location
                            .as_deref()
                            .map(|location| format!(" · original locator: {location}"))
                            .unwrap_or_default(),
                        "The original opens as a fallback; use the OOXML part and location above to find the extracted passage.",
                    ),
                    EvidenceOffsetBasis::ExtractedContainerProjection => (
                        "container projection lines", "container projection bytes",
                        relationship.evidence.source_location.as_deref().map(|location| format!(" · original locator: {location}")).unwrap_or_default(),
                        "The original opens as a fallback; use the message part or archive member locator to find the passage.",
                    ),
                    EvidenceOffsetBasis::ExtractedPdfProjection => (
                        "PDF projection lines", "PDF projection bytes",
                        relationship.evidence.source_location.as_deref().map(|location| format!(" · PDF locator: {location}")).unwrap_or_default(),
                        "The original opens at the beginning as a disclosed fallback; use the PDF page and PDF-point region above.",
                    ),
                    EvidenceOffsetBasis::ExtractedImageProjection => (
                        "image projection lines",
                        "image projection bytes",
                        relationship
                            .evidence
                            .source_location
                            .as_deref()
                            .map(|location| format!(" · image locator: {location}"))
                            .unwrap_or_default(),
                        "Open the image preview or retained original using the normalized region locator; whole-image fallback when no region exists.",
                    ),
                    EvidenceOffsetBasis::ExtractedConversationProjection => (
                        "message projection lines", "message projection bytes",
                        relationship.evidence.source_location.as_deref().map(|location| format!(" · message locator: {location}")).unwrap_or_default(),
                        "The original opens as a fallback; use the session, message and supplied order above to locate the recorded assertion.",
                    ),
                    EvidenceOffsetBasis::WebVisibleText => (
                        "visible-text projection lines",
                        "visible-text projection bytes",
                        relationship
                            .evidence
                            .source_location
                            .as_deref()
                            .map(|location| format!(" · original locator: {location}"))
                            .unwrap_or_default(),
                        "The retained original opens as a fallback; offsets refer to the stated web visible-text projection.",
                    ),
                    EvidenceOffsetBasis::ExtractedVideoProjection => (
                        "video frame projection lines",
                        "video frame projection bytes",
                        relationship
                            .evidence
                            .source_location
                            .as_deref()
                            .map(|location| format!(" · video locator: {location}"))
                            .unwrap_or_default(),
                        "Open the on-demand frame preview or retained original at the stated frame time; frame text is unverified OCR and not an authenticated capture time.",
                    ),
                    EvidenceOffsetBasis::AudioTranscript => (
                        "transcript lines",
                        "transcript bytes",
                        relationship
                            .evidence
                            .source_location
                            .as_deref()
                            .map(|value| format!(" · audio locator: {value}"))
                            .unwrap_or_default(),
                        "Open the retained original and seek manually to the timestamp; precise seeking is unavailable. The statement is machine-transcribed and unverified.",
                    ),
                };
                let audio_link = if matches!(
                    relationship.evidence.offset_basis,
                    EvidenceOffsetBasis::AudioTranscript
                        | EvidenceOffsetBasis::ExtractedVideoProjection
                ) {
                    relationship
                        .evidence
                        .source_location
                        .as_deref()
                        .and_then(audio_start_from_locator)
                        .map(|start_ms| {
                            format!(
                                " · [{}]({})",
                                if matches!(
                                    relationship.evidence.offset_basis,
                                    EvidenceOffsetBasis::ExtractedVideoProjection
                                ) {
                                    "Open retained media at this timestamp"
                                } else {
                                    "Open audio at this timestamp"
                                },
                                audio_seek_href(
                                    &source.info.source_id,
                                    Some((source_version_id, &source.info.asset)),
                                    start_ms,
                                )
                            )
                        })
                        .unwrap_or_default()
                } else {
                    String::new()
                };
                let container_link = if relationship.evidence.offset_basis
                    == EvidenceOffsetBasis::ExtractedContainerProjection
                {
                    relationship
                        .evidence
                        .source_location
                        .as_deref()
                        .map(|location| {
                            format!(
                                " · [View retained part](?container_source={}&version={}&asset={}&locator={})",
                                source.info.source_id, source_version_id, source.info.asset,
                                percent_encoding::utf8_percent_encode(
                                    location,
                                    percent_encoding::NON_ALPHANUMERIC
                                )
                            )
                        })
                        .unwrap_or_default()
                } else {
                    String::new()
                };
                body.push_str(&format!(
                    "\n- [{}](../pages/{}.md) — **{} →** — [{}](../pages/{}.md){}\n  - Relationship identity: `{}`\n  - Evidence: “{}”\n  - Origin: {} · {} {}–{}, {} {}–{}{}\n  - {}\n  - Links: [Source page](../sources/{}/index.md) · [Retained original](../sources/{}/{}){}\n",
                    escape_markdown(&from.0.label), from.1.page_id, escape_markdown(&relationship.kind.replace('_', " ")), escape_markdown(&to.0.label), to.1.page_id,
                    relationship.qualifier.as_deref().map(|q| format!(" (qualifier: {})", escape_markdown(q))).unwrap_or_default(), relationship.relationship_id,
                    escape_markdown(&relationship.evidence.quote), escape_markdown(&relationship.origin), line_basis, relationship.evidence.line_start, relationship.evidence.line_end,
                    byte_basis, relationship.evidence.byte_start, relationship.evidence.byte_end, locator, guidance, &source.info.source_id["source-".len()..],
                    &source.info.source_id["source-".len()..], source.info.asset, format_args!("{audio_link}{container_link}")
                ));
            }
            body.push_str("\n## Tags\n");
            if tag_records.is_empty() {
                body.push_str("\nNo supported tags were selected for this page.\n");
            }
            for tag in &tag_records {
                let support = &tag.supports[0];
                let (basis, line_label, byte_label, guidance) =
                    evidence_display_basis(support.evidence.offset_basis);
                let locator = support
                    .evidence
                    .source_location
                    .as_deref()
                    .map(|value| format!(" · source locator: {value}"))
                    .unwrap_or_default();
                body.push_str(&format!(
                    "\n- **#{}** · {}\n  - Evidence: “{}” · {} {}–{}, {} {}–{} · {}{}\n  - {}\n",
                    escape_markdown(&tag.label),
                    escape_markdown(&tag.normalized),
                    escape_markdown(&support.evidence.quote),
                    line_label,
                    support.evidence.line_start,
                    support.evidence.line_end,
                    byte_label,
                    support.evidence.byte_start,
                    support.evidence.byte_end,
                    basis,
                    locator,
                    guidance,
                ));
            }
            let header = serde_yaml_ng::to_string(&KnowledgePageHeader {
                schema: 1,
                page_id: summary.page_id.clone(),
                source_id: source.info.source_id.clone(),
                title: summary.title.clone(),
                kind: summary.kind.clone(),
                evidence: evidence.clone(),
                facts: fact_records,
                relationships: relationship_records,
                tags: tag_records,
                owner_content: Vec::new(),
                uninterpreted_owner_edits: Vec::new(),
                owner_metadata: std::collections::BTreeMap::new(),
                external_edit_status: None,
            })?;
            contents.insert(
                summary.page_id.clone(),
                format!("---\n{header}---\n\n{body}"),
            );
        }
        // Validate all facts and relationship evidence even when attached to a page without an entity record.
        for fact in &draft.facts {
            let _ = page_for(&fact.subject)?;
            validate_evidence(source_text, &fact.evidence)?;
        }
        for relationship in &draft.relationships {
            let _ = page_for(&relationship.from)?;
            let _ = page_for(&relationship.to)?;
            validate_evidence(source_text, &relationship.evidence)?;
        }
        let mut foreign_replacement_sources = std::collections::HashSet::new();
        for page in &prior_pages {
            if contents.contains_key(&page.page_id) {
                continue;
            }
            let path = self.knowledge_path(&page.page_id)?;
            if !path.exists() {
                continue;
            }
            let mut old = read_knowledge_header(&path)?;
            ensure_legacy_supports(&mut old);
            self.capture_manual_fact_corrections(&mut old, &path)?;
            let replaced_sources = self.replacement_sources(&old, source)?;
            foreign_replacement_sources.extend(
                replaced_sources
                    .iter()
                    .filter(|id| *id != &source.info.source_id)
                    .cloned(),
            );
            mark_arrival_fallback(source, &replaced_sources);
            check_omission_evidence(&old.facts, &[], &replaced_sources, source_text)?;
            old.facts = self.reconcile_facts(old.facts, Vec::new(), &replaced_sources)?;
            old.relationships =
                self.reconcile_relationships(old.relationships, Vec::new(), &replaced_sources)?;
            old.tags = self.reconcile_tags(old.tags, Vec::new(), &replaced_sources);
            contents.insert(
                page.page_id.clone(),
                self.render_knowledge_page(old, &std::collections::HashMap::new())?,
            );
        }
        let draft_labels = page_records
            .iter()
            .map(|(_, page, _)| (page.page_id.clone(), page.title.clone()))
            .collect::<std::collections::HashMap<_, _>>();
        let destinations = self.publication_paths(contents.keys().cloned())?;
        for (page_id, markdown) in &mut contents {
            let path = &destinations[page_id];
            let mut header = parse_knowledge_header(markdown)?;
            if path.exists() {
                let mut old = read_knowledge_header(path)?;
                ensure_legacy_supports(&mut old);
                self.capture_manual_fact_corrections(&mut old, path)?;
                let replaced_sources = self.replacement_sources(&old, source)?;
                foreign_replacement_sources.extend(
                    replaced_sources
                        .iter()
                        .filter(|id| *id != &source.info.source_id)
                        .cloned(),
                );
                mark_arrival_fallback(source, &replaced_sources);
                check_omission_evidence(&old.facts, &header.facts, &replaced_sources, source_text)?;
                header.facts = self.reconcile_facts(old.facts, header.facts, &replaced_sources)?;
                header.relationships = self.reconcile_relationships(
                    old.relationships,
                    header.relationships,
                    &replaced_sources,
                )?;
                header.tags = self.reconcile_tags(old.tags, header.tags, &replaced_sources);
                header.title = old.title;
                header.owner_content = old.owner_content;
                header.uninterpreted_owner_edits = old.uninterpreted_owner_edits;
                header.owner_metadata = old.owner_metadata;
                header.external_edit_status = old.external_edit_status;
            }
            let needs_labels = header.relationships.iter().any(|rel| {
                !draft_labels.contains_key(&rel.from_page_id)
                    || !draft_labels.contains_key(&rel.to_page_id)
            });
            let labels = if needs_labels {
                self.knowledge_page_labels()?
            } else {
                HashMap::new()
            };
            *markdown = self.render_knowledge_page_at(header, &draft_labels, &labels, path)?;
        }
        // A replacement can remove an old source's relationship to a scoped
        // person page that is not itself in the incoming draft. Reconcile those
        // foreign pages before deciding whether the source still supports current
        // knowledge, withdrawing only the replaced source's own support records.
        for source_id in foreign_replacement_sources.iter() {
            let source_path = self.page_path(source_id)?;
            if !source_path.exists() {
                continue;
            }
            let replaced_source = read_page(&source_path)?;
            for summary in &replaced_source.info.knowledge_pages {
                if contents.contains_key(&summary.page_id) {
                    continue;
                }
                let page_path = self.knowledge_path(&summary.page_id)?;
                if !page_path.exists() {
                    continue;
                }
                let mut header = read_knowledge_header(&page_path)?;
                ensure_legacy_supports(&mut header);
                self.capture_manual_fact_corrections(&mut header, &page_path)?;
                if !knowledge_header_supported_by(&header, source_id) {
                    continue;
                }
                let removed_source = std::collections::HashSet::from([source_id.clone()]);
                header.facts = self.reconcile_facts(header.facts, Vec::new(), &removed_source)?;
                header.relationships = self.reconcile_relationships(
                    header.relationships,
                    Vec::new(),
                    &removed_source,
                )?;
                header.tags = self.reconcile_tags(header.tags, Vec::new(), &removed_source);
                contents.insert(
                    summary.page_id.clone(),
                    self.render_knowledge_page(header, &std::collections::HashMap::new())?,
                );
            }
        }
        for source_id in foreign_replacement_sources {
            let path = self.page_path(&source_id)?;
            if !path.exists() {
                continue;
            }
            let mut replaced_source = read_page(&path)?;
            self.remember_publication_base(&path, replaced_source.markdown.as_bytes());
            let mut may_still_support_current_knowledge = false;
            for summary in &replaced_source.info.knowledge_pages {
                let markdown = if let Some(markdown) = contents.get(&summary.page_id) {
                    markdown.clone()
                } else {
                    let page_path = self.knowledge_path(&summary.page_id)?;
                    match read_bounded_text(&page_path, MAX_PAGE_BYTES) {
                        Ok(markdown) => markdown,
                        Err(_) => {
                            may_still_support_current_knowledge = true;
                            break;
                        }
                    }
                };
                match parse_knowledge_header(&markdown) {
                    Ok(header) if knowledge_header_supported_by(&header, &source_id) => {
                        may_still_support_current_knowledge = true;
                        break;
                    }
                    Ok(_) => {}
                    Err(_) => {
                        may_still_support_current_knowledge = true;
                        break;
                    }
                }
            }
            if may_still_support_current_knowledge {
                continue;
            }
            let Some(current_version_id) = replaced_source.info.current_version_id.clone() else {
                continue;
            };
            let Some(current_version) = replaced_source
                .info
                .versions_seen
                .iter_mut()
                .find(|version| version.source_version_id == current_version_id)
            else {
                continue;
            };
            current_version.state = "superseded".into();
            replaced_source.markdown =
                serialize_page(&replaced_source.info, &replaced_source.body)?;
            self.staged_publication
                .push((path, replaced_source.markdown.into_bytes()));
        }
        // Revalidate moves during rendering once for the entire publication.
        let mut final_paths = self.publication_paths(contents.keys().cloned())?;
        for (page_id, markdown) in contents {
            let path = final_paths.remove(&page_id).expect("validated destination");
            if destinations
                .get(&page_id)
                .is_some_and(|prior| *prior != path)
            {
                return Err(GardenError::Invalid(
                    "A page moved during publication; retry reconciliation.".into(),
                ));
            }
            self.staged_publication.push((path, markdown.into_bytes()));
        }
        for tag in &draft.tags {
            let _ = page_for(&tag.subject)?;
            validate_tag_label(&tag.label)?;
            validate_evidence(source_text, &tag.evidence)?;
        }
        source.info.knowledge_pages = page_records
            .iter()
            .map(|(_, summary, _)| summary.clone())
            .collect();
        source.knowledge_pages = source.info.knowledge_pages.clone();
        source.info.semantic_decisions = draft.decisions;
        if let Some(version_id) = source.info.pending_version_id.take() {
            source.info.current_version_id = Some(version_id.clone());
            let coverage_complete = source
                .info
                .extraction_coverage
                .as_ref()
                .is_none_or(|parts| {
                    parts
                        .iter()
                        .all(|part| part.status == CoverageStatus::Complete)
                });
            if let Some(version) = source
                .info
                .versions_seen
                .iter_mut()
                .find(|version| version.source_version_id == version_id)
            {
                version.state = "complete".into();
                version.coverage = if coverage_complete {
                    "complete"
                } else {
                    "partial"
                }
                .into();
            }
        }
        source.info.update_status = None;
        if source.info.extraction_coverage.is_none() {
            source.info.extraction_detail = format!(
                "Semantic facts and relationships are current from source version {}.",
                source
                    .info
                    .current_version_id
                    .as_deref()
                    .unwrap_or("unknown")
            );
        }
        source.info.semantic_state = "complete".into();
        source.body = replace_semantic_section(&source.body, &source.info.knowledge_pages);
        source.markdown = serialize_page(&source.info, &source.body)?;
        Ok(())
    }

    fn apply_replacement(
        &mut self,
        source: &mut SourcePage,
        source_version_id: &str,
        source_text: &str,
        draft: KnowledgeDraft,
    ) -> Result<()> {
        let Some(candidate) = source
            .info
            .versions_seen
            .iter()
            .find(|version| version.source_version_id == source_version_id)
            .cloned()
        else {
            return Err(GardenError::Invalid(
                "The pending source version is missing.".into(),
            ));
        };
        let same_entity = draft.entities.iter().any(|entity| {
            source.info.knowledge_pages.iter().any(|page| {
                page.kind.eq_ignore_ascii_case(&entity.kind) && page.title == entity.label
            })
        });
        let complete_replacement = draft.source_update.as_ref().is_some_and(|decision| {
            decision.role == SourceUpdateRole::CompleteReplacement
                && decision.certainty >= 0.8
                && decision.certainty.is_finite()
        });
        let stable_fact_key_overlap = if matches!(source.info.format.as_str(), "docx" | "pptx") {
            draft.entities.iter().any(|entity| {
                let page_id = stable_page_id(entity, &source.info.source_id, Some(source_text));
                let path = self.root.join("pages").join(format!("{page_id}.md"));
                let Ok(existing) = read_knowledge_header(&path) else {
                    return false;
                };
                draft
                    .facts
                    .iter()
                    .filter(|fact| fact.subject == entity.label)
                    .any(|fact| {
                        fact.record_key.as_deref().is_some_and(|key| {
                            existing.facts.iter().any(|record| {
                                record.fact_id
                                    == stable_fact_id(&page_id, &fact.property, Some(key))
                            })
                        })
                    })
            })
        } else {
            false
        };
        let complete_extraction = source
            .info
            .extraction_coverage
            .as_ref()
            .is_none_or(|parts| {
                parts
                    .iter()
                    .all(|part| part.status == CoverageStatus::Complete)
            });
        let field_aligned_office_refresh = !complete_replacement
            && draft
                .source_update
                .as_ref()
                .is_some_and(|decision| decision.role == SourceUpdateRole::Unknown)
            && matches!(source.info.format.as_str(), "docx" | "pptx")
            && same_entity
            && stable_fact_key_overlap
            && complete_extraction
            && !draft.facts.is_empty();
        if (!complete_replacement && !field_aligned_office_refresh) || !same_entity {
            return self.retain_non_authoritative_update(
                source,
                source_version_id,
                draft.source_update.as_ref(),
            );
        }
        // Field-aligned Office refreshes continue through the ordinary version
        // promotion path so the current metadata, original asset, and facts all
        // refer to the same acquired version. `replacement_sources` remains empty
        // for an unknown role, so omitted supports are retained.
        let draft = if field_aligned_office_refresh {
            let mut aligned = draft;
            aligned.facts.retain(|fact| {
                let Some(key) = fact.record_key.as_deref() else {
                    return false;
                };
                let page_id = aligned
                    .entities
                    .iter()
                    .find(|entity| entity.label == fact.subject)
                    .map(|entity| {
                        stable_page_id(entity, &source.info.source_id, Some(source_text))
                    });
                let Some(page_id) = page_id else {
                    return false;
                };
                let path = self.root.join("pages").join(format!("{page_id}.md"));
                read_knowledge_header(&path).is_ok_and(|existing| {
                    existing.facts.iter().any(|record| {
                        record.fact_id == stable_fact_id(&page_id, &fact.property, Some(key))
                    })
                })
            });
            aligned.entities.retain(|entity| {
                aligned
                    .facts
                    .iter()
                    .any(|fact| fact.subject == entity.label)
            });
            aligned.relationships.clear();
            aligned.tags.clear();
            aligned
        } else {
            draft
        };
        let current_id = source.info.current_version_id.clone().ok_or_else(|| {
            GardenError::Invalid("A replacement has no established current version.".into())
        })?;
        let current_version = source
            .info
            .versions_seen
            .iter()
            .find(|version| version.source_version_id == current_id)
            .cloned()
            .ok_or_else(|| GardenError::Invalid("The current source version is missing.".into()))?;
        match compare_source_order(&current_version, &candidate) {
            Some(std::cmp::Ordering::Less) => {
                if let Some(version) = source
                    .info
                    .versions_seen
                    .iter_mut()
                    .find(|version| version.source_version_id == source_version_id)
                {
                    version.state = "superseded_before_publish".into();
                    version.coverage = "complete".into();
                }
                source.info.pending_version_id = None;
                source.info.update_status = None;
                source.info.semantic_error = None;
                source.info.semantic_retry_at = None;
                return Ok(());
            }
            Some(std::cmp::Ordering::Greater) => {}
            Some(std::cmp::Ordering::Equal) | None => {
                source.info.ordering_uncertain = true;
                if let Some(version) = source
                    .info
                    .versions_seen
                    .iter_mut()
                    .find(|version| version.source_version_id == source_version_id)
                {
                    version.order_basis = "arrival_fallback".into();
                }
            }
        }

        let current_asset = source.info.asset.clone();
        let current_original = self
            .source_dir(&source.info.source_id)?
            .join(&current_asset);
        let previous_original = self
            .source_dir(&source.info.source_id)?
            .join("versions")
            .join(&current_id)
            .join(&current_version.asset);
        retain_version_original(
            &self.root,
            &previous_original,
            &current_original,
            &current_version.sha256,
        )?;
        let candidate_path = self
            .source_dir(&source.info.source_id)?
            .join("versions")
            .join(source_version_id)
            .join(&candidate.asset);
        let office_projection =
            if crate::extraction::is_structured_source(&candidate_path, &candidate.format) {
                let verified_snapshot = self.verified_asset_snapshot(
                    &candidate_path,
                    &candidate.sha256,
                    &candidate.format,
                )?;
                Some(
                    self.extract_while_running(
                        verified_snapshot.path(),
                        &candidate.format,
                        Path::new(&candidate.original_name)
                            .file_stem()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .as_ref(),
                    )?
                    .map_err(GardenError::Invalid)?,
                )
            } else {
                None
            };
        if let Some(projection) = office_projection
            .as_ref()
            .filter(|_| candidate.format == "pdf")
        {
            if projection.partial
                || projection
                    .coverage
                    .iter()
                    .any(|part| part.status != CoverageStatus::Complete)
                || projection.semantic_text != source_text
            {
                return Err(GardenError::Invalid(
                    "Replacement extraction changed or lost coverage before publication; retain prior facts and retry the candidate.".into(),
                ));
            }
        }
        let destination_original = self
            .source_dir(&source.info.source_id)?
            .join(generation_asset(&candidate.asset, &candidate.sha256));
        self.staged_originals.push(OriginalPublication {
            destination: destination_original,
            source: candidate_path,
            proposed_digest: candidate.sha256.clone(),
        });

        source.info.extraction_version_id = Some(source_version_id.into());
        source.info.original_name = candidate.original_name.clone();
        source.info.asset = generation_asset(&candidate.asset, &candidate.sha256);
        source.info.sha256 = candidate.sha256.clone();
        source.info.bytes = candidate.bytes;
        source.info.format = candidate.format.clone();
        if let Some(projection) = office_projection.as_ref() {
            source.info.extraction = if projection.partial {
                ExtractionState::PartialText
            } else {
                ExtractionState::StructuredText
            };
            source.info.extraction_coverage = Some(projection.coverage.clone());
            source.info.line_count = projection.line_count;
            source.info.extraction_detail = projection.detail.clone();
        } else {
            source.info.extraction = ExtractionState::TextPreserved;
            source.info.extraction_coverage = None;
            source.info.line_count = source_text.lines().count();
            source.info.extraction_detail =
                "Source text preserved. Semantic fact extraction has not run.".into();
        }
        source.info.current_version_id = Some(source_version_id.into());
        source.info.pending_version_id = None;
        source.info.update_status = None;
        source.info.semantic_error = None;
        source.info.semantic_retry_at = None;
        if let Some(previous) = source
            .info
            .versions_seen
            .iter_mut()
            .find(|version| version.source_version_id == current_id)
        {
            previous.state = "superseded".into();
        }
        let extraction_coverage_complete =
            source
                .info
                .extraction_coverage
                .as_ref()
                .is_none_or(|parts| {
                    parts
                        .iter()
                        .all(|part| part.status == CoverageStatus::Complete)
                });
        if let Some(version) = source
            .info
            .versions_seen
            .iter_mut()
            .find(|version| version.source_version_id == source_version_id)
        {
            version.state = "complete".into();
            version.coverage = if extraction_coverage_complete {
                "complete"
            } else {
                "partial"
            }
            .into();
        }
        source.body = source_body(&source.info, source_text, office_projection.as_ref());
        self.publish_knowledge(source, source_text, draft, &HashMap::new())
    }

    fn reconcile_facts(
        &self,
        previous: Vec<FactRecord>,
        incoming: Vec<FactRecord>,
        remove_source_ids: &std::collections::HashSet<String>,
    ) -> Result<Vec<FactRecord>> {
        let replacement_values = incoming
            .iter()
            .map(|record| (record.fact_id.clone(), record.value.clone()))
            .collect::<std::collections::HashMap<_, _>>();
        let mut records = std::collections::HashMap::<String, FactRecord>::new();
        for (mut record, is_previous) in previous
            .into_iter()
            .map(|record| (record, true))
            .chain(incoming.into_iter().map(|record| (record, false)))
        {
            if record.supports.is_empty() && record.manual_correction.is_none() {
                record.supports.push(SupportRecord {
                    source_id: String::new(),
                    source_version_id: "legacy".into(),
                    value: record.value.clone(),
                    qualifier: record.qualifier.clone(),
                    origin: record.origin.clone(),
                    evidence: record.evidence.clone(),
                });
            }
            if is_previous {
                if let Some(replacement_value) = replacement_values.get(&record.fact_id) {
                    record.supports.retain(|support| {
                        !remove_source_ids.contains(&support.source_id)
                            && (remove_source_ids.is_empty() || support.value == *replacement_value)
                    });
                } else {
                    record
                        .supports
                        .retain(|support| !remove_source_ids.contains(&support.source_id));
                }
            }
            if record.supports.is_empty() && record.manual_correction.is_none() {
                continue;
            }
            let mut merged = records
                .remove(&record.fact_id)
                .unwrap_or_else(|| record.clone());
            for support in record.supports {
                if !merged.supports.iter().any(|existing| {
                    existing.source_id == support.source_id
                        && existing.source_version_id == support.source_version_id
                        && existing.value == support.value
                        && existing.evidence.byte_start == support.evidence.byte_start
                        && existing.evidence.byte_end == support.evidence.byte_end
                }) {
                    merged.supports.push(support);
                }
            }
            if let Some(current) = self.latest_support(&merged.supports)? {
                merged.value = current.value.clone();
                merged.qualifier = current.qualifier.clone();
                merged.origin = current.origin.clone();
                merged.evidence = current.evidence.clone();
            }
            if let Some(correction) = &merged.manual_correction {
                merged.value = correction.value.clone();
                merged.origin = "manual_correction".into();
            }
            records.insert(merged.fact_id.clone(), merged);
        }
        Ok(records.into_values().collect())
    }

    fn replacement_sources(
        &self,
        page: &KnowledgePageHeader,
        source: &SourcePage,
    ) -> Result<std::collections::HashSet<String>> {
        let Some(version_id) = source
            .info
            .pending_version_id
            .as_deref()
            .or(source.info.current_version_id.as_deref())
        else {
            return Ok(std::collections::HashSet::new());
        };
        let Some(incoming) = source
            .info
            .versions_seen
            .iter()
            .find(|version| version.source_version_id == version_id)
        else {
            return Ok(std::collections::HashSet::new());
        };
        if incoming.update_role != "complete_replacement"
            || incoming.update_confidence.is_none_or(|value| value < 0.8)
            || incoming.update_evidence.is_none()
        {
            return Ok(std::collections::HashSet::new());
        }
        let complete_extraction = source
            .info
            .extraction_coverage
            .as_ref()
            .is_none_or(|parts| {
                parts
                    .iter()
                    .all(|part| part.status == CoverageStatus::Complete)
            });
        if !complete_extraction {
            return Ok(std::collections::HashSet::new());
        }

        let support_sources = page
            .facts
            .iter()
            .flat_map(|fact| fact.supports.iter())
            .chain(
                page.relationships
                    .iter()
                    .flat_map(|rel| rel.supports.iter()),
            )
            .map(|support| support.source_id.clone())
            .chain(
                page.tags
                    .iter()
                    .flat_map(|tag| tag.supports.iter())
                    .map(|support| support.source_id.clone()),
            )
            .filter(|source_id| !source_id.is_empty() && source_id != &source.info.source_id)
            .collect::<std::collections::HashSet<_>>();
        let mut replacements = std::collections::HashSet::from([source.info.source_id.clone()]);
        let mut candidates = Vec::new();
        for source_id in support_sources.iter().cloned() {
            let path = self.source_dir(&source_id)?.join("index.md");
            if !path.exists() {
                continue;
            }
            let info = read_page(&path)?.info;
            let Some(previous) = info.versions_seen.iter().find(|version| {
                Some(version.source_version_id.as_str()) == info.current_version_id.as_deref()
            }) else {
                continue;
            };
            // A matching revision number does not make a known supplement or
            // tentative update part of the report being replaced.
            if matches!(
                previous.update_role.as_str(),
                "supplement" | "conditional" | "targeted_correction"
            ) {
                continue;
            }
            if incoming.source_revision.is_some()
                && previous.source_revision.is_some_and(|revision| {
                    revision.saturating_add(1) == incoming.source_revision.unwrap()
                })
            {
                candidates.push((source_id, previous.clone()));
            }
        }
        if candidates.len() == 1 {
            replacements.extend(candidates.into_iter().map(|(source_id, _)| source_id));
            return Ok(replacements);
        }

        if incoming.source_date.is_none() && incoming.source_revision.is_none() {
            let mut undated = Vec::new();
            for source_id in support_sources.iter().cloned() {
                let path = self.source_dir(&source_id)?.join("index.md");
                if !path.exists() {
                    continue;
                }
                let info = read_page(&path)?.info;
                let Some(previous) = info.versions_seen.iter().find(|version| {
                    Some(version.source_version_id.as_str()) == info.current_version_id.as_deref()
                }) else {
                    continue;
                };
                if matches!(
                    previous.update_role.as_str(),
                    "supplement" | "conditional" | "targeted_correction"
                ) {
                    continue;
                }
                if previous.source_date.is_none() && previous.source_revision.is_none() {
                    undated.push((source_id, previous.received_at.clone()));
                }
            }
            undated.sort_by(|a, b| a.1.cmp(&b.1));
            if undated.len() == 1 {
                let (source_id, _) = undated.pop().expect("exactly one candidate");
                replacements.insert(source_id);
            }
            return Ok(replacements);
        }
        Ok(replacements)
    }

    fn reconcile_relationships(
        &self,
        previous: Vec<RelationshipRecord>,
        incoming: Vec<RelationshipRecord>,
        remove_source_ids: &std::collections::HashSet<String>,
    ) -> Result<Vec<RelationshipRecord>> {
        let mut records = std::collections::HashMap::<String, RelationshipRecord>::new();
        for (mut record, is_previous) in previous
            .into_iter()
            .map(|record| (record, true))
            .chain(incoming.into_iter().map(|record| (record, false)))
        {
            if record.supports.is_empty() {
                record.supports.push(SupportRecord {
                    source_id: String::new(),
                    source_version_id: "legacy".into(),
                    value: record.kind.clone(),
                    qualifier: record.qualifier.clone(),
                    origin: record.origin.clone(),
                    evidence: record.evidence.clone(),
                });
            }
            if is_previous {
                record
                    .supports
                    .retain(|support| !remove_source_ids.contains(&support.source_id));
            }
            if record.supports.is_empty() {
                continue;
            }
            let mut merged = records
                .remove(&record.relationship_id)
                .unwrap_or_else(|| record.clone());
            for support in record.supports {
                if !merged.supports.iter().any(|existing| {
                    existing.source_id == support.source_id
                        && existing.source_version_id == support.source_version_id
                        && existing.value == support.value
                        && existing.evidence.byte_start == support.evidence.byte_start
                        && existing.evidence.byte_end == support.evidence.byte_end
                }) {
                    merged.supports.push(support);
                }
            }
            if let Some(current) = self.latest_support(&merged.supports)? {
                merged.kind = current.value.clone();
                merged.qualifier = current.qualifier.clone();
                merged.origin = current.origin.clone();
                merged.evidence = current.evidence.clone();
            }
            records.insert(merged.relationship_id.clone(), merged);
        }
        Ok(records.into_values().collect())
    }

    fn reconcile_tags(
        &self,
        previous: Vec<TagRecord>,
        incoming: Vec<TagRecord>,
        remove_source_ids: &std::collections::HashSet<String>,
    ) -> Vec<TagRecord> {
        let mut records = std::collections::HashMap::<String, TagRecord>::new();
        for (mut record, is_previous) in previous
            .into_iter()
            .map(|record| (record, true))
            .chain(incoming.into_iter().map(|record| (record, false)))
        {
            if is_previous {
                record
                    .supports
                    .retain(|support| !remove_source_ids.contains(&support.source_id));
            }
            if record.supports.is_empty() {
                continue;
            }
            let mut merged = records
                .remove(&record.normalized)
                .unwrap_or_else(|| record.clone());
            for support in record.supports {
                if !merged.supports.iter().any(|existing| {
                    existing.source_id == support.source_id
                        && existing.source_version_id == support.source_version_id
                        && existing.evidence.byte_start == support.evidence.byte_start
                        && existing.evidence.byte_end == support.evidence.byte_end
                }) {
                    merged.supports.push(support);
                }
            }
            records.insert(merged.normalized.clone(), merged);
        }
        let mut tags = records.into_values().collect::<Vec<_>>();
        tags.sort_by(|left, right| left.normalized.cmp(&right.normalized));
        tags
    }

    fn latest_support<'a>(
        &self,
        supports: &'a [SupportRecord],
    ) -> Result<Option<&'a SupportRecord>> {
        if let [only] = supports {
            if !only.source_id.is_empty() {
                self.source_dir(&only.source_id)?;
            }
            return Ok(Some(only));
        }
        let mut ranked = supports
            .iter()
            .map(|support| {
                Ok((
                    self.support_order(&support.source_id, &support.source_version_id)?,
                    support,
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        ranked.sort_by(|(a, _), (b, _)| a.cmp(b));
        Ok(ranked.last().map(|(_, support)| *support))
    }

    fn latest_relationship_support<'a>(
        &self,
        supports: &'a [SupportRecord],
    ) -> Result<Option<&'a SupportRecord>> {
        self.latest_support(supports)
    }

    fn latest_tag_support<'a>(&self, supports: &'a [TagSupport]) -> Result<Option<&'a TagSupport>> {
        let mut ranked = supports
            .iter()
            .map(|support| {
                Ok((
                    self.support_order(&support.source_id, &support.source_version_id)?,
                    support,
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        ranked.sort_by(|(a, _), (b, _)| a.cmp(b));
        Ok(ranked.last().map(|(_, support)| *support))
    }

    fn support_order(
        &self,
        source_id: &str,
        source_version_id: &str,
    ) -> Result<(Option<String>, Option<u64>, String, String)> {
        if source_id.is_empty() {
            return Ok((None, None, String::new(), source_version_id.to_owned()));
        }
        let path = self.source_dir(source_id)?.join("index.md");
        if !path.exists() {
            return Ok((None, None, String::new(), source_version_id.to_owned()));
        }
        // Sort metadata comes from `index.md` alone. `open_source` also validates
        // the auxiliary acquisition records, so a damaged one would rank a valid
        // source as undated and let an older support value publish as current.
        let Ok(page) = read_page(&path) else {
            return Ok((None, None, String::new(), source_version_id.to_owned()));
        };
        let info = page.info;
        let version = info
            .versions_seen
            .iter()
            .find(|version| version.source_version_id == source_version_id);
        Ok((
            version.and_then(|version| version.source_date.clone()),
            version.and_then(|version| version.source_revision),
            version
                .map(|version| version.received_at.clone())
                .unwrap_or_default(),
            source_version_id.to_owned(),
        ))
    }

    fn support_audio_seek_href(
        &self,
        source_id: &str,
        support: Option<&SupportRecord>,
        start_ms: u64,
    ) -> Result<String> {
        let Some(record) = support.filter(|record| record.source_version_id != "legacy") else {
            return Ok(audio_seek_href(source_id, None, start_ms));
        };
        let Some((asset, _)) = self.path_support_asset(record)? else {
            return Ok("unavailable".into());
        };
        Ok(audio_seek_href(
            source_id,
            Some((&record.source_version_id, &asset)),
            start_ms,
        ))
    }

    fn support_links(&self, support: &SupportRecord) -> Result<(String, String)> {
        let Some(short_id) = support.source_id.strip_prefix("source-") else {
            return Ok(("unavailable".into(), "unavailable".into()));
        };
        let source_page = match self.open_source(&support.source_id) {
            Ok(page) => page,
            // Source removal must not prevent rebuilding the derived graph. The
            // retained knowledge stays readable, with unavailable support links.
            Err(_) => return Ok(("unavailable".into(), "unavailable".into())),
        };
        let version = source_page
            .info
            .versions_seen
            .iter()
            .find(|version| version.source_version_id == support.source_version_id);
        let (asset, current) = if let Some(version) = version {
            (
                version.asset.clone(),
                source_page.info.current_version_id.as_deref()
                    == Some(support.source_version_id.as_str())
                    || (source_page.info.current_version_id.is_none()
                        && source_page.info.pending_version_id.as_deref()
                            == Some(support.source_version_id.as_str())),
            )
        } else if support.source_version_id == source_page.info.sha256 {
            (source_page.info.asset.clone(), true)
        } else {
            return Ok((
                format!("../sources/{short_id}/index.md"),
                format!("../sources/{short_id}/{}", source_page.info.asset),
            ));
        };
        let asset_path = if current {
            format!("../sources/{short_id}/{asset}")
        } else {
            format!(
                "../sources/{short_id}/versions/{}/{asset}",
                support.source_version_id
            )
        };
        Ok((format!("../sources/{short_id}/index.md"), asset_path))
    }

    fn remember_publication_base(&self, path: &Path, bytes: &[u8]) {
        if let Some(bases) = self.publication_bases.borrow_mut().as_mut() {
            bases
                .entry(path.to_path_buf())
                .or_insert_with(|| bytes.to_vec());
        }
    }

    fn capture_manual_fact_corrections(
        &self,
        header: &mut KnowledgePageHeader,
        path: &Path,
    ) -> Result<bool> {
        let labels = self.knowledge_page_labels()?;
        self.capture_manual_fact_corrections_with_labels(header, path, &labels)
    }

    fn capture_manual_fact_corrections_with_labels(
        &self,
        header: &mut KnowledgePageHeader,
        path: &Path,
        labels: &std::collections::HashMap<String, String>,
    ) -> Result<bool> {
        if trusted_pages::active(&self.root)? {
            let markdown = trusted_pages::read_active_or_original(path, MAX_PAGE_BYTES)?;
            self.remember_publication_base(path, &markdown);
            return Ok(false);
        }
        let markdown = fs::read_to_string(path)?;
        let current = parse_knowledge_header(&markdown)?;
        if current.page_id != header.page_id {
            return Err(GardenError::Invalid("A page identity changed during reconciliation; original content is preserved for a fresh scan.".into()));
        }
        // Metadata and the publication base must describe the same owner save.
        *header = current;
        ensure_legacy_supports(header);
        self.remember_publication_base(path, markdown.as_bytes());
        let Some((_, body)) = markdown.split_once("\n---\n") else {
            return Ok(false);
        };
        let original_header = serde_yaml_ng::to_string(header)?;
        let was_uncertain = header.external_edit_status.as_deref() == Some("uncertain");
        let mut pending_fact_line = None::<(String, String)>;
        for line in body.lines() {
            if let Some(fact_line) = line.strip_prefix("- **") {
                if let Some((property, value)) = fact_line.split_once(":** ") {
                    pending_fact_line = Some((property.to_owned(), value.to_owned()));
                    continue;
                }
                pending_fact_line = None;
            }
            let Some(identity) = line
                .strip_prefix("  - Fact identity: `")
                .and_then(|value| value.strip_suffix('`'))
            else {
                continue;
            };
            let Some((property, value)) = pending_fact_line.take() else {
                continue;
            };
            let Some(fact) = header
                .facts
                .iter_mut()
                .find(|fact| fact.fact_id == identity)
            else {
                continue;
            };
            if property != escape_markdown(&fact.property.replace('_', " ")) {
                continue;
            }
            let qualifier_suffix = fact
                .qualifier
                .as_deref()
                .map(|qualifier| format!(" ({})", escape_markdown(qualifier)))
                .unwrap_or_default();
            let expected_value = format!("{}{}", escape_markdown(&fact.value), qualifier_suffix);
            if value == expected_value {
                continue;
            }
            let Some(corrected_value) = value
                .strip_suffix(&qualifier_suffix)
                .and_then(decode_generated_fact_value)
            else {
                // A missing/changed qualifier or malformed generated escape is
                // outside the supported value-edit grammar. The body diff below
                // retains the exact save with uncertainty without promoting it.
                continue;
            };
            fact.manual_correction = Some(ManualFactCorrection {
                value: corrected_value.clone(),
            });
            fact.value = corrected_value;
            fact.origin = "manual_correction".into();
        }
        let generated = self.render_knowledge_page_with_labels(
            header.clone(),
            &std::collections::HashMap::new(),
            labels,
        )?;
        let generated_body = generated
            .split_once("\n---\n")
            .map(|(_, body)| body)
            .unwrap_or_default();
        let mut generated_lines = std::collections::HashMap::<&str, usize>::new();
        for line in generated_body
            .lines()
            .filter(|line| {
                !line.trim().is_empty()
                    && *line
                        != "  - Authority: owner manual correction; source evidence remains retained separately."
            })
        {
            *generated_lines.entry(line).or_default() += 1;
        }
        let mut owner_content = header.owner_content.clone();
        let mut missing_generated_content = false;
        for line in body.lines().filter(|line| {
            !line.trim().is_empty()
                && *line != "  - Authority: owner manual correction; source evidence remains retained separately."
        }) {
            if let Some(remaining) = generated_lines.get_mut(line) {
                if *remaining > 0 {
                    *remaining -= 1;
                    continue;
                }
            }
            owner_content.push(line.to_owned());
            if line.starts_with('#')
                || line.starts_with('-')
                || line.starts_with('>')
                || line.starts_with('|')
                || line.contains("```")
            {
                missing_generated_content = true;
            }
        }
        missing_generated_content |= generated_lines.values().any(|remaining| *remaining > 0);
        // The notes projection keeps readable owner wording, but cannot preserve
        // spacing or arbitrary Markdown structure. Keep the exact uncertain save
        // in a durable Markdown sidecar, never as current knowledge. References
        // avoid recursively embedding earlier snapshots in each new owner save.
        // A generated rescan is not a new owner save.
        if missing_generated_content && body != generated_body {
            let retained_edit = format!(
                "owner-edits/{}.md",
                hex::encode(Sha256::digest(markdown.as_bytes()))
            );
            if !header.uninterpreted_owner_edits.contains(&retained_edit) {
                write_atomic(&self.root.join(&retained_edit), markdown.as_bytes())?;
                header.uninterpreted_owner_edits.push(retained_edit);
            }
        }
        header.owner_content = owner_content;
        header.external_edit_status =
            (missing_generated_content || was_uncertain).then(|| "uncertain".into());
        Ok(serde_yaml_ng::to_string(header)? != original_header)
    }

    fn capture_external_knowledge_edits(&mut self) -> Result<()> {
        if self.migration_import || trusted_pages::active(&self.root)? {
            return Ok(());
        }
        let pages_dir = self.root.join("pages");
        if !pages_dir.is_dir() {
            return Ok(());
        }
        let paths = self.knowledge_paths()?;
        // Capture one fresh snapshot for this operation. Each page render borrows
        // it, avoiding a complete label-file scan for every retained page.
        let labels = self.knowledge_page_labels()?;
        for path in paths {
            let Ok(text) = read_bounded_text(&path, MAX_PAGE_BYTES) else {
                continue;
            };
            let expected = text.into_bytes();
            let mut header = read_knowledge_header(&path)?;
            ensure_legacy_supports(&mut header);
            if self.capture_manual_fact_corrections_with_labels(&mut header, &path, &labels)? {
                let markdown = self.render_knowledge_page_with_labels(
                    header,
                    &std::collections::HashMap::new(),
                    &labels,
                )?;
                commit_publication(
                    &self.root,
                    vec![(path.clone(), markdown.into_bytes())],
                    &HashMap::from([(path, expected)]),
                    None,
                )?;
            }
        }
        Ok(())
    }

    fn knowledge_page_labels(&self) -> Result<std::collections::HashMap<String, String>> {
        Ok(self
            .knowledge_paths()?
            .into_iter()
            .filter_map(|path| read_knowledge_page(&path).ok())
            .map(|page| (page.page_id, page.title))
            .collect())
    }

    fn render_knowledge_page(
        &self,
        header: KnowledgePageHeader,
        additional_labels: &std::collections::HashMap<String, String>,
    ) -> Result<String> {
        let labels = self.knowledge_page_labels()?;
        self.render_knowledge_page_with_labels(header, additional_labels, &labels)
    }

    fn render_knowledge_page_with_labels(
        &self,
        header: KnowledgePageHeader,
        additional_labels: &std::collections::HashMap<String, String>,
        labels: &std::collections::HashMap<String, String>,
    ) -> Result<String> {
        let path = self.knowledge_path(&header.page_id)?;
        self.render_knowledge_page_at(header, additional_labels, labels, &path)
    }

    fn render_knowledge_page_at(
        &self,
        header: KnowledgePageHeader,
        additional_labels: &HashMap<String, String>,
        labels: &HashMap<String, String>,
        path: &Path,
    ) -> Result<String> {
        // Facts on a page often share one supporting original. Resolve that
        // version once per render, never across edits or publication attempts.
        let mut links = HashMap::new();
        let mut link_for = |support: &SupportRecord| -> Result<(String, String)> {
            let key = (support.source_id.clone(), support.source_version_id.clone());
            if let Some(pair) = links.get(&key) {
                return Ok(Clone::clone(pair));
            }
            let pair = self.support_links(support)?;
            links.insert(key, pair.clone());
            Ok(pair)
        };
        let mut body = format!("# {}\n", escape_heading(&header.title));
        // A mention can form its own page without a fact or relationship
        // to supply the usual supporting links. No version is asserted here.
        if header.facts.is_empty()
            && header.relationships.is_empty()
            && trusted_pages::active(&self.root)?
            && self
                .page_path(&header.source_id)
                .is_ok_and(|path| path.is_file())
        {
            if let Some(short_id) = header.source_id.strip_prefix("source-") {
                body.push_str(&format!(
                    "\n[Source page](../sources/{short_id}/index.md)\n"
                ));
            }
        }
        body.push_str("\n## Facts\n");
        for fact in &header.facts {
            let support = self.latest_support(&fact.supports)?;
            let (source_link, original_link) = support
                .map(&mut link_for)
                .transpose()?
                .unwrap_or_else(|| ("unavailable".into(), "unavailable".into()));
            let evidence = support
                .map(|support| &support.evidence)
                .unwrap_or(&fact.evidence);
            let origin = support
                .map(|support| support.origin.as_str())
                .unwrap_or(&fact.origin);
            let locator = evidence
                .source_location
                .as_deref()
                .map(|value| format!(" · source locator: {value}"))
                .unwrap_or_default();
            let (basis, line_label, byte_label, guidance) =
                evidence_display_basis(evidence.offset_basis);
            let audio_link = if matches!(
                evidence.offset_basis,
                EvidenceOffsetBasis::AudioTranscript
                    | EvidenceOffsetBasis::ExtractedVideoProjection
            ) {
                evidence
                    .source_location
                    .as_deref()
                    .and_then(audio_start_from_locator)
                    .map(|start_ms| {
                        let source_id = support
                            .map(|value| value.source_id.as_str())
                            .unwrap_or(&header.source_id);
                        self.support_audio_seek_href(source_id, support, start_ms)
                            .map(|href| {
                                format!(
                                    " · [{}]({href})",
                                    if matches!(
                                        evidence.offset_basis,
                                        EvidenceOffsetBasis::ExtractedVideoProjection
                                    ) {
                                        "Open retained media at this timestamp"
                                    } else {
                                        "Open audio at this timestamp"
                                    }
                                )
                            })
                    })
                    .transpose()?
                    .unwrap_or_default()
            } else {
                String::new()
            };
            body.push_str(&format!(
                "\n- **{}:** {}{}\n  - Fact identity: `{}`\n  - Evidence: “{}”\n  - Origin: {} · {} {}–{}, {} {}–{} · {}{}\n  - {}\n  - Source support count: {}\n  - Links: [Source page]({}) · [Retained original]({}){}\n",
                escape_markdown(&fact.property.replace('_', " ")),
                escape_markdown(&fact.value),
                fact.qualifier.as_deref().map(|q| format!(" ({})", escape_markdown(q))).unwrap_or_default(),
                fact.fact_id,
                escape_markdown(&evidence.quote),
                escape_markdown(origin),
                line_label,
                evidence.line_start,
                evidence.line_end,
                byte_label,
                evidence.byte_start,
                evidence.byte_end,
                basis,
                locator,
                guidance,
                fact.supports.len(),
                source_link,
                original_link,
                audio_link,
            ));
            if fact.manual_correction.is_some() {
                body.push_str(
                    "  - Authority: owner manual correction; source evidence remains retained separately.\n",
                );
            }
        }
        if header.facts.is_empty() {
            body.push_str("\nNo current facts are supported by this page.\n");
        }
        body.push_str("\n## Relationships\n");
        for rel in &header.relationships {
            let support = self.latest_support(&rel.supports)?;
            let (source_link, original_link) = support
                .map(&mut link_for)
                .transpose()?
                .unwrap_or_else(|| ("unavailable".into(), "unavailable".into()));
            let evidence = support
                .map(|support| &support.evidence)
                .unwrap_or(&rel.evidence);
            let origin = support
                .map(|support| support.origin.as_str())
                .unwrap_or(&rel.origin);
            let locator = evidence
                .source_location
                .as_deref()
                .map(|value| format!(" · source locator: {value}"))
                .unwrap_or_default();
            let (basis, line_label, byte_label, guidance) =
                evidence_display_basis(evidence.offset_basis);
            let audio_link = if matches!(
                evidence.offset_basis,
                EvidenceOffsetBasis::AudioTranscript
                    | EvidenceOffsetBasis::ExtractedVideoProjection
            ) {
                evidence
                    .source_location
                    .as_deref()
                    .and_then(audio_start_from_locator)
                    .map(|start_ms| {
                        let source_id = support
                            .map(|value| value.source_id.as_str())
                            .unwrap_or(&header.source_id);
                        self.support_audio_seek_href(source_id, support, start_ms)
                            .map(|href| {
                                format!(
                                    " · [{}]({href})",
                                    if matches!(
                                        evidence.offset_basis,
                                        EvidenceOffsetBasis::ExtractedVideoProjection
                                    ) {
                                        "Open retained media at this timestamp"
                                    } else {
                                        "Open audio at this timestamp"
                                    }
                                )
                            })
                    })
                    .transpose()?
                    .unwrap_or_default()
            } else {
                String::new()
            };
            body.push_str(&format!(
                "\n- [{}](../pages/{}.md) — **{} →** — [{}](../pages/{}.md){}\n  - Relationship identity: `{}`\n  - Evidence: “{}”\n  - Origin: {} · {} {}–{}, {} {}–{} · {}{}\n  - {}\n  - Source support count: {}\n  - Links: [Source page]({}) · [Retained original]({}){}\n",
                escape_markdown(additional_labels.get(&rel.from_page_id).or_else(|| labels.get(&rel.from_page_id)).map(String::as_str).unwrap_or(&rel.from_page_id)), rel.from_page_id,
                escape_markdown(&rel.kind.replace('_', " ")),
                escape_markdown(additional_labels.get(&rel.to_page_id).or_else(|| labels.get(&rel.to_page_id)).map(String::as_str).unwrap_or(&rel.to_page_id)), rel.to_page_id,
                rel.qualifier.as_deref().map(|q| format!(" (qualifier: {})", escape_markdown(q))).unwrap_or_default(),
                rel.relationship_id, escape_markdown(&evidence.quote), escape_markdown(origin),
                line_label, evidence.line_start, evidence.line_end, byte_label, evidence.byte_start, evidence.byte_end,
                basis,
                locator,
                guidance,
                rel.supports.len(),
                source_link,
                original_link,
                audio_link,
            ));
        }
        if header.relationships.is_empty() {
            body.push_str("\nNo current relationships are supported by this page.\n");
        }
        if !header.owner_content.is_empty() {
            body.push_str("\n## Owner notes\n\n");
            for line in &header.owner_content {
                body.push_str(line);
                body.push('\n');
            }
        }
        let canonical = format!("pages/{}.md", header.page_id);
        let actual = path.strip_prefix(&self.root).unwrap().to_string_lossy();
        body = reconciliation::rebase_links(&canonical, &actual, &body);
        let yaml = serde_yaml_ng::to_string(&header)?;
        Ok(format!("---\n{yaml}---\n\n{body}"))
    }

    fn record_semantic_failure(
        &self,
        page: &mut SourcePage,
        message: String,
        retryable: bool,
        invalid_draft: bool,
    ) -> Result<()> {
        page.info.provider_availability = None;
        let mut retryable = retryable;
        if let Some(version) = page.info.versions_seen.iter_mut().find(|version| {
            Some(version.source_version_id.as_str()) == page.info.pending_version_id.as_deref()
        }) {
            version.provider_availability = None;
            if invalid_draft {
                version.semantic_integrity_failures =
                    version.semantic_integrity_failures.saturating_add(1);
                retryable &= version.semantic_integrity_failures < 3;
            }
            version.state = if retryable { "pending" } else { "failed" }.into();
        }
        page.info.update_status = Some(if retryable { "pending" } else { "failed" }.into());
        if page.info.current_version_id.is_none() {
            page.info.semantic_state = if retryable { "pending" } else { "failed" }.into();
        }
        let message = if retryable {
            message
        } else {
            without_retry_promise(&message)
        };
        page.info.semantic_error = Some(message.chars().take(300).collect());
        let retry_attempt = if invalid_draft {
            page.info.semantic_attempts
        } else {
            page.info
                .versions_seen
                .iter()
                .find(|version| {
                    Some(version.source_version_id.as_str())
                        == page.info.pending_version_id.as_deref()
                })
                .map(|version| version.retryable_provider_failures)
                .unwrap_or(page.info.semantic_attempts)
        };
        let delay_seconds = (1_u64 << retry_attempt.min(12)).min(3600);
        page.info.semantic_retry_at = retryable
            .then(|| (now_millis().unwrap_or(0) + u128::from(delay_seconds * 1000)).to_string());
        page.markdown = serialize_page(&page.info, &page.body)?;
        Ok(())
    }

    fn record_provider_failure(&self, page: &mut SourcePage, error: ProviderError) -> Result<()> {
        if let Some(cause) = error.availability.filter(|_| error.retryable) {
            let version = page
                .info
                .versions_seen
                .iter_mut()
                .find(|version| {
                    Some(version.source_version_id.as_str())
                        == page.info.pending_version_id.as_deref()
                })
                .ok_or_else(|| {
                    GardenError::Invalid(
                        "The unavailable provider result has no pending source version.".into(),
                    )
                })?;
            version.availability_attempts = version.availability_attempts.saturating_add(1);
            version.provider_availability = Some(cause);
            version.state = "pending".into();
            let delay_seconds = (1_u64 << version.availability_attempts.min(12)).min(3600);
            page.info.provider_availability = Some(cause);
            if page.info.current_version_id.is_some() {
                page.info.update_status = Some("pending".into());
            } else {
                page.info.semantic_state = "pending".into();
            }
            page.info.semantic_error = Some(error.message.chars().take(300).collect());
            page.info.semantic_retry_at = Some(
                (now_millis().unwrap_or(0).saturating_add(u128::from(
                    (delay_seconds * 1000).max(error.retry_after_ms.unwrap_or(0)),
                )))
                .to_string(),
            );
            page.markdown = serialize_page(&page.info, &page.body)?;
            return Ok(());
        }
        let retryable = error.retryable;
        let retryable = if retryable {
            let version = page
                .info
                .versions_seen
                .iter_mut()
                .find(|version| {
                    Some(version.source_version_id.as_str())
                        == page.info.pending_version_id.as_deref()
                })
                .ok_or_else(|| {
                    GardenError::Invalid(
                        "The failed provider result has no pending source version.".into(),
                    )
                })?;
            version.retryable_provider_failures =
                version.retryable_provider_failures.saturating_add(1);
            version.retryable_provider_failures < MAX_RETRYABLE_PROVIDER_FAILURES
        } else {
            false
        };
        self.record_semantic_failure(page, error.message, retryable, false)
    }

    fn write_source_page(&self, page: &mut SourcePage) -> Result<()> {
        let markdown = serialize_page(&page.info, &page.body)?;
        let path = self.page_path(&page.info.source_id)?;
        commit_publication(
            &self.root,
            vec![(path.clone(), markdown.clone().into_bytes())],
            &HashMap::from([(path, page.disk_markdown.as_bytes().to_vec())]),
            None,
        )?;
        page.disk_markdown = markdown;
        Ok(())
    }

    pub fn page_path(&self, source_id: &str) -> Result<PathBuf> {
        Ok(self.source_dir(source_id)?.join("index.md"))
    }

    fn record_original_integrity_failure(
        &mut self,
        source_id: &str,
        version_id: &str,
        error: &GardenError,
    ) -> Result<()> {
        if matches!(error, GardenError::Recovery(_)) {
            return Ok(());
        }
        let detail = error.to_string();
        self.enqueue_integrity_exclusion(source_id, version_id, &detail)?;
        self.recover_integrity_exclusions()
    }

    fn enqueue_integrity_exclusion(
        &self,
        source_id: &str,
        version_id: &str,
        detail: &str,
    ) -> Result<PathBuf> {
        let directory = self.root.join(".recovery/integrity-exclusions");
        validate_real_collection_ancestors(&self.root, &directory.join("entry"))?;
        fs::create_dir_all(&directory)?;
        let identity = hex::encode(Sha256::digest(
            format!("{source_id}\0{version_id}").as_bytes(),
        ));
        let intent = directory.join(format!("{identity}.json"));
        write_atomic(
            &intent,
            &serde_json::to_vec(&(source_id, version_id, detail))?,
        )?;
        Ok(intent)
    }

    fn defer_integrity_recovery(&mut self, error: &GardenError) {
        self.collection_diagnostics
            .retain(|item| item.kind != "integrity_recovery_blocked");
        self.collection_reconcile_pending = true;
        self.collection_diagnostics.push(reconciliation::CollectionDiagnostic {
            kind: "integrity_recovery_blocked".into(),
            paths: Vec::new(),
            detail: format!("Evidence recovery is pending: {error}. Original and recovery files remain preserved."),
        });
    }

    pub(crate) fn require_integrity_recovered(&self) -> Result<()> {
        if self
            .startup_recovering
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Ok(());
        }
        if self.startup_recovery_pending {
            return Err(GardenError::Invalid(
                "Startup recovery is pending; retry after the collection is repaired.".into(),
            ));
        }
        if self
            .integrity_recovering
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Ok(());
        }
        if self.has_pending_integrity_exclusions()? {
            return Err(GardenError::Invalid(
                "Evidence integrity recovery is pending; retry after reopening the collection."
                    .into(),
            ));
        }
        Ok(())
    }

    fn has_pending_integrity_exclusions(&self) -> Result<bool> {
        let directory = self.root.join(".recovery/integrity-exclusions");
        validate_real_collection_ancestors(&self.root, &directory.join("entry"))?;
        let live = match fs::read_dir(directory) {
            Ok(mut entries) => entries.next().transpose()?.is_some(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => return Err(error.into()),
        };
        Ok(live || migration_backup::pre_recovery_has_integrity_intents(&self.root)?)
    }

    fn validate_integrity_intent_snapshot(&self) -> Result<()> {
        let was_recovering = self
            .integrity_recovering
            .swap(true, std::sync::atomic::Ordering::AcqRel);
        let _guard = (!was_recovering)
            .then(|| IntegrityRecoveryGuard(Arc::clone(&self.integrity_recovering)));
        for (name, bytes) in migration_backup::missing_integrity_intents(&self.root)? {
            let (source_id, version_id, _detail): (String, String, String) =
                serde_json::from_slice(&bytes)?;
            let identity = hex::encode(Sha256::digest(
                format!("{source_id}\0{version_id}").as_bytes(),
            ));
            if name != format!("{identity}.json")
                || !migration_backup::consumed_integrity_matches(&self.root, &name, &bytes)?
            {
                return Err(GardenError::Recovery("An integrity intent changed or disappeared; inspect the verified snapshot before retrying.".into()));
            }
            let source_directory = self.source_dir(&source_id)?;
            if matches!(fs::symlink_metadata(&source_directory), Err(ref error) if error.kind() == std::io::ErrorKind::NotFound)
            {
                return Err(GardenError::Recovery("An integrity intent disappeared and its source is unavailable; recovery remains pending.".into()));
            } else {
                let page = self.open_source(&source_id)?;
                if !page.info.versions_seen.iter().any(|version| {
                    version.source_version_id == version_id && version.state == "failed"
                }) {
                    return Err(GardenError::Recovery(
                        "The consumed integrity intent has no failed-version proof.".into(),
                    ));
                }
            }
            for path in self.knowledge_paths()? {
                let mut header = read_knowledge_header(&path)?;
                ensure_legacy_supports(&mut header);
                let matches = |id: &str, version: &str| {
                    id == source_id && (version == version_id || version == "legacy")
                };
                if header
                    .facts
                    .iter()
                    .flat_map(|fact| &fact.supports)
                    .any(|support| matches(&support.source_id, &support.source_version_id))
                    || header
                        .relationships
                        .iter()
                        .flat_map(|relationship| &relationship.supports)
                        .any(|support| matches(&support.source_id, &support.source_version_id))
                    || header
                        .tags
                        .iter()
                        .flat_map(|tag| &tag.supports)
                        .any(|support| matches(&support.source_id, &support.source_version_id))
                {
                    return Err(GardenError::Recovery(
                        "Trusted knowledge still refers to a consumed integrity intent.".into(),
                    ));
                }
            }
        }
        Ok(())
    }

    pub(crate) fn recover_integrity_exclusions(&mut self) -> Result<()> {
        let directory = self.root.join(".recovery/integrity-exclusions");
        validate_real_collection_ancestors(&self.root, &directory.join("entry"))?;
        let live = match fs::read_dir(&directory) {
            Ok(mut entries) => entries.next().transpose()?.is_some(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => return Err(error.into()),
        };
        if !live && !migration_backup::pre_recovery_has_integrity_intents(&self.root)? {
            return Ok(());
        }
        let runtime_recovery = !self
            .startup_recovering
            .load(std::sync::atomic::Ordering::Acquire);
        if runtime_recovery {
            migration_backup::prepare_pre_recovery(&self.root)?;
        }
        self.validate_integrity_intent_snapshot()?;
        for entry in fs::read_dir(&directory)? {
            let path = entry?.path();
            if !fs::symlink_metadata(&path)?.is_file() {
                return Err(GardenError::Invalid(
                    "Integrity exclusion journal is not a regular file.".into(),
                ));
            }
            let intent_bytes = fs::read(&path)?;
            let (source_id, version_id, detail): (String, String, String) =
                serde_json::from_slice(&intent_bytes)?;
            let identity = hex::encode(Sha256::digest(
                format!("{source_id}\0{version_id}").as_bytes(),
            ));
            if path.file_name().and_then(|n| n.to_str())
                != Some(format!("{identity}.json").as_str())
            {
                return Err(GardenError::Invalid(
                    "Integrity exclusion journal identity is invalid.".into(),
                ));
            }
            self.apply_integrity_exclusion(&source_id, &version_id, &detail)?;
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(|| {
                    GardenError::Recovery("Integrity intent name is not readable.".into())
                })?;
            migration_backup::consume_integrity_intent(&self.root, name, &intent_bytes)?;
            #[cfg(test)]
            if std::env::var_os("KG_STOP_AFTER_INTEGRITY_CONSUMPTION").is_some() {
                std::process::exit(79);
            }
        }
        if fs::read_dir(&directory)?.next().transpose()?.is_some() {
            return Err(GardenError::Recovery(
                "Additional integrity intents remain pending.".into(),
            ));
        }
        if runtime_recovery {
            migration_backup::finish_pre_recovery(&self.root)?;
        }
        self.collection_diagnostics
            .retain(|item| item.kind != "integrity_recovery_blocked");
        Ok(())
    }

    fn apply_integrity_exclusion(
        &mut self,
        source_id: &str,
        version_id: &str,
        detail: &str,
    ) -> Result<()> {
        if self
            .integrity_recovering
            .swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            return Err(GardenError::Invalid(
                "Integrity recovery is already in progress.".into(),
            ));
        }
        let _guard = IntegrityRecoveryGuard(Arc::clone(&self.integrity_recovering));
        let mut page = self.open_source(source_id)?;
        if !page
            .info
            .versions_seen
            .iter()
            .any(|version| version.source_version_id == version_id)
        {
            return Err(GardenError::Recovery(
                "The integrity intent refers to an unknown source version; it remains pending."
                    .into(),
            ));
        }
        if let Some(audio) = candidate_audio_processing_mut(&mut page.info, version_id) {
            audio.state = "failed".into();
            audio.retry_at_ms = None;
            audio.detail = detail.chars().take(300).collect();
        }
        if let Some(version) = page
            .info
            .versions_seen
            .iter_mut()
            .find(|item| item.source_version_id == version_id)
        {
            version.state = "failed".into();
            version.coverage = "partial".into();
        }
        if page.info.current_version_id.is_some() {
            page.info.update_status = Some("failed".into());
        } else {
            page.info.semantic_state = "failed".into();
            page.info.extraction = ExtractionState::PartialText;
            page.info.extraction_detail = detail.chars().take(300).collect();
        }
        page.info.semantic_error = Some(detail.chars().take(300).collect());
        page.info.semantic_retry_at = None;
        self.exclude_failed_version(&mut page, version_id)
    }

    // The publication manifest is the durable exclusion journal: source status,
    // supported projections and their trusted records replay as one generation.
    fn exclude_failed_version(&mut self, source: &mut SourcePage, version_id: &str) -> Result<()> {
        let source_id = source.info.source_id.clone();
        let paths = self.knowledge_paths()?;
        let mut headers = Vec::new();
        for path in paths {
            let mut header = read_knowledge_header(&path)?;
            ensure_legacy_supports(&mut header);
            headers.push((path, header));
        }
        let excluded = |id: &str, version: &str| {
            id == source_id && (version == version_id || version == "legacy")
        };
        let mut referenced = HashMap::new();
        for (_, header) in &headers {
            for relationship in &header.relationships {
                if let Some(support) = relationship
                    .supports
                    .iter()
                    .find(|s| !excluded(&s.source_id, &s.source_version_id))
                {
                    for id in [&relationship.from_page_id, &relationship.to_page_id] {
                        referenced.insert(
                            id.clone(),
                            (support.source_id.clone(), support.evidence.clone()),
                        );
                    }
                }
            }
        }
        let mut files = Vec::new();
        let mut removals = Vec::new();
        let mut owners = HashMap::<String, SourcePage>::new();
        let empty = HashSet::new();
        for (path, mut header) in headers {
            let affected = knowledge_header_supported_by(&header, &source_id);
            if !affected {
                continue;
            }
            for fact in &mut header.facts {
                fact.supports
                    .retain(|s| !excluded(&s.source_id, &s.source_version_id));
            }
            header
                .facts
                .retain(|f| !f.supports.is_empty() || f.manual_correction.is_some());
            for relationship in &mut header.relationships {
                relationship
                    .supports
                    .retain(|s| !excluded(&s.source_id, &s.source_version_id));
            }
            header.relationships.retain(|r| !r.supports.is_empty());
            for tag in &mut header.tags {
                tag.supports
                    .retain(|s| !excluded(&s.source_id, &s.source_version_id));
            }
            header.tags.retain(|t| !t.supports.is_empty());
            header.facts = self.reconcile_facts(header.facts, Vec::new(), &empty)?;
            header.relationships =
                self.reconcile_relationships(header.relationships, Vec::new(), &empty)?;
            header.tags = self.reconcile_tags(header.tags, Vec::new(), &empty);
            if header.facts.is_empty()
                && header.relationships.is_empty()
                && header.tags.is_empty()
                && header.owner_content.is_empty()
                && header.uninterpreted_owner_edits.is_empty()
                && header.owner_metadata.is_empty()
                && header.external_edit_status.is_none()
                && !referenced.contains_key(&header.page_id)
            {
                source
                    .info
                    .knowledge_pages
                    .retain(|p| p.page_id != header.page_id);
                removals.push(path);
                continue;
            }
            if header.source_id == source_id {
                let support = header
                    .facts
                    .iter()
                    .flat_map(|f| &f.supports)
                    .chain(header.relationships.iter().flat_map(|r| &r.supports))
                    .next()
                    .map(|s| (s.source_id.clone(), s.evidence.clone()))
                    .or_else(|| {
                        header
                            .tags
                            .iter()
                            .flat_map(|t| &t.supports)
                            .next()
                            .map(|s| (s.source_id.clone(), s.evidence.clone()))
                    })
                    .or_else(|| referenced.get(&header.page_id).cloned());
                if let Some((owner, evidence)) = support {
                    header.source_id = owner;
                    header.evidence = evidence;
                }
            }
            if header.source_id != source_id {
                source
                    .info
                    .knowledge_pages
                    .retain(|p| p.page_id != header.page_id);
                if !owners.contains_key(&header.source_id) {
                    owners.insert(
                        header.source_id.clone(),
                        self.open_source(&header.source_id)?,
                    );
                }
                let owner = owners.get_mut(&header.source_id).unwrap();
                if !owner
                    .info
                    .knowledge_pages
                    .iter()
                    .any(|p| p.page_id == header.page_id)
                {
                    owner.info.knowledge_pages.push(KnowledgePageSummary {
                        page_id: header.page_id.clone(),
                        title: header.title.clone(),
                        kind: header.kind.clone(),
                        path: path
                            .strip_prefix(&self.root)
                            .unwrap()
                            .to_string_lossy()
                            .into_owned(),
                    });
                    owner.body = replace_semantic_section(&owner.body, &owner.info.knowledge_pages);
                }
            }
            files.push((
                path,
                self.render_knowledge_page(header, &HashMap::new())?
                    .into_bytes(),
            ));
        }
        source.body = replace_semantic_section(&source.body, &source.info.knowledge_pages);
        files.push((
            self.page_path(&source_id)?,
            serialize_page(&source.info, &source.body)?.into_bytes(),
        ));
        for (id, owner) in owners {
            files.push((
                self.page_path(&id)?,
                serialize_page(&owner.info, &owner.body)?.into_bytes(),
            ));
        }
        commit_publication_with_removals(
            &self.root,
            files,
            removals,
            &HashMap::new(),
            self.fail_after_publication_files.take(),
        )?;
        self.rebuild_index()
    }

    fn verified_asset_snapshot(
        &self,
        path: &Path,
        expected_sha256: &str,
        format: &str,
    ) -> Result<tempfile::NamedTempFile> {
        #[cfg(test)]
        VERIFIED_SNAPSHOT_COUNT.with(|count| count.set(count.get() + 1));
        let suffix = format!(
            ".{}",
            format
                .chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .take(16)
                .collect::<String>()
        );
        let mut snapshot = tempfile::Builder::new()
            .suffix(&suffix)
            .tempfile_in(self.root.join(".staging"))?;
        let mut input = File::open(path)?;
        let mut hasher = Sha256::new();
        let mut buffer = [0; 64 * 1024];
        loop {
            let count = input.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            hasher.update(&buffer[..count]);
            snapshot.write_all(&buffer[..count])?;
        }
        snapshot.as_file().sync_all()?;
        let digest = hex::encode(hasher.finalize());
        if digest != expected_sha256 {
            let recovery = self.root.join(".recovery/external-originals").join(digest);
            validate_real_collection_ancestors(&self.root, &recovery)?;
            if !recovery.exists() {
                write_atomic_from_file(&recovery, snapshot.path())?;
            }
            return Err(GardenError::Invalid("A retained original changed on disk; its changed bytes were retained for recovery and cannot be used as source evidence.".into()));
        }
        // Migration imports are journaled separately and must not create
        // collateral files before their import intent has been committed.
        if self.migration_import {
            return Ok(snapshot);
        }
        let mut input = snapshot.as_file().try_clone()?;
        std::io::Seek::seek(&mut input, std::io::SeekFrom::Start(0))?;
        self.retain_verified_original(&digest, &mut input)
            .map_err(|error| GardenError::Recovery(error.to_string()))?;
        Ok(snapshot)
    }

    fn verified_original_bytes(&self, path: &Path, expected_sha256: &str) -> Result<Vec<u8>> {
        let bytes = fs::read(path)?;
        if hex::encode(Sha256::digest(&bytes)) != expected_sha256 {
            let recovery = self
                .root
                .join(".recovery/external-originals")
                .join(hex::encode(Sha256::digest(&bytes)));
            validate_real_collection_ancestors(&self.root, &recovery)?;
            if !recovery.exists() {
                write_atomic(&recovery, &bytes)?;
            }
            return Err(GardenError::Invalid("A retained original changed on disk; its changed bytes were retained for recovery and cannot be used as source evidence.".into()));
        }
        if self.migration_import {
            return Ok(bytes);
        }
        self.retain_verified_original(expected_sha256, &mut std::io::Cursor::new(&bytes))
            .map_err(|error| GardenError::Recovery(error.to_string()))?;
        Ok(bytes)
    }

    fn retain_verified_original(&self, digest: &str, input: &mut impl Read) -> Result<()> {
        self.retain_verified_original_with_hook(digest, input, || {})
    }

    fn retain_verified_original_with_hook(
        &self,
        digest: &str,
        input: &mut impl Read,
        before_link: impl FnOnce(),
    ) -> Result<()> {
        use rustix::fs::{fchmod, linkat, mkdirat, openat, unlinkat, AtFlags, Mode, OFlags, CWD};
        use rustix::io::Errno;
        let directory_flags =
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let root = openat(CWD, &self.root, directory_flags, Mode::empty())
            .map_err(std::io::Error::from)?;
        match mkdirat(&root, ".recovery", Mode::from_bits_truncate(0o700)) {
            Ok(()) | Err(Errno::EXIST) => (),
            Err(error) => return Err(std::io::Error::from(error).into()),
        }
        let recovery = openat(&root, ".recovery", directory_flags, Mode::empty())
            .map_err(std::io::Error::from)?;
        match mkdirat(
            &recovery,
            "verified-originals",
            Mode::from_bits_truncate(0o700),
        ) {
            Ok(()) | Err(Errno::EXIST) => (),
            Err(error) => return Err(std::io::Error::from(error).into()),
        }
        let directory = openat(
            &recovery,
            "verified-originals",
            directory_flags,
            Mode::empty(),
        )
        .map_err(std::io::Error::from)?;
        let check_directory = || -> Result<()> {
            let current_recovery = openat(&root, ".recovery", directory_flags, Mode::empty())
                .map_err(std::io::Error::from)?;
            let current_directory = openat(
                &current_recovery,
                "verified-originals",
                directory_flags,
                Mode::empty(),
            )
            .map_err(std::io::Error::from)?;
            let expected_recovery = rustix::fs::fstat(&recovery).map_err(std::io::Error::from)?;
            let actual_recovery =
                rustix::fs::fstat(&current_recovery).map_err(std::io::Error::from)?;
            let expected = rustix::fs::fstat(&directory).map_err(std::io::Error::from)?;
            let actual = rustix::fs::fstat(&current_directory).map_err(std::io::Error::from)?;
            if expected_recovery.st_dev != actual_recovery.st_dev
                || expected_recovery.st_ino != actual_recovery.st_ino
                || expected.st_dev != actual.st_dev
                || expected.st_ino != actual.st_ino
            {
                return Err(GardenError::Invalid(
                    "Verified-original recovery directory changed; retry recovery.".into(),
                ));
            }
            Ok(())
        };
        match openat(
            &directory,
            digest,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(existing) => {
                let mut existing = File::from(existing);
                if !existing.metadata()?.is_file() {
                    return Err(GardenError::Invalid("Verified-original recovery entry is not a regular file; it remains preserved.".into()));
                }
                let mut hash = Sha256::new();
                let mut buffer = [0; 64 * 1024];
                loop {
                    let count = existing.read(&mut buffer)?;
                    if count == 0 {
                        break;
                    }
                    hash.update(&buffer[..count]);
                }
                if hex::encode(hash.finalize()) != digest {
                    return Err(GardenError::Invalid("Verified-original recovery entry conflicts with its expected digest; the conflicting bytes remain preserved.".into()));
                }
                check_directory()?;
                return Ok(());
            }
            Err(Errno::NOENT) => (),
            Err(error) => return Err(std::io::Error::from(error).into()),
        }
        match mkdirat(
            &recovery,
            "verified-original-staging",
            Mode::from_bits_truncate(0o700),
        ) {
            Ok(()) | Err(Errno::EXIST) => (),
            Err(error) => return Err(std::io::Error::from(error).into()),
        }
        let staging = openat(
            &recovery,
            "verified-original-staging",
            directory_flags,
            Mode::empty(),
        )
        .map_err(std::io::Error::from)?;
        let temporary = format!(".staged-{}", Uuid::new_v4());
        let fd = openat(
            &staging,
            temporary.as_str(),
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_bits_truncate(0o600),
        )
        .map_err(std::io::Error::from)?;
        let mut file = File::from(fd);
        file.try_lock_exclusive()?;
        let result = (|| -> Result<()> {
            let mut actual = Sha256::new();
            let mut buffer = [0; 64 * 1024];
            loop {
                let count = input.read(&mut buffer)?;
                if count == 0 {
                    break;
                }
                actual.update(&buffer[..count]);
                file.write_all(&buffer[..count])?;
            }
            if hex::encode(actual.finalize()) != digest {
                return Err(GardenError::Invalid(
                    "Verified original changed while retaining it; retry recovery.".into(),
                ));
            }
            file.sync_all()?;
            fchmod(&file, Mode::from_bits_truncate(0o400)).map_err(std::io::Error::from)?;
            file.sync_all()?;
            before_link();
            match linkat(
                &staging,
                temporary.as_str(),
                &directory,
                digest,
                AtFlags::empty(),
            ) {
                Ok(()) => (),
                Err(Errno::EXIST) => {
                    let existing = openat(
                        &directory,
                        digest,
                        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                        Mode::empty(),
                    )
                    .map_err(std::io::Error::from)?;
                    let mut existing = File::from(existing);
                    if !existing.metadata()?.is_file() {
                        return Err(GardenError::Invalid("Verified-original recovery entry is not a regular file; it remains preserved.".into()));
                    }
                    let mut hash = Sha256::new();
                    let mut buffer = [0; 64 * 1024];
                    loop {
                        let count = existing.read(&mut buffer)?;
                        if count == 0 {
                            break;
                        }
                        hash.update(&buffer[..count]);
                    }
                    if hex::encode(hash.finalize()) != digest {
                        return Err(GardenError::Invalid("Verified-original recovery entry conflicts with its expected digest; the conflicting bytes remain preserved.".into()));
                    }
                }
                Err(error) => return Err(std::io::Error::from(error).into()),
            }
            File::from(directory.try_clone()?).sync_all()?;
            check_directory()?;
            Ok(())
        })();
        let _ = unlinkat(&staging, temporary.as_str(), AtFlags::empty());
        result
    }

    pub fn verified_original_open_path(&mut self, source_id: &str) -> Result<PathBuf> {
        self.require_integrity_recovered()?;
        let page = self.open_source(source_id)?;
        let version_id = page
            .info
            .current_version_id
            .clone()
            .unwrap_or_else(|| page.info.sha256.clone());
        let path = match self.original_path(source_id) {
            Ok(path) => path,
            Err(error) => {
                self.record_original_integrity_failure(source_id, &version_id, &error)?;
                return Err(error);
            }
        };
        self.verified_open_copy(
            source_id,
            &version_id,
            &path,
            &page.info.sha256,
            &page.info.format,
        )
    }

    pub fn verified_original_version_open_path(
        &mut self,
        source_id: &str,
        version_id: &str,
        asset: &str,
    ) -> Result<PathBuf> {
        self.require_integrity_recovered()?;
        let page = self.open_source(source_id)?;
        let version = page
            .info
            .versions_seen
            .iter()
            .find(|version| version.source_version_id == version_id)
            .cloned()
            .ok_or_else(|| {
                GardenError::Invalid("The retained source version is unknown.".into())
            })?;
        let current_asset =
            version.source_version_id == page.info.sha256 && asset == page.info.asset;
        if (asset != version.asset && !current_asset)
            || !asset.starts_with("original")
            || Path::new(asset).components().count() != 1
        {
            return Err(GardenError::Invalid(
                "The retained version's link is not a known original asset.".into(),
            ));
        }
        let path = match self.original_version_path(source_id, version_id, asset) {
            Ok(path) => path,
            Err(error) => {
                self.record_original_integrity_failure(source_id, version_id, &error)?;
                return Err(error);
            }
        };
        self.verified_open_copy(
            source_id,
            version_id,
            &path,
            &version.sha256,
            &version.format,
        )
    }

    pub fn verified_original_asset_open_path(
        &mut self,
        source_id: &str,
        asset: &str,
    ) -> Result<PathBuf> {
        self.require_integrity_recovered()?;
        let page = self.open_source(source_id)?;
        if asset == page.info.asset {
            return self.verified_original_open_path(source_id);
        }
        let versions = page
            .info
            .versions_seen
            .iter()
            .filter(|version| version.asset == asset)
            .collect::<Vec<_>>();
        let [version] = versions.as_slice() else {
            return Err(GardenError::Invalid(
                "The retained original asset is unknown or ambiguous.".into(),
            ));
        };
        let version_id = version.source_version_id.clone();
        self.verified_original_version_open_path(source_id, &version_id, asset)
    }

    fn verified_open_copy(
        &mut self,
        source_id: &str,
        version_id: &str,
        path: &Path,
        digest: &str,
        format: &str,
    ) -> Result<PathBuf> {
        let snapshot = match self.verified_asset_snapshot(path, digest, format) {
            Ok(snapshot) => snapshot,
            Err(error) => {
                self.record_original_integrity_failure(source_id, version_id, &error)?;
                return Err(error);
            }
        };
        let suffix = format
            .chars()
            .filter(|character| character.is_ascii_alphanumeric())
            .take(16)
            .collect::<String>();
        let file = if suffix.is_empty() {
            "original".to_owned()
        } else {
            format!("original.{suffix}")
        };
        let output = self
            .root
            .join(".derived/opened-originals")
            .join(digest)
            .join(file);
        validate_real_collection_ancestors(&self.root, &output)?;
        match fs::symlink_metadata(&output) {
            Ok(metadata) if metadata.is_file() => {
                let mut input = File::open(&output)?;
                let mut hasher = Sha256::new();
                let mut buffer = [0; 64 * 1024];
                loop {
                    let count = input.read(&mut buffer)?;
                    if count == 0 {
                        break;
                    }
                    hasher.update(&buffer[..count]);
                }
                let actual = hex::encode(hasher.finalize());
                if actual == digest {
                    return Ok(output);
                }
                let retained = self.root.join(".recovery/external-originals").join(actual);
                validate_real_collection_ancestors(&self.root, &retained)?;
                if !retained.exists() {
                    write_atomic_from_file(&retained, &output)?;
                }
            }
            Ok(_) => {
                return Err(GardenError::Invalid(
                    "The private viewer copy is not a regular file.".into(),
                ))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
        }
        write_atomic_from_file(&output, snapshot.path())?;
        let mut permissions = fs::metadata(&output)?.permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&output, permissions)?;
        Ok(output)
    }

    pub fn original_path(&self, source_id: &str) -> Result<PathBuf> {
        self.original_path_for_page(&self.open_source(source_id)?)
    }

    // Use the same validated page for both the original link and its digest.
    // Reopening it here would decode the entire source header for each match.
    fn original_path_for_page(&self, page: &SourcePage) -> Result<PathBuf> {
        let source_id = &page.info.source_id;
        let asset = &page.info.asset;
        if !asset.starts_with("original") || Path::new(asset).components().count() != 1 {
            return Err(GardenError::Invalid(
                "The original's link is not a retained asset.".into(),
            ));
        }
        let bundle = fs::canonicalize(self.source_dir(source_id)?)?;
        let sources_root = fs::canonicalize(self.root.join("sources"))?;
        if bundle.parent() != Some(sources_root.as_path()) {
            return Err(GardenError::Invalid(
                "The source bundle leaves the collection.".into(),
            ));
        }
        let original = fs::canonicalize(bundle.join(asset))?;
        if original.parent() != Some(bundle.as_path()) {
            return Err(GardenError::Invalid(
                "The original's link leaves its source bundle.".into(),
            ));
        }
        Ok(original)
    }

    /// Hold the returned snapshot throughout rendering/inference and call
    /// `verify_version_snapshot_current` immediately before publishing results.
    pub(crate) fn verified_version_snapshot(
        &mut self,
        source_id: &str,
        version_id: &str,
        asset: &str,
    ) -> Result<VerifiedVersionSnapshot> {
        self.require_integrity_recovered()?;
        let page = self.open_source(source_id)?;
        let version = page
            .info
            .versions_seen
            .iter()
            .find(|version| version.source_version_id == version_id)
            .ok_or_else(|| {
                GardenError::Invalid("The retained source version is unknown.".into())
            })?;
        let current_asset =
            version.source_version_id == page.info.sha256 && asset == page.info.asset;
        if (asset != version.asset && !current_asset)
            || !asset.starts_with("original")
            || Path::new(asset).components().count() != 1
        {
            return Err(GardenError::Invalid(
                "The retained version's link is not a known original asset.".into(),
            ));
        }
        let digest = version.sha256.clone();
        let format = version.format.clone();
        let path = match self.original_version_path(source_id, version_id, asset) {
            Ok(path) => path,
            Err(error) => {
                self.record_original_integrity_failure(source_id, version_id, &error)?;
                return Err(error);
            }
        };
        let file = match self.verified_asset_snapshot(&path, &digest, &format) {
            Ok(file) => file,
            Err(error) => {
                self.record_original_integrity_failure(source_id, version_id, &error)?;
                return Err(error);
            }
        };
        Ok(VerifiedVersionSnapshot {
            file,
            source_id: source_id.into(),
            version_id: version_id.into(),
            asset: asset.into(),
            digest,
            format,
        })
    }

    /// Recheck trusted identity and original bytes before committing work based
    /// on a snapshot. Callers must also retain their normal publication guard.
    pub(crate) fn verify_version_snapshot_current(
        &mut self,
        snapshot: &VerifiedVersionSnapshot,
    ) -> Result<()> {
        self.require_integrity_recovered()?;
        let page = self.open_source(&snapshot.source_id)?;
        let version = page
            .info
            .versions_seen
            .iter()
            .find(|version| version.source_version_id == snapshot.version_id)
            .ok_or_else(|| {
                GardenError::Invalid("The retained source version is no longer available.".into())
            })?;
        let current_asset =
            version.source_version_id == page.info.sha256 && snapshot.asset == page.info.asset;
        if (version.asset != snapshot.asset && !current_asset)
            || version.sha256 != snapshot.digest
            || version.format != snapshot.format
        {
            return Err(GardenError::Invalid(
                "The retained source version changed while processing; retry.".into(),
            ));
        }
        let path = match self.original_version_path(
            &snapshot.source_id,
            &snapshot.version_id,
            &snapshot.asset,
        ) {
            Ok(path) => path,
            Err(error) => {
                self.record_original_integrity_failure(
                    &snapshot.source_id,
                    &snapshot.version_id,
                    &error,
                )?;
                return Err(error);
            }
        };
        match self.verified_asset_snapshot(&path, &snapshot.digest, &snapshot.format) {
            Ok(_) => Ok(()),
            Err(error) => {
                self.record_original_integrity_failure(
                    &snapshot.source_id,
                    &snapshot.version_id,
                    &error,
                )?;
                Err(error)
            }
        }
    }

    fn snapshot_or_enqueue(
        &self,
        source_id: &str,
        version_id: &str,
        path: &Path,
        digest: &str,
        format: &str,
    ) -> Result<tempfile::NamedTempFile> {
        match self.verified_asset_snapshot(path, digest, format) {
            Ok(snapshot) => Ok(snapshot),
            Err(error) => {
                if !matches!(error, GardenError::Recovery(_)) {
                    self.enqueue_integrity_exclusion(source_id, version_id, &error.to_string())?;
                }
                Err(error)
            }
        }
    }

    pub fn preview_container_part(
        &mut self,
        source_id: &str,
        version: &str,
        asset: &str,
        locator: &str,
    ) -> Result<String> {
        if locator.len() > 4096
            || !(locator.starts_with("EMAIL ") || locator.starts_with("ZIP "))
            || locator.contains(['\n', '\r', ']'])
        {
            return Err(GardenError::Invalid("Invalid container locator.".into()));
        }
        let snapshot = self.verified_version_snapshot(source_id, version, asset)?;
        let format = &snapshot.format;
        if !matches!(format.as_str(), "eml" | "zip") {
            return Err(GardenError::Invalid(
                "This retained original is not a supported container.".into(),
            ));
        }
        let projection =
            crate::containers::isolated_extract(snapshot.path(), format, "Retained source")
                .map_err(GardenError::Invalid)?;
        let marker = format!("[{locator}] ");
        let text = projection
            .semantic_text
            .lines()
            .filter_map(|line| line.strip_prefix(&marker))
            .collect::<Vec<_>>()
            .join("\n");
        if text.is_empty() {
            return Err(GardenError::Invalid(
                "This part is empty, unavailable, or was not extracted.".into(),
            ));
        }
        self.verify_version_snapshot_current(&snapshot)?;
        Ok(text)
    }

    pub fn preview_original(&self, source_id: &str) -> Result<String> {
        self.require_integrity_recovered()?;
        let source = self.open_source(source_id)?;
        if !crate::photo::is_photo(&source.info.format) {
            return Err(GardenError::Invalid(
                "This original is not a supported photograph.".into(),
            ));
        }
        let version = source
            .info
            .current_version_id
            .as_deref()
            .unwrap_or(&source.info.sha256);
        let original = match self.original_path(source_id) {
            Ok(path) => path,
            Err(error) => {
                self.enqueue_integrity_exclusion(source_id, version, &error.to_string())?;
                return Err(error);
            }
        };
        let snapshot = self.snapshot_or_enqueue(
            source_id,
            version,
            &original,
            &source.info.sha256,
            &source.info.format,
        )?;
        let preview = crate::photo::preview(snapshot.path()).map_err(GardenError::Invalid)?;
        self.snapshot_or_enqueue(
            source_id,
            version,
            &original,
            &source.info.sha256,
            &source.info.format,
        )?;
        Ok(preview)
    }

    pub fn preview_video_frame(
        &self,
        source_id: &str,
        source_version_id: &str,
        asset: &str,
        at_ms: u64,
    ) -> Result<crate::media::VideoPreview> {
        self.require_integrity_recovered()?;
        let source = self.open_source(source_id)?;
        let version = source
            .info
            .versions_seen
            .iter()
            .find(|version| version.source_version_id == source_version_id)
            .ok_or_else(|| {
                GardenError::Invalid("The retained source version is unknown.".into())
            })?;
        let current_asset =
            version.source_version_id == source.info.sha256 && asset == source.info.asset;
        if (asset != version.asset && !current_asset)
            || !asset.starts_with("original")
            || Path::new(asset).components().count() != 1
        {
            return Err(GardenError::Invalid(
                "The retained version's link is not a known original asset.".into(),
            ));
        }
        let original = match self.original_version_path(source_id, source_version_id, asset) {
            Ok(path) => path,
            Err(error) => {
                self.enqueue_integrity_exclusion(source_id, source_version_id, &error.to_string())?;
                return Err(error);
            }
        };
        let snapshot = self.snapshot_or_enqueue(
            source_id,
            source_version_id,
            &original,
            &version.sha256,
            &version.format,
        )?;
        let snapshot_path = snapshot.path();
        if !crate::media::is_video_path(snapshot_path) {
            return Err(GardenError::Invalid(
                "This original is not a supported video.".into(),
            ));
        }
        let workspace = tempfile::tempdir()?;
        let jpeg = workspace.path().join("frame.jpg");
        let frame = self
            .audio_processor
            .extract_frame(snapshot_path, at_ms, &jpeg)
            .map_err(GardenError::Invalid)?;
        let data_url = crate::photo::preview(&jpeg).map_err(GardenError::Invalid)?;
        self.snapshot_or_enqueue(
            source_id,
            source_version_id,
            &original,
            &version.sha256,
            &version.format,
        )?;
        Ok(crate::media::VideoPreview { data_url, frame })
    }

    pub fn original_asset_path(&self, source_id: &str, asset: &str) -> Result<PathBuf> {
        if !asset.starts_with("original") || Path::new(asset).components().count() != 1 {
            return Err(GardenError::Invalid(
                "The original's link is not a retained asset.".into(),
            ));
        }
        let page = self.open_source(source_id)?;
        if asset == page.info.asset {
            return self.original_path(source_id);
        }
        let candidates = page
            .info
            .versions_seen
            .iter()
            .filter(|version| version.asset == asset)
            .collect::<Vec<_>>();
        let [version] = candidates.as_slice() else {
            return Err(GardenError::Invalid(
                "The retained original asset is unknown or ambiguous; its source version must be specified.".into(),
            ));
        };
        self.original_version_path(source_id, &version.source_version_id, asset)
    }

    pub fn original_version_path(
        &self,
        source_id: &str,
        source_version_id: &str,
        asset: &str,
    ) -> Result<PathBuf> {
        if source_version_id.len() != 64
            || !source_version_id
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        {
            return Err(GardenError::Invalid(
                "Invalid source version identity.".into(),
            ));
        }
        let page = self.open_source(source_id)?;
        let version = page
            .info
            .versions_seen
            .iter()
            .find(|version| version.source_version_id == source_version_id)
            .ok_or_else(|| {
                GardenError::Invalid("The retained source version is unknown.".into())
            })?;
        if version.withdrawn {
            return Err(GardenError::Invalid(
                "This source version is no longer supported by an active origin.".into(),
            ));
        }
        let current_asset =
            version.source_version_id == page.info.sha256 && asset == page.info.asset;
        if (asset != version.asset && !current_asset)
            || !asset.starts_with("original")
            || Path::new(asset).components().count() != 1
        {
            return Err(GardenError::Invalid(
                "The retained version's link is not a known original asset.".into(),
            ));
        }
        // The first acquisition lives at the source root until a replacement
        // archives it. Resolve that exact identity through the same containment
        // checks as ordinary original opening; never substitute another version.
        if source_version_id == page.info.sha256 {
            return self.original_path(source_id);
        }
        let source_bundle = fs::canonicalize(self.source_dir(source_id)?)?;
        let sources_root = fs::canonicalize(self.root.join("sources"))?;
        if source_bundle.parent() != Some(sources_root.as_path()) {
            return Err(GardenError::Invalid(
                "The source bundle leaves the collection.".into(),
            ));
        }
        let versions_dir = fs::canonicalize(source_bundle.join("versions"))?;
        if versions_dir.parent() != Some(source_bundle.as_path()) {
            return Err(GardenError::Invalid(
                "The retained versions directory leaves its source bundle.".into(),
            ));
        }
        let version_dir = fs::canonicalize(versions_dir.join(source_version_id))?;
        if version_dir.parent() != Some(versions_dir.as_path()) {
            return Err(GardenError::Invalid(
                "The retained version leaves its source bundle.".into(),
            ));
        }
        let original = fs::canonicalize(version_dir.join(asset))?;
        if original.parent() != Some(version_dir.as_path()) {
            return Err(GardenError::Invalid(
                "The retained original leaves its version bundle.".into(),
            ));
        }
        Ok(original)
    }

    pub fn list_sources(&self, offset: usize) -> Result<SourceList> {
        self.require_integrity_recovered()?;
        let offset_i64 = i64::try_from(offset)
            .map_err(|_| GardenError::Invalid("Invalid page offset.".into()))?;
        let mut statement = self
            .index
            .prepare("SELECT summary FROM sources ORDER BY source_id LIMIT ?1 OFFSET ?2")?;
        let rows = statement.query_map(params![(PAGE_SIZE + 1) as i64, offset_i64], |row| {
            row.get::<_, String>(0)
        })?;
        let mut sources = Vec::new();
        for row in rows {
            sources.push(
                serde_json::from_str::<SourceSummary>(&row?)
                    .map_err(|e| GardenError::Invalid(e.to_string()))?,
            );
        }
        let next_offset = if sources.len() > PAGE_SIZE {
            sources.pop();
            Some(offset + PAGE_SIZE)
        } else {
            None
        };
        Ok(SourceList {
            sources,
            next_offset,
        })
    }

    pub fn search_pages(&mut self, request: PageSearchRequest) -> Result<PageSearchResults> {
        self.resume_pending_startup()?;
        self.recover_integrity_exclusions()?;
        let query = request.query.trim();
        let meaning_mode = request.mode == PageSearchMode::Meaning;
        let normalized_tags = request
            .tags
            .iter()
            .map(|tag| normalize_tag(tag))
            .collect::<Result<Vec<_>>>()?;
        let date_from = request
            .date_from
            .as_deref()
            .map(validate_iso_date)
            .transpose()?;
        let date_to = request
            .date_to
            .as_deref()
            .map(validate_iso_date)
            .transpose()?;
        if date_from
            .as_ref()
            .zip(date_to.as_ref())
            .is_some_and(|(from, to)| from > to)
        {
            return Err(GardenError::Invalid(
                "The start date must not be after the end date.".into(),
            ));
        }
        let processing_status = request.processing_status.as_deref();
        if processing_status.is_some_and(|status| {
            ![
                "pending",
                "processing",
                "complete",
                "failed",
                "unavailable",
                "update_pending",
                "update_failed",
                "identity_ambiguous",
                "extraction_incomplete",
                "source_unavailable",
            ]
            .contains(&status)
        }) {
            return Err(GardenError::Invalid("Unknown processing status.".into()));
        }
        let format_filter = request.format.as_deref().filter(|value| !value.is_empty());
        let has_metadata_filters = !normalized_tags.is_empty()
            || date_from.is_some()
            || date_to.is_some()
            || format_filter.is_some()
            || processing_status.is_some();
        let meaning_filters = has_metadata_filters.then_some(MeaningFilters {
            tags: &normalized_tags,
            date_from: date_from.as_deref(),
            date_to: date_to.as_deref(),
            format: format_filter,
            processing_status,
        });
        let meaning_ranked = if meaning_mode && !query.is_empty() {
            let ranked = match self.meaning_search.as_mut() {
                Some(engine) => {
                    engine.ranked_pages(&self.index, query, 250, meaning_filters.as_ref())
                }
                None => Err(self.meaning_search_status.clone()),
            };
            match ranked {
                Ok(items) => items,
                Err(error) => {
                    if !self.meaning_search_status.starts_with("missing_assets:") {
                        self.meaning_search_status = format!("incomplete_index: {error}");
                    }
                    Vec::new()
                }
            }
        } else {
            Vec::new()
        };
        let meaning_scores = meaning_ranked.iter().cloned().collect::<HashMap<_, _>>();
        let mut where_parts = Vec::<String>::new();
        let mut values = Vec::<rusqlite::types::Value>::new();
        if meaning_mode {
            if meaning_ranked.is_empty() {
                where_parts.push("0 = 1".into());
            } else {
                let placeholders = vec!["?"; meaning_ranked.len()].join(", ");
                // FTS5 can seek by rowid. Filtering its unindexed page_id
                // column instead would read every page for a bounded result.
                where_parts.push(format!(
                    "page_search.rowid IN (SELECT fts_rowid FROM search_rowids WHERE page_id IN ({placeholders}))"
                ));
                values.extend(
                    meaning_ranked
                        .iter()
                        .map(|(page_id, _)| page_id.clone().into()),
                );
            }
        } else if !query.is_empty() {
            where_parts.push("page_search MATCH ?".into());
            values.push(fts_expression(query).into());
        }
        if !normalized_tags.is_empty() {
            let placeholders = vec!["?"; normalized_tags.len()].join(", ");
            where_parts.push(format!(
                "EXISTS (SELECT 1 FROM page_tags t WHERE t.page_id = page_search.page_id AND t.normalized IN ({placeholders}))"
            ));
            values.extend(normalized_tags.iter().cloned().map(Into::into));
        }
        if let Some(from) = date_from {
            where_parts.push("event_date IS NOT NULL AND event_date >= ?".into());
            values.push(from.into());
        }
        if let Some(to) = date_to {
            where_parts.push("event_date IS NOT NULL AND event_date <= ?".into());
            values.push(to.into());
        }
        if let Some(format) = format_filter {
            where_parts.push("lower(format) = lower(?)".into());
            values.push(format.to_lowercase().into());
        }
        if let Some(status) = processing_status {
            where_parts.push("processing_status = ?".into());
            values.push(status.to_owned().into());
        }
        let where_sql = if where_parts.is_empty() {
            "1 = 1".to_owned()
        } else {
            where_parts.join(" AND ")
        };
        let excerpt = if query.is_empty() || meaning_mode {
            "substr(content, 1, 240)"
        } else {
            "snippet(page_search, 5, '', '', ' … ', 24)"
        };
        let search_order = if meaning_mode {
            "title COLLATE NOCASE, page_id"
        } else {
            "CASE WHEN ? = '' THEN 0 WHEN lower(title) = lower(?) THEN 0
              WHEN instr(lower(title), lower(?)) > 0 THEN 1 ELSE 2 END,
             bm25(page_search), title COLLATE NOCASE, page_id"
        };
        let sql = format!(
            "SELECT page_id, source_id, page_type, title, kind, {excerpt} AS excerpt,
                    event_date, format, extraction, processing_status, match_location
             FROM page_search
             WHERE {where_sql}
             ORDER BY {search_order}
             LIMIT ? OFFSET ?"
        );
        if !meaning_mode {
            values.extend([
                query.to_owned().into(),
                query.to_owned().into(),
                query.to_owned().into(),
            ]);
        }
        values.extend([
            (if meaning_mode {
                251_i64
            } else {
                (PAGE_SIZE + 1) as i64
            })
            .into(),
            i64::try_from(if meaning_mode { 0 } else { request.offset })
                .map_err(|_| GardenError::Invalid("Invalid result offset.".into()))?
                .into(),
        ]);
        let mut statement = self.index.prepare(&sql)?;
        let rows = statement.query_map(params_from_iter(values.iter()), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, String>(7)?,
                row.get::<_, String>(8)?,
                row.get::<_, String>(9)?,
                row.get::<_, Option<String>>(10)?,
            ))
        })?;
        let mut pages = Vec::new();
        for row in rows {
            let (
                page_id,
                source_id,
                page_type,
                title,
                kind,
                excerpt,
                event_date,
                format,
                extraction,
                processing_status,
                match_location,
            ) = row?;
            let match_location = match_location
                .map(|value| serde_json::from_str(&value))
                .transpose()
                .map_err(|error| GardenError::Invalid(error.to_string()))?;
            let meaning_score = meaning_scores.get(&page_id).copied();
            // A stale row mapping must never substitute an unrelated page.
            if meaning_mode && meaning_score.is_none() {
                continue;
            }
            pages.push(PageResult {
                page_id,
                source_id: source_id.clone(),
                page_type,
                title: title.clone(),
                kind,
                excerpt: excerpt.trim().to_owned(),
                tags: Vec::new(),
                format,
                event_date: event_date.clone(),
                extraction: parse_extraction(&extraction)?,
                processing_status,
                matched_by: if meaning_mode {
                    "meaning"
                } else if !query.is_empty() && title.to_lowercase().contains(&query.to_lowercase())
                {
                    "title"
                } else if !normalized_tags.is_empty() {
                    "tag"
                } else {
                    "keyword"
                }
                .into(),
                meaning_score,
                match_location,
            });
        }
        if meaning_mode {
            pages.sort_by(|left, right| {
                meaning_scores
                    .get(&right.page_id)
                    .copied()
                    .unwrap_or_default()
                    .total_cmp(
                        &meaning_scores
                            .get(&left.page_id)
                            .copied()
                            .unwrap_or_default(),
                    )
            });
            let start = request.offset.min(pages.len());
            let end = start.saturating_add(PAGE_SIZE + 1).min(pages.len());
            pages = pages.into_iter().skip(start).take(end - start).collect();
        }
        let next_offset = if pages.len() > PAGE_SIZE {
            pages.pop();
            Some(request.offset.saturating_add(PAGE_SIZE))
        } else {
            None
        };
        // Resolve only the visible page after ranking and pagination. One pass
        // detects moved and duplicate identities for every missing locator.
        let mut locations = HashMap::new();
        if !query.is_empty() || !normalized_tags.is_empty() {
            let wanted: HashSet<_> = pages
                .iter()
                .filter(|page| page.page_type != "source" && page.match_location.is_none())
                .map(|page| page.page_id.as_str())
                .collect();
            locations = self.reader_locations(&wanted).unwrap_or_default();
        }
        for page in &mut pages {
            page.tags = self.page_tags(&page.page_id)?;
            if page.match_location.is_none() {
                page.match_location = self.find_match_location(
                    page,
                    locations.get(&page.page_id).and_then(Option::as_deref),
                    query,
                    &normalized_tags,
                )?;
            }
        }
        let available_tags = {
            let mut statement = self
                .index
                .prepare("SELECT DISTINCT label FROM page_tags ORDER BY normalized")?;
            let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
            rows.collect::<std::result::Result<Vec<_>, _>>()?
        };
        // Seek from one distinct format to the next using the covering
        // index. DISTINCT would still walk every page on every keystroke.
        let available_formats = {
            let mut statement = self.index.prepare(
                "WITH RECURSIVE formats(value) AS (
                    SELECT MIN(format) FROM query_page_metadata WHERE format > ''
                    UNION ALL
                    SELECT (SELECT MIN(format) FROM query_page_metadata WHERE format > value)
                    FROM formats WHERE value IS NOT NULL
                )
                SELECT value FROM formats WHERE value IS NOT NULL ORDER BY value",
            )?;
            let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
            rows.collect::<std::result::Result<Vec<_>, _>>()?
        };
        Ok(PageSearchResults {
            pages,
            next_offset,
            available_tags,
            available_formats,
            available_statuses: ["pending", "processing", "complete", "failed", "unavailable"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
            meaning_search_status: self.meaning_search_status.clone(),
        })
    }

    fn page_tags(&self, page_id: &str) -> Result<Vec<String>> {
        let mut statement = self.index.prepare(
            "SELECT DISTINCT label FROM page_tags WHERE page_id = ?1 ORDER BY normalized",
        )?;
        let rows = statement.query_map([page_id], |row| row.get::<_, String>(0))?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(GardenError::from)
    }

    fn find_match_location(
        &self,
        page: &PageResult,
        knowledge_path: Option<&Path>,
        query: &str,
        tags: &[String],
    ) -> Result<Option<SearchMatchLocation>> {
        let terms = if query.trim().is_empty() {
            tags.first().map(String::as_str).unwrap_or("")
        } else {
            query
        }
        .split(|character: char| !character.is_alphanumeric())
        .filter(|term| !term.is_empty())
        .map(str::to_lowercase)
        .collect::<Vec<_>>();
        if terms.is_empty() {
            return Ok(None);
        }
        if page.page_type == "source" {
            let source_id = &page.source_id;
            let source = self.open_source(source_id)?;
            let bytes = self
                .verified_original_bytes(
                    &self.original_path_for_page(&source)?,
                    &source.info.sha256,
                )
                .unwrap_or_default();
            if let Ok(text) = String::from_utf8(bytes) {
                if let Some((start, end)) = find_text_match(&text, &terms) {
                    let line_start =
                        text[..start].bytes().filter(|byte| *byte == b'\n').count() + 1;
                    let line_end = text[..end].bytes().filter(|byte| *byte == b'\n').count() + 1;
                    return Ok(Some(SearchMatchLocation {
                        record_id: format!("source:{}", source.info.page_id),
                        source_id: source.info.source_id,
                        source_version_id: source
                            .info
                            .current_version_id
                            .clone()
                            .or(source.info.pending_version_id.clone())
                            .or_else(|| Some(source.info.sha256.clone())),
                        quote: text[start..end].to_owned(),
                        byte_start: start,
                        byte_end: end,
                        line_start,
                        line_end,
                        offset_basis: preserved_text_basis(),
                        source_location: None,
                    }));
                }
            }
            return Ok(None);
        }
        let Some(path) = knowledge_path else {
            return Ok(None);
        };
        let markdown = match read_bounded_text(path, MAX_PAGE_BYTES) {
            Ok(markdown) => markdown,
            Err(_) => return Ok(None),
        };
        let header = match parse_knowledge_header(&markdown) {
            Ok(header) if header.page_id == page.page_id => header,
            _ => return Ok(None),
        };
        for fact in &header.facts {
            if contains_all_terms(
                &format!("{} {} {}", fact.property, fact.value, fact.evidence.quote),
                &terms,
            ) {
                let location = if let Some(support) = self.latest_support(&fact.supports)? {
                    search_location(
                        &fact.fact_id,
                        &support.source_id,
                        Some(&support.source_version_id),
                        &support.evidence,
                    )
                } else {
                    search_location(&fact.fact_id, &header.source_id, None, &fact.evidence)
                };
                return Ok(Some(location));
            }
        }
        for relationship in &header.relationships {
            if contains_all_terms(
                &format!("{} {}", relationship.kind, relationship.evidence.quote),
                &terms,
            ) {
                let location = if let Some(support) =
                    self.latest_relationship_support(&relationship.supports)?
                {
                    search_location(
                        &relationship.relationship_id,
                        &support.source_id,
                        Some(&support.source_version_id),
                        &support.evidence,
                    )
                } else {
                    search_location(
                        &relationship.relationship_id,
                        &header.source_id,
                        None,
                        &relationship.evidence,
                    )
                };
                return Ok(Some(location));
            }
        }
        for tag in &header.tags {
            if tags.contains(&tag.normalized) || contains_all_terms(&tag.label, &terms) {
                if let Some(support) = self.latest_tag_support(&tag.supports)? {
                    return Ok(Some(search_location(
                        &format!("tag:{}", tag.normalized),
                        &support.source_id,
                        Some(&support.source_version_id),
                        &support.evidence,
                    )));
                }
            }
        }
        Ok(None)
    }

    pub fn rebuild_index(&mut self) -> Result<()> {
        self.require_integrity_recovered()?;
        // A failed publication is a committed intent, even if the process did
        // not exit. Finish it before capturing edits or rebuilding derived state.
        recover_publications(&self.root)?;
        self.capture_external_knowledge_edits()?;
        // Resolve identities once per generation instead of rescanning every page
        // for each source. Keep the lookup in SQLite so it remains disposable.
        let knowledge_paths = index_stage::PageInventory::scan(self)?;
        let staged_generation = self.prepare_page_lookup_stage(&knowledge_paths)?;
        let staged_source_versions = self.prepare_source_version_stage()?;
        #[cfg(test)]
        if let Some(hook) = self.before_source_version_indexing.take() {
            hook();
        }
        self.index.execute_batch("PRAGMA temp_store=FILE;")?;
        let transaction = self.index.unchecked_transaction()?;
        transaction.execute_batch(
            "CREATE TEMP TABLE rebuild_page_paths(page_id TEXT PRIMARY KEY, path TEXT NOT NULL);",
        )?;
        let mut has_non_utf8_paths = false;
        if let Some(generation) = staged_generation {
            let count = transaction.execute(
                "INSERT INTO rebuild_page_paths(page_id,path) SELECT page_id,path FROM rebuild_page_lookup_stage WHERE generation=?1 AND EXISTS (SELECT 1 FROM rebuild_page_lookup_progress WHERE singleton=1 AND generation=?1 AND complete=1)",
                [&generation],
            )?;
            if count != knowledge_paths.len() {
                return Err(GardenError::Invalid(
                    "Page lookup staging is incomplete; retry reconciliation.".into(),
                ));
            }
        } else {
            for path in knowledge_paths.iter() {
                let path = &path?;
                if let Some(path_text) = path.to_str() {
                    let header = read_knowledge_header(path)?;
                    transaction.execute(
                        "INSERT INTO rebuild_page_paths(page_id,path) VALUES (?1,?2)",
                        params![header.page_id, path_text],
                    )?;
                } else {
                    has_non_utf8_paths = true;
                }
            }
        }
        transaction.execute("DELETE FROM sources", [])?;
        transaction.execute("DELETE FROM page_search", [])?;
        transaction.execute("DELETE FROM search_rowids", [])?;
        transaction.execute("DELETE FROM query_page_metadata", [])?;
        transaction.execute("DELETE FROM page_tags", [])?;
        transaction.execute("DELETE FROM source_origins", [])?;
        transaction.execute("DELETE FROM ambiguous_source_origins", [])?;
        transaction.execute("DELETE FROM source_versions", [])?;
        transaction.execute("DELETE FROM knowledge_pages", [])?;
        transaction.execute("DELETE FROM relationship_edges", [])?;
        transaction.execute("DELETE FROM timeline_entries", [])?;
        if staged_source_versions.is_some() {
            transaction.execute_batch("CREATE TEMP TABLE rebuild_source_observations(path TEXT PRIMARY KEY, observation TEXT NOT NULL);
                CREATE TEMP TABLE rebuild_expected_source_versions(source_id TEXT NOT NULL, version_id TEXT NOT NULL, format TEXT NOT NULL, PRIMARY KEY(source_id,version_id)) WITHOUT ROWID;
                CREATE TEMP TABLE rebuild_expected_source_summaries(source_id TEXT PRIMARY KEY, summary TEXT NOT NULL);")?;
        }
        for entry in fs::read_dir(self.root.join("sources"))? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let page = self.readable_source_entry(&entry);
            if staged_source_versions.is_some() {
                let path = entry.path();
                let path = path.to_str().ok_or_else(|| {
                    GardenError::Invalid(
                        "Source directory paths changed during staging; retry reconciliation."
                            .into(),
                    )
                })?;
                let observation = source_version_stage::source_observation(
                    path,
                    page.as_ref().map(|page| &page.info),
                )?;
                transaction.execute(
                    "INSERT INTO rebuild_source_observations(path,observation) VALUES (?1,?2)",
                    params![path, observation],
                )?;
            }
            let Some(page) = page else {
                continue;
            };
            let summary = summary_json(&page.info)?;
            if staged_source_versions.is_some() {
                // Publish summaries from the validated stage, so the committed
                // rows are exactly the ones the generation digest covered.
                transaction.execute(
                    "INSERT INTO rebuild_expected_source_summaries(source_id,summary) VALUES (?1,?2)",
                    params![page.info.source_id, summary],
                )?;
            } else {
                transaction.execute(
                    "INSERT INTO sources (source_id, summary) VALUES (?1, ?2)",
                    params![page.info.source_id, summary],
                )?;
            }
            for acquisition in &page.info.acquisitions {
                index_acquisition_record(&transaction, acquisition, &page.info.source_id)?;
            }
            for version in &page.info.versions_seen {
                if staged_source_versions.is_some() {
                    transaction.execute("INSERT OR REPLACE INTO rebuild_expected_source_versions(source_id,version_id,format) VALUES (?1,?2,?3)", params![page.info.source_id,version.source_version_id,version.format])?;
                } else {
                    transaction.execute(
                        "INSERT OR REPLACE INTO source_versions(source_id, source_version_id, format) VALUES (?1, ?2, ?3)",
                        params![page.info.source_id, version.source_version_id, version.format],
                    )?;
                }
            }
            index_collection_activity(&transaction, &page.info)?;
            collection::index_source(&transaction, &page.info)?;
            let documents =
                self.search_documents_for_source(&page.info, &transaction, has_non_utf8_paths)?;
            write_search_documents(&transaction, &documents)?;
        }
        if let Some(stage) = &staged_source_versions {
            #[cfg(test)]
            if let Some(hook) = self.before_final_source_validation.take() {
                hook();
            }
            let matches: bool = transaction.query_row(
                "SELECT NOT EXISTS(SELECT source_id,version_id,format FROM rebuild_source_versions_stage WHERE generation=?1 EXCEPT SELECT source_id,version_id,format FROM rebuild_expected_source_versions) AND NOT EXISTS(SELECT source_id,version_id,format FROM rebuild_expected_source_versions EXCEPT SELECT source_id,version_id,format FROM rebuild_source_versions_stage WHERE generation=?1) AND NOT EXISTS(SELECT source_id,summary FROM rebuild_source_summaries_stage WHERE generation=?1 EXCEPT SELECT source_id,summary FROM rebuild_expected_source_summaries) AND NOT EXISTS(SELECT source_id,summary FROM rebuild_expected_source_summaries EXCEPT SELECT source_id,summary FROM rebuild_source_summaries_stage WHERE generation=?1)",
                [&stage.generation], |row| row.get(0),
            )?;
            if !matches
                || source_version_stage::observed_source_digest(&transaction)? != stage.digest
                || !self.source_stage_inputs_match(stage)?
            {
                return Err(GardenError::Invalid(
                    "Source versions changed during indexing; retry reconciliation.".into(),
                ));
            }
            let complete: bool = transaction.query_row("SELECT EXISTS(SELECT 1 FROM rebuild_source_versions_progress WHERE singleton=1 AND generation=?1 AND complete=1)", [&stage.generation], |row| row.get(0))?;
            if !complete {
                return Err(GardenError::Invalid(
                    "Source version staging is incomplete; retry reconciliation.".into(),
                ));
            }
            transaction.execute("INSERT INTO source_versions(source_id,source_version_id,format) SELECT source_id,version_id,format FROM rebuild_source_versions_stage WHERE generation=?1", [&stage.generation])?;
            transaction.execute("INSERT INTO sources(source_id,summary) SELECT source_id,summary FROM rebuild_source_summaries_stage WHERE generation=?1", [&stage.generation])?;
            transaction.execute_batch("DROP TABLE rebuild_source_observations; DROP TABLE rebuild_expected_source_versions; DROP TABLE rebuild_expected_source_summaries;")?;
        }
        transaction.execute("DELETE FROM collection_source_pages WHERE NOT EXISTS (SELECT 1 FROM sources WHERE sources.source_id=collection_source_pages.source_id)",[])?;
        let pages_dir = self.root.join("pages");
        if pages_dir.is_dir() {
            for path in knowledge_paths.iter() {
                let path = &path?;
                if path.extension().and_then(|extension| extension.to_str()) != Some("md") {
                    continue;
                }
                let header = read_knowledge_header(path)?;
                let source_indexed: bool = transaction.query_row(
                    "SELECT EXISTS(SELECT 1 FROM sources WHERE source_id = ?1)",
                    [&header.source_id],
                    |row| row.get(0),
                )?;
                if !source_indexed {
                    // Authoritative owner edits outlive removal of their last source.
                    write_search_documents(
                        &transaction,
                        &[SearchDocument {
                            page_id: header.page_id.clone(),
                            source_id: header.source_id.clone(),
                            page_type: "knowledge".into(),
                            title: header.title.clone(),
                            kind: header.kind.clone(),
                            content: knowledge_search_content(&header),
                            format: "md".into(),
                            extraction: ExtractionState::TextPreserved,
                            processing_status: "source_unavailable".into(),
                            event_date: event_date_from_facts(&header.facts),
                            tags: header.tags.clone(),
                            doc_kind: "page".into(),
                            match_location: None,
                        }],
                    )?;
                }
                self.index_knowledge_header(&transaction, &header)?;
            }
        }
        self.refresh_revisions(&transaction)?;
        transaction.execute_batch("DROP TABLE rebuild_page_paths;")?;
        #[cfg(test)]
        if let Some(hook) = self.before_source_index_commit.take() {
            hook();
        }
        if let Some(stage) = &staged_source_versions {
            if !self.source_stage_inputs_match(stage)? {
                return Err(GardenError::Invalid(
                    "Source versions changed before index publication; retry reconciliation."
                        .into(),
                ));
            }
        }
        transaction.commit()?;
        self.sync_meaning(None);
        Ok(())
    }

    fn index_knowledge_header(
        &self,
        transaction: &rusqlite::Transaction<'_>,
        header: &KnowledgePageHeader,
    ) -> Result<()> {
        let reasoning = header.kind == "reasoning_event"
            || header
                .facts
                .iter()
                .any(|f| f.property == "message_intent" && f.value == "recorded_decision");
        if header.kind == "event" || reasoning {
            let mut entry = self.event_timeline_entry(header);
            if entry
                .support
                .as_ref()
                .is_some_and(|support| self.open_source(&support.source_id).is_err())
            {
                entry.support = None;
            }
            let meaning = if reasoning {
                "reasoning_event"
            } else {
                "source_event"
            };
            transaction.execute("INSERT INTO timeline_entries(entry_id,date_meaning,date_start,date_end,entry) VALUES (?1,?2,?3,?4,?5)",params![entry.entry_id,meaning,entry.date_start,entry.date_end,serde_json::to_string(&entry)?])?;
        }
        transaction.execute(
            "INSERT OR REPLACE INTO knowledge_pages(page_id, title, kind) VALUES (?1, ?2, ?3)",
            params![header.page_id, header.title, header.kind],
        )?;
        for relationship in &header.relationships {
            let mut relationship = relationship.clone();
            if relationship.supports.is_empty() {
                relationship.supports.push(SupportRecord {
                    source_id: header.source_id.clone(),
                    source_version_id: "legacy".into(),
                    value: relationship.kind.clone(),
                    qualifier: relationship.qualifier.clone(),
                    origin: relationship.origin.clone(),
                    evidence: relationship.evidence.clone(),
                });
            }
            relationship.supports.sort_by(|left, right| {
                (
                    &left.source_id,
                    &left.source_version_id,
                    &left.value,
                    left.evidence.byte_start,
                    left.evidence.byte_end,
                )
                    .cmp(&(
                        &right.source_id,
                        &right.source_version_id,
                        &right.value,
                        right.evidence.byte_start,
                        right.evidence.byte_end,
                    ))
            });
            let serialized = serde_json::to_string(&relationship)?;
            transaction.execute(
                        "INSERT INTO relationship_edges(relationship_id, from_page_id, to_page_id, relationship_json) VALUES (?1, ?2, ?3, ?4)
                         ON CONFLICT(relationship_id) DO UPDATE SET relationship_json=MIN(relationship_edges.relationship_json, excluded.relationship_json)",
                        params![relationship.relationship_id, relationship.from_page_id, relationship.to_page_id, serialized],
                    )?;
        }
        Ok(())
    }

    // Only an unshared, single-version text source can use this path.
    // A lease changes status but leaves embedding inputs unchanged. A first
    // publication also adds pages, tags, dates and relationship evidence.
    fn index_first_text_projection(&mut self, info: &SourceInfo, publishing: bool) -> Result<bool> {
        if !is_text_format(&info.format)
            || info.extraction != ExtractionState::TextPreserved
            || info.versions_seen.len() != 1
            || (!publishing && !info.knowledge_pages.is_empty())
            || self.migration_import
        {
            return Ok(false);
        }
        let transaction = self.index.unchecked_transaction()?;
        let exists: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM sources WHERE source_id=?1 AND summary=?2)
             AND EXISTS(SELECT 1 FROM query_page_metadata WHERE page_id=?3 AND source_id=?1)
             AND NOT EXISTS(SELECT 1 FROM collection_source_pages WHERE source_id=?1)",
            params![info.source_id, summary_json(info)?, info.page_id],
            |row| row.get(0),
        )?;
        if !exists {
            return Ok(false);
        }
        let mut first_new_row = None;
        if !publishing {
            let status = processing_status(info);
            let changed = transaction.execute(
                "UPDATE page_search SET processing_status=?1
                 WHERE rowid=(SELECT fts_rowid FROM search_rowids WHERE page_id=?2)
                 AND page_id=?2 AND source_id=?3 AND processing_status=?4",
                params![
                    status,
                    info.page_id,
                    info.source_id,
                    if status == "processing" {
                        "pending"
                    } else {
                        "processing"
                    }
                ],
            )?;
            if changed != 1 {
                return Ok(false);
            }
            transaction.execute(
                "UPDATE query_page_metadata SET processing_status=?1 WHERE page_id=?2",
                params![status, info.page_id],
            )?;
        } else {
            transaction.execute_batch("CREATE TEMP TABLE rebuild_page_paths(page_id TEXT PRIMARY KEY, path TEXT NOT NULL);")?;
            for page in &info.knowledge_pages {
                let path = self.root.join("pages").join(format!("{}.md", page.page_id));
                let Some(text) = path.to_str() else {
                    return Ok(false);
                };
                if transaction.query_row(
                    "SELECT EXISTS(SELECT 1 FROM knowledge_pages WHERE page_id=?1)",
                    [&page.page_id],
                    |row| row.get::<_, bool>(0),
                )? {
                    return Ok(false);
                }
                let header = read_knowledge_header(&path)?;
                if header.page_id != page.page_id || header.source_id != info.source_id {
                    return Ok(false);
                }
                transaction.execute(
                    "INSERT INTO rebuild_page_paths VALUES(?1,?2)",
                    params![page.page_id, text],
                )?;
                self.index_knowledge_header(&transaction, &header)?;
            }
            let documents = self.search_documents_for_source(info, &transaction, false)?;
            if documents.len() != info.knowledge_pages.len() + 1 {
                return Ok(false);
            }
            transaction.execute_batch("DROP TABLE rebuild_page_paths;")?;
            if transaction.execute(
                "DELETE FROM page_search WHERE rowid=(SELECT fts_rowid FROM search_rowids WHERE page_id=?1)
                 AND page_id=?1 AND source_id=?2",
                params![info.page_id,info.source_id],
            )? != 1 {
                return Ok(false);
            }
            collection::index_source(&transaction, info)?;
            first_new_row = write_search_documents(&transaction, &documents)?;
        }
        self.refresh_revisions(&transaction)?;
        transaction.commit()?;
        if publishing {
            self.sync_meaning(first_new_row);
        }
        Ok(true)
    }

    fn refresh_revisions(&self, transaction: &rusqlite::Transaction<'_>) -> Result<()> {
        let graph_revision = {
            let mut digest = Sha256::new();
            {
                let mut statement = transaction
                    .prepare("SELECT page_id, title, kind FROM knowledge_pages ORDER BY page_id")?;
                let rows = statement.query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                })?;
                for row in rows {
                    let (id, title, kind) = row?;
                    for value in [&id, &title, &kind] {
                        digest.update((value.len() as u64).to_be_bytes());
                        digest.update(value.as_bytes());
                    }
                }
            }
            {
                let mut metadata = transaction.prepare("SELECT page_id,source_id,page_type,title,kind,event_date,format,processing_status FROM query_page_metadata ORDER BY page_id")?;
                let rows = metadata.query_map([], |row| {
                    (0..8)
                        .map(|column| row.get::<_, Option<String>>(column))
                        .collect::<rusqlite::Result<Vec<_>>>()
                })?;
                for row in rows {
                    for value in row? {
                        if let Some(value) = value {
                            digest.update([1]);
                            digest.update((value.len() as u64).to_be_bytes());
                            digest.update(value.as_bytes());
                        } else {
                            digest.update([0]);
                        }
                    }
                }
            }
            let mut statement = transaction.prepare(
                "SELECT relationship_id, relationship_json FROM relationship_edges ORDER BY relationship_id",
            )?;
            let rows = statement.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            for row in rows {
                let (id, relationship) = row?;
                digest.update((id.len() as u64).to_be_bytes());
                digest.update(id.as_bytes());
                digest.update((relationship.len() as u64).to_be_bytes());
                digest.update(relationship.as_bytes());
            }
            // Relationship support metadata is also part of the path projection:
            // support_order selects the displayed evidence by source date,
            // revision, and arrival, while path_support_asset resolves the
            // retained original and reports whether its version is current.
            // Bind those exact inputs so a promoted source version cannot leave
            // an old path-detail token looking current when its edge JSON is
            // unchanged (for example, an aligned Office refresh).
            transaction.execute_batch("CREATE TEMP TABLE rebuild_support_keys(source_id TEXT NOT NULL, version_id TEXT NOT NULL, PRIMARY KEY(source_id,version_id)) WITHOUT ROWID;")?;
            {
                let mut statement = transaction.prepare(
                    "SELECT relationship_json FROM relationship_edges ORDER BY relationship_id",
                )?;
                let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
                for row in rows {
                    let relationship: RelationshipRecord = serde_json::from_str(&row?)?;
                    for support in relationship.supports {
                        transaction.execute("INSERT OR IGNORE INTO rebuild_support_keys(source_id,version_id) VALUES (?1,?2)", params![support.source_id,support.source_version_id])?;
                    }
                }
            }
            let mut statement = transaction.prepare(
                "SELECT source_id,version_id FROM rebuild_support_keys ORDER BY source_id,version_id",
            )?;
            let support_keys = statement.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            for pair in support_keys {
                let (source_id, source_version_id) = pair?;
                for value in [&source_id, &source_version_id] {
                    digest.update((value.len() as u64).to_be_bytes());
                    digest.update(value.as_bytes());
                }
                let Some(source_digest) = source_id.strip_prefix("source-") else {
                    digest.update([0]);
                    continue;
                };
                if source_digest.len() != 64
                    || !source_digest
                        .bytes()
                        .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
                {
                    return Err(GardenError::Invalid("Invalid source identity.".into()));
                }
                let path = self
                    .root
                    .join("sources")
                    .join(source_digest)
                    .join("index.md");
                if !path.is_file() {
                    digest.update([0]);
                    continue;
                }
                let Ok(page) = self.open_source(&source_id) else {
                    digest.update([0]);
                    continue;
                };
                let info = page.info;
                if let Some(version) = info
                    .versions_seen
                    .iter()
                    .find(|version| version.source_version_id == source_version_id)
                {
                    digest.update([1]);
                    digest.update([u8::from(version.source_date.is_some())]);
                    for value in [
                        version.source_date.as_deref().unwrap_or(""),
                        version.received_at.as_str(),
                        version.asset.as_str(),
                    ] {
                        digest.update((value.len() as u64).to_be_bytes());
                        digest.update(value.as_bytes());
                    }
                    match version.source_revision {
                        Some(revision) => {
                            digest.update([1]);
                            digest.update(revision.to_be_bytes());
                        }
                        None => digest.update([0]),
                    }
                    digest.update([u8::from(
                        info.current_version_id.as_deref() == Some(source_version_id.as_str()),
                    )]);
                } else if source_version_id == "legacy" || source_version_id == info.sha256 {
                    digest.update([2]);
                    for value in [&info.sha256, &info.asset] {
                        digest.update((value.len() as u64).to_be_bytes());
                        digest.update(value.as_bytes());
                    }
                } else {
                    digest.update([3]);
                }
            }
            hex::encode(digest.finalize())
        };
        collection::index_revision(transaction, &graph_revision)?;
        transaction.execute(
            "INSERT INTO relationship_graph_meta(singleton, revision) VALUES (1, ?1) ON CONFLICT(singleton) DO UPDATE SET revision=excluded.revision",
            [graph_revision],
        )?;
        transaction.execute_batch("DROP TABLE rebuild_support_keys;")?;
        Ok(())
    }

    fn sync_meaning(&mut self, first_new_row: Option<i64>) {
        self.sync_prepared(first_new_row, None)
    }

    pub(crate) fn finish_watch_embedding(&mut self, prepared: PreparedEmbedding) {
        self.sync_prepared(Some(prepared.first_row), Some(prepared));
    }

    fn sync_prepared(&mut self, first_new_row: Option<i64>, prepared: Option<PreparedEmbedding>) {
        if let Some(meaning) = self.meaning_search.as_mut() {
            match meaning.sync_from(&self.index, first_new_row, prepared) {
                Ok(()) => self.meaning_search_status = "ready".into(),
                Err(error) => self.meaning_search_status = format!("incomplete_index: {error}"),
            }
        }
    }

    // A fresh text bundle has no existing tags, pages or relationships to
    // retract. Publish just its own rows, preserving the same revision hashes
    // as cold rebuild. Any prior source or staged extraction uses reconciliation.
    fn index_fresh_source(&mut self, info: &SourceInfo) -> Result<()> {
        let transaction = self.index.unchecked_transaction()?;
        transaction.execute(
            "INSERT INTO sources(source_id,summary) VALUES(?1,?2)",
            params![info.source_id, summary_json(info)?],
        )?;
        for acquisition in &info.acquisitions {
            index_acquisition_record(&transaction, acquisition, &info.source_id)?;
        }
        for version in &info.versions_seen {
            transaction.execute(
                "INSERT INTO source_versions(source_id,source_version_id,format) VALUES (?1,?2,?3)",
                params![info.source_id, version.source_version_id, version.format],
            )?;
        }
        index_collection_activity(&transaction, info)?;
        let documents = self.search_documents_for_source(info, &transaction, false)?;
        let first_new_row = write_search_documents(&transaction, &documents)?;
        self.refresh_revisions(&transaction)?;
        transaction.commit()?;
        if let (WatchEmbedding::Capture, Some(engine), Some(row), [document]) = (
            &self.watch_embedding,
            self.meaning_search.as_ref(),
            first_new_row,
            documents.as_slice(),
        ) {
            let body = format!(
                "{}\n{}\n{}",
                document.title, document.kind, document.content
            );
            self.watch_embedding = WatchEmbedding::Pending(engine.prepare(row, body));
            self.meaning_search_status = "indexing".into();
        } else {
            self.sync_meaning(first_new_row);
        }
        Ok(())
    }

    fn index_page(&mut self, _info: &SourceInfo) -> Result<()> {
        self.rebuild_index()
    }

    fn recover_pending_publications(&mut self) -> Result<()> {
        if let Some(entry) = fs::read_dir(self.root.join(".staging/transactions"))?.next() {
            entry?;
            // Cached directory iterators may refer to receipts removed by the
            // recovered transaction. Reopen them from their durable checkpoints.
            self.watch_readers.clear();
            self.rebuild_index()?;
        }
        Ok(())
    }

    fn source_for_origin(&self, path: impl AsRef<Path>) -> Result<Option<String>> {
        let path = repository_path_text(&normalized_origin(path.as_ref()));
        let ambiguous: bool = self.index.query_row(
            "SELECT EXISTS(SELECT 1 FROM ambiguous_source_origins WHERE path=?1)",
            [&path],
            |row| row.get(0),
        )?;
        if ambiguous {
            return Err(ambiguous_repository_origin_error());
        }
        Ok(self
            .index
            .query_row(
                "SELECT source_id FROM source_origins WHERE path=?1",
                [path],
                |row| row.get(0),
            )
            .optional()?)
    }

    fn source_for_version(&self, version_id: &str, format: &str) -> Result<Option<String>> {
        Ok(self
            .index
            .query_row(
                "SELECT source_id FROM source_versions WHERE source_version_id=?1 AND format=?2 ORDER BY source_id LIMIT 1",
                params![version_id, format],
                |row| row.get(0),
            )
            .optional()?)
    }

    fn index_acquisition(&self, acquisition: &Acquisition, source_id: &str) -> Result<()> {
        index_acquisition_record(&self.index, acquisition, source_id)?;
        let page = self.open_source(source_id)?;
        index_collection_activity(&self.index, &page.info)
    }

    fn index_version(&self, source_id: &str, version_id: &str, format: &str) -> Result<()> {
        self.index.execute(
            "INSERT OR REPLACE INTO source_versions(source_id, source_version_id, format) VALUES (?1, ?2, ?3)",
            params![source_id, version_id, format],
        )?;
        Ok(())
    }

    fn version_original_path(&self, source_id: &str, version: &SourceVersion) -> Result<PathBuf> {
        Ok(self
            .source_dir(source_id)?
            .join("versions")
            .join(&version.source_version_id)
            .join(&version.asset))
    }

    fn search_documents_for_source(
        &self,
        info: &SourceInfo,
        lookup: &Connection,
        has_non_utf8_paths: bool,
    ) -> Result<Vec<SearchDocument>> {
        // A damaged acquisition or unavailable original must still leave the
        // durable page searchable. Only a validated source can supply bytes.
        let (source_page, original) = match self.open_source(&info.source_id) {
            Ok(page) => {
                let original = self.original_path_for_page(&page).ok();
                (page, original)
            }
            Err(_) => (read_page(&self.page_path(&info.source_id)?)?, None),
        };
        let mut knowledge = Vec::new();
        let status = if original.is_none() {
            "source_unavailable".into()
        } else {
            processing_status(&source_page.info)
        };
        for summary in &source_page.info.knowledge_pages {
            let indexed_path: Option<String> = lookup
                .query_row(
                    "SELECT path FROM rebuild_page_paths WHERE page_id=?1",
                    [&summary.page_id],
                    |row| row.get(0),
                )
                .optional()?;
            let path = if let Some(path) = indexed_path {
                PathBuf::from(path)
            } else if has_non_utf8_paths {
                let Ok(path) = self.knowledge_path(&summary.page_id) else {
                    continue;
                };
                path
            } else {
                // Damaged and duplicate pages remain unavailable by identity.
                continue;
            };
            let markdown = match read_bounded_text(&path, MAX_PAGE_BYTES) {
                Ok(markdown) => markdown,
                Err(_) => continue,
            };
            let header = match parse_knowledge_header(&markdown) {
                Ok(header) => header,
                Err(_) => continue,
            };
            // A reconciled page is linked from every source that supports it.
            // Index the canonical page once, under its stable owning source,
            // while its Markdown already contains the current support set.
            if header.page_id != summary.page_id || header.source_id != source_page.info.source_id {
                continue;
            }
            let body = knowledge_search_content(&header);
            knowledge.push((summary.clone(), header, body));
        }
        let source_event_date = knowledge
            .iter()
            .filter(|(_, header, _)| header.kind.eq_ignore_ascii_case("event"))
            .find_map(|(_, header, _)| event_date_from_facts(&header.facts));
        let mut documents = Vec::new();
        let current_version_is_unavailable = source_page
            .info
            .current_version_id
            .as_deref()
            .and_then(|version_id| {
                source_page
                    .info
                    .versions_seen
                    .iter()
                    .find(|version| version.source_version_id == version_id)
            })
            .is_some_and(|version| version.state == "superseded" || version.state == "failed");
        let source_text = if current_version_is_unavailable {
            String::new()
        } else if source_page.info.extraction == ExtractionState::TextPreserved {
            original
                .and_then(|path| {
                    self.verified_original_bytes(&path, &source_page.info.sha256)
                        .ok()
                })
                .and_then(|bytes| String::from_utf8(bytes).ok())
                .unwrap_or_default()
        } else {
            source_page.body.clone()
        };
        documents.push(SearchDocument {
            page_id: source_page.info.page_id.clone(),
            source_id: source_page.info.source_id.clone(),
            page_type: "source".into(),
            title: source_page.info.title.clone(),
            kind: "source".into(),
            content: source_text,
            format: source_page.info.format.clone(),
            extraction: source_page.info.extraction,
            processing_status: status.clone(),
            event_date: source_event_date,
            tags: Vec::new(),
            doc_kind: "page".into(),
            match_location: None,
        });
        for (summary, header, body) in knowledge {
            let tags = header
                .tags
                .iter()
                .filter(|tag| !tag.supports.is_empty())
                .cloned()
                .collect::<Vec<_>>();
            let event_date = event_date_from_facts(&header.facts);
            documents.push(SearchDocument {
                page_id: summary.page_id.clone(),
                source_id: header.source_id.clone(),
                page_type: "knowledge".into(),
                title: header.title.clone(),
                kind: header.kind.clone(),
                content: body.clone(),
                format: source_page.info.format.clone(),
                extraction: source_page.info.extraction,
                processing_status: if status == "source_unavailable" {
                    status.clone()
                } else if matches!(
                    source_page.info.extraction,
                    ExtractionState::TextPreserved
                        | ExtractionState::StructuredText
                        | ExtractionState::PartialText
                ) {
                    source_page.info.semantic_state.clone()
                } else {
                    "unavailable".into()
                },
                event_date: event_date.clone(),
                tags: tags.clone(),
                doc_kind: "page".into(),
                match_location: None,
            });
        }
        Ok(documents)
    }

    fn source_dir(&self, source_id: &str) -> Result<PathBuf> {
        let digest = source_id.strip_prefix("source-").unwrap_or("");
        if digest.len() != 64
            || !digest
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        {
            return Err(GardenError::Invalid("Invalid source identity.".into()));
        }
        Ok(self.root.join("sources").join(digest))
    }
}

fn index_collection_activity(index: &Connection, info: &SourceInfo) -> Result<()> {
    for acquisition in &info.acquisitions {
        let instant = acquisition
            .received_at
            .parse::<i64>()
            .ok()
            .and_then(chrono::DateTime::from_timestamp_millis);
        let timestamp = instant.map(|at| at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
        let entry = crate::timeline::TimelineEntry {
                    entry_id: format!("acquired:{}:{}",info.source_id,hex::encode(Sha256::digest(serde_json::to_vec(acquisition)?))), page_id:info.page_id.clone(), source_id:info.source_id.clone(),
                    title:format!("Acquired {}",info.title),kind:"acquired".into(), date_label:timestamp.clone().unwrap_or_else(||"Unknown acquisition time".into()),date_start:timestamp.clone(),date_end:timestamp.clone(),precision:if timestamp.is_some(){"millisecond"}else{"unknown"}.into(),date_status:if timestamp.is_some(){"known"}else{"unknown"}.into(),qualifier:Some(format!("Collection acquisition from {}; this is not the source-described event date. No historical processing timestamp is inferred.",acquisition.path)),support:None,
                };
        index.execute("INSERT OR REPLACE INTO timeline_entries(entry_id,date_meaning,date_start,date_end,entry) VALUES (?1,'collection_activity',?2,?3,?4)",params![entry.entry_id,entry.date_start,entry.date_end,serde_json::to_string(&entry)?])?;
    }
    Ok(())
}

fn summary_json(info: &SourceInfo) -> Result<String> {
    serde_json::to_string(&SourceSummary {
        source_id: info.source_id.clone(),
        page_id: info.page_id.clone(),
        title: info.title.clone(),
        extraction: info.extraction,
    })
    .map_err(|e| GardenError::Invalid(e.to_string()))
}

impl Application {
    fn event_timeline_entry(&self, header: &KnowledgePageHeader) -> crate::timeline::TimelineEntry {
        let date_facts = header
            .facts
            .iter()
            .filter(|fact| {
                ["event_date", "occurred_on", "date", "message_date"]
                    .iter()
                    .any(|property| fact.property.eq_ignore_ascii_case(property))
            })
            .collect::<Vec<_>>();
        let date = crate::timeline::qualify_dates(
            &date_facts
                .iter()
                .map(|fact| fact.value.as_str())
                .collect::<Vec<_>>(),
        );
        let date_fact = date_facts.first().copied();
        let support = date_fact.and_then(|fact| self.latest_support(&fact.supports).ok().flatten());
        crate::timeline::TimelineEntry {
            entry_id: format!("event:{}", header.page_id),
            page_id: header.page_id.clone(),
            source_id: header.source_id.clone(),
            title: header.title.clone(),
            kind: header.kind.clone(),
            date_label: date.label,
            date_start: date.start,
            date_end: date.end,
            precision: date.precision,
            date_status: date.status,
            qualifier: date_fact.and_then(|fact| fact.qualifier.clone()),
            support: Some(search_location(
                &date_fact
                    .map(|fact| fact.fact_id.clone())
                    .unwrap_or_else(|| header.page_id.clone()),
                support
                    .map(|s| s.source_id.as_str())
                    .unwrap_or(&header.source_id),
                support.map(|s| s.source_version_id.as_str()),
                support.map(|s| &s.evidence).unwrap_or_else(|| {
                    date_fact
                        .map(|fact| &fact.evidence)
                        .unwrap_or(&header.evidence)
                }),
            )),
        }
    }
}

// Repository acquisition paths are escaped display values. Decode those only,
// then use the same physical origin and injective index key as ordinary imports.
// In particular, a literal %25 in a picker/watch path must never be decoded.
fn ambiguous_repository_origin(acquisition: &Acquisition) -> bool {
    acquisition.method == AcquisitionMethod::Repository
        && acquisition.path_encoding.is_none()
        && acquisition.path.as_bytes().windows(3).any(|part| {
            part[0] == b'%' && part[1].is_ascii_hexdigit() && part[2].is_ascii_hexdigit()
        })
}

fn ambiguous_repository_origin_error() -> GardenError {
    GardenError::Invalid("An older repository path has ambiguous encoding. Its originals are retained; automatic updates and removal are paused until the acquisition encoding is explicitly resolved.".into())
}

fn decoded_repository_path(path: &str) -> Result<PathBuf> {
    let bytes = percent_encoding::percent_decode_str(path).collect::<Vec<_>>();
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        Ok(PathBuf::from(std::ffi::OsString::from_vec(bytes)))
    }
    #[cfg(not(unix))]
    {
        Ok(PathBuf::from(String::from_utf8(bytes).map_err(|_| {
            GardenError::Invalid("The repository origin is not valid on this platform.".into())
        })?))
    }
}

fn acquisition_origin(acquisition: &Acquisition) -> Result<PathBuf> {
    if ambiguous_repository_origin(acquisition) {
        return Err(ambiguous_repository_origin_error());
    }
    let path = if acquisition.method == AcquisitionMethod::Repository
        && acquisition.path_encoding == Some(AcquisitionPathEncoding::PercentEncoded)
    {
        decoded_repository_path(&acquisition.path)?
    } else {
        PathBuf::from(&acquisition.path)
    };
    Ok(normalized_origin(&path))
}

fn index_acquisition_record(
    index: &Connection,
    acquisition: &Acquisition,
    source_id: &str,
) -> Result<()> {
    if ambiguous_repository_origin(acquisition) {
        // Both interpretations are quarantined, never aliases to a guessed source.
        // This derived table is rebuilt on open, independent of insertion order.
        for path in [
            PathBuf::from(&acquisition.path),
            decoded_repository_path(&acquisition.path)?,
        ] {
            index.execute(
                "INSERT OR IGNORE INTO ambiguous_source_origins(path) VALUES (?1)",
                [repository_path_text(&normalized_origin(&path))],
            )?;
        }
    } else {
        index.execute(
            "INSERT OR REPLACE INTO source_origins(path, source_id) VALUES (?1, ?2)",
            params![
                repository_path_text(&acquisition_origin(acquisition)?),
                source_id
            ],
        )?;
    }
    Ok(())
}

fn normalized_origin(path: &Path) -> PathBuf {
    let mut ancestor = path;
    let mut missing = Vec::new();
    loop {
        if let Ok(mut canonical) = fs::canonicalize(ancestor) {
            for name in missing.into_iter().rev() {
                canonical.push(name);
            }
            return canonical;
        }
        match (ancestor.parent(), ancestor.file_name()) {
            (Some(parent), Some(name)) => {
                missing.push(name);
                ancestor = parent;
            }
            _ => return path.to_owned(),
        }
    }
}

fn classify_source(
    format: &str,
    count: u64,
    text_bytes: Vec<u8>,
) -> (ExtractionState, &'static str, String) {
    if !is_text_format(format) {
        return (
            ExtractionState::Unsupported,
            "This format is not supported by the text importer. The original is retained.",
            String::new(),
        );
    }
    if count > MAX_TEXT_BYTES as u64 {
        return (
            if count <= MAX_RECONCILIATION_BYTES {
                ExtractionState::PartialText
            } else {
                ExtractionState::TooLarge
            },
            if count <= MAX_RECONCILIATION_BYTES {
                "The complete original is retained. Resumable UTF-8 semantic processing is queued; the readable preview is limited to 2 MiB."
            } else {
                "Text exceeds the 32 MiB reconciliation limit. The complete original is retained; semantic coverage is incomplete."
            },
            String::new(),
        );
    }
    match String::from_utf8(text_bytes) {
        Err(_) => (
            ExtractionState::InvalidUtf8,
            "The source is not valid UTF-8. The original is retained without lossy decoding.",
            String::new(),
        ),
        Ok(text)
            if text
                .chars()
                .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t')) =>
        {
            (
                ExtractionState::Unsupported,
                "The source contains binary control characters. The original is retained.",
                String::new(),
            )
        }
        Ok(text) if text.trim_start_matches('\u{feff}').trim().is_empty() => (
            ExtractionState::Empty,
            "The source contains no extractable text. The original is retained.",
            String::new(),
        ),
        Ok(text) => (
            ExtractionState::TextPreserved,
            "Source text preserved. Semantic fact extraction has not run.",
            text.trim_start_matches('\u{feff}').to_owned(),
        ),
    }
}

fn is_text_format(format: &str) -> bool {
    matches!(
        format,
        "" | "txt"
            | "text"
            | "md"
            | "markdown"
            | "rs"
            | "toml"
            | "json"
            | "yaml"
            | "yml"
            | "html"
            | "css"
            | "js"
            | "mjs"
            | "cjs"
            | "ts"
            | "tsx"
            | "jsx"
            | "py"
            | "sh"
            | "sql"
            | "xml"
            | "csv"
            | "ini"
            | "cfg"
            | "go"
            | "java"
            | "kt"
            | "swift"
            | "c"
            | "h"
            | "cpp"
            | "hpp"
            | "cs"
            | "rb"
            | "php"
            | "vue"
            | "svelte"
            | "mdx"
    )
}

fn check_omission_evidence(
    previous: &[FactRecord],
    incoming: &[FactRecord],
    removed_sources: &HashSet<String>,
    text: &str,
) -> Result<()> {
    for fact in previous {
        if incoming.iter().any(|next| next.fact_id == fact.fact_id) {
            continue;
        }
        if fact.supports.iter().any(|support| {
            removed_sources.contains(&support.source_id)
                && !support.evidence.quote.trim().is_empty()
                && text.contains(&support.evidence.quote)
        }) {
            return Err(GardenError::Invalid(format!(
                "Replacement extraction omitted `{}` although its prior supporting quote remains present. Keep the last successful version and retry scoped extraction.",
                fact.property
            )));
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn source_version(
    digest: &str,
    bytes: u64,
    original_name: &str,
    asset: &str,
    format: &str,
    received_at: &str,
    state: &str,
    owner: Option<&AcquisitionOwner>,
) -> SourceVersion {
    SourceVersion {
        source_version_id: digest.to_owned(),
        acquisition_owners: owner.cloned().into_iter().collect(),
        withdrawn: false,
        sha256: digest.to_owned(),
        bytes,
        original_name: original_name.to_owned(),
        asset: asset.to_owned(),
        format: format.to_owned(),
        received_at: received_at.to_owned(),
        source_date: None,
        source_revision: None,
        order_basis: "awaiting_provider_judgment".into(),
        update_role: "unknown".into(),
        update_evidence: None,
        update_confidence: None,
        source_date_evidence: None,
        source_date_confidence: None,
        source_revision_evidence: None,
        source_revision_confidence: None,
        state: state.to_owned(),
        extraction_attempts: 1,
        semantic_integrity_failures: 0,
        semantic_policy_revision: 0,
        retryable_provider_failures: 0,
        availability_attempts: 0,
        provider_availability: None,
        processing_interruptions: 0,
        coverage: if state == "complete" {
            "complete"
        } else if state == "unavailable" {
            "incomplete"
        } else {
            "pending"
        }
        .into(),
    }
}

fn compare_source_order(
    current: &SourceVersion,
    incoming: &SourceVersion,
) -> Option<std::cmp::Ordering> {
    if let (Some(current_date), Some(incoming_date)) = (&current.source_date, &incoming.source_date)
    {
        let by_date = incoming_date.cmp(current_date);
        if by_date != std::cmp::Ordering::Equal {
            return Some(by_date);
        }
        if let (Some(current_revision), Some(incoming_revision)) =
            (current.source_revision, incoming.source_revision)
        {
            return Some(incoming_revision.cmp(&current_revision));
        }
        return None;
    }
    if let (Some(current_revision), Some(incoming_revision)) =
        (current.source_revision, incoming.source_revision)
    {
        return Some(incoming_revision.cmp(&current_revision));
    }
    None
}

fn normalized_visit_count(value: &str) -> Option<u64> {
    let trimmed = value.trim();
    let digits = trimmed
        .strip_suffix(" visits")
        .or_else(|| trimmed.strip_suffix(" visit"))
        .unwrap_or(trimmed)
        .trim();
    (!digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| digits.parse().ok())
        .flatten()
}

fn write_search_documents(
    transaction: &rusqlite::Transaction<'_>,
    documents: &[SearchDocument],
) -> Result<Option<i64>> {
    let mut first_row = None;
    for document in documents {
        transaction.execute(
            "INSERT OR REPLACE INTO query_page_metadata(page_id,source_id,page_type,title,kind,event_date,format,processing_status) VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
            params![document.page_id,document.source_id,document.page_type,document.title,document.kind,document.event_date,document.format,document.processing_status],
        )?;
        let tags_for_fts = document
            .tags
            .iter()
            .map(|tag| tag.normalized.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        let location = document
            .match_location
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(|error| GardenError::Invalid(error.to_string()))?;
        transaction.execute(
            "INSERT INTO page_search
             (page_id, source_id, page_type, title, kind, content, tags, format,
              extraction, processing_status, event_date, doc_kind, match_location)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            params![
                document.page_id,
                document.source_id,
                document.page_type,
                document.title,
                document.kind,
                document.content,
                tags_for_fts,
                document.format,
                extraction_string(document.extraction),
                document.processing_status,
                document.event_date,
                document.doc_kind,
                location,
            ],
        )?;
        // FTS5 assigns increasing rowids during this single-writer insertion.
        // Capture the first one before any tag writes change last_insert_rowid.
        let row_id = transaction.last_insert_rowid();
        first_row.get_or_insert(row_id);
        transaction.execute(
            "INSERT OR REPLACE INTO search_rowids(page_id,fts_rowid) VALUES (?1,?2)",
            params![document.page_id, row_id],
        )?;
        for tag in &document.tags {
            for support in &tag.supports {
                let support_json = serde_json::to_string(support)
                    .map_err(|error| GardenError::Invalid(error.to_string()))?;
                transaction.execute(
                    "INSERT OR IGNORE INTO page_tags
                     (page_id, normalized, label, source_id, source_version_id, support_json)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![
                        document.page_id,
                        tag.normalized,
                        tag.label,
                        support.source_id,
                        support.source_version_id,
                        support_json,
                    ],
                )?;
            }
        }
    }
    Ok(first_row)
}

fn extraction_string(value: ExtractionState) -> String {
    match value {
        ExtractionState::TextPreserved => "text_preserved",
        ExtractionState::Empty => "empty",
        ExtractionState::StructuredText => "structured_text",
        ExtractionState::PartialText => "partial_text",
        ExtractionState::InvalidContainer => "invalid_container",
        ExtractionState::Encrypted => "encrypted",
        ExtractionState::Unsupported => "unsupported",
        ExtractionState::InvalidUtf8 => "invalid_utf8",
        ExtractionState::TooLarge => "too_large",
    }
    .to_owned()
}

fn parse_extraction(value: &str) -> Result<ExtractionState> {
    match value {
        "text_preserved" => Ok(ExtractionState::TextPreserved),
        "empty" => Ok(ExtractionState::Empty),
        "structured_text" => Ok(ExtractionState::StructuredText),
        "partial_text" => Ok(ExtractionState::PartialText),
        "invalid_container" => Ok(ExtractionState::InvalidContainer),
        "encrypted" => Ok(ExtractionState::Encrypted),
        "unsupported" => Ok(ExtractionState::Unsupported),
        "invalid_utf8" => Ok(ExtractionState::InvalidUtf8),
        "too_large" => Ok(ExtractionState::TooLarge),
        _ => Err(GardenError::Invalid(
            "Search index has an unknown extraction state.".into(),
        )),
    }
}

fn processing_status(info: &SourceInfo) -> String {
    if info.current_version_id.is_some() {
        if let Some(status) = gaps::update_category(info) {
            return status.into();
        }
    }
    if matches!(info.extraction, ExtractionState::PartialText) && info.semantic_state == "complete"
    {
        return "extraction_incomplete".into();
    }
    if !matches!(
        info.extraction,
        ExtractionState::TextPreserved
            | ExtractionState::StructuredText
            | ExtractionState::PartialText
    ) {
        "unavailable".into()
    } else {
        info.semantic_state.clone()
    }
}

fn normalize_tag(label: &str) -> Result<String> {
    let display = label.trim().trim_start_matches('#').trim();
    if display.is_empty()
        || display.chars().count() > 80
        || display.chars().any(|character| {
            !(character.is_alphanumeric() || character.is_whitespace() || "_-".contains(character))
        })
    {
        return Err(GardenError::Invalid(
            "A tag must contain 1–80 letters, numbers, spaces, underscores, or hyphens.".into(),
        ));
    }
    Ok(display
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase())
}

fn validate_tag_label(label: &str) -> Result<()> {
    normalize_tag(label).map(|_| ())
}

fn fts_expression(query: &str) -> String {
    query
        .split(|character: char| !character.is_alphanumeric())
        .filter(|term| !term.is_empty())
        .map(|term| format!("\"{}\"*", term.replace('"', "")))
        .collect::<Vec<_>>()
        .join(" AND ")
}

fn knowledge_search_content(header: &KnowledgePageHeader) -> String {
    // Owner-save recovery snapshots (including obsolete generated values) are
    // preserved in Markdown but deliberately excluded from current-page search.
    let mut fields = vec![header.title.clone(), header.kind.clone()];
    for fact in &header.facts {
        // Search current fact values, not evidence quotations. A correction's
        // supporting sentence can repeat the rejected prior value ("15, not
        // 12"); indexing that quote would make 12 look current again.
        fields.extend([
            fact.property.clone(),
            fact.value.clone(),
            fact.qualifier.clone().unwrap_or_default(),
        ]);
    }
    for relationship in &header.relationships {
        fields.extend([
            relationship.kind.clone(),
            relationship.qualifier.clone().unwrap_or_default(),
            relationship.evidence.quote.clone(),
        ]);
    }
    for tag in &header.tags {
        if !tag.supports.is_empty() {
            fields.push(tag.label.clone());
        }
    }
    fields.join(" ")
}

fn knowledge_header_supported_by(header: &KnowledgePageHeader, source_id: &str) -> bool {
    header
        .facts
        .iter()
        .flat_map(|fact| fact.supports.iter())
        .chain(
            header
                .relationships
                .iter()
                .flat_map(|relationship| relationship.supports.iter()),
        )
        .any(|support| support.source_id == source_id)
        || header
            .tags
            .iter()
            .flat_map(|tag| tag.supports.iter())
            .any(|support| support.source_id == source_id)
}

fn validate_iso_date(value: &str) -> Result<String> {
    let date = value.trim();
    let bytes = date.as_bytes();
    let valid_shape = bytes.len() == 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes
            .iter()
            .enumerate()
            .all(|(index, byte)| index == 4 || index == 7 || byte.is_ascii_digit());
    if !valid_shape {
        return Err(GardenError::Invalid(
            "Date filters must use YYYY-MM-DD.".into(),
        ));
    }
    let month = date[5..7].parse::<u32>().unwrap_or(0);
    let day = date[8..10].parse::<u32>().unwrap_or(0);
    let year = date[0..4].parse::<u32>().unwrap_or(0);
    let leap = year != 0 && year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let max_day = match month {
        2 if leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        _ => 0,
    };
    if !(1..=12).contains(&month) || day == 0 || day > max_day || year == 0 {
        return Err(GardenError::Invalid(
            "Date filter is outside the calendar.".into(),
        ));
    }
    Ok(date.to_owned())
}

fn event_date_from_facts(facts: &[FactRecord]) -> Option<String> {
    facts
        .iter()
        .filter(|fact| {
            ["event_date", "occurred_on", "date", "message_date"]
                .iter()
                .any(|property| fact.property.eq_ignore_ascii_case(property))
        })
        .find_map(|fact| parse_date_value(&fact.value))
}

fn preserved_text_basis() -> String {
    "preserved_text".into()
}

fn evidence_offset_basis_name(basis: EvidenceOffsetBasis) -> &'static str {
    match basis {
        EvidenceOffsetBasis::PreservedText => "preserved_text",
        EvidenceOffsetBasis::ExtractedOfficeProjection => "extracted_office_projection",
        EvidenceOffsetBasis::ExtractedContainerProjection => "extracted_container_projection",
        EvidenceOffsetBasis::WebVisibleText => "web_visible_text",
        EvidenceOffsetBasis::AudioTranscript => "audio_transcript",
        EvidenceOffsetBasis::ExtractedImageProjection => "extracted_image_projection",
        EvidenceOffsetBasis::ExtractedPdfProjection => "extracted_pdf_projection",
        EvidenceOffsetBasis::ExtractedVideoProjection => "extracted_video_projection",
        EvidenceOffsetBasis::ExtractedConversationProjection => "extracted_conversation_projection",
    }
}

fn search_location(
    record_id: &str,
    source_id: &str,
    source_version_id: Option<&str>,
    evidence: &EvidenceLocation,
) -> SearchMatchLocation {
    SearchMatchLocation {
        record_id: record_id.to_owned(),
        source_id: source_id.to_owned(),
        source_version_id: source_version_id.map(str::to_owned),
        quote: evidence.quote.clone(),
        byte_start: evidence.byte_start,
        byte_end: evidence.byte_end,
        line_start: evidence.line_start,
        line_end: evidence.line_end,
        offset_basis: evidence_offset_basis_name(evidence.offset_basis).into(),
        source_location: evidence.source_location.clone(),
    }
}

fn contains_all_terms(text: &str, terms: &[String]) -> bool {
    let text = text.to_lowercase();
    terms.iter().all(|term| text.contains(term))
}

fn find_text_match(text: &str, terms: &[String]) -> Option<(usize, usize)> {
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        let content = line.trim_end_matches(['\r', '\n']);
        if contains_all_terms(content, terms) {
            return Some((offset, offset + content.len()));
        }
        offset += line.len();
    }
    None
}

fn read_acquisition_record(path: &Path) -> Result<Acquisition> {
    let record = String::from_utf8(trusted_pages::read_active_or_original(path, 64 * 1024)?)
        .map_err(|_| GardenError::Invalid("An acquisition record is unreadable.".into()))?;
    let header = record
        .strip_prefix("---\n")
        .and_then(|value| value.split_once("\n---\n"))
        .ok_or_else(|| GardenError::Invalid("An acquisition record is unreadable.".into()))?
        .0;
    Ok(serde_yaml_ng::from_str(header)?)
}

fn write_acquisition(destination: &Path, acquisition: &Acquisition) -> Result<()> {
    let contexts = destination.join("acquisitions");
    fs::create_dir_all(&contexts)?;
    // One requested URL can have several independently acquired redirect contexts.
    // Preserve each record instead of overwriting or colliding with its predecessor.
    let key = hex::encode(Sha256::digest(serde_json::to_vec(acquisition)?));
    let mut record = tempfile::NamedTempFile::new_in(&contexts)?;
    let bytes = format!(
        "---\n{}---\n\n# Source acquisition\n\n[Source page](../index.md)\n",
        serde_yaml_ng::to_string(acquisition)?
    )
    .into_bytes();
    record.write_all(&bytes)?;
    record.as_file().sync_all()?;
    if let Some(root) = destination.parent().and_then(Path::parent) {
        if trusted_pages::active(root)? {
            let target = contexts.join(format!("{key}.md"));
            let relative = target
                .strip_prefix(root)
                .map_err(|_| GardenError::Invalid("Acquisition escaped collection.".into()))?;
            trusted_pages::record(root, relative, &bytes)?;
        }
    }
    record
        .persist_noclobber(contexts.join(format!("{key}.md")))
        .map_err(|error| GardenError::Io(error.error))?;
    sync_directory(&contexts)
}

fn parse_date_value(value: &str) -> Option<String> {
    let value = value
        .trim()
        .trim_matches(|character: char| !(character.is_ascii_alphanumeric() || character == '-'));
    if value.len() == 10
        && value.as_bytes()[4] == b'-'
        && value.as_bytes()[7] == b'-'
        && value
            .bytes()
            .enumerate()
            .all(|(index, byte)| index == 4 || index == 7 || byte.is_ascii_digit())
    {
        return Some(value.to_owned());
    }
    let parts = value
        .trim_end_matches(',')
        .split(|character: char| character.is_whitespace() || character == ',')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>();
    if parts.len() < 3 {
        return None;
    }
    let month = match parts[0].to_lowercase().as_str() {
        "jan" | "january" => 1,
        "feb" | "february" => 2,
        "mar" | "march" => 3,
        "apr" | "april" => 4,
        "may" => 5,
        "jun" | "june" => 6,
        "jul" | "july" => 7,
        "aug" | "august" => 8,
        "sep" | "sept" | "september" => 9,
        "oct" | "october" => 10,
        "nov" | "november" => 11,
        "dec" | "december" => 12,
        _ => return None,
    };
    let day = parts[1].parse::<u32>().ok()?;
    let year = parts[2].parse::<u32>().ok()?;
    if !(1..=31).contains(&day) || !(1000..=9999).contains(&year) {
        return None;
    }
    Some(format!("{year:04}-{month:02}-{day:02}"))
}

fn event_date_from_evidence(evidence: &str) -> Option<String> {
    let pattern = regex::Regex::new(
        r"(?i)\b(?:[0-9]{4}-[0-9]{2}-[0-9]{2}|(?:January|February|March|April|May|June|July|August|September|October|November|December|Jan|Feb|Mar|Apr|Jun|Jul|Aug|Sep|Sept|Oct|Nov|Dec)\s+[0-9]{1,2},?\s+[0-9]{4})\b",
    )
    .ok()?;
    let mut dates = pattern.find_iter(evidence);
    let value = dates.next()?.as_str();
    dates
        .next()
        .is_none()
        .then(|| parse_date_value(value))
        .flatten()
}

fn event_date_for_label(source_text: &str, label: &str) -> Option<String> {
    let lower_text = source_text.to_lowercase();
    let lower_label = label.to_lowercase();
    let mut dates = HashSet::new();
    for (start, _) in lower_text.match_indices(&lower_label) {
        let after_label = start + lower_label.len();
        let tail = source_text.get(after_label..)?;
        let sentence = tail
            .split(|character: char| ".!?\n".contains(character))
            .next()
            .unwrap_or(tail);
        if let Some(date) = event_date_from_evidence(sentence) {
            dates.insert(date);
        }
    }
    (dates.len() == 1).then(|| dates.into_iter().next().unwrap())
}

fn read_bounded_text(path: &Path, max_bytes: u64) -> Result<String> {
    let bytes = trusted_pages::read_active_or_original(path, max_bytes)?;
    let text = String::from_utf8(bytes)
        .map_err(|_| GardenError::Invalid("A page is not valid UTF-8.".into()))?;
    if text.len() as u64 > max_bytes {
        return Err(GardenError::Invalid(
            "A knowledge page exceeds the search limit.".into(),
        ));
    }
    Ok(text)
}

struct UnavailableProvider;

impl SemanticProvider for UnavailableProvider {
    fn form_knowledge(
        &self,
        _source_text: &str,
    ) -> std::result::Result<KnowledgeDraft, ProviderError> {
        Err(ProviderError::recoverable(
            "Jev credentials are not available to this application process.".into(),
        ))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct EvidenceLocation {
    quote: String,
    byte_start: usize,
    byte_end: usize,
    line_start: usize,
    line_end: usize,
    origin: String,
    qualifier: Option<String>,
    #[serde(default)]
    offset_basis: EvidenceOffsetBasis,
    #[serde(default)]
    source_location: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
enum EvidenceOffsetBasis {
    #[default]
    PreservedText,
    ExtractedOfficeProjection,
    ExtractedContainerProjection,
    ExtractedConversationProjection,
    WebVisibleText,
    AudioTranscript,
    ExtractedImageProjection,
    ExtractedPdfProjection,
    ExtractedVideoProjection,
}

fn evidence_display_basis(
    basis: EvidenceOffsetBasis,
) -> (&'static str, &'static str, &'static str, &'static str) {
    match basis {
        EvidenceOffsetBasis::PreservedText => (
            "preserved source text",
            "source lines",
            "source bytes",
            "Original opens at the beginning; use the source lines and byte offsets to locate this passage.",
        ),
        EvidenceOffsetBasis::ExtractedOfficeProjection => (
            "extracted Office projection; offsets are not original package byte offsets",
            "extracted projection lines",
            "extracted projection bytes",
            "The retained original opens as a fallback; use the OOXML part and locator above to find this passage.",
        ),
        EvidenceOffsetBasis::ExtractedContainerProjection => (
            "extracted container projection; offsets are not original container byte offsets",
            "container projection lines", "container projection bytes",
            "The original opens as a fallback; use the message part or archive member locator to find the passage.",
        ),
        EvidenceOffsetBasis::ExtractedPdfProjection => (
            "extracted PDF projection; offsets are not original PDF byte offsets",
            "PDF projection lines", "PDF projection bytes",
            "The original opens at the beginning as a disclosed fallback; use the PDF page and PDF-point region above.",
        ),
        EvidenceOffsetBasis::ExtractedImageProjection => (
            "extracted image projection; offsets are not original image byte offsets",
            "image projection lines",
            "image projection bytes",
            "Open the image preview or retained original using normalized region coordinates; otherwise use the disclosed whole-image fallback.",
        ),
        EvidenceOffsetBasis::ExtractedConversationProjection => (
            "extracted conversation projection; offsets are not original export byte offsets",
            "message projection lines",
            "message projection bytes",
            "The original opens as a fallback; use the session, message and supplied order locator to find this assertion.",
        ),
        EvidenceOffsetBasis::WebVisibleText => (
            "extracted web visible-text projection; offsets are not downloaded HTML byte offsets",
            "visible-text projection lines",
            "visible-text projection bytes",
            "The retained original opens as a fallback; offsets refer to the stated web visible-text projection.",
        ),
        EvidenceOffsetBasis::ExtractedVideoProjection => (
            "extracted video frame projection; offsets are not original video byte offsets; frame text is unverified OCR, not an authenticated capture time",
            "video frame projection lines",
            "video frame projection bytes",
            "Open the on-demand frame preview or retained original at the stated frame time; otherwise the whole frame is the disclosed fallback.",
        ),
        EvidenceOffsetBasis::AudioTranscript => (
            "machine-generated audio transcript; offsets are transcript bytes, not audio bytes",
            "transcript lines",
            "transcript bytes",
            "The retained original opens at the beginning; use the timestamp locator to seek manually. The reader cannot guarantee precise seeking.",
        ),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SupportRecord {
    source_id: String,
    source_version_id: String,
    value: String,
    qualifier: Option<String>,
    origin: String,
    evidence: EvidenceLocation,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct FactRecord {
    fact_id: String,
    subject_page_id: String,
    property: String,
    #[serde(default)]
    record_key: Option<String>,
    value: String,
    qualifier: Option<String>,
    origin: String,
    evidence: EvidenceLocation,
    #[serde(default)]
    supports: Vec<SupportRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    manual_correction: Option<ManualFactCorrection>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ManualFactCorrection {
    value: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RelationshipRecord {
    relationship_id: String,
    from_page_id: String,
    to_page_id: String,
    kind: String,
    qualifier: Option<String>,
    origin: String,
    evidence: EvidenceLocation,
    #[serde(default)]
    supports: Vec<SupportRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TagSupport {
    source_id: String,
    source_version_id: String,
    value: String,
    qualifier: Option<String>,
    origin: String,
    evidence: EvidenceLocation,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TagRecord {
    normalized: String,
    label: String,
    supports: Vec<TagSupport>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct KnowledgePageHeader {
    schema: u32,
    page_id: String,
    source_id: String,
    title: String,
    kind: String,
    evidence: EvidenceLocation,
    #[serde(default)]
    facts: Vec<FactRecord>,
    #[serde(default)]
    relationships: Vec<RelationshipRecord>,
    #[serde(default)]
    tags: Vec<TagRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    owner_content: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    uninterpreted_owner_edits: Vec<String>,
    #[serde(flatten)]
    owner_metadata: std::collections::BTreeMap<String, serde_yaml_ng::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    external_edit_status: Option<String>,
}

struct SearchDocument {
    page_id: String,
    source_id: String,
    page_type: String,
    title: String,
    kind: String,
    content: String,
    format: String,
    extraction: ExtractionState,
    processing_status: String,
    event_date: Option<String>,
    tags: Vec<TagRecord>,
    doc_kind: String,
    match_location: Option<SearchMatchLocation>,
}

fn mark_web_projection_evidence(draft: &mut KnowledgeDraft) {
    fn mark(evidence: &mut EvidenceDraft) {
        evidence.offset_basis = Some("web_visible_text".into());
        evidence.source_location =
            Some("HTML visible-text projection; no stable DOM locator is available".into());
    }

    if let Some(update) = &mut draft.source_update {
        mark(&mut update.evidence);
        if let Some(evidence) = &mut update.source_date_evidence {
            mark(evidence);
        }
        if let Some(evidence) = &mut update.source_revision_evidence {
            mark(evidence);
        }
    }
    for entity in &mut draft.entities {
        mark(&mut entity.evidence);
    }
    for fact in &mut draft.facts {
        mark(&mut fact.evidence);
    }
    for relationship in &mut draft.relationships {
        mark(&mut relationship.evidence);
    }
    for tag in &mut draft.tags {
        mark(&mut tag.evidence);
    }
}

fn mark_repository_evidence(draft: &mut KnowledgeDraft, relative_path: &str) {
    fn mark(evidence: &mut EvidenceDraft, relative_path: &str) {
        evidence
            .source_location
            .get_or_insert_with(|| relative_path.to_owned());
    }

    if let Some(update) = &mut draft.source_update {
        mark(&mut update.evidence, relative_path);
        if let Some(evidence) = &mut update.source_date_evidence {
            mark(evidence, relative_path);
        }
        if let Some(evidence) = &mut update.source_revision_evidence {
            mark(evidence, relative_path);
        }
    }
    for entity in &mut draft.entities {
        mark(&mut entity.evidence, relative_path);
    }
    for fact in &mut draft.facts {
        mark(&mut fact.evidence, relative_path);
    }
    for relationship in &mut draft.relationships {
        mark(&mut relationship.evidence, relative_path);
    }
    for tag in &mut draft.tags {
        mark(&mut tag.evidence, relative_path);
    }
    for correction in &mut draft.correction_candidates {
        mark(&mut correction.evidence, relative_path);
    }
    for alignment in &mut draft.correction_alignments {
        mark(&mut alignment.candidate.evidence, relative_path);
    }
}

fn validate_evidence(source: &str, evidence: &EvidenceDraft) -> Result<EvidenceLocation> {
    if evidence.quote.trim().is_empty()
        || evidence.byte_start >= evidence.byte_end
        || evidence.byte_end > source.len()
        || !source.is_char_boundary(evidence.byte_start)
        || !source.is_char_boundary(evidence.byte_end)
        || source.get(evidence.byte_start..evidence.byte_end) != Some(evidence.quote.as_str())
    {
        return Err(GardenError::Invalid(
            "Semantic evidence does not match its exact source byte range.".into(),
        ));
    }
    let line_start = source[..evidence.byte_start]
        .bytes()
        .filter(|byte| *byte == b'\n')
        .count()
        + 1;
    let line_end_bound =
        if source.as_bytes().get(evidence.byte_end.saturating_sub(1)) == Some(&b'\n') {
            evidence.byte_end.saturating_sub(1)
        } else {
            evidence.byte_end
        };
    let line_end = source[..line_end_bound]
        .bytes()
        .filter(|byte| *byte == b'\n')
        .count()
        + 1;
    let line_start_byte = source[..evidence.byte_start]
        .rfind('\n')
        .map(|index| index + 1)
        .unwrap_or(0);
    let line_end_byte = source[evidence.byte_start..]
        .find('\n')
        .map(|index| evidence.byte_start + index)
        .unwrap_or(source.len());
    let evidence_line = &source[line_start_byte..line_end_byte];
    let inferred_location = evidence_line
        .strip_prefix('[')
        .and_then(|line| line.find(']').map(|end| line[..end].to_owned()));
    let container_location = inferred_location
        .as_deref()
        .is_some_and(|locator| locator.starts_with("EMAIL ") || locator.starts_with("ZIP "));
    if container_location && evidence.byte_end > line_end_byte {
        return Err(GardenError::Invalid(
            "Container evidence must stay within one located part line.".into(),
        ));
    }
    let source_location = if container_location {
        inferred_location.clone()
    } else {
        evidence
            .source_location
            .clone()
            .or(inferred_location.clone())
    };
    let offset_basis = match evidence
        .offset_basis
        .as_deref()
        .filter(|_| !container_location)
    {
        None if inferred_location.as_deref().is_some_and(|locator| {
            locator.starts_with("DOCX ")
                || locator.starts_with("PPTX ")
                || locator.starts_with("XLSX ")
        }) =>
        {
            EvidenceOffsetBasis::ExtractedOfficeProjection
        }
        None if inferred_location.as_deref().is_some_and(|locator| {
            locator.starts_with("EMAIL ") || locator.starts_with("ZIP ")
        }) =>
        {
            EvidenceOffsetBasis::ExtractedContainerProjection
        }
        None if inferred_location
            .as_deref()
            .is_some_and(|locator| locator.starts_with("AUDIO ")) =>
        {
            EvidenceOffsetBasis::AudioTranscript
        }
        None if inferred_location
            .as_deref()
            .is_some_and(|locator| locator.starts_with("VIDEO FRAME ")) =>
        {
            EvidenceOffsetBasis::ExtractedVideoProjection
        }
        None if inferred_location
            .as_deref()
            .is_some_and(|locator| locator.starts_with("PHOTO ")) =>
        {
            EvidenceOffsetBasis::ExtractedImageProjection
        }
        None if inferred_location
            .as_deref()
            .is_some_and(|locator| locator.starts_with("PDF ")) =>
        {
            EvidenceOffsetBasis::ExtractedPdfProjection
        }
        None => EvidenceOffsetBasis::PreservedText,
        Some("preserved_text") => EvidenceOffsetBasis::PreservedText,
        Some("office_projection") | Some("extracted_office_projection") => {
            EvidenceOffsetBasis::ExtractedOfficeProjection
        }
        Some("extracted_container_projection") => EvidenceOffsetBasis::ExtractedContainerProjection,
        Some("web_visible_text") => EvidenceOffsetBasis::WebVisibleText,
        Some("audio_transcript") => EvidenceOffsetBasis::AudioTranscript,
        Some("extracted_image_projection") => EvidenceOffsetBasis::ExtractedImageProjection,
        Some("extracted_pdf_projection") => EvidenceOffsetBasis::ExtractedPdfProjection,
        Some("extracted_video_projection") => EvidenceOffsetBasis::ExtractedVideoProjection,
        Some("extracted_conversation_projection") => {
            EvidenceOffsetBasis::ExtractedConversationProjection
        }
        Some(_) => {
            return Err(GardenError::Invalid(
                "Semantic evidence uses an unsupported offset basis.".into(),
            ));
        }
    };
    Ok(EvidenceLocation {
        quote: evidence.quote.clone(),
        byte_start: evidence.byte_start,
        byte_end: evidence.byte_end,
        line_start,
        line_end,
        origin: evidence.origin.clone(),
        qualifier: evidence.qualifier.clone(),
        offset_basis,
        source_location,
    })
}

fn stable_page_id(entity: &EntityDraft, source_id: &str, source_text: Option<&str>) -> String {
    let mut digest = Sha256::new();
    let kind = entity.kind.to_ascii_lowercase();
    digest.update(kind.as_bytes());
    digest.update([0]);
    if kind == "reasoning_event" {
        digest.update(source_id.as_bytes());
        digest.update([0]);
        if let Some(locator) = reasoning_event_locator(entity, source_text) {
            // Stable message keys come from the acquired text, never from a
            // provider locator annotation. Offsets can move as earlier turns change.
            digest.update(locator.as_bytes());
        } else {
            digest.update(entity.label.to_lowercase().as_bytes());
            digest.update([0]);
            // Without a canonical acquired message key, keep the event local to
            // this source and evidence occurrence.
            digest.update(entity.evidence.byte_start.to_be_bytes());
            digest.update(entity.evidence.byte_end.to_be_bytes());
        }
    } else {
        digest.update(entity.label.to_lowercase().as_bytes());
    }
    if matches!(
        entity.kind.to_ascii_lowercase().as_str(),
        "person"
            | "event"
            | "document"
            | "presentation"
            | "conversation"
            | "conversation_message"
            | "concept"
            | "decision"
    ) {
        digest.update([0]);
        digest.update(source_id.as_bytes());
    }
    format!("page-{}", hex::encode(digest.finalize()))
}

fn explicitly_distinct_event_text(source_text: &str, evidence: &EvidenceDraft) -> bool {
    if evidence.byte_start >= evidence.byte_end
        || evidence.byte_end > source_text.len()
        || !source_text.is_char_boundary(evidence.byte_start)
        || !source_text.is_char_boundary(evidence.byte_end)
        || source_text.get(evidence.byte_start..evidence.byte_end) != Some(&evidence.quote)
    {
        return false;
    }
    let Some(before) = source_text.get(..evidence.byte_start) else {
        return false;
    };
    let sentence_start = before
        .rfind(|character: char| ".!?\n".contains(character))
        .map_or(0, |position| position + 1);
    let prefix = before[sentence_start..]
        .split_whitespace()
        .next_back()
        .unwrap_or("");
    matches!(
        prefix
            .trim_matches(|character: char| !character.is_ascii_alphanumeric())
            .to_ascii_lowercase()
            .as_str(),
        "another" | "different" | "distinct" | "independent" | "separate"
    )
}

fn reasoning_event_locator(entity: &EntityDraft, source_text: Option<&str>) -> Option<String> {
    let source_text = source_text?;
    let evidence = &entity.evidence;
    if evidence.byte_start >= evidence.byte_end
        || evidence.byte_end > source_text.len()
        || !source_text.is_char_boundary(evidence.byte_start)
        || !source_text.is_char_boundary(evidence.byte_end)
        || source_text.get(evidence.byte_start..evidence.byte_end) != Some(&evidence.quote)
    {
        return None;
    }
    let line_start = source_text[..evidence.byte_start]
        .rfind('\n')
        .map_or(0, |newline| newline + 1);
    let evidence_line = source_text.get(line_start..)?.split('\n').next()?;
    let is_locator_line = |line: &str| {
        let normalized = line.trim();
        normalized.starts_with("[CONVERSATION ") || normalized.starts_with("CONVERSATION ")
    };
    let locator = if is_locator_line(evidence_line) {
        evidence_line.trim()
    } else {
        source_text[..line_start]
            .lines()
            .rev()
            .find(|line| is_locator_line(line))?
            .trim()
    };
    let fields = locator
        .split(|character: char| character.is_whitespace() || matches!(character, ';' | '[' | ']'));
    let value = |key: &str| {
        fields
            .clone()
            .find_map(|field| field.strip_prefix(&format!("{key}=")))
            .filter(|value| !value.is_empty())
    };
    let session = value("session")?;
    let message = value("message")?;
    let mut identity = format!("session={session};message={message}");
    if let Some(part) = value("part") {
        identity.push_str(&format!(";part={part}"));
    } else if let Some(channel) = value("channel") {
        identity.push_str(&format!(";channel={channel}"));
    }
    Some(identity)
}

fn stable_fact_id(subject_page_id: &str, property: &str, record_key: Option<&str>) -> String {
    let mut digest = Sha256::new();
    digest.update(subject_page_id.as_bytes());
    digest.update([0]);
    digest.update(property.trim().to_lowercase().as_bytes());
    if let Some(record_key) = record_key {
        digest.update([0]);
        digest.update(record_key.trim().to_lowercase().as_bytes());
    }
    format!("fact-{}", hex::encode(digest.finalize()))
}

fn stable_relationship_id(from_page_id: &str, to_page_id: &str, kind: &str) -> String {
    let mut digest = Sha256::new();
    digest.update(from_page_id.as_bytes());
    digest.update([0]);
    digest.update(kind.trim().to_lowercase().as_bytes());
    digest.update([0]);
    digest.update(to_page_id.as_bytes());
    format!("relationship-{}", hex::encode(digest.finalize()))
}

#[cfg(test)]
mod retained_version_tests {
    use super::*;

    #[test]
    fn archive_refuses_a_symlinked_versions_directory() {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("current");
        fs::write(&source, b"original").unwrap();
        let outside = tempfile::tempdir().unwrap();
        symlink(outside.path(), root.path().join("versions")).unwrap();
        let archive = root.path().join("versions/v1/original.txt");
        let digest = hex::encode(Sha256::digest(b"original"));
        assert!(retain_version_original(root.path(), &archive, &source, &digest).is_err());
        assert!(!outside.path().join("v1").exists());
    }

    #[test]
    fn archive_retry_and_conflicts_preserve_both_generations() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("current");
        let archive = root.path().join("versions/v1/original.txt");
        let original = vec![b'x'; 4 * 1024 * 1024 + 7];
        fs::write(&source, &original).unwrap();
        let digest = hex::encode(Sha256::digest(&original));
        retain_version_original(root.path(), &archive, &source, &digest).unwrap();
        retain_version_original(root.path(), &archive, &source, &digest).unwrap();
        assert_eq!(fs::read(&archive).unwrap(), original);
        fs::write(&archive, b"different retained data").unwrap();
        assert!(retain_version_original(root.path(), &archive, &source, &digest).is_err());
        assert_eq!(fs::read(&archive).unwrap(), b"different retained data");
        assert_eq!(fs::read(&source).unwrap(), original);
        fs::remove_file(&archive).unwrap();
        fs::write(&source, b"changed generation").unwrap();
        assert!(retain_version_original(root.path(), &archive, &source, &digest).is_err());
        assert!(!archive.exists());
    }
}

fn generation_asset(asset: &str, digest: &str) -> String {
    match Path::new(asset)
        .extension()
        .and_then(|value| value.to_str())
    {
        Some(extension) => format!("original-{digest}.{extension}"),
        None => format!("original-{digest}"),
    }
}

fn write_atomic_from_file(path: &Path, source: &Path) -> Result<()> {
    let parent = path.parent().ok_or_else(|| {
        GardenError::Invalid("Cannot publish a file without a parent directory.".into())
    })?;
    fs::create_dir_all(parent)?;
    let mut input = File::open(source)?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    std::io::copy(&mut input, file.as_file_mut())?;
    file.as_file().sync_all()?;
    file.persist(path)
        .map_err(|error| GardenError::Io(error.error))?;
    sync_directory(parent)?;
    Ok(())
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().ok_or_else(|| {
        GardenError::Invalid("Cannot publish a file without a parent directory.".into())
    })?;
    fs::create_dir_all(parent)?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    file.persist(path)
        .map_err(|error| GardenError::Io(error.error))?;
    sync_directory(parent)?;
    Ok(())
}

fn replace_semantic_section(body: &str, pages: &[KnowledgePageSummary]) -> String {
    const START: &str = "<!-- knowledge-garden:semantic:start -->";
    const END: &str = "<!-- knowledge-garden:semantic:end -->";
    let body = if let Some(start) = body.find(START) {
        if let Some(relative_end) = body[start..].find(END) {
            let end = start + relative_end + END.len();
            format!("{}{}", &body[..start], &body[end..])
        } else {
            body[..start].to_owned()
        }
    } else {
        body.to_owned()
    };
    let mut section = format!("\n\n{START}\n\n## Knowledge\n\n");
    if pages.is_empty() {
        section.push_str("No supported facts or relationships were selected from this source.\n");
    } else {
        for page in pages {
            section.push_str(&format!(
                "- [{}]({}) ({})\n",
                escape_markdown(&page.title),
                format!("../../{}", page.path).replace(' ', "%20"),
                escape_markdown(&page.kind)
            ));
        }
    }
    section.push_str(&format!("\n{END}\n"));
    format!("{}{}", body.trim_end(), section)
}

fn escape_heading(value: &str) -> String {
    value
        .replace(['\n', '\r'], " ")
        .replace(['[', ']', '<', '>'], "")
}

// Invert only the plaintext punctuation escapes emitted by escape_markdown.
// This deliberately does not infer arbitrary Markdown formatting or meaning.
fn decode_generated_fact_value(value: &str) -> Option<String> {
    let mut decoded = String::with_capacity(value.len());
    let mut characters = value.chars();
    while let Some(character) = characters.next() {
        if character == '\\' {
            let escaped = characters.next()?;
            if !escaped.is_ascii_punctuation() {
                return None;
            }
            decoded.push(escaped);
        } else {
            decoded.push(character);
        }
    }
    Some(decoded)
}

// Percent escapes keep literal percent/backslash names and invalid UTF-8
// distinct while preserving existing ordinary UTF-8 member identities.
fn repository_path_text(path: &Path) -> String {
    match path.to_str() {
        Some(text) => text.replace('%', "%25").replace('\\', "%5C"),
        None => percent_encoding::percent_encode(
            path.as_os_str().as_encoded_bytes(),
            percent_encoding::NON_ALPHANUMERIC,
        )
        .to_string(),
    }
}

#[cfg(all(test, unix))]
mod repository_path_tests {
    use super::*;
    use std::{ffi::OsString, os::unix::ffi::OsStringExt};
    #[test]
    fn non_utf8_repository_path_encodings_are_injective() {
        let paths = [
            OsString::from_vec(vec![b'a', 0xfe]),
            OsString::from_vec(vec![b'a', 0xff]),
            OsString::from("%61%FE"),
            OsString::from("a\\b"),
            OsString::from("a/b"),
            OsString::from("a%5Cb"),
        ];
        assert_eq!(
            paths
                .iter()
                .map(|path| repository_path_text(Path::new(path)))
                .collect::<HashSet<_>>()
                .len(),
            paths.len()
        );
    }
}

fn escape_markdown(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        if matches!(character, '\n' | '\r') {
            escaped.push(' ');
        } else {
            if character.is_ascii_punctuation() {
                escaped.push('\\');
            }
            escaped.push(character);
        }
    }
    escaped
}

enum WatchEmbedding {
    Inline,
    Capture,
    Pending(EmbeddingJob),
}

fn valid_knowledge_id(page_id: &str) -> bool {
    page_id.starts_with("page-")
        && page_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

fn read_knowledge_page(path: &Path) -> Result<KnowledgePage> {
    let markdown = String::from_utf8(trusted_pages::read_active_or_original(
        path,
        MAX_PAGE_BYTES,
    )?)
    .map_err(|_| GardenError::Invalid("Knowledge page metadata is unreadable.".into()))?;
    let header = markdown
        .strip_prefix("---\n")
        .and_then(|rest| rest.split_once("\n---\n").map(|(yaml, _)| yaml))
        .ok_or_else(|| GardenError::Invalid("Knowledge page metadata is unreadable.".into()))?;
    let header: KnowledgePageHeader = serde_yaml_ng::from_str(header)?;
    Ok(KnowledgePage {
        page_id: header.page_id,
        source_id: header.source_id,
        title: header.title,
        kind: header.kind,
        markdown,
        external_edit_status: header.external_edit_status,
    })
}

fn parse_knowledge_header(markdown: &str) -> Result<KnowledgePageHeader> {
    let header = markdown
        .strip_prefix("---\n")
        .and_then(|rest| rest.split_once("\n---\n").map(|(yaml, _)| yaml))
        .ok_or_else(|| GardenError::Invalid("Knowledge page metadata is unreadable.".into()))?;
    Ok(serde_yaml_ng::from_str(header)?)
}

fn read_knowledge_header(path: &Path) -> Result<KnowledgePageHeader> {
    let markdown = trusted_pages::read_active_or_original(path, MAX_PAGE_BYTES)?;
    let end = markdown
        .windows(5)
        .position(|bytes| bytes == b"\n---\n")
        .ok_or_else(|| GardenError::Invalid("Knowledge page metadata is unreadable.".into()))?
        + 5;
    if end > 256 * 1024 {
        return Err(GardenError::Invalid(
            "Knowledge page header exceeds its supported size limit.".into(),
        ));
    }
    let header = std::str::from_utf8(&markdown[..end])
        .map_err(|_| GardenError::Invalid("Knowledge page metadata is unreadable.".into()))?;
    parse_knowledge_header(header)
}

fn ensure_legacy_supports(header: &mut KnowledgePageHeader) {
    for fact in &mut header.facts {
        if fact.supports.is_empty() && fact.manual_correction.is_none() {
            fact.supports.push(SupportRecord {
                source_id: header.source_id.clone(),
                source_version_id: "legacy".into(),
                value: fact.value.clone(),
                qualifier: fact.qualifier.clone(),
                origin: fact.origin.clone(),
                evidence: fact.evidence.clone(),
            });
        }
    }
    for relationship in &mut header.relationships {
        if relationship.supports.is_empty() {
            relationship.supports.push(SupportRecord {
                source_id: header.source_id.clone(),
                source_version_id: "legacy".into(),
                value: relationship.kind.clone(),
                qualifier: relationship.qualifier.clone(),
                origin: relationship.origin.clone(),
                evidence: relationship.evidence.clone(),
            });
        }
    }
}

fn mark_arrival_fallback(
    source: &mut SourcePage,
    replaced_sources: &std::collections::HashSet<String>,
) {
    if replaced_sources.is_empty() {
        return;
    }
    let Some(version_id) = source
        .info
        .pending_version_id
        .clone()
        .or(source.info.current_version_id.clone())
    else {
        return;
    };
    let Some(version) = source
        .info
        .versions_seen
        .iter_mut()
        .find(|version| version.source_version_id == version_id)
    else {
        return;
    };
    if version.source_date.is_none() && version.source_revision.is_none() {
        source.info.ordering_uncertain = true;
        version.order_basis = "arrival_fallback".into();
    }
}

fn now_millis() -> Result<u128> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| GardenError::Invalid(error.to_string()))?
        .as_millis())
}

fn parse_opaque_path_token(token: &str, prefix: &str) -> Result<String> {
    if token.len() > MAX_PATH_CURSOR_BYTES {
        return Err(GardenError::Invalid(
            "Path exploration cursor exceeds the supported size.".into(),
        ));
    }
    let value = token.strip_prefix(prefix).ok_or_else(|| {
        GardenError::Invalid("Path exploration cursor is invalid; restart the search.".into())
    })?;
    Uuid::parse_str(value)
        .map(|parsed| parsed.to_string())
        .map_err(|_| GardenError::Invalid("Path exploration cursor is invalid.".into()))
}

fn parse_uuid_token(token: &str) -> Result<String> {
    if token.len() > MAX_PATH_CURSOR_BYTES {
        return Err(GardenError::Invalid(
            "Path exploration token exceeds the supported size.".into(),
        ));
    }
    Uuid::parse_str(token)
        .map(|value| value.to_string())
        .map_err(|_| GardenError::Invalid("Path exploration token is invalid.".into()))
}

fn stable_audio_segment_id(version_id: &str, window_start_ms: u64, ordinal: usize) -> String {
    let mut digest = Sha256::new();
    digest.update(version_id.as_bytes());
    digest.update(window_start_ms.to_be_bytes());
    digest.update((ordinal as u64).to_be_bytes());
    format!("audio-segment-{}", hex::encode(digest.finalize()))
}

const MAX_VIDEO_SEMANTIC_FRAME_LINES: usize = 24;

fn audio_semantic_text(audio: &AudioProcessingInfo) -> String {
    let mut lines = String::from(
        "Machine-generated transcript from retained audio. Wording and timestamps are unverified estimates; this local recognizer emits no calibrated confidence or alternatives, and speaker identity is unavailable.\n",
    );
    if audio.is_video() {
        lines.push_str("Frame evidence from retained video. Sampled frames carry local OCR text and an uncertain classifier prediction. Narrated speech is not visual observation, and text visible in a frame, including a date on a title card, is not an authenticated capture time.\n");
    }
    let mut entries: Vec<(u64, usize, String)> = Vec::new();
    for segment in &audio.segments {
        entries.push((
            segment.start_ms,
            0,
            format!(
                "[AUDIO {}–{} ms confidence={} speaker=unidentified] {}\n",
                segment.start_ms,
                segment.end_ms,
                segment
                    .confidence
                    .map(|value| format!("{value:.2}"))
                    .unwrap_or_else(|| "unavailable".into()),
                segment.text.replace(['\n', '\r'], " ")
            ),
        ));
    }
    let mut frame_lines = 0_usize;
    let mut omitted = 0_usize;
    for frame in &audio.frames {
        let mut rows = Vec::new();
        for (index, row) in frame.ocr.iter().enumerate() {
            let text = row.text.replace(['\n', '\r', '\0'], " ");
            if text.trim().is_empty() {
                continue;
            }
            rows.push(format!(
                "[VIDEO FRAME {} ms; OCR region {}; normalized bottom-left x={:.6},y={:.6},width={:.6},height={:.6}; channel=ocr] {} (OCR transcription of a sampled frame; confidence {:.4}; Vision revision {}; text in a frame does not verify an event, identity or capture time)\n",
                frame.time_ms, index + 1, row.bounds[0], row.bounds[1], row.bounds[2], row.bounds[3], text, row.confidence, frame.ocr_revision
            ));
        }
        if let Some(top) = frame.classifications.first() {
            rows.push(format!(
                "[VIDEO FRAME {} ms; channel=generated_interpretation] Classifier prediction: {} (uncertain model interpretation of a sampled frame; confidence {:.4}; Vision revision {}; whole frame)\n",
                frame.time_ms,
                top.label.replace(['\n', '\r', '\0'], " "),
                top.confidence,
                frame.classification_revision
            ));
        }
        if let Some(observation) = &frame.qwen_interpretation {
            rows.push(format!("[VIDEO FRAME {} ms; channel=generated_interpretation] Qwen interpretation: {} (unverified model interpretation; may hallucinate; one sampled frame only; model {}; observed revision {})\n", frame.time_ms, observation.description.replace(['\n', '\r', '\0'], " "), observation.model, observation.observed_revision));
        }
        for row in rows {
            if frame_lines >= MAX_VIDEO_SEMANTIC_FRAME_LINES {
                omitted += 1;
            } else {
                frame_lines += 1;
                entries.push((frame.time_ms, 1, row));
            }
        }
    }
    entries.sort_by_key(|(time, order, _)| (*time, *order));
    for (_, _, line) in entries {
        lines.push_str(&line);
    }
    if omitted > 0 {
        lines.push_str(&format!("[VIDEO COVERAGE; channel=coverage_gap] {omitted} further frame evidence lines remain on the source page but were left out of semantic formation to keep it bounded.\n"));
    }
    lines
}

fn audio_processing_info(
    audio: AudioInfo,
    source_version_id: &str,
    media: Option<MediaInfo>,
) -> AudioProcessingInfo {
    let video = media.is_some();
    AudioProcessingInfo {
        source_version_id: Some(source_version_id.to_owned()),
        state: "pending".into(),
        duration_ms: audio.duration_ms,
        next_start_ms: 0,
        segment_duration_ms: MAX_AUDIO_SEGMENT_MS,
        attempts: 0,
        failed_attempts: 0,
        processing_interruptions: 0,
        retry_at_ms: None,
        detail: if video {
            "Bounded local processing is queued for this retained video version: speech uses the pinned local Whisper model and sampled frames use local OCR and an uncertain classifier. Speaker attribution is unavailable; speech and visual evidence keep separate origins.".into()
        } else {
            "Pinned local Whisper transcription is queued for this retained source version. Speaker attribution is unavailable; all speakers remain unidentified.".into()
        },
        segments: Vec::new(),
        media_kind: if video { "video" } else { "" }.into(),
        tracks: media,
        frames: Vec::new(),
        gaps: Vec::new(),
    }
}

fn candidate_audio_processing<'a>(
    info: &'a SourceInfo,
    source_version_id: &str,
) -> Option<&'a AudioProcessingInfo> {
    info.pending_audio_processing
        .as_ref()
        .filter(|audio| audio.source_version_id.as_deref() == Some(source_version_id))
        .or_else(|| {
            info.current_version_id.is_none().then_some(())?;
            info.audio_processing
                .as_ref()
                .filter(|audio| audio.source_version_id.as_deref() == Some(source_version_id))
        })
}

fn candidate_audio_processing_mut<'a>(
    info: &'a mut SourceInfo,
    source_version_id: &str,
) -> Option<&'a mut AudioProcessingInfo> {
    if info
        .pending_audio_processing
        .as_ref()
        .is_some_and(|audio| audio.source_version_id.as_deref() == Some(source_version_id))
    {
        return info.pending_audio_processing.as_mut();
    }
    if info.current_version_id.is_none()
        && info
            .audio_processing
            .as_ref()
            .is_some_and(|audio| audio.source_version_id.as_deref() == Some(source_version_id))
    {
        return info.audio_processing.as_mut();
    }
    None
}

fn promote_candidate_audio(info: &mut SourceInfo, source_version_id: &str) {
    if info
        .pending_audio_processing
        .as_ref()
        .is_some_and(|audio| audio.source_version_id.as_deref() == Some(source_version_id))
    {
        info.audio_processing = info.pending_audio_processing.take();
    }
}

fn draft_has_audio_provenance(draft: &KnowledgeDraft) -> bool {
    fn audio_evidence(evidence: &EvidenceDraft) -> bool {
        matches!(
            evidence.offset_basis.as_deref(),
            Some("audio_transcript" | "extracted_video_projection")
        ) || evidence.origin.eq_ignore_ascii_case("transcribed speech")
            || evidence.source_location.as_deref().is_some_and(|location| {
                location.starts_with("AUDIO ") || location.starts_with("VIDEO FRAME ")
            })
    }

    draft.entities.iter().any(|entity| {
        matches!(
            entity.kind.as_str(),
            "audio_recording" | "video_recording" | "audio_speaker" | "speaker"
        ) || audio_evidence(&entity.evidence)
    }) || draft.facts.iter().any(|fact| {
        matches!(
            fact.property.as_str(),
            "spoken_message"
                | "spoken_question"
                | "spoken_decision"
                | "spoken_reasoning"
                | "audio_speaker"
                | "video_frame_text"
                | "video_frame_interpretation"
        ) || audio_evidence(&fact.evidence)
    }) || draft.relationships.iter().any(|relationship| {
        matches!(relationship.kind.as_str(), "audio_speaker" | "speaker")
            || audio_evidence(&relationship.evidence)
    }) || draft.tags.iter().any(|tag| audio_evidence(&tag.evidence))
        || draft
            .correction_candidates
            .iter()
            .any(|candidate| audio_evidence(&candidate.evidence))
        || draft
            .correction_alignments
            .iter()
            .any(|alignment| audio_evidence(&alignment.candidate.evidence))
        || draft.source_update.as_ref().is_some_and(|update| {
            audio_evidence(&update.evidence)
                || update
                    .source_date_evidence
                    .as_ref()
                    .is_some_and(audio_evidence)
                || update
                    .source_revision_evidence
                    .as_ref()
                    .is_some_and(audio_evidence)
        })
        || draft
            .decisions
            .iter()
            .any(|decision| decision.question.starts_with("audio_speech_act:"))
}

fn draft_claims_audio_speaker_identity(draft: &KnowledgeDraft) -> bool {
    draft.entities.iter().any(|entity| {
        matches!(
            entity.kind.to_ascii_lowercase().as_str(),
            "audio_speaker" | "speaker"
        )
    }) || draft.facts.iter().any(|fact| {
        matches!(
            fact.property.to_ascii_lowercase().as_str(),
            "audio_speaker" | "speaker"
        )
    }) || draft.relationships.iter().any(|relationship| {
        matches!(
            relationship.kind.to_ascii_lowercase().as_str(),
            "audio_speaker" | "speaker"
        )
    })
}

fn draft_audio_evidence_is_segment_grounded(
    draft: &KnowledgeDraft,
    source_text: &str,
    audio: &AudioProcessingInfo,
) -> bool {
    fn evidence_is_segment_grounded(
        evidence: &EvidenceDraft,
        source_text: &str,
        audio: &AudioProcessingInfo,
    ) -> bool {
        if evidence.byte_start > evidence.byte_end
            || evidence.byte_end > source_text.len()
            || !source_text.is_char_boundary(evidence.byte_start)
            || !source_text.is_char_boundary(evidence.byte_end)
        {
            return false;
        }
        let Some(prefix) = source_text.get(..evidence.byte_start) else {
            return false;
        };
        let line_start = prefix.rfind('\n').map_or(0, |index| index + 1);
        let line_end = source_text[evidence.byte_start..]
            .find('\n')
            .map_or(source_text.len(), |index| evidence.byte_start + index);
        let Some(line) = source_text.get(line_start..line_end) else {
            return false;
        };
        let Some(locator_end) = line.find(']') else {
            return false;
        };
        let Some(locator) = line
            .strip_prefix('[')
            .map(|value| &value[..locator_end - 1])
        else {
            return false;
        };
        let content_start = line_start + locator_end + 2;
        if let Some(time_ms) = frame_locator_time(locator) {
            let quotes_frame_text =
                evidence.byte_start >= content_start && evidence.byte_end <= line_end;
            return quotes_frame_text
                && audio.is_video()
                && time_ms <= audio.duration_ms
                && audio.frames.iter().any(|frame| frame.time_ms == time_ms)
                && evidence.source_location.as_deref().is_none_or(|location| {
                    location.starts_with(&format!("VIDEO FRAME {time_ms} ms"))
                });
        }
        let Some((start_ms, end_ms)) = audio_locator_range(locator) else {
            return false;
        };
        let quotes_segment_text =
            evidence.byte_start >= content_start && evidence.byte_end <= line_end;
        let quotes_segment_prefix = evidence.byte_start == line_start
            && evidence.byte_end > content_start
            && evidence.byte_end <= line_end;
        if !quotes_segment_text && !quotes_segment_prefix {
            return false;
        }
        let Some(segment) = audio.segments.iter().find(|segment| {
            segment.start_ms == start_ms && segment.end_ms == end_ms && end_ms <= audio.duration_ms
        }) else {
            return false;
        };
        if let Some(source_location) = evidence.source_location.as_deref() {
            let range = format!("AUDIO {start_ms}–{end_ms} ms");
            let ascii_range = format!("AUDIO {start_ms}-{end_ms} ms");
            let confidence = segment
                .confidence
                .map(|value| format!("{value:.2}"))
                .unwrap_or_else(|| "unavailable".into());
            let generated_locator = format!("{range} confidence={confidence} speaker=unidentified");
            let bracketed_generated_locator = format!("[{generated_locator}]");
            if source_location != range
                && source_location != ascii_range
                && source_location != generated_locator
                && source_location != bracketed_generated_locator
            {
                return false;
            }
        }
        true
    }

    let mut evidence = draft
        .entities
        .iter()
        .map(|item| &item.evidence)
        .chain(draft.facts.iter().map(|item| &item.evidence))
        .chain(draft.relationships.iter().map(|item| &item.evidence))
        .chain(draft.tags.iter().map(|item| &item.evidence))
        .chain(
            draft
                .correction_candidates
                .iter()
                .map(|item| &item.evidence),
        )
        .chain(
            draft
                .correction_alignments
                .iter()
                .map(|item| &item.candidate.evidence),
        )
        .collect::<Vec<_>>();
    if let Some(update) = draft.source_update.as_ref() {
        let is_nonclaim_unknown_metadata = update.role == SourceUpdateRole::Unknown
            && update.source_date.is_none()
            && update.source_revision.is_none()
            && is_generated_audio_header_evidence(&update.evidence, source_text);
        if !is_nonclaim_unknown_metadata {
            evidence.push(&update.evidence);
        }
        evidence.extend(update.source_date_evidence.iter());
        evidence.extend(update.source_revision_evidence.iter());
    }
    evidence
        .into_iter()
        .all(|item| evidence_is_segment_grounded(item, source_text, audio))
}

fn is_generated_audio_header_evidence(evidence: &EvidenceDraft, source_text: &str) -> bool {
    const HEADER: &str = "Machine-generated transcript from retained audio.";
    const PREAMBLE: &str = "Machine-generated transcript from retained audio. Wording and timestamps are unverified estimates; this local recognizer emits no calibrated confidence or alternatives, and speaker identity is unavailable.";
    evidence.quote == HEADER
        && evidence.byte_start == 0
        && evidence.byte_end == HEADER.len()
        && source_text.starts_with(&format!("{PREAMBLE}\n"))
        && evidence.source_location.is_none()
        && evidence
            .offset_basis
            .as_deref()
            .is_none_or(|basis| basis == "preserved_text")
}

/// Time of the sampled frame named by an evidence-line locator.
fn frame_locator_time(locator: &str) -> Option<u64> {
    locator
        .strip_prefix("VIDEO FRAME ")?
        .split_once(" ms")?
        .0
        .parse()
        .ok()
}

fn audio_locator_range(locator: &str) -> Option<(u64, u64)> {
    let locator = locator.strip_prefix("AUDIO ")?;
    let timestamp = locator.split_once(" ms")?.0;
    let (start, end) = timestamp
        .split_once('–')
        .or_else(|| timestamp.split_once('-'))?;
    let start = start.parse().ok()?;
    let end = end.parse().ok()?;
    (start < end).then_some((start, end))
}

fn qualify_audio_evidence(draft: &mut KnowledgeDraft, source_text: &str) {
    fn qualify(evidence: &mut EvidenceDraft, source_text: &str) {
        let line_start = source_text
            .get(..evidence.byte_start.min(source_text.len()))
            .and_then(|prefix| prefix.rfind('\n'))
            .map_or(0, |index| index + 1);
        let frame = source_text
            .get(line_start..)
            .is_some_and(|line| line.starts_with("[VIDEO FRAME "));
        let caution = if frame {
            evidence.offset_basis = Some("extracted_video_projection".into());
            "Sampled video frame; OCR text and classifier output are unverified machine interpretations of one moment, not narrated speech, an authenticated capture time, or an identity. Compare the retained original at this frame time."
        } else {
            evidence.offset_basis = Some("audio_transcript".into());
            "Machine transcription; wording and speaker identity are unverified. Narrated speech is not visual observation. Compare the retained original recording."
        };
        evidence.qualifier = Some(match evidence.qualifier.take() {
            Some(existing) => format!("{existing}; {caution}"),
            None => caution.into(),
        });
    }
    for entity in &mut draft.entities {
        qualify(&mut entity.evidence, source_text);
    }
    for fact in &mut draft.facts {
        qualify(&mut fact.evidence, source_text);
    }
    for relationship in &mut draft.relationships {
        qualify(&mut relationship.evidence, source_text);
    }
    for tag in &mut draft.tags {
        qualify(&mut tag.evidence, source_text);
    }
    for correction in &mut draft.correction_candidates {
        qualify(&mut correction.evidence, source_text);
    }
    for alignment in &mut draft.correction_alignments {
        qualify(&mut alignment.candidate.evidence, source_text);
    }
    if let Some(update) = &mut draft.source_update {
        qualify(&mut update.evidence, source_text);
        if let Some(evidence) = &mut update.source_date_evidence {
            qualify(evidence, source_text);
        }
        if let Some(evidence) = &mut update.source_revision_evidence {
            qualify(evidence, source_text);
        }
    }
}

/// A date or time read from a frame, or narrated, never becomes the recording's capture time.
fn video_draft_promotes_capture_time(draft: &KnowledgeDraft, source_text: &str) -> bool {
    fn from_frame(evidence: &EvidenceDraft, source_text: &str) -> bool {
        source_text
            .get(..evidence.byte_start.min(source_text.len()))
            .map(|prefix| prefix.rfind('\n').map_or(0, |index| index + 1))
            .and_then(|start| source_text.get(start..))
            .is_some_and(|line| line.starts_with("[VIDEO FRAME "))
    }
    const CAPTURE_PROPERTIES: [&str; 8] = [
        "capture_time",
        "capture_date",
        "captured_at",
        "recorded_at",
        "recording_date",
        "recording_time",
        "filmed_on",
        "date_taken",
    ];
    draft.facts.iter().any(|fact| {
        CAPTURE_PROPERTIES.contains(&fact.property.to_ascii_lowercase().as_str())
            && from_frame(&fact.evidence, source_text)
    }) || draft.source_update.as_ref().is_some_and(|update| {
        (update.source_date.is_some() && from_frame(&update.evidence, source_text))
            || update
                .source_date_evidence
                .as_ref()
                .is_some_and(|evidence| from_frame(evidence, source_text))
    })
}

fn source_body(info: &SourceInfo, text: &str, office: Option<&OfficeProjection>) -> String {
    let title = info
        .title
        .replace(['\n', '\r'], " ")
        .replace(['[', ']', '<', '>'], "");
    if let Some(projection) = office {
        return projection
            .markdown
            .replacen("ORIGINAL_ASSET", &info.asset, 1);
    }
    let published_audio = info.audio_processing.as_ref().filter(|audio| {
        info.current_version_id.as_deref() == audio.source_version_id.as_deref()
            || (info.current_version_id.is_none()
                && info.pending_version_id.as_deref() == audio.source_version_id.as_deref())
    });
    if let Some(audio) = published_audio {
        let mut body = format!(
            "# {title}\n\n[Play retained original]({})\n\n**Audio processing:** {}. {}\n\n**Coverage:** {} of {} ms have been examined in bounded segments. Speaker identity is unavailable; speakers are left unidentified. Playback opens the retained original and may not seek precisely, so use the timestamp below in the player.\n\n## Time-located transcript\n\n",
            info.asset,
            audio.state,
            audio.detail,
            audio.next_start_ms.min(audio.duration_ms),
            audio.duration_ms
        );
        if audio
            .tracks
            .as_ref()
            .is_some_and(|tracks| !tracks.audio.present)
        {
            body.push_str("No audio track is present; no speech inference was attempted.\n");
        } else if audio.segments.is_empty() {
            body.push_str("No transcript passages are available yet. The original recording remains playable.\n");
            let examined = audio.next_start_ms.min(audio.duration_ms);
            if examined > 0 {
                body.push_str(&format!("\n## No recognized speech · 0–{examined} ms\n\nNo transcript passage was returned for the examined range. This does not distinguish silence, background noise, overlapping voices, or unintelligible speech. Review the original.\n"));
            }
            if examined < audio.duration_ms {
                body.push_str(&format!(
                    "\n## Not processed yet · {examined}–{} ms\n",
                    audio.duration_ms
                ));
            }
        } else {
            let covered_end = audio.next_start_ms.min(audio.duration_ms);
            let mut cursor_ms = 0_u64;
            for segment in &audio.segments {
                if segment.start_ms > cursor_ms {
                    body.push_str(&format!("### No recognized speech · {}–{} ms\n\nThe recognizer returned no transcript passage for this interval. This does not distinguish silence, background noise, overlapping voices, or unintelligible speech. Review the original.\n\n", cursor_ms, segment.start_ms.min(covered_end)));
                }
                body.push_str(&format!(
                    "### [{}–{} ms · confidence {} · speaker unidentified]({})\n\n{}\n\n",
                    segment.start_ms,
                    segment.end_ms,
                    segment
                        .confidence
                        .map(|value| format!("{value:.2}"))
                        .unwrap_or_else(|| "unavailable".into()),
                    audio_seek_href(
                        &info.source_id,
                        Some((
                            audio.source_version_id.as_deref().unwrap_or(&info.sha256),
                            &info.asset
                        )),
                        segment.start_ms,
                    ),
                    segment.text.replace('\n', " ")
                ));
                cursor_ms = cursor_ms.max(segment.end_ms);
                if !segment.alternatives.is_empty() {
                    body.push_str(&format!(
                        "Alternative recognition: {}.\n\n",
                        segment.alternatives.join("; ")
                    ));
                }
            }
            if cursor_ms < covered_end {
                body.push_str(&format!("### No recognized speech · {cursor_ms}–{covered_end} ms\n\nThe recognizer returned no transcript passage for this interval. This does not distinguish silence, background noise, overlapping voices, or unintelligible speech. Review the original.\n\n"));
            }
            if covered_end < audio.duration_ms {
                body.push_str(&format!("### Not processed yet · {covered_end}–{} ms\n\nThis audio range has not been examined yet.\n", audio.duration_ms));
            }
        }
        if audio.is_video() {
            body = body.replace("**Audio processing:**", "**Media processing:**").replace("ms have been examined in bounded segments", "ms of timeline have been processed in bounded windows; only sampled frames were examined");
            append_video_body(info, audio, &mut body);
        }
        append_pending_audio_body(info, &mut body);
        return body;
    }
    if info.pending_audio_processing.is_some() {
        let mut body = format!("# {title}\n");
        append_pending_audio_body(info, &mut body);
        return body;
    }
    if info.extraction != ExtractionState::TextPreserved {
        return format!(
            "# {title}\n\n[Open original]({})\n\nText is unavailable. {}\n",
            info.asset, info.extraction_detail
        );
    }
    if text.is_empty() {
        return format!(
            "# {title}\n\n[Open original]({})\n\n## Source text\n\nSource text is empty.\n",
            info.asset
        );
    }
    let mut preview_end = text.len().min(MAX_TEXT_BYTES);
    while !text.is_char_boundary(preview_end) {
        preview_end -= 1;
    }
    let clipped = preview_end < text.len();
    let text = &text[..preview_end];
    let preview_detail = if clipped {
        "\nOnly the first 2 MiB are shown below. Semantic processing examines the retained original in resumable chunks; use the original for later byte ranges.\n"
    } else {
        ""
    };
    let longest_run = text.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(3.max(longest_run + 1));
    format!(
        "# {title}\n\n[Open original]({})\n\n## Source text · lines 1–{}\n{preview_detail}\n{fence}text\n{text}\n{fence}\n",
        info.asset, text.lines().count()
    )
}

fn append_video_body(info: &SourceInfo, audio: &AudioProcessingInfo, body: &mut String) {
    body.push_str("\n## Sampled visual evidence\n\nFrames are sampled every three seconds in bounded windows. Qwen examines at most one frame per 30-second window; the rest of the video is not examined by Qwen. Intervals between samples are unexamined. Narration is not visual observation. OCR, classifier predictions, and Qwen interpretations are unverified and may be wrong; a title-card date is not an authenticated capture time.\n\n");
    if let Some(tracks) = &audio.tracks {
        let visual = if !tracks.video.present {
            "absent"
        } else if tracks.video.decodable {
            "decoded samples available"
        } else {
            "decoding unavailable"
        };
        let speech = if !tracks.audio.present {
            "absent"
        } else if tracks.audio.decodable {
            "available for transcription"
        } else {
            "decoding unavailable"
        };
        body.push_str(&format!(
            "Visual track: {visual}. Speech track: {speech}. {} {}\n\n",
            escape_markdown(&tracks.video.detail),
            escape_markdown(&tracks.audio.detail)
        ));
        if !tracks.audio.present {
            body.push_str("No audio track is present; no speech inference was attempted.\n\n");
        }
        body.push_str(match tracks.video.variable_frame_rate {
            Some(true) => "Variable frame timing was detected. Locations use decoded timestamps, not frame numbers.\n\n",
            Some(false) => "Frame timing was constant across the inspected track. Locations still use decoded timestamps.\n\n",
            None => "Frame-rate variation is unknown beyond the inspected samples. Locations use decoded timestamps, not frame numbers.\n\n",
        });
    }
    for frame in &audio.frames {
        let href = audio_seek_href(
            &info.source_id,
            Some((
                audio.source_version_id.as_deref().unwrap_or(&info.sha256),
                &info.asset,
            )),
            frame.time_ms,
        )
        .replace("?audio_seek=", "?video_frame=");
        body.push_str(&format!("### [Frame at {} ms]({href})\n\nRequested {} ms; decoded {} ms. {} × {} pixels. OCR regions use normalized coordinates with a bottom-left origin.\n\n", frame.time_ms, frame.requested_ms, frame.time_ms, frame.width, frame.height));
        for row in &frame.ocr {
            body.push_str(&format!(
                "- OCR: {} · confidence {:.4} · region x={:.4}, y={:.4}, width={:.4}, height={:.4} · Vision revision {}\n",
                escape_markdown(&row.text),
                row.confidence,
                row.bounds[0], row.bounds[1], row.bounds[2], row.bounds[3],
                frame.ocr_revision
            ));
        }
        for row in frame.classifications.iter().take(1) {
            body.push_str(&format!(
                "- Uncertain classifier prediction: {} · confidence {:.4} · Vision revision {}\n",
                escape_markdown(&row.label),
                row.confidence,
                frame.classification_revision
            ));
        }
        if let Some(observation) = &frame.qwen_interpretation {
            body.push_str(&format!("- Qwen interpretation of this sampled frame: {} · unverified and may hallucinate · {} · observed revision {}\n", escape_markdown(&observation.description), escape_markdown(&observation.model), escape_markdown(&observation.observed_revision)));
        }
        for gap in &frame.gaps {
            body.push_str(&format!(
                "- Frame extraction gap: {}\n",
                escape_markdown(gap)
            ));
        }
        body.push('\n');
    }
    if audio.frames.is_empty() {
        body.push_str("No visual frame evidence is available yet; open the retained original.\n\n");
    }
    for gap in &audio.gaps {
        body.push_str(&format!(
            "### {} coverage gap · {}–{} ms\n\n{}\n\n",
            escape_markdown(&gap.track),
            gap.start_ms,
            gap.end_ms,
            escape_markdown(&gap.detail)
        ));
    }
}

fn audio_seek_href(source_id: &str, version: Option<(&str, &str)>, start_ms: u64) -> String {
    let mut href = format!("?audio_seek={source_id}&at_ms={start_ms}");
    if let Some((version_id, asset)) = version {
        href.push_str(&format!("&version={version_id}&asset={asset}"));
    }
    href
}

fn append_pending_audio_body(info: &SourceInfo, body: &mut String) {
    let Some(audio) = info.pending_audio_processing.as_ref() else {
        return;
    };
    let Some(version) = info.versions_seen.iter().find(|version| {
        Some(version.source_version_id.as_str()) == audio.source_version_id.as_deref()
    }) else {
        body.push_str("\n## Replacement recording\n\nThe replacement audio is pending, but its retained version identity could not be located. The current transcript remains attached to the prior original.\n");
        return;
    };
    let source_short_id = info
        .source_id
        .strip_prefix("source-")
        .unwrap_or(&info.source_id);
    let original_href = format!(
        "../../sources/{source_short_id}/versions/{}/{asset}",
        version.source_version_id,
        asset = version.asset
    );
    body.push_str(&format!(
        "\n## Replacement recording · {}\n\n**Coverage:** {} of {} ms processed. {}\n\n[Open this retained replacement original]({original_href})\n",
        audio.state,
        audio.next_start_ms.min(audio.duration_ms),
        audio.duration_ms,
        audio.detail.replace(['\n', '\r'], " ")
    ));
    if audio.segments.is_empty() {
        if audio.state == "complete" {
            body.push_str("\nNo speech passages were recognized in the examined replacement audio. This does not establish silence: background noise, overlapping voices, and unintelligible speech remain possible. The exact replacement original is retained above, and the previously published transcript and current original remain available.\n");
        } else if audio.state == "failed" {
            body.push_str("\nNo replacement transcript passages were retained because processing stopped. Review the exact replacement original above. The previously published transcript and current original remain available.\n");
        } else {
            body.push_str("\nNo replacement transcript passages are available yet. The previously published transcript and current original remain available above.\n");
        }
        return;
    }
    body.push_str("\n### Candidate transcript · not published\n\nThe following text is bound to the replacement original above and has not replaced current knowledge yet. Timestamps are estimates; compare the retained audio.\n");
    for segment in &audio.segments {
        body.push_str(&format!(
            "\n- **{}–{} ms:** {}\n",
            segment.start_ms,
            segment.end_ms,
            segment.text.replace(['\n', '\r'], " ")
        ));
    }
}

fn audio_start_from_locator(locator: &str) -> Option<u64> {
    if let Some(frame) = locator.strip_prefix("VIDEO FRAME ") {
        return frame.split_once(" ms")?.0.parse().ok();
    }
    let time = locator.strip_prefix("AUDIO ")?.split_once('–')?.0;
    time.parse().ok()
}

fn content_disposition_filename(header: &str) -> Option<String> {
    let value = header.split(';').find_map(|part| {
        let (key, value) = part.trim().split_once('=')?;
        key.eq_ignore_ascii_case("filename")
            .then(|| value.trim().trim_matches('"').to_owned())
    })?;
    safe_file_name(&value)
}

fn safe_file_name(value: &str) -> Option<String> {
    let name = value.rsplit(['/', '\\']).next()?.trim();
    if name.is_empty() || name == "." || name == ".." || name.chars().any(char::is_control) {
        return None;
    }
    Some(name.to_owned())
}

fn url_name_and_format(
    final_url: &str,
    content_type: Option<&str>,
    disposition: Option<&str>,
) -> (String, String) {
    let url_name = reqwest::Url::parse(final_url).ok().and_then(|url| {
        url.path_segments()?
            .rfind(|segment| !segment.is_empty())
            .and_then(safe_file_name)
    });
    let mut name = disposition
        .and_then(safe_file_name)
        .or(url_name)
        .unwrap_or_else(|| "download".into());
    let ext = Path::new(&name)
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let mime_format = match content_type.unwrap_or("") {
        "text/html" | "application/xhtml+xml" => Some("html"),
        "text/plain" => Some("txt"),
        "text/markdown" => Some("md"),
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => Some("docx"),
        "application/vnd.openxmlformats-officedocument.presentationml.presentation" => Some("pptx"),
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => Some("xlsx"),
        _ => None,
    };
    let format = mime_format.map(str::to_owned).unwrap_or(ext);
    if Path::new(&name).extension().is_none() && !format.is_empty() {
        name.push('.');
        name.push_str(&format);
    }
    (name, format)
}

fn serialize_page(info: &SourceInfo, body: &str) -> Result<String> {
    Ok(format!(
        "---\n{}---\n\n{body}",
        serde_yaml_ng::to_string(info)?
    ))
}

fn without_retry_promise(message: &str) -> String {
    message
        .replace(" and will retry automatically", "")
        .replace("; semantic work will retry automatically", "")
        .replace("; semantic processing will retry automatically", "")
        .replace("will retry automatically", "has no retry scheduled")
}

fn read_page(path: &Path) -> Result<SourcePage> {
    let markdown = String::from_utf8(trusted_pages::read_active_or_original(
        path,
        MAX_PAGE_BYTES,
    )?)
    .map_err(|_| GardenError::Invalid("Source page metadata is unreadable.".into()))?;
    if markdown.len() as u64 > MAX_PAGE_BYTES {
        return Err(GardenError::Invalid(
            "This source page exceeds the reader's size limit.".into(),
        ));
    }
    let remainder = markdown
        .strip_prefix("---\n")
        .ok_or_else(|| GardenError::Invalid("The source page has no metadata header.".into()))?;
    let (header, body) = remainder.split_once("\n---\n").ok_or_else(|| {
        GardenError::Invalid("The source page metadata header is incomplete.".into())
    })?;
    let body = body.trim_start_matches('\n').to_owned();
    let mut info: SourceInfo = serde_yaml_ng::from_str(header)?;
    if (info.semantic_state == "failed" || info.update_status.as_deref() == Some("failed"))
        && info.semantic_retry_at.is_none()
    {
        if info.current_version_id.is_none() && info.pending_version_id.is_some() {
            info.update_status = Some("failed".into());
        }
        info.semantic_error = info.semantic_error.as_deref().map(without_retry_promise);
    }
    // Older importers recorded empty supported text as an unsupported format.
    // Only normalize their exact empty-content outcome, never binary/unknown input.
    if info.extraction == ExtractionState::Unsupported
        && info.line_count == 0
        && is_text_format(&info.format)
        && matches!(
            info.extraction_detail.as_str(),
            "The source contains no extractable text. The original is retained."
                | "The response contains no extractable text. The original is retained."
        )
    {
        info.extraction = ExtractionState::Empty;
    }
    if info.versions_seen.is_empty() {
        let received_at = info
            .acquisitions
            .first()
            .map(|acquisition| acquisition.received_at.clone())
            .unwrap_or_else(|| "0".into());
        let mut legacy = source_version(
            &info.sha256,
            info.bytes,
            &info.original_name,
            &info.asset,
            &info.format,
            &received_at,
            if info.semantic_state == "complete" {
                "complete"
            } else {
                "pending"
            },
            None,
        );
        legacy.coverage = if info.extraction == ExtractionState::TextPreserved
            && info.semantic_state == "complete"
        {
            "complete".into()
        } else {
            "incomplete".into()
        };
        info.current_version_id = (info.semantic_state == "complete").then(|| info.sha256.clone());
        info.pending_version_id = (info.semantic_state != "complete"
            && info.extraction == ExtractionState::TextPreserved)
            .then(|| info.sha256.clone());
        info.versions_seen.push(legacy);
    }
    bind_legacy_audio_version(
        &mut info.audio_processing,
        &info.versions_seen,
        info.current_version_id
            .as_deref()
            .or(info.pending_version_id.as_deref()),
    );
    bind_legacy_audio_version(
        &mut info.pending_audio_processing,
        &info.versions_seen,
        info.pending_version_id
            .as_deref()
            .or(info.current_version_id.as_deref()),
    );
    let knowledge_pages = info.knowledge_pages.clone();
    Ok(SourcePage {
        disk_markdown: markdown.clone(),
        info,
        markdown,
        body,
        knowledge_pages,
    })
}

fn bind_legacy_audio_version(
    audio: &mut Option<AudioProcessingInfo>,
    versions: &[SourceVersion],
    version_id: Option<&str>,
) {
    if let Some(audio) = audio
        .as_mut()
        .filter(|audio| audio.source_version_id.is_none())
    {
        if let Some(version) = versions.iter().find(|version| {
            Some(version.source_version_id.as_str()) == version_id
                && is_timed_media_format(&version.format)
        }) {
            audio.source_version_id = Some(version.source_version_id.clone());
        }
    }
}

fn sync_directory(path: &Path) -> Result<()> {
    File::open(path)?.sync_all()?;
    Ok(())
}

fn validate_relative_collection_path(path: &Path) -> Result<()> {
    if path.as_os_str().is_empty()
        || path.is_absolute()
        || path
            .components()
            .any(|component| !matches!(component, std::path::Component::Normal(_)))
    {
        return Err(GardenError::Invalid(
            "A publication path is outside the collection.".into(),
        ));
    }
    Ok(())
}

fn validate_relative_staging_path(path: &Path) -> Result<()> {
    validate_relative_collection_path(path)?;
    if path.components().next() != Some(std::path::Component::Normal("files".as_ref())) {
        return Err(GardenError::Invalid(
            "A publication staging path is invalid.".into(),
        ));
    }
    Ok(())
}

fn video_extraction_detail(media: &MediaInfo, replacement: bool) -> String {
    let lead = if replacement {
        "The changed video original is retained as a new source version. Its speech and frame evidence are reset and queued for bounded processing; nothing from a different source version is reused."
    } else {
        "The exact video original is retained. Bounded local processing is queued in resumable time windows: speech uses the pinned local Whisper model, and sampled frames use local OCR and an uncertain classifier."
    };
    let mut notes = Vec::new();
    if !media.audio.present {
        notes.push("The container has no audio track, so no speech evidence exists; visual evidence is still processed.");
    } else if !media.audio.decodable {
        notes.push("The audio track could not be decoded; visual evidence is still processed.");
    }
    if !media.video.decodable {
        notes.push(
            "The first video sample could not be decoded; frame evidence may be unavailable.",
        );
    }
    if media.video.variable_frame_rate == Some(true) {
        notes
            .push("Frame timing varies; frames are sampled by presentation time, not frame count.");
    }
    if notes.is_empty() {
        lead.into()
    } else {
        format!("{lead} {}", notes.join(" "))
    }
}

fn video_coverage(media: &MediaInfo) -> Vec<CoveragePart> {
    let visual = if !media.video.present {
        (
            CoverageStatus::Unsupported,
            "The container has no video track.".to_owned(),
        )
    } else if !media.video.decodable {
        (
            CoverageStatus::Failed,
            format!(
                "The video track could not be decoded: {}",
                media.video.detail
            ),
        )
    } else {
        (
            CoverageStatus::Partial,
            format!(
                "{}×{} {} video{}. Frames are sampled at bounded intervals; intervals between samples and unrecognized visual content are not examined, and no identity or capture date is established.",
                media.video.width.unwrap_or(0),
                media.video.height.unwrap_or(0),
                media.video.codec,
                if media.video.variable_frame_rate == Some(true) { " with variable frame timing" } else { "" }
            ),
        )
    };
    let speech = if !media.audio.present {
        (
            CoverageStatus::Unsupported,
            "The container has no audio track; no speech evidence exists.".to_owned(),
        )
    } else if !media.audio.decodable {
        (
            CoverageStatus::Failed,
            format!(
                "The audio track could not be decoded: {}",
                media.audio.detail
            ),
        )
    } else {
        (
            CoverageStatus::Partial,
            "Automatic transcription is not complete or word-for-word verified; speaker identity, silence, noise and overlap are not established.".to_owned(),
        )
    };
    vec![
        CoveragePart {
            scope: CoverageScope::VideoFrames,
            status: visual.0,
            source_location: Some("sampled frame times".into()),
            detail: visual.1,
        },
        CoveragePart {
            scope: CoverageScope::AudioRecording,
            status: speech.0,
            source_location: Some("audio track timeline".into()),
            detail: speech.1,
        },
    ]
}

/// Evidence gathered for one resumable window; attached only when the window resolves.
#[derive(Default)]
struct WindowVisuals {
    start_ms: u64,
    end_ms: u64,
    frames: Vec<VideoFrameEvidence>,
    gaps: Vec<MediaGap>,
}

fn attach_window_visuals(audio: &mut AudioProcessingInfo, visuals: WindowVisuals) {
    let (start, end) = (visuals.start_ms, visuals.end_ms);
    audio
        .frames
        .retain(|frame| frame.requested_ms < start || frame.requested_ms >= end);
    for frame in visuals.frames {
        // Keyframe tolerance can map two requests to one decoded frame; it is one observation.
        if !audio
            .frames
            .iter()
            .any(|known| known.time_ms == frame.time_ms)
        {
            audio.frames.push(frame);
        }
    }
    audio
        .frames
        .sort_by_key(|frame| (frame.time_ms, frame.requested_ms));
    audio
        .gaps
        .retain(|gap| !(gap.track == "video" && gap.start_ms >= start && gap.start_ms < end));
    audio.gaps.extend(visuals.gaps);
    audio
        .gaps
        .sort_by_key(|gap| (gap.start_ms, gap.track.clone()));
}

/// Mirrors the audio completion rules: a first acquisition with no recognized evidence has no
/// knowledge to form, and a replacement without evidence stays unpublished.
fn settle_completed_media(
    page: &mut SourcePage,
    version_id: &str,
    replacement: bool,
    complete: bool,
    no_evidence: bool,
) {
    if complete && no_evidence {
        if replacement {
            page.info.update_status = Some("pending".into());
            page.info.semantic_error = Some("The replacement media was examined, but no speech passage or frame evidence was recognized. This does not prove silence or emptiness; the prior published evidence and original remain current, and the exact replacement original is retained as an unpublished version.".into());
        } else {
            page.info.current_version_id = Some(version_id.to_owned());
            page.info.pending_version_id = None;
            page.info.update_status = None;
            page.info.semantic_state = "unavailable".into();
            promote_candidate_audio(&mut page.info, version_id);
        }
    } else if complete {
        page.info.semantic_state = "pending".into();
    }
}

const VIDEO_FRAME_INTERVAL_MS: u64 = 3_000;

fn stable_frame_id(version_id: &str, requested_ms: u64) -> String {
    let mut digest = Sha256::new();
    digest.update(version_id.as_bytes());
    digest.update(requested_ms.to_be_bytes());
    format!("video-frame-{}", hex::encode(digest.finalize()))
}

#[cfg(test)]
mod source_version_stage_tests {
    use super::*;

    fn fixture() -> (tempfile::TempDir, Application, PathBuf, String, String) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("collection");
        let mut app = Application::open(&root).unwrap();
        let mut first = None;
        for number in 0..3 {
            let path = temp.path().join(format!("source-{number}.txt"));
            fs::write(&path, format!("Retained orchard observation {number}.")).unwrap();
            let source = app.import_source(&path, AcquisitionMethod::Picker).unwrap();
            if first.is_none() {
                first = Some((
                    source.info.source_id.clone(),
                    source.info.versions_seen[0].source_version_id.clone(),
                ));
            }
        }
        let (source_id, version_id) = first.unwrap();
        (temp, app, root, source_id, version_id)
    }

    fn update_version_format(app: &Application, source_id: &str, value: &str) {
        let path = app.page_path(source_id).unwrap();
        let mut page = read_page(&path).unwrap();
        page.info.versions_seen[0].format = value.into();
        app.write_source_page(&mut page).unwrap();
    }

    #[test]
    fn interrupted_source_summaries_remain_hidden_until_resume() {
        let (_temp, mut app, root, source_id, _version_id) = fixture();
        let old: String = app
            .index
            .query_row(
                "SELECT summary FROM sources WHERE source_id=?1",
                [&source_id],
                |row| row.get(0),
            )
            .unwrap();
        let path = app.page_path(&source_id).unwrap();
        let mut page = read_page(&path).unwrap();
        page.info.title = "Changed owner title".into();
        app.write_source_page(&mut page).unwrap();
        app.interrupt_source_summaries_after_batch = true;
        assert!(
            app.rebuild_index().is_err(),
            "an incomplete source-summary generation must stay hidden"
        );
        let live: String = app
            .index
            .query_row(
                "SELECT summary FROM sources WHERE source_id=?1",
                [&source_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(live, old);
        let (count, complete): (i64, i64) = app
            .index
            .query_row(
                "SELECT (SELECT count(*) FROM rebuild_source_summaries_stage), complete FROM rebuild_source_versions_progress WHERE singleton=1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!((count, complete), (3, 0));
        drop(app);
        let reopened = Application::open(root).unwrap();
        let summary: String = reopened
            .index
            .query_row(
                "SELECT summary FROM sources WHERE source_id=?1",
                [&source_id],
                |row| row.get(0),
            )
            .unwrap();
        let summary: SourceSummary = serde_json::from_str(&summary).unwrap();
        assert_eq!(summary.title, "Changed owner title");
    }

    #[test]
    fn interrupted_source_versions_keep_live_rows_until_resume() {
        let (_temp, mut app, root, source_id, version_id) = fixture();
        let old_format: String = app
            .index
            .query_row(
                "SELECT format FROM source_versions WHERE source_id=?1 AND source_version_id=?2",
                params![source_id, version_id],
                |row| row.get(0),
            )
            .unwrap();
        update_version_format(&app, &source_id, "updated-format");
        app.interrupt_source_versions_after_batch = true;
        assert!(
            app.rebuild_index().is_err(),
            "an interrupted source-version stage must not publish"
        );
        let live_format: String = app
            .index
            .query_row(
                "SELECT format FROM source_versions WHERE source_id=?1 AND source_version_id=?2",
                params![source_id, version_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(live_format, old_format);
        let (count, complete): (i64, i64) = app.index.query_row("SELECT (SELECT count(*) FROM rebuild_source_versions_stage), complete FROM rebuild_source_versions_progress WHERE singleton=1", [], |row| Ok((row.get(0)?, row.get(1)?))).unwrap();
        assert_eq!((count, complete), (1, 0));
        drop(app);
        let reopened = Application::open(&root).unwrap();
        let format: String = reopened
            .index
            .query_row(
                "SELECT format FROM source_versions WHERE source_id=?1 AND source_version_id=?2",
                params![source_id, version_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(format, "updated-format");
    }

    #[test]
    fn changed_and_corrupt_source_version_checkpoints_are_rebuilt() {
        for damage in ["changed", "negative", "large", "missing", "altered"] {
            let (_temp, mut app, root, source_id, version_id) = fixture();
            update_version_format(&app, &source_id, "first-format");
            app.interrupt_source_versions_after_batch = true;
            assert!(app.rebuild_index().is_err());
            if damage == "changed" {
                update_version_format(&app, &source_id, "latest-format");
            }
            drop(app);
            let connection = Connection::open(root.join(".derived/lookup.sqlite")).unwrap();
            match damage {
                "negative" => {
                    connection
                        .execute(
                            "UPDATE rebuild_source_versions_progress SET source_cursor=-1",
                            [],
                        )
                        .unwrap();
                }
                "large" => {
                    connection
                        .execute(
                            "UPDATE rebuild_source_versions_progress SET source_cursor=999999",
                            [],
                        )
                        .unwrap();
                }
                "missing" => {
                    connection
                        .execute("DELETE FROM rebuild_source_versions_stage", [])
                        .unwrap();
                }
                "altered" => {
                    connection
                        .execute(
                            "UPDATE rebuild_source_versions_stage SET format='forged'",
                            [],
                        )
                        .unwrap();
                }
                "changed" => {}
                _ => unreachable!(),
            }
            drop(connection);
            let reopened = Application::open(&root).unwrap();
            let format: String = reopened.index.query_row("SELECT format FROM source_versions WHERE source_id=?1 AND source_version_id=?2", params![source_id,version_id], |row| row.get(0)).unwrap();
            assert_eq!(
                format,
                if damage == "changed" {
                    "latest-format"
                } else {
                    "first-format"
                },
                "damage: {damage}"
            );
        }
    }

    #[test]
    fn duplicate_versions_preserve_last_format() {
        let (_temp, mut app, _root, source_id, version_id) = fixture();
        let path = app.page_path(&source_id).unwrap();
        let mut page = read_page(&path).unwrap();
        page.info.versions_seen[0].format = "z-format".into();
        let mut duplicate = page.info.versions_seen[0].clone();
        duplicate.format = "a-format".into();
        page.info.versions_seen.push(duplicate);
        app.write_source_page(&mut page).unwrap();
        app.rebuild_index().unwrap();
        let format: String = app
            .index
            .query_row(
                "SELECT format FROM source_versions WHERE source_id=?1 AND source_version_id=?2",
                params![source_id, version_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(format, "a-format");
    }

    #[test]
    fn corrupt_completed_source_versions_are_not_published() {
        let (_temp, mut app, _root, source_id, version_id) = fixture();
        update_version_format(&app, &source_id, "expected-format");
        app.rebuild_index().unwrap();
        app.index
            .execute(
                "UPDATE rebuild_source_versions_stage SET format='forged'",
                [],
            )
            .unwrap();
        app.rebuild_index().unwrap();
        let format: String = app
            .index
            .query_row(
                "SELECT format FROM source_versions WHERE source_id=?1 AND source_version_id=?2",
                params![source_id, version_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(format, "expected-format");
    }

    #[test]
    fn changed_source_after_staging_rejects_the_final_index() {
        let (_temp, mut app, _root, source_id, version_id) = fixture();
        let old_format: String = app
            .index
            .query_row(
                "SELECT format FROM source_versions WHERE source_id=?1 AND source_version_id=?2",
                params![source_id, version_id],
                |row| row.get(0),
            )
            .unwrap();
        let path = app.page_path(&source_id).unwrap();
        let publication_root = app.root.clone();
        app.before_source_version_indexing = Some(Box::new(move || {
            let mut page = read_page(&path).unwrap();
            page.info.versions_seen[0].format = "late-format".into();
            commit_publication(
                &publication_root,
                vec![(
                    path.clone(),
                    serialize_page(&page.info, &page.body).unwrap().into_bytes(),
                )],
                &HashMap::from([(path.clone(), page.disk_markdown.as_bytes().to_vec())]),
                None,
            )
            .unwrap();
        }));
        assert!(app.rebuild_index().is_err());
        let format: String = app
            .index
            .query_row(
                "SELECT format FROM source_versions WHERE source_id=?1 AND source_version_id=?2",
                params![source_id, version_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(format, old_format);
        app.rebuild_index().unwrap();
        let format: String = app
            .index
            .query_row(
                "SELECT format FROM source_versions WHERE source_id=?1 AND source_version_id=?2",
                params![source_id, version_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(format, "late-format");
    }

    #[test]
    fn stage_corrupted_after_validation_rejects_the_final_index() {
        let (_temp, mut app, root, source_id, version_id) = fixture();
        let old_format: String = app
            .index
            .query_row(
                "SELECT format FROM source_versions WHERE source_id=?1 AND source_version_id=?2",
                params![source_id, version_id],
                |row| row.get(0),
            )
            .unwrap();
        let database = root.join(".derived/lookup.sqlite");
        app.before_source_version_indexing = Some(Box::new(move || {
            let connection = Connection::open(database).unwrap();
            connection
                .execute(
                    "UPDATE rebuild_source_versions_stage SET format='forged'",
                    [],
                )
                .unwrap();
        }));
        assert!(app.rebuild_index().is_err());
        let format: String = app
            .index
            .query_row(
                "SELECT format FROM source_versions WHERE source_id=?1 AND source_version_id=?2",
                params![source_id, version_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(format, old_format);
        app.rebuild_index().unwrap();
    }

    #[test]
    fn source_becoming_unreadable_after_staging_rejects_the_final_index() {
        let (_temp, mut app, _root, source_id, version_id) = fixture();
        let old_format: String = app
            .index
            .query_row(
                "SELECT format FROM source_versions WHERE source_id=?1 AND source_version_id=?2",
                params![source_id, version_id],
                |row| row.get(0),
            )
            .unwrap();
        let path = app
            .source_dir(&source_id)
            .unwrap()
            .join("acquisitions/corrupt.md");
        let target = path.clone();
        app.before_source_version_indexing = Some(Box::new(move || {
            fs::create_dir_all(target.parent().unwrap()).unwrap();
            fs::write(target, "---\nmethod: [broken\n---\n").unwrap();
        }));
        assert!(app.rebuild_index().is_err());
        let format: String = app
            .index
            .query_row(
                "SELECT format FROM source_versions WHERE source_id=?1 AND source_version_id=?2",
                params![source_id, version_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(format, old_format);
        fs::remove_file(path).unwrap();
        app.rebuild_index().unwrap();
    }

    #[test]
    fn source_changed_after_final_loop_rejects_the_index() {
        let (_temp, mut app, _root, source_id, version_id) = fixture();
        let old_format: String = app
            .index
            .query_row(
                "SELECT format FROM source_versions WHERE source_id=?1 AND source_version_id=?2",
                params![source_id, version_id],
                |row| row.get(0),
            )
            .unwrap();
        let path = app.page_path(&source_id).unwrap();
        let publication_root = app.root.clone();
        app.before_final_source_validation = Some(Box::new(move || {
            let mut page = read_page(&path).unwrap();
            page.info.versions_seen[0].format = "later-format".into();
            commit_publication(
                &publication_root,
                vec![(
                    path.clone(),
                    serialize_page(&page.info, &page.body).unwrap().into_bytes(),
                )],
                &HashMap::from([(path.clone(), page.disk_markdown.as_bytes().to_vec())]),
                None,
            )
            .unwrap();
        }));
        assert!(app.rebuild_index().is_err());
        let format: String = app
            .index
            .query_row(
                "SELECT format FROM source_versions WHERE source_id=?1 AND source_version_id=?2",
                params![source_id, version_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(format, old_format);
        app.rebuild_index().unwrap();
        let format: String = app
            .index
            .query_row(
                "SELECT format FROM source_versions WHERE source_id=?1 AND source_version_id=?2",
                params![source_id, version_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(format, "later-format");
    }

    #[test]
    fn source_changed_immediately_before_commit_rejects_the_index() {
        let (_temp, mut app, _root, source_id, version_id) = fixture();
        let old_format: String = app
            .index
            .query_row(
                "SELECT format FROM source_versions WHERE source_id=?1 AND source_version_id=?2",
                params![source_id, version_id],
                |row| row.get(0),
            )
            .unwrap();
        let path = app.page_path(&source_id).unwrap();
        let publication_root = app.root.clone();
        app.before_source_index_commit = Some(Box::new(move || {
            let mut page = read_page(&path).unwrap();
            page.info.versions_seen[0].format = "last-moment-format".into();
            commit_publication(
                &publication_root,
                vec![(
                    path.clone(),
                    serialize_page(&page.info, &page.body).unwrap().into_bytes(),
                )],
                &HashMap::from([(path.clone(), page.disk_markdown.as_bytes().to_vec())]),
                None,
            )
            .unwrap();
        }));
        assert!(app.rebuild_index().is_err());
        let format: String = app
            .index
            .query_row(
                "SELECT format FROM source_versions WHERE source_id=?1 AND source_version_id=?2",
                params![source_id, version_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(format, old_format);
        app.rebuild_index().unwrap();
        let format: String = app
            .index
            .query_row(
                "SELECT format FROM source_versions WHERE source_id=?1 AND source_version_id=?2",
                params![source_id, version_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(format, "last-moment-format");
    }

    #[test]
    fn source_becoming_readable_after_staging_rejects_the_final_index() {
        let (_temp, mut app, _root, source_id, version_id) = fixture();
        let old_format: String = app
            .index
            .query_row(
                "SELECT format FROM source_versions WHERE source_id=?1 AND source_version_id=?2",
                params![source_id, version_id],
                |row| row.get(0),
            )
            .unwrap();
        let path = app.page_path(&source_id).unwrap();
        let original = fs::read(&path).unwrap();
        let publication_root = app.root.clone();
        commit_publication(
            &publication_root,
            vec![(path.clone(), b"---\nschema: [broken\n---\n".to_vec())],
            &HashMap::from([(path.clone(), original.clone())]),
            None,
        )
        .unwrap();
        app.before_source_version_indexing = Some(Box::new(move || {
            commit_publication(
                &publication_root,
                vec![(path.clone(), original)],
                &HashMap::new(),
                None,
            )
            .unwrap();
        }));
        assert!(app.rebuild_index().is_err());
        let format: String = app
            .index
            .query_row(
                "SELECT format FROM source_versions WHERE source_id=?1 AND source_version_id=?2",
                params![source_id, version_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(format, old_format);
        app.rebuild_index().unwrap();
    }

    #[test]
    fn source_directory_added_after_staging_rejects_the_final_index() {
        let (_temp, mut app, root, _source_id, _version_id) = fixture();
        let original_count: i64 = app
            .index
            .query_row("SELECT count(*) FROM source_versions", [], |row| row.get(0))
            .unwrap();
        let added = root.join("sources/new-unreadable-source");
        let target = added.clone();
        app.before_source_version_indexing = Some(Box::new(move || {
            fs::create_dir_all(target).unwrap();
        }));
        assert!(app.rebuild_index().is_err());
        let count: i64 = app
            .index
            .query_row("SELECT count(*) FROM source_versions", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, original_count);
        fs::remove_dir(added).unwrap();
        app.rebuild_index().unwrap();
    }

    #[test]
    fn abrupt_source_version_exit_child() {
        let Some(root) = std::env::var_os("KNOWLEDGE_GARDEN_SOURCE_STAGE_CRASH_FIXTURE") else {
            return;
        };
        let source_id = std::env::var("KNOWLEDGE_GARDEN_SOURCE_STAGE_CRASH_SOURCE").unwrap();
        let mut app = Application::open(PathBuf::from(root)).unwrap();
        update_version_format(&app, &source_id, "crash-format");
        app.interrupt_source_versions_after_batch = true;
        assert!(app.rebuild_index().is_err());
        std::process::exit(77);
    }

    #[test]
    fn abrupt_exit_resumes_source_versions_without_partial_publication() {
        let (_temp, app, root, source_id, version_id) = fixture();
        let old_format: String = app
            .index
            .query_row(
                "SELECT format FROM source_versions WHERE source_id=?1 AND source_version_id=?2",
                params![source_id, version_id],
                |row| row.get(0),
            )
            .unwrap();
        drop(app);
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "application::source_version_stage_tests::abrupt_source_version_exit_child",
            ])
            .env("KNOWLEDGE_GARDEN_SOURCE_STAGE_CRASH_FIXTURE", &root)
            .env("KNOWLEDGE_GARDEN_SOURCE_STAGE_CRASH_SOURCE", &source_id)
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(77));
        let connection = Connection::open(root.join(".derived/lookup.sqlite")).unwrap();
        let live_format: String = connection
            .query_row(
                "SELECT format FROM source_versions WHERE source_id=?1 AND source_version_id=?2",
                params![source_id, version_id],
                |row| row.get(0),
            )
            .unwrap();
        let complete: i64 = connection
            .query_row(
                "SELECT complete FROM rebuild_source_versions_progress WHERE singleton=1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(live_format, old_format);
        assert_eq!(complete, 0);
        drop(connection);
        let reopened = Application::open(&root).unwrap();
        let format: String = reopened
            .index
            .query_row(
                "SELECT format FROM source_versions WHERE source_id=?1 AND source_version_id=?2",
                params![source_id, version_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(format, "crash-format");
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn non_utf8_collection_path_uses_existing_source_version_index() {
        use std::{ffi::OsString, os::unix::ffi::OsStringExt};
        let temp = tempfile::tempdir().unwrap();
        let root = temp
            .path()
            .join(OsString::from_vec(b"collection-\xff".to_vec()));
        let input = temp.path().join("source.txt");
        fs::write(&input, "retained source").unwrap();
        let mut app = Application::open(&root).unwrap();
        let source = app.import_source(input, AcquisitionMethod::Picker).unwrap();
        app.rebuild_index().unwrap();
        let count: i64 = app
            .index
            .query_row(
                "SELECT count(*) FROM source_versions WHERE source_id=?1",
                [&source.info.source_id],
                |row| row.get(0),
            )
            .unwrap();
        assert!(count > 0);
    }
}

#[cfg(test)]
mod page_lookup_stage_tests {
    use super::*;

    fn staged_fixture() -> (tempfile::TempDir, Application, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("collection");
        let source = temp.path().join("notes.txt");
        fs::write(&source, "A retained orchard observation.").unwrap();
        let mut app = Application::open(&root).unwrap();
        let imported = app
            .import_source(&source, AcquisitionMethod::Picker)
            .unwrap();
        let pages = root.join("pages");
        fs::create_dir_all(&pages).unwrap();
        for number in 0..3 {
            let header = KnowledgePageHeader {
                schema: 1,
                page_id: format!("page-stage-{number}"),
                source_id: imported.info.source_id.clone(),
                title: format!("Stage {number}"),
                kind: "entity".into(),
                evidence: EvidenceLocation {
                    quote: "orchard".into(),
                    byte_start: 0,
                    byte_end: 7,
                    line_start: 1,
                    line_end: 1,
                    origin: "text".into(),
                    qualifier: None,
                    offset_basis: EvidenceOffsetBasis::PreservedText,
                    source_location: None,
                },
                facts: Vec::new(),
                relationships: Vec::new(),
                tags: Vec::new(),
                owner_content: Vec::new(),
                uninterpreted_owner_edits: Vec::new(),
                owner_metadata: Default::default(),
                external_edit_status: None,
            };
            let yaml = serde_yaml_ng::to_string(&header).unwrap();
            let destination = app.root.join("pages").join(format!("{number}.md"));
            commit_publication(
                &app.root,
                vec![(
                    destination,
                    format!("---\n{yaml}---\n\n# Owner\n").into_bytes(),
                )],
                &HashMap::new(),
                None,
            )
            .unwrap();
        }
        (temp, app, root)
    }

    #[test]
    fn xlsx_evidence_infers_sheet_cell_locator_and_office_basis() {
        let text = "[XLSX sheet \"Field notes\" cell B1; channel=cell] River Delta";
        let start = text.find("River Delta").unwrap();
        let draft = EvidenceDraft {
            quote: "River Delta".into(),
            byte_start: start,
            byte_end: start + "River Delta".len(),
            origin: "table_cell".into(),
            qualifier: None,
            offset_basis: None,
            source_location: None,
        };
        let location = validate_evidence(text, &draft).unwrap();
        assert_eq!(
            location.source_location.as_deref(),
            Some("XLSX sheet \"Field notes\" cell B1; channel=cell")
        );
        assert!(matches!(
            location.offset_basis,
            EvidenceOffsetBasis::ExtractedOfficeProjection
        ));
    }

    #[test]
    fn page_lookup_inventory_excludes_both_copies_of_an_ambiguous_identity() {
        let (_temp, mut app, _) = staged_fixture();
        let root = app.root.clone();
        let duplicate = fs::read(root.join("pages/1.md")).unwrap();
        // Simulate two conflicting trusted records left by an interrupted
        // migration. Ordinary publication resolves the existing identity.
        let relative = Path::new("pages/also-1.md");
        fs::write(root.join(relative), &duplicate).unwrap();
        trusted_pages::record(&root, relative, &duplicate).unwrap();
        let inventory = index_stage::PageInventory::scan(&app).unwrap();
        let paths = inventory.iter().collect::<Result<Vec<_>>>().unwrap();
        assert_eq!(
            paths,
            vec![root.join("pages/0.md"), root.join("pages/2.md")]
        );
        app.rebuild_index().unwrap();
        assert!(app.open_knowledge_page("page-stage-1").is_err());
        assert_eq!(fs::read(root.join("pages/1.md")).unwrap(), duplicate);
        assert_eq!(fs::read(root.join("pages/also-1.md")).unwrap(), duplicate);
    }

    #[test]
    fn corrupt_page_lookup_checkpoints_are_rebuilt() {
        for damage in ["negative", "large", "missing", "altered"] {
            let (_temp, mut app, root) = staged_fixture();
            app.interrupt_page_lookup_after_batch = true;
            assert!(app.rebuild_index().is_err());
            drop(app);
            let connection = Connection::open(root.join(".derived/lookup.sqlite")).unwrap();
            match damage {
                "negative" => connection
                    .execute("UPDATE rebuild_page_lookup_progress SET cursor=-1", [])
                    .unwrap(),
                "large" => connection
                    .execute("UPDATE rebuild_page_lookup_progress SET cursor=999999", [])
                    .unwrap(),
                "missing" => connection
                    .execute("DELETE FROM rebuild_page_lookup_stage", [])
                    .unwrap(),
                "altered" => connection
                    .execute("UPDATE rebuild_page_lookup_stage SET page_id='forged'", [])
                    .unwrap(),
                _ => unreachable!(),
            };
            drop(connection);
            let reopened = Application::open(&root).unwrap();
            let count: i64 = reopened
                .index
                .query_row(
                    "SELECT count(*) FROM knowledge_pages WHERE page_id LIKE 'page-stage-%'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(count, 3, "a damaged checkpoint must be rebuilt: {damage}");
            let forged: bool = reopened
                .index
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM knowledge_pages WHERE page_id='forged')",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(!forged);
        }
    }

    #[test]
    fn corrupt_completed_page_lookup_is_not_used() {
        let (_temp, mut app, _root) = staged_fixture();
        app.rebuild_index().unwrap();
        app.index.execute("UPDATE rebuild_page_lookup_stage SET page_id='forged' WHERE path=(SELECT path FROM rebuild_page_lookup_stage LIMIT 1)", []).unwrap();
        app.rebuild_index().unwrap();
        let count: i64 = app
            .index
            .query_row(
                "SELECT count(*) FROM knowledge_pages WHERE page_id LIKE 'page-stage-%'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 3);
        let forged: bool = app
            .index
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM knowledge_pages WHERE page_id='forged')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!forged);
    }

    #[test]
    fn changed_paths_and_duplicate_identities_invalidate_a_partial_lookup() {
        let (_temp, mut app, root) = staged_fixture();
        app.interrupt_page_lookup_after_batch = true;
        assert!(app.rebuild_index().is_err());
        drop(app);
        let pages = root.join("pages");
        fs::copy(pages.join("0.md"), pages.join("duplicate.md")).unwrap();
        fs::rename(pages.join("1.md"), pages.join("moved.md")).unwrap();
        let reopened = Application::open(&root).unwrap();
        assert_eq!(
            reopened
                .open_knowledge_page("page-stage-0")
                .unwrap()
                .page_id,
            "page-stage-0"
        );
        assert_eq!(
            reopened
                .open_knowledge_page("page-stage-1")
                .unwrap()
                .page_id,
            "page-stage-1"
        );
        assert!(pages.join("duplicate.md").exists());
        assert!(pages.join("moved.md").exists());
    }

    #[test]
    fn abrupt_page_lookup_exit_child() {
        let Some(root) = std::env::var_os("KNOWLEDGE_GARDEN_STAGE_CRASH_FIXTURE") else {
            return;
        };
        let root = PathBuf::from(root);
        let mut app = Application::open(&root).unwrap();
        let pages = root.join("pages");
        let page = fs::read_to_string(pages.join("0.md")).unwrap();
        commit_publication(
            &app.root,
            vec![(
                app.root.join("pages/3.md"),
                page.replace("page-stage-0", "page-stage-3").into_bytes(),
            )],
            &HashMap::new(),
            None,
        )
        .unwrap();
        app.interrupt_page_lookup_after_batch = true;
        assert!(app.rebuild_index().is_err());
        std::process::exit(77);
    }

    #[test]
    fn abrupt_exit_resumes_page_lookup_without_publishing_partial_index() {
        let (_temp, mut app, root) = staged_fixture();
        app.rebuild_index().unwrap();
        drop(app);
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "application::page_lookup_stage_tests::abrupt_page_lookup_exit_child",
            ])
            .env("KNOWLEDGE_GARDEN_STAGE_CRASH_FIXTURE", &root)
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(77));
        let connection = Connection::open(root.join(".derived/lookup.sqlite")).unwrap();
        let visible: bool = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM knowledge_pages WHERE page_id='page-stage-3')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let (cursor, complete): (i64, i64) = connection
            .query_row(
                "SELECT cursor,complete FROM rebuild_page_lookup_progress WHERE singleton=1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert!(!visible, "an incomplete staged page must not be published");
        assert_eq!((cursor, complete), (1, 0));
        drop(connection);
        let reopened = Application::open(&root).unwrap();
        let visible: bool = reopened
            .index
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM knowledge_pages WHERE page_id='page-stage-3')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(visible);
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn non_utf8_page_path_uses_existing_lookup() {
        use std::{ffi::OsString, os::unix::ffi::OsStringExt};
        let (_temp, mut app, root) = staged_fixture();
        let pages = root.join("pages");
        let moved = pages.join(OsString::from_vec(b"owner-\xff.md".to_vec()));
        fs::rename(pages.join("0.md"), moved).unwrap();
        app.rebuild_index().unwrap();
        assert_eq!(
            app.open_knowledge_page("page-stage-0").unwrap().page_id,
            "page-stage-0"
        );
    }

    #[test]
    fn interrupted_page_lookup_stays_hidden_and_resumes_after_reopen() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("collection");
        let source = temp.path().join("notes.txt");
        fs::write(&source, "A retained orchard observation.").unwrap();
        let mut app = Application::open(&root).unwrap();
        let imported = app
            .import_source(&source, AcquisitionMethod::Picker)
            .unwrap();
        let pages = root.join("pages");
        fs::create_dir_all(&pages).unwrap();
        for number in 0..3 {
            let header = KnowledgePageHeader {
                schema: 1,
                page_id: format!("page-stage-{number}"),
                source_id: imported.info.source_id.clone(),
                title: format!("Stage {number}"),
                kind: "entity".into(),
                evidence: EvidenceLocation {
                    quote: "orchard".into(),
                    byte_start: 0,
                    byte_end: 7,
                    line_start: 1,
                    line_end: 1,
                    origin: "text".into(),
                    qualifier: None,
                    offset_basis: EvidenceOffsetBasis::PreservedText,
                    source_location: None,
                },
                facts: Vec::new(),
                relationships: Vec::new(),
                tags: Vec::new(),
                owner_content: Vec::new(),
                uninterpreted_owner_edits: Vec::new(),
                owner_metadata: Default::default(),
                external_edit_status: None,
            };
            let yaml = serde_yaml_ng::to_string(&header).unwrap();
            let destination = app.root.join("pages").join(format!("{number}.md"));
            commit_publication(
                &app.root,
                vec![(
                    destination,
                    format!("---\n{yaml}---\n\n# Owner\n").into_bytes(),
                )],
                &HashMap::new(),
                None,
            )
            .unwrap();
        }
        app.interrupt_page_lookup_after_batch = true;
        assert!(
            app.rebuild_index().is_err(),
            "an interrupted lookup must not be published"
        );
        let stage_rows: i64 = app
            .index
            .query_row(
                "SELECT count(*) FROM rebuild_page_lookup_stage",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stage_rows, 1);
        let complete: i64 = app
            .index
            .query_row(
                "SELECT complete FROM rebuild_page_lookup_progress WHERE singleton=1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(complete, 0);
        assert!(app
            .search_pages(PageSearchRequest {
                query: "orchard".into(),
                ..Default::default()
            })
            .unwrap()
            .pages
            .iter()
            .any(|page| page.source_id == imported.info.source_id));
        drop(app);
        let connection = Connection::open(root.join(".derived/lookup.sqlite")).unwrap();
        connection.execute_batch("CREATE TRIGGER preserve_staged_row BEFORE INSERT ON rebuild_page_lookup_stage WHEN EXISTS (SELECT 1 FROM rebuild_page_lookup_stage WHERE generation=NEW.generation AND path=NEW.path) BEGIN SELECT RAISE(ABORT, 'completed stage row was rewritten'); END;").unwrap();
        drop(connection);
        let mut reopened = Application::open(&root).unwrap();
        let complete: i64 = reopened
            .index
            .query_row(
                "SELECT complete FROM rebuild_page_lookup_progress WHERE singleton=1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(complete, 1);
        assert!(reopened
            .search_pages(PageSearchRequest {
                query: "orchard".into(),
                ..Default::default()
            })
            .unwrap()
            .pages
            .iter()
            .any(|page| page.source_id == imported.info.source_id));
    }
}

#[cfg(test)]
mod startup_url_recovery_tests {
    use super::*;
    #[test]
    fn symlinked_url_record_is_rejected_without_touching_target() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("collection");
        let app = Application::open(&root).unwrap();
        let status = UrlAcquisitionStatus {
            url: "https://example.invalid/owner".into(),
            attempts: 1,
            state: "processing".into(),
            retry_at: None,
            last_error: String::new(),
            previous_source_available: false,
        };
        let target = temp.path().join("outside.json");
        let bytes = serde_json::to_vec(&status).unwrap();
        fs::write(&target, &bytes).unwrap();
        let path = app.url_status_path(&status.url);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        symlink(&target, &path).unwrap();
        drop(app);
        let mut app = Application::open_pending_with_all_providers_and_meaning_assets(
            &root,
            Arc::new(UnavailableProvider),
            Arc::new(LocalExtractor),
            Arc::new(NativeAudioProcessor),
            None::<&Path>,
        )
        .unwrap();
        let mut rejected = false;
        for _ in 0..100 {
            match app.recover_interrupted_url_step(false) {
                Err(_) => {
                    rejected = true;
                    break;
                }
                Ok(true) => break,
                Ok(false) => (),
            }
        }
        assert!(rejected);
        assert_eq!(fs::read(target).unwrap(), bytes);
    }
    fn pending_job_app(root: &Path) -> Application {
        let mut app = Application::open_pending_with_all_providers_and_meaning_assets(
            root,
            Arc::new(UnavailableProvider),
            Arc::new(LocalExtractor),
            Arc::new(NativeAudioProcessor),
            None::<&Path>,
        )
        .unwrap();
        app.startup_storage_prepared = true;
        app.startup_cutover_prepared = true;
        app.startup_external_prepared = true;
        app.startup_reconciled = true;
        app.startup_urls_recovered = true;
        app
    }
    #[test]
    fn replaced_source_directory_stops_job_recovery() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("collection");
        let app = Application::open(&root).unwrap();
        drop(app);
        let outside = temp.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("sentinel"), b"preserved").unwrap();
        fs::rename(root.join("sources"), root.join("old-sources")).unwrap();
        symlink(&outside, root.join("sources")).unwrap();
        let mut app = pending_job_app(&root);
        assert!(app.resume_pending_startup_step().is_err());
        assert_eq!(fs::read(outside.join("sentinel")).unwrap(), b"preserved");
    }
    #[test]
    fn changed_source_directory_stops_an_active_job_cursor() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("collection");
        let app = Application::open(&root).unwrap();
        drop(app);
        fs::create_dir(root.join("sources/first")).unwrap();
        let mut app = pending_job_app(&root);
        assert!(!app.resume_pending_startup_step().unwrap());
        fs::create_dir(root.join("sources/external")).unwrap();
        assert!(app.resume_pending_startup_step().is_err());
        assert!(root.join("sources/external").is_dir());
    }
    #[test]
    fn interrupted_source_child() {
        let Some(root) = std::env::var_os("KG_SOURCE_RECOVERY_FIXTURE") else {
            return;
        };
        let mut app = pending_job_app(Path::new(&root));
        assert!(!app.resume_pending_startup_step().unwrap());
        std::process::exit(87);
    }
    #[test]
    fn interrupted_source_recovery_reenumerates_without_reapplying_attempts() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("collection");
        let mut app = Application::open(&root).unwrap();
        let mut ids = Vec::new();
        for i in 0..5 {
            let input = temp.path().join(format!("source-{i}.txt"));
            fs::write(&input, format!("Source {i} has distinct durable content.")).unwrap();
            ids.push(
                app.import_source(&input, AcquisitionMethod::Picker)
                    .unwrap()
                    .info
                    .source_id,
            );
        }
        assert_eq!(app.claim_due_semantic_jobs_at(5, 1000).unwrap().len(), 5);
        Application::record_controlled_shutdown(&root).unwrap();
        drop(app);
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "application::startup_url_recovery_tests::interrupted_source_child",
            ])
            .env("KG_SOURCE_RECOVERY_FIXTURE", &root)
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(87));
        let mut app = pending_job_app(&root);
        for _ in 0..100 {
            if app.startup_ready_for_finish {
                break;
            }
            assert!(!app.resume_pending_startup_step().unwrap());
        }
        assert!(app.startup_ready_for_finish);
        for id in ids {
            let page = read_page(&app.page_path(&id).unwrap()).unwrap();
            assert_eq!(page.info.semantic_state, "pending");
            assert_eq!(page.info.versions_seen[0].processing_interruptions, 0);
        }
    }
    #[test]
    fn interrupted_child() {
        let Some(root) = std::env::var_os("KG_URL_RECOVERY_FIXTURE") else {
            return;
        };
        let mut app = Application::open_pending_with_all_providers_and_meaning_assets(
            PathBuf::from(root),
            Arc::new(UnavailableProvider),
            Arc::new(LocalExtractor),
            Arc::new(NativeAudioProcessor),
            None::<&Path>,
        )
        .unwrap();
        for _ in 0..1000 {
            if app.recover_interrupted_url_step(false).unwrap() {
                panic!("fixture finished before interruption");
            }
            if !app.startup_url_after.is_empty() {
                std::process::exit(88);
            }
        }
        panic!("fixture did not advance");
    }
    #[test]
    fn interrupted_url_recovery_restarts_without_skipping_records() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("collection");
        let app = Application::open(&root).unwrap();
        for i in 0..20 {
            app.write_url_status(&UrlAcquisitionStatus {
                url: format!("https://example.invalid/{i}"),
                attempts: 1,
                state: "processing".into(),
                retry_at: None,
                last_error: String::new(),
                previous_source_available: false,
            })
            .unwrap();
        }
        drop(app);
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "application::startup_url_recovery_tests::interrupted_child",
            ])
            .env("KG_URL_RECOVERY_FIXTURE", &root)
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(88));
        let mut app = Application::open_pending_with_all_providers_and_meaning_assets(
            &root,
            Arc::new(UnavailableProvider),
            Arc::new(LocalExtractor),
            Arc::new(NativeAudioProcessor),
            None::<&Path>,
        )
        .unwrap();
        let mut done = false;
        for _ in 0..1000 {
            if app.recover_interrupted_url_step(false).unwrap() {
                done = true;
                break;
            }
        }
        assert!(done);
        for i in 0..20 {
            let record = app
                .read_url_status(&format!("https://example.invalid/{i}"))
                .unwrap()
                .unwrap();
            assert_eq!(record.state, "pending");
            assert_eq!(record.attempts, 1);
        }
    }
}

#[cfg(test)]
mod work_scan_tests {
    use super::*;
    #[test]
    fn maintenance_resumes_after_a_full_turn_and_after_a_single_claim() {
        let tmp = tempfile::tempdir().unwrap();
        let sources = tmp.path().join("sources");
        fs::create_dir(&sources).unwrap();
        for i in 0..SOURCE_PROBES_PER_TURN * 3 {
            fs::create_dir(sources.join(i.to_string())).unwrap();
        }
        let mut scan = WorkScan::default();
        let mut all = HashSet::new();
        for budget in [
            1,
            SOURCE_PROBES_PER_TURN,
            SOURCE_PROBES_PER_TURN,
            SOURCE_PROBES_PER_TURN - 1,
        ] {
            let mut seen = HashSet::new();
            for _ in 0..budget {
                let entry = scan.next(tmp.path(), &mut seen).unwrap().unwrap();
                assert!(all.insert(entry.file_name()));
            }
            if budget == SOURCE_PROBES_PER_TURN {
                assert!(scan.next(tmp.path(), &mut seen).unwrap().is_none());
            }
        }
        assert_eq!(all.len(), SOURCE_PROBES_PER_TURN * 3);
        assert!(scan
            .next(tmp.path(), &mut HashSet::new())
            .unwrap()
            .is_some());
    }
}

#[cfg(test)]
#[test]
fn search_lists_distinct_formats_from_current_pages_after_rebuild() {
    let temp = tempfile::tempdir().unwrap();
    let mut app = Application::open(temp.path().join("collection")).unwrap();
    let formats = |app: &mut Application| {
        app.search_pages(PageSearchRequest::default())
            .unwrap()
            .available_formats
    };
    assert!(formats(&mut app).is_empty());
    for name in ["second.txt", "first.md", "third.txt"] {
        let file = temp.path().join(name);
        fs::write(&file, format!("Paddling report in {name}")).unwrap();
        app.import_source(&file, AcquisitionMethod::Picker).unwrap();
    }
    assert_eq!(formats(&mut app), ["md", "txt"]);
    app.rebuild_index().unwrap();
    assert_eq!(formats(&mut app), ["md", "txt"]);
}
