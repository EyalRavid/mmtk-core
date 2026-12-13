use crate::policy::immix::block::Block;
use crate::util::rc::{RefCountHelper, MAX_REF_COUNT, MIN_OBJECT_SIZE};
use crate::util::ObjectReference;
use crate::vm::VMBinding;

/// A stuck-count method: called only when the RC field is at `MAX_REF_COUNT`. Counts are true
/// counts; `inc`/`dec` return the previous one, and `dec` decides whether the field leaves `MAX`.
/// `inc`/`dec` return `None` when the field is no longer `MAX` by the time the method looks at it;
/// `RcHandler` then redoes the operation on the field.
pub(crate) trait Overflow: Sync + Send {
    /// False when the method keeps nothing outside the RC field, so that the bookkeeping for
    /// `forget` and `moved` compiles away.
    const HAS_STATE: bool;

    fn inc(&self, o: ObjectReference) -> Option<usize>;
    fn dec(&self, o: ObjectReference) -> Option<usize>;
    fn count(&self, o: ObjectReference) -> usize;
    /// `o` was freed without decrements (the trace found it dead) while its field was `MAX`.
    fn forget(&self, o: ObjectReference);
    /// `old` was copied to `new` while its field was `MAX`; `new` takes `old`'s count, as `copy`
    /// does for the field.
    fn moved(&self, old: ObjectReference, new: ObjectReference);
    /// Number of objects the method holds state for.
    fn entries(&self) -> usize {
        0
    }
}

/// Owns every object's reference count. Counts that fit in the RC field are handled here through
/// `RefCountHelper`, the same way for every method; the rest goes to `O`. Selected at compile time;
/// never use as `dyn`.
pub(crate) struct RcHandler<O: Overflow> {
    overflow: O,
}

impl<O: Overflow> RcHandler<O> {
    pub(crate) const fn new(overflow: O) -> Self {
        Self { overflow }
    }

    /// Returns the previous count.
    pub(crate) fn inc<VM: VMBinding>(&self, o: ObjectReference) -> usize {
        loop {
            match RefCountHelper::<VM>::NEW.inc(o) {
                Ok(prev) => return prev as usize,
                Err(_) => {
                    if let Some(prev) = self.overflow.inc(o) {
                        return prev;
                    }
                }
            }
        }
    }

    /// Returns the previous count. `on_death` runs when the count is 1, before the field becomes 0:
    /// the object's memory must not look free while it is still being processed.
    pub(crate) fn dec<VM: VMBinding>(&self, o: ObjectReference, mut on_death: impl FnMut()) -> usize {
        let mut dead = false;
        loop {
            let result = RefCountHelper::<VM>::NEW.fetch_update(o, |c| {
                if c == 1 && !dead {
                    dead = true;
                    on_death();
                }
                debug_assert!(c <= MAX_REF_COUNT);
                (c != 0 && c != MAX_REF_COUNT).then(|| c - 1)
            });
            match result {
                Ok(prev) => return prev as usize,
                Err(0) => return 0,
                Err(_) => {
                    if let Some(prev) = self.overflow.dec(o) {
                        return prev;
                    }
                }
            }
        }
    }

    pub(crate) fn count<VM: VMBinding>(&self, o: ObjectReference) -> usize {
        match RefCountHelper::<VM>::NEW.count(o) {
            MAX_REF_COUNT => self.overflow.count(o),
            x => x as usize,
        }
    }

    pub(crate) fn has_state(&self) -> bool {
        O::HAS_STATE
    }

    pub(crate) fn overflow_entries(&self) -> usize {
        self.overflow.entries()
    }

    pub(crate) fn is_zero<VM: VMBinding>(&self, o: ObjectReference) -> bool {
        RefCountHelper::<VM>::NEW.is_dead(o)
    }

    /// Sets the count of `o`, which the trace found dead, to 0 without decrements.
    pub(crate) fn clear<VM: VMBinding>(&self, o: ObjectReference) {
        let rc = RefCountHelper::<VM>::NEW;
        if O::HAS_STATE && rc.count(o) == MAX_REF_COUNT {
            self.overflow.forget(o);
        }
        rc.set(o, 0);
    }

