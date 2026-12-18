//! Interactive terminal editor.

use crate::persist::{Lua, Obj, Span, Val};
use crate::resources::{self, Store};
use crate::save::{self, Save};
use anyhow::Result;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span as TSpan};
use ratatui::widgets::{Block, Cell, Clear, List, ListItem, ListState, Paragraph, Row, Table, TableState, Tabs, Wrap};
use ratatui::{DefaultTerminal, Frame};
use std::path::{Path, PathBuf};

const FUNDING_SCALE: i64 = 1_000_000; // funding is stored in dollars, shown in $M
const RP_SCALE: i64 = 1_000; // research points are stored in thousandths

struct SaveInfo {
    path: PathBuf,
    name: String,
    sol: String,
    sponsor: String,
    modified: String,
}

/// Read only the metadata block at the start of a save (cheap, no decompression).
fn save_info(path: &Path) -> SaveInfo {
    use std::io::Read;
    let mut buf = vec![0u8; 16384];
    let n = std::fs::File::open(path).and_then(|mut f| f.read(&mut buf)).unwrap_or(0);
    let text = String::from_utf8_lossy(&buf[..n]);
    let field = |k: &str| -> String {
        let pat = format!("\n\t{k} = ");
        text.find(&pat)
            .map(|i| {
                let rest = &text[i + pat.len()..];
                rest[..rest.find(",\n").unwrap_or(0)].trim_matches('"').to_string()
            })
            .unwrap_or_default()
    };
    let file = path.file_name().unwrap().to_string_lossy().trim_end_matches(".savegame.sav").to_string();
    let name = Some(field("displayname")).filter(|s| !s.is_empty()).unwrap_or(file);
    let modified = path
        .metadata()
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| fmt_time(d.as_secs() as i64))
        .unwrap_or_default();
    SaveInfo { path: path.to_path_buf(), name, sol: field("elapsed_sols"), sponsor: field("mission_sponsor_id"), modified }
}

/// UTC "YYYY-MM-DD HH:MM" without pulling in a date crate.
fn fmt_time(secs: i64) -> String {
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    // civil-from-days (Howard Hinnant)
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02}", rem / 3600, rem % 3600 / 60)
}

fn group(n: i64) -> String {
    let s = n.unsigned_abs().to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    if n < 0 { format!("-{out}") } else { out }
}

/// What an input box writes to when confirmed.
struct EditTarget {
    span: Span,
    old: Val,
    /// The user enters `value / scale`.
    scale: i64,
}

struct Input {
    title: String,
    buf: String,
    target: EditTarget,
    /// Set: the input is a number of units for this row of `Editor::stores`
    /// (false) or `Editor::deposits` (true).
    store: Option<(bool, usize)>,
}

#[derive(Clone, Copy, PartialEq)]
enum Tab {
    Overview,
    Research,
    Resources,
    Deposits,
    Browse,
}

struct OverviewRow {
    label: String,
    unit: &'static str,
    target: Option<EditTarget>,
}

struct TechRow {
    id: String,
    field: String,
    researched: bool,
    queued: Option<usize>,
    points: Option<(Span, Val)>,
    cost: i64,
}

struct BrowseLevel {
    title: String,
    val: Val,
    state: ListState,
}

struct Editor {
    save: Save,
    tab: Tab,
    /// "UIColony" (new saves) or "UICity" (older saves): owner of research data.
    research_root: &'static str,
    overview: Vec<OverviewRow>,
    ov_state: ListState,
    techs: Vec<TechRow>,
    tech_state: TableState,
    stores: Vec<Store>,
    store_state: TableState,
    deposits: Vec<Store>,
    deposit_state: TableState,
    browse: Vec<BrowseLevel>,
    filter: String,
    filtering: bool,
}

enum Screen {
    List { saves: Vec<SaveInfo>, state: ListState },
    Edit(Box<Editor>),
}

struct App {
    dir: PathBuf,
    screen: Screen,
    input: Option<Input>,
    status: String,
    confirm_quit: bool,
    quit: bool,
}

fn int_of(v: &Val) -> Option<i64> {
    match v {
        Val::Int(i) => Some(*i),
        Val::Float(f) => Some(*f as i64),
        _ => None,
    }
}

impl Editor {
    fn new(save: Save) -> Editor {
        let research_root = if save.lua.path("UIColony.tech_status").is_some() { "UIColony" } else { "UICity" };
        let mut ed = Editor {
            save,
            tab: Tab::Overview,
            research_root,
            overview: Vec::new(),
            ov_state: ListState::default().with_selected(Some(0)),
            techs: Vec::new(),
            tech_state: TableState::default().with_selected(Some(0)),
            stores: Vec::new(),
            store_state: TableState::default().with_selected(Some(0)),
            deposits: Vec::new(),
            deposit_state: TableState::default().with_selected(Some(0)),
            browse: Vec::new(),
            filter: String::new(),
            filtering: false,
        };
        let root = ed.save.lua.root.clone();
        ed.browse.push(BrowseLevel { title: "globals".into(), val: root, state: ListState::default().with_selected(Some(0)) });
        ed.rebuild();
        ed
    }

