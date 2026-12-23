//! A log file kept packed in the archive (`docs/SCALING.md`, section 6).
//!
//! A server of a cluster gives the archive each checkpoint's pages
//! (`layer.rs`), and its log files are then the larger part of what the
//! archive holds of a database. They are rows, written once and read
//! again only to restore or to carry a history on, and what they hold
//! repeats: packed (`pack.rs`), a log file takes about three quarters
//! of its bytes.
//!
//! ```text
//! 8 bytes    "dbpacked"
//! ...        the file's bytes in blocks of 64 KiB, each packed by itself,
//!            or kept as it is where packing does not save a sixteenth
//! 4 each     how many bytes each block takes here
//! 8          how many bytes the file is
//! 4          a checksum of everything but the blocks
//! ```
//!
//! What says where the blocks are follows them, as in a layer and for
//! the same reason: how many bytes a block takes is known once it is
//! packed, and the file is written from its first byte to its last.
//! The blocks have no checksum of their own. A log file's records have
//! theirs, and whoever reads one checks them.
//!
//! Only a server that keeps its pages in layers writes its log files so:
//! its archive is one that a build without `cluster` cannot use as it
//! is. Any build with `cluster` reads both, telling them apart by how
//! they begin.

use std::io;
use std::sync::{Arc, Mutex};

use crate::vfs::{read_exact_at, File};

const MAGIC: &[u8; 8] = b"dbpacked";
const BLOCK: usize = 64 << 10;
/// What follows the lengths: the file's length, and the checksum.
const END: usize = 8 + 4;
/// How much of a packed file's end is read to open it, to begin with:
/// the lengths of a thousand blocks, which is a log file of 64 MiB.
/// (Of five, where it is tested.)
const GUESS: usize = if cfg!(test) { 32 } else { 4096 };

fn unsupported(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, what.to_string())
}

fn damaged(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("a packed log file of the archive is damaged: {what}"))
}

fn checksum(lens: &[u8], len: u64) -> [u8; 4] {
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(MAGIC);
    hasher.update(lens);
    hasher.update(&len.to_le_bytes());
    hasher.finalize().to_le_bytes()
}

struct Written {
    /// The bytes of the block being filled.
    block: Vec<u8>,
    /// How many bytes were written through this, and into `out`.
    len: u64,
    at: u64,
    /// What follows the blocks: how many bytes each took.
    lens: Vec<u8>,
}

/// What is written through it, from the first byte on, goes to `out`
/// packed. `finish` writes the end, without which it is no file.
pub(crate) struct Packing<'a> {
    out: &'a dyn File,
    written: Mutex<Written>,
}

