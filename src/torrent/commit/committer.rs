use std::{io::SeekFrom, path::Path, sync::Arc, time::Duration};

use tokio::{
    fs,
    io::{self, AsyncSeekExt, AsyncWriteExt},
    sync::{Mutex, broadcast, mpsc},
};
use tracing::{debug, info, warn};

use super::job::Job;
use crate::torrent::{
    self, FileLayout, InfoHash,
    commit::{self, Error, Event},
    info::NormalisedInfo,
    storage::finalize_layout,
};

pub struct Committer {
    sender: mpsc::Sender<Job>,
    receiver: mpsc::Receiver<Job>,
    state: Arc<Mutex<torrent::State>>,
    pub(crate) info_hash: InfoHash,
    pub(in crate::torrent::commit) info: Arc<NormalisedInfo>,
    broadcast: broadcast::Sender<commit::Event>,
    file_layout: Arc<FileLayout>,
}

pub async fn init_file<T>(file_path: T, length: u64) -> io::Result<()>
where
    T: AsRef<Path>,
{
    if let Some(parent) = file_path.as_ref().parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).await?;
    }

    let file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(file_path.as_ref())
        .await?;

    let current_len = file.metadata().await?.len();
    if current_len != length {
        file.set_len(length).await?;
    }
    Ok(())
}

impl Committer {
    #[must_use]
    pub fn new(
        state: Arc<Mutex<torrent::State>>,
        info_hash: InfoHash,
        info: Arc<NormalisedInfo>,
        file_layout: Arc<FileLayout>,
    ) -> Self {
        let (sender, receiver) = mpsc::channel(16);
        let (broadcast, _) = broadcast::channel(64);
        Self {
            sender,
            receiver,
            state,
            info_hash,
            info,
            broadcast,
            file_layout,
        }
    }

    /// Subscribes a receiver for [`commit::Event`] notifications.
    #[must_use]
    pub fn listener(&self) -> broadcast::Receiver<commit::Event> {
        self.broadcast.subscribe()
    }

    /// Returns a cloned sender for queueing [`Job`] writes.
    #[must_use]
    pub fn sender(&self) -> mpsc::Sender<Job> {
        self.sender.clone()
    }

    /// Allocates `.qbit.part` storage files for any files not yet finalized.
    ///
    /// # Errors
    /// Returns [`Error::Io`] if directory creation or pre-allocation fails.
    pub async fn init_storage(&self) -> commit::Result<()> {
        for entry in self.file_layout.files() {
            if let Ok(meta) = fs::metadata(&entry.final_path).await
                && meta.len() == entry.length
            {
                continue;
            }
            init_file(&entry.part_path, entry.length).await?;
        }
        Ok(())
    }

    /// Writes a verified piece buffer across all intersecting files in `file_layout`.
    ///
    /// # Errors
    /// Returns [`Error::InvalidPieceIndex`] if `job.index` is out of bounds or
    /// [`Error::Io`] if seeking/writing fails.
    pub async fn commit(&mut self, job: &Job) -> commit::Result<()> {
        if job.index >= self.info.num_pieces() {
            return Err(Error::InvalidPieceIndex(job.index));
        }

        let piece_start = u64::from(job.index)
            .checked_mul(u64::from(self.info.piece_length))
            .ok_or(Error::InvalidPieceIndex(job.index))?;
        let piece_end = piece_start
            .checked_add(u64::try_from(job.bytes.len()).unwrap_or(u64::MAX))
            .ok_or(Error::InvalidPieceIndex(job.index))?;

        for file in self.file_layout.files() {
            let file_start = file.offset;
            let file_end = file_start.saturating_add(file.length);

            let write_start = piece_start.max(file_start);
            let write_end = piece_end.min(file_end);

            if write_start >= write_end {
                continue;
            }

            let file_offset = write_start - file_start;
            let piece_offset = write_start - piece_start;
            let write_length = write_end - write_start;

            let start = usize::try_from(piece_offset)
                .map_err(|_| Error::InvalidPieceIndex(job.index))?;
            let len = usize::try_from(write_length)
                .map_err(|_| Error::InvalidPieceIndex(job.index))?;
            let end = start
                .checked_add(len)
                .ok_or(Error::InvalidPieceIndex(job.index))?;
            let slice = job
                .bytes
                .get(start..end)
                .ok_or(Error::InvalidPieceIndex(job.index))?;

            let mut f = fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .open(&file.part_path)
                .await?;

            f.seek(SeekFrom::Start(file_offset)).await?;
            f.write_all(slice).await?;
            f.flush().await?;
        }

        Ok(())
    }

