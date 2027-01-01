use bytes::BytesMut;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Compact MSB-first bitset tracking piece availability across a torrent.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Bitfield {
    bitfield: BytesMut,
    len: usize,
}

#[derive(Serialize, Deserialize)]
struct SerdeBitfield {
    #[serde(with = "serde_bytes")]
    bytes: Vec<u8>,
    len: usize,
}

impl Serialize for Bitfield {
    fn serialize<S>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let helper = SerdeBitfield {
            bytes: self.bitfield.to_vec(),
            len: self.len,
        };
        helper.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Bitfield {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let helper = SerdeBitfield::deserialize(deserializer)?;
        Self::from_bytes_checked(&helper.bytes, helper.len)
            .map_err(serde::de::Error::custom)
    }
}

impl Bitfield {
    /// Creates an empty [`Bitfield`] covering `total_pieces` pieces.
    #[must_use]
    pub fn new(total_pieces: usize) -> Self {
        let bitfield_size = total_pieces.div_ceil(8);
        let bitfield = BytesMut::zeroed(bitfield_size);

        Self {
            bitfield,
            len: total_pieces,
        }
    }

    /// Constructs a [`Bitfield`] from raw wire/storage bytes, validating byte length
    /// and masking any unused trailing bits.
    ///
    /// # Errors
    /// Returns [`Error::InvalidLength`] if `bytes.as_ref().len() != total_pieces.div_ceil(8)`.
    pub fn from_bytes_checked(
        bytes: impl AsRef<[u8]>,
        total_pieces: usize,
    ) -> Result<Self> {
        let bytes = bytes.as_ref();
        let expected = total_pieces.div_ceil(8);
        if bytes.len() != expected {
            return Err(Error::InvalidLength {
                expected,
                got: bytes.len(),
            });
        }
        let mut bf = Self {
            bitfield: BytesMut::from(bytes),
            len: total_pieces,
        };
        bf.clear_unused_trail_units();
        Ok(bf)
    }

    /// Returns the number of bytes backing this bitfield.
    #[must_use]
    pub const fn len_bytes(&self) -> usize {
        self.len.div_ceil(8)
    }

    /// Returns total number of piece indices tracked by this bitfield.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Returns the number of completed/available pieces marked in this bitfield.
    #[must_use]
    pub fn count_ones(&self) -> usize {
        self.bitfield
            .iter()
            .map(|b| usize::try_from(b.count_ones()).unwrap_or(0))
            .sum()
    }

    /// Returns `true` if every tracked piece bit is set.
    #[must_use]
    pub fn is_all_set(&self) -> bool {
        self.count_ones() == self.len
    }

    /// Marks a piece in bitfield as complete,
    /// returns whether piece was already marked as completed.
    ///
    /// # Errors
    /// Returns [`Error::IndexOutOfBound`] if `index as usize >= self.len()`.
    pub fn update(&mut self, index: u32) -> Result<bool> {
        let piece =
            usize::try_from(index).map_err(|_| Error::IndexOutOfBound)?;
        if piece >= self.len {
            return Err(Error::IndexOutOfBound);
        }
        let byte = piece / 8;
        let bit = piece % 8;
        let mask = 1u8 << (7 - bit);

        let slot = self.bitfield.get_mut(byte).ok_or(Error::IndexOutOfBound)?;
        let was_complete = (*slot & mask) != 0;
        if !was_complete {
            *slot |= mask;
        }
        Ok(was_complete)
    }

    /// Returns whether current piece has been marked in bitfield.
    ///
    /// # Errors
    /// Returns [`Error::IndexOutOfBound`] if `index >= self.len()`.
    pub fn has(&self, index: usize) -> Result<bool> {
        if index >= self.len {
            return Err(Error::IndexOutOfBound);
        }
        let byte_index = index / 8;
        let to_shift = index % 8;
        let cmp_byte = 128u8 >> to_shift;

        let byte = self
            .bitfield
            .get(byte_index)
            .ok_or(Error::IndexOutOfBound)?;
        Ok((*byte & cmp_byte) != 0)
    }

