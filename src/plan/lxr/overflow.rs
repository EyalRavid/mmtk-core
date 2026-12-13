// Each build selects one method; the others are unused.
#![allow(dead_code)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::LazyLock;

use dashmap::mapref::entry::Entry;
use dashmap::DashMap;

use crate::util::rc::{MAX_REF_COUNT, RC_TABLE};
use crate::util::rc_handler::{Overflow, RcHandler};
use crate::util::ObjectReference;

#[cfg(all(feature = "lxr_rc_hash", feature = "lxr_rc_side32"))]
compile_error!("choose one stuck-count method: lxr_rc_hash or lxr_rc_side32");

#[cfg(not(any(feature = "lxr_rc_hash", feature = "lxr_rc_side32")))]
pub(crate) type ActiveRc = RcHandler<Sticky>;
#[cfg(not(any(feature = "lxr_rc_hash", feature = "lxr_rc_side32")))]
pub(crate) static RC: ActiveRc = RcHandler::new(Sticky);

#[cfg(feature = "lxr_rc_hash")]
pub(crate) type ActiveRc = RcHandler<HashOverflow>;
#[cfg(feature = "lxr_rc_hash")]
pub(crate) static RC: ActiveRc = RcHandler::new(HashOverflow::new());

#[cfg(feature = "lxr_rc_side32")]
pub(crate) type ActiveRc = RcHandler<Side32>;
#[cfg(feature = "lxr_rc_side32")]
pub(crate) static RC: ActiveRc = RcHandler::new(Side32);

const MAX: usize = MAX_REF_COUNT as usize;

/// LXR's original behaviour: a count that reaches `MAX_REF_COUNT` sticks there. Only the trace can
/// reclaim the object.
pub(crate) struct Sticky;

impl Overflow for Sticky {
    const HAS_STATE: bool = false;

    fn inc(&self, _o: ObjectReference) -> Option<usize> {
        Some(MAX)
    }

    fn dec(&self, _o: ObjectReference) -> Option<usize> {
        Some(MAX)
    }

    fn count(&self, _o: ObjectReference) -> usize {
        MAX
    }

    fn forget(&self, _o: ObjectReference) {}

    fn moved(&self, _old: ObjectReference, _new: ObjectReference) {}
}

/// Objects whose count does not fit in the field are kept in a hash map with their whole count;
/// their field stays at `MAX`. An object has an entry exactly while its count is above `MAX`.
///
/// Entries are inserted and removed, and the field leaves `MAX`, only under the shard's write lock.
/// So a thread holding the read lock that finds an entry knows the entry stays and the field is
/// `MAX`, and changes the count with an atomic operation. Only steps that cross a boundary
/// (`MAX` → `MAX + 1`, `MAX + 1` → `MAX`, `MAX` → `MAX - 1`) take the write lock.
pub(crate) struct HashOverflow {
    map: LazyLock<Table>,
}

type Table = DashMap<usize, AtomicUsize>;

fn field(o: ObjectReference) -> u8 {
    RC_TABLE.load_atomic(o.to_raw_address(), Ordering::SeqCst)
}

fn key(o: ObjectReference) -> usize {
    o.to_raw_address().as_usize()
}

impl HashOverflow {
    pub(crate) const fn new() -> Self {
        Self {
            map: LazyLock::new(Table::default),
        }
    }
}

impl Overflow for HashOverflow {
    const HAS_STATE: bool = true;

    fn inc(&self, o: ObjectReference) -> Option<usize> {
        let k = key(o);
        if let Some(count) = self.map.get(&k) {
            return Some(count.fetch_add(1, Ordering::SeqCst));
        }
        let entry = self.map.entry(k);
        if field(o) != MAX_REF_COUNT {
            return None;
        }
        match entry {
            Entry::Occupied(e) => Some(e.get().fetch_add(1, Ordering::SeqCst)),
            Entry::Vacant(e) => {
                e.insert(AtomicUsize::new(MAX + 1));
                Some(MAX)
            }
        }
    }

