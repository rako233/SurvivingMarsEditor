//! Parser for the Lua state section of a Surviving Mars `persist` blob.
//!
//! Every value starts with a tag byte `kind << 4 | e`. For most kinds `e`
//! encodes a number that is either inline or follows the tag:
//!
//! | e      | meaning                     |
//! |--------|-----------------------------|
//! | 1      | 0                           |
//! | 2      | 1                           |
//! | 3      | -1                          |
//! | 4..=7  | 2..=5                       |
//! | 8/9    | u8 follows (9 = negated)    |
//! | a/b    | u16 follows (b = negated)   |
//! | c/d    | u32 follows (d = negated)   |
//! | e      | i64 follows                 |
//!
//! Strings, tables, closures, protos, threads, upvalue boxes and permanents
//! are registered in a reference table as they are first read (ids start at
//! 1); later occurrences are encoded as kind-3 references to that id.

use anyhow::{bail, Context, Result};
use std::fmt::Write as _;

pub type Id = u32;

#[derive(Debug, Clone, PartialEq)]
pub enum Val {
    Nil,
    Bool(bool),
    Int(i64),
    Float(f64),
    /// Registered object (string, table, closure, ...), possibly via a reference.
    Obj(Id),
    /// Handle of an engine-side (C++) game object.
    CObj(u64),
    /// Localization string id (`T(id)`).
    TextId(i64),
}

#[derive(Debug, Clone)]
#[allow(dead_code)] // the full object graph is kept for inspection
pub enum Obj {
    Str(Vec<u8>),
    Table { meta: Val, arr: Vec<Val>, hash: Vec<(Val, Val)> },
    Closure { proto: Val, upvals: Vec<Val> },
    Proto,
    Thread,
    Upval(Val),
    Perm(String),
    /// Light userdata blob (e.g. points) and its metatable.
    Raw { meta: Val, data: Vec<u8> },
    UData { meta: String, data: Vec<u8> },
    Pending,
}

/// Location of an encoded scalar value, so it can be rewritten in place.
#[derive(Debug, Clone, Copy)]
pub struct Span {
    pub start: usize,
    pub end: usize,
}

#[derive(Debug)]
pub struct Lua {
    pub objs: Vec<Obj>,
    pub root: Val,
    /// For each table id, the byte span of each hash value (parallel to `hash`).
    pub hash_spans: std::collections::HashMap<Id, Vec<Span>>,
    pub arr_spans: std::collections::HashMap<Id, Vec<Span>>,
    /// For each full userdata id, the offset of its payload bytes.
    pub udata_pos: std::collections::HashMap<Id, usize>,
}

/// One entry of a table, with the byte span of its encoded value.
#[derive(Debug, Clone)]
pub struct Entry {
    pub key: Val,
    pub val: Val,
    pub span: Span,
}

impl Lua {
    pub fn obj(&self, v: &Val) -> Option<&Obj> {
        match v {
            Val::Obj(id) => self.objs.get(*id as usize),
            _ => None,
        }
    }

    pub fn str_of(&self, v: &Val) -> Option<String> {
        match self.obj(v)? {
            Obj::Str(s) => Some(String::from_utf8_lossy(s).into_owned()),
            _ => None,
        }
    }

    /// All entries of a table (array part first, keys 1..n), or None if not a table.
    pub fn entries(&self, t: &Val) -> Option<Vec<Entry>> {
        let Val::Obj(id) = t else { return None };
        let Obj::Table { arr, hash, .. } = self.objs.get(*id as usize)? else { return None };
        let mut out = Vec::with_capacity(arr.len() + hash.len());
        let aspans = &self.arr_spans[id];
        for (i, v) in arr.iter().enumerate() {
            out.push(Entry { key: Val::Int(i as i64 + 1), val: v.clone(), span: aspans[i] });
        }
        let hspans = &self.hash_spans[id];
        for (i, (k, v)) in hash.iter().enumerate() {
            out.push(Entry { key: k.clone(), val: v.clone(), span: hspans[i] });
        }
        Some(out)
    }