    /// Sets every count in `block` to 0. Its live objects must already have been copied out; the
    /// dead ones are visited only here (the dead-object sweep skips defrag blocks).
    pub(crate) fn clear_block<VM: VMBinding>(&self, block: Block) {
        if O::HAS_STATE {
            let rc = RefCountHelper::<VM>::NEW;
            let mut cursor = block.start();
            while cursor < block.end() {
                let o = cursor.to_object_reference::<VM>();
                if rc.count(o) == MAX_REF_COUNT {
                    self.overflow.forget(o);
                }
                cursor = cursor + MIN_OBJECT_SIZE;
            }
        }
        block.clear_rc_table::<VM>();
    }

    /// Gives `new` the count of `old`, which it is a copy of.
    pub(crate) fn copy<VM: VMBinding>(&self, old: ObjectReference, new: ObjectReference) {
        let rc = RefCountHelper::<VM>::NEW;
        let c = rc.count(old);
        rc.set(new, c);
        if O::HAS_STATE && c == MAX_REF_COUNT {
            self.overflow.moved(old, new);
        }
    }
}

#[cfg(all(test, feature = "mock_test"))]
mod tests {
    use super::*;
    use crate::plan::lxr::overflow::{HashOverflow, Sticky};
    use crate::util::constants::{BYTES_IN_PAGE, MIN_OBJECT_SIZE};
    use crate::util::linear_scan::Region;
    use crate::util::metadata::side_metadata::SideMetadataContext;
    use crate::util::rc::RC_TABLE;
    use crate::util::test_util::mock_vm::MockVM;
    use crate::util::test_util::rc_handler_test_region;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Once;

    const MAX: usize = MAX_REF_COUNT as usize;
    const MAPPED_BYTES: usize = 64 * BYTES_IN_PAGE;
    /// The last block of the mapped range is kept for `clear_block`; `fresh_objects` stays below it.
    const OBJECT_BYTES: usize = MAPPED_BYTES - Block::BYTES;

    /// Hands out objects no other test has touched, so every count starts at 0 and tests can run
    /// in parallel. Each call starts on its own block of the RC table, so tests never share a
    /// table byte; within a call, consecutive objects do.
    fn fresh_objects(n: usize) -> Vec<ObjectReference> {
        const BLOCK: usize = 64;
        static MAP: Once = Once::new();
        static NEXT: AtomicUsize = AtomicUsize::new(1);
        let start = rc_handler_test_region().start;
        MAP.call_once(|| {
            SideMetadataContext {
                global: vec![
                    RC_TABLE,
                    #[cfg(feature = "lxr_rc_side32")]
                    crate::util::rc::RC_OVERFLOW,
                ],
                local: vec![],
            }
            .try_map_metadata_space(start, MAPPED_BYTES, "rc_handler_test")
            .unwrap();
        });
        let first = NEXT.fetch_add(n.div_ceil(BLOCK), Ordering::Relaxed) * BLOCK;
        assert!((first + n) * MIN_OBJECT_SIZE <= OBJECT_BYTES);
        (first..first + n)
            .map(|i| ObjectReference::from_raw_address(start + i * MIN_OBJECT_SIZE).unwrap())
            .collect()
    }

    fn fresh_object() -> ObjectReference {
        fresh_objects(1)[0]
    }

    /// Records every call, so tests can see exactly when `RcHandler` hands off at `MAX`.
    #[derive(Default)]
    struct Recorder {
        incs: AtomicUsize,
        decs: AtomicUsize,
        counts: AtomicUsize,
        forgotten: std::sync::Mutex<Vec<ObjectReference>>,
        moves: std::sync::Mutex<Vec<(ObjectReference, ObjectReference)>>,
    }

    impl Overflow for Recorder {
        const HAS_STATE: bool = true;

        fn inc(&self, _o: ObjectReference) -> Option<usize> {
            self.incs.fetch_add(1, Ordering::SeqCst);
            Some(MAX)
        }
        fn dec(&self, _o: ObjectReference) -> Option<usize> {
            self.decs.fetch_add(1, Ordering::SeqCst);
            Some(MAX)
        }
        fn count(&self, _o: ObjectReference) -> usize {
            self.counts.fetch_add(1, Ordering::SeqCst);
            MAX
        }
        fn forget(&self, o: ObjectReference) {
            self.forgotten.lock().unwrap().push(o);
        }
        fn moved(&self, old: ObjectReference, new: ObjectReference) {
            self.moves.lock().unwrap().push((old, new));
        }
    }

