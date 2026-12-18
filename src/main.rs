mod hpk;
mod persist;
mod resources;
mod save;
mod tui;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser)]
#[command(about = "Surviving Mars save game editor", version)]
struct Cli {
    /// Save folder (defaults to ~/.local/share/Surviving Mars/<steam id>)
    #[arg(long, global = true)]
    dir: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Open the interactive editor (default)
    Tui {
        /// Open this save directly instead of showing the save list
        save: Option<PathBuf>,
    },
    /// List the save files in the save folder
    List,
    /// Parse a save and report whether it can be edited
    Check { save: PathBuf },
    /// List the entries of the table at a dotted path (empty = globals)
    Ls {
        save: PathBuf,
        #[arg(default_value = "")]
        path: String,
    },
    /// Print the value at a dotted path, e.g. UIColony.funds.funding
    Get { save: PathBuf, path: String },
    /// Set the number/boolean at a dotted path (backs the save up to <save>.bak first)
    Set {
        save: PathBuf,
        path: String,
        value: String,
        /// Write to another file instead of overwriting the save
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// List stored resources (depots, tanks, batteries) or, with --ground, deposits; --set changes them
    Res {
        save: PathBuf,
        /// Row=units, e.g. 3=30 or 3=12.5 (repeatable). Row numbers come from the listing.
        #[arg(long = "set", value_name = "ROW=UNITS")]
        set: Vec<String>,
        /// Also list empty depot slots (they can only be filled in-game)
        #[arg(long)]
        all: bool,
        /// List underground deposits (water, metals, rare metals) instead of storage
        #[arg(long)]
        ground: bool,
        /// Write to another file instead of overwriting the save
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Extract every file of an HPK pack or save (decompressed) into a directory
    Extract { pack: PathBuf, out: PathBuf },
}

/// Find the save folder: `<data>/Surviving Mars/<account dir containing saves>`.
pub fn default_save_dir() -> Result<PathBuf> {
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
        .context("cannot determine home directory")?
        .join("Surviving Mars");
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    for e in std::fs::read_dir(&base).with_context(|| format!("reading {}", base.display()))? {
        let p = e?.path();
        if !p.is_dir() {
            continue;
        }
        for f in std::fs::read_dir(&p)?.flatten() {
            if f.file_name().to_string_lossy().ends_with(".savegame.sav") {
                let t = f.metadata()?.modified()?;
                if best.as_ref().is_none_or(|(bt, _)| t > *bt) {
                    best = Some((t, p.clone()));
                }
            }
        }
    }
    best.map(|(_, p)| p).with_context(|| format!("no saves found under {}", base.display()))
}

pub fn list_saves(dir: &PathBuf) -> Result<Vec<PathBuf>> {
    let mut v: Vec<(std::time::SystemTime, PathBuf)> = std::fs::read_dir(dir)?
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(".savegame.sav"))
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    v.sort_by(|a, b| b.0.cmp(&a.0));
    Ok(v.into_iter().map(|(_, p)| p).collect())
}

/// Resolve a save argument: an existing path, or a name inside the save folder.
fn resolve(dir: &Option<PathBuf>, save: PathBuf) -> Result<PathBuf> {
    if save.exists() {
        return Ok(save);
    }
    let d = match dir {
        Some(d) => d.clone(),
        None => default_save_dir()?,
    };
    for cand in [d.join(&save), d.join(format!("{}.savegame.sav", save.display()))] {
        if cand.exists() {
            return Ok(cand);
        }
    }
    anyhow::bail!("save {} not found", save.display())
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.cmd.unwrap_or(Cmd::Tui { save: None }) {
        Cmd::Tui { save } => {
            let dir = match &cli.dir {
                Some(d) => d.clone(),
                None => default_save_dir()?,
            };
            let save = save.map(|s| resolve(&cli.dir, s)).transpose()?;
            tui::run(dir, save)?;
        }
        Cmd::List => {
            let dir = match &cli.dir {
                Some(d) => d.clone(),
                None => default_save_dir()?,
            };
            for p in list_saves(&dir)? {
                println!("{}", p.file_name().unwrap().to_string_lossy());
            }
        }
        Cmd::Check { save } => {
            let s = save::Save::load(&resolve(&cli.dir, save)?)?;
            println!("ok: {} objects", s.lua.objs.len());
        }
        Cmd::Ls { save, path } => {
            let s = save::Save::load(&resolve(&cli.dir, save)?)?;
            let lua = &s.lua;
            let e = lua.path(&path).context("path not found")?;
            let mut rows: Vec<(String, String)> = lua
                .entries(&e.val)
                .context("not a table")?
                .iter()
                .map(|x| (lua.str_of(&x.key).unwrap_or_else(|| lua.describe(&x.key)), lua.describe(&x.val)))
                .collect();
            rows.sort();
            for (k, v) in rows {
                println!("{k:<40} {v}");
            }
        }
        Cmd::Get { save, path } => {
            let s = save::Save::load(&resolve(&cli.dir, save)?)?;
            let e = s.lua.path(&path).context("path not found")?;
            println!("{}", s.lua.describe(&e.val));
            if let persist::Val::Obj(id) = e.val {
                if let Some(persist::Obj::UData { data, .. }) = s.lua.obj(&persist::Val::Obj(id)) {
                    let hex: Vec<String> = data.iter().map(|b| format!("{b:02x}")).collect();
                    println!("{}", hex.join(" "));
                }
            }
        }
        Cmd::Set { save, path, value, out } => {
            let mut s = save::Save::load(&resolve(&cli.dir, save)?)?;
            let e = s.lua.path(&path).context("path not found")?;
            let v = save::parse_input(&e.val, &value)?;
            println!("{path}: {} -> {}", s.lua.describe(&e.val), s.lua.describe(&v));
            s.set(e.span, &v)?;
            if let Some(b) = s.write(out.as_deref())? {
                println!("backup: {}", b.display());
            }
            println!("written: {}", s.path.display());
        }
        Cmd::Res { save, set, all, ground, out } => {
            let mut s = save::Save::load(&resolve(&cli.dir, save)?)?;
            let stores = if ground { resources::scan_deposits(&s.lua) } else { resources::scan(&s.lua) };
            for a in &set {
                let (row, units) = a.split_once('=').context("expected ROW=UNITS")?;
                let st = stores.get(row.trim().parse::<usize>()?.wrapping_sub(1)).context("no such row")?;
                resources::set(&mut s, st, resources::parse_units(units)?)?;
            }
            for (i, st) in stores.iter().enumerate() {
                if !all && st.locked == Some(resources::NEVER_USED) {
                    continue;
                }
                let cur = resources::current(&s, st);
                let mark = if cur != st.amount { " *" } else { "" };
                let lock = st.locked.map(|w| format!("  ({w})")).unwrap_or_default();
                println!("{:>3}  {:<14} {:<52} {:>10} / {:<8}{mark}{lock}", i + 1, st.resource, st.building, resources::fmt_units(cur), resources::fmt_units(if ground { st.cap.max(cur) } else { st.cap }));
            }
            if !set.is_empty() {
                if let Some(b) = s.write(out.as_deref())? {
                    println!("backup: {}", b.display());
                }
                println!("written: {}", s.path.display());
            }
        }
        Cmd::Extract { pack, out } => {
            let d = std::fs::read(&pack)?;
            for e in hpk::read(&d)? {
                let p = out.join(&e.path);
                std::fs::create_dir_all(p.parent().unwrap())?;
                std::fs::write(&p, hpk::unwrap(&e.data)?)?;
            }
        }
    }
    Ok(())
}
