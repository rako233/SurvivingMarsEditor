# SurvivingMarsEditor

A terminal save game editor for **Surviving Mars** on Linux, written in Rust.

It reads the game's save files directly (no mods, no game running) and lets you change
funding, research, stored resources and the deposits in the ground, either in an
interactive terminal UI or from the command line.

> **Status:** every save tested so far (game versions from 2019 to current, including
> saves with the newer colony layout) parses completely, and edits are verified by
> re-reading the written file. Loading edited saves in the game has not been confirmed
> yet: keep a backup and try one save first.

## Features

- **Funding**: set your money (shown in $M).
- **Research**: change the progress of any technology, or finish it with one key.
- **Stored resources**: metals, concrete, food, fuel, polymers, electronics, machine parts,
  rare metals and seeds in storage depots and mechanized depots; water and oxygen in tanks;
  power in batteries. Shows totals per resource.
- **Deposits in the ground**: water, metals and rare metals, both discovered deposits
  (showing which mine works them) and deposits you haven't discovered yet.
- **Browse**: every value in the save as a tree, with search; any number or true/false
  value can be edited.
- Automatic backup and verification before anything is written (see [Safety](#safety)).

## Install

Needs a recent Rust toolchain (edition 2024, e.g. via [rustup](https://rustup.rs)).

```sh
git clone https://github.com/rako233/SurvivingMarsEditor.git
cd SurvivingMarsEditor
cargo build --release
./target/release/smeditor
```

The save folder is found automatically
(`~/.local/share/Surviving Mars/<steam id>/`, or under `$XDG_DATA_HOME`).
Use `--dir <folder>` to point somewhere else.

**Close the save in the game (go back to the main menu) before editing it**, and load it
again afterwards.

## Interactive editor

Run `smeditor` with no arguments, pick a save with ↑/↓ and Enter.

| Tab | What it does |
|-----|--------------|
| **1 Overview** | Colony info, funding and progress of the queued research. `Enter` edits. |
| **2 Research** | All technologies, queue first. `Enter` edits progress (RP), `f` finishes a tech: progress is set just short of its cost and the game completes it on the next research tick once it is the active research. |
| **3 Resources** | Every storage with amount / capacity in units. `Enter` sets an amount, `m` fills to capacity. |
| **4 Deposits** | Water, metals and rare metals in the ground. `Enter` sets the amount in units; the deposit's max is raised with it. |
| **5 Browse** | The whole saved game state. `Enter` opens or edits, `←`/Backspace goes up, `/` filters. |

`s` saves, `q` goes back (asks again if there are unsaved changes), `Tab` / `1`–`5` switch
tabs, `Ctrl-C` quits.

## Command line

A save can be given as a path, a file name, or the name without `.savegame.sav`.

```sh
smeditor list                                   # saves in the save folder, newest first
smeditor check "My Colony"                      # verify a save can be read
smeditor get "My Colony" UIColony.funds.funding
smeditor set "My Colony" UIColony.funds.funding 99000000000
smeditor ls  "My Colony" UIColony.funds         # list a table
smeditor res "My Colony"                        # stored resources, numbered rows
smeditor res "My Colony" --set 15=30 --set 24=100     # set rows 15 and 24 (units)
smeditor res "My Colony" --ground               # deposits in the ground (also takes --set)
smeditor extract <save or .hpk> <dir>           # unpack a save/pack, decompressed
```

`set` and `res --set` accept `--out <file>` to write a copy instead of overwriting the save.

Things to know about the data:

- Resources and research points are stored ×1000 (3000 = 3 units). The editor shows and
  accepts units; `get`/`set` work on the raw stored numbers.
- Funding is stored in dollars.
- Current saves keep funding and research under `UIColony`, older saves under `UICity`;
  the editor handles both.

## Limits

- **Resources being moved can't be edited.** A depot slot that a drone is delivering to or
  picking from, or a mechanized depot whose crane is moving cubes, is shown as locked.
  Another save (or an autosave a little later) usually has it free.
- **Depot slots that never held a resource are hidden.** Let drones drop a little of that
  resource there in-game first.
- **Mechanized depots** hold whole 5-unit cubes, up to 3950 units in the warehouse.
- **Not supported yet:** concrete deposits (stored in the terrain), surface rocks,
  rocket cargo, colonists.
- Deposits that are used up disappear from the save, so they can't be refilled.

## Safety

- The first time a save is written, the original is copied to `<save>.bak`. Later writes
  keep that first backup, so it stays the untouched original.
- Before writing, the edited data is parsed again and must contain the same objects, and the
  rebuilt file is read back and compared. If anything doesn't match, nothing is written.
- The file is written to a temporary file and then renamed over the save.
- Only numbers, booleans and the amount fields of depot delivery requests are changed;
  nothing is added to or removed from the saved game state.

## How it works

Saves are Haemimont HPK containers holding a zstd-compressed, serialized Lua 5.3 state
(a Pluto/Eris-style format with engine-specific extensions). The editor parses the whole
state, edits values in place and re-serializes the container. The reverse-engineered
format is documented in [`NOTES.md`](NOTES.md).

| File | Purpose |
|------|---------|
| `src/hpk.rs` | HPK container reading/writing, zstd/LZ4 chunk envelopes |
| `src/persist.rs` | Parser for the serialized Lua state |
| `src/save.rs` | Loading, patching, verifying and writing saves |
| `src/resources.rs` | Storage, tanks, batteries and deposits |
| `src/tui.rs` | Terminal UI (ratatui) |
| `src/main.rs` | Command line |

## Disclaimer

Unofficial fan tool, not affiliated with or endorsed by Haemimont Games or Paradox
Interactive. Surviving Mars is a trademark of its respective owners. Use at your own
risk and keep backups of saves you care about.

## License

[MIT](LICENSE)