impl<'a> Packing<'a> {
    pub(crate) fn new(out: &'a dyn File) -> io::Result<Packing<'a>> {
        out.write_at(MAGIC, 0)?;
        Ok(Packing { out, written: Mutex::new(Written { block: Vec::with_capacity(BLOCK), len: 0, at: MAGIC.len() as u64, lens: Vec::new() }) })
    }

    fn put(&self, written: &mut Written, bytes: &[u8]) -> io::Result<()> {
        self.out.write_at(bytes, written.at)?;
        self.out.write_back(written.at, bytes.len() as u64)?;
        written.at += bytes.len() as u64;
        Ok(())
    }

    /// Writes the block being filled, packed if that is worth it.
    fn put_block(&self, written: &mut Written) -> io::Result<()> {
        let block = std::mem::take(&mut written.block);
        // Fewer bytes than the block, then, however short it is: one
        // that takes as many as its block is one kept as it is.
        let packed = crate::pack::pack(&block, block.len() * 15 / 16);
        let kept = packed.as_deref().unwrap_or(&block);
        written.lens.extend_from_slice(&(kept.len() as u32).to_le_bytes());
        self.put(written, kept)
    }

    pub(crate) fn finish(self) -> io::Result<()> {
        let mut written = self.written.lock().unwrap();
        if !written.block.is_empty() {
            self.put_block(&mut written)?;
        }
        let mut end = std::mem::take(&mut written.lens);
        let crc = checksum(&end, written.len);
        end.extend_from_slice(&written.len.to_le_bytes());
        end.extend_from_slice(&crc);
        self.put(&mut written, &end)
    }
}

impl File for Packing<'_> {
    fn read_at(&self, _buf: &mut [u8], _offset: u64) -> io::Result<usize> {
        Err(unsupported("a file being packed is not read"))
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<()> {
        let mut written = self.written.lock().unwrap();
        if offset != written.len {
            return Err(unsupported("a file being packed is written from its first byte to its last"));
        }
        for some in buf.chunks(BLOCK) {
            // Up to the end of the block being filled, then the rest.
            let (fills, rest) = some.split_at(some.len().min(BLOCK - written.block.len()));
            for part in [fills, rest] {
                written.block.extend_from_slice(part);
                written.len += part.len() as u64;
                if written.block.len() == BLOCK {
                    self.put_block(&mut written)?;
                }
            }
        }
        Ok(())
    }

    fn sync(&self) -> io::Result<()> {
        Ok(())
    }

    fn len(&self) -> io::Result<u64> {
        Ok(self.written.lock().unwrap().len)
    }

    fn set_len(&self, _len: u64) -> io::Result<()> {
        Err(unsupported("a file being packed is not cut or grown"))
    }
}

/// `file` as the file it was packed from, if it is a packed one, and as
/// it is if not.
pub(crate) fn unpacked(file: Arc<dyn File>) -> io::Result<Arc<dyn File>> {
    Ok(match Unpacked::open(&file)? {
        Some(unpacked) => Arc::new(unpacked),
        None => file,
    })
}

/// A packed file, read as the file it was made from.
pub(crate) struct Unpacked {
    file: Arc<dyn File>,
    len: u64,
    /// Where each block begins in the file, and where the last ends.
    starts: Vec<u64>,
    /// The block last read, and its bytes.
    held: Mutex<(usize, Vec<u8>)>,
}

impl Unpacked {
    /// `file` as the file it was packed from, or `None` if it is not a
    /// packed one.
    fn open(file: &Arc<dyn File>) -> io::Result<Option<Unpacked>> {
        let size = file.len()?;
        let mut magic = [0u8; 8];
        if file.read_at(&mut magic, 0)? < magic.len() || &magic != MAGIC {
            return Ok(None);
        }
        let room = size - MAGIC.len() as u64;
        // Its last `most` bytes.
        let last = |most: usize| -> io::Result<Vec<u8>> {
            let most = room.min(most as u64);
            let mut end = vec![0u8; most as usize];
            read_exact_at(&**file, &mut end, size - most)?;
            Ok(end)
        };
        let mut end = last(GUESS)?;
        let Some(told) = end.len().checked_sub(END) else { return Err(damaged("it ends before it says how long it is")) };
        let len = u64::from_le_bytes(end[told..told + 8].try_into().unwrap());
        let blocks = len.div_ceil(BLOCK as u64);
        let lens = blocks.checked_mul(4).filter(|lens| lens + END as u64 <= room).ok_or_else(|| damaged("it is shorter than what it says of its blocks"))? as usize;
        if lens + END > end.len() {
            end = last(lens + END)?;
        }
        let (lens, crc) = (&end[end.len() - END - lens..end.len() - END], &end[end.len() - 4..]);
        if checksum(lens, len) != crc {
            return Err(damaged("what it says of its blocks fails its checksum"));
        }
        let mut starts = Vec::with_capacity(blocks as usize + 1);
        let mut next = MAGIC.len() as u64;
        starts.push(next);
        for taken in lens.chunks_exact(4) {
            next += u64::from(u32::from_le_bytes(taken.try_into().unwrap()));
            starts.push(next);
        }
        if next != size - (lens.len() + END) as u64 {
            return Err(damaged("its blocks are not as long as it says"));
        }
        Ok(Some(Unpacked { file: file.clone(), len, starts, held: Mutex::new((usize::MAX, Vec::new())) }))
    }

    fn block(&self, block: usize) -> io::Result<Vec<u8>> {
        let whole = (self.len - (block * BLOCK) as u64).min(BLOCK as u64) as usize;
        let mut kept = vec![0u8; (self.starts[block + 1] - self.starts[block]) as usize];
        read_exact_at(&*self.file, &mut kept, self.starts[block])?;
        if kept.len() == whole {
            return Ok(kept);
        }
        crate::pack::unpack(&kept, whole).ok_or_else(|| damaged(&format!("its block {block} does not unpack")))
    }
}

impl File for Unpacked {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        let want = (buf.len() as u64).min(self.len.saturating_sub(offset)) as usize;
        let mut held = self.held.lock().unwrap();
        let mut done = 0;
        while done < want {
            let at = offset + done as u64;
            let block = (at / BLOCK as u64) as usize;
            if held.0 != block {
                *held = (block, self.block(block)?);
            }
            let from = (at % BLOCK as u64) as usize;
            let n = (want - done).min(held.1.len() - from);
            buf[done..done + n].copy_from_slice(&held.1[from..from + n]);
            done += n;
        }
        Ok(want)
    }

    fn write_at(&self, _buf: &[u8], _offset: u64) -> io::Result<()> {
        Err(unsupported("a packed file is not written into"))
    }

    fn sync(&self) -> io::Result<()> {
        Ok(())
    }

