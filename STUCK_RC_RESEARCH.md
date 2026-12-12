# Stuck reference-count handling in LXR — research project

Start here. This file explains what the `lxr-stuck-rc` branch is for, what has been decided, and
what is still open, so a new session can continue without the conversation that started it.
It was started on **2026-11-29** and last updated **2026-12-05**. Update the "Status" section as
work lands.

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
| Binding | `mmtk-openjdk` branch `lxr-class-unload` at `71c6597`, pushed to `origin` (`github.com:EyalRavid/mmtk-openjdk`), 2-bit. Decided 2026-12-05. Not `98478b9`, which crashes with class unloading on (§11) |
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
  inside its full/final-mark traces. With binding `98478b9`, class unloading crashes every
  benchmark; binding `71c6597` fixes it (§11).
- **The binding hardcodes the RC width.** `mmtk-openjdk/openjdk/mmtk.h` `mmtk_get_rc()` calls one
  fixed `mmtk_get_rc_<N>bits`. It is used by the write barrier and `mmtkUpcalls.cpp`.
  - If mmtk-core is built with a different `lxr_rc_bits_*`, the JVM segfaults at startup.
  - Existing baseline bindings: `98478b93` (2-bit), `7e9d4a2` (branch `lxr-rc4`, 4-bit). Both have
    class unloading disabled (§11).
  - Making the width a parameter needs either one binding commit per width, or the binding reading
    the width from mmtk-core.
  - This branch is paired with binding `71c6597` (2-bit). Another width needs its own `mmtk.h`
    edit on top of `71c6597`.

## 5. Next steps

1. **Done (§8).** Map stuck-count handling at `78364b41` (read-only):
   - where a count saturates and sticks (`util/rc.rs`, `plan/lxr/rc.rs`);
   - which paths skip or special-case stuck objects;
   - what the concurrent trace and final mark do with them (`plan/lxr/cm.rs`, `global.rs`);
   - how mature and nursery evacuation copy an object's RC metadata (`mature_evac.rs`,
     `immixspace.rs`, `rc.rs`).
2. Decide how the binding gets the RC width. **Partly done (2026-12-05):** the binding is
   `71c6597` (2-bit); the per-width question is still open.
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
- Unit tests: `cargo +1.83.0 test --lib --features mock_test,lxr_rc_bits_2 -- --skip mock_test_`
  (472 pass, 10 ignored with reasons). Needs `clap` pinned to 4.5.20 in the untracked `Cargo.lock`
  (`cargo +1.83.0 update -p clap --precise 4.5.20`). The `mock_test_*` tests are skipped: most
  start MMTk and hang under the fork, since `MockVM` was never ported to LXR.
- `RcHandler` tests: `cargo +1.83.0 test --lib --features mock_test,lxr_rc_bits_2 -- rc_handler`
  (13 tests in `src/util/rc_handler.rs`; they map only the RC table, no MMTk instance). Each of 7
  planted bugs in `RcHandler` (2026-12-11) failed them 5/5 times.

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
- FinalMark and Full pauses are no exception (checked 2026-11-30):
  - their root slots are incremented as usual, then traced by `LXRStopTheWorldProcessEdges`;
  - that trace records each root, at its forwarded address if it moved, into `curr_roots`
    (`cm.rs:576-584, 612-615`, same `should_skip_decs` filter as `rc.rs:699`);
  - so the next pause decrements them. Every root increment is matched.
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
- **The sweep does not decrement the children of the objects it frees** (confirmed 2026-11-30).
  - `SweepDeadCycles::process_dead_object` (`rc_work.rs:217-240`) and the large-object sweep
    (`largeobjectspace.rs:582-596`) only store 0.
  - The only code in `plan/lxr` and `policy` that visits an object's fields is: the write barrier
    (`barrier.rs:309`), promotion increments (`rc.rs:265`), RC-death decrements (`rc.rs:924`), and
    the tracing scans (`cm.rs:256, 820, 965`). None runs for swept objects.
  - Consequence: a **live** object referenced by swept garbage keeps that reference in its count.
    Its count stays too high until it is itself swept by a later trace.
  - Harmless with sticky counts. With exact counts it means a trace leaves some counts
    **over-estimated**: RC alone can no longer reclaim those objects. Decide per method whether to
    fix this (e.g. decrement the children of swept objects).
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