    /// Current value at a span, including pending (unsaved) edits.
    fn current(&self, span: Span, v: &Val) -> Val {
        self.save.pending(span).cloned().unwrap_or_else(|| v.clone())
    }

    fn rebuild(&mut self) {
        self.stores = resources::scan(&self.save.lua).into_iter().filter(|s| s.locked != Some(resources::NEVER_USED)).collect();
        self.deposits = resources::scan_deposits(&self.save.lua);
        let lua = &self.save.lua;
        let r = self.research_root;
        let mut ov = Vec::new();
        let funding = lua.path("UIColony.funds.funding").or_else(|| lua.path("UICity.funding"));
        ov.push(OverviewRow {
            label: "Funding".into(),
            unit: "$M",
            target: funding.map(|e| EditTarget { span: e.span, old: e.val, scale: FUNDING_SCALE }),
        });

        let queue: Vec<String> = lua
            .path(&format!("{r}.research_queue"))
            .and_then(|e| lua.entries(&e.val))
            .unwrap_or_default()
            .iter()
            .filter_map(|e| lua.str_of(&e.val))
            .collect();
        for (i, t) in queue.iter().enumerate() {
            let p = lua.path(&format!("{r}.tech_status.{t}.points"));
            let label = if i == 0 { format!("Researching: {t}") } else { format!("Queued #{}: {t}", i + 1) };
            ov.push(OverviewRow {
                label,
                unit: "RP",
                target: p.map(|e| EditTarget { span: e.span, old: e.val, scale: RP_SCALE }),
            });
        }
        self.overview = ov;

        let mut techs = Vec::new();
        if let Some(ts) = lua.path(&format!("{r}.tech_status")) {
            for e in lua.entries(&ts.val).unwrap_or_default() {
                let Some(id) = lua.str_of(&e.key) else { continue };
                let get = |k: &str| lua.get(&e.val, k);
                let researched = get("researched").map(|x| matches!(x.val, Val::Int(n) if n > 0) || x.val == Val::Bool(true)).unwrap_or(false);
                techs.push(TechRow {
                    field: get("field").and_then(|x| lua.str_of(&x.val)).unwrap_or_default(),
                    researched,
                    queued: queue.iter().position(|q| *q == id),
                    points: get("points").map(|x| (x.span, x.val)),
                    cost: get("cost").and_then(|x| int_of(&x.val)).unwrap_or(0),
                    id,
                });
            }
        }
        // active queue first, then unresearched, then researched; each by field and name
        let rank = |t: &TechRow| match (t.queued, t.researched) {
            (Some(q), _) => (0, q),
            (None, false) => (1, 0),
            (None, true) => (2, 0),
        };
        techs.sort_by(|a, b| (rank(a), a.field.as_str(), a.id.as_str()).cmp(&(rank(b), b.field.as_str(), b.id.as_str())));
        self.techs = techs;
    }

    /// Rows of the current browse level: (key label, value, span, is_table).
    fn browse_rows(&self) -> Vec<(String, Val, Span)> {
        let lua = &self.save.lua;
        let lvl = self.browse.last().unwrap();
        let mut rows: Vec<(String, Val, Span)> = lua
            .entries(&lvl.val)
            .unwrap_or_default()
            .into_iter()
            .map(|e| (lua.str_of(&e.key).unwrap_or_else(|| lua.describe(&e.key)), e.val, e.span))
            .filter(|(k, _, _)| self.filter.is_empty() || k.to_lowercase().contains(&self.filter.to_lowercase()))
            .collect();
        rows.sort_by(|a, b| {
            let na: Option<i64> = a.0.parse().ok();
            let nb: Option<i64> = b.0.parse().ok();
            match (na, nb) {
                (Some(x), Some(y)) => x.cmp(&y),
                _ => a.0.to_lowercase().cmp(&b.0.to_lowercase()),
            }
        });
        rows
    }
}

fn is_table(lua: &Lua, v: &Val) -> bool {
    matches!(lua.obj(v), Some(Obj::Table { .. }))
}

fn is_editable(v: &Val) -> bool {
    matches!(v, Val::Int(_) | Val::Float(_) | Val::Bool(_))
}

fn show_scaled(v: &Val, scale: i64) -> String {
    match v {
        Val::Int(i) if scale > 1 => {
            let whole = i / scale;
            let frac = (i % scale).abs();
            if frac == 0 { group(whole) } else { format!("{}.{:0w$}", group(whole), frac, w = scale.ilog10() as usize).trim_end_matches('0').to_string() }
        }
        Val::Int(i) => group(*i),
        Val::Float(f) => format!("{f}"),
        Val::Bool(b) => b.to_string(),
        _ => "-".into(),
    }
}

