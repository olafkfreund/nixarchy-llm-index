//! Atomically published sign vectors for Hamming-distance search.
use memmap2::Mmap;
use rustix::fs::OFlags;
use std::collections::BinaryHeap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

const MAGIC: &[u8; 8] = b"LLMIVB01";
const DIM: usize = 512;
const HEADER: usize = 24;
const RECORD: usize = 80;

pub fn sign_bits(v: &[u8]) -> Option<[u64; 8]> {
    if v.len() != DIM {
        return None;
    }
    let mut bits = [0; 8];
    for (i, &byte) in v.iter().enumerate() {
        if byte as i8 > 0 {
            bits[i / 64] |= 1 << (i % 64);
        }
    }
    Some(bits)
}

pub fn write(path: &Path, rows: impl Iterator<Item = (i64, i64, [u64; 8])>) -> io::Result<()> {
    let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
    let mut n = 0u64;
    let (temp, file) = loop {
        let mut temp_name = name.to_owned();
        temp_name.push(format!(".{}.{n}.tmp", std::process::id()));
        let temp = path.with_file_name(temp_name);
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)
        {
            Ok(file) => break (temp, file),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => n += 1,
            Err(e) => return Err(e),
        }
    };
    let result = (|| {
        let mut out = BufWriter::new(file);
        out.write_all(MAGIC)?;
        out.write_all(&(DIM as u32).to_le_bytes())?;
        out.write_all(&[0; 12])?;
        let mut count = 0u64;
        for (chunk, file, bits) in rows {
            out.write_all(&chunk.to_le_bytes())?;
            out.write_all(&file.to_le_bytes())?;
            for word in bits {
                out.write_all(&word.to_le_bytes())?;
            }
            count += 1;
        }
        out.seek(SeekFrom::Start(16))?;
        out.write_all(&count.to_le_bytes())?;
        out.flush()?;
        out.get_ref().sync_all()?;
        fs::rename(&temp, path)
    })();
    if let Err(e) = result {
        let _ = fs::remove_file(temp);
        return Err(e);
    }
    File::open(path.with_file_name("."))?.sync_all()
}

pub struct Mapped {
    map: Mmap,
    id: (u64, u64),
}