    /// Returns underlying bitfield as slice.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        self.as_ref()
    }

    /// Compares `self` against `other`, returning `true` if `self` has any piece
    /// that `other` is missing (`self & !other != 0`).
    ///
    /// # Note
    /// This is asymmetric in behavior:
    /// ```
    /// use qbit::peer::Bitfield;
    /// let mut bf1 = Bitfield::new(10);
    /// let bf2 = Bitfield::new(10);
    /// bf1.update(0).unwrap();
    /// assert_ne!(bf1.has_any(&bf2), bf2.has_any(&bf1));
    /// ```
    #[must_use]
    pub fn has_any(&self, other: &Self) -> bool {
        if self.len != other.len {
            return false;
        }

        other
            .bitfield
            .iter()
            .zip(self.bitfield.iter())
            .any(|(that, this)| (this & !that) != 0)
    }

    /// Iterates over all piece indices present in `self` that are unset in `other`.
    pub fn iter_missing_for<'a>(
        &'a self,
        other: &'a Self,
    ) -> impl Iterator<Item = u32> + 'a {
        let len = self.len.min(other.len);
        self.bitfield
            .iter()
            .zip(other.bitfield.iter())
            .enumerate()
            .flat_map(move |(byte_idx, (this, that))| {
                let diff = this & !that;
                (0..8usize).filter_map(move |bit| {
                    let mask = 1u8 << (7 - bit);
                    if (diff & mask) == 0 {
                        return None;
                    }
                    let piece = byte_idx * 8 + bit;
                    if piece < len {
                        u32::try_from(piece).ok()
                    } else {
                        None
                    }
                })
            })
    }

    /// Iterates over all piece indices currently set in `self`.
    pub fn iter_set(&self) -> impl Iterator<Item = u32> + '_ {
        let len = self.len;
        self.bitfield
            .iter()
            .enumerate()
            .flat_map(move |(byte_idx, byte)| {
                (0..8usize).filter_map(move |bit| {
                    let mask = 1u8 << (7 - bit);
                    if (*byte & mask) == 0 {
                        return None;
                    }
                    let piece = byte_idx * 8 + bit;
                    if piece < len {
                        u32::try_from(piece).ok()
                    } else {
                        None
                    }
                })
            })
    }

    /// Returns `true` if no pieces are marked in this bitfield.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.bitfield.iter().all(|x| *x == 0)
    }

    /// Copies a peer's raw bitfield bytes into `self`, validating length and
    /// clearing any unused trailing bits.
    ///
    /// # Errors
    /// Returns [`Error::InvalidLength`] if `bytes.as_ref().len() != self.len_bytes()`.
    pub fn update_from_peer<T>(&mut self, bytes: T) -> Result<()>
    where
        T: AsRef<[u8]>,
    {
        let bytes = bytes.as_ref();
        let expected = self.len_bytes();
        if bytes.len() != expected {
            return Err(Error::InvalidLength {
                expected,
                got: bytes.len(),
            });
        }

        self.bitfield.copy_from_slice(bytes);
        self.clear_unused_trail_units();

        Ok(())
    }

    /// Patches a slice of raw bitfield bytes starting at `byte_offset`, clearing
    /// any unused trailing bits in the final byte.
    ///
    /// # Errors
    /// Returns [`Error::InvalidLength`] if `byte_offset + bytes.len() > self.len_bytes()`.
    pub fn patch_bytes(
        &mut self,
        byte_offset: usize,
        bytes: &[u8],
    ) -> Result<()> {
        let Some(end) = byte_offset.checked_add(bytes.len()) else {
            return Err(Error::InvalidLength {
                expected: self.len_bytes(),
                got: usize::MAX,
            });
        };
        let expected = self.len_bytes();
        let Some(target) = self.bitfield.get_mut(byte_offset..end) else {
            return Err(Error::InvalidLength { expected, got: end });
        };
        target.copy_from_slice(bytes);
        self.clear_unused_trail_units();
        Ok(())
    }

    /// Zeroes any unused trailing bits in the final byte of the bitfield.
    pub fn clear_unused_trail_units(&mut self) {
        if self.len == 0 {
            return;
        }
        let extra_bits = self.len % 8;
        if extra_bits == 0 {
            return;
        }
        let mask = 0xffu8 << (8 - extra_bits);
        if let Some(last) = self.bitfield.last_mut() {
            *last &= mask;
        }
    }
}

impl AsRef<[u8]> for Bitfield {
    fn as_ref(&self) -> &[u8] {
        &self.bitfield
    }
}

/// Convenience `Result` alias for [`Bitfield`] operations.
pub type Result<T> = std::result::Result<T, self::Error>;

/// Errors returned by [`Bitfield`] operations.
#[derive(thiserror::Error, Debug)]
pub enum Error {
    /// Piece index exceeds `bitfield.len()`.
    #[error("bitfield index specified is out of bounds")]
    IndexOutOfBound,
    /// Raw byte slice length does not match expected bitfield byte length.
    #[error("Unexpected length of bitfield (expected {expected}, got {got})")]
    InvalidLength {
        /// Expected byte length (`total_pieces.div_ceil(8)`).
        expected: usize,
        /// Actual byte length provided.
        got: usize,
    },
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use crate::peer::Bitfield;