fn parse_scaled(old: &Val, s: &str, scale: i64) -> Result<Val> {
    if scale == 1 {
        return save::parse_input(old, s);
    }
    let clean = s.trim().replace([',', '_', ' '], "");
    let f: f64 = clean.parse().map_err(|_| anyhow::anyhow!("expected a number"))?;
    let v = (f * scale as f64).round();
    anyhow::ensure!(v.abs() < 9.0e18, "number too large");
    Ok(match old {
        Val::Float(_) => Val::Float(v),
        _ => Val::Int(v as i64),
    })
}

impl App {
    fn open(&mut self, term: &mut DefaultTerminal, path: PathBuf) -> Result<()> {
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        self.status = format!("Loading {name}…");
        term.draw(|f| self.draw(f))?;
        match Save::load(&path) {
            Ok(s) => {
                self.status = format!("Loaded {name} ({} objects)", s.lua.objs.len());
                self.screen = Screen::Edit(Box::new(Editor::new(s)));
            }
            Err(e) => self.status = format!("Could not open {name}: {e:#}"),
        }
        Ok(())
    }

    fn save_list(dir: &Path) -> Screen {
        let saves = crate::list_saves(&dir.to_path_buf()).unwrap_or_default().iter().map(|p| save_info(p)).collect();
        Screen::List { saves, state: ListState::default().with_selected(Some(0)) }
    }

    fn handle(&mut self, term: &mut DefaultTerminal, k: KeyEvent) -> Result<()> {
        if k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char('c') {
            self.quit = true;
            return Ok(());
        }
        if let Some(inp) = &mut self.input {
            match k.code {
                KeyCode::Esc => self.input = None,
                KeyCode::Backspace => {
                    inp.buf.pop();
                }
                KeyCode::Char(c) => inp.buf.push(c),
                KeyCode::Enter => {
                    let inp = self.input.take().unwrap();
                    if let Screen::Edit(ed) = &mut self.screen {
                        if let Some((ground, i)) = inp.store {
                            let st = if ground { ed.deposits[i].clone() } else { ed.stores[i].clone() };
                            match resources::parse_units(&inp.buf).and_then(|v| resources::set(&mut ed.save, &st, v).map(|_| v)) {
                                Ok(v) => self.status = format!("{} {} = {} (unsaved; press s to write)", st.building, st.resource, resources::fmt_units(v)),
                                Err(e) => self.status = format!("Invalid value: {e:#}"),
                            }
                            return Ok(());
                        }
                        let t = &inp.target;
                        match parse_scaled(&t.old, &inp.buf, t.scale).and_then(|v| ed.save.set(t.span, &v).map(|_| v)) {
                            Ok(v) => self.status = format!("{} = {} (unsaved; press s to write)", inp.title, show_scaled(&v, t.scale)),
                            Err(e) => self.status = format!("Invalid value: {e:#}"),
                        }
                    }
                }
                _ => {}
            }
            return Ok(());
        }
        let confirm = std::mem::take(&mut self.confirm_quit);
        match &mut self.screen {
            Screen::List { saves, state } => match k.code {
                KeyCode::Char('q') | KeyCode::Esc => self.quit = true,
                KeyCode::Down | KeyCode::Char('j') => state.select_next(),
                KeyCode::Up | KeyCode::Char('k') => state.select_previous(),
                KeyCode::Home => state.select_first(),
                KeyCode::End => state.select_last(),
                KeyCode::Enter => {
                    if let Some(p) = state.selected().and_then(|i| saves.get(i)).map(|s| s.path.clone()) {
                        self.open(term, p)?;
                    }
                }
                _ => {}
            },
            Screen::Edit(ed) => {
                if ed.filtering {
                    match k.code {
                        KeyCode::Esc => {
                            ed.filtering = false;
                            ed.filter.clear();
                        }
                        KeyCode::Enter => ed.filtering = false,
                        KeyCode::Backspace => {
                            ed.filter.pop();
                        }
                        KeyCode::Char(c) => ed.filter.push(c),
                        _ => {}
                    }
                    if let Some(l) = ed.browse.last_mut() {
                        l.state.select(Some(0));
                    }
                    return Ok(());
                }
                match k.code {
                    KeyCode::Char('q') | KeyCode::Esc if ed.tab != Tab::Browse || ed.browse.len() == 1 || k.code == KeyCode::Char('q') => {
                        if ed.save.is_dirty() && !confirm {
                            self.status = "Unsaved changes! Press q again to discard them, or s to save.".into();
                            self.confirm_quit = true;
                        } else {
                            self.screen = Self::save_list(&self.dir);
                            self.status = "Discarded unsaved changes".into();
                            if !confirm {
                                self.status.clear();
                            }
                        }
                        return Ok(());
                    }
                    KeyCode::Tab | KeyCode::Right if !(ed.tab == Tab::Browse && k.code == KeyCode::Right) => {
                        ed.tab = match ed.tab {
                            Tab::Overview => Tab::Research,
                            Tab::Research => Tab::Resources,
                            Tab::Resources => Tab::Deposits,
                            Tab::Deposits => Tab::Browse,
                            Tab::Browse => Tab::Overview,
                        }
                    }
                    KeyCode::BackTab => {
                        ed.tab = match ed.tab {
                            Tab::Overview => Tab::Browse,
                            Tab::Research => Tab::Overview,
                            Tab::Resources => Tab::Research,
                            Tab::Deposits => Tab::Resources,
                            Tab::Browse => Tab::Deposits,
                        }
                    }
                    KeyCode::Char('1') => ed.tab = Tab::Overview,
                    KeyCode::Char('2') => ed.tab = Tab::Research,
                    KeyCode::Char('3') => ed.tab = Tab::Resources,
                    KeyCode::Char('4') => ed.tab = Tab::Deposits,
                    KeyCode::Char('5') => ed.tab = Tab::Browse,
                    KeyCode::Char('s') => {
                        if !ed.save.is_dirty() {
                            self.status = "Nothing to save".into();
                        } else {
                            self.status = "Writing…".into();
                            term.draw(|f| self.draw(f))?;
                            let Screen::Edit(ed) = &mut self.screen else { unreachable!() };
                            match ed.save.write(None) {
                                Ok(b) => {
                                    ed.rebuild();
                                    let root = ed.save.lua.root.clone();
                                    ed.browse.truncate(1);
                                    ed.browse[0].val = root;
                                    self.status = match b {
                                        Some(b) => format!("Saved. Original backed up to {}", b.file_name().unwrap().to_string_lossy()),
                                        None => "Saved (backup from an earlier save is kept)".into(),
                                    };
                                }
                                Err(e) => self.status = format!("Save failed, file unchanged: {e:#}"),
                            }
                        }
                    }
                    _ => match ed.tab {
                        Tab::Overview => self.key_overview(k),
                        Tab::Research => self.key_research(k),
                        Tab::Resources => self.key_resources(k, false),
                        Tab::Deposits => self.key_resources(k, true),
                        Tab::Browse => self.key_browse(k),
                    },
                }
            }
        }
        Ok(())
    }