## 9. Design: one trait owns the count, one struct per method, chosen at compile time

Decided 2026-11-29.

### 9.1 The idea

- **`RcHandler<O>`** (`src/util/rc_handler.rs`) is a struct that owns every object's reference
  count. LXR does all count operations through its four public methods: `inc`, `dec`, `count`,
  `is_zero`. LXR never reads or writes the RC field to manipulate a count, and never checks `MAX`.
- `RcHandler` itself handles every count that fits in the RC field by calling `RefCountHelper`'s
  own `inc`/`dec`/`count`/`is_dead`. The fast path is therefore exactly LXR's original code,
  shared by all methods.
- **Layering** (decided 2026-11-29):
  - `RefCountHelper` (`src/util/rc.rs`) is the low level: raw access to the small RC field. It never
    calls `RcHandler`.
  - `RcHandler` sits on top of it. Its methods are generic over `VM` (`inc::<VM>(o)`), so the struct
    and its single instance need no type parameter.
  - LXR's count operations move from `RefCountHelper` to `RcHandler`. The raw-memory uses stay on
    `RefCountHelper`: block scans, straddle-line marks, and `set(o, 0)` on free.
- **Only when the field is at `MAX`** does it call the method's `Overflow` implementation (`O`).
  `Overflow` is a crate-private trait with `inc`, `dec`, `count`, and `RcHandler` keeps it in a
  private field, so LXR cannot call it directly.
- Each method in §3 is one struct implementing `Overflow`. **All implementations, and the
  `ActiveRc` selection, live in `src/plan/lxr/overflow.rs`** (decided 2026-11-29).
  `RcHandler` and the `Overflow` trait stay in `src/util/rc_handler.rs`.
- Sticky + trace (the control) is `Sticky`: its `Overflow` changes nothing, so the field stays at
  `MAX`.
- Adding a method later means writing one new `Overflow` struct, without touching LXR or
  `RcHandler`.

How the design was reached (2026-11-29):
- **Option 1, rejected:** the caller handles counts below `MAX` and calls a trait only for the
  overflow part. Writes to the field would be split between the caller and the trait, so two pieces
  of code would share one invariant and have to agree on every race between parallel decrements.
- **Option 2:** a trait owns the whole count. Every method would reimplement the fast path, which
  risks small differences that change timings for reasons unrelated to stuck handling.
- **Option B, chosen:** option 2's single owner, with the fast path fixed in `RcHandler` and only
  the `MAX` case per method.
- Rust has no private trait methods, so the "private" part is a separate crate-private trait held in
  a private field.
- Trade-off: no method can change the fast path. If one ever needs to (e.g. batching below `MAX`),
  add a hook then, deliberately.

### 9.2 Static dispatch, never `dyn`

The concrete struct is picked by a Cargo feature, through a type alias:

```rust
#[cfg(feature = "lxr_rc_sticky")]  pub type ActiveRc = RcHandler<Sticky>;
#[cfg(feature = "lxr_rc_table")]   pub type ActiveRc = RcHandler<ExcessTable>;
#[cfg(feature = "lxr_rc_hashmap")] pub type ActiveRc = RcHandler<HashMapOverflow>;
```

(Feature and struct names are placeholders.)

- **No performance cost.** The compiler knows the concrete type, so calls are direct and can be
  inlined, exactly like a C++ template.
- `dyn Overflow` would be like a C++ virtual call: an indirect call through a vtable, usually
  not inlined, on the hot increment/decrement paths. It would also slow down the `Sticky` control,
  so the baseline would no longer be the original LXR. **Do not use `dyn` here**, and do not select
  the method at run time (e.g. from an environment variable).
- `Sticky` must compile back to the original `78364b41` code paths. Check this before trusting any
  comparison.
- **Exactly one method per build.** Add a `compile_error!` that fires when zero or more than one
  method feature is enabled. Every experiment arm is already a separate PGO build with its own
  feature list, so the method is one more entry in that list, next to `lxr_rc_bits_*`.

### 9.3 Where the handler lives

