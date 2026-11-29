//! Filesystem operation errors.

use std::io;
use std::path::PathBuf;

use thiserror::Error;

#[derive(Debug, Error)]
pub enum VfsError {
    #[error("cannot {operation} `{}`: {source}", path.display())]
    RootIo {
        operation: &'static str,
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("workspace root is not a directory: {0}")]
    RootNotDirectory(PathBuf),
    #[error("failed to {operation} `{}`: {source}", path.display())]
    Io {
        operation: &'static str,
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("`{}` changed on disk. Use :reload! to open that version or :w! to overwrite it.", .0.display())]
    ExternalModification(PathBuf),
    #[error("Replaced {}, but it changed during the write. The newer draft was kept at {}.", path.display(), draft.display())]
    ReplacedWithDraft { path: PathBuf, draft: PathBuf },
    #[error("Wrote {}, but couldn't confirm the change was saved to disk: {source}", path.display())]
    PublishedSyncFailed {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("{} is read-only. Use :w! to overwrite it.",
        .0.file_name().unwrap_or_default().to_string_lossy()
    )]
    ReadOnlyDestination(PathBuf),
    #[error(
        "Couldn't finish saving {}, so it may be incomplete. Your edits are in {}.",
        path.display(),
        copy.display()
    )]
    IncompleteSave {
        path: PathBuf,
        copy: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error(
        "`{}` already exists in `{}`",
        .0.file_name().unwrap_or_default().to_string_lossy(),
        .0.parent().unwrap_or(std::path::Path::new("")).display()
    )]
    DestinationExists(PathBuf),
    #[error("That file is already open in another tab. Close it or choose a different name.")]
    OpenBufferDestination,
    #[error("`{}` is outside the workspace folders. Choose a path inside the workspace.", .0.display())]
    OutsideScope(PathBuf),
    #[error("Couldn't use the recovery copy at `{}`: {reason}", path.display())]
    Recovery { path: PathBuf, reason: String },
    #[error("`{}` is too large to open. The limit is {maximum_bytes} bytes.", path.display())]
    DocumentTooLarge { path: PathBuf, maximum_bytes: u64 },
    #[error("`{}` isn't a regular file Dusty can read. Choose another file.",.0.display())]
    NotRegularFile(PathBuf),
    #[error("The file changed after you opened the preview. Open the preview again.")]
    ChangedOnDisk,
    #[error("The source file or folder changed.")]
    ExplorerSourceChanged,
    #[error("Dusty can't move files between these drives or file systems.")]
    CrossFilesystem,
    #[error("directory entry limit is outside safe bounds")]
    DirectoryLimit,
    #[error("project-root markers must be bounded single path segments")]
    ProjectRootMarker,
    #[error("failed to walk directory `{}`: {reason}", path.display())]
    DirectoryWalk { path: PathBuf, reason: String },
    #[error("Too many file operations are waiting. Try again in a moment.")]
    QueueFull,
    #[error("Dusty stopped processing file operations. Restart Dusty to try again.")]
    WorkerStopped,
}
