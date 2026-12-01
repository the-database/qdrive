//! Device-side files by their raw descriptor, for callers that keep a file open across many calls
//! (the drive keeps one per open Windows handle).
//!
//! idevice's `FileDescriptor` borrows the connection for as long as it lives and complains if it's
//! dropped without being closed, so it can't sit in a handle between calls. These send the same
//! AFC operations straight over the connection instead.

use idevice::IdeviceError;
use idevice::afc::AfcClient;
use idevice::afc::opcode::{AfcFopenMode, AfcOpcode};

/// Largest read or write in one AFC packet (what libimobiledevice uses).
const MAX_TRANSFER: usize = 1024 * 1024;

pub type Fd = u64;

/// Opens `path` (an absolute device path, like "/Documents/a.cbz").
pub async fn open(afc: &mut AfcClient, path: &str, mode: AfcFopenMode) -> Result<Fd, IdeviceError> {
    let mut header = (mode as u64).to_le_bytes().to_vec();
    header.extend_from_slice(path.as_bytes());
    let res = afc.send_op(AfcOpcode::FileOpen, header, Vec::new()).await?;
    let fd = res
        .header_payload
        .get(..8)
        .ok_or_else(|| IdeviceError::UnexpectedResponse("AFC FileOpen reply has no fd".into()))?;
    Ok(u64::from_le_bytes(fd.try_into().unwrap()))
}

pub async fn close(afc: &mut AfcClient, fd: Fd) -> Result<(), IdeviceError> {
    afc.send_op(AfcOpcode::FileClose, fd.to_le_bytes().to_vec(), Vec::new()).await?;
    Ok(())
}

pub async fn seek(afc: &mut AfcClient, fd: Fd, offset: u64) -> Result<(), IdeviceError> {
    let header = [fd.to_le_bytes(), 0u64.to_le_bytes(), (offset as i64).to_le_bytes()].concat();
    afc.send_op(AfcOpcode::FileSeek, header, Vec::new()).await?;
    Ok(())
}

/// Reads up to `n` bytes from the current position; fewer at the end of the file.
pub async fn read(afc: &mut AfcClient, fd: Fd, n: usize) -> Result<Vec<u8>, IdeviceError> {
    let mut out = Vec::with_capacity(n);
    while out.len() < n {
        let want = (n - out.len()).min(MAX_TRANSFER) as u64;
        let header = [fd.to_le_bytes(), want.to_le_bytes()].concat();
        let res = afc.send_op(AfcOpcode::Read, header, Vec::new()).await?;
        if res.payload.is_empty() {
            break;
        }
        out.extend_from_slice(&res.payload);
    }
    Ok(out)
}

/// Writes all of `bytes` at the current position.
pub async fn write(afc: &mut AfcClient, fd: Fd, bytes: &[u8]) -> Result<(), IdeviceError> {
    for chunk in bytes.chunks(MAX_TRANSFER) {
        afc.send_op(AfcOpcode::Write, fd.to_le_bytes().to_vec(), chunk.to_vec()).await?;
    }
    Ok(())
}

/// Truncates or extends the file.
pub async fn set_size(afc: &mut AfcClient, fd: Fd, size: u64) -> Result<(), IdeviceError> {
    let header = [fd.to_le_bytes(), size.to_le_bytes()].concat();
    afc.send_op(AfcOpcode::FileSetSize, header, Vec::new()).await?;
    Ok(())
}
