//! The bytes of a job on the link (ALPN `aivory/work/1`).
//!
//! Messages are JSON in the frames of the link. A file list and the files travel as a blob: a
//! row of frames with at most 4 MB of data, each one compressed when that helps, and an empty
//! frame at the end. In a file blob each file is its number in the wanted list (`u32`), its
//! size (`u64`), and its bytes, so that many small files travel in one go.

use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use aivory_link::frame::{read_frame, write_frame};
use aivory_link::iroh::endpoint::{RecvStream, SendStream};
use serde_json::Value;
use tokio::sync::mpsc;

/// The data of one frame before the compression.
const PART: usize = 4 * 1024 * 1024;
/// Frames in memory between the disk and the link.
const QUEUE: usize = 4;
/// The largest file list (text form).
const MAX_LIST: usize = 512 * 1024 * 1024;

pub async fn send_json(s: &mut SendStream, v: &Value) -> io::Result<()> {
    write_frame(s, v.to_string().as_bytes()).await
}

/// `None`: the other side finished the stream.
pub async fn recv_json(r: &mut RecvStream) -> io::Result<Option<Value>> {
    match read_frame(r).await? {
        Some(frame) => serde_json::from_slice(&frame)
            .map(Some)
            .map_err(io::Error::other),
        None => Ok(None),
    }
}

/// Byte 0: 1 = zstd, 0 = as it is.
fn pack(data: &[u8]) -> Vec<u8> {
    if let Ok(small) = zstd::bulk::compress(data, 1)
        && small.len() < data.len() / 20 * 19
    {
        let mut out = Vec::with_capacity(small.len() + 1);
        out.push(1);
        out.extend_from_slice(&small);
        return out;
    }
    let mut out = Vec::with_capacity(data.len() + 1);
    out.push(0);
    out.extend_from_slice(data);
    out
}

fn unpack(frame: &[u8]) -> io::Result<Vec<u8>> {
    match frame.split_first() {
        Some((0, rest)) if rest.len() <= PART => Ok(rest.to_vec()),
        Some((1, rest)) => zstd::bulk::decompress(rest, PART),
        // The other side stopped: a JSON message with the reason.
        Some((b'{', _)) => {
            let value: Value = serde_json::from_slice(frame).unwrap_or(Value::Null);
            let why = value["error"]
                .as_str()
                .unwrap_or("damaged data on the link");
            Err(io::Error::new(io::ErrorKind::PermissionDenied, why))
        }
        _ => Err(io::Error::other("damaged data on the link")),
    }
}

/// Send bytes that are in memory (a file list).
pub async fn send_blob(s: &mut SendStream, data: &[u8]) -> io::Result<()> {
    for part in data.chunks(PART) {
        write_frame(s, &pack(part)).await?;
    }
    write_frame(s, &[]).await
}

pub async fn recv_blob(r: &mut RecvStream) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let frame = read_frame(r).await?.ok_or(io::ErrorKind::UnexpectedEof)?;
        if frame.is_empty() {
            return Ok(out);
        }
        out.extend(unpack(&frame)?);
        if out.len() > MAX_LIST {
            return Err(io::Error::other("the file list is too large"));
        }
    }
}

struct Parts {
    tx: mpsc::Sender<Vec<u8>>,
    buf: Vec<u8>,
}

impl Parts {
    fn flush_part(&mut self) -> io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let frame = pack(&self.buf);
        self.buf.clear();
        self.tx
            .blocking_send(frame)
            .map_err(|_| io::ErrorKind::BrokenPipe.into())
    }
}

