//! Stored resources: storage depots (metals, concrete, food, ...) and grid
//! storage (water tanks, oxygen tanks, batteries).
//!
//! Amounts are stored x1000 (3000 = 3 units).
//!
//! A depot keeps each resource in three places that must agree:
//!   - `stockpiled_amount[res]`             the amount (Lua number)
//!   - `supply[res]`  TaskRequest userdata   bytes 8..12 actual, 12..16 target = amount
//!   - `demand[res]`  TaskRequest userdata   bytes 8..12 actual, 12..16 target = capacity - amount
//! A grid storage keeps `current_storage` on the building's grid element and
//! the sum of all of them in `grid.current_storage`.

use crate::persist::{Lua, Obj, Span, Val};
use crate::save::Save;
use anyhow::{bail, ensure, Result};
use std::collections::HashSet;

/// Lock reason for depot slots that never held this resource.
pub const NEVER_USED: &str = "never used: store some in-game first";

#[derive(Debug, Clone)]
pub enum Kind {
    Depot { stock: Span, supply: usize, demand: usize },
    Grid { storage: Span, grid: Span, grid_total: i64 },
    /// Discovered underground deposit: `amount`, raised `max_amount` if needed.
    Deposit { amount: Span, max: Span, max_amount: i64 },
    /// Undiscovered deposit: `max_amount` becomes its amount when found.
    Marker { max: Span },
    /// Mechanized depot warehouse: one number, moved by the crane in 5-unit cubes.
    Mech { stock: Span },
}

#[derive(Debug, Clone)]
pub struct Store {
    pub building: String,
    pub resource: String,
    /// Amount as stored in the save (x1000), before pending edits.
    pub amount: i64,
    pub cap: i64,
    /// Why the row can't be edited, if it can't.
    pub locked: Option<&'static str>,
    pub kind: Kind,
}

fn int(v: &Val) -> Option<i64> {
    match v {
        Val::Int(i) => Some(*i),
        _ => None,
    }
}

fn i32_at(d: &[u8], at: usize) -> i64 {
    i32::from_le_bytes(d[at..at + 4].try_into().unwrap()) as i64
}

/// The TaskRequest at `t[res]`: (payload offset, actual, target, flag bytes 16..18).
fn request(lua: &Lua, t: &Val, res: &str) -> Option<(usize, i64, i64, [u8; 2])> {
    let e = lua.get(t, res)?;
    let Val::Obj(id) = e.val else { return None };
    let Some(Obj::UData { meta, data }) = lua.obj(&e.val) else { return None };
    if meta != "TaskRequest.meta" || data.len() != 30 {
        return None;
    }
    Some((*lua.udata_pos.get(&id)?, i32_at(data, 8), i32_at(data, 12), [data[16], data[17]]))
}

fn label(lua: &Lua, b: &Val) -> String {
    let class = lua.class_of(b).unwrap_or_else(|| "?".into());
    let handle = lua.get(b, "handle").and_then(|e| int(&e.val));
    match handle {
        Some(h) => format!("{class} #{h}"),
        None => class,
    }
}

/// Every resource storage in the main colony, sorted by resource then building.
pub fn scan(lua: &Lua) -> Vec<Store> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let Some(labels) = lua.path("UICity.labels").and_then(|e| lua.entries(&e.val)) else { return out };
    for l in labels {
        if lua.str_of(&l.key).is_some_and(|k| k.ends_with("_Construction")) {
            continue;
        }
        for b in lua.entries(&l.val).unwrap_or_default() {
            let Val::Obj(id) = b.val else { continue };
            if lua.class_of(&b.val).is_none() || !seen.insert(id) {
                continue;
            }
            depot(lua, &b.val, &mut out);
            mech(lua, &b.val, &mut out);
            for (key, res) in [("water", "Water"), ("air", "Oxygen"), ("electricity", "Power")] {
                grid_store(lua, &b.val, key, res, &mut out);
            }
        }
    }
    out.sort_by(|a, b| a.resource.cmp(&b.resource).then(a.building.cmp(&b.building)));
    out
}

