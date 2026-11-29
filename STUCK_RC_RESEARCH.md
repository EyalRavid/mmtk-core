# Stuck reference-count handling in LXR — research project

Start here. This file explains what the `lxr-stuck-rc` branch is for, what has been decided, and
what is still open, so a new session can continue without the conversation that started it.
It describes the project as of **2026-11-29**, when the branch was created and no code had been
written. Update the "Status" section as work lands.

---

## 1. Goal

LXR (Zhao, Blackburn, McKinley, PLDI 2022) is a reference-counting (RC) collector for OpenJDK in
MMTk. It keeps a small per-object RC field (2 bits by default). When a count reaches the field's
maximum it becomes **stuck**: later increments and decrements are ignored. Only LXR's backup
concurrent mark-and-sweep trace can reclaim stuck objects that die, or repair their counts.

This project adds **stuck-count handling** to baseline LXR:

> Keep a small RC field, but make every object's exact reference count recoverable, so RC alone
> can reclaim an object whose count once overflowed.

The project then **compares several ways of doing this** inside the same LXR, and against
unmodified sticky LXR, to find which works best.

CRISP (the cycle-collector fork on the `CRISP` branch) already had to do this. It has no backup
trace, so its counts must be exact. Its mechanism is one candidate here, not the answer.

## 2. Decisions so far

| Question | Decision |
|---|---|
| Base commit | `78364b41` (branch `baseline-rc-width`): `9988d781` (original baseline LXR) + `eea00ec7` (skips choosing mature-defrag blocks when mature evacuation is off) + `lxr_rc_bits_2` removed from the default features |
| Branch | `lxr-stuck-rc`, created from `78364b41`, pushed to `origin` (`github.com:EyalRavid/mmtk-core`) |
| Mark-and-sweep | **Stays on.** It still reclaims cyclic garbage. What changes is whether the trace still has to deal with stuck counts |
| RC field width | **A parameter** (`lxr_rc_bits_*`), chosen per experiment |
| Mature evacuation | **On**: the default here. Do not add `lxr_no_mature_evac`, `lxr_no_evac`, `ix_no_defrag` or `immix_non_moving` to a build |
| Other features | **No restrictions.** Java reference processing, finalization and class unloading all stay on, unlike the CRISP evaluation, which turned them off |
| How methods are ranked | Mainly **execution time, request latency, pause time** |
| Testing | Not decided. Some way of checking that counts are exact will be needed (see §6) |

Why `78364b41` and not `9988d781`: at `9988d781`, `lxr_rc_bits_2` is a default feature and
`util/rc.rs` checks it first, so `lxr_rc_bits_4`/`_8` are **silently ignored**. A "4-bit" build
is really 2-bit. `78364b41` fixes this. With no width feature, the field is still 2 bits (the
`rc.rs` fallback). `eea00ec7` has no effect while mature evacuation is on.

## 3. Methods to compare (initial list, not final)

1. **Sticky + trace (control).** Unmodified LXR: a saturated count sticks, and the trace deals
   with it.
2. **Overflow side table storing the excess.** CRISP's current design (`CRISP` branch,
   `src/plan/lxr/overflow_rc_cache.rs`).
   - The RC field stays at its maximum.
   - A 32-bit side-metadata table `OVERFLOW_RC_TABLE` holds `true_count - MAX`.
   - An increment is one unconditional `fetch_add`, with no CAS loop.
   - Pages are committed on demand and never released.
3. **Hash map of overflowed objects.** CRISP's earlier design: a `DashMap` from object to count,
   replaced in CRISP by `f605746d`.
4. **Method 2 or 3 plus per-worker batching.** Saturated increments go into a thread-local table
   and are flushed with one atomic add per entry.
   - CRISP features: `lxr_defer_saturated_incs` (`sat_inc_buf.rs`), plus
     `lxr_defer_saturated_cc_decs` for decrements made by its cycle collector.
   - In LXR, only the increment side carries over directly.
5. **Wider RC field, no overflow structure.** Spend metadata instead.
   - The CRISP paper's Table 11 measured LXR at 4 vs 2 bits: 0.991 geomean time ratio. That run
     was without mature evacuation or reference processing, so it doesn't transfer directly.

Each method plugs into the same places in LXR. Mapping those places is the first technical task
(see §5).

## 4. Things that are different from CRISP — read before designing