    impl RcHandler<Recorder> {
        fn calls(&self) -> (usize, usize, usize) {
            let r = &self.overflow;
            (
                r.incs.load(Ordering::SeqCst),
                r.decs.load(Ordering::SeqCst),
                r.counts.load(Ordering::SeqCst),
            )
        }
    }

    impl RcHandler<Recorder> {
        fn forgotten(&self) -> Vec<ObjectReference> {
            self.overflow.forgotten.lock().unwrap().clone()
        }
        fn moves(&self) -> Vec<(ObjectReference, ObjectReference)> {
            self.overflow.moves.lock().unwrap().clone()
        }
    }

    fn set_count<O: Overflow>(rc: &RcHandler<O>, o: ObjectReference, n: usize) {
        for _ in 0..n {
            rc.inc::<MockVM>(o);
        }
    }

    fn recorder() -> RcHandler<Recorder> {
        RcHandler::new(Recorder::default())
    }

    fn dec_counting_deaths<O: Overflow>(rc: &RcHandler<O>, o: ObjectReference) -> (usize, usize) {
        let mut deaths = 0;
        let prev = rc.dec::<MockVM>(o, || deaths += 1);
        (prev, deaths)
    }

    #[test]
    fn counts_below_max_stay_in_the_table() {
        let rc = recorder();
        let o = fresh_object();
        assert!(rc.is_zero::<MockVM>(o));
        for expected in 0..MAX - 1 {
            assert_eq!(rc.inc::<MockVM>(o), expected);
            assert_eq!(rc.count::<MockVM>(o), expected + 1);
            assert!(!rc.is_zero::<MockVM>(o));
        }
        for expected in (2..MAX).rev() {
            assert_eq!(dec_counting_deaths(&rc, o), (expected, 0));
            assert_eq!(rc.count::<MockVM>(o), expected - 1);
        }
        assert_eq!(rc.calls(), (0, 0, 0));
    }

    #[test]
    fn reaching_max_is_done_by_the_table() {
        let rc = recorder();
        let o = fresh_object();
        for _ in 0..MAX {
            rc.inc::<MockVM>(o);
        }
        assert_eq!(rc.calls(), (0, 0, 0));
        assert_eq!(RefCountHelper::<MockVM>::NEW.count(o) as usize, MAX);
    }

    #[test]
    fn inc_at_max_goes_to_overflow() {
        let rc = recorder();
        let o = fresh_object();
        for _ in 0..MAX {
            rc.inc::<MockVM>(o);
        }
        assert_eq!(rc.inc::<MockVM>(o), MAX);
        assert_eq!(rc.calls(), (1, 0, 0));
    }

    #[test]
    fn dec_at_max_goes_to_overflow() {
        let rc = recorder();
        let o = fresh_object();
        for _ in 0..MAX {
            rc.inc::<MockVM>(o);
        }
        assert_eq!(dec_counting_deaths(&rc, o), (MAX, 0));
        assert_eq!(rc.calls(), (0, 1, 0));
        assert_eq!(RefCountHelper::<MockVM>::NEW.count(o) as usize, MAX);
    }

    #[test]
    fn count_at_max_goes_to_overflow() {
        let rc = recorder();
        let o = fresh_object();
        for _ in 0..MAX {
            rc.inc::<MockVM>(o);
        }
        assert_eq!(rc.count::<MockVM>(o), MAX);
        assert_eq!(rc.calls(), (0, 0, 1));
        assert!(!rc.is_zero::<MockVM>(o));
        assert_eq!(rc.calls(), (0, 0, 1));
    }

    #[test]
    fn dec_at_zero_changes_nothing() {
        let rc = recorder();
        let o = fresh_object();
        assert_eq!(dec_counting_deaths(&rc, o), (0, 0));
        assert!(rc.is_zero::<MockVM>(o));
        assert_eq!(rc.calls(), (0, 0, 0));
    }

    #[test]
    fn on_death_runs_once_while_the_count_is_still_one() {
        let rc = recorder();
        let o = fresh_object();
        rc.inc::<MockVM>(o);
        let mut seen = vec![];
        let prev = rc.dec::<MockVM>(o, || seen.push(rc.count::<MockVM>(o)));
        assert_eq!(prev, 1);
        assert_eq!(seen, vec![1]);
        assert!(rc.is_zero::<MockVM>(o));
    }