    /// Look up a string or integer key in a table.
    pub fn get(&self, t: &Val, key: &str) -> Option<Entry> {
        let idx: Option<i64> = key.parse().ok();
        self.entries(t)?.into_iter().find(|e| match (&e.key, idx) {
            (Val::Int(i), Some(n)) => *i == n,
            (k, _) => self.str_of(k).as_deref() == Some(key),
        })
    }

    /// Resolve a dotted path from the globals table.
    pub fn path(&self, path: &str) -> Option<Entry> {
        let mut cur = Entry { key: Val::Nil, val: self.root.clone(), span: Span { start: 0, end: 0 } };
        for part in path.split('.').filter(|p| !p.is_empty()) {
            cur = self.get(&cur.val, part)?;
        }
        Some(cur)
    }

    /// Name of a table's class, if its metatable is a `class:X` permanent.
    pub fn class_of(&self, t: &Val) -> Option<String> {
        let Obj::Table { meta, .. } = self.obj(t)? else { return None };
        match self.obj(meta)? {
            Obj::Perm(p) => Some(p.strip_prefix("class:").unwrap_or(p).to_string()),
            Obj::Table { .. } => self.class_of(meta),
            _ => None,
        }
    }

    /// Short human-readable description of a value.
    pub fn describe(&self, v: &Val) -> String {
        match v {
            Val::Nil => "nil".into(),
            Val::Bool(b) => b.to_string(),
            Val::Int(i) => i.to_string(),
            Val::Float(f) => f.to_string(),
            Val::CObj(h) => format!("<object #{h}>"),
            Val::TextId(t) => format!("T({t})"),
            Val::Obj(id) => match &self.objs[*id as usize] {
                Obj::Str(s) => format!("{:?}", String::from_utf8_lossy(s)),
                Obj::Table { arr, hash, .. } => {
                    let c = self.class_of(v).map(|c| format!("{c} ")).unwrap_or_default();
                    format!("{c}{{{} items}}", arr.len() + hash.len())
                }
                Obj::Closure { .. } => "<function>".into(),
                Obj::Proto => "<proto>".into(),
                Obj::Thread => "<thread>".into(),
                Obj::Upval(_) => "<upvalue>".into(),
                Obj::Perm(p) => format!("<{p}>"),
                Obj::Raw { data, .. } if data.len() == 12 => {
                    let c: Vec<i32> = data.chunks(4).map(|b| i32::from_le_bytes(b.try_into().unwrap())).collect();
                    format!("point({}, {}, {})", c[0], c[1], c[2])
                }
                Obj::Raw { data, .. } => format!("<userdata {} bytes>", data.len()),
                Obj::UData { meta, data } => format!("<{meta} {} bytes>", data.len()),
                Obj::Pending => "<?>".into(),
            },
        }
    }
}

struct P<'a> {
    d: &'a [u8],
    pos: usize,
    trace: Vec<(u8, usize)>,
    dbg: (usize, usize),
    objs: Vec<Obj>,
    hash_spans: std::collections::HashMap<Id, Vec<Span>>,
    arr_spans: std::collections::HashMap<Id, Vec<Span>>,
    udata_pos: std::collections::HashMap<Id, usize>,
}

