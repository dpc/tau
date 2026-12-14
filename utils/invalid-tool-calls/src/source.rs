use std::fs::{self, File};
use std::io;
use std::path::{Component, Path};

use serde::Serialize;

/// Coverage of an input selected by the reader.
#[derive(Default, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Source {
    #[default]
    NotSelected,
    Missing,
    SkippedNonRegular,
    ReadError,
    Read,
}

impl Source {
    /// Stable label for coverage reports that also validate parsed artifact
    /// shapes.
    pub(crate) fn label(&self) -> &'static str {
        match self {
            Self::NotSelected => "not_selected",
            Self::Missing => "missing",
            Self::SkippedNonRegular => "skipped_non_regular",
            Self::ReadError => "read_error",
            Self::Read => "read",
        }
    }
}

/// Open regular files below the operator-selected root without following
/// descendant symlinks. This reads a local snapshot; it does not defend against
/// concurrent path replacement.
pub(crate) fn open(root: &Path, relative: &Path) -> Result<File, Source> {
    let io_status = |err: io::Error| {
        if err.kind() == io::ErrorKind::NotFound {
            Source::Missing
        } else {
            Source::ReadError
        }
    };
    let mut parts = relative.components().peekable();
    let mut path = root.to_path_buf();
    while let Some(part) = parts.next() {
        let Component::Normal(name) = part else {
            return Err(Source::SkippedNonRegular);
        };
        path.push(name);
        let metadata = fs::symlink_metadata(&path).map_err(io_status)?;
        if parts.peek().is_none() {
            return if metadata.is_file() {
                File::open(path).map_err(io_status)
            } else {
                Err(Source::SkippedNonRegular)
            };
        }
        if !metadata.is_dir() {
            return Err(Source::SkippedNonRegular);
        }
    }
    Err(Source::SkippedNonRegular)
}
