use std::{
    ffi::OsString,
    path::{Component, Path, PathBuf},
    sync::Arc,
};

use serde::{Deserialize, Serialize};

use crate::torrent::{
    self, Error,
    info::{FileMode, NormalisedInfo},
};

/// Linearized list of torrent payload files with sanitized final and staging paths.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileLayout {
    pub(crate) files: Vec<FileEntry>,
}

/// Single file entry within a [`FileLayout`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileEntry {
    /// Final destination path on disk.
    pub final_path: PathBuf,
    /// Temporary `.qbit.part` staging path used while downloading.
    pub part_path: PathBuf,
    /// File length in bytes.
    pub length: u64,
    /// Linearized byte offset within the torrent's virtual byte space.
    pub offset: u64,
}

/// Shared reference-counted [`FileLayout`].
pub type AtomicFileLayout = Arc<FileLayout>;

fn sanitize_component(segment: &str) -> torrent::Result<&str> {
    if segment.is_empty()
        || segment == "."
        || segment == ".."
        || segment.contains('/')
        || segment.contains('\\')
        || segment.contains('\0')
    {
        return Err(Error::InvalidPath(segment.to_string()));
    }

    let mut components = Path::new(segment).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(_)), None) => Ok(segment),
        _ => Err(Error::InvalidPath(segment.to_string())),
    }
}

fn append_part_suffix(final_path: &Path) -> PathBuf {
    let mut os = OsString::from(final_path.as_os_str());
    os.push(".qbit.part");
    PathBuf::from(os)
}

impl FileLayout {
    /// Builds a [`FileLayout`] under `output_dir`, validating every path component
    /// against path-traversal attacks and separating `.qbit.part` staging paths from
    /// final destination paths.
    ///
    /// # Errors
    /// Returns [`Error::InvalidPath`] if the torrent `name` or any file `path` segment
    /// attempts traversal (`..`), contains path separators, or is empty.
    pub fn build(
        output_dir: &Path,
        info: &NormalisedInfo,
    ) -> torrent::Result<Self> {
        let root_name = sanitize_component(&info.name)?;
        let mut entries = Vec::new();
        let mut offset = 0u64;

        match info.file_mode.as_ref() {
            FileMode::Single { length } => {
                let final_path = output_dir.join(root_name);
                let part_path = append_part_suffix(&final_path);
                entries.push(FileEntry {
                    final_path,
                    part_path,
                    length: *length,
                    offset,
                });
            }
            FileMode::Multiple { files } => {
                let torrent_root = output_dir.join(root_name);
                for f in files {
                    if f.path.is_empty() {
                        return Err(Error::InvalidPath(
                            "<empty file path>".to_string(),
                        ));
                    }
                    let mut final_path = torrent_root.clone();
                    for segment in &f.path {
                        let clean = sanitize_component(segment)?;
                        final_path.push(clean);
                    }
                    let part_path = append_part_suffix(&final_path);
                    entries.push(FileEntry {
                        final_path,
                        part_path,
                        length: f.length,
                        offset,
                    });
                    offset = offset.checked_add(f.length).ok_or(
                        Error::InvalidTorrent(
                            "file layout offset overflows u64",
                        ),
                    )?;
                }
            }
        }

        Ok(Self { files: entries })
    }

    /// Returns all file entries in linearized offset order.
    #[must_use]
    pub fn files(&self) -> &[FileEntry] {
        &self.files
    }

    /// Consumes [`FileLayout`] and returns an [`AtomicFileLayout`].
    #[must_use]
    pub fn atomic(self) -> AtomicFileLayout {
        Arc::new(self)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::torrent::{Info, InfoHash, info::InfoFile};
    use serde_bytes::ByteBuf;

    #[test]
    fn rejects_path_traversal_in_name_and_segments() {
        let bad_info = Info {
            name: "../evil".to_string(),
            piece_length: 16384,
            pieces: ByteBuf::from(vec![0u8; 20]),
            file_mode: FileMode::Single { length: 16384 },
        };
        let norm =
            NormalisedInfo::try_new(&bad_info, InfoHash::default()).unwrap();
        assert!(FileLayout::build(Path::new("/tmp/out"), &norm).is_err());

        let bad_multi = Info {
            name: "safe_dir".to_string(),
            piece_length: 16384,
            pieces: ByteBuf::from(vec![0u8; 20]),
            file_mode: FileMode::Multiple {
                files: vec![InfoFile {
                    length: 16384,
                    path: vec![
                        "sub".to_string(),
                        "..".to_string(),
                        "pwn".to_string(),
                    ],
                }],
            },
        };
        let norm_multi =
            NormalisedInfo::try_new(&bad_multi, InfoHash::default()).unwrap();
        assert!(FileLayout::build(Path::new("/tmp/out"), &norm_multi).is_err());
    }

    #[test]
    fn multi_file_same_stem_does_not_collide_on_part_path() {
        let info = Info {
            name: "pack".to_string(),
            piece_length: 16384,
            pieces: ByteBuf::from(vec![0u8; 20]),
            file_mode: FileMode::Multiple {
                files: vec![
                    InfoFile {
                        length: 8192,
                        path: vec!["movie.mkv".to_string()],
                    },
                    InfoFile {
                        length: 8192,
                        path: vec!["movie.srt".to_string()],
                    },
                ],
            },
        };
        let norm = NormalisedInfo::try_new(&info, InfoHash::default()).unwrap();
        let layout = FileLayout::build(Path::new("/tmp/out"), &norm).unwrap();

        assert_eq!(layout.files.len(), 2);
        assert_ne!(layout.files[0].part_path, layout.files[1].part_path);
        assert_eq!(
            layout.files[0].part_path,
            Path::new("/tmp/out/pack/movie.mkv.qbit.part")
        );
        assert_eq!(
            layout.files[1].part_path,
            Path::new("/tmp/out/pack/movie.srt.qbit.part")
        );
        assert_eq!(
            layout.files[0].final_path,
            Path::new("/tmp/out/pack/movie.mkv")
        );
        assert_eq!(
            layout.files[1].final_path,
            Path::new("/tmp/out/pack/movie.srt")
        );
    }
}
