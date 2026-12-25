//! The save point journal.
//!
//! One file with every chunk and saved data file a save point is about to write. Renaming it into place is what
//! makes the point count: a crash after that replays it on the next start, a crash before it
//! leaves the region files as the previous point left them.

use std::{
    fs::File,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use bytes::{Buf, BufMut, Bytes};
use flate2::{Compression, read::DeflateDecoder, write::DeflateEncoder};
use pumpkin_util::math::vector2::Vector2;
use rayon::prelude::*;
use xxhash_rust::xxh64::xxh64;

const MAGIC: &[u8; 5] = b"PKSJ1";

pub struct JournalChunk {
    pub entity: bool,
    pub pos: Vector2<i32>,
    pub nbt: Bytes,
}

/// The chunks of one dimension, with the folders its region files live in.
pub struct WorldChunks {
    pub region_folder: PathBuf,
    pub entities_folder: PathBuf,
    pub chunks: Vec<JournalChunk>,
}

/// A file under a dimension's saved data that has to match the chunks of its point.
pub struct SavedData {
    pub dimension_folder: PathBuf,
    pub name: String,
    pub nbt: Bytes,
}

pub struct Journal {
    /// The region format the point was taken with. Replaying under another one would write
    /// beside the files the chunks belong to.
    pub format: String,
    pub number: u64,
    pub nonce: u64,
    pub worlds: Vec<WorldChunks>,
    pub saved_data: Vec<SavedData>,
}

fn invalid(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what.to_string())
}

fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) -> io::Result<()> {
    out.put_u32(u32::try_from(bytes.len()).map_err(|_| invalid("entry too long"))?);
    out.put_slice(bytes);
    Ok(())
}

fn put_path(out: &mut Vec<u8>, path: &Path, root: &Path) -> io::Result<()> {
    let path = path.strip_prefix(root).unwrap_or(path);
    let text = path.to_str().ok_or_else(|| invalid("path is not UTF-8"))?;
    put_bytes(out, text.as_bytes())
}

/// Writes the journal beside `path`, syncs it and renames it into place. Returns its size and
/// how long compressing the chunks took. Paths under `root` are stored relative to it.
pub fn write(path: &Path, journal: &Journal, root: &Path) -> io::Result<(u64, Duration)> {
    let mut compressing = Duration::ZERO;
    let mut out = Vec::new();
    out.put_slice(MAGIC);
    put_bytes(&mut out, journal.format.as_bytes())?;
    out.put_u64(journal.number);
    out.put_u64(journal.nonce);
    out.put_u32(u32::try_from(journal.worlds.len()).map_err(|_| invalid("too many worlds"))?);
    for world in &journal.worlds {
        put_path(&mut out, &world.region_folder, root)?;
        put_path(&mut out, &world.entities_folder, root)?;
        let started = Instant::now();
        let packed = world
            .chunks
            .par_iter()
            .map(|chunk| {
                let mut encoder = DeflateEncoder::new(Vec::new(), Compression::fast());
                encoder.write_all(&chunk.nbt)?;
                Ok((chunk, encoder.finish()?))
            })
            .collect::<io::Result<Vec<_>>>()?;
        compressing += started.elapsed();
        out.put_u32(u32::try_from(packed.len()).map_err(|_| invalid("too many chunks"))?);
        for (chunk, data) in packed {
            out.put_u8(u8::from(chunk.entity));
            out.put_i32(chunk.pos.x);
            out.put_i32(chunk.pos.y);
            put_bytes(&mut out, &data)?;
        }
    }
    out.put_u32(u32::try_from(journal.saved_data.len()).map_err(|_| invalid("too many files"))?);
    for file in &journal.saved_data {
        put_path(&mut out, &file.dimension_folder, root)?;
        put_bytes(&mut out, file.name.as_bytes())?;
        put_bytes(&mut out, &file.nbt)?;
    }
    let sum = xxh64(&out, 0);
    out.put_u64(sum);

    let temporary = path.with_extension("tmp");
    let mut file = File::create(&temporary)?;
    file.write_all(&out)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(temporary, path)?;
    // Windows cannot open a directory to sync it; the rename is journaled there.
    #[cfg(unix)]
    if let Some(folder) = path.parent() {
        File::open(folder)?.sync_all()?;
    }
    Ok((out.len() as u64, compressing))
}

fn take<'a>(input: &mut &'a [u8], len: usize) -> io::Result<&'a [u8]> {
    let (head, tail) = input
        .split_at_checked(len)
        .ok_or_else(|| invalid("journal ends early"))?;
    *input = tail;
    Ok(head)
}

