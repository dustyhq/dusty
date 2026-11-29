//! Filesystem reads, writes and directory traversal.

#![forbid(unsafe_code)]

mod icons;
pub use icons::ExplorerIcon;
pub use icons::ExplorerIconColor;
pub use icons::directory_icon;
pub use icons::file_icon;
mod recovery;
pub use recovery::DOCUMENT_BYTE_LIMIT;
pub use recovery::RECOVERY_VERSION;
pub use recovery::RecoveryBase;
pub use recovery::RecoveryBaseSource;
pub use recovery::RecoveryCleanup;
pub use recovery::RecoveryDiscovery;
pub use recovery::RecoveryRecord;
pub use recovery::cleanup_recovery;
pub use recovery::discover_recovery;
pub use recovery::recovery_size_allowed;
pub use recovery::write_recovery;
mod explorer_intent;
pub use explorer_intent::ExplorerIoReply;
pub use explorer_intent::ExplorerSource;
pub use explorer_intent::PreparedExplorerMutation;
mod vfs;
pub use vfs::CheckedResourceIntent;
pub use vfs::DocumentRead;
pub use vfs::ExplorerMutation;
pub use vfs::FileLock;
pub use vfs::PreparedRead;
pub use vfs::PreparedSave;
pub use vfs::RequestId;
pub use vfs::ResourceIntentKind;
pub use vfs::TempTree;
pub use vfs::VfsReply;
pub use vfs::VfsRequest;
pub use vfs::VfsResult;
pub use vfs::VfsWorker;
pub use vfs::WriteExpectation;
pub use vfs::atomic_write;
pub use vfs::atomic_write_with_executable;
pub use vfs::canonicalize;
pub use vfs::checked_atomic_write;
pub use vfs::checked_atomic_write_with_executable;
#[cfg(unix)]
pub use vfs::directory_open_flags;
pub use vfs::is_symlink_error;
pub use vfs::lock_exclusive;
pub use vfs::lock_file;
pub use vfs::open_lock_file;
#[cfg(unix)]
pub use vfs::open_no_symlinks;
pub use vfs::open_path;
pub use vfs::open_read_no_symlinks;
pub use vfs::open_regular_file;
pub use vfs::read_file;
pub use vfs::read_file_bounded;
pub use vfs::read_scoped_file;
pub use vfs::remove_tree;
pub use vfs::sync_directory;
mod project_root;
pub use project_root::PROJECT_ROOT_ANCESTOR_LIMIT;
pub use project_root::PROJECT_ROOT_MARKER_LIMIT;
pub use project_root::ProjectRootResolution;
pub use project_root::ProjectRootStrategy;
pub use project_root::ProjectRootWorker;
mod directory;
pub use directory::DirectoryEntry;
pub use directory::DirectoryEntryKind;
pub use directory::DirectoryListing;
pub use directory::DirectoryWorker;
pub use directory::linked_worktree_repository;
mod watch;
pub use watch::ExplorerDirectoryFingerprint;
pub use watch::ExplorerWatchBatch;
pub use watch::ExplorerWatchEntryFingerprint;
pub use watch::ExplorerWatchEntryKind;
pub use watch::ExplorerWatchError;
pub use watch::ExplorerWatchEvent;
pub use watch::ExplorerWatchId;
pub use watch::ExplorerWatchPolicy;
pub use watch::ExplorerWatchWorker;
pub use watch::diff_explorer_fingerprints;
pub use watch::explorer_directory_fingerprint;
mod workspace_search;
pub use workspace_search::WorkspaceSearchError;
pub use workspace_search::WorkspaceSearchEvent;
pub use workspace_search::WorkspaceSearchMatch;
pub use workspace_search::WorkspaceSearchPolicy;
pub use workspace_search::WorkspaceSearchSummary;
pub use workspace_search::WorkspaceSearchWorker;
pub use workspace_search::workspace_search_walk;
mod error;
pub use error::VfsError;
pub mod workspace_access;
mod workspace_files;
pub use workspace_files::WorkspaceFileEntry;
pub use workspace_files::WorkspaceFileError;
pub use workspace_files::WorkspaceFileEvent;
pub use workspace_files::WorkspaceFilePolicy;
pub use workspace_files::WorkspaceFileSummary;
pub use workspace_files::WorkspaceFileWorker;

#[cfg(test)]
mod tests;

pub use vfs::participating_roots;

pub use vfs::roots_current;

mod root_identity;
pub use root_identity::RootIdentity;
pub use root_identity::file_identity;
pub mod path_encoding;

/// A Unix-style absolute test path such as `/workspace/a.rs`, made absolute on Windows too.
#[cfg(any(test, feature = "test-support"))]
pub fn absolute_test_path(path: &str) -> std::path::PathBuf {
    if cfg!(windows) {
        std::path::PathBuf::from(format!(r"C:{}", path.replace('/', r"\")))
    } else {
        std::path::PathBuf::from(path)
    }
}