- **Objects move.** CRISP disables mature evacuation, and its overflow table assumes an object
  with a count never moves.
  - Here, mature evacuation copies mature objects, including overflowed ones. Every method must
    **migrate the overflow entry** to the new address and clear the old one.
  - CRISP's argument that a stale table entry is harmless after address reuse (a dying object's
    count always passes back through `MAX` and zeroes the excess) does **not** cover a move.
    Re-establish it per method.
  - Young (nursery) evacuation also happens in LXR (`args::RC_NURSERY_EVACUATION`, `plan/lxr/rc.rs:367,385` at `78364b41`).
    It copies an object at its first increment, before it can overflow. Verify that it never
    copies an object whose count has overflowed.
- **The trace still exists.** In LXR the mark-and-sweep trace currently deals with stuck counts.
  With exact counts that job may disappear, which is part of what is being measured. Decide per
  method what the trace does with an overflowed object.
- **Reference processing, finalization and class unloading are on.** Baseline LXR does these
  inside its full/final-mark traces. Not yet verified on this commit with these features on.
- **The binding hardcodes the RC width.** `mmtk-openjdk/openjdk/mmtk.h` `mmtk_get_rc()` calls one
  fixed `mmtk_get_rc_<N>bits`. It is used by the write barrier and `mmtkUpcalls.cpp`.
  - If mmtk-core is built with a different `lxr_rc_bits_*`, the JVM segfaults at startup.
  - Existing baseline bindings: `98478b93` (2-bit), `7e9d4a2` (branch `lxr-rc4`, 4-bit).
  - Making the width a parameter needs either one binding commit per width, or the binding reading
    the width from mmtk-core.
  - Nothing pairs a binding with this branch yet.

## 5. Next steps

1. **Done (§8).** Map stuck-count handling at `78364b41` (read-only):
   - where a count saturates and sticks (`util/rc.rs`, `plan/lxr/rc.rs`);
   - which paths skip or special-case stuck objects;
   - what the concurrent trace and final mark do with them (`plan/lxr/cm.rs`, `global.rs`);
   - how mature and nursery evacuation copy an object's RC metadata (`mature_evac.rs`,
     `immixspace.rs`, `rc.rs`).
2. Decide how the binding gets the RC width.
3. Implement the design in §9 (trait + `Sticky` first, §9.6). Then choose the first real method
   and the testing approach.
4. Evaluation setup:
   - New configs: the CRISP-era configs in `~/prod-ae/bundle` turn off mature evacuation,
     reference processing, finalization and class unloading on every row.
   - **Re-measure minimum heaps** for this feature set. The existing table
     `LXR-nme-noref-deflt-threads-n5` does not apply.
   - Add per-pause pause-time data. The existing pipeline reports only total `time.stw`;
     `MMTK_VERBOSE=2` prints a `pause-time=` per GC.

## 6. Testing ideas (undecided)

- A debug/sanity mode that, at a stop-the-world point, traces the heap, recomputes each object's
  true incoming-reference count, and compares it with RC field + overflow structure.
  - LXR's `sanity` feature already traces the whole heap and could be extended.
  - Caveats: sanity treats Java reference fields as strong, and one sanity GC on h2 can take
    25+ minutes.
- Debug assertions on every overflow/underflow transition, and on entry migration during
  evacuation.
- Counters for overflow traffic. CRISP's `s_rc_stats` counters (`inc.tgt_sat`, `inc.slow_*`,
  `rc.true_max`, `inc.overflow_peak`) are a template. Note that their totals undercounted before
  mmtk-core `3a19caeb`.

## 7. Practical notes

- Build with `cargo +1.83.0`; the default stable toolchain does not compile mmtk-core.
- A stale `pfm-sys` build directory breaks the next build. The `mmtk-jdk` scripts delete it before
  building; do the same for hand builds.
- Use `~/mmtk/build_and_check.sh` for laptop builds. It checks that the JDK actually links MMTk and
  embeds the current commit hashes.
- Never run the DaCapo `Harness` from `~/mmtk`: it deletes `./scratch`. Run from a separate
  directory.

## 8. Map of stuck-count handling at `78364b41`

Read-only survey, 2026-11-29. Every line number refers to `78364b41`. Everything below was read in
the code; points still to confirm are marked **open**.

### 8.1 The RC field and its helpers (`src/util/rc.rs`)

- **Width.**
  - `LOG_REF_COUNT_BITS` (`rc.rs:13-23`) is 1/2/3 for `lxr_rc_bits_2/4/8`, and 1 (2 bits) if none
    is given.
  - `MAX_REF_COUNT = REF_COUNT_MASK` (`rc.rs:26`) is 3, 15 or 255.
  - One field per 16 bytes: `RC_TABLE`, `spec_defs.rs:65`, granule `LOG_MIN_OBJECT_SIZE`.
