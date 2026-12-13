//! The one way suspended work reaches the `Manager` (#213).

use crate::runtime::Manager;
use std::cell::RefCell;
use std::rc::Rc;
use tokio::sync::Notify;

/// A task's access to the node's shared `Manager`. Its only access is `with`,
/// whose closure is synchronous and cannot return a borrow of its argument, so
/// no execution can hold the `Manager` across an `.await`. Each task gets its
/// own handle from `fork`; it is not `Clone`, and `with` takes `&mut self`, so
/// a closure cannot reach the `Manager` through its own handle again.
pub struct ManagerHandle {
    shared: Rc<Shared>,
    /// Whether `with` tells the runtime loop the `Manager` changed: true for
    /// a forked handle, false for the loop's own
    signals: bool,
}

struct Shared {
    manager: RefCell<Manager>,
    changed: Notify,
}

impl ManagerHandle {
    pub fn new(manager: Manager) -> Self {
        Self {
            shared: Rc::new(Shared {
                manager: RefCell::new(manager),
                changed: Notify::new(),
            }),
            signals: false,
        }
    }

    /// Run `f` on the `Manager`. A panic inside `f` may leave the `Manager`
    /// half-mutated, so it is fatal to the node: nothing catches it and
    /// continues serving. Through a forked handle, it wakes the runtime
    /// loop, which then looks at what `f` may have changed: locks released,
    /// deadlines added, values watched
    pub fn with<R>(&mut self, f: impl FnOnce(&mut Manager) -> R) -> R {
        let result = f(&mut self.shared.manager.borrow_mut());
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

    /// Wait until a forked handle has run `with` since the last wait. Safe
    /// to drop: a signal it has not taken stays for the next wait
    pub(crate) async fn changed(&self) {
        self.shared.changed.notified().await
    }
}