fn depot(lua: &Lua, b: &Val, out: &mut Vec<Store>) {
    let (Some(stock), Some(supply), Some(demand)) = (lua.get(b, "stockpiled_amount"), lua.get(b, "supply"), lua.get(b, "demand")) else { return };
    let Some(stock_entries) = lua.entries(&stock.val) else { return }; // mechanized depots keep a number here
    if lua.class_of(b).is_some_and(|c| c.contains("Rocket")) {
        return; // rocket cargo works differently
    }
    // Older saves have no storable_resources; the supply table has one key per resource.
    let storable: Vec<Val> = match lua.get(b, "storable_resources").and_then(|e| lua.entries(&e.val)) {
        Some(v) => v.into_iter().map(|e| e.val).collect(),
        None => lua.entries(&supply.val).unwrap_or_default().into_iter().map(|e| e.key).collect(),
    };
    let name = if storable.len() == 1 { label(lua, b).replace("UniversalStorageDepot", "StorageDepot") } else { label(lua, b) };
    for r in &storable {
        let Some(res) = lua.str_of(r) else { continue };
        let (Some(s), Some(d)) = (request(lua, &supply.val, &res), request(lua, &demand.val, &res)) else { continue };
        let entry = stock_entries.iter().find(|e| lua.str_of(&e.key).as_deref() == Some(res.as_str()));
        let amount = entry.and_then(|e| int(&e.val)).unwrap_or(0);
        let cap = s.1 + d.1;
        let locked = if entry.is_none() || s.3 != [0x0a, 0] || d.3 != [0x0c, 6] {
            Some(NEVER_USED)
        } else if s.1 != amount {
            Some("drones busy with it")
        } else if s.1 != s.2 || d.1 != d.2 {
            Some("drones busy with it")
        } else {
            None
        };
        out.push(Store {
            building: name.clone(),
            resource: res,
            amount,
            cap,
            locked,
            kind: Kind::Depot { stock: entry.map(|e| e.span).unwrap_or(Span { start: 0, end: 0 }), supply: s.0, demand: d.0 },
        });
    }
}

/// Largest warehouse amount seen in any save (plus 50 in the pickup pile = 4000).
const MECH_CAP: i64 = 3_950_000;
const MECH_STEP: i64 = 5_000;

fn mech(lua: &Lua, b: &Val, out: &mut Vec<Store>) {
    let (Some(stock), Some(res)) = (lua.get(b, "stockpiled_amount"), lua.get(b, "stockpiled_resource")) else { return };
    let (Some(amount), Some(res)) = (int(&stock.val), lua.str_of(&res.val)) else { return };
    if lua.get(b, "stock_lanes").is_none() {
        return;
    }
    let storing = lua.get(b, "is_storing").map(|e| e.val);
    let locked = if !matches!(storing, Some(Val::Bool(false)) | None) {
        Some("crane is moving cubes")
    } else if !(0..=MECH_CAP).contains(&amount) {
        Some("amount out of range")
    } else {
        None
    };
    out.push(Store { building: label(lua, b), resource: res, amount, cap: MECH_CAP, locked, kind: Kind::Mech { stock: stock.span } });
}

fn grid_store(lua: &Lua, b: &Val, key: &str, res: &str, out: &mut Vec<Store>) {
    let Some(el) = lua.get(b, key) else { return };
    let (Some(cap), Some(cur)) = (lua.get(&el.val, "storage_capacity"), lua.get(&el.val, "current_storage")) else { return };
    let (Some(cap), Some(amount)) = (int(&cap.val), int(&cur.val)) else { return };
    if cap <= 0 {
        return;
    }
    let Some(grid) = lua.get(&el.val, "grid").and_then(|g| lua.get(&g.val, "current_storage")) else { return };
    let Some(grid_total) = int(&grid.val) else { return };
    out.push(Store {
        building: label(lua, b),
        resource: res.into(),
        amount,
        cap,
        locked: None,
        kind: Kind::Grid { storage: cur.span, grid: grid.span, grid_total },
    });
}

/// Current amount including pending edits.
pub fn current(save: &Save, s: &Store) -> i64 {
    let span = match &s.kind {
        Kind::Depot { stock, .. } | Kind::Mech { stock } => *stock,
        Kind::Deposit { amount, .. } => *amount,
        Kind::Marker { max } => *max,
        Kind::Grid { storage, .. } => *storage,
    };
    save.pending(span).and_then(int).unwrap_or(s.amount)
}

/// Queue the edits that set a storage to `amount` (x1000).
pub fn set(save: &mut Save, s: &Store, amount: i64) -> Result<()> {
    if let Some(why) = s.locked {
        bail!("{} {} can't be edited: {why}", s.building, s.resource);
    }
    if matches!(s.kind, Kind::Deposit { .. } | Kind::Marker { .. }) {
        ensure!((1000..=DEPOSIT_LIMIT).contains(&amount), "a deposit must hold between 1 and {} units", DEPOSIT_LIMIT / 1000);
    } else {
        ensure!((0..=s.cap).contains(&amount), "amount must be between 0 and {} (capacity)", s.cap / 1000);
    }
    match &s.kind {
        Kind::Depot { stock, supply, demand } => {
            save.set(*stock, &Val::Int(amount))?;
            save.set_i32_raw(supply + 8, amount as i32);
            save.set_i32_raw(supply + 12, amount as i32);
            save.set_i32_raw(demand + 8, (s.cap - amount) as i32);
            save.set_i32_raw(demand + 12, (s.cap - amount) as i32);
        }
        Kind::Deposit { amount: a, max, max_amount } => {
            save.set(*a, &Val::Int(amount))?;
            // Keep amount <= max_amount (the game shows amount / max).
            let m = if amount > *max_amount { amount } else { *max_amount };
            save.set(*max, &Val::Int(m))?;
        }
        Kind::Marker { max } => save.set(*max, &Val::Int(amount))?,
        Kind::Mech { stock } => {
            ensure!(amount % MECH_STEP == 0, "a mechanized depot holds whole 5-unit cubes: use a multiple of 5");
            save.set(*stock, &Val::Int(amount))?;
        }
        Kind::Grid { storage, grid, grid_total } => {
            let delta = amount - current(save, s);
            let total = save.pending(*grid).and_then(int).unwrap_or(*grid_total);
            save.set(*storage, &Val::Int(amount))?;
            save.set(*grid, &Val::Int(total + delta))?;
        }
    }
    Ok(())
}

