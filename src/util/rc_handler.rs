use atomic::Ordering;

use crate::util::rc::{MAX_REF_COUNT, RC_TABLE};
use crate::util::ObjectReference;

/// A stuck-count method: called only when the RC field is at `MAX_REF_COUNT`. Counts are true
/// counts; `inc`/`dec` return the previous one, and `dec` decides whether the field leaves `MAX`.
pub(crate) trait Overflow: Sync + Send {
    fn inc(&self, o: ObjectReference) -> usize;
    fn dec(&self, o: ObjectReference) -> usize;
    fn count(&self, o: ObjectReference) -> usize;
}

/// Owns every object's reference count. Counts that fit in the RC field are handled here, the same
/// way for every method; the rest goes to `O`. Selected at compile time; never use as `dyn`.
pub(crate) struct RcHandler<O: Overflow> {
    overflow: O,
}

impl<O: Overflow> RcHandler<O> {
    pub(crate) const fn new(overflow: O) -> Self {
        Self { overflow }
    }

    /// Returns the previous count.
    pub(crate) fn inc(&self, o: ObjectReference) -> usize {
        match Self::update_field(o, |x| (x != MAX_REF_COUNT).then(|| x + 1)) {
            Ok(prev) => prev as usize,
            Err(_) => self.overflow.inc(o),
        }
    }

    /// Returns the previous count.
    pub(crate) fn dec(&self, o: ObjectReference) -> usize {
        match Self::update_field(o, |x| (x != 0 && x != MAX_REF_COUNT).then(|| x - 1)) {
            Ok(prev) => prev as usize,
            Err(0) => 0,
            Err(_) => self.overflow.dec(o),
        }
    }

    pub(crate) fn count(&self, o: ObjectReference) -> usize {
        match Self::field(o) {
            MAX_REF_COUNT => self.overflow.count(o),
            x => x as usize,
        }
    }

    pub(crate) fn is_zero(&self, o: ObjectReference) -> bool {
        Self::field(o) == 0
    }

    fn field(o: ObjectReference) -> u8 {
        RC_TABLE.load_atomic(o.to_raw_address(), Ordering::Relaxed)
    }

    fn update_field(o: ObjectReference, f: impl FnMut(u8) -> Option<u8>) -> Result<u8, u8> {
        RC_TABLE.fetch_update_atomic(o.to_raw_address(), Ordering::Relaxed, Ordering::Relaxed, f)
    }
}