impl Write for Parts {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let n = data.len().min(PART - self.buf.len());
        self.buf.extend_from_slice(&data[..n]);
        if self.buf.len() == PART {
            self.flush_part()?;
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Send the files. `sent` counts the bytes before the compression. A file whose size is not the
/// promised one ends the transfer: the folder changed, and the caller scans again.
pub async fn send_files(
    s: &mut SendStream,
    files: Vec<(u32, PathBuf, u64)>,
    sent: Arc<AtomicU64>,
) -> io::Result<()> {
    let (tx, mut rx) = mpsc::channel(QUEUE);
    let reader = tokio::task::spawn_blocking(move || -> io::Result<()> {
        let mut out = Parts {
            tx,
            buf: Vec::with_capacity(PART),
        };
        for (number, path, size) in files {
            out.write_all(&number.to_le_bytes())?;
            out.write_all(&size.to_le_bytes())?;
            let mut file = File::open(&path)?.take(size);
            let mut left = size;
            let mut buf = vec![0u8; (size.min(256 * 1024) as usize).max(1)];
            while left > 0 {
                let n = file.read(&mut buf)?;
                if n == 0 {
                    return Err(io::Error::other(CHANGED));
                }
                out.write_all(&buf[..n])?;
                left -= n as u64;
                sent.fetch_add(n as u64, Ordering::Relaxed);
            }
        }
        out.flush_part()
    });
    while let Some(frame) = rx.recv().await {
        write_frame(s, &frame).await?;
    }
    reader.await.map_err(io::Error::other)??;
    write_frame(s, &[]).await
}

/// The text of the error when a file changed while it was sent.
pub const CHANGED: &str = "a file changed during the copy";

struct Incoming {
    rx: mpsc::Receiver<Vec<u8>>,
    buf: Vec<u8>,
    at: usize,
}

impl Read for Incoming {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        while self.at == self.buf.len() {
            let Some(frame) = self.rx.blocking_recv() else {
                return Ok(0);
            };
            self.buf = unpack(&frame)?;
            self.at = 0;
        }
        let n = out.len().min(self.buf.len() - self.at);
        out[..n].copy_from_slice(&self.buf[self.at..self.at + n]);
        self.at += n;
        Ok(n)
    }
}

/// What the receiver does with one file: the number, and a reader of exactly its bytes.
pub type Sink = Box<dyn FnMut(u32, u64, &mut dyn Read) -> io::Result<()> + Send>;

/// Receive the files of [`send_files`]. `sink` runs on a blocking thread.
pub async fn recv_files(r: &mut RecvStream, mut sink: Sink) -> io::Result<()> {
    let (tx, rx) = mpsc::channel::<Vec<u8>>(QUEUE);
    let writer = tokio::task::spawn_blocking(move || -> io::Result<()> {
        let mut input = Incoming {
            rx,
            buf: Vec::new(),
            at: 0,
        };
        loop {
            let mut head = [0u8; 12];
            match input.read(&mut head[..1])? {
                0 => return Ok(()),
                _ => input.read_exact(&mut head[1..])?,
            }
            let number = u32::from_le_bytes([head[0], head[1], head[2], head[3]]);
            let size = u64::from_le_bytes([
                head[4], head[5], head[6], head[7], head[8], head[9], head[10], head[11],
            ]);
            let mut body = (&mut input).take(size);
            sink(number, size, &mut body)?;
            if body.limit() != 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
        }
    });
    let mut ended = false;
    loop {
        let frame = match read_frame(r).await {
            Ok(Some(frame)) => frame,
            Ok(None) => break,
            Err(e) => {
                drop(tx);
                let _ = writer.await;
                return Err(e);
            }
        };
        if frame.is_empty() {
            ended = true;
            break;
        }
        // The writer stopped with an error: read it below.
        if tx.send(frame).await.is_err() {
            break;
        }
    }
    drop(tx);
    writer.await.map_err(io::Error::other)??;
    if ended {
        Ok(())
    } else {
        Err(io::ErrorKind::UnexpectedEof.into())
    }
}

/// Write one file from `body`: a `.part` file, the hash check, then the rename. A program can
/// hold the old file for a moment on Windows, so the rename tries again.
pub fn store(target: &Path, body: &mut dyn Read, hash: &str, exec: bool) -> io::Result<()> {
    if let Some(dir) = target.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut name = target.file_name().unwrap_or_default().to_os_string();
    name.push(".aivory-part");
    let part = target.with_file_name(name);
    let mut h = blake3::Hasher::new();
    {
        let mut file = File::create(&part)?;
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = body.read(&mut buf)?;
            if n == 0 {
                break;
            }
            h.update(&buf[..n]);
            file.write_all(&buf[..n])?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = if exec { 0o755 } else { 0o644 };
            file.set_permissions(std::fs::Permissions::from_mode(mode))?;
        }
        #[cfg(not(unix))]
        let _ = exec;
    }
    if h.finalize().to_hex().as_str() != hash {
        let _ = std::fs::remove_file(&part);
        return Err(io::Error::other(CHANGED));
    }
    let mut last = None;
    for wait in [0u64, 50, 200, 500, 1000] {
        std::thread::sleep(std::time::Duration::from_millis(wait));
        match std::fs::rename(&part, target) {
            Ok(()) => return Ok(()),
            Err(e) => last = Some(e),
        }
    }
    let _ = std::fs::remove_file(&part);
    Err(io::Error::other(format!(
        "cannot replace {}: {}",
        target.display(),
        last.map(|e| e.to_string()).unwrap_or_default()
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_part_is_smaller_when_that_helps() {
        let text = vec![b'a'; 100_000];
        let small = pack(&text);
        assert_eq!(small[0], 1);
        assert!(small.len() < 1000);
        assert_eq!(unpack(&small).unwrap(), text);
        let mut noise = vec![0u8; 100_000];
        getrandom::fill(&mut noise).unwrap();
        let same = pack(&noise);
        assert_eq!(same[0], 0);
        assert_eq!(unpack(&same).unwrap(), noise);
        assert!(unpack(&[7, 1, 2]).is_err());
    }

    #[test]
    fn a_wrong_hash_leaves_the_old_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a/b.txt");
        let hash = blake3::hash(b"new").to_hex().to_string();
        store(&file, &mut &b"new"[..], &hash, false).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"new");
        assert!(store(&file, &mut &b"bad"[..], &hash, false).is_err());
        assert_eq!(std::fs::read(&file).unwrap(), b"new");
        assert_eq!(std::fs::read_dir(dir.path().join("a")).unwrap().count(), 1);
    }
}
