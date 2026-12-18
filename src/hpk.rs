//! Haemimont "BPUL" (HPK) pack container, used both for game data packs and
//! for `.savegame.sav` files.
//!
//! Layout (all integers little-endian):
//! ```text
//! 0x00 "BPUL"
//! 0x04 u32 data_offset            (header size; 0x5c in saves, 0x24 in packs)
//! 0x08 u32 fragments_per_file
//! 0x0c i32 -1
//! 0x10 u32 residual_offset        (free-space fragment list)
//! 0x14 u32 residual_count
//! 0x18 u32 1
//! 0x1c u32 fs_offset              (fragment table)
//! 0x20 u32 fs_length
//! ```
//! The fragment table holds `fragments_per_file` (offset, length) pairs per
//! file; a file's bytes are the concatenation of its non-empty fragments.
//! File 0 is the root directory, whose entries are
//! `u32 file_index (1-based), u32 type (0 file, 1 dir), u16 name_len, name`.
//!
//! File contents may be wrapped in a chunked compression envelope:
//! `"ZSTD"|"LZ4 ", u32 uncompressed_size, u32 chunk_size, u32 chunk_offsets[n]`
//! with offsets relative to the start of the envelope.

use anyhow::{bail, ensure, Context, Result};

const MAGIC: &[u8; 4] = b"BPUL";
const CHUNK: usize = 0x20000;

#[derive(Debug, Clone)]
pub struct Entry {
    pub path: String,
    pub data: Vec<u8>,
}

fn u32_at(d: &[u8], o: usize) -> Result<u32> {
    let b = d.get(o..o + 4).context("truncated HPK")?;
    Ok(u32::from_le_bytes(b.try_into().unwrap()))
}

/// Parse a pack and return every file (raw, still in its compression envelope),
/// with paths joined by `/`.
pub fn read(d: &[u8]) -> Result<Vec<Entry>> {
    ensure!(d.len() >= 0x24 && &d[0..4] == MAGIC, "not an HPK/BPUL file");
    let fpf = u32_at(d, 0x08)? as usize;
    let fs_off = u32_at(d, 0x1c)? as usize;
    let fs_len = u32_at(d, 0x20)? as usize;
    ensure!(fpf > 0, "bad fragments_per_file");
    let nfiles = fs_len / (8 * fpf);
    let file = |i: usize| -> Result<Vec<u8>> {
        ensure!(i < nfiles, "file index {i} out of range");
        let mut out = Vec::new();
        for j in 0..fpf {
            let at = fs_off + (i * fpf + j) * 8;
            let (o, l) = (u32_at(d, at)? as usize, u32_at(d, at + 4)? as usize);
            if l > 0 {
                out.extend_from_slice(d.get(o..o + l).context("fragment out of bounds")?);
            }
        }
        Ok(out)
    };
    let mut out = Vec::new();
    let mut stack = vec![(0usize, String::new())];
    while let Some((idx, prefix)) = stack.pop() {
        let dir = file(idx)?;
        let mut p = 0;
        while p + 10 <= dir.len() {
            let fi = u32_at(&dir, p)? as usize;
            let ty = u32_at(&dir, p + 4)?;
            let nl = u16::from_le_bytes([dir[p + 8], dir[p + 9]]) as usize;
            let name = String::from_utf8_lossy(dir.get(p + 10..p + 10 + nl).context("bad dir")?)
                .into_owned();
            p += 10 + nl;
            let path = if prefix.is_empty() { name } else { format!("{prefix}/{name}") };
            ensure!(fi >= 1, "bad directory entry");
            match ty {
                0 => out.push(Entry { path, data: file(fi - 1)? }),
                1 => stack.push((fi - 1, path)),
                t => bail!("unknown directory entry type {t}"),
            }
        }
    }
    Ok(out)
}

