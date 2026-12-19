//! Size-capped HTTP body helpers.

use std::io::Read;
use std::time::Duration;

/// Maximum size of a single downloaded artifact (2 GiB).
pub const MAX_DOWNLOAD_SIZE: u64 = 2 * 1024 * 1024 * 1024;

/// Abort a body read when no chunk arrives for this long. This bounds a
/// stalled server without imposing a total deadline that would kill a slow
/// but progressing transfer.
const STALL_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("payload of {len} bytes exceeds the {max}-byte limit")]
    TooLarge { len: u64, max: u64 },
    #[error("no data received for {0:?}")]
    Stalled(Duration),
    #[error(transparent)]
    Http(#[from] reqwest::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// Stream a response body into memory, aborting as soon as `max` bytes have
/// been exceeded rather than buffering the whole body first.
pub async fn read_capped(mut response: reqwest::Response, max: u64) -> Result<Vec<u8>, Error> {
    if let Some(len) = response.content_length() {
        if len > max {
            return Err(Error::TooLarge { len, max });
        }
    }
    let mut out = Vec::new();
    loop {
        let Some(chunk) = tokio::time::timeout(STALL_TIMEOUT, response.chunk())
            .await
            .map_err(|_| Error::Stalled(STALL_TIMEOUT))??
        else {
            break;
        };
        if out.len() as u64 + chunk.len() as u64 > max {
            return Err(Error::TooLarge {
                len: out.len() as u64 + chunk.len() as u64,
                max,
            });
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// Read a reader fully into memory, failing if it produces more than `max`
/// bytes.
///
/// Unlike `Read::take(max)`, which silently reports EOF at the cap, this reads
/// one byte past the limit so an oversized payload is detected and rejected
/// instead of being truncated.
pub fn read_all_capped<R: Read>(reader: R, max: u64) -> Result<Vec<u8>, Error> {
    let mut out = Vec::new();
    reader.take(max + 1).read_to_end(&mut out)?;
    if out.len() as u64 > max {
        return Err(Error::TooLarge {
            len: out.len() as u64,
            max,
        });
    }
    Ok(out)
}