    /// A neighbour changing the same table byte makes the update retry, with the count still 1.
    #[cfg(not(feature = "lxr_rc_bits_8"))]
    #[test]
    fn on_death_runs_once_when_the_update_retries() {
        let rc = recorder();
        let objs = fresh_objects(2);
        let (o, neighbour) = (objs[0], objs[1]);
        rc.inc::<MockVM>(o);
        let mut deaths = 0;
        let prev = rc.dec::<MockVM>(o, || {
            deaths += 1;
            if deaths == 1 {
                rc.inc::<MockVM>(neighbour);
            }
        });
        assert_eq!((prev, deaths), (1, 1));
        assert!(rc.is_zero::<MockVM>(o));
        assert_eq!(rc.count::<MockVM>(neighbour), 1);
    }

    #[test]
    fn on_death_does_not_run_above_one() {
        let rc = recorder();
        let o = fresh_object();
        for _ in 0..MAX - 1 {
            rc.inc::<MockVM>(o);
        }
        for _ in 0..MAX - 2 {
            assert_eq!(dec_counting_deaths(&rc, o).1, 0);
        }
        assert_eq!(rc.count::<MockVM>(o), 1);
    }

    #[test]
    fn neighbours_sharing_a_table_byte_are_independent() {
        let rc = recorder();
        let objs = fresh_objects(9);
        let mid = objs[4];
        for _ in 0..MAX {
            rc.inc::<MockVM>(mid);
        }
        rc.dec::<MockVM>(mid, || {});
        for &o in objs.iter().filter(|&&o| o != mid) {
            assert!(rc.is_zero::<MockVM>(o));
        }
        rc.inc::<MockVM>(objs[3]);
        rc.inc::<MockVM>(objs[5]);
        assert_eq!(rc.count::<MockVM>(mid), MAX);
        assert_eq!(rc.count::<MockVM>(objs[3]), 1);
        assert_eq!(rc.count::<MockVM>(objs[5]), 1);
    }

    #[test]
    fn sticky_keeps_max_forever() {
        let rc = RcHandler::new(Sticky);
        let o = fresh_object();
        for _ in 0..MAX {
            rc.inc::<MockVM>(o);
        }
        for _ in 0..10 {
            assert_eq!(rc.inc::<MockVM>(o), MAX);
            assert_eq!(dec_counting_deaths(&rc, o), (MAX, 0));
        }
        assert_eq!(rc.count::<MockVM>(o), MAX);
        assert!(!rc.is_zero::<MockVM>(o));
    }

    #[test]
    fn concurrent_incs_hand_off_exactly_at_max() {
        const THREADS: usize = 4;
        const INCS_PER_THREAD: usize = MAX;
        let rc = recorder();
        let objs = fresh_objects(1024);
        std::thread::scope(|s| {
            for _ in 0..THREADS {
                s.spawn(|| {
                    for _ in 0..INCS_PER_THREAD {
                        for &o in &objs {
                            rc.inc::<MockVM>(o);
                        }
                    }
                });
            }
        });
        let total = THREADS * INCS_PER_THREAD;
        assert_eq!(rc.calls().0, objs.len() * (total - MAX));
        for &o in &objs {
            assert_eq!(RefCountHelper::<MockVM>::NEW.count(o) as usize, MAX);
        }
    }

    #[test]
    fn concurrent_decs_kill_each_object_once() {
        const THREADS: usize = MAX - 1;
        let rc = recorder();
        let objs = fresh_objects(1024);
        for &o in &objs {
            for _ in 0..THREADS {
                rc.inc::<MockVM>(o);
            }
        }
        let deaths = AtomicUsize::new(0);
        std::thread::scope(|s| {
            for _ in 0..THREADS {
                s.spawn(|| {
                    for &o in &objs {
                        rc.dec::<MockVM>(o, || {
                            deaths.fetch_add(1, Ordering::SeqCst);
                        });
                    }
                });
            }
        });
        assert_eq!(deaths.load(Ordering::SeqCst), objs.len());
        assert!(objs.iter().all(|&o| rc.is_zero::<MockVM>(o)));
        assert_eq!(rc.calls(), (0, 0, 0));
    }

