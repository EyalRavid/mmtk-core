use crate::util::rc::MAX_REF_COUNT;
use crate::util::rc_handler::{Overflow, RcHandler};
use crate::util::ObjectReference;

pub(crate) type ActiveRc = RcHandler<Sticky>;

pub(crate) static RC: ActiveRc = RcHandler::new(Sticky);

/// LXR's original behaviour: a count that reaches `MAX_REF_COUNT` sticks there. Only the trace can
/// reclaim the object.
pub(crate) struct Sticky;

impl Overflow for Sticky {
    const HAS_STATE: bool = false;

    fn inc(&self, _o: ObjectReference) -> usize {
        MAX_REF_COUNT as usize
    }

    fn dec(&self, _o: ObjectReference) -> usize {
        MAX_REF_COUNT as usize
    }

    fn count(&self, _o: ObjectReference) -> usize {
        MAX_REF_COUNT as usize
    }

    fn forget(&self, _o: ObjectReference) {}

    fn moved(&self, _old: ObjectReference, _new: ObjectReference) {}
}