    fn dec(&self, o: ObjectReference) -> Option<usize> {
        let k = key(o);
        if let Some(count) = self.map.get(&k) {
            let staying_above_max =
                count.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |c| {
                    (c > MAX + 1).then(|| c - 1)
                });
            if let Ok(prev) = staying_above_max {
                return Some(prev);
            }
        }
        let entry = self.map.entry(k);
        if field(o) != MAX_REF_COUNT {
            return None;
        }
        match entry {
            Entry::Occupied(e) => {
                let prev = e.get().load(Ordering::SeqCst);
                if prev == MAX + 1 {
                    e.remove();
                } else {
                    e.get().store(prev - 1, Ordering::SeqCst);
                }
                Some(prev)
            }
            Entry::Vacant(_held) => {
                let left = RC_TABLE.fetch_update_atomic::<u8, _>(
                    o.to_raw_address(),
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                    |c| (c == MAX_REF_COUNT).then_some(MAX_REF_COUNT - 1),
                );
                debug_assert!(left.is_ok(), "the field left MAX without the write lock");
                Some(MAX)
            }
        }
    }

    fn count(&self, o: ObjectReference) -> usize {
        match self.map.get(&key(o)) {
            Some(count) => count.load(Ordering::SeqCst),
            None => field(o) as usize,
        }
    }

    fn forget(&self, o: ObjectReference) {
        self.map.remove(&key(o));
    }

    fn entries(&self) -> usize {
        self.map.len()
    }

    fn moved(&self, old: ObjectReference, new: ObjectReference) {
        match self.map.remove(&key(old)) {
            Some((_, count)) => {
                self.map.insert(key(new), count);
            }
            None => {
                self.map.remove(&key(new));
            }
        }
    }
}

/// Each object has a 32-bit slot in the `RC_OVERFLOW` side table holding `count - MAX` while its
/// field is `MAX`, and 0 otherwise. Pages of the table get physical memory only when first written,
/// so only regions with overflowed objects cost memory; `forget` and `moved` therefore write only
/// slots that are not already 0.
///
/// No lock: increments and decrements never run at the same time (STUCK_RC_RESEARCH.md §13). With
/// only increments running the field cannot leave `MAX`; with only decrements running nothing can
/// raise a slot from 0.
#[cfg(feature = "lxr_rc_side32")]
pub(crate) struct Side32;

#[cfg(feature = "lxr_rc_side32")]
mod side32 {
    use super::*;
    use crate::util::rc::RC_OVERFLOW;

    fn slot(o: ObjectReference) -> u32 {
        RC_OVERFLOW.load_atomic(o.to_raw_address(), Ordering::SeqCst)
    }

    fn set_slot(o: ObjectReference, excess: u32) {
        RC_OVERFLOW.store_atomic(o.to_raw_address(), excess, Ordering::SeqCst)
    }

    impl Overflow for Side32 {
        const HAS_STATE: bool = true;

        fn inc(&self, o: ObjectReference) -> Option<usize> {
            let prev: u32 = RC_OVERFLOW.fetch_add_atomic(o.to_raw_address(), 1, Ordering::SeqCst);
            debug_assert_ne!(prev, u32::MAX, "overflow slot wrapped");
            Some(MAX + prev as usize)
        }

        fn dec(&self, o: ObjectReference) -> Option<usize> {
            let above_max = RC_OVERFLOW.fetch_update_atomic::<u32, _>(
                o.to_raw_address(),
                Ordering::SeqCst,
                Ordering::SeqCst,
                |excess| excess.checked_sub(1),
            );
            if let Ok(prev) = above_max {
                return Some(MAX + prev as usize);
            }
            RC_TABLE
                .fetch_update_atomic::<u8, _>(
                    o.to_raw_address(),
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                    |c| (c == MAX_REF_COUNT).then_some(MAX_REF_COUNT - 1),
                )
                .ok()
                .map(|_| MAX)
        }

        fn count(&self, o: ObjectReference) -> usize {
            MAX + slot(o) as usize
        }

        fn forget(&self, o: ObjectReference) {
            if slot(o) != 0 {
                set_slot(o, 0);
            }
        }

        fn moved(&self, old: ObjectReference, new: ObjectReference) {
            let excess = slot(old);
            if excess != 0 {
                set_slot(old, 0);
            }
            if excess != slot(new) {
                set_slot(new, excess);
            }
        }
    }
}