impl<'a> P<'a> {
    fn u8(&mut self) -> Result<u8> {
        let b = *self.d.get(self.pos).context("unexpected end of data")?;
        self.pos += 1;
        Ok(b)
    }
    fn bytes(&mut self, n: usize) -> Result<&'a [u8]> {
        let b = self.d.get(self.pos..self.pos + n).context("unexpected end of data")?;
        self.pos += n;
        Ok(b)
    }
    fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.bytes(2)?.try_into().unwrap()))
    }

    /// Decode the numeric payload of a tag's low nibble.
    fn num(&mut self, e: u8) -> Result<i64> {
        Ok(match e {
            1 => 0,
            2 => 1,
            3 => -1,
            4..=7 => e as i64 - 2,
            8 => self.u8()? as i64,
            9 => -(self.u8()? as i64),
            0xa => self.u16()? as i64,
            0xb => -(self.u16()? as i64),
            0xc => u32::from_le_bytes(self.bytes(4)?.try_into().unwrap()) as i64,
            0xd => -(u32::from_le_bytes(self.bytes(4)?.try_into().unwrap()) as i64),
            0xe => i64::from_le_bytes(self.bytes(8)?.try_into().unwrap()),
            _ => bail!("unsupported numeric encoding {e:#x}"),
        })
    }

    /// A count/length encoded as a full kind-1 integer value.
    fn count(&mut self) -> Result<usize> {
        let t = self.u8()?;
        if t >> 4 != 1 {
            bail!("expected integer tag, got {t:#04x}");
        }
        let n = self.num(t & 15)?;
        usize::try_from(n).context("negative count")
    }

    fn count_signed(&mut self) -> Result<i64> {
        let t = self.u8()?;
        if t >> 4 != 1 {
            bail!("expected integer tag, got {t:#04x}");
        }
        self.num(t & 15)
    }

    fn register(&mut self, o: Obj) -> Id {
        self.objs.push(o);
        (self.objs.len() - 1) as Id
    }

    fn value(&mut self) -> Result<Val> {
        let at = self.pos;
        let t = *self.d.get(at).context("unexpected end of data")?;
        let nest = matches!(t >> 4, 5 | 8 | 9 | 0xa | 0xf);
        if nest {
            self.trace.push((t, at));
        }
        let v = self.value_inner()?;
        if nest {
            self.trace.pop();
        }
        Ok(v)
    }

    fn value_inner(&mut self) -> Result<Val> {
        let at = self.pos;
        let t = self.u8()?;
        if at >= self.dbg.0 && at < self.dbg.1 {
            eprintln!("{at:#x} {} {t:02x}", "  ".repeat(self.trace.len()));
        }
        let (kind, e) = (t >> 4, t & 15);
        let v = match (kind, e) {
            (0, 1) => Val::Nil,
            (0, 2) => Val::Bool(true),
            (0, 3) => Val::Bool(false),
            (1, 0xf) => Val::Float(f64::from_le_bytes(self.bytes(8)?.try_into().unwrap())),
            (1, _) => Val::Int(self.num(e)?),
            (2, _) => {
                let n = self.num(e)? as usize;
                let s = self.bytes(n)?.to_vec();
                Val::Obj(self.register(Obj::Str(s)))
            }
            (3, _) => {
                let id = self.num(e)?;
                if id <= 0 || id as usize >= self.objs.len() {
                    bail!("reference {id} out of range at {at:#x}");
                }
                Val::Obj(id as Id)
            }
            (5, _) => self.table(e)?,
            (6, 0) => {
                let id = self.register(Obj::Pending);
                let v = self.value()?;
                self.objs[id as usize] = Obj::Upval(v);
                Val::Obj(id)
            }
            (7, _) => {
                let n = self.num(e)? as usize;
                let id = self.register(Obj::Pending);
                let b = self.bytes(n)?.to_vec();
                let meta = self.value()?;
                self.objs[id as usize] = Obj::Raw { meta, data: b };
                Val::Obj(id)
            }
            (8 | 0xd, _) => {
                let n = self.num(e)? as usize;
                let id = self.register(Obj::Pending);
                let proto = self.value()?;
                let mut upvals = Vec::with_capacity(n);
                for _ in 0..n {
                    upvals.push(self.value()?);
                }
                self.objs[id as usize] = Obj::Closure { proto, upvals };
                Val::Obj(id)
            }
            (0xa, 0) => self.proto()?,
            (9, _) => self.thread(e)?,
            (0xb, _) => Val::CObj(self.num(e)? as u64),
            (4, _) => Val::TextId(self.num(e)?),
            (0xc, _) => {
                let n = self.num(e)? as usize;
                let s = String::from_utf8_lossy(self.bytes(n)?).into_owned();
                Val::Obj(self.register(Obj::Perm(s)))
            }
            (0xf, 0) => {
                let id = self.register(Obj::Pending);
                let meta = self.value()?;
                let name = match &meta {
                    Val::Obj(m) => match &self.objs[*m as usize] {
                        Obj::Perm(s) => s.clone(),
                        _ => String::new(),
                    },
                    _ => String::new(),
                };
                let size = match name.as_str() {
                    "TaskRequest.meta" => 30,
                    "TerrainRef.meta" | "RealmRef.meta" => {
                        let n = u32::from_le_bytes(self.d.get(self.pos..self.pos + 4).context("eof")?.try_into().unwrap());
                        4 + n as usize
                    }
                    "XMgrid.meta" => {
                        let h = self.d.get(self.pos..self.pos + 8).context("eof")?;
                        let bpc = u32::from_le_bytes(h[0..4].try_into().unwrap()) as usize;
                        let w = u32::from_le_bytes(h[4..8].try_into().unwrap()) as usize;
                        let cell = match bpc { 1 => 1, 2 => 2, 3 => 4, _ => bail!("unknown grid cell type {bpc} at {at:#x}") };
                        8 + cell * w * w
                    }
                    "grid.meta" => self.grid_size(at)?,
                    _ => bail!("userdata with unknown metatable {name:?} at {at:#x}"),
                };
                self.udata_pos.insert(id, self.pos);
                let data = self.bytes(size)?.to_vec();
                self.objs[id as usize] = Obj::UData { meta: name, data };
                Val::Obj(id)
            }
            _ => bail!("unknown tag {t:#04x} at {at:#x}"),
        };
        Ok(v)
    }

    /// Payload size of a `grid.meta` userdata. Dense grids (`BGR*`) are a 16-byte
    /// header + packed cells; tiled grids (`HGA*`) are a 28-byte header, one u32
    /// per tile, then `tile_size² × cell` bytes for every non-zero tile entry.
    /// The last magic byte gives the cell width: 8 = u8, A = u16, B = u32.
    fn grid_size(&self, at: usize) -> Result<usize> {
        let rd = |o: usize| -> Result<u32> {
            let b = self.d.get(self.pos + o..self.pos + o + 4).context("eof")?;
            Ok(u32::from_le_bytes(b.try_into().unwrap()))
        };
        match self.d.get(self.pos..self.pos + 4) {
            Some(b"HGA8" | b"HGAA" | b"HGAB") => {}
            Some(m @ (b"BGR8" | b"BGRA" | b"BGRB")) => {
                // dense grid: magic, w, h, default, then cells packed into 4-byte
                // words per column (4 rows of u8, 2 rows of u16 or 1 row of u32)
                let rows_per_word = match m { b"BGR8" => 4, b"BGRA" => 2, _ => 1 };
                let (w, h) = (rd(4)? as usize, rd(8)? as usize);
                return Ok(16 + h.div_ceil(rows_per_word) * w * 4);
            }
            _ => bail!("grid with unknown header at {at:#x}"),
        }
        let cell = match self.d[self.pos + 3] { b'8' => 1, b'A' => 2, _ => 4 };
        let (tx, ty, ts) = (rd(16)? as usize, rd(20)? as usize, rd(24)? as usize);
        let ntiles = tx * ty;
        let mut used = 0;
        for i in 0..ntiles {
            if rd(28 + 4 * i)? != 0 {
                used += 1;
            }
        }
        Ok(28 + 4 * ntiles + used * ts * ts * cell)
    }

    fn table(&mut self, e: u8) -> Result<Val> {
        let narr = self.num(e)? as usize;
        let id = self.register(Obj::Pending);
        let meta = self.value()?;
        let mut arr = Vec::with_capacity(narr);
        let mut aspans = Vec::with_capacity(narr);
        for _ in 0..narr {
            let s = self.pos;
            arr.push(self.value()?);
            aspans.push(Span { start: s, end: self.pos });
        }
        let mut hash = Vec::new();
        let mut hspans = Vec::new();
        loop {
            let k = self.value()?;
            if k == Val::Nil {
                break;
            }
            let s = self.pos;
            let v = self.value()?;
            hspans.push(Span { start: s, end: self.pos });
            hash.push((k, v));
        }
        self.objs[id as usize] = Obj::Table { meta, arr, hash };
        self.hash_spans.insert(id, hspans);
        self.arr_spans.insert(id, aspans);
        Ok(Val::Obj(id))
    }

    fn thread(&mut self, e: u8) -> Result<Val> {
        let _stacksize = self.num(e)?;
        let id = self.register(Obj::Pending);
        let n = self.count()?;
        for _ in 0..n {
            self.value()?;
        }
        let status = self.u8()?;
        if status > 1 {
            bail!("unknown thread status {status}");
        }
        let _errfunc = self.count_signed()?;
        let nci = self.count()?;
        for _ in 0..nci {
            let _func = self.count_signed()?;
            let _top = self.count_signed()?;
            let _nresults = self.u16()?;
            let status = self.u8()?;
            if status & 2 != 0 {
                // Lua frame
                let _base = self.count_signed()?;
                let _savedpc = self.count_signed()?;
            } else if status & 0x10 != 0 {
                // C frame of a yieldable pcall
                let _extra = self.count_signed()?;
                let _old_errfunc = self.count_signed()?;
                let _ctx = self.count_signed()?;
                let _k = self.value()?;
            } else if status != 0 {
                bail!("unknown C callinfo status {status:#x}");
            }
        }
        if status == 1 {
            let _yield_extra = self.count_signed()?;
        }
        // open upvalues: (stack level, upvalue) pairs terminated by -1
        while self.count_signed()? != -1 {
            self.value()?;
        }

        self.objs[id as usize] = Obj::Thread;
        Ok(Val::Obj(id))
    }

    fn proto(&mut self) -> Result<Val> {
        let id = self.register(Obj::Pending);
        let _numparams = self.u8()?;
        let _vararg = self.u8()?;
        let _maxstack = self.u8()?;
        let _line = self.u16()?;
        let _lastline = self.u16()?;
        let ncode = self.count()?;
        self.bytes(ncode * 4)?;
        let nk = self.count()?;
        for _ in 0..nk {
            self.value()?;
        }
        let np = self.count()?;
        for _ in 0..np {
            self.value()?;
        }
        let nup = self.count()?;
        for _ in 0..nup {
            self.bytes(2)?;
            let n = self.count()?;
            self.bytes(n)?;
        }
        let n = self.count()?;
        self.bytes(n)?; // source
        let nl = self.count()?;
        self.bytes(nl * 2)?;
        let nloc = self.count()?;
        for _ in 0..nloc {
            let n = self.count()?;
            self.bytes(n + 4)?;
        }
        self.objs[id as usize] = Obj::Proto;
        Ok(Val::Obj(id))
    }
}

