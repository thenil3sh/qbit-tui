/// Cache namespace selector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Type {
    /// Raw bencoded tracker HTTP response keyed by torrent `InfoHash`.
    TrackerResponse,
}
