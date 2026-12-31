use sha1::{Digest, Sha1};
use tokio::fs;

use crate::{
    peer::Bitfield,
    torrent::{
        self, FileLayout, State, info::NormalisedInfo, storage::read_block,
    },
};

/// Summary produced by [`verify_on_disk`] and [`verify_pieces_on_disk`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VerifySummary {
    /// Total number of pieces in the torrent.
    pub total_pieces: u32,
    /// Number of pieces whose on-disk SHA-1 digest matched.
    pub verified_pieces: u32,
}

/// Checks every piece in `info` against existing files on disk (`final_path` or `part_path`)
/// without touching [`State`], returning `(VerifySummary, Bitfield)`.
///
/// # Errors
/// Returns [`torrent::Error`] if `num_pieces` overflows `usize`.
pub async fn verify_pieces_on_disk(
    info: &NormalisedInfo,
    layout: &FileLayout,
) -> torrent::Result<(VerifySummary, Bitfield)> {
    let total_pieces = info.num_pieces();
    let bf_len = usize::try_from(total_pieces).map_err(|_| {
        torrent::Error::InvalidTorrent("piece count exceeds usize")
    })?;
    let mut bitfield = Bitfield::new(bf_len);
    let mut verified_pieces = 0u32;

    // Quick pre-check: if none of the files exist on disk at all, skip hashing.
    let mut any_exists = false;
    for f in layout.files() {
        if fs::try_exists(&f.final_path).await.unwrap_or(false)
            || fs::try_exists(&f.part_path).await.unwrap_or(false)
        {
            any_exists = true;
            break;
        }
    }
    if !any_exists {
        return Ok((
            VerifySummary {
                total_pieces,
                verified_pieces: 0,
            },
            bitfield,
        ));
    }

    for index in 0..total_pieces {
        let Some(piece_len) = info.piece_len(index) else {
            continue;
        };
        let Some(expected_hash) = info.piece_hash(index) else {
            continue;
        };

        let Ok(bytes) = read_block(info, layout, index, 0, piece_len).await
        else {
            continue;
        };

        let mut hasher = Sha1::new();
        hasher.update(&bytes);
        let actual: [u8; 20] = hasher.finalize().into();

        if &actual == expected_hash && bitfield.update(index).is_ok() {
            verified_pieces += 1;
        }
    }

    Ok((
        VerifySummary {
            total_pieces,
            verified_pieces,
        },
        bitfield,
    ))
}

/// Checks every piece in `info` against existing files on disk (`final_path` or `part_path`),
/// updating `state` to accurately reflect which pieces pass SHA-1 verification.
///
/// # Errors
/// Returns [`torrent::Error`] if updating internal state fails.
pub async fn verify_on_disk(
    info: &NormalisedInfo,
    layout: &FileLayout,
    state: &mut State,
) -> torrent::Result<VerifySummary> {
    state.reset_progress();
    let (summary, bitfield) = verify_pieces_on_disk(info, layout).await?;
    state.apply_verified_bitfield(bitfield);
    Ok(summary)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use serde_bytes::ByteBuf;
    use tempfile::TempDir;
    use tokio::fs;

    use super::*;
    use crate::torrent::{
        Info, InfoHash,
        info::{FileMode, InfoFile},
    };

    #[tokio::test]
    async fn verify_on_disk_recovers_partial_and_complete_pieces() {
        let temp = TempDir::new().unwrap();
        let piece0 = vec![0xAA; 16];
        let piece1 = vec![0xBB; 8];

        let mut piece_hashes = Vec::new();
        piece_hashes.extend_from_slice(&Sha1::digest(&piece0));
        piece_hashes.extend_from_slice(&Sha1::digest(&piece1));

        let info = Info {
            name: "verify_pack".to_string(),
            piece_length: 16,
            pieces: ByteBuf::from(piece_hashes),
            file_mode: FileMode::Multiple {
                files: vec![
                    InfoFile {
                        length: 10,
                        path: vec!["one.bin".to_string()],
                    },
                    InfoFile {
                        length: 14,
                        path: vec!["two.bin".to_string()],
                    },
                ],
            },
        };
        let norm =
            NormalisedInfo::try_new(&info, InfoHash::from([0x33; 20])).unwrap();
        let layout = FileLayout::build(temp.path(), &norm).unwrap();
        fs::create_dir_all(layout.files()[0].part_path.parent().unwrap())
            .await
            .unwrap();

        // Write valid piece 0 across one.bin + first 6 bytes of two.bin, corrupt piece 1.
        fs::write(&layout.files()[0].part_path, vec![0xAA; 10])
            .await
            .unwrap();
        let mut two = vec![0xAA; 6];
        two.extend_from_slice(&[0xFF; 8]); // corrupt piece 1
        fs::write(&layout.files()[1].part_path, two).await.unwrap();

        let mut state = State::try_from(&norm).unwrap();
        let summary = verify_on_disk(&norm, &layout, &mut state).await.unwrap();

        assert_eq!(summary.total_pieces, 2);
        assert_eq!(summary.verified_pieces, 1);
        assert!(state.have_piece(0));
        assert!(!state.have_piece(1));
        assert_eq!(state.completed_pieces(), 1);
        assert!(!state.is_complete());

        // Now fix piece 1 and re-verify
        let mut two_valid = vec![0xAA; 6];
        two_valid.extend_from_slice(&piece1);
        fs::write(&layout.files()[1].part_path, two_valid)
            .await
            .unwrap();

        let summary2 =
            verify_on_disk(&norm, &layout, &mut state).await.unwrap();
        assert_eq!(summary2.verified_pieces, 2);
        assert!(state.is_complete());
    }
}
