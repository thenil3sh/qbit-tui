#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use std::{
    future::Future,
    sync::{Arc, Mutex},
};

use serde_bytes::ByteBuf;
use tempfile::TempDir;

use crate::torrent::{
    CommitJob, Committer, FileLayout, Info, InfoHash, Metadata, State,
    info::{FileMode, InfoFile, NormalisedInfo},
};

async fn with_temp_committer<T, F, Fut>(
    info: Arc<NormalisedInfo>,
    state: State,
    f: F,
) -> T
where
    F: FnOnce(Committer, Arc<FileLayout>) -> Fut,
    Fut: Future<Output = T>,
{
    let temp_dir = TempDir::new().unwrap();
    let file_layout =
        FileLayout::build(temp_dir.path(), &info).unwrap().atomic();
    let state = Arc::new(Mutex::new(state));

    let (committer, _handle) =
        Committer::new(state, info.info_hash, info, file_layout.clone());
    committer.init_storage().await.unwrap();
    let result = f(committer, file_layout).await;
    drop(temp_dir);
    result
}

#[tokio::test]
async fn commit_single_piece_in_single_file_and_finalize() {
    let metadata = Metadata::fake();
    let info = NormalisedInfo::try_from(&metadata).unwrap().atomic();
    let state = State::try_from(info.as_ref()).unwrap();

    with_temp_committer(info, state, |mut committer, layout| async move {
        let data = vec![0xAB; 16 * 1024];
        let job = CommitJob {
            index: 0,
            bytes: data.clone().into(),
        };
        committer.commit(&job).await.unwrap();

        let part_bytes =
            tokio::fs::read(&layout.files()[0].part_path).await.unwrap();
        assert_eq!(part_bytes, data);

        committer.finalize_files().await.unwrap();
        let final_bytes = tokio::fs::read(&layout.files()[0].final_path)
            .await
            .unwrap();
        assert_eq!(final_bytes, data);
        assert!(!layout.files()[0].part_path.exists());
    })
    .await;
}

#[tokio::test]
async fn commit_multi_file_piece_spanning_boundary_without_collision() {
    let raw_info = Info {
        name: "bundle".to_string(),
        piece_length: 10,
        pieces: ByteBuf::from(vec![0u8; 40]),
        file_mode: FileMode::Multiple {
            files: vec![
                InfoFile {
                    length: 6,
                    path: vec!["track.mkv".to_string()],
                },
                InfoFile {
                    length: 8,
                    path: vec!["track.srt".to_string()],
                },
            ],
        },
    };
    let info = NormalisedInfo::try_new(&raw_info, InfoHash::from([0x11; 20]))
        .unwrap()
        .atomic();
    let state = State::try_from(info.as_ref()).unwrap();

    with_temp_committer(info, state, |mut committer, layout| async move {
        let piece0 = (0u8..10u8).collect::<Vec<_>>();
        let piece1 = (10u8..14u8).collect::<Vec<_>>();

        committer
            .commit(&CommitJob {
                index: 0,
                bytes: piece0.into(),
            })
            .await
            .unwrap();
        committer
            .commit(&CommitJob {
                index: 1,
                bytes: piece1.into(),
            })
            .await
            .unwrap();

        committer.finalize_files().await.unwrap();

        let f0 = tokio::fs::read(&layout.files()[0].final_path)
            .await
            .unwrap();
        let f1 = tokio::fs::read(&layout.files()[1].final_path)
            .await
            .unwrap();
        assert_eq!(f0, vec![0, 1, 2, 3, 4, 5]);
        assert_eq!(f1, vec![6, 7, 8, 9, 10, 11, 12, 13]);
    })
    .await;
}
