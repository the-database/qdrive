//! Device-side files by their raw descriptor, for callers that keep a file open across many calls
//! (the drive keeps one per open Windows handle).
//!
//! idevice's `FileDescriptor` borrows the connection for as long as it lives and complains if it's
//! dropped without being closed, so it can't sit in a handle between calls. These send the same
//! AFC operations straight over the connection instead.
//!
//! `write_burst` and `read_burst` keep several packets in flight instead of waiting for each
//! reply, which is most of the speed over USB 3. A burst always collects every reply before it
//! returns, so the connection is in step again for whatever uses it next.

use std::sync::atomic::{AtomicU64, Ordering};

use idevice::IdeviceError;
use idevice::afc::opcode::{AfcFopenMode, AfcOpcode};
use idevice::afc::packet::{AfcPacket, AfcPacketHeader};
use idevice::afc::{AfcClient, MAGIC};

/// Largest read or write in one AFC packet (what libimobiledevice uses).
const MAX_TRANSFER: usize = 1024 * 1024;
/// Packets in flight in a burst. Measured on an iPad over USB 3: 2 to 8 all reach the link's
/// limit (about 95 MB/s writing, 135 MB/s reading) against 75 / 93 MB/s waiting on each.
const DEPTH: usize = 8;

/// Numbers for packets sent outside `AfcClient::send_op` (the device doesn't check them).
static PACKET_NUM: AtomicU64 = AtomicU64::new(1 << 40);

fn packet(op: AfcOpcode, header_payload: Vec<u8>, payload: Vec<u8>) -> AfcPacket {
    let header_len = header_payload.len() as u64 + AfcPacketHeader::LEN;
    AfcPacket {
        header: AfcPacketHeader {
            magic: MAGIC,
            entire_len: header_len + payload.len() as u64,
            header_payload_len: header_len,
            packet_num: PACKET_NUM.fetch_add(1, Ordering::Relaxed),
            operation: op,
        },
        header_payload,
        payload,
    }
}

/// Collects `n` outstanding replies. A file error in one (say, the disk is full) is returned once
/// all are in; a broken connection is returned at once.
async fn drain(afc: &mut AfcClient, n: usize, mut first: Option<IdeviceError>) -> Result<Vec<AfcPacket>, IdeviceError> {
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        match afc.read().await {
            Ok(p) => out.push(p),
            Err(e @ IdeviceError::Afc(_)) => {
                first.get_or_insert(e);
            }
            Err(e) => return Err(e),
        }
    }
    match first {
        Some(e) => Err(e),
        None => Ok(out),
    }
}

/// Writes all of `bytes` at the current position, several packets at a time.
pub async fn write_burst(afc: &mut AfcClient, fd: Fd, bytes: &[u8]) -> Result<(), IdeviceError> {
    let mut inflight = 0;
    let mut failed = None;
    for chunk in bytes.chunks(MAX_TRANSFER) {
        if inflight == DEPTH {
            match afc.read().await {
                Ok(_) => {}
                Err(e @ IdeviceError::Afc(_)) => {
                    failed.get_or_insert(e);
                }
                Err(e) => return Err(e),
            }
            inflight -= 1;
        }
        afc.send(packet(AfcOpcode::Write, fd.to_le_bytes().to_vec(), chunk.to_vec())).await?;
        inflight += 1;
    }
    drain(afc, inflight, failed).await.map(|_| ())
}

/// Reads up to `n` bytes from the current position, several packets at a time; fewer at the end
/// of the file.
pub async fn read_burst(afc: &mut AfcClient, fd: Fd, n: usize) -> Result<Vec<u8>, IdeviceError> {
    let mut out = Vec::with_capacity(n);
    // What each outstanding request asked for, oldest first.
    let mut wants: std::collections::VecDeque<usize> = Default::default();
    let (mut asked, mut eof) = (0usize, false);
    let mut failed = None;
    while (asked < n && !eof) || !wants.is_empty() {
        while asked < n && !eof && wants.len() < DEPTH {
            let want = (n - asked).min(MAX_TRANSFER);
            let header = [fd.to_le_bytes(), (want as u64).to_le_bytes()].concat();
            afc.send(packet(AfcOpcode::Read, header, Vec::new())).await?;
            asked += want;
            wants.push_back(want);
        }
        let want = wants.pop_front().unwrap_or(0);
        match afc.read().await {
            Ok(p) => {
                // A short reply is the end of the file; replies after it come back empty.
                if p.payload.len() < want {
                    eof = true;
                }
                if failed.is_none() {
                    out.extend_from_slice(&p.payload);
                }
            }
            Err(e @ IdeviceError::Afc(_)) => {
                failed.get_or_insert(e);
                eof = true;
            }
            Err(e) => return Err(e),
        }
    }
    match failed {
        Some(e) => Err(e),
        None => Ok(out),
    }
}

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
