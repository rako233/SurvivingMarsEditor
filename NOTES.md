# smeditor: file format notes

Goal: a Rust terminal (ratatui) save editor for Surviving Mars on Linux.
Saves: `~/.local/share/Surviving Mars/<steamid>/*.savegame.sav`

## Container (done, `src/hpk.rs`)
- `.sav` = HPK/"BPUL" pack: `savegame_metadata` (Lua text), `persist`, `screenshot1012x640.jpg`.
- `persist` = `"ZSTD"`, u32 usize, u32 chunk(0x20000), u32 chunk_offsets[n] (n = ceil(usize/chunk)), then independent zstd chunks.
- Game packs (`Packs/Lua.hpk`) use the same container with `"LZ4 "` chunks. The Lua there is 5.3 bytecode.

## persist blob
- Engine sections (grids, "gobj" objects, ...) come first. The Lua state starts right after the first `LUA\0` (≈115 MB into a 125 MB blob) and runs to the end.
- Value tag = `kind<<4 | e`. Numeric `e`: 1→0, 2→1, 3→-1, 4..7→2..5, 8/9 ±u8, a/b ±u16, c/d ±u32, e i64. `0x1f` is assumed to be an f64 (not seen yet).
- Kinds: 0 nil(01)/true(02)/false(03); 1 int; 2 string (len); 3 ref (1-based registration id);
  4 T() text id; 5 table: e=array count, then metatable value, array items, k/v pairs until nil(01);
  6 (0x60) upvalue box + value; 7 light userdata: n raw bytes + metatable value (points: 12 bytes);
  8 closure: e=#upvalues, proto value, upvalue values; 9 thread; a0 proto; b C-object handle (not registered);
  c permanent by name (classes `class:X`, C functions); f0 full userdata: metatable + type-specific payload.
- Registered in order (an id is assigned before its children are read): strings, tables, closures, protos, threads, upvalues, permanents, userdata (both kinds).
- Proto: a0, u8 numparams, u8 vararg, u8 maxstack, u16 line, u16 lastline, int ncode + 4*n, int nk + values,
  int nprotos + values, int nup + (u8 instack, u8 idx, int len + name), int len + source, int nline + u16*n,
  int nloc + (int len + name, u16 startpc, u16 endpc).
- Thread: 0x98, u8 stacksize, int n + n stack values, u8 status (0/1=yield), int errfunc, int nci,
  each ci: int func, int top, i16 nresults, u8 callstatus; if callstatus&2: int base, int savedpc;
  elif callstatus&0x10: int extra, int old_errfunc, int ctx, value k. (trailer: see below)
- f0 userdata payloads: `TaskRequest.meta` 30 bytes; `TerrainRef.meta` / `RealmRef.meta` u32 len + bytes;
  `XMgrid.meta` u32 type(1/2/3 → 1/2/4-byte cells), u32 w, w*w cells;
  `grid.meta`: `BGR8`/`BGRA`/`BGRB` = magic, w, h, default, then ceil(h / rows_per_word) * w * 4 bytes
  (4/2/1 rows per 4-byte word); `HGA8`/`HGAA`/`HGAB` = magic, w, h, ?, tiles_x, tiles_y, tile_size,
  u32 per tile, then tile_size² * cell bytes (1/2/4) for every non-zero tile entry.
- Kind `d` (seen in a mod closure) has the same layout as kind 8 closures.
- Thread trailer: if status==1, one int; then open upvalues as (int level, value) pairs until int -1.
- All 36 local saves (2019–2026) parse exactly to the end of the blob (`smeditor check`).
- Research: tech completes when points >= cost * 1000 (points stored in thousandths). This was
  checked empirically on every in-progress tech in the local saves.
- Debug: `SM_DEBUG=<hexfrom>-<hexto> smeditor check <save>` traces tokens. Errors print the open-container chain.

## Status
Done: parser, in-place edits (`src/save.rs`), CLI, ratatui UI (`src/tui.rs`).
Untested: whether the game loads a rewritten save. The container is rebuilt with one fragment per file
and zstd level 3.
Ideas: colonist traits, rocket cargo, concrete deposits. Resources and subsurface deposits done (in-game load untested).

## Stored resources (src/resources.rs)

Amounts are x1000. Buildings are found via `UICity.labels` (skipping `*_Construction`).

- Storage depots (UniversalStorageDepot and single-resource depots, same class):
  `stockpiled_amount[res]`, plus `supply[res]` / `demand[res]` TaskRequest userdata
  (30 bytes: u32 0x82, u32 resource idx, i32 actual @8, i32 target @12, u8 flags @16,
  u8 flags @17, ...). supply = amount, demand = capacity - amount, so capacity = S + D.
  Flags: supply `0a 00` once the slot has ever held the resource (also at 0), `02 04`
  if never used; demand always `0c 06` (also at 0 = full). Rows are editable only when
  actual == target on both requests (no drone reservation) and supply == stockpiled.
  Old saves have no `storable_resources`; the keys of `supply` are used instead.
- Mechanized depots: warehouse amount is the number `stockpiled_amount` (resource in
  `stockpiled_resource`), max 3,950,000 (max seen in all saves; +50 units in the
  pickup stockpile = 4000), always a multiple of 5000 (crane cubes). Locked while
  `is_storing` is a thread.
- Grid storage (`water` / `air` / `electricity` SupplyGridElement with
  storage_capacity > 0): `current_storage`, and `grid.current_storage` is the sum
  over the grid; edits shift the grid total by the same delta.
- Rockets are skipped (cargo works differently).

## Deposits in the ground

- `UICity.labels.SubsurfaceDeposit`: SubsurfaceDepositWater / Metals / PreciousMetals,
  always with int `amount` and `max_amount` (x1000), `grade`, `depth_layer` (2 = deep),
  `encyclopedia_id` = resource, `marker` -> its SubsurfaceDepositMarker.
- `UICity.labels.SubsurfaceDepositMarker`: markers not referenced by a deposit's `marker`
  are undiscovered; their `max_amount` is the amount the deposit spawns with.
- Mines list the deposits they work in `nearby_deposits`.
- TerrainDepositConcrete mostly has no `amount` (lives in a terrain grid) and
  SurfaceDeposit rocks have a transport TaskRequest: neither is edited.
