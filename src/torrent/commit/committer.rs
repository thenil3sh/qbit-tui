use std::{
    collections::HashMap,
    io::SeekFrom,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use tokio::{
    fs,
    io::{self, AsyncSeekExt, AsyncWriteExt},
    sync::{broadcast, mpsc, watch},
};
use tracing::{debug, info, warn};

use super::job::Job;
use crate::torrent::{
    self, FileLayout, InfoHash,
    commit::{self, Error, Event},
    info::NormalisedInfo,
    storage::finalize_layout,
};

/// Cloneable client handle for queueing [`Job`] writes and subscribing to [`Event`]s.
///
/// Dropping all [`CommitterHandle`]s and cloned senders closes the job channel,
/// allowing [`Committer::run`] to exit naturally.
#[derive(Clone)]
pub struct CommitterHandle {
    sender: mpsc::Sender<Job>,
    broadcast: broadcast::Sender<Event>,
}

impl CommitterHandle {
    /// Returns a cloned sender for queueing [`Job`] writes.
    #[must_use]
    pub fn sender(&self) -> mpsc::Sender<Job> {
        self.sender.clone()
    }

    /// Subscribes a receiver for [`commit::Event`] notifications.
    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.broadcast.subscribe()
    }
}

/// Single-writer asynchronous disk committer owning staging file handles and
/// persisting piece completion to [`torrent::State`].
pub struct Committer {
    receiver: mpsc::Receiver<Job>,
    state: Arc<Mutex<torrent::State>>,
    pub(crate) info_hash: InfoHash,
    pub(in crate::torrent::commit) info: Arc<NormalisedInfo>,
    broadcast: broadcast::Sender<commit::Event>,
    file_layout: Arc<FileLayout>,
    state_dir: Option<PathBuf>,
    open_files: HashMap<PathBuf, fs::File>,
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
    /// Creates a [`Committer`] and its cloneable [`CommitterHandle`].
    #[must_use]
    pub fn new(
        state: Arc<Mutex<torrent::State>>,
        info_hash: InfoHash,
        info: Arc<NormalisedInfo>,
        file_layout: Arc<FileLayout>,
    ) -> (Self, CommitterHandle) {
        let (sender, receiver) = mpsc::channel(16);
        let (broadcast, _) = broadcast::channel(64);
        let handle = CommitterHandle {
            sender,
            broadcast: broadcast.clone(),
        };
        let committer = Self {
            receiver,
            state,
            info_hash,
            info,
            broadcast,
            file_layout,
            state_dir: None,
            open_files: HashMap::new(),
        };
        (committer, handle)
    }

    /// Overrides the base directory used for persisting `state.cbor`.
    #[must_use]
    pub fn with_state_dir(mut self, state_dir: Option<PathBuf>) -> Self {
        self.state_dir = state_dir;
        self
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
        let (piece_start, piece_end) =
            self.piece_byte_span(job.index, job.bytes.len())?;

        for file in self.file_layout.files() {
            let file_start = file.offset;
            let file_end = file_start.saturating_add(file.length);
            let write_start = piece_start.max(file_start);
            let write_end = piece_end.min(file_end);
            if write_start >= write_end {
                continue;
            }

            let file_offset = write_start - file_start;
            let slice = slice_for_piece_segment(
                job,
                write_start - piece_start,
                write_end - write_start,
            )?;
            write_file_segment(
                &mut self.open_files,
                &file.part_path,
                file_offset,
                slice,
            )
            .await?;
        }

        Ok(())
    }

    fn piece_byte_span(
        &self,
        index: u32,
        len: usize,
    ) -> commit::Result<(u64, u64)> {
        if index >= self.info.num_pieces() {
            return Err(Error::InvalidPieceIndex(index));
        }
        let start = u64::from(index)
            .checked_mul(u64::from(self.info.piece_length))
            .ok_or(Error::InvalidPieceIndex(index))?;
        let end = start
            .checked_add(u64::try_from(len).unwrap_or(u64::MAX))
            .ok_or(Error::InvalidPieceIndex(index))?;
        Ok((start, end))
    }