    #[test]
    fn clear_forgets_only_objects_at_max() {
        let rc = recorder();
        let objs = fresh_objects(3);
        set_count(&rc, objs[1], MAX - 1);
        set_count(&rc, objs[2], MAX);
        for &o in &objs {
            rc.clear::<MockVM>(o);
            assert!(rc.is_zero::<MockVM>(o));
        }
        assert_eq!(rc.forgotten(), vec![objs[2]]);
        assert_eq!(rc.calls(), (0, 0, 0));
    }

    #[test]
    fn clear_block_forgets_every_object_at_max_and_zeroes_the_rest() {
        let rc = recorder();
        fresh_objects(0);
        let block = Block::from_aligned_address(rc_handler_test_region().start + OBJECT_BYTES);
        let at = |i: usize| (block.start() + i * MIN_OBJECT_SIZE).to_object_reference::<MockVM>();
        let last = Block::BYTES / MIN_OBJECT_SIZE - 1;
        let stuck = [at(0), at(5), at(last)];
        for &o in &stuck {
            set_count(&rc, o, MAX);
        }
        set_count(&rc, at(1), 1);
        set_count(&rc, at(last - 1), MAX - 1);
        rc.clear_block::<MockVM>(block);
        let mut forgotten = rc.forgotten();
        forgotten.sort();
        assert_eq!(forgotten, stuck.to_vec());
        for i in 0..=last {
            assert!(rc.is_zero::<MockVM>(at(i)));
        }
    }

    #[test]
    fn copy_keeps_the_count_and_moves_only_at_max() {
        let rc = recorder();
        let objs = fresh_objects(MAX * 2 + 2);
        for n in 0..=MAX {
            let (old, new) = (objs[2 * n], objs[2 * n + 1]);
            set_count(&rc, old, n);
            rc.copy::<MockVM>(old, new);
            assert_eq!(RefCountHelper::<MockVM>::NEW.count(new) as usize, n);
        }
        assert_eq!(rc.moves(), vec![(objs[2 * MAX], objs[2 * MAX + 1])]);
    }

    #[test]
    fn sticky_has_no_state() {
        let rc = RcHandler::new(Sticky);
        let objs = fresh_objects(3);
        set_count(&rc, objs[0], MAX);
        rc.copy::<MockVM>(objs[0], objs[1]);
        assert_eq!(rc.count::<MockVM>(objs[1]), MAX);
        rc.clear::<MockVM>(objs[0]);
        rc.clear::<MockVM>(objs[1]);
        assert!(rc.is_zero::<MockVM>(objs[0]) && rc.is_zero::<MockVM>(objs[1]));
    }

    fn hash() -> RcHandler<HashOverflow> {
        RcHandler::new(HashOverflow::new())
    }

    fn field_of(o: ObjectReference) -> usize {
        RefCountHelper::<MockVM>::NEW.count(o) as usize
    }

    #[test]
    fn hash_counts_past_max_and_back_to_zero() {
        const TOP: usize = MAX + 7;
        let rc = hash();
        let o = fresh_object();
        for expected in 0..TOP {
            assert_eq!(rc.inc::<MockVM>(o), expected);
            assert_eq!(rc.count::<MockVM>(o), expected + 1);
        }
        assert_eq!(field_of(o), MAX);
        for expected in (1..=TOP).rev() {
            let (prev, deaths) = dec_counting_deaths(&rc, o);
            assert_eq!(prev, expected);
            assert_eq!(deaths, (expected == 1) as usize);
            assert_eq!(rc.count::<MockVM>(o), expected - 1);
        }
        assert!(rc.is_zero::<MockVM>(o));
        assert_eq!(rc.overflow_entries(), 0);
    }

    #[test]
    fn hash_has_an_entry_exactly_while_the_count_is_above_max() {
        let rc = hash();
        let o = fresh_object();
        set_count(&rc, o, MAX);
        assert_eq!((field_of(o), rc.overflow_entries()), (MAX, 0));
        rc.inc::<MockVM>(o);
        assert_eq!((field_of(o), rc.overflow_entries()), (MAX, 1));
        rc.inc::<MockVM>(o);
        rc.dec::<MockVM>(o, || {});
        assert_eq!((field_of(o), rc.overflow_entries()), (MAX, 1));
        rc.dec::<MockVM>(o, || {});
        assert_eq!((field_of(o), rc.overflow_entries()), (MAX, 0));
        rc.dec::<MockVM>(o, || {});
        assert_eq!((field_of(o), rc.overflow_entries()), (MAX - 1, 0));
    }