- **"Stuck" means the field equals `MAX_REF_COUNT`.** There is no separate stuck bit.
  - `is_stuck` (`rc.rs:90`): `count == MAX`.
  - `inc` (`rc.rs:105`): at `MAX`, returns `Err(MAX)` and leaves the field unchanged. The
    increment is lost.
  - `dec` (`rc.rs:116`): at `0` or `MAX`, returns `Err` and leaves the field unchanged. The
    decrement is lost ("sticky").
  - `stick` (`rc.rs:94`): forces the field to `MAX`. Defined, but **no caller** anywhere in `src`.
  - `is_dead_or_stuck` (`rc.rs:172`): `count == 0 || count == MAX`.
  - `set` / `set_relaxed` (`rc.rs:129,133`): raw stores, used for "free" (store 0) and for copying
    a count.
- **The same table doubles as the heap's liveness map.**
  - Lines and blocks are free when their RC bytes are all zero: `Block::rc_dead` (`block.rs:652`),
    `object_or_line_is_dead` (`rc.rs:149`), `RCArray` in `has_holes` (`block.rs:798`).
  - Objects larger than a line write `1` into the RC slot at the start of each line they straddle
    (`mark_straddle_object_with_size`, `rc.rs:187`).
  - Consequence: an overflowed object must keep a **non-zero** field (e.g. stay at `MAX`), or
    sweeping and allocation will treat its memory as free.

### 8.2 Q1: where a count becomes stuck (increments)

All increments happen in `ProcessIncs` (`src/plan/lxr/rc.rs`), during the stop-the-world RC pause.

| Where | What happens at `MAX` today | What an overflow method must do |
|---|---|---|
| `ProcessIncs::inc` (`rc.rs:329-331`), used by `process_inc_and_evacuate` (`rc.rs:352-447`) for every root, mature and nursery slot | `rc.inc` returns `Err(MAX)`; the increment is dropped | record +1 in the overflow structure |
| Children of a newly promoted object (`rc.rs:297-309`) | explicitly skips the increment when `rc == MAX` | same: record +1 instead of skipping |
| `LXR::discover_reference` (`global.rs:511-516`), called by the binding when the trace discovers a `java.lang.ref.Reference` (`mmtk-openjdk` `98478b93` `reference_glue.rs:84`) | `+1` on the reference and on the referent "to keep them alive during SATB"; dropped at `MAX` | **Decided (2026-11-29): keep reference processing exactly as it is.** These +1s stay. They are an ordinary increment, so an overflow method records them like any other (+1 in the overflow structure at `MAX`). The two objects are then reclaimed by the trace, as today |

Roots are counted with deferred RC:
- Each pause increments the current roots and keeps them in `curr_roots`.
- At the next pause they become `prev_roots` (`global.rs:357-361`) and are decremented
  (`process_prev_roots`, `global.rs:994`).
- So objects referenced from many stack slots get +n/−n every pause. How much overflow traffic
  this causes is **not relevant for now** (decided 2026-11-29).

### 8.3 Q2: where stuck objects are treated specially (decrements and other checks)

| Where | Behaviour today | What changes with exact counts |
|---|---|---|
| `ProcessDecs::process_decs` (`rc.rs:993-1030`) | skips any object that `is_dead_or_stuck`; otherwise CAS-decrements, and at `1 -> 0` calls `process_dead_object` (inside the CAS closure, guarded by `dead`) | decrement the overflow count when the field is `MAX`, and free the object only when the **true** count reaches 0 |
| **Hazard** in that check: it tests `is_dead_or_stuck(*o)` on the **original** address (`rc.rs:997`) and resolves a mature-evacuation forwarding pointer only afterwards (`rc.rs:1002-1007`) | harmless while counts are sticky: the stale old copy keeps the count it had when copied, and a sticky count never leaves `MAX` | with overflow, the new copy can drop below `MAX` while the old copy still reads `MAX`, so decrements would be **skipped** and the object would leak. Resolve forwarding before any stuck test |
| Children of a dead object (`process_dead_object`, `rc.rs:933-936`) | recursive decrement only if `rc != MAX && rc != 0`; stuck children are skipped | must decrement overflowed children too |
| `mature_sweeping_in_progress && !is_marked` (`rc.rs:998`) | decrements to unmarked objects are skipped between FinalMark/Full and the end of mature sweeping | unchanged in principle, but the trace will free those objects, so their overflow entries must be cleared there (§8.4) |
| `ProcessIncs::dont_evacuate` (`rc.rs:338`) and `is_nursery` (`rc.rs:398`) | "young" means `rc == 0` | unaffected: an overflowed object is never 0 |
| Binding barriers / upcalls (`mmtkFieldBarrier.cpp:16,38`, `mmtkUpcalls.cpp:103` at binding `98478b93`) | only test `mmtk_get_rc(o) != 0` | unaffected, but the width must match (§4) |
| Liveness queries (`immixspace.rs:128-178`, `largeobjectspace.rs:59-70`, `mature_evac.rs:76`, `cm.rs:237,680`) | `count > 0` / `is_dead` | unaffected while an overflowed field stays non-zero |