    /// Marks `index` complete in [`torrent::State`], persists CBOR state, and
    /// atomically renames `.qbit.part` files to their final paths once all pieces complete.
    ///
    /// # Errors
    /// Returns [`Error`] if updating state, persisting CBOR, or finalizing files fails.
    pub async fn update_save_state(&self, index: u32) -> commit::Result<bool> {
        let is_complete = {
            let mut state = self.state.lock().await;
            state.mark_piece_complete(index)?;
            state.save().await?;
            state.is_complete()
        };

        if is_complete {
            self.finalize_files().await?;
        }
        Ok(is_complete)
    }

    /// Atomically renames completed `.qbit.part` files to their final paths.
    ///
    /// # Errors
    /// Returns [`Error::Io`] if renaming fails.
    pub async fn finalize_files(&self) -> commit::Result<()> {
        finalize_layout(&self.file_layout).await?;
        info!(info_hash = %self.info_hash, "torrent finalized on disk");
        Ok(())
    }

    /// Committer runtime loop: initializes storage, commits queued pieces with retries,
    /// persists state, finalizes completed downloads, and broadcasts [`Event`]s.
    ///
    /// # Errors
    /// Returns [`Error`] if storage initialization or state saving fails.
    pub async fn run(&mut self) -> commit::Result<()> {
        let (_tx, rx) = tokio::sync::watch::channel(false);
        self.run_with_shutdown(rx).await
    }

    /// Committer runtime loop with cooperative shutdown support.
    ///
    /// Drains any already-queued commit jobs after shutdown is signaled before returning.
    ///
    /// # Errors
    /// Returns [`Error`] if storage initialization or state saving fails.
    pub async fn run_with_shutdown(
        &mut self,
        mut shutdown: tokio::sync::watch::Receiver<bool>,
    ) -> commit::Result<()> {
        self.init_storage().await?;

        loop {
            let maybe_job = tokio::select! {
                job = self.receiver.recv() => job,
                changed = shutdown.changed() => {
                    if changed.is_ok() && !*shutdown.borrow() {
                        continue;
                    }
                    // Drain any remaining queued jobs before exiting.
                    while let Ok(job) = self.receiver.try_recv() {
                        self.process_job(&job).await?;
                    }
                    break;
                }
            };

            let Some(job) = maybe_job else {
                break;
            };
            self.process_job(&job).await?;
        }

        debug!("committer exiting cleanly");
        Ok(())
    }

    async fn process_job(&mut self, job: &Job) -> commit::Result<()> {
        {
            let state = self.state.lock().await;
            if state.have_piece(job.index) {
                debug!(
                    index = job.index,
                    "skipping duplicate commit for completed piece"
                );
                return Ok(());
            }
        }

        debug!(index = job.index, "committing piece");
        let mut attempts = 4u8;
        let mut succeeded = false;

        while attempts > 0 {
            match self.commit(job).await {
                Ok(()) => {
                    succeeded = true;
                    break;
                }
                Err(err) => {
                    attempts -= 1;
                    warn!(index = job.index, remaining_attempts = attempts, error = %err, "failed to commit piece");
                    if attempts > 0 {
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                }
            }
        }

        if succeeded {
            self.update_save_state(job.index).await?;
            let _ = self.broadcast.send(Event::PieceCommit(job.index));
        } else {
            self.state.lock().await.clear_pending_commit(job.index);
            let _ = self.broadcast.send(Event::FailedCommit);
        }
        Ok(())
    }
}
