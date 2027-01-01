use std::{
    collections::HashSet,
    ffi::OsString,
    io,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use tokio::{
    fs::{self, File},
    io::AsyncReadExt,
};
use tracing::warn;

use crate::{
    peer::{self, Bitfield},
    torrent::{self, InfoHash, Metadata, info::NormalisedInfo},
};

/// Persistent per-torrent piece completion bitfield and in-flight tracking.
#[derive(Default, Debug, Serialize, Deserialize)]
pub struct State {
    downloaded: usize,
    pub(crate) bit_field: Bitfield,
    info_hash: InfoHash,
    #[serde(skip)]
    in_flight: HashSet<u32>,
    #[serde(skip)]
    pending_commit: HashSet<u32>,
    #[serde(skip)]
    finalizing: bool,
    num_pieces: u32,
}

impl State {
    /// Creates an empty [`State`] with zero pieces.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Loads persisted download state for `torrent` from disk, or initializes a fresh [`State`]
    /// if none exists or the stored CBOR file is corrupted.
    ///
    /// # Errors
    /// Returns [`torrent::Error`] if `torrent` itself violates torrent invariants.
    pub async fn load_or_new(torrent: &Metadata) -> torrent::Result<Self> {
        let info = NormalisedInfo::try_from(torrent)?;
        Self::load_or_new_for_info(&info).await
    }

    /// Loads persisted download state for `info`, or initializes a fresh [`State`].
    ///
    /// # Errors
    /// Returns [`torrent::Error`] if state construction fails.
    pub async fn load_or_new_for_info(
        info: &NormalisedInfo,
    ) -> torrent::Result<Self> {
        let (state, _) = Self::load_status_for_info(info).await?;
        Ok(state)
    }

    /// Loads persisted download state for `info`, returning `(state, loaded_from_disk)`.
    ///
    /// # Errors
    /// Returns [`torrent::Error`] if state construction fails.
    pub async fn load_status_for_info(
        info: &NormalisedInfo,
    ) -> torrent::Result<(Self, bool)> {
        let base = Self::default_base_dir().ok();
        Self::load_status_for_info_in(base.as_deref(), info).await
    }

    /// Loads persisted download state for `info` using `base_dir` if provided,
    /// falling back to [`Self::default_base_dir`].
    ///
    /// # Errors
    /// Returns [`torrent::Error`] if state construction fails.
    pub async fn load_status_for_info_in(
        base_dir: Option<&Path>,
        info: &NormalisedInfo,
    ) -> torrent::Result<(Self, bool)> {
        let load_res = match base_dir {
            Some(dir) => {
                let path = Self::path_in(dir, &info.info_hash);
                Self::try_load_from_path(
                    &path,
                    &info.info_hash,
                    info.num_pieces(),
                )
                .await
            }
            None => {
                Self::try_load_by_hash(&info.info_hash, info.num_pieces()).await
            }
        };
        match load_res {
            Ok(state) => Ok((state, true)),
            Err(err) => {
                warn!(info_hash = %info.info_hash, error = %err, "loading persisted state failed; starting fresh");
                Ok((Self::try_from(info)?, false))
            }
        }
    }

    async fn try_load_by_hash(
        info_hash: &InfoHash,
        expected_pieces: u32,
    ) -> io::Result<Self> {
        let path = Self::path(info_hash)?;
        Self::try_load_from_path(&path, info_hash, expected_pieces).await
    }

    async fn try_load_from_path(
        path: &Path,
        info_hash: &InfoHash,
        expected_pieces: u32,
    ) -> io::Result<Self> {
        let mut file = File::open(path).await?;
        let mut state = Self::from_file(&mut file).await?;
        let expected_len = usize::try_from(expected_pieces).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "piece count exceeds usize",
            )
        })?;
        if state.info_hash != *info_hash
            || state.num_pieces != expected_pieces
            || state.bit_field.len() != expected_len
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "persisted state metadata mismatch",
            ));
        }
        state.downloaded = state.bit_field.count_ones();
        Ok(state)
    }

    pub(crate) async fn from_file(file: &mut File) -> io::Result<Self> {
        let mut vec = Vec::new();
        file.read_to_end(&mut vec).await?;
        Self::from_bytes(&vec)
    }

    fn from_bytes<T>(bytes: T) -> io::Result<Self>
    where
        T: AsRef<[u8]>,
    {
        Self::try_from(bytes.as_ref())
    }

    /// Serializes state into CBOR bytes.
    ///
    /// # Errors
    /// Returns [`io::Error`] if CBOR serialization fails.
    pub fn to_bytes(&self) -> io::Result<Vec<u8>> {
        let mut buffer = Vec::new();
        ciborium::ser::into_writer(self, &mut buffer)
            .map_err(|x| io::Error::new(io::ErrorKind::InvalidData, x))?;
        Ok(buffer)
    }

    /// Atomically persists serialized state bytes to `<state_dir>/qbit/<info_hash>/state.cbor`,
    /// cleaning up the `.tmp` staging file if writing or renaming fails.
    ///
    /// # Errors
    /// Returns [`io::Error`] if directory creation, temporary file writing, or renaming fails.
    pub async fn save_bytes(
        info_hash: &InfoHash,
        bytes: &[u8],
    ) -> io::Result<()> {
        let path = Self::path(info_hash)?;
        Self::save_bytes_to_path(&path, bytes).await
    }

    /// Atomically persists serialized state bytes using `base_dir` if provided,
    /// falling back to [`Self::default_base_dir`].
    ///
    /// # Errors
    /// Returns [`io::Error`] if directory creation, temporary file writing, or renaming fails.
    pub async fn save_bytes_in(
        base_dir: Option<&Path>,
        info_hash: &InfoHash,
        bytes: &[u8],
    ) -> io::Result<()> {
        let path = match base_dir {
            Some(dir) => Self::path_in(dir, info_hash),
            None => Self::path(info_hash)?,
        };
        Self::save_bytes_to_path(&path, bytes).await
    }

    async fn save_bytes_to_path(path: &Path, bytes: &[u8]) -> io::Result<()> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).await?;
        }

        let mut tmp_os = OsString::from(path.as_os_str());
        tmp_os.push(".tmp");
        let tmp = PathBuf::from(tmp_os);

        if let Err(err) = fs::write(&tmp, bytes).await {
            let _ = fs::remove_file(&tmp).await;
            return Err(err);
        }
        if let Err(err) = fs::rename(&tmp, path).await {
            let _ = fs::remove_file(&tmp).await;
            return Err(err);
        }

        Ok(())
    }

    /// Atomically persists the state to `<state_dir>/qbit/<info_hash>/state.cbor`.
    ///
    /// # Errors
    /// Returns [`io::Error`] if serialization, temporary file writing, or renaming fails.
    pub async fn save(&self) -> io::Result<()> {
        let bytes = self.to_bytes()?;
        Self::save_bytes(&self.info_hash, &bytes).await
    }

    /// Resolves the default platform base directory for `qbit` state persistence.
    ///
    /// # Errors
    /// Returns [`io::ErrorKind::NotFound`] if no suitable state/data directory can be resolved.
    pub fn default_base_dir() -> io::Result<PathBuf> {
        std::env::var_os("XDG_STATE_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(dirs::state_dir)
            .or_else(|| {
                std::env::var_os("XDG_DATA_HOME")
                    .filter(|v| !v.is_empty())
                    .map(PathBuf::from)
            })
            .or_else(dirs::data_local_dir)
            .or_else(dirs::data_dir)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "state directory not found",
                )
            })
    }

    fn path_in(base: &Path, info_hash: &InfoHash) -> PathBuf {
        base.join("qbit")
            .join(info_hash.to_string())
            .join("state.cbor")
    }

    fn path(info_hash: &InfoHash) -> io::Result<PathBuf> {
        Self::default_base_dir().map(|base| Self::path_in(&base, info_hash))
    }

    pub(crate) const fn is_finalizing(&self) -> bool {
        self.finalizing
    }

    pub(crate) const fn set_finalizing(&mut self, finalizing: bool) {
        self.finalizing = finalizing;
    }

    pub(crate) fn clear_in_flight(&mut self) {
        self.in_flight.clear();
    }

    pub(crate) fn remove_in_flight(&mut self, piece: u32) {
        self.in_flight.remove(&piece);
    }

    pub(crate) fn add_in_flight(&mut self, piece: u32) {
        self.in_flight.insert(piece);
    }

    /// Returns `true` if `piece` is currently reserved in flight by a session.
    #[must_use]
    pub fn is_in_flight(&self, piece: u32) -> bool {
        self.in_flight.contains(&piece)
    }

    pub(crate) fn mark_pending_commit(&mut self, piece: u32) {
        self.in_flight.remove(&piece);
        self.pending_commit.insert(piece);
    }

    pub(crate) fn clear_pending_commit(&mut self, piece: u32) {
        self.pending_commit.remove(&piece);
    }

    pub(crate) fn clear_pending_commits(&mut self) {
        self.pending_commit.clear();
    }

    /// Returns `true` if `piece` is verified and queued for disk commit.
    #[must_use]
    pub fn is_pending_commit(&self, piece: u32) -> bool {
        self.pending_commit.contains(&piece)
    }

    /// Returns sorted piece indices currently reserved in flight or pending disk commit.
    #[must_use]
    pub fn active_in_flight_pieces(&self) -> Vec<u32> {
        let mut pieces: Vec<u32> = self
            .in_flight
            .iter()
            .chain(self.pending_commit.iter())
            .copied()
            .collect();
        pieces.sort_unstable();
        pieces.dedup();
        pieces
    }

    /// Marks `index` complete in the bitfield, clears any in-flight/pending reservation,
    /// and updates `downloaded` whenever the piece transitioned from incomplete to complete.
    ///
    /// # Errors
    /// Returns [`peer::bitfield::Error::IndexOutOfBound`] if `index >= self.num_pieces()`.
    pub fn mark_piece_complete(
        &mut self,
        index: u32,
    ) -> peer::bitfield::Result<()> {
        let was_complete = self.bit_field.update(index)?;
        self.in_flight.remove(&index);
        self.pending_commit.remove(&index);
        if !was_complete {
            self.downloaded += 1;
        }
        Ok(())
    }

    /// Resets the bitfield and downloaded count cleanly (used during full disk recheck).
    pub fn reset_progress(&mut self) {
        let len = usize::try_from(self.num_pieces).unwrap_or(0);
        self.bit_field = Bitfield::new(len);
        self.downloaded = 0;
        self.in_flight.clear();
        self.pending_commit.clear();
    }

    /// Replaces progress with a freshly verified [`Bitfield`], clearing all
    /// in-flight and pending-commit reservations.
    pub fn apply_verified_bitfield(&mut self, bitfield: Bitfield) {
        self.downloaded = bitfield.count_ones();
        self.bit_field = bitfield;
        self.in_flight.clear();
        self.pending_commit.clear();
    }

    /// Returns `true` if piece `index` is verified and completed.
    #[must_use]
    pub fn have_piece(&self, index: u32) -> bool {
        usize::try_from(index)
            .ok()
            .and_then(|idx| self.bit_field.has(idx).ok())
            .unwrap_or(false)
    }

    /// Returns total piece count for the torrent.
    #[must_use]
    pub const fn num_pieces(&self) -> u32 {
        self.num_pieces
    }

    /// Returns the number of completed pieces.
    #[must_use]
    pub const fn completed_pieces(&self) -> usize {
        self.downloaded
    }

    /// Returns `true` if every piece in the torrent is completed.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        usize::try_from(self.num_pieces).is_ok_and(|expected| {
            self.bit_field.len() == expected && self.bit_field.is_all_set()
        })
    }

    /// Returns the torrent [`InfoHash`].
    #[must_use]
    pub const fn info_hash(&self) -> InfoHash {
        self.info_hash
    }

    /// Returns a shared reference to the completion [`Bitfield`].
    #[must_use]
    pub const fn bitfield(&self) -> &Bitfield {
        &self.bit_field
    }
}