### 8.4 Q3: what the mark-and-sweep trace does with stuck objects

- **The trace frees dead stuck objects; it never repairs live ones.** No code anywhere recomputes
  the count of a live stuck object: a live object that sticks stays stuck for the rest of the run.
- **Immix space.** After FinalMark/Full, `SweepDeadCycles::process_block` (`rc_work.rs:242-268`)
  walks every 16-byte slot. Any slot with `count != 0` that is unmarked is freed by
  `process_dead_object` (`rc_work.rs:217-240`), which ends with `rc.set(o, 0)`. This frees dead
  cycles and dead stuck objects alike.
- **Large-object space.**
  - `sweep_rc_mature_objects_after_satb` (`largeobjectspace.rs:582-596`), run by
    `RCSweepMatureAfterSATBLOS` (`:622`), frees unmarked objects with `count != 0` and stores 0.
  - `release_object` (`:336-347`) also stores 0.
- **Statistics already exist.** `dead_mature_tracing_stuck_objects` / `_volume` (and `_los_`)
  count dead stuck objects the trace reclaimed (`rc_work.rs:226`, `largeobjectspace.rs:573`).
  They print only with the `instrumentation` feature. This is directly "how much does the trace do
  for stuck objects", the quantity the project wants to shrink.
- **What every method must add.** Each of these "store 0 / free" sites must also clear the object's
  overflow entry. Otherwise a later object at the same address inherits a stale excess. The sites:
  - `rc_work.rs:239`;
  - `largeobjectspace.rs:341`, `:588`;
  - `rc.rs` `process_dead_object`;
  - bulk clears: `Block::clear_rc_table` (`block.rs:546`, called at `rc_work.rs:436` for freed
    defrag blocks), plus any block reset that zeroes `RC_TABLE` (**open:** list them all).

### 8.5 Q4: what happens to the count when an object moves

- **Mature evacuation copies the count.**
  - `trace_forward_rc_mature_object` (`immixspace.rs:1284-1327`), used by `rc_trace_object` for
    objects in defrag-source blocks, copies the object, then `rc.set(new, rc.count(object))`
    (`:1315`).
  - The old copy's field is **not** cleared there. It is cleared when the whole defrag block is
    released (`sweep_mature_evac_candidates`, `rc_work.rs:418-455`, `clear_rc_table` at `:436`).
  - Every method must **move the overflow entry** at `:1315` (old → new) and clear it for the old
    address, either there or when the block is released.
  - With an excess-style table, copying only the field (`MAX`) without the excess silently resets
    the true count to `MAX`.
- **Nursery evacuation** (`process_inc_and_evacuate`, `rc.rs:367-446`) copies only objects with
  `rc == 0` (`rc.rs:398`) and increments the **new** copy (`rc.rs:381,425`). An object that has a
  count is never copied, so nursery evacuation cannot move an overflowed object.
  - **open:** confirm the other path at `rc.rs:367-385` (an object already forwarded by another
    worker) can't apply to an overflowed object.

### 8.6 Concurrency to keep in mind

- Increments run only in the stop-the-world pause.
- Decrements run concurrently with the mutator after the pause (`LAZY_DECREMENTS`).
- **Decided (2026-11-29): decrements happen after increments.** Overflow methods may assume
  increments and decrements on an object never run at the same time. Decrements still run on
  several GC workers in parallel, so concurrent decrements on the same object must be handled.
- The counter `gc_with_unfinished_lazy_jobs` (`global.rs:220-225`) counts GCs that start before
  the previous lazy jobs finished. It is a cheap runtime check of this assumption.

### 8.7 Testing hooks already present

- `sanity` feature: the sanity checker asserts every reachable object has `rc > 0`
  (`sanity_checker.rs:324`). It is the natural place to add "stored count == true count".
- `instrumentation` feature: the `dead_mature_tracing_stuck_*` statistics (§8.4).

## 9. Design: one trait, one struct per method, chosen at compile time

Decided 2026-11-29.

### 9.1 The idea

- A trait `OverflowHandler` defines everything LXR needs from a stuck-count method.
- Each method in §3 is one struct implementing it. Sticky + trace (the control) is the struct
  `Sticky`, whose methods do nothing.