Not only in the `LXR` struct. Many of the sites in the §8 map are in space-level code that has a
`RefCountHelper` but no `LXR` reference:
- the sweeps that free objects (`rc_work.rs`, `largeobjectspace.rs`);
- the bulk RC-table clears (`block.rs`);
- the mature-evacuation copy (`immixspace.rs:1315`).

Reach the handler through `RefCountHelper` or a global `static RC: ActiveRc`, so every site can call
it without new plumbing.

### 9.4 Trait methods

**Public API, `RcHandler<O>`** (decided 2026-11-29):

| Method | Meaning |
|---|---|
| `inc(o) -> usize` | count += 1; returns the previous count. Field below `MAX`: CAS on the field. At `MAX`: `O::inc` |
| `dec(o, on_death) -> usize` | count −= 1; returns the previous count. Field at 0: no change, returns 0. Field below `MAX`: CAS on the field, calling `on_death()` when the count is 1, **before** the field becomes 0. At `MAX`: `O::dec` |
| `count(o) -> usize` | the field, or `O::count` when the field is `MAX` |
| `is_zero(o) -> bool` | field == 0 |

**Per-method trait, `Overflow`** (crate-private), called only when the field is `MAX`:

| Method | Meaning |
|---|---|
| `inc(o) -> usize` | record +1; return the previous true count |
| `dec(o) -> usize` | record −1; return the previous true count. Decides whether the field leaves `MAX` (`Sticky`: never) |
| `count(o) -> usize` | the true count. `Sticky` returns `MAX`, a lower bound |

Counts are `usize` because a true count can exceed the field's maximum.

**Rules for every implementation:**
- The RC field must stay **non-zero** while the count is non-zero, and should read `MAX` while the
  count is above `MAX`. The RC table is also read as raw memory (§8.1), and those uses stay outside
  the trait:
  - `Block::rc_dead`, which scans the table 128 bits at a time;
  - the free-line search used by allocation;
  - the `1`s that large objects write at each line they straddle.
- **Shared fast path**, enforced by the structure: counts below `MAX` are handled only by
  `RcHandler`, so methods differ only in what happens at `MAX`. This keeps measured differences
  about stuck-count handling.
- Decrements run on several GC workers in parallel, also for the same object. Increments never
  overlap decrements (§8.6).

**Why `dec` takes `on_death`** (2026-11-30):
- When a count goes 1 → 0, the dead object must be processed first, then the field set to 0. LXR
  always did it this way: `process_dead_object` ran inside the CAS closure.
- Processing reads the dead object's fields and queues decrements for its children.
- The mutator allocator finds free lines by reading the RC table **live**: `rc_get_next_available_lines`
  (`immixspace.rs:1440`) treats a line as free when all its RC entries are 0 (`line.rs:320`).
- If the field became 0 first, the line could be handed to a mutator and overwritten while the dead
  object's fields are still being read.
- Death only happens in the small field: an overflowed count has to come back down through `MAX`,
  so the callback lives on `RcHandler`'s fast path. `Overflow::dec` never sees a death.
- `process_decs` now calls `RC.dec::<VM>(o, || is_los = self.process_dead_object(o, lxr))` and
  frees a large object when the previous count was 1.

**Not in the trait yet.** The §8 map shows these sites still need handling, so they will come back
as methods or be handled another way:
- **free:** every "store 0" site, and the bulk RC-table clears (§8.4);
- **move:** the mature-evacuation copy, `immixspace.rs:1315` (§8.5);
- **flush:** for batching methods;
- **side metadata:** a table-based method must register its table at `global.rs:537`.

### 9.5 Fixes in LXR itself, independent of the method