impl TryFrom<&NormalisedInfo> for State {
    type Error = torrent::Error;

    fn try_from(info: &NormalisedInfo) -> Result<Self, Self::Error> {
        let num_pieces = info.num_pieces();
        let len = usize::try_from(num_pieces).map_err(|_| {
            torrent::Error::InvalidTorrent("piece count exceeds usize")
        })?;
        Ok(Self {
            downloaded: 0,
            bit_field: Bitfield::new(len),
            info_hash: info.info_hash,
            in_flight: HashSet::new(),
            pending_commit: HashSet::new(),
            finalizing: false,
            num_pieces,
        })
    }
}

impl TryFrom<&Metadata> for State {
    type Error = torrent::Error;

    fn try_from(metadata: &Metadata) -> Result<Self, Self::Error> {
        let info = NormalisedInfo::try_from(metadata)?;
        Self::try_from(&info)
    }
}

impl TryFrom<&[u8]> for State {
    type Error = io::Error;

    fn try_from(value: &[u8]) -> Result<Self, Self::Error> {
        let state: Self = ciborium::from_reader(value)
            .map_err(|x| io::Error::new(io::ErrorKind::InvalidData, x))?;
        let expected = usize::try_from(state.num_pieces).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "num_pieces exceeds usize",
            )
        })?;
        if state.bit_field.len() != expected {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "corrupted state: bitfield length does not match num_pieces",
            ));
        }
        Ok(state)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use std::{collections::HashSet, env, future::Future};

    use serial_test::serial;
    use tokio::fs;

    use crate::{
        peer::Bitfield,
        torrent::{Metadata, State},
    };

    async fn with_temp_dir<F, Fut, T>(f: F) -> T
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = T>,
    {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let old_state = env::var_os("XDG_STATE_HOME");
        let old_data = env::var_os("XDG_DATA_HOME");
        let result;

        unsafe {
            env::set_var("XDG_STATE_HOME", temp_dir.path());
            env::set_var("XDG_DATA_HOME", temp_dir.path());
            result = f().await;
            match old_state {
                Some(x) => env::set_var("XDG_STATE_HOME", x),
                None => env::remove_var("XDG_STATE_HOME"),
            }
            match old_data {
                Some(x) => env::set_var("XDG_DATA_HOME", x),
                None => env::remove_var("XDG_DATA_HOME"),
            }
        }
        result
    }

    #[tokio::test]
    #[serial]
    async fn inflight_is_not_persisted() {
        with_temp_dir(|| async {
            let metadata = Metadata::fake();

            let mut state = State::try_from(&metadata).unwrap();
            state.add_in_flight(2);
            state.mark_piece_complete(0).unwrap();

            state.save().await.unwrap();
            let loaded = State::load_or_new(&metadata).await.unwrap();

            assert!(!loaded.is_in_flight(2));
            assert!(loaded.have_piece(0));
            assert_eq!(loaded.completed_pieces(), 1);
        })
        .await;
    }

    #[tokio::test]
    #[serial]
    async fn load_new_metadata_if_not_already_exist() {
        let meta = Metadata::fake();
        let state = with_temp_dir(|| State::load_or_new(&meta)).await.unwrap();

        assert!(!state.is_complete());
        assert_eq!(state.completed_pieces(), 0);
    }

    #[tokio::test]
    #[serial]
    async fn saving_and_loading_states_are_fine() {
        let metadata = Metadata::fake();

        let mut state = State {
            bit_field: Bitfield::new(1),
            num_pieces: 1,
            in_flight: HashSet::from([0]),
            ..Default::default()
        };
        state.mark_piece_complete(0).unwrap();
        let loaded_state = with_temp_dir(|| async {
            state.save().await.unwrap();
            State::load_or_new(&metadata).await.unwrap()
        })
        .await;

        assert!(loaded_state.have_piece(0));
        assert_eq!(loaded_state.completed_pieces(), 1);
    }

    #[tokio::test]
    #[serial]
    async fn reading_a_corrupted_state() {
        let metadata = Metadata::fake();
        let state = with_temp_dir(|| async {
            let path = State::path(&metadata.info_hash).unwrap();
            fs::create_dir_all(path.parent().unwrap()).await.unwrap();
            fs::write(path, b"Definitely not a valid cbor")
                .await
                .unwrap();

            State::load_or_new(&metadata).await.unwrap()
        })
        .await;

        assert!(!state.is_complete());
        assert_eq!(state.completed_pieces(), 0);
    }

    #[test]
    fn mark_piece_complete_works_fine() {
        let mut state = State {
            bit_field: Bitfield::new(16),
            num_pieces: 16,
            ..Default::default()
        };

        state.mark_piece_complete(2).unwrap();
        assert_eq!(state.bit_field.as_bytes(), [0b0010_0000, 0b0000_0000]);

        state.mark_piece_complete(1).unwrap();
        assert_eq!(state.bit_field.as_bytes(), [0b0110_0000, 0b0000_0000]);

        state.mark_piece_complete(8).unwrap();
        assert_eq!(state.bit_field.as_bytes(), [0b0110_0000, 0b1000_0000]);

        state.mark_piece_complete(13).unwrap();
        assert_eq!(state.bit_field.as_bytes(), [0b0110_0000, 0b1000_0100]);
        assert_eq!(state.completed_pieces(), 4);
    }

    #[test]
    fn have_pieces_works_well_with_marked_pieces() {
        let mut state = State {
            bit_field: Bitfield::new(16),
            num_pieces: 16,
            ..Default::default()
        };

        state.mark_piece_complete(3).unwrap();
        assert!(state.have_piece(3));

        state.mark_piece_complete(15).unwrap();
        assert!(state.have_piece(15));

        state.mark_piece_complete(0).unwrap();
        assert!(state.have_piece(0));

        assert!(!state.have_piece(7));
        assert!(!state.have_piece(1));
    }

    #[test]
    fn is_complete_works_on_full_bytes() {
        let bf = Bitfield::from_bytes_checked([0b1111_1111, 0b1111_1111], 16)
            .unwrap();
        let state = State {
            bit_field: bf,
            num_pieces: 16,
            ..Default::default()
        };

        assert!(state.is_complete());
    }

    #[test]
    fn is_complete_works_on_partially_filled_bitfield() {
        let bf = Bitfield::from_bytes_checked([0b1111_0111, 0b1111_1010], 13)
            .unwrap();
        let state = State {
            bit_field: bf,
            num_pieces: 13,
            ..Default::default()
        };

        assert!(!state.is_complete());
    }

    #[test]
    fn is_complete_works_with_marker_helper() {
        let bf = Bitfield::from_bytes_checked([0b1111_0111, 0b1110_0000], 13)
            .unwrap();
        let mut state = State {
            bit_field: bf,
            num_pieces: 13,
            ..Default::default()
        };

        assert!(!state.is_complete());

        state.mark_piece_complete(4).unwrap();
        assert!(!state.is_complete());

        state.mark_piece_complete(11).unwrap();
        assert!(!state.is_complete());

        state.mark_piece_complete(12).unwrap();
        assert!(state.is_complete());
    }

    #[test]
    fn downloaded_items_are_always_less_than_or_equal_to_num_pieces() {
        let mut state = State {
            bit_field: Bitfield::new(14),
            num_pieces: 14,
            ..Default::default()
        };

        state.in_flight.insert(2);
        for _ in 0..20 {
            state.mark_piece_complete(2).unwrap();
        }

        assert!(state.downloaded <= usize::try_from(state.num_pieces).unwrap());
        assert_eq!(state.completed_pieces(), 1);
    }

    #[test]
    fn marking_unrelated_piece_as_complete_returns_err() {
        let mut state = State {
            bit_field: Bitfield::new(8),
            num_pieces: 8,
            ..Default::default()
        };
        assert!(state.mark_piece_complete(99).is_err());
    }

    #[test]
    fn looking_for_piece_that_never_will_exist_returns_false() {
        let state = State {
            bit_field: Bitfield::new(8),
            num_pieces: 8,
            ..Default::default()
        };
        assert!(!state.have_piece(10));
    }

    #[test]
    fn marking_same_piece_twice_does_not_increment_downloaded() {
        let mut state = State {
            bit_field: Bitfield::new(8),
            num_pieces: 8,
            ..Default::default()
        };

        state.mark_piece_complete(3).unwrap();
        let first = state.completed_pieces();

        state.mark_piece_complete(3).unwrap();
        let second = state.completed_pieces();

        assert_eq!(first, second);
        assert_eq!(second, 1);
    }
}