/// Offset of the Lua state inside a decompressed `persist` blob.
pub fn find_lua(d: &[u8]) -> Result<usize> {
    let pat = b"LUA\0";
    let p = d
        .windows(pat.len())
        .position(|w| w == pat)
        .context("LUA section not found in persist data")?;
    Ok(p + pat.len())
}

pub fn parse(d: &[u8], start: usize) -> Result<Lua> {
    let mut p = P {
        d,
        pos: start,
        trace: Vec::new(),
        dbg: std::env::var("SM_DEBUG").ok().and_then(|s| { let (a, b) = s.split_once('-')?; Some((usize::from_str_radix(a, 16).ok()?, usize::from_str_radix(b, 16).ok()?)) }).unwrap_or((0, 0)),
        objs: vec![Obj::Pending], // id 0 unused
        hash_spans: Default::default(),
        arr_spans: Default::default(),
        udata_pos: Default::default(),
    };
    match p.value() {
        Ok(_) if p.pos != d.len() => bail!("Lua state ended at {:#x} but data runs to {:#x}", p.pos, d.len()),
        Ok(root) => Ok(Lua { objs: p.objs, root, hash_spans: p.hash_spans, arr_spans: p.arr_spans, udata_pos: p.udata_pos }),
        Err(e) => {
            let mut s = String::new();
            let from = p.pos.saturating_sub(96);
            for (i, c) in d[from..(p.pos + 64).min(d.len())].chunks(16).enumerate() {
                let _ = write!(s, "\n{:08x}:", from + i * 16);
                for b in c {
                    let _ = write!(s, " {b:02x}");
                }
                let _ = write!(s, "  {}", c.iter().map(|&b| if b.is_ascii_graphic() { b as char } else { '.' }).collect::<String>());
            }
            let tr: Vec<String> = p.trace.iter().rev().take(400).map(|(t, o)| format!("{t:02x}@{o:#x}")).collect();
            bail!("{e:#} (pos {:#x}, {} objects)\nopen containers (innermost first): {}{s}", p.pos, p.objs.len(), tr.join(" < "))
        }
    }
}