fn get_u32(input: &mut &[u8]) -> io::Result<u32> {
    Ok(take(input, 4)?.get_u32())
}

fn get_bytes<'a>(input: &mut &'a [u8]) -> io::Result<&'a [u8]> {
    let len = get_u32(input)? as usize;
    take(input, len)
}

fn get_str<'a>(input: &mut &'a [u8]) -> io::Result<&'a str> {
    std::str::from_utf8(get_bytes(input)?).map_err(|_| invalid("text is not UTF-8"))
}

fn get_path(input: &mut &[u8], root: &Path) -> io::Result<PathBuf> {
    Ok(root.join(get_str(input)?))
}

/// Reads the journal at `path`. `None` when there is none or it is not whole, in which case the
/// previous point stands.
pub fn read(path: &Path, root: &Path) -> io::Result<Option<Journal>> {
    let data = match std::fs::read(path) {
        Ok(data) => data,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let Some((body, mut sum)) = data.len().checked_sub(8).map(|end| data.split_at(end)) else {
        return Ok(None);
    };
    if !body.starts_with(MAGIC) || sum.get_u64() != xxh64(body, 0) {
        return Ok(None);
    }
    let mut input = &body[MAGIC.len()..];
    let format = get_str(&mut input)?.to_string();
    let number = take(&mut input, 8)?.get_u64();
    let nonce = take(&mut input, 8)?.get_u64();
    let mut worlds = Vec::new();
    for _ in 0..get_u32(&mut input)? {
        let region_folder = get_path(&mut input, root)?;
        let entities_folder = get_path(&mut input, root)?;
        let mut chunks = Vec::new();
        for _ in 0..get_u32(&mut input)? {
            let entity = take(&mut input, 1)?.get_u8() != 0;
            let x = take(&mut input, 4)?.get_i32();
            let z = take(&mut input, 4)?.get_i32();
            let mut nbt = Vec::new();
            DeflateDecoder::new(get_bytes(&mut input)?).read_to_end(&mut nbt)?;
            chunks.push(JournalChunk {
                entity,
                pos: Vector2::new(x, z),
                nbt: nbt.into(),
            });
        }
        worlds.push(WorldChunks {
            region_folder,
            entities_folder,
            chunks,
        });
    }
    let mut saved_data = Vec::new();
    for _ in 0..get_u32(&mut input)? {
        saved_data.push(SavedData {
            dimension_folder: get_path(&mut input, root)?,
            name: get_str(&mut input)?.to_string(),
            nbt: Bytes::copy_from_slice(get_bytes(&mut input)?),
        });
    }
    Ok(Some(Journal {
        format,
        number,
        nonce,
        worlds,
        saved_data,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_torn_or_changed_journal_is_ignored() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("journal");
        let journal = Journal {
            format: "anvil".into(),
            saved_data: vec![SavedData {
                dimension_folder: folder.path().join("end"),
                name: "fight.dat".into(),
                nbt: Bytes::from_static(b"fight"),
            }],
            number: 3,
            nonce: 9,
            worlds: vec![WorldChunks {
                region_folder: folder.path().join("region"),
                entities_folder: folder.path().join("entities"),
                chunks: vec![JournalChunk {
                    entity: true,
                    pos: Vector2::new(-33, 40),
                    nbt: Bytes::from_static(b"chunk"),
                }],
            }],
        };
        assert!(read(&path, folder.path()).unwrap().is_none());
        write(&path, &journal, folder.path()).unwrap();
        let read_back = read(&path, folder.path()).unwrap().unwrap();
        assert_eq!((read_back.number, read_back.nonce), (3, 9));
        assert_eq!(read_back.format, "anvil");
        let file = &read_back.saved_data[0];
        assert_eq!(file.dimension_folder, folder.path().join("end"));
        assert_eq!(
            (file.name.as_str(), &file.nbt[..]),
            ("fight.dat", &b"fight"[..])
        );
        let chunk = &read_back.worlds[0].chunks[0];
        assert_eq!((chunk.entity, chunk.pos), (true, Vector2::new(-33, 40)));
        assert_eq!(&chunk.nbt[..], b"chunk");
        assert_eq!(
            read_back.worlds[0].region_folder,
            folder.path().join("region")
        );

        let whole = std::fs::read(&path).unwrap();
        for len in [0, 4, whole.len() / 2, whole.len() - 1] {
            std::fs::write(&path, &whole[..len]).unwrap();
            assert!(read(&path, folder.path()).unwrap().is_none(), "{len}");
        }
        let mut changed = whole;
        changed[20] ^= 1;
        std::fs::write(&path, changed).unwrap();
        assert!(read(&path, folder.path()).unwrap().is_none());
    }
}
