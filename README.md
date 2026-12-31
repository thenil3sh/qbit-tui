# `qbit-tui` (`qbit`)

An asynchronous `BitTorrent` client written in Rust with a live [Ratatui](https://ratatui.rs/) terminal UI and a `--headless` CLI mode.

## Features

- **Protocol & Trackers:** BEP-3 peer wire framing (download & upload), BEP-23 compact HTTP/HTTPS trackers (`rustls`), and BEP-15 UDP trackers.
- **Swarm & Piece Strategy:** Rarest-first and endgame piece selection (`PiecePicker`), tit-for-tat choking with optimistic unchoke rotation (`ChokeCoordinator`), and inactivity/snub timeouts.
- **Storage & Persistence:** Path-traversal-sanitized `FileLayout`, `.qbit.part` staging files with atomic finalization, single-writer `Committer`, and atomic CBOR resume state (`state.cbor`).
- **Interfaces:** Interactive Ratatui TUI (torrent table, piece map, peer flags/rates, live tracing logs) and scriptable `--headless` stdout mode.

## Usage

```sh
# Launch interactive TUI
cargo run -- path/to/file.torrent

# Download headless into /tmp/dl and exit once completed
cargo run -- --headless --no-seed -o /tmp/dl test/debian.torrent

# Show all CLI flags
cargo run -- --help
```

### TUI Keybindings

| Key | Action |
|---|---|
| `j` / `k` or `↑` / `↓` | Select torrent |
| `Tab` or `1` / `2` / `3` | Switch detail tab (`Overview`, `Peers`, `Logs`) |
| `J` / `K` or `PgUp` / `PgDn` | Scroll detail pane |
| `Space` | Pause / Resume selected torrent |
| `r` | Recheck files on disk (SHA-1) |
| `a` | Add `.torrent` file |
| `h` / `?` | Toggle help overlay |
| `q` / `Ctrl+C` | Graceful shutdown |

## Development & Verification

```sh
cargo fmt --check
cargo clippy --all-targets --all-features --locked -- -D warnings
cargo clippy --all-targets -- -D clippy::perf
cargo rustdoc --lib -- -W missing_docs -D rustdoc::broken_intra_doc_links
cargo test --all-targets
cargo test --doc
```