    fn len(&self) -> io::Result<u64> {
        Ok(self.len)
    }

    fn set_len(&self, _len: u64) -> io::Result<()> {
        Err(unsupported("a packed file is not cut or grown"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vfs::{MemVfs, Rng, Vfs};
    use std::path::Path;

    /// Bytes that pack, bytes that do not, and bytes that pack a
    /// little: less than is worth it.
    fn bytes(rng: &mut Rng, kind: u64, len: usize) -> Vec<u8> {
        let mut bytes: Vec<u8> = (0..len).map(|_| rng.next() as u8).collect();
        match kind % 3 {
            0 => {
                for (n, row) in bytes.chunks_mut(48).enumerate() {
                    let text = format!("an order line, number {n:06}, of item {:04}; ", rng.below(50));
                    let len = row.len().min(text.len());
                    row[..len].copy_from_slice(&text.as_bytes()[..len]);
                }
            }
            1 => {}
            _ => bytes.iter_mut().take(len / 32).for_each(|byte| *byte = 7),
        }
        bytes
    }

    /// `content` written through a `Packing` in pieces of `piece`
    /// bytes, as the file that is then in `vfs`.
    fn packed(vfs: &MemVfs, content: &[u8], piece: usize) -> Arc<dyn File> {
        let file = vfs.open(Path::new("/packed"), true).unwrap();
        file.set_len(0).unwrap();
        let packing = Packing::new(&*file).unwrap();
        let mut at = 0u64;
        for some in content.chunks(piece) {
            packing.write_at(some, at).unwrap();
            at += some.len() as u64;
            assert_eq!(packing.len().unwrap(), at);
        }
        packing.finish().unwrap();
        file
    }

    // R-O23: a file written through the packing is read back as it
    // was, from any byte to any other, and takes less where it repeats.
    #[test]
    fn a_packed_file_is_read_as_the_file_it_was_made_from() {
        let mut rng = Rng::new(3);
        // Of every kind of block, with ends on a block's and between.
        for (blocks, more, piece) in [(0, 0, 1), (0, 1, 1), (0, 700, 64), (1, 0, BLOCK), (1, 1, 5_000), (3, 0, 100_000), (4, 12_345, 70_000), (7, BLOCK - 1, 1 << 20)] {
            let mut content = Vec::new();
            for block in 0..blocks as u64 + 1 {
                let len = if block < blocks as u64 { BLOCK } else { more };
                content.extend(bytes(&mut rng, block, len));
            }
            let vfs = MemVfs::new();
            let file = packed(&vfs, &content, piece);
            let unpacked = Unpacked::open(&file).unwrap().expect("a packed file");
            assert_eq!(unpacked.len().unwrap(), content.len() as u64);
            let mut whole = vec![0u8; content.len() + 10];
            assert_eq!(unpacked.read_at(&mut whole, 0).unwrap(), content.len());
            assert!(whole[..content.len()] == content[..], "{blocks} blocks and {more} bytes");
            for _ in 0..50 {
                let from = rng.below(content.len() as u64 + 1) as usize;
                let len = rng.below(3 * BLOCK as u64) as usize;
                let mut some = vec![0u8; len];
                let read = unpacked.read_at(&mut some, from as u64).unwrap();
                assert_eq!(read, len.min(content.len() - from));
                assert!(some[..read] == content[from..from + read], "{read} bytes from {from}");
            }
            assert_eq!(unpacked.read_at(&mut whole, content.len() as u64 + 5).unwrap(), 0);
            // A block is kept packed where that saves a sixteenth of
            // it, and as it is otherwise.
            let size = file.len().unwrap();
            let kept: Vec<u64> = unpacked.starts.windows(2).map(|pair| pair[1] - pair[0]).collect();
            assert_eq!(kept.len(), content.len().div_ceil(BLOCK));
            assert_eq!(size, 8 + kept.iter().sum::<u64>() + kept.len() as u64 * 4 + 12);
            for (block, kept) in kept.iter().enumerate() {
                let whole = (content.len() - block * BLOCK).min(BLOCK) as u64;
                match block % 3 {
                    0 if whole >= 256 => assert!(*kept < whole / 2, "block {block} of {whole} bytes that repeat takes {kept}"),
                    0 => assert!(*kept <= whole),
                    _ => assert_eq!(*kept, whole, "block {block}"),
                }
            }
        }
    }

    // R-O23: a packed file is written from its first byte to its last,
    // and is no file until it is finished.
    #[test]
    fn a_file_being_packed_is_written_in_order_and_finished() {
        let vfs = MemVfs::new();
        let file = vfs.open(Path::new("/packed"), true).unwrap();
        let packing = Packing::new(&*file).unwrap();
        packing.write_at(b"some bytes", 0).unwrap();
        for at in [0, 9, 11] {
            assert_eq!(packing.write_at(b"more", at).unwrap_err().kind(), io::ErrorKind::Unsupported, "at {at}");
        }
        assert!(packing.read_at(&mut [0u8; 4], 0).is_err() && packing.set_len(4).is_err());
        packing.sync().unwrap();
        assert!(Unpacked::open(&file).is_err(), "it is not finished");
        packing.write_at(b" and more", 10).unwrap();
        packing.finish().unwrap();
        let unpacked = Unpacked::open(&file).unwrap().unwrap();
        let mut back = vec![0u8; 19];
        read_exact_at(&unpacked, &mut back, 0).unwrap();
        assert_eq!(back, b"some bytes and more");
        assert!(unpacked.write_at(b"x", 0).is_err() && unpacked.set_len(4).is_err());
        unpacked.sync().unwrap();
    }

    // R-O23: a file that is not a packed one is told from one by how
    // it begins, and a packed one that is damaged is said to be.
    #[test]
    fn a_damaged_packed_file_is_not_read_as_a_whole_one() {
        let mut rng = Rng::new(9);
        let vfs = MemVfs::new();
        for plain in [&b""[..], b"dbpacke", b"a log file's own first bytes, which are not these eight"] {
            let file = vfs.open(Path::new("/plain"), true).unwrap();
            file.set_len(0).unwrap();
            file.write_at(plain, 0).unwrap();
            assert!(Unpacked::open(&file).unwrap().is_none());
        }
        // Three blocks and a part of one: the first packs.
        let content: Vec<u8> = (0..4u64).flat_map(|block| bytes(&mut rng, block, if block < 3 { BLOCK } else { 999 })).collect();
        let changed = |change: &dyn Fn(&mut Vec<u8>)| {
            let file = packed(&vfs, &content, 30_000);
            let mut raw = vec![0u8; file.len().unwrap() as usize];
            read_exact_at(&*file, &mut raw, 0).unwrap();
            change(&mut raw);
            file.set_len(0).unwrap();
            file.write_at(&raw, 0).unwrap();
            Unpacked::open(&file)
        };
        // Its end with a checksum that is true of it again.
        let sealed = |raw: &mut Vec<u8>, blocks: usize| {
            let end = raw.len();
            let crc = checksum(&raw[end - 12 - blocks * 4..end - 12], u64::from_le_bytes(raw[end - 12..end - 4].try_into().unwrap()));
            raw[end - 4..].copy_from_slice(&crc);
        };
        assert!(changed(&|_| {}).unwrap().is_some());
        assert!(changed(&|raw| sealed(raw, 4)).unwrap().is_some(), "the test's own checksum is the file's");
        // A byte changed of its checksum, of its length (by one, and by
        // more than it could be), of a block's length.
        for back in [1usize, 12, 6, 13, 12 + 4 * 4] {
            assert!(changed(&|raw| { let at = raw.len() - back; raw[at] ^= 1; }).is_err(), "{back} bytes from its end");
        }
        // Cut short, cut to its first eight bytes, or with more after it.
        assert!(changed(&|raw| { raw.pop(); }).is_err());
        assert!(changed(&|raw| raw.truncate(8)).is_err());
        assert!(changed(&|raw| raw.truncate(19)).is_err());
        assert!(changed(&|raw| raw.push(0)).is_err());
        // A length that its checksum is true of, with fewer blocks
        // than it takes or more.
        for len in [BLOCK as u64 * 4 + 1, BLOCK as u64 * 2, u64::MAX] {
            assert!(changed(&|raw| {
                let at = raw.len() - 12;
                raw[at..at + 8].copy_from_slice(&len.to_le_bytes());
                sealed(raw, 4);
            })
            .is_err());
        }
        // Blocks that are not as long as it says, with a checksum that
        // is true of what it says.
        assert!(changed(&|raw| {
            let at = raw.len() - 12 - 4;
            raw[at..at + 4].copy_from_slice(&998u32.to_le_bytes());
            sealed(raw, 4);
        })
        .is_err());
        // A packed block that does not unpack is found when it is read,
        // and the others are read as they were.
        let unpacked = changed(&|raw| raw[8..40].fill(0xFF)).unwrap().unwrap();
        let mut some = vec![0u8; 100];
        let said = unpacked.read_at(&mut some, 10).unwrap_err().to_string();
        assert!(said.contains("block 0 does not unpack"), "{said}");
        read_exact_at(&unpacked, &mut some, BLOCK as u64 * 2 - 50).unwrap();
        assert!(some[..] == content[BLOCK * 2 - 50..BLOCK * 2 + 50]);
    }
}