- **The stuck part of `process_decs`'s skip check is removed.** It skipped `is_dead_or_stuck(old
  address)`; it now skips only `RC.is_zero(old address)`. Stuck objects reach `RC.dec`, and the
  method decides. With `Sticky` the result is unchanged.
- **Known, deliberately not fixed (decided 2026-11-30): decrements to evacuated objects in the
  sweep window.**
  - `process_decs` runs its skip checks on the object's **old** address, before following a
    mature-evacuation forwarding pointer (`rc.rs:994-1001`).
  - Evacuation marks the new copy and unmarks the old one (`immixspace.rs:1315-1317`).
  - So right after a FinalMark/Full pause (`mature_sweeping_in_progress`), a decrement recorded
    before the pause against an evacuated object is skipped, and the new copy's count stays too
    high. Found by reading the code, not observed at runtime.
  - A third over-count source, next to reference discovery (§8.2) and the sweep (§8.4). Harmless
    for sticky counts; it limits how exact the counts of real methods can be. To fix, follow the
    forwarding pointer before the checks.
- **Skip sites go through the trait instead of skipping.** These skip stuck targets explicitly
  today:
  - increments to the children of a promoted object (`rc.rs:297-309`);
  - recursive decrements of a dead object's children (`rc.rs:933-936`).

  Under option 2 they just call `inc`/`dec`. With `Sticky`, the result is unchanged.

### 9.6 First implementation step

Written:
- `RcHandler` and the `Overflow` trait;
- `Sticky`, in `src/plan/lxr/overflow.rs`, with `ActiveRc = RcHandler<Sticky>`.

The feature selection and its `compile_error!` check are added together with the second method:
with only `Sticky` there is nothing to select.

Routed through `RC` (the single `static RC: ActiveRc`, in `overflow.rs`), 2026-11-30:
- `ProcessIncs::inc` (promotion test);
- increments to the children of a promoted object, which no longer skip `MAX` themselves;
- the two young-object checks (`dont_evacuate`, `is_nursery`);
- recursive decrements of a dead object's children, which no longer skip `MAX`;
- `should_process_reference` / `discover_reference` (`global.rs`).

Behaviour note for `Sticky`: a dead object's stuck children are now pushed onto the decrement
buffer. `process_decs` passes them to `RC.dec`, where `Sticky` leaves them at `MAX`. The result is
the same as before, with a little extra queueing work.

`process_decs` is routed through `RC.dec` with `on_death` (§9.4), with its skip logic unchanged
apart from the stuck test. Every count operation in LXR now goes through `RC`; only raw-memory uses
and the `is_stuck` statistics remain on `RefCountHelper`.

**Sticky vs `78364b41`, checked 2026-12-05 (§11.3).** Correct with every feature on. The GC
behaviour matches: same pause counts and similar stop-the-world totals. The laptop is too noisy to
confirm execution time. Still to do: confirm execution time on the evaluation machine.

**Inlining check, 2026-12-10** (the `.so` files of `lxr-sticky-cu` and `lxr-orig-cu`, both built
with `lto = true`, `codegen-units = 1`, binding `71c6597`):
- **Decrements, `count`, `is_zero`: same code.** `process_decs` has the same calls and the same two
  inline `lock cmpxchg` in both builds; only register allocation differs. Every other RC caller
  calls the same helpers.
- **`Sticky` costs nothing.** `Sticky::inc` is inlined into `RcHandler::inc` (the stuck branch is
  just `mov $3`); no `Overflow` method exists as a function in the `.so`.
- **Increments: different code, and Sticky's is better.** The original calls a generic
  `side_metadata_access` (0x1c3 bytes) that reads the metadata spec at run time, picks the memory
  ordering through a jump table, and calls `atomic_compare_exchange_weak` as a function. In
  Sticky, LLVM specialised that code into `RcHandler::inc` (0x6b bytes): constant table address,
  inline `lock cmpxchg`, no jump table. `RcHandler::inc` stays a separate function, called from
  `process_slot` and `process_inc_and_evacuate`; the original also calls a function there.
- This is an LLVM inlining decision, not a change in logic, and it cannot be steered back to the
  original's code. Consequence: **the control arm for every method is `Sticky`, not `78364b41`.**
  All methods share `RcHandler`'s fast path, so method-vs-Sticky isolates the overflow method.
  `78364b41` vs Sticky is only a check that the refactor did not slow LXR; if Sticky turns out
  measurably faster on the evaluation machine, report that as a side effect of the refactor.

## 10. Status

| Date | State |
|---|---|
| 2026-11-29 | Branch `lxr-stuck-rc` created at `78364b41`. No code changes yet |
| 2026-11-29 | §5 step 1 done: stuck-count map in §8 |
| 2026-11-29 | Design chosen (§9): `OverflowHandler` trait, one struct per method, selected at compile time. Next: §9.6 (trait + `Sticky`), and §5 step 2 (binding width) before the first real build |
| 2026-11-29 | Design revised to option 2: trait renamed `RcHandler` (`src/util/rc_handler.rs`) and owns the whole count (`inc`, `dec`, `count`, `is_zero`) |
| 2026-11-29 | Restructured as option B: `RcHandler<O>` struct (shared fast path) + crate-private `Overflow` trait per method. Next: §9.6 (`Sticky`, feature selection, rewire LXR) |
| 2026-11-30 | §9.6 written: `RcHandler`, `Sticky`; every LXR count operation routed through `RC` (`6acea244`). JDKs `lxr-sticky` and `lxr-orig` built, with binding `98478b9` |
| 2026-12-05 | Class unloading crashes every benchmark in both arms. Root cause is in binding `98478b9` (§11). Fixed by binding `71c6597` (branch `lxr-class-unload`, pushed), now the project binding |
| 2026-12-05 | Sticky vs `78364b41` with every feature on: no crashes, matching GC behaviour (§11.3). Next: inlining check of the Sticky hot path, then the first real method |
| 2026-12-10 | Inlining check (§9.6): decrements compile the same; Sticky's increment is a tighter, specialised version of the original's. Sticky is the control arm. Upstream restart paused until Wenyu replies; work continues on `lxr-stuck-rc` |
| 2026-12-11 | Unit-test build repaired; 13 `RcHandler` tests (§7) |
| 2026-12-12 | Audit of count writes outside `RcHandler` (§12): four need table handling (W1–W4). Risk 2 (stale decrements) ruled out by code reading; runtime counter planned |

## 11. Class unloading and the binding (2026-12-05)

### 11.1 The bug: binding `98478b9` frees live class-loader objects

- With class unloading on (the JVM default), every DaCapo benchmark crashed: 78/78 runs, 13
  benchmarks, in both `lxr-orig` (`78364b41`) and `lxr-sticky`.
  - Symptoms: SIGSEGV or NullPointerException in JDK or benchmark code, e.g.
    `LinkResolver::resolve_invokeinterface`.
  - Most runs crashed after only 2–5 RC pauses, before any trace.
- **Not reference processing.** Java references are processed only in FinalMark/Full pauses, which
  had not happened yet. With class unloading off and reference processing on, all runs passed, many
  with 70–140 SATB cycles.
- **Root cause, in the binding.** Upstream commit `8e987da` ("Disable class unloading", Wenyu Zhao,
  2025-08) removed the binding's class-unloading support. `98478b9` (branch `lxr-x/no-unload2`)
  descends from it, as do the CRISP and `lxr-rc4`/`lxr-rc8` bindings.
  - With `ClassUnloading` on, `mmtkHeap.cpp` `scan_class_loader_data_graph_roots` reports the
    handles of a non-built-in class loader (e.g. DaCapo's) **only if `has_modified_oops`**, then
    clears the flag.
  - The Rust side reports every such slot as `RootKind::Strong`. Before `8e987da` it used the
    CLD-specific kinds, which mmtk-core never decrements (`should_skip_decs`).
  - LXR increments a handle's target once, decrements it at the next pause as a stale root, and
    never increments it again. Class mirrors and constant-pool arrays are freed while still
    referenced.
  - `8e987da` also commented out `unload_classes`, so this binding never unloaded a class anyway.

### 11.2 The fix: binding `71c6597`

- `71c6597` = `98478b9` + a revert of `8e987da`, which applies without conflicts. It is branch
  `lxr-class-unload` on `github.com:EyalRavid/mmtk-openjdk`.
- It is the same code as Wenyu's `lxr-x/with-class-unload` (`46546ed`) plus our RC-width commits
  (`7043885`..`98478b9`).
- mmtk-core needs no change: its CLD root kinds, `vm_release(do_unloading)` and class-unloading
  fixes (Jan 2024) are all in `78364b41`.
- Result: with class unloading on, 39/39 runs passed on Sticky (13 benchmarks x 3), and
  `unload_classes` ran in every run.
- Why upstream disabled class unloading is unknown. Laptop runs found no problem.

### 11.3 Sticky vs `78364b41`, every feature on

- JDKs, both 2-bit with binding `71c6597`:
  - `lxr-orig-cu`: core `78364b41` (`~/mmtk/orig`);
  - `lxr-sticky-cu`: core `6acea244`.
- Setup: one JVM at a time, `MMTK_THREADS=4`, 5 iterations, class unloading and reference
  processing on. Heaps: lusearch 64M, xalan 60M, jython 120M, avrora 40M, luindex 100M,
  sunflow 90M, fop 200M, pmd 450M, spring 150M, tomcat 100M, batik 500M, biojava 500M, h2 1500M.
  - Scripts: `~/mmtk-runs/bin/matrix.sh`, `compare.py`. Results: `~/mmtk-runs/equiv-cu-on`.
  - Stopped after 58 of 130 runs (2–3 trials per benchmark and arm).
- **Correctness:** 54 passed, with no GC crash in either arm. All 4 failures were the logging panic
  in §11.4.
- **GC behaviour matches.** Per-benchmark pause counts are equal or within noise, e.g.:
  - lusearch: 2436 vs 2437 RC pauses, 71 vs 71 SATB cycles;
  - xalan: 534 vs 535 RC pauses, 143 vs 144 SATB cycles.

  Stop-the-world totals agree within ~10%, apart from biojava (1033 vs 719 ms, 2 trials).
- **Execution time is not measurable on the laptop.** The same JDK varies by ±25–40% between
  trials, e.g. baseline lusearch 7.2–9.1 s. Sticky/baseline ratios range from 0.65 to 1.47, in both
  directions. Timing goes on the evaluation machine.

### 11.4 Laptop notes

- **Verbose logging can abort the JVM.** `boot_time_secs()` (`lib.rs:254`) calls
  `SystemTime::elapsed().unwrap()`, which panics when the WSL clock steps backwards. That aborts
  the JVM (exit 134, `SystemTimeError`).
  - Its only caller is the `gc_log!` timestamp, so it fires only with `MMTK_VERBOSE`.
  - It hit 4–11% of runs.
  - Fix (switch to `Instant`) in both arms before collecting per-pause times with `MMTK_VERBOSE=2`
    (§5 step 4).
- DaCapo `spring` listens on port 8080. Parallel runs need `-Dserver.port=<unique>`.

## 12. Audit: count changes outside `RcHandler` (2026-12-12)

A real overflow method keeps a count outside the RC field, so every place that changes the field
without `RcHandler` can desynchronise the two. This section lists all of them at `lxr-stuck-rc`
(`1a0bbc77`), and what an exact table must do at each. Reads are harmless: with a table, the field
is `MAX` exactly when the true count is at least `MAX`, so every `!= 0`, `== 0` and `is_dead` test
in LXR and the binding still gives the same answer.

### 12.1 Writes that matter

| # | Where | When | What it does | Table must |
|---|---|---|---|---|
| W1 | `SweepDeadCycles::process_dead_object`, `policy/immix/rc_work.rs:239` | lazily after FinalMark / Full | `set(o, 0)` on every unmarked object with count != 0, stuck ones included | forget `o` |
| W2 | `LargeObjectSpace::sweep_rc_mature_objects_after_satb`, `policy/largeobjectspace.rs:588` | after FinalMark / Full | `set(o, 0)` on unmarked mature large objects | forget `o` |
| W3 | `MatureEvacuationSet::sweep_mature_evac_candidates` → `Block::clear_rc_table`, `rc_work.rs:436` | FinalMark / Full | zeroes the whole RC table of each defrag source block; live objects were already copied out, so what is left is dead | forget every entry in the block (scan the block's RC bytes for `MAX` before zeroing) |
| W4 | `ImmixSpace::trace_forward_rc_mature_object`, `policy/immix/immixspace.rs:1315` | mature evacuation during a trace | `set(new, count(old))` | move the entry from `old` to `new` |

Mature evacuation is on in our builds (`RC_MATURE_EVACUATION = !lxr_no_mature_evac`), so W3 and W4
are live paths.

### 12.2 Writes that need nothing

- `LargeObjectSpace::release_object` `set(o, 0)` (`largeobjectspace.rs:341`): every caller reaches it
  with the count already 0 (`rc_free`, `release_rc_nursery_objects`) or after W2.
- Straddle lines (`mark_straddle_object_with_size` / `unmark_straddle_object`, `util/rc.rs:187/205`):
  write 1 or 0 into the field of each line start *inside* a large object. Those addresses are never
  object starts, never reach `MAX`, and never have entries.
- Other `bzero_metadata` calls (mark bits, log bits, unlog bits, forwarding bits, line marks, pin
  bits, VO bits) touch other side tables, not `RC_TABLE`.
- `stick` and `set_relaxed` have no callers besides the straddle code above.
- The binding only reads the field (`mmtk_get_rc*` in `mmtk.h`, used as `!= 0`), never writes it.

### 12.3 Consequences for the design

- `Overflow` needs two more methods, both no-ops for `Sticky`: `forget(o)` (W1, W2, and per object
  in W3) and `moved(old, new)` (W4). `RcHandler` gets matching wrappers, so LXR code calls `RC.*`
  for these writes too, and the raw `set` calls at W1–W4 go away.
- W1/W2 run concurrently with mutators (lazy sweeping), so `forget` must be safe against concurrent
  `inc`/`dec` on other objects; the table must be a concurrent map.
- Decision (2026-12-11, confirmed 2026-12-12): forget eagerly at W1–W3, not by a later sweep of
  stale entries. W1 already visits every dead object and has its count loaded, so it costs a compare
  plus one lookup per dead stuck object; only W3 adds a scan (of the block's RC bytes).
- **Done 2026-12-12:** `Overflow` has `const HAS_STATE`, `forget` and `moved` (no-ops in `Sticky`,
  `HAS_STATE = false`). `RcHandler::clear` (W1, W2), `clear_block` (W3) and `copy` (W4) replace the
  raw writes. With Sticky, the release `.so` has the same 1759 functions as `lxr-sticky-cu`: W1 and
  W4 compile to identical code, W2 and W3 differ only in register allocation, and no new function
  appears. 17 `RcHandler` tests; 7 planted bugs in the new code each failed them 3/3.

### 12.4 Risks found along the way

- **Counts are upper bounds even with an exact table.** W1/W2 free trace-dead objects without
  decrementing their children, so a live child of a dead cycle keeps that reference in its count
  until the next trace frees it. Roots that are never decremented (`MatureWeakRoots`, §8) add more.
  "Exact" means exact relative to LXR's own counting; the gain over Sticky is bounded by this.
- **Stale decrements become harmful at `MAX`.** A decrement for an object the trace already freed is
  skipped by `process_decs` only while `mature_sweeping_in_progress` (`plan/lxr/rc.rs:994`). With
  Sticky, a stale decrement that reaches a reused address whose new object is at `MAX` does nothing;
  with a table it lowers a real count and can free a live object. Before trusting the table, confirm
  that no decrement buffered before a FinalMark / Full survives past the end of the lazy sweep.

**Risk 2 checked by code reading (2026-12-12): it cannot happen.**
- A stale decrement can only target an object the trace found dead. Mutators cannot reach such an
  object after InitialMark, so the decrement was buffered before FinalMark (or is a recursive
  decrement from one that was).
- After FinalMark / Full, those decrements run lazily, as `ProcessDecs` packets in the
  `Unconstrained` bucket, side by side with the sweep (W1/W2, also lazy).
- `ProcessDecs::do_work` recomputes `mature_sweeping_in_progress` on every packet
  (`plan/lxr/rc.rs:1025`): true while `previous_pause() == FinalMark` (or the pause is Full), i.e.
  until the *next* pause ends. While it is true, every decrement to an unmarked object is skipped
  (`rc.rs:994`).
- New objects at reused addresses are unmarked until the next trace, so they are skipped too
  (the decrement is lost: an over-count, never a premature free).
- Packets still unfinished when the next pause starts stay in `Unconstrained`, which is always open,
  and that pause ends only when every bucket is empty, so they finish inside it, still with the flag
  true. The one path that moves packets out of a pause
  (`pause_concurrent_marking_work_packets_during_gc`, `global.rs:903`) runs only for RC pauses
  during concurrent marking, and FinalMark turns marking off at its start (`global.rs:418`);
  marking restarts only at the end of the next InitialMark.
- So every pre-trace decrement is processed while the flag is true.
- Not checked at run time. A cheap check for the exact-table runs: stamp each `ProcessDecs` packet
  with the GC number it was created in, and count packets from before the last FinalMark / Full that
  run with the flag false. That count must stay 0.
