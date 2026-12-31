use bytes::Bytes;

#[derive(Debug)]
pub enum Event {
    BitFieldUpdated,
    ChokedMe,
    UnchokedMe,
    PeerInterested,
    PieceReceived {
        index: u32,
        offset: u32,
        data: Bytes,
    },
    Have(u32),
    KeepAlive,
    PeerNotInterested,
    PieceRequested {
        index: u32,
        offset: u32,
        length: u32,
    },
    PieceCancelled {
        index: u32,
        offset: u32,
        length: u32,
    },
    Ignore,
}