    /// What a caller sees when another thread moved the field off `MAX` between its fast path and
    /// the method taking the write lock.
    #[test]
    fn hash_refuses_when_the_field_is_not_max() {
        let rc = hash();
        let o = fresh_object();
        set_count(&rc, o, MAX - 1);
        assert_eq!(rc.overflow.inc(o), None);
        assert_eq!(rc.overflow.dec(o), None);
        assert_eq!((field_of(o), rc.overflow_entries()), (MAX - 1, 0));
    }

    #[test]
    fn hash_neighbours_survive_the_field_leaving_max() {
        let rc = hash();
        let objs = fresh_objects(3);
        set_count(&rc, objs[0], 1);
        set_count(&rc, objs[1], MAX + 2);
        set_count(&rc, objs[2], MAX - 1);
        for _ in 0..3 {
            rc.dec::<MockVM>(objs[1], || {});
        }
        assert_eq!(rc.count::<MockVM>(objs[1]), MAX - 1);
        assert_eq!(rc.count::<MockVM>(objs[0]), 1);
        assert_eq!(rc.count::<MockVM>(objs[2]), MAX - 1);
    }

    #[test]
    fn hash_clear_forgets_the_entry() {
        let rc = hash();
        let o = fresh_object();
        set_count(&rc, o, MAX + 4);
        rc.clear::<MockVM>(o);
        assert!(rc.is_zero::<MockVM>(o));
        assert_eq!(rc.overflow_entries(), 0);
        set_count(&rc, o, MAX + 1);
        assert_eq!(rc.count::<MockVM>(o), MAX + 1);
    }

    #[test]
    fn hash_copy_moves_the_entry() {
        let rc = hash();
        let objs = fresh_objects(2);
        let (old, new) = (objs[0], objs[1]);
        set_count(&rc, old, MAX + 5);
        rc.copy::<MockVM>(old, new);
        assert_eq!(rc.count::<MockVM>(new), MAX + 5);
        assert_eq!(rc.overflow_entries(), 1);
        rc.clear::<MockVM>(old);
        assert_eq!(rc.count::<MockVM>(new), MAX + 5);
    }

    #[test]
    fn hash_copy_of_a_count_of_exactly_max_leaves_no_entry() {
        let rc = hash();
        let objs = fresh_objects(2);
        let (old, new) = (objs[0], objs[1]);
        set_count(&rc, new, MAX + 2);
        set_count(&rc, old, MAX);
        rc.copy::<MockVM>(old, new);
        assert_eq!(rc.count::<MockVM>(new), MAX);
        assert_eq!(rc.overflow_entries(), 0);
    }

    /// Threads push counts across both boundaries (`MAX - 1`/`MAX` in the field, `MAX`/`MAX + 1`
    /// in the map) at the same time; neighbours share table bytes, so field updates also contend.
    #[test]
    fn hash_concurrent_counts_stay_exact() {
        const THREADS: usize = 8;
        const ROUNDS: usize = 200;
        let rc = hash();
        let objs = fresh_objects(64);
        for &o in &objs {
            set_count(&rc, o, MAX - 1);
        }
        std::thread::scope(|s| {
            for t in 0..THREADS {
                let (rc, objs) = (&rc, &objs);
                s.spawn(move || {
                    for r in 0..ROUNDS {
                        for (i, &o) in objs.iter().enumerate() {
                            let n = 1 + (i + r + t) % 3;
                            for _ in 0..n {
                                rc.inc::<MockVM>(o);
                            }
                            for _ in 0..n {
                                rc.dec::<MockVM>(o, || panic!("died"));
                            }
                        }
                    }
                });
            }
        });
        for &o in &objs {
            assert_eq!(rc.count::<MockVM>(o), MAX - 1);
        }
        assert_eq!(rc.overflow_entries(), 0);
    }