impl Mapped {
    pub fn open(path: &Path) -> Option<Self> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
            .open(path)
            .ok()?;
        let meta = file.metadata().ok()?;
        if !meta.is_file() || meta.len() < HEADER as u64 {
            return None;
        }
        // SAFETY: the writer only replaces files by rename, never modifying a mapped inode.
        let map = unsafe { Mmap::map(&file).ok()? };
        let header = map.get(..HEADER)?;
        let count = u64::from_le_bytes(header[16..24].try_into().ok()?);
        let len = count
            .checked_mul(RECORD as u64)?
            .checked_add(HEADER as u64)?;
        if &header[..8] != MAGIC
            || header[8..12] != (DIM as u32).to_le_bytes()
            || len != meta.len()
            || len != map.len() as u64
        {
            return None;
        }
        Some(Self {
            map,
            id: (meta.dev(), meta.ino()),
        })
    }

    pub fn id(&self) -> (u64, u64) {
        self.id
    }

    pub fn nearest(&self, q: &[u64; 8], eligible: &[u64], k: usize) -> Vec<i64> {
        let mut best = BinaryHeap::new();
        if k == 0 {
            return Vec::new();
        }
        for row in self.map[HEADER..].as_chunks::<RECORD>().0 {
            let file = i64::from_le_bytes(row[8..16].try_into().unwrap());
            let Ok(file) = usize::try_from(file) else {
                continue;
            };
            if eligible
                .get(file / 64)
                .is_none_or(|word| word & (1 << (file % 64)) == 0)
            {
                continue;
            }
            let distance: u32 = row[16..]
                .as_chunks::<8>()
                .0
                .iter()
                .zip(q)
                .map(|(word, query)| (u64::from_le_bytes(*word) ^ query).count_ones())
                .sum();
            let candidate = (distance, i64::from_le_bytes(row[..8].try_into().unwrap()));
            if best.len() < k {
                best.push(candidate);
            } else if candidate < *best.peek().unwrap() {
                *best.peek_mut().unwrap() = candidate;
            }
        }
        best.into_sorted_vec()
            .into_iter()
            .map(|(_, chunk)| chunk)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{MetadataExt, symlink};
    use std::path::PathBuf;

    fn path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("llm-index-vecfile-{}-{name}", std::process::id()))
    }

    #[test]
    fn signs_use_signed_bytes() {
        let mut bytes = [0; 512];
        bytes[1] = 255;
        bytes[2] = 128;
        bytes[63] = 127;
        bytes[64] = 1;
        bytes[511] = 3;
        assert_eq!(
            sign_bits(&bytes),
            Some([1 << 63, 1, 0, 0, 0, 0, 0, 1 << 63])
        );
        assert_eq!(sign_bits(&bytes[..511]), None);
        assert_eq!(sign_bits(&[0; 513]), None);
    }

    #[test]
    fn round_trip_and_replace() {
        let path = path("roundtrip");
        let bits = [17u64, 2, 3, 4, 5, 6, 7, 8];
        write(&path, [(42, 64, bits)].into_iter()).unwrap();
        let mut expected = b"LLMIVB01".to_vec();
        expected.extend(512u32.to_le_bytes());
        expected.extend(0u32.to_le_bytes());
        expected.extend(1u64.to_le_bytes());
        expected.extend(42i64.to_le_bytes());
        expected.extend(64i64.to_le_bytes());
        expected.extend(bits.into_iter().flat_map(u64::to_le_bytes));
        assert_eq!(fs::read(&path).unwrap(), expected);
        let meta = fs::metadata(&path).unwrap();
        assert_eq!(meta.mode() & 0o777, 0o600);
        let mapped = Mapped::open(&path).unwrap();
        assert_eq!(mapped.id(), (meta.dev(), meta.ino()));
        write(&path, std::iter::empty()).unwrap();
        assert_eq!(mapped.nearest(&bits, &[0, 1], 1), [42]);
        assert!(
            Mapped::open(&path)
                .unwrap()
                .nearest(&bits, &[0, 1], 1)
                .is_empty()
        );
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn rejects_invalid_files_and_symlinks() {
        let target = path("invalid");
        write(&target, [(1, 1, [0; 8])].into_iter()).unwrap();
        let link = path("link");
        symlink(&target, &link).unwrap();
        assert!(Mapped::open(&link).is_none());
        fs::remove_file(link).unwrap();
        let valid = fs::read(&target).unwrap();
        for offset in [0, 8, 23] {
            let mut bad = valid.clone();
            bad[offset] ^= 255;
            fs::write(&target, bad).unwrap();
            assert!(Mapped::open(&target).is_none());
        }
        for len in [0, 23, valid.len() - 1] {
            fs::write(&target, &valid[..len]).unwrap();
            assert!(Mapped::open(&target).is_none());
        }
        fs::remove_file(target).unwrap();
    }

    #[test]
    fn nearest_matches_eligible_brute_force() {
        let path = path("nearest");
        let q = [0x12345678u64; 8];
        let rows: Vec<_> = (0..50i64)
            .rev()
            .map(|id| {
                let file_id = [0, 63, 64, 65, -1, 256][id as usize % 6];
                let bits = std::array::from_fn(|i| (id as u64).rotate_left(7 * i as u32));
                (id, file_id, bits)
            })
            .collect();
        write(&path, rows.iter().copied()).unwrap();
        let mapped = Mapped::open(&path).unwrap();
        let mut brute: Vec<_> = rows
            .iter()
            .filter(|(_, file, _)| matches!(file, 63 | 65))
            .map(|(id, _, bits)| {
                let distance: u32 = bits.iter().zip(q).map(|(a, b)| (a ^ b).count_ones()).sum();
                (distance, *id)
            })
            .collect();
        brute.sort_unstable();
        for k in [0, 1, 5, 50] {
            let expected: Vec<_> = brute.iter().take(k).map(|(_, id)| *id).collect();
            assert_eq!(mapped.nearest(&q, &[1 << 63, 2], k), expected);
        }
        fs::remove_file(path).unwrap();
    }
}
