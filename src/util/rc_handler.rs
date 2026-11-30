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

    /// Returns the previous count.
    pub(crate) fn dec<VM: VMBinding>(&self, o: ObjectReference) -> usize {
        match RefCountHelper::<VM>::NEW.dec(o) {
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
