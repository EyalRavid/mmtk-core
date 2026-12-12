use crate::util::rc::{RefCountHelper, MAX_REF_COUNT};
use crate::util::ObjectReference;
use crate::vm::VMBinding;

/// A stuck-count method: called only when the RC field is at `MAX_REF_COUNT`. Counts are true
/// counts; `inc`/`dec` return the previous one, and `dec` decides whether the field leaves `MAX`.
pub(crate) trait Overflow: Sync + Send {
    fn inc(&self, o: ObjectReference) -> usize;
    fn dec(&self, o: ObjectReference) -> usize;
    fn count(&self, o: ObjectReference) -> usize;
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
        match RefCountHelper::<VM>::NEW.inc(o) {
            Ok(prev) => prev as usize,
            Err(_) => self.overflow.inc(o),
        }
    }

    /// Returns the previous count. `on_death` runs when the count is 1, before the field becomes 0:
    /// the object's memory must not look free while it is still being processed.
    pub(crate) fn dec<VM: VMBinding>(&self, o: ObjectReference, mut on_death: impl FnMut()) -> usize {
        let mut dead = false;
        let result = RefCountHelper::<VM>::NEW.fetch_update(o, |c| {
            if c == 1 && !dead {
                dead = true;
                on_death();
            }
            debug_assert!(c <= MAX_REF_COUNT);
            (c != 0 && c != MAX_REF_COUNT).then(|| c - 1)
        });
        match result {
            Ok(prev) => prev as usize,
            Err(0) => 0,
            Err(_) => self.overflow.dec(o),
        }
    }

    pub(crate) fn count<VM: VMBinding>(&self, o: ObjectReference) -> usize {
        match RefCountHelper::<VM>::NEW.count(o) {
            MAX_REF_COUNT => self.overflow.count(o),
            x => x as usize,
        }
    }

    pub(crate) fn is_zero<VM: VMBinding>(&self, o: ObjectReference) -> bool {
        RefCountHelper::<VM>::NEW.is_dead(o)
    }
}

#[cfg(all(test, feature = "mock_test"))]
mod tests {
    use super::*;
    use crate::plan::lxr::overflow::Sticky;
    use crate::util::constants::{BYTES_IN_PAGE, MIN_OBJECT_SIZE};
    use crate::util::metadata::side_metadata::SideMetadataContext;
    use crate::util::rc::RC_TABLE;
    use crate::util::test_util::mock_vm::MockVM;
    use crate::util::test_util::rc_handler_test_region;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Once;

    const MAX: usize = MAX_REF_COUNT as usize;
    const MAPPED_BYTES: usize = 64 * BYTES_IN_PAGE;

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
                global: vec![RC_TABLE],
                local: vec![],
            }
            .try_map_metadata_space(start, MAPPED_BYTES, "rc_handler_test")
            .unwrap();
        });
        let first = NEXT.fetch_add(n.div_ceil(BLOCK), Ordering::Relaxed) * BLOCK;
        assert!((first + n) * MIN_OBJECT_SIZE <= MAPPED_BYTES);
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
    }

    impl Overflow for Recorder {
        fn inc(&self, _o: ObjectReference) -> usize {
            self.incs.fetch_add(1, Ordering::SeqCst);
            MAX
        }
        fn dec(&self, _o: ObjectReference) -> usize {
            self.decs.fetch_add(1, Ordering::SeqCst);
            MAX
        }
        fn count(&self, _o: ObjectReference) -> usize {
            self.counts.fetch_add(1, Ordering::SeqCst);
            MAX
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
}