    fn key_overview(&mut self, k: KeyEvent) {
        let Screen::Edit(ed) = &mut self.screen else { return };
        match k.code {
            KeyCode::Down | KeyCode::Char('j') => ed.ov_state.select_next(),
            KeyCode::Up | KeyCode::Char('k') => ed.ov_state.select_previous(),
            KeyCode::Enter | KeyCode::Char('e') => {
                let Some(row) = ed.ov_state.selected().and_then(|i| ed.overview.get(i)) else { return };
                let Some(t) = &row.target else {
                    self.status = format!("{} not found in this save", row.label);
                    return;
                };
                let cur = ed.current(t.span, &t.old);
                self.input = Some(Input {
                    title: format!("{} ({})", row.label, row.unit),
                    buf: show_scaled(&cur, t.scale).replace(',', ""),
                    target: EditTarget { span: t.span, old: t.old.clone(), scale: t.scale },
                    store: None,
                });
            }
            _ => {}
        }
    }

    fn key_research(&mut self, k: KeyEvent) {
        let Screen::Edit(ed) = &mut self.screen else { return };
        match k.code {
            KeyCode::Down | KeyCode::Char('j') => ed.tech_state.select_next(),
            KeyCode::Up | KeyCode::Char('k') => ed.tech_state.select_previous(),
            KeyCode::PageDown => ed.tech_state.scroll_down_by(20),
            KeyCode::PageUp => ed.tech_state.scroll_up_by(20),
            KeyCode::Enter | KeyCode::Char('e') => {
                let Some(t) = ed.tech_state.selected().and_then(|i| ed.techs.get(i)) else { return };
                let Some((span, old)) = &t.points else { return };
                let cur = ed.current(*span, old);
                self.input = Some(Input {
                    title: format!("{} progress (RP, cost {})", t.id, group(t.cost)),
                    buf: show_scaled(&cur, RP_SCALE).replace(',', ""),
                    target: EditTarget { span: *span, old: old.clone(), scale: RP_SCALE },
                    store: None,
                });
            }
            KeyCode::Char('f') => {
                let Some(t) = ed.tech_state.selected().and_then(|i| ed.techs.get(i)) else { return };
                if t.researched {
                    self.status = format!("{} is already researched", t.id);
                    return;
                }
                let (Some((span, _)), true) = (t.points.clone(), t.cost > 0) else {
                    self.status = format!("{} has no progress/cost data", t.id);
                    return;
                };
                // The game completes a tech when added points reach cost × 1000,
                // so leave it one point short; the next research tick finishes it.
                let v = Val::Int(t.cost * RP_SCALE - 1);
                let (id, queued) = (t.id.clone(), t.queued);
                match ed.save.set(span, &v) {
                    Ok(()) => {
                        self.status = match queued {
                            Some(0) => format!("{id} will complete on the next research tick after loading (unsaved)"),
                            Some(_) => format!("{id} will complete as soon as it becomes the active research (unsaved)"),
                            None => format!("{id} set to 99.99%; queue it in-game to finish it (unsaved)"),
                        }
                    }
                    Err(e) => self.status = format!("{e:#}"),
                }
            }
            _ => {}
        }
    }