    /// Marks `index` complete in [`torrent::State`], persists CBOR state, and
    /// atomically renames `.qbit.part` files to their final paths once all pieces complete.
    ///
    /// # Errors
    /// Returns [`Error`] if updating state, persisting CBOR, or finalizing files fails.
    pub async fn update_save_state(
        &mut self,
        index: u32,
    ) -> commit::Result<bool> {
        let (bytes, is_complete) = {
            let mut state =
                self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.mark_piece_complete(index)?;
            let bytes = state.to_bytes()?;
            let complete = state.is_complete();
            if complete {
                state.set_finalizing(true);
            }
            drop(state);
            (bytes, complete)
        };

        let save_res = torrent::State::save_bytes_in(
            self.state_dir.as_deref(),
            &self.info_hash,
            &bytes,
        )
        .await;
        if let Err(err) = save_res {
            if is_complete {
                self.state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .set_finalizing(false);
            }
            return Err(err.into());
        }

        if is_complete {
            let fin_res = self.finalize_files().await;
            self.state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .set_finalizing(false);
            fin_res?;
        }
        Ok(is_complete)
    }

    /// Closes any cached write handles and atomically renames completed
    /// `.qbit.part` files to their final paths.
    ///
    /// # Errors
    /// Returns [`Error::Io`] if renaming fails.
    pub async fn finalize_files(&mut self) -> commit::Result<()> {
        self.open_files.clear();
        finalize_layout(&self.file_layout).await?;
        info!(info_hash = %self.info_hash, "torrent finalized on disk");
        Ok(())
    }

    /// Committer runtime loop: initializes storage, commits queued pieces with retries,
    /// persists state, finalizes completed downloads, and broadcasts [`Event`]s.
    /// Exits once all [`CommitterHandle`]s and job senders have been dropped.
    ///
    /// # Errors
    /// Returns [`Error`] if storage initialization or state saving fails.
    pub async fn run(&mut self) -> commit::Result<()> {
        self.init_storage().await?;

        while let Some(job) = self.receiver.recv().await {
            self.process_job(&job).await?;
        }

        self.open_files.clear();
        debug!("committer exiting cleanly on channel close");
        Ok(())
    }

    /// Committer runtime loop with cooperative shutdown support.
    ///
    /// Drains any already-queued commit jobs after shutdown is signaled before returning.
    ///
    /// # Errors
    /// Returns [`Error`] if storage initialization or state saving fails.
    pub async fn run_with_shutdown(
        &mut self,
        mut shutdown: watch::Receiver<bool>,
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

        self.open_files.clear();
        debug!("committer exiting cleanly");
        Ok(())
    }

    async fn process_job(&mut self, job: &Job) -> commit::Result<()> {
        let already_complete = self
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .have_piece(job.index);
        if already_complete {
            debug!(
                index = job.index,
                "skipping duplicate commit for completed piece"
            );
            return Ok(());
        }

        debug!(index = job.index, "committing piece");
        if self.commit_with_retries(job).await {
            self.update_save_state(job.index).await?;
            let _ = self.broadcast.send(Event::PieceCommit(job.index));
        } else {
            self.state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clear_pending_commit(job.index);
            let _ = self.broadcast.send(Event::FailedCommit);
        }
        Ok(())
    }

    async fn commit_with_retries(&mut self, job: &Job) -> bool {
        let mut attempts = 4u8;
        while attempts > 0 {
            match self.commit(job).await {
                Ok(()) => return true,
                Err(err) => {
                    attempts -= 1;
                    warn!(index = job.index, remaining_attempts = attempts, error = %err, "failed to commit piece");
                    if attempts > 0 {
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                }
            }
        }
        false
    }
}

async fn write_file_segment(
    open_files: &mut HashMap<PathBuf, fs::File>,
    part_path: &Path,
    file_offset: u64,
    slice: &[u8],
) -> commit::Result<()> {
    let f = if let Some(cached) = open_files.get_mut(part_path) {
        cached
    } else {
        let opened = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(part_path)
            .await?;
        open_files.entry(part_path.to_path_buf()).or_insert(opened)
    };

    let write_res = async {
        f.seek(SeekFrom::Start(file_offset)).await?;
        f.write_all(slice).await?;
        f.flush().await
    }
    .await;

    if let Err(err) = write_res {
        open_files.remove(part_path);
        return Err(err.into());
    }
    Ok(())
}

fn slice_for_piece_segment(
    job: &Job,
    piece_offset: u64,
    write_length: u64,
) -> commit::Result<&[u8]> {
    let start = usize::try_from(piece_offset)
        .map_err(|_| Error::InvalidPieceIndex(job.index))?;
    let len = usize::try_from(write_length)
        .map_err(|_| Error::InvalidPieceIndex(job.index))?;
    let end = start
        .checked_add(len)
        .ok_or(Error::InvalidPieceIndex(job.index))?;
    job.bytes
        .get(start..end)
        .ok_or(Error::InvalidPieceIndex(job.index))
}
