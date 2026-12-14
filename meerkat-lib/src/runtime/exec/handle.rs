//! The one way suspended work reaches the `Manager` (#213).

use crate::runtime::Manager;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use tokio::sync::Notify;

/// A task's access to the node's shared `Manager`. Its only access is `with`,
/// whose closure is synchronous and cannot return a borrow of its argument, so
/// no execution can hold the `Manager` across an `.await`. Each task gets its
/// own handle from `fork`; it is not `Clone`, and `with` takes `&mut self`, so
/// a closure cannot reach the `Manager` through its own handle again.
///
/// Its operations are not safe to cancel midway (`Runtime::fork`): a
/// transaction dropped while it waits keeps its locks, with nothing left to
/// release them. Drive each to completion, or spawn it and drop only its
/// result; explicit cancellation is #344.
pub struct ManagerHandle {
    shared: Rc<Shared>,
    /// Whether `with` tells the runtime loop the `Manager` changed: true for
    /// a forked handle, false for the loop's own
    signals: bool,
}

struct Shared {
    manager: RefCell<Manager>,
    changed: Notify,
    /// A panic unwound out of `with`, perhaps leaving the `Manager`
    /// half-mutated: nothing may reach it again
    poisoned: Cell<bool>,
}

impl ManagerHandle {
    /// A handle on its own, for a node no runtime serves. Nothing then
    /// routes replies or keeps deadlines: an operation that awaits a peer,
    /// or a code update's first values, may wait indefinitely. A `Runtime`
    /// makes its own, for its loop and for `Runtime::fork`
    pub fn new(manager: Manager) -> Self {
        Self {
            shared: Rc::new(Shared {
                manager: RefCell::new(manager),
                changed: Notify::new(),
                poisoned: Cell::new(false),
            }),
            signals: false,
        }
    }

    /// Run `f` on the `Manager`. A panic inside `f` may leave the `Manager`
    /// half-mutated, so it is fatal to the node: every later `with`, through
    /// any handle, panics too, rather than reach that state. Through a
    /// forked handle, it wakes the runtime loop, which then looks at what `f`
    /// may have changed: locks released, deadlines added, values watched
    pub fn with<R>(&mut self, f: impl FnOnce(&mut Manager) -> R) -> R {
        assert!(
            !self.shared.poisoned.get(),
            "the Manager was left half-mutated by a panic"
        );
        let unwinding = Poison(&self.shared.poisoned);
        let result = f(&mut self.shared.manager.borrow_mut());
        std::mem::forget(unwinding);
        if self.signals {
            self.shared.changed.notify_one();
        }
        result
    }

    /// A handle for a task of its own
    pub fn fork(&self) -> Self {
        Self {
            shared: Rc::clone(&self.shared),
            signals: true,
        }
    }

    /// Tell the runtime loop the `Manager` may have changed, as a forked
    /// handle's `with` does
    pub(crate) fn signal(&self) {
        self.shared.changed.notify_one();
    }

    /// Wait until a forked handle has run `with` since the last wait. Safe
    /// to drop: a signal it has not taken stays for the next wait
    pub(crate) async fn changed(&self) {
        self.shared.changed.notified().await
    }
}

/// Poisons the `Manager` if dropped while a panic unwinds out of `with`
struct Poison<'a>(&'a Cell<bool>);

impl Drop for Poison<'_> {
    fn drop(&mut self) {
        self.0.set(true);
    }
}