    /// Keys of the Resources tab (`ground` false) and the Deposits tab (true).
    fn key_resources(&mut self, k: KeyEvent, ground: bool) {
        let Screen::Edit(ed) = &mut self.screen else { return };
        let (list, state) = if ground { (&ed.deposits, &mut ed.deposit_state) } else { (&ed.stores, &mut ed.store_state) };
        match k.code {
            KeyCode::Down | KeyCode::Char('j') => state.select_next(),
            KeyCode::Up | KeyCode::Char('k') => state.select_previous(),
            KeyCode::PageDown => state.scroll_down_by(20),
            KeyCode::PageUp => state.scroll_up_by(20),
            KeyCode::Home => state.select_first(),
            KeyCode::End => state.select_last(),
            KeyCode::Char('m') if ground => self.status = "Deposits have no capacity: use Enter and type an amount".into(),
            KeyCode::Enter | KeyCode::Char('e') | KeyCode::Char('m') => {
                let Some(i) = state.selected().filter(|i| *i < list.len()) else { return };
                let st = list[i].clone();
                if let Some(why) = st.locked {
                    self.status = format!("{} {} can't be edited: {why} (try a different save)", st.building, st.resource);
                    return;
                }
                if k.code == KeyCode::Char('m') {
                    match resources::set(&mut ed.save, &st, st.cap) {
                        Ok(()) => self.status = format!("{} {} filled to {} (unsaved; press s to write)", st.building, st.resource, resources::fmt_units(st.cap)),
                        Err(e) => self.status = format!("{e:#}"),
                    }
                    return;
                }
                let range = if ground { "units, 1 – 1000000".to_string() } else { format!("0 – {}", resources::fmt_units(st.cap)) };
                self.input = Some(Input {
                    title: format!("{} {} ({range})", st.resource, st.building),
                    buf: resources::fmt_units(resources::current(&ed.save, &st)),
                    target: EditTarget { span: Span { start: 0, end: 0 }, old: Val::Nil, scale: 1 },
                    store: Some((ground, i)),
                });
            }
            _ => {}
        }
    }

