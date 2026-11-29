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

1. **Map stuck-count handling at `78364b41`** (read-only):
   - where a count saturates and sticks (`util/rc.rs`, `plan/lxr/rc.rs`);
   - which paths skip or special-case stuck objects;
   - what the concurrent trace and final mark do with them (`plan/lxr/cm.rs`, `global.rs`);
   - how mature and nursery evacuation copy an object's RC metadata (`mature_evac.rs`,
     `immixspace.rs`, `rc.rs`).
2. Decide how the binding gets the RC width.
3. Choose the first method to implement and the testing approach.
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

## 8. Status

| Date | State |
|---|---|
| 2026-11-29 | Branch `lxr-stuck-rc` created at `78364b41`. No code changes yet. Next: §5 step 1 |
