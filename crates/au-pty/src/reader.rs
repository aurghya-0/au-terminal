//! Background thread that drains pty output into a bounded channel.

use std::io::Read;
use std::thread::{self, JoinHandle};

use crossbeam_channel::{Receiver, bounded};

use crate::pty::PtyReader;

/// Number of chunks that may be queued before the reader thread blocks.
///
/// Backpressure is intentional: the pty stops producing when the UI falls
/// behind, so memory stays bounded no matter how fast the shell writes.
pub const DEFAULT_CAPACITY: usize = 64;

/// Size of one read from the pty.
const CHUNK: usize = 8 * 1024;

/// Spawns a thread that reads `reader` to EOF and sends each chunk on a
/// bounded channel.
///
/// The thread exits when the pty closes, on a read error, or when the
/// returned receiver is dropped.
pub fn spawn_reader(reader: PtyReader, capacity: usize) -> (Receiver<Vec<u8>>, JoinHandle<()>) {
    spawn_reader_notifying(reader, capacity, || {})
}

/// Like [`spawn_reader`], but calls `notify` after every queued chunk and
/// once after the channel closes, e.g. to wake a UI event loop so it can
/// drain the final output and observe disconnection.
pub fn spawn_reader_notifying<F>(
    mut reader: PtyReader,
    capacity: usize,
    notify: F,
) -> (Receiver<Vec<u8>>, JoinHandle<()>)
where
    F: Fn() + Send + 'static,
{
    let (tx, rx) = bounded(capacity.max(1));
    let handle = thread::Builder::new()
        .name("au-pty-reader".into())
        .spawn(move || {
            let mut buf = [0u8; CHUNK];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if tx.send(buf[..n].to_vec()).is_err() {
                            break;
                        }
                        notify();
                    }
                    Err(err) => {
                        tracing::debug!(%err, "pty read failed");
                        break;
                    }
                }
            }
            // Drop the sender before notifying: a wake caused by EOF must
            // find the channel disconnected, not merely empty.
            drop(tx);
            notify();
            tracing::debug!("pty reader thread exiting");
        })
        .expect("failed to spawn pty reader thread");
    (rx, handle)
}