    fn key_browse(&mut self, k: KeyEvent) {
        let Screen::Edit(ed) = &mut self.screen else { return };
        let rows = ed.browse_rows();
        let lvl = ed.browse.last_mut().unwrap();
        match k.code {
            KeyCode::Down | KeyCode::Char('j') => lvl.state.select_next(),
            KeyCode::Up | KeyCode::Char('k') => lvl.state.select_previous(),
            KeyCode::PageDown => lvl.state.scroll_down_by(20),
            KeyCode::PageUp => lvl.state.scroll_up_by(20),
            KeyCode::Home => lvl.state.select_first(),
            KeyCode::End => lvl.state.select_last(),
            KeyCode::Char('/') => {
                ed.filtering = true;
                ed.filter.clear();
            }
            KeyCode::Backspace | KeyCode::Left | KeyCode::Esc | KeyCode::Char('h') => {
                if ed.browse.len() > 1 {
                    ed.browse.pop();
                    ed.filter.clear();
                }
            }
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') | KeyCode::Char('e') => {
                let Some((key, val, span)) = lvl.state.selected().and_then(|i| rows.get(i)).cloned() else { return };
                if is_table(&ed.save.lua, &val) {
                    if k.code == KeyCode::Char('e') {
                        return;
                    }
                    let title = format!("{}.{key}", lvl.title);
                    ed.browse.push(BrowseLevel { title, val, state: ListState::default().with_selected(Some(0)) });
                    ed.filter.clear();
                } else if is_editable(&val) {
                    let cur = ed.current(span, &val);
                    self.input = Some(Input {
                        title: key,
                        buf: show_scaled(&cur, 1).replace(',', ""),
                        target: EditTarget { span, old: val, scale: 1 },
                        store: None,
                    });
                } else {
                    self.status = "Only numbers and true/false values can be edited".into();
                }
            }
            _ => {}
        }
    }

    fn draw(&mut self, f: &mut Frame) {
        let [head, body, foot] = Layout::vertical([Constraint::Length(1), Constraint::Min(3), Constraint::Length(2)]).areas(f.area());
        let accent = Color::Rgb(232, 122, 72);
        let help;
        match &mut self.screen {
            Screen::List { saves, state } => {
                f.render_widget(Line::from(vec![" Surviving Mars save editor ".bold().fg(accent), TSpan::raw(self.dir.display().to_string()).dim()]), head);
                let rows: Vec<Row> = saves
                    .iter()
                    .map(|s| Row::new(vec![Cell::from(s.name.clone()), Cell::from(format!("Sol {}", s.sol)), Cell::from(s.sponsor.clone()), Cell::from(s.modified.clone())]))
                    .collect();
                let mut ts = TableState::default().with_selected(state.selected());
                let t = Table::new(rows, [Constraint::Fill(1), Constraint::Length(9), Constraint::Length(14), Constraint::Length(17)])
                    .header(Row::new(vec!["Save", "Day", "Sponsor", "Modified (UTC)"]).bold().underlined())
                    .row_highlight_style(Style::new().bg(accent).fg(Color::Black))
                    .block(Block::bordered().title(format!(" Saves ({}) ", saves.len())));
                f.render_stateful_widget(t, body, &mut ts);
                help = "↑/↓ select  Enter open  q quit";
            }
            Screen::Edit(ed) => {
                let file = ed.save.path.file_name().unwrap().to_string_lossy().to_string();
                let dirty = if ed.save.is_dirty() { " [modified]".bold().fg(Color::Yellow) } else { "".into() };
                f.render_widget(Line::from(vec![" Surviving Mars save editor ".bold().fg(accent), TSpan::raw(file), dirty]), head);
                let [tabs, main] = Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).areas(body);
                let sel = match ed.tab {
                    Tab::Overview => 0,
                    Tab::Research => 1,
                    Tab::Resources => 2,
                    Tab::Deposits => 3,
                    Tab::Browse => 4,
                };
                f.render_widget(
                    Tabs::new(vec![" 1 Overview ", " 2 Research ", " 3 Resources ", " 4 Deposits ", " 5 Browse "]).select(sel).highlight_style(Style::new().fg(accent).add_modifier(Modifier::BOLD | Modifier::REVERSED)),
                    tabs,
                );
                help = match ed.tab {
                    Tab::Overview => "↑/↓ select  Enter edit  s save  Tab switch tab  q back to saves",
                    Tab::Research => "↑/↓ select  Enter edit progress  f finish research  s save  Tab switch tab  q back",
                    Tab::Resources => "↑/↓ select  Enter set amount  m fill to max  s save  Tab switch tab  q back",
                    Tab::Deposits => "↑/↓ select  Enter set amount (units in the ground)  s save  Tab switch tab  q back",
                    Tab::Browse => "Enter open/edit  ←/Backspace up  / filter  s save  Tab switch tab  q back",
                };
                match ed.tab {
                    Tab::Overview => draw_overview(f, main, ed, accent),
                    Tab::Research => draw_research(f, main, ed, accent),
                    Tab::Resources => draw_resources(f, main, ed, accent, false),
                    Tab::Deposits => draw_resources(f, main, ed, accent, true),
                    Tab::Browse => draw_browse(f, main, ed, accent),
                }
            }
        }
        let status = if self.status.is_empty() { Line::raw("") } else { Line::raw(self.status.clone()).fg(Color::Yellow) };
        f.render_widget(Paragraph::new(vec![status, Line::raw(help).dim()]), foot);

        if let Some(inp) = &self.input {
            let w = 60.min(f.area().width.saturating_sub(4));
            let area = centered(f.area(), w, 5);
            f.render_widget(Clear, area);
            let p = Paragraph::new(vec![Line::raw(format!("{}▏", inp.buf)), Line::raw("Enter confirm  Esc cancel").dim()])
                .block(Block::bordered().title(format!(" {} ", inp.title)).border_style(Style::new().fg(accent)))
                .wrap(Wrap { trim: false });
            f.render_widget(p, area);
        }
    }
}

fn centered(r: Rect, w: u16, h: u16) -> Rect {
    Rect { x: r.x + r.width.saturating_sub(w) / 2, y: r.y + r.height.saturating_sub(h) / 2, width: w.min(r.width), height: h.min(r.height) }
}

