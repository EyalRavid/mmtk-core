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
