//! Loading, editing and writing a save file.
//!
//! Edits replace the encoded bytes of a scalar value in the decompressed
//! `persist` blob. References in the Lua state are registration ids rather
//! than byte offsets, so a value may change its encoded length.

use crate::hpk;
use crate::persist::{self, Lua, Span, Val};
use anyhow::{bail, ensure, Context, Result};
use std::path::{Path, PathBuf};

pub struct Save {
    pub path: PathBuf,
    entries: Vec<hpk::Entry>,
    pub persist: Vec<u8>,
    pub lua: Lua,
    /// Pending edits: span in `persist` -> new encoded bytes.
    patches: Vec<(Span, Vec<u8>, Val)>,
}

/// Encode a scalar value with the same tag scheme the game uses.
pub fn encode(v: &Val) -> Result<Vec<u8>> {
    Ok(match *v {
        Val::Nil => vec![0x01],
        Val::Bool(true) => vec![0x02],
        Val::Bool(false) => vec![0x03],
        Val::Int(i) => match i {
            0 => vec![0x11],
            1 => vec![0x12],
            2..=5 => vec![0x12 + i as u8],
            6..=0xff => vec![0x18, i as u8],
            0x100..=0xffff => {
                let mut b = vec![0x1a];
                b.extend_from_slice(&(i as u16).to_le_bytes());
                b
            }
            0x1_0000..=0xffff_ffff => {
                let mut b = vec![0x1c];
                b.extend_from_slice(&(i as u32).to_le_bytes());
                b
            }
            _ => {
                let mut b = vec![0x1e];
                b.extend_from_slice(&i.to_le_bytes());
                b
            }
        },
        Val::Float(f) => {
            let mut b = vec![0x1f];
            b.extend_from_slice(&f.to_le_bytes());
            b
        }
        _ => bail!("only nil, booleans and numbers can be edited"),
    })
}

impl Save {
    pub fn load(path: &Path) -> Result<Save> {
        let raw = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
        let entries = hpk::read(&raw)?;
        let p = entries.iter().find(|e| e.path == "persist").context("save has no persist data")?;
        let persist = hpk::unwrap(&p.data)?;
        let lua = persist::parse(&persist, persist::find_lua(&persist)?)?;
        Ok(Save { path: path.to_path_buf(), entries, persist, lua, patches: Vec::new() })
    }

    pub fn metadata(&self) -> String {
        self.entries
            .iter()
            .find(|e| e.path == "savegame_metadata")
            .map(|e| String::from_utf8_lossy(&e.data).into_owned())
            .unwrap_or_default()
    }

    pub fn is_dirty(&self) -> bool {
        !self.patches.is_empty()
    }

    /// Queue a new value for the value encoded at `span`.
    pub fn set(&mut self, span: Span, v: &Val) -> Result<()> {
        ensure!(span.end > span.start, "this value has no location in the save");
        let bytes = encode(v)?;
        self.patches.retain(|(s, _, _)| s.start != span.start);
        self.patches.push((span, bytes, v.clone()));
        Ok(())
    }

    /// Queue a 4-byte little-endian integer write inside a userdata payload
    /// (same length, so nothing else moves).
    pub fn set_i32_raw(&mut self, at: usize, v: i32) {
        let span = Span { start: at, end: at + 4 };
        self.patches.retain(|(s, _, _)| s.start != at);
        self.patches.push((span, v.to_le_bytes().to_vec(), Val::Int(v as i64)));
    }

    /// The value at `span`, taking pending edits into account.
    pub fn pending(&self, span: Span) -> Option<&Val> {
        self.patches.iter().find(|(s, _, _)| s.start == span.start).map(|(_, _, v)| v)
    }

    fn patched_persist(&self) -> Vec<u8> {
        let mut patches: Vec<_> = self.patches.iter().collect();
        patches.sort_by_key(|(s, _, _)| s.start);
        let mut out = Vec::with_capacity(self.persist.len() + 64);
        let mut at = 0;
        for (s, b, _) in patches {
            out.extend_from_slice(&self.persist[at..s.start]);
            out.extend_from_slice(b);
            at = s.end;
        }
        out.extend_from_slice(&self.persist[at..]);
        out
    }

    /// Apply pending edits, verify the result parses, back up the original
    /// (once, as `<name>.bak`) and write the save. Returns the backup path.
    pub fn write(&mut self, to: Option<&Path>) -> Result<Option<PathBuf>> {
        let data = self.patched_persist();
        let lua = persist::parse(&data, persist::find_lua(&data)?).context("edited data failed to re-parse")?;
        ensure!(lua.objs.len() == self.lua.objs.len(), "edit changed the object count; refusing to write");

        let mut entries = self.entries.clone();
        for e in &mut entries {
            if e.path == "persist" {
                e.data = hpk::wrap_zstd(&data)?;
            }
        }
        let out = hpk::write_save(&entries);
        // Make sure the written container reads back to the same bytes.
        let back = hpk::read(&out)?;
        let p = back.iter().find(|e| e.path == "persist").context("persist missing after write")?;
        ensure!(hpk::unwrap(&p.data)? == data, "container round-trip mismatch");

        let target = to.unwrap_or(&self.path).to_path_buf();
        let mut backup = None;
        if target == self.path {
            let mut b = self.path.clone().into_os_string();
            b.push(".bak");
            let b = PathBuf::from(b);
            if !b.exists() {
                std::fs::copy(&self.path, &b).context("creating backup")?;
                backup = Some(b);
            }
        }
        let tmp = target.with_extension("sav.tmp");
        std::fs::write(&tmp, &out)?;
        if let Ok(m) = std::fs::metadata(&self.path) {
            let _ = std::fs::set_permissions(&tmp, m.permissions());
        }
        std::fs::rename(&tmp, &target)?;

        self.persist = data;
        self.lua = lua;
        self.patches.clear();
        self.entries = entries;
        self.path = target;
        Ok(backup)
    }
}

/// Parse a user-entered value, keeping the kind of the old value.
pub fn parse_input(old: &Val, s: &str) -> Result<Val> {
    let s = s.trim().replace(['_', ','], "");
    Ok(match old {
        Val::Bool(_) => match s.to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" => Val::Bool(true),
            "false" | "0" | "no" => Val::Bool(false),
            _ => bail!("expected true or false"),
        },
        Val::Int(_) => Val::Int(s.parse().context("expected an integer")?),
        Val::Float(_) => Val::Float(s.parse().context("expected a number")?),
        Val::Nil => bail!("nil values cannot be edited"),
        _ => bail!("only numbers and booleans can be edited"),
    })
}