fn draw_overview(f: &mut Frame, area: Rect, ed: &mut Editor, accent: Color) {
    let lua = &ed.save.lua;
    let meta = ed.save.metadata();
    let get = |k: &str| {
        let pat = format!("\n\t{k} = ");
        meta.find(&pat).map(|i| meta[i + pat.len()..].split(",\n").next().unwrap_or("").trim_matches('"').to_string()).unwrap_or_default()
    };
    let colonists = lua.path("UICity.labels.Colonist").and_then(|e| lua.entries(&e.val)).map(|v| v.len());
    let drones = lua.path("UICity.labels.Drone").and_then(|e| lua.entries(&e.val)).map(|v| v.len());
    let [info, list] = Layout::vertical([Constraint::Length(6), Constraint::Min(3)]).areas(area);
    let kv = |k: &str, v: String| Line::from(vec![format!("{k:<12}").dim(), TSpan::raw(v)]);
    let lines = vec![
        kv("Colony", get("displayname")),
        kv("Sol", get("elapsed_sols")),
        kv("Sponsor", format!("{}  (commander: {})", get("mission_sponsor_id"), get("commander_profile_id"))),
        kv("Population", format!("{} colonists, {} drones", colonists.map(|n| n.to_string()).unwrap_or("?".into()), drones.map(|n| n.to_string()).unwrap_or("?".into()))),
    ];
    f.render_widget(Paragraph::new(lines).block(Block::bordered().title(" Colony ")), info);

    let items: Vec<ListItem> = ed
        .overview
        .iter()
        .map(|r| {
            let v = match &r.target {
                Some(t) => {
                    let cur = ed.current(t.span, &t.old);
                    let mut s = format!("{} {}", show_scaled(&cur, t.scale), r.unit);
                    if ed.save.pending(t.span).is_some() {
                        s.push_str("  *");
                    }
                    s
                }
                None => "(not found)".into(),
            };
            ListItem::new(Line::from(vec![TSpan::raw(format!("{:<44}", r.label)), TSpan::raw(v).bold()]))
        })
        .collect();
    let l = List::new(items)
        .block(Block::bordered().title(" Quick edits "))
        .highlight_style(Style::new().bg(accent).fg(Color::Black))
        .highlight_symbol("▶ ");
    f.render_stateful_widget(l, list, &mut ed.ov_state);
}

fn draw_research(f: &mut Frame, area: Rect, ed: &mut Editor, accent: Color) {
    let rows: Vec<Row> = ed
        .techs
        .iter()
        .map(|t| {
            let pts = t.points.as_ref().map(|(s, v)| ed.current(*s, v));
            let changed = t.points.as_ref().is_some_and(|(s, _)| ed.save.pending(*s).is_some());
            let state = if t.researched {
                Cell::from("researched").green()
            } else if let Some(q) = t.queued {
                Cell::from(if q == 0 { "researching".to_string() } else { format!("queued #{}", q + 1) }).yellow()
            } else {
                Cell::from("")
            };
            let prog = match (&pts, t.cost) {
                (Some(Val::Int(p)), c) if c > 0 && !t.researched => {
                    format!("{:>9} / {:<7} {:>3}%", show_scaled(&Val::Int(*p), RP_SCALE), group(c), (p * 100 / (c * RP_SCALE)).min(100))
                }
                _ => String::new(),
            };
            let prog = if changed { format!("{prog} *") } else { prog };
            Row::new(vec![Cell::from(t.id.clone()), Cell::from(t.field.clone()), state, Cell::from(prog)])
        })
        .collect();
    let researched = ed.techs.iter().filter(|t| t.researched).count();
    let t = Table::new(rows, [Constraint::Fill(2), Constraint::Length(14), Constraint::Length(12), Constraint::Length(28)])
        .header(Row::new(vec!["Technology", "Field", "State", "Progress (RP / cost)"]).bold().underlined())
        .row_highlight_style(Style::new().bg(accent).fg(Color::Black))
        .block(Block::bordered().title(format!(" Research: {researched}/{} researched ", ed.techs.len())));
    f.render_stateful_widget(t, area, &mut ed.tech_state);
}