    #[test]
    fn bitfield_new_creates_an_empty_bitfield() {
        let bf = Bitfield::new(10);

        assert!(bf.as_ref().iter().all(|x| *x == 0));
        assert!(bf.is_empty());
        assert_eq!(bf.len_bytes(), 2);
        assert_eq!(bf.count_ones(), 0);
    }

    #[test]
    fn empty_bitfield_clear_unused_trail_does_not_panic() {
        let mut bf = Bitfield::new(0);
        bf.clear_unused_trail_units();
        assert!(bf.is_empty());
        assert!(bf.is_all_set());
    }

    #[test]
    fn bitfield_marks_a_piece_successful() {
        let mut bf = Bitfield::new(10);

        assert!(bf.is_empty());

        assert!(!bf.update(3).unwrap());
        assert!(bf.update(20).is_err());
        assert!(bf.update(10).is_err());
        assert!(bf.update(8).is_ok());

        assert_eq!(bf.bitfield.as_ref(), &[0b0001_0000, 0b1000_0000]);
        assert_eq!(bf.count_ones(), 2);
    }

    #[test]
    fn update_and_have_work_fine_with_each_other() {
        let mut bf = Bitfield::new(20);

        let _ = bf.update(10);
        let _ = bf.update(2);
        let _ = bf.update(5);
        assert!(bf.update(20).is_err());
        assert!(bf.update(23).is_err());

        assert!(bf.has(20).is_err());
        assert!(bf.has(10).unwrap());
        assert!(!bf.has(3).unwrap());
        assert!(!bf.has(6).unwrap());
        assert!(bf.has(5).unwrap());
    }

    #[test]
    fn update_from_slice_update_rejects_wrong_bitfield_lengths() {
        let mut bitfield = Bitfield::new(11);
        let longer = [0, 1, 4, 2, 10];
        let smaller = [3];
        let copyable = [0b0000_0001, 0b0000_0010];

        assert!(bitfield.update_from_peer(longer).is_err());
        assert!(bitfield.update_from_peer(smaller).is_err());
        assert!(bitfield.update_from_peer(copyable).is_ok());

        // passes because Bitfield::clear_unused_trail_units removes trailing unused bits
        assert_eq!(bitfield.as_ref(), &[0b0000_0001, 0b0000_0000]);
    }

    #[test]
    fn has_any_detects_interest_correctly() {
        let mut peer1 = Bitfield::new(8);
        let mut peer2 = Bitfield::new(8);

        peer1.update(2).unwrap();
        assert!(peer1.has_any(&peer2));

        peer2.update(2).unwrap();
        assert!(!peer1.has_any(&peer2));
    }

    #[test]
    fn has_any_is_asymmetric() {
        let mut bitfield1 = Bitfield::new(10);
        let _ = bitfield1.update(2);
        let _ = bitfield1.update(3);

        let mut bitfield2 = Bitfield::new(10);
        let _ = bitfield2.update(2);
        let _ = bitfield2.update(3);

        assert!(!bitfield1.has_any(&bitfield2));

        let _ = bitfield1.update(5);
        assert!(bitfield1.has_any(&bitfield2));
        assert!(!bitfield2.has_any(&bitfield1));

        let _ = bitfield2.update(6);
        assert!(bitfield1.has_any(&bitfield2));
        assert!(bitfield2.has_any(&bitfield1));
    }

    #[test]
    fn iter_missing_for_yields_only_missing_pieces() {
        let mut peer = Bitfield::new(10);
        let mut mine = Bitfield::new(10);

        peer.update(0).unwrap();
        peer.update(5).unwrap();
        peer.update(9).unwrap();
        mine.update(5).unwrap();

        let missing: Vec<u32> = peer.iter_missing_for(&mine).collect();
        assert_eq!(missing, vec![0, 9]);
    }

    #[test]
    fn patch_bytes_updates_slice_and_masks_trailing_bits() {
        let mut bf = Bitfield::new(10);
        bf.patch_bytes(0, &[0b1010_0000]).unwrap();
        bf.patch_bytes(1, &[0b1111_1111]).unwrap();
        assert!(bf.has(0).unwrap());
        assert!(bf.has(2).unwrap());
        assert!(bf.has(8).unwrap());
        assert!(bf.has(9).unwrap());
        assert_eq!(bf.count_ones(), 4);
        assert!(bf.patch_bytes(2, &[0x01]).is_err());
    }
}
