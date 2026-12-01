//! Raw AFC throughput to a device, to find what the link can do and what docdrop's way of
//! talking to it costs. Writes and reads a scratch file in an app's Documents/docdrop-bench
//! (deleted afterwards).
//!
//!   cargo run --release -p docdrop-core --example bench -- <app bundle id or name> [MB] [wifi]

use std::time::Instant;

use anyhow::{Context, Result, bail};
use docdrop_core::idevice::afc::opcode::{AfcFopenMode, AfcOpcode};
use docdrop_core::idevice::afc::packet::{AfcPacket, AfcPacketHeader};
use docdrop_core::idevice::afc::{AfcClient, MAGIC};
use docdrop_core::{Device, Docs, Link, fd};

const DIR: &str = "/Documents/docdrop-bench";

/// Sends AFC packets without waiting for each reply, numbering them itself.
struct Raw {
    num: u64,
}

impl Raw {
    fn packet(&mut self, op: AfcOpcode, header_payload: Vec<u8>, payload: Vec<u8>) -> AfcPacket {
        let header_len = header_payload.len() as u64 + AfcPacketHeader::LEN;
        self.num += 1;
        AfcPacket {
            header: AfcPacketHeader {
                magic: MAGIC,
                entire_len: header_len + payload.len() as u64,
                header_payload_len: header_len,
                packet_num: self.num,
                operation: op,
            },
            header_payload,
            payload,
        }
    }
}

fn mbps(bytes: usize, t: Instant) -> f64 {
    bytes as f64 / 1e6 / t.elapsed().as_secs_f64()
}

async fn open(docs: &mut Docs, name: &str, mode: AfcFopenMode) -> Result<u64> {
    Ok(fd::open(docs.raw(), &format!("{DIR}/{name}"), mode).await?)
}

/// Writes `total` bytes in `chunk`-sized packets, with up to `depth` waiting for a reply.
async fn write(afc: &mut AfcClient, fd: u64, data: &[u8], chunk: usize, depth: usize) -> Result<()> {
    if depth <= 1 {
        for c in data.chunks(chunk) {
            fd::write(afc, fd, c).await?;
        }
        return Ok(());
    }
    let mut raw = Raw { num: 1 << 32 };
    let mut inflight = 0;
    for c in data.chunks(chunk) {
        if inflight == depth {
            afc.read().await?;
            inflight -= 1;
        }
        let p = raw.packet(AfcOpcode::Write, fd.to_le_bytes().to_vec(), c.to_vec());
        afc.send(p).await?;
        inflight += 1;
    }
    for _ in 0..inflight {
        afc.read().await?;
    }
    Ok(())
}

/// Reads `total` bytes in `chunk`-sized requests, with up to `depth` outstanding.
async fn read(afc: &mut AfcClient, fd: u64, total: usize, chunk: usize, depth: usize) -> Result<usize> {
    let mut got = 0;
    if depth <= 1 {
        while got < total {
            let d = fd::read(afc, fd, chunk.min(total - got)).await?;
            if d.is_empty() {
                break;
            }
            got += d.len();
        }
        return Ok(got);
    }
    let mut raw = Raw { num: 1 << 32 };
    let (mut asked, mut inflight) = (0usize, 0);
    while got < total {
        while inflight < depth && asked < total {
            let n = chunk.min(total - asked) as u64;
            let header = [fd.to_le_bytes(), n.to_le_bytes()].concat();
            afc.send(raw.packet(AfcOpcode::Read, header, vec![])).await?;
            asked += n as usize;
            inflight += 1;
        }
        let r = afc.read().await?;
        inflight -= 1;
        if r.payload.is_empty() {
            break;
        }
        got += r.payload.len();
    }
    for _ in 0..inflight {
        afc.read().await?;
    }
    Ok(got)
}