    #[test]
    fn hash_concurrent_decs_kill_each_object_once() {
        const THREADS: usize = 8;
        const PER_THREAD: usize = 5;
        let rc = hash();
        let objs = fresh_objects(256);
        let deaths = AtomicUsize::new(0);
        std::thread::scope(|s| {
            for _ in 0..THREADS {
                s.spawn(|| {
                    for _ in 0..PER_THREAD {
                        for &o in &objs {
                            rc.inc::<MockVM>(o);
                        }
                    }
                });
            }
        });
        for &o in &objs {
            assert_eq!(rc.count::<MockVM>(o), THREADS * PER_THREAD);
        }
        std::thread::scope(|s| {
            for _ in 0..THREADS {
                s.spawn(|| {
                    for _ in 0..PER_THREAD {
                        for &o in &objs {
                            rc.dec::<MockVM>(o, || {
                                deaths.fetch_add(1, Ordering::SeqCst);
                            });
                        }
                    }
                });
            }
        });
        assert_eq!(deaths.load(Ordering::SeqCst), objs.len());
        assert!(objs.iter().all(|&o| rc.is_zero::<MockVM>(o)));
        assert_eq!(rc.overflow_entries(), 0);
    }

    #[cfg(feature = "lxr_rc_side32")]
    mod side32 {
        use super::*;
        use crate::plan::lxr::overflow::Side32;
        use crate::util::rc::RC_OVERFLOW;

        fn side32() -> RcHandler<Side32> {
            RcHandler::new(Side32)
        }

        fn slot_of(o: ObjectReference) -> u32 {
            RC_OVERFLOW.load_atomic(o.to_raw_address(), Ordering::SeqCst)
        }

        /// Objects 16 bytes apart, like the smallest Java objects, so each has its own slot.
        fn fresh_objects16(n: usize) -> Vec<ObjectReference> {
            fresh_objects(2 * n).into_iter().step_by(2).collect()
        }

        fn fresh_object16() -> ObjectReference {
            fresh_objects16(1)[0]
        }

        #[test]
        fn side32_counts_past_max_and_back_to_zero() {
            const TOP: usize = MAX + 7;
            let rc = side32();
            let o = fresh_object16();
            for expected in 0..TOP {
                assert_eq!(rc.inc::<MockVM>(o), expected);
                assert_eq!(rc.count::<MockVM>(o), expected + 1);
            }
            assert_eq!(field_of(o), MAX);
            for expected in (1..=TOP).rev() {
                let (prev, deaths) = dec_counting_deaths(&rc, o);
                assert_eq!(prev, expected);
                assert_eq!(deaths, (expected == 1) as usize);
                assert_eq!(rc.count::<MockVM>(o), expected - 1);
            }
            assert!(rc.is_zero::<MockVM>(o));
            assert_eq!(slot_of(o), 0);
        }

        #[test]
        fn side32_slot_holds_the_excess_only_while_the_count_is_above_max() {
            let rc = side32();
            let o = fresh_object16();
            set_count(&rc, o, MAX);
            assert_eq!((field_of(o), slot_of(o)), (MAX, 0));
            rc.inc::<MockVM>(o);
            assert_eq!((field_of(o), slot_of(o)), (MAX, 1));
            rc.inc::<MockVM>(o);
            assert_eq!((field_of(o), slot_of(o)), (MAX, 2));
            rc.dec::<MockVM>(o, || {});
            rc.dec::<MockVM>(o, || {});
            assert_eq!((field_of(o), slot_of(o)), (MAX, 0));
            rc.dec::<MockVM>(o, || {});
            assert_eq!((field_of(o), slot_of(o)), (MAX - 1, 0));
        }

        /// What a decrement sees when another decrement moved the field off `MAX` first.
        #[test]
        fn side32_dec_refuses_when_the_field_is_not_max() {
            let rc = side32();
            let o = fresh_object16();
            set_count(&rc, o, MAX - 1);
            assert_eq!(rc.overflow.dec(o), None);
            assert_eq!((field_of(o), slot_of(o)), (MAX - 1, 0));
        }

        #[test]
        fn side32_neighbours_have_their_own_slots() {
            let rc = side32();
            let objs = fresh_objects16(3);
            set_count(&rc, objs[0], MAX + 1);
            set_count(&rc, objs[1], MAX + 2);
            set_count(&rc, objs[2], MAX - 1);
            for _ in 0..3 {
                rc.dec::<MockVM>(objs[1], || {});
            }
            assert_eq!(rc.count::<MockVM>(objs[0]), MAX + 1);
            assert_eq!(rc.count::<MockVM>(objs[1]), MAX - 1);
            assert_eq!(rc.count::<MockVM>(objs[2]), MAX - 1);
            assert_eq!(objs.iter().map(|&o| slot_of(o)).collect::<Vec<_>>(), [1, 0, 0]);
        }