/// Parse user units ("12", "12.5") into the stored x1000 amount.
pub fn parse_units(s: &str) -> Result<i64> {
    let s = s.trim().replace(['_', ','], "");
    let f: f64 = s.parse().map_err(|_| anyhow::anyhow!("expected a number of units"))?;
    Ok((f * 1000.0).round() as i64)
}

/// Format a stored x1000 amount as units.
pub fn fmt_units(v: i64) -> String {
    if v % 1000 == 0 { (v / 1000).to_string() } else { format!("{:.3}", v as f64 / 1000.0).trim_end_matches('0').to_string() }
}



/// Upper bound for deposit edits (units x1000). The biggest deposits the game
/// generates hold a few tens of thousands of units.
const DEPOSIT_LIMIT: i64 = 1_000_000_000;

/// Underground deposits of water, metals and rare metals: discovered ones
/// (with the mine working them, if any), then undiscovered ones.
pub fn scan_deposits(lua: &Lua) -> Vec<Store> {
    let labelled = |l: &str| lua.path(&format!("UICity.labels.{l}")).and_then(|e| lua.entries(&e.val)).unwrap_or_default();
    // Which mine works which deposit.
    let mut mined_by = std::collections::HashMap::new();
    for l in lua.path("UICity.labels").and_then(|e| lua.entries(&e.val)).unwrap_or_default() {
        for b in lua.entries(&l.val).unwrap_or_default() {
            for d in lua.get(&b.val, "nearby_deposits").and_then(|e| lua.entries(&e.val)).unwrap_or_default() {
                if let Val::Obj(id) = d.val {
                    mined_by.entry(id).or_insert_with(|| label(lua, &b.val));
                }
            }
        }
    }
    let text = |b: &Val, k: &str| lua.get(b, k).and_then(|e| lua.str_of(&e.val)).unwrap_or_default();
    let depth = |b: &Val| lua.get(b, "depth_layer").and_then(|e| int(&e.val)).map(|d| if d > 1 { " deep" } else { "" }).unwrap_or("");
    let mut out = Vec::new();
    let mut found_markers = HashSet::new();
    for d in labelled("SubsurfaceDeposit") {
        if let Some(Val::Obj(m)) = lua.get(&d.val, "marker").map(|e| e.val) {
            found_markers.insert(m);
        }
        let (Some(a), Some(m)) = (lua.get(&d.val, "amount"), lua.get(&d.val, "max_amount")) else { continue };
        let (Some(amount), Some(max_amount)) = (int(&a.val), int(&m.val)) else { continue };
        let Val::Obj(id) = d.val else { continue };
        let mine = mined_by.get(&id).map(|m| format!(", mined by {m}")).unwrap_or_default();
        out.push(Store {
            building: format!("{}{} deposit{mine}", text(&d.val, "grade"), depth(&d.val)),
            resource: text(&d.val, "encyclopedia_id"),
            amount,
            cap: max_amount,
            locked: None,
            kind: Kind::Deposit { amount: a.span, max: m.span, max_amount },
        });
    }
    for mk in labelled("SubsurfaceDepositMarker") {
        let Val::Obj(id) = mk.val else { continue };
        if found_markers.contains(&id) {
            continue;
        }
        let Some(m) = lua.get(&mk.val, "max_amount") else { continue };
        let Some(amount) = int(&m.val) else { continue };
        out.push(Store {
            building: format!("{}{} deposit, not yet discovered", text(&mk.val, "grade"), depth(&mk.val)),
            resource: text(&mk.val, "resource"),
            amount,
            cap: amount,
            locked: None,
            kind: Kind::Marker { max: m.span },
        });
    }
    out.sort_by(|a, b| {
        let undiscovered = |s: &Store| matches!(s.kind, Kind::Marker { .. });
        let unmined = |s: &Store| !s.building.contains("mined by");
        (undiscovered(a), a.resource.clone(), unmined(a)).cmp(&(undiscovered(b), b.resource.clone(), unmined(b))).then(b.amount.cmp(&a.amount))
    });
    out
}