- The rest of LXR only calls the trait's methods and never knows which method is active. Adding a
  method later means writing one new struct, without touching LXR again.

### 9.2 Static dispatch, never `dyn`

The concrete struct is picked by a Cargo feature, through a type alias:

```rust
pub trait OverflowHandler: Sync + Send { /* §9.4 */ }

#[cfg(feature = "lxr_overflow_sticky")]  pub type ActiveOverflow = Sticky;
#[cfg(feature = "lxr_overflow_table")]   pub type ActiveOverflow = ExcessTable;
#[cfg(feature = "lxr_overflow_hashmap")] pub type ActiveOverflow = HashMapOverflow;
```

(Feature and struct names are placeholders.)

- **No performance cost.** The compiler knows the concrete type, so calls are direct and can be
  inlined, exactly like a C++ template.
- `Box<dyn OverflowHandler>` would be like a C++ virtual call: an indirect call through a vtable,
  usually not inlined, on the hot increment/decrement paths. It would also slow down the `Sticky`
  control, so the baseline would no longer be the original LXR. **Do not use `dyn` here**, and do
  not select the method at run time (e.g. from an environment variable).
- `Sticky` must compile back to the original `78364b41` code paths. Check this before trusting any
  comparison.
- **Exactly one method per build.** Add a `compile_error!` that fires when zero or more than one
  `lxr_overflow_*` feature is enabled. Every experiment arm is already a separate PGO build with its
  own feature list, so the method is one more entry in that list, next to `lxr_rc_bits_*`.

### 9.3 Where the handler lives

Not only in the `LXR` struct. Many of the sites in the §8 map are in space-level code that has a
`RefCountHelper` but no `LXR` reference:
- the sweeps that free objects (`rc_work.rs`, `largeobjectspace.rs`);
- the bulk RC-table clears (`block.rs`);
- the mature-evacuation copy (`immixspace.rs:1315`).

Reach the handler through `RefCountHelper` or a global `static OVERFLOW: ActiveOverflow`, so every
site can call it without new plumbing. Preferred shape: `RefCountHelper::inc`/`dec` call the
handler only when the field is at `MAX`. The fast path below `MAX` stays one CAS on the small field.

### 9.4 Trait methods (first version)

Derived from the §8 map. Expect to adjust it when the second method is written.

| Method | Called from | Meaning |
|---|---|---|
| `inc_overflow(o)` | an increment arrives while the field is `MAX` (§8.2) | record +1 above `MAX` |
| `dec_overflow(o) -> bool` | a decrement arrives while the field is `MAX` (§8.3) | record −1; return `true` when the true count drops below `MAX`, so the caller lowers the field |
| `on_free(o)` | every "store 0" / free site (§8.4) | clear the object's overflow state |
| `on_free_range(block)` | bulk RC-table clears (§8.4) | clear all overflow state for that memory |
| `on_move(old, new)` | mature evacuation copy, `immixspace.rs:1315` (§8.5) | move the overflow state to the new address and clear the old one |
| `flush()` | end of the increment phase | for batching methods; no-op otherwise |
| `true_count(o)` | tests, sanity checks | field + overflow state |
| extra side metadata | LXR's metadata list, `global.rs:537` | a table-based method registers its table |

For `Sticky`:
- `inc_overflow` / `dec_overflow` do nothing (`dec_overflow` returns `false`, so the field stays at
  `MAX`).
- The hooks are no-ops.
- `true_count` returns the field value. For a stuck object it is only a lower bound.

### 9.5 Fixes in LXR itself, independent of the method

- **The §8.3 decrement hazard.** `process_decs` tests `is_dead_or_stuck` on the original address
  before following the mature-evacuation forwarding pointer. Resolve forwarding first.
- **Skip sites must call the trait instead of skipping.** Increments to children of a promoted
  object (`rc.rs:297-309`) and recursive decrements of a dead object's children (`rc.rs:933-936`)
  skip stuck targets explicitly today. With `Sticky`, the trait call does nothing, so behaviour is
  unchanged.

### 9.6 First implementation step

Write the trait, `Sticky`, the feature selection with its `compile_error!` check, and route every
§8 site through the trait. Then confirm a `Sticky` build behaves exactly like `78364b41` before
writing any real method.

## 10. Status

| Date | State |
|---|---|
| 2026-11-29 | Branch `lxr-stuck-rc` created at `78364b41`. No code changes yet |
| 2026-11-29 | §5 step 1 done: stuck-count map in §8 |
| 2026-11-29 | Design chosen (§9): `OverflowHandler` trait, one struct per method, selected at compile time. Next: §9.6 (trait + `Sticky`), and §5 step 2 (binding width) before the first real build |