/// The Resources tab (`ground` false: storage) or the Deposits tab (true).
fn draw_resources(f: &mut Frame, area: Rect, ed: &mut Editor, accent: Color, ground: bool) {
    // Totals per resource; for deposits, discovered and undiscovered separately.
    let mut totals: Vec<(String, i64, i64)> = Vec::new();
    let list = if ground { &ed.deposits } else { &ed.stores };
    let rows: Vec<Row> = list
        .iter()
        .map(|s| {
            let cur = resources::current(&ed.save, s);
            let hidden = s.building.contains("not yet discovered");
            let t = match totals.iter_mut().position(|(r, _, _)| *r == s.resource) {
                Some(i) => &mut totals[i],
                None => {
                    totals.push((s.resource.clone(), 0, 0));
                    totals.last_mut().unwrap()
                }
            };
            if hidden { t.2 += cur } else { t.1 += cur }
            // A deposit's max is raised to the new amount when needed.
            let cap = if ground { s.cap.max(cur) } else { s.cap };
            let amount = format!("{:>9} / {:<7}{}", resources::fmt_units(cur), resources::fmt_units(cap), if cur != s.amount { " *" } else { "" });
            let note = match s.locked {
                Some(w) => Cell::from(w).dim(),
                None => Cell::from(""),
            };
            Row::new(vec![Cell::from(s.resource.clone()), Cell::from(s.building.clone()), Cell::from(amount), note])
        })
        .collect();
    let sum = totals
        .iter()
        .map(|(r, found, hidden)| match (ground, *hidden) {
            (true, h) if h > 0 => format!("{r} {} (+{} undiscovered)", group(found / 1000), group(h / 1000)),
            _ => format!("{r} {}", group(found / 1000)),
        })
        .collect::<Vec<_>>()
        .join(" · ");
    let (top_title, title, what, amount) = if ground {
        (" Totals in the ground ", " Deposits ", "Deposit", "Amount / max")
    } else {
        (" Totals in storage ", " Storage ", "Building", "Stored / capacity")
    };
    let [top, table] = Layout::vertical([Constraint::Length(4), Constraint::Min(3)]).areas(area);
    f.render_widget(Paragraph::new(sum).wrap(Wrap { trim: true }).block(Block::bordered().title(top_title)), top);
    let t = Table::new(rows, [Constraint::Length(14), Constraint::Fill(1), Constraint::Length(20), Constraint::Length(22)])
        .header(Row::new(vec!["Resource", what, amount, ""]).bold().underlined())
        .row_highlight_style(Style::new().bg(accent).fg(Color::Black))
        .block(Block::bordered().title(format!("{title}({}) ", list.len())));
    let state = if ground { &mut ed.deposit_state } else { &mut ed.store_state };
    f.render_stateful_widget(t, table, state);
}

fn draw_browse(f: &mut Frame, area: Rect, ed: &mut Editor, accent: Color) {
    let rows = ed.browse_rows();
    let lua = &ed.save.lua;
    let items: Vec<ListItem> = rows
        .iter()
        .map(|(k, v, span)| {
            let cur = ed.save.pending(*span).cloned().unwrap_or_else(|| v.clone());
            let mut d = lua.describe(&cur);
            if ed.save.pending(*span).is_some() {
                d.push_str("  *");
            }
            let style = if is_table(lua, v) {
                Style::new().fg(Color::Cyan)
            } else if is_editable(v) {
                Style::new().add_modifier(Modifier::BOLD)
            } else {
                Style::new().add_modifier(Modifier::DIM)
            };
            ListItem::new(Line::from(vec![TSpan::raw(format!("{k:<40} ")), TSpan::styled(d, style)]))
        })
        .collect();
    let lvl = ed.browse.last_mut().unwrap();
    let mut title = format!(" {} ({}) ", lvl.title, rows.len());
    if ed.filtering || !ed.filter.is_empty() {
        title = format!("{title}filter: {}{} ", ed.filter, if ed.filtering { "▏" } else { "" });
    }
    let l = List::new(items)
        .block(Block::bordered().title(title))
        .highlight_style(Style::new().bg(accent).fg(Color::Black))
        .highlight_symbol("▶ ");
    f.render_stateful_widget(l, area, &mut lvl.state);
}

pub fn run(dir: PathBuf, save: Option<PathBuf>) -> Result<()> {
    let mut term = ratatui::init();
    let res = (|| -> Result<()> {
        let mut app = App { screen: App::save_list(&dir), dir, input: None, status: String::new(), confirm_quit: false, quit: false };
        if let Some(p) = save {
            app.open(&mut term, p)?;
        }
        while !app.quit {
            term.draw(|f| app.draw(f))?;
            if let Event::Key(k) = event::read()? {
                if k.kind == KeyEventKind::Press {
                    app.handle(&mut term, k)?;
                }
            }
        }
        Ok(())
    })();
    ratatui::restore();
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    /// Renders every tab of a real save when SMEDITOR_TEST_SAVE points at one.
    #[test]
    fn render_tabs() {
        let Some(path) = std::env::var_os("SMEDITOR_TEST_SAVE").map(PathBuf::from) else { return };
        let mut app = App {
            dir: path.parent().unwrap().to_path_buf(),
            screen: Screen::Edit(Box::new(Editor::new(Save::load(&path).unwrap()))),
            input: None,
            status: String::new(),
            confirm_quit: false,
            quit: false,
        };
        let mut term = Terminal::new(TestBackend::new(110, 24)).unwrap();
        for tab in [Tab::Overview, Tab::Research, Tab::Resources, Tab::Deposits, Tab::Browse] {
            if let Screen::Edit(ed) = &mut app.screen {
                ed.tab = tab;
            }
            term.draw(|f| app.draw(f)).unwrap();
            let buf = term.backend().buffer().clone();
            for y in 0..buf.area.height {
                let line: String = (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect();
                println!("{line}");
            }
        }
        app.screen = App::save_list(&app.dir);
        term.draw(|f| app.draw(f)).unwrap();
        let buf = term.backend().buffer().clone();
        for y in 0..buf.area.height {
            println!("{}", (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect::<String>());
        }
    }
}