        #[test]
        fn side32_clear_zeroes_the_slot() {
            let rc = side32();
            let o = fresh_object16();
            set_count(&rc, o, MAX + 4);
            rc.clear::<MockVM>(o);
            assert!(rc.is_zero::<MockVM>(o));
            assert_eq!(slot_of(o), 0);
            set_count(&rc, o, MAX + 1);
            assert_eq!(rc.count::<MockVM>(o), MAX + 1);
        }

        #[test]
        fn side32_copy_moves_the_excess() {
            let rc = side32();
            let objs = fresh_objects16(2);
            let (old, new) = (objs[0], objs[1]);
            set_count(&rc, old, MAX + 5);
            rc.copy::<MockVM>(old, new);
            assert_eq!(rc.count::<MockVM>(new), MAX + 5);
            assert_eq!((slot_of(old), slot_of(new)), (0, 5));
            rc.clear::<MockVM>(old);
            assert_eq!(rc.count::<MockVM>(new), MAX + 5);
        }

        #[test]
        fn side32_copy_of_a_count_of_exactly_max_leaves_a_zero_slot() {
            let rc = side32();
            let objs = fresh_objects16(2);
            let (old, new) = (objs[0], objs[1]);
            set_count(&rc, new, MAX + 2);
            set_count(&rc, old, MAX);
            rc.copy::<MockVM>(old, new);
            assert_eq!(rc.count::<MockVM>(new), MAX);
            assert_eq!(slot_of(new), 0);
        }

        /// Increments and decrements run in separate phases, as in LXR: all threads increment
        /// across both boundaries, then all decrement back down; neighbours share field bytes.
        #[test]
        fn side32_concurrent_phases_keep_counts_exact() {
            const THREADS: usize = 8;
            const ROUNDS: usize = 50;
            let rc = side32();
            let objs = fresh_objects16(64);
            for &o in &objs {
                set_count(&rc, o, MAX - 1);
            }
            let per_object = |i: usize, t: usize| ROUNDS * (1 + (i + t) % 3);
            std::thread::scope(|s| {
                for t in 0..THREADS {
                    let (rc, objs) = (&rc, &objs);
                    s.spawn(move || {
                        for (i, &o) in objs.iter().enumerate() {
                            for _ in 0..per_object(i, t) {
                                rc.inc::<MockVM>(o);
                            }
                        }
                    });
                }
            });
            for (i, &o) in objs.iter().enumerate() {
                let added: usize = (0..THREADS).map(|t| per_object(i, t)).sum();
                assert_eq!(rc.count::<MockVM>(o), MAX - 1 + added);
            }
            std::thread::scope(|s| {
                for t in 0..THREADS {
                    let (rc, objs) = (&rc, &objs);
                    s.spawn(move || {
                        for (i, &o) in objs.iter().enumerate() {
                            for _ in 0..per_object(i, t) {
                                rc.dec::<MockVM>(o, || panic!("died"));
                            }
                        }
                    });
                }
            });
            for &o in &objs {
                assert_eq!((rc.count::<MockVM>(o), slot_of(o)), (MAX - 1, 0));
            }
        }

        #[test]
        fn side32_concurrent_decs_kill_each_object_once() {
            const THREADS: usize = 8;
            const PER_THREAD: usize = 5;
            let rc = side32();
            let objs = fresh_objects16(256);
            let deaths = AtomicUsize::new(0);
            std::thread::scope(|s| {
                for _ in 0..THREADS {
                    s.spawn(|| {
                        for _ in 0..PER_THREAD {
                            for &o in &objs {
                                rc.inc::<MockVM>(o);
                            }
                        }
                    });
                }
            });
            for &o in &objs {
                assert_eq!(rc.count::<MockVM>(o), THREADS * PER_THREAD);
            }
            std::thread::scope(|s| {
                for _ in 0..THREADS {
                    s.spawn(|| {
                        for _ in 0..PER_THREAD {
                            for &o in &objs {
                                rc.dec::<MockVM>(o, || {
                                    deaths.fetch_add(1, Ordering::SeqCst);
                                });
                            }
                        }
                    });
                }
            });
            assert_eq!(deaths.load(Ordering::SeqCst), objs.len());
            assert!(objs.iter().all(|&o| rc.is_zero::<MockVM>(o) && slot_of(o) == 0));
        }
    }
}