async fn run() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let want = args.next().context("usage: bench <app> [MB]")?;
    let mb: usize = args.next().map(|s| s.parse()).transpose()?.unwrap_or(256);
    let link = if args.next().is_some_and(|a| a.eq_ignore_ascii_case("wifi")) { Link::Wifi } else { Link::Usb };
    let total = mb * 1024 * 1024;

    let dev = Device::open(None, link).await?;
    let app = dev
        .shared_apps()
        .await?
        .into_iter()
        .find(|a| a.bundle_id.eq_ignore_ascii_case(&want) || a.name.eq_ignore_ascii_case(&want))
        .context("no such app")?;
    let mut docs = dev.documents(&app.bundle_id).await?;
    docs.raw().remove_all(DIR).await.ok();
    docs.raw().mk_dir(DIR).await?;
    let data: Vec<u8> = (0..total).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8).collect();
    println!("{} MB per test, {} over {}\n", mb, app.name, if dev.via_wifi { "Wi-Fi" } else { "USB" });

    println!("writes (one file, chunk size, chunks waiting for a reply)");
    for (chunk_kb, depth) in [(256, 1), (1024, 1), (4096, 1), (8192, 1), (1024, 2), (1024, 4), (1024, 8), (4096, 4), (8192, 4)] {
        let fdw = open(&mut docs, "w.bin", AfcFopenMode::Wr).await?;
        let t = Instant::now();
        let r = write(docs.raw(), fdw, &data, chunk_kb * 1024, depth).await;
        let speed = mbps(total, t);
        fd::close(docs.raw(), fdw).await.ok();
        match r {
            Ok(()) => println!("  {:>5} KB x{depth}: {speed:7.1} MB/s", chunk_kb),
            Err(e) => {
                println!("  {:>5} KB x{depth}: failed: {e:#}", chunk_kb);
                // A failed pipelined run can leave the connection out of step: start a fresh one.
                docs = dev.documents(&app.bundle_id).await?;
            }
        }
    }
    println!("
writes in bursts (each burst waits for all its replies before the next)");
    for burst_mb in [4usize, 8, 16, 32] {
        let fdw = open(&mut docs, "w.bin", AfcFopenMode::Wr).await?;
        let t = Instant::now();
        for c in data.chunks(burst_mb * 1024 * 1024) {
            fd::write_burst(docs.raw(), fdw, c).await?;
        }
        println!("  {burst_mb:>2} MB bursts: {:7.1} MB/s", mbps(total, t));
        fd::close(docs.raw(), fdw).await?;
    }
    if std::env::var_os("BENCH_WRITES_ONLY").is_some() {
        docs.raw().remove_all(DIR).await?;
        return Ok(());
    }
    let size = docs.stat("docdrop-bench/w.bin").await?.map(|e| e.size).unwrap_or(0);
    if size as usize != total {
        bail!("written file is {size} bytes, expected {total}");
    }

    println!("\nreads");
    for (chunk_kb, depth) in [(256, 1), (1024, 1), (4096, 1), (8192, 1), (1024, 4), (1024, 8), (4096, 4)] {
        let fdr = open(&mut docs, "w.bin", AfcFopenMode::RdOnly).await?;
        let t = Instant::now();
        let r = read(docs.raw(), fdr, total, chunk_kb * 1024, depth).await;
        let speed = r.as_ref().map(|&n| mbps(n, t)).unwrap_or(0.0);
        fd::close(docs.raw(), fdr).await.ok();
        match r {
            Ok(n) if n == total => println!("  {:>5} KB x{depth}: {speed:7.1} MB/s", chunk_kb),
            Ok(n) => println!("  {chunk_kb:>5} KB x{depth}: short read, {n} of {total} bytes"),
            Err(e) => {
                println!("  {:>5} KB x{depth}: failed: {e:#}", chunk_kb);
                docs = dev.documents(&app.bundle_id).await?;
            }
        }
    }

    println!("\nparallel connections, each writing its own file (1 MB chunks, one at a time)");
    for n in [2usize, 4] {
        let per = total / n;
        let mut set = tokio::task::JoinSet::new();
        let t = Instant::now();
        for i in 0..n {
            let mut d = dev.documents(&app.bundle_id).await?;
            let part = data[..per].to_vec();
            set.spawn(async move {
                let f = fd::open(d.raw(), &format!("{DIR}/p{i}.bin"), AfcFopenMode::Wr).await?;
                write(d.raw(), f, &part, 1024 * 1024, 1).await?;
                fd::close(d.raw(), f).await?;
                anyhow::Ok(())
            });
        }
        while let Some(r) = set.join_next().await {
            r??;
        }
        println!("  {n} connections: {:7.1} MB/s total", mbps(per * n, t));
    }

    println!("\nsmall files (open, write, close each)");
    let small = 100 * 1024;
    let count = 200;
    let t = Instant::now();
    for i in 0..count {
        let f = open(&mut docs, &format!("s{i}.bin"), AfcFopenMode::Wr).await?;
        fd::write(docs.raw(), f, &data[..small]).await?;
        fd::close(docs.raw(), f).await?;
    }
    let secs = t.elapsed().as_secs_f64();
    println!("  {count} x 100 KB: {:.0} files/s, {:.1} MB/s", count as f64 / secs, mbps(small * count, t));

    docs.raw().remove_all(DIR).await?;
    println!("\ncleaned up {DIR}");
    Ok(())
}

#[tokio::main]
async fn main() {
    if let Err(e) = run().await {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}
