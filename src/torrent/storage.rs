use std::io::{self, SeekFrom};

use bytes::{Bytes, BytesMut};
use tokio::{
    fs,
    io::{AsyncReadExt, AsyncSeekExt},
};

use crate::torrent::{
    FileLayout,
    info::{NormalisedInfo, layout::FileEntry},
};

/// Returns `true` if any final or `.qbit.part` staging file in `layout` exists on disk.
pub(crate) async fn any_file_exists(layout: &FileLayout) -> bool {
    for f in layout.files() {
        if fs::try_exists(&f.final_path).await.unwrap_or(false)
            || fs::try_exists(&f.part_path).await.unwrap_or(false)
        {
            return true;
        }
    }
    false
}

/// Validates `(index, offset, length)` and returns the linearized byte range `[abs_start, abs_end)`.
fn block_abs_range(
    info: &NormalisedInfo,
    index: u32,
    offset: u32,
    length: u32,
) -> io::Result<(u64, u64)> {
    let Some(piece_len) = info.piece_len(index) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("piece index {index} out of bounds"),
        ));
    };

    let block_end_in_piece = offset.checked_add(length).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "block offset + length overflow",
        )
    })?;
    if block_end_in_piece > piece_len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "block exceeds piece length",
        ));
    }

    let abs_start = u64::from(index)
        .checked_mul(u64::from(info.piece_length))
        .and_then(|base| base.checked_add(u64::from(offset)))
        .ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "byte offset overflow")
        })?;
    let abs_end =
        abs_start.checked_add(u64::from(length)).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "byte end overflow")
        })?;

    Ok((abs_start, abs_end))
}

async fn read_file_slice(
    file: &FileEntry,
    abs_start: u64,
    abs_end: u64,
    buffer: &mut [u8],
) -> io::Result<()> {
    let file_start = file.offset;
    let file_end = file_start.saturating_add(file.length);
    let read_start = abs_start.max(file_start);
    let read_end = abs_end.min(file_end);
    if read_start >= read_end {
        return Ok(());
    }

    let file_offset = read_start - file_start;
    let buf_offset = usize::try_from(read_start - abs_start).map_err(|_| {
        io::Error::new(io::ErrorKind::InvalidInput, "buffer offset overflow")
    })?;
    let chunk_len = usize::try_from(read_end - read_start).map_err(|_| {
        io::Error::new(io::ErrorKind::InvalidInput, "chunk length overflow")
    })?;
    let buf_end = buf_offset.checked_add(chunk_len).ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "buffer end overflow")
    })?;
    let dst = buffer.get_mut(buf_offset..buf_end).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "destination slice out of bounds",
        )
    })?;

    let path = if fs::try_exists(&file.final_path).await.unwrap_or(false) {
        &file.final_path
    } else {
        &file.part_path
    };
    let mut f = fs::OpenOptions::new().read(true).open(path).await?;
    f.seek(SeekFrom::Start(file_offset)).await?;
    f.read_exact(dst).await?;
    Ok(())
}

/// Reads a contiguous block `[offset, offset + length)` from piece `index` across
/// the files in `layout`, preferring finalized files (`final_path`) and falling back
/// to staging files (`part_path`).
///
/// # Errors
/// Returns [`io::ErrorKind::InvalidInput`] if `(index, offset, length)` is out of bounds,
/// or [`io::Error`] if opening/seeking/reading any intersecting file fails.
pub async fn read_block(
    info: &NormalisedInfo,
    layout: &FileLayout,
    index: u32,
    offset: u32,
    length: u32,
) -> io::Result<Bytes> {
    let (abs_start, abs_end) = block_abs_range(info, index, offset, length)?;
    let total_len = usize::try_from(length).map_err(|_| {
        io::Error::new(io::ErrorKind::InvalidInput, "block length overflow")
    })?;
    let mut buffer = BytesMut::zeroed(total_len);
    if total_len == 0 {
        return Ok(buffer.freeze());
    }

    for file in layout.files() {
        read_file_slice(file, abs_start, abs_end, &mut buffer).await?;
    }

    Ok(buffer.freeze())
}

/// Atomically renames any existing `.qbit.part` staging files in `layout` to their
/// final paths.
///
/// # Errors
/// Returns [`io::Error`] if creating parent directories or renaming fails.
pub async fn finalize_layout(layout: &FileLayout) -> io::Result<()> {
    for entry in layout.files() {
        if fs::try_exists(&entry.part_path).await.unwrap_or(false) {
            if let Some(parent) = entry.final_path.parent()
                && !parent.as_os_str().is_empty()
            {
                fs::create_dir_all(parent).await?;
            }
            fs::rename(&entry.part_path, &entry.final_path).await?;
        }
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use serde_bytes::ByteBuf;
    use tempfile::TempDir;

    use super::*;
    use crate::torrent::{
        Info, InfoHash,
        info::{FileMode, InfoFile},
    };

    #[tokio::test]
    async fn read_block_spans_multi_file_boundary() {
        let temp = TempDir::new().unwrap();
        let raw_info = Info {
            name: "pack".to_string(),
            piece_length: 10,
            pieces: ByteBuf::from(vec![0u8; 40]),
            file_mode: FileMode::Multiple {
                files: vec![
                    InfoFile {
                        length: 6,
                        path: vec!["a.bin".to_string()],
                    },
                    InfoFile {
                        length: 8,
                        path: vec!["b.bin".to_string()],
                    },
                ],
            },
        };
        let info =
            NormalisedInfo::try_new(&raw_info, InfoHash::default()).unwrap();
        let layout = FileLayout::build(temp.path(), &info).unwrap();

        fs::create_dir_all(layout.files()[0].final_path.parent().unwrap())
            .await
            .unwrap();
        fs::write(&layout.files()[0].final_path, [0, 1, 2, 3, 4, 5])
            .await
            .unwrap();
        fs::write(&layout.files()[1].part_path, [6, 7, 8, 9, 10, 11, 12, 13])
            .await
            .unwrap();

        // Read block spanning end of a.bin (final_path) and start of b.bin (part_path)
        let block = read_block(&info, &layout, 0, 4, 5).await.unwrap();
        assert_eq!(block.as_ref(), &[4, 5, 6, 7, 8]);

        // Bounds checks must fail cleanly without panicking
        assert!(read_block(&info, &layout, 99, 0, 1).await.is_err());
        assert!(read_block(&info, &layout, 1, 2, 10).await.is_err());
    }
}