/// Serialise a flat (no subdirectories) pack in the layout the game uses for saves.
pub fn write_save(entries: &[Entry]) -> Vec<u8> {
    const HDR: usize = 0x5c;
    const FPF: usize = 8;
    let mut d = vec![0u8; HDR];
    let mut frags = Vec::new(); // (offset, len) for files 1..
    for e in entries {
        frags.push((d.len(), e.data.len()));
        d.extend_from_slice(&e.data);
    }
    let root_off = d.len();
    for (i, e) in entries.iter().enumerate() {
        d.extend_from_slice(&((i + 2) as u32).to_le_bytes());
        d.extend_from_slice(&0u32.to_le_bytes());
        d.extend_from_slice(&(e.path.len() as u16).to_le_bytes());
        d.extend_from_slice(e.path.as_bytes());
    }
    let root_len = d.len() - root_off;
    let fs_off = d.len();
    let push_file = |d: &mut Vec<u8>, o: usize, l: usize| {
        d.extend_from_slice(&(o as u32).to_le_bytes());
        d.extend_from_slice(&(l as u32).to_le_bytes());
        d.extend(std::iter::repeat_n(0u8, 8 * (FPF - 1)));
    };
    push_file(&mut d, root_off, root_len);
    for &(o, l) in &frags {
        push_file(&mut d, o, l);
    }
    let fs_len = d.len() - fs_off;
    let resid_off = d.len();
    let hdr: [u32; 8] = [
        HDR as u32,
        FPF as u32,
        u32::MAX,
        resid_off as u32,
        0,
        1,
        fs_off as u32,
        fs_len as u32,
    ];
    d[0..4].copy_from_slice(MAGIC);
    for (k, v) in hdr.iter().enumerate() {
        d[4 + 4 * k..8 + 4 * k].copy_from_slice(&v.to_le_bytes());
    }
    d
}

/// Remove the chunked compression envelope, if any.
pub fn unwrap(data: &[u8]) -> Result<Vec<u8>> {
    let tag = match data.get(0..4) {
        Some(t @ (b"ZSTD" | b"LZ4 ")) => t,
        _ => return Ok(data.to_vec()),
    };
    let usize_ = u32_at(data, 4)? as usize;
    let chunk = u32_at(data, 8)? as usize;
    ensure!(chunk > 0, "bad chunk size");
    let n = usize_.div_ceil(chunk);
    let mut offs = Vec::with_capacity(n + 1);
    for k in 0..n {
        offs.push(u32_at(data, 12 + 4 * k)? as usize);
    }
    offs.push(data.len());
    let mut out = Vec::with_capacity(usize_);
    for k in 0..n {
        let c = data.get(offs[k]..offs[k + 1]).context("bad chunk offsets")?;
        let want = chunk.min(usize_ - k * chunk);
        if tag == b"ZSTD" {
            out.extend_from_slice(&zstd::bulk::decompress(c, want).context("zstd chunk")?);
        } else {
            out.extend_from_slice(
                &lz4_flex::block::decompress(c, want).map_err(|e| anyhow::anyhow!("lz4: {e}"))?,
            );
        }
    }
    ensure!(out.len() == usize_, "decompressed size mismatch");
    Ok(out)
}

/// Wrap data in the ZSTD chunk envelope the game writes for `persist`.
pub fn wrap_zstd(data: &[u8]) -> Result<Vec<u8>> {
    let n = data.len().div_ceil(CHUNK);
    let mut out = Vec::new();
    out.extend_from_slice(b"ZSTD");
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(&(CHUNK as u32).to_le_bytes());
    let table = out.len();
    out.resize(table + 4 * n, 0);
    for (k, c) in data.chunks(CHUNK).enumerate() {
        let off = out.len() as u32;
        out[table + 4 * k..table + 4 * k + 4].copy_from_slice(&off.to_le_bytes());
        out.extend_from_slice(&zstd::bulk::compress(c, 3)?);
    }
    Ok(out)
}
