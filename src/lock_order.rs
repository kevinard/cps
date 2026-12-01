//! The order in which CPS takes its locks. Every command takes them in this
//! order, so two CPS commands never wait on each other in a cycle:
//!
//! 1. the boot environments lock ([`crate::system::System::lock`]), held
//!    across a whole system command;
//! 2. the ESP lock, shared for live package changes and exclusive for
//!    activation, rollback, bless, prune and destroy;
//! 3. the efivarfs lock, for direct UEFI boot variables;
//! 4. an image's state lock.
//!
//! An operation that holds a later lock and needs an earlier one may only
//! try it without waiting, and must fail if it is busy.
//!
//! Debug builds check every acquisition against this order.

use std::{cell::RefCell, fs::File, ops::Deref};

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum Level {
    Environments,
    Esp,
    Efivars,
    Image,
}

thread_local! {
    /// The levels of the locks this thread holds.
    static HELD: RefCell<Vec<Level>> = const { RefCell::new(Vec::new()) };
}

/// A lock file this thread holds at `level`.
#[derive(Debug)]
pub(crate) struct Held {
    file: File,
    level: Level,
}

impl Held {
    /// Record a lock the caller has just taken on `file`. In debug builds,
    /// panics if this thread already holds a lock that comes later.
    pub(crate) fn new(level: Level, file: File) -> Self {
        HELD.with_borrow_mut(|held| {
            if cfg!(debug_assertions)
                && let Some(later) = held.iter().find(|&&other| other > level)
            {
                panic!("took the {level:?} lock while holding the {later:?} lock");
            }
            held.push(level);
        });
        Self { file, level }
    }
}

impl Deref for Held {
    type Target = File;

    fn deref(&self) -> &File {
        &self.file
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        HELD.with_borrow_mut(|held| {
            if let Some(index) = held.iter().rposition(|&level| level == self.level) {
                held.remove(index);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locks_follow_the_documented_order() {
        let lock = || tempfile::tempfile().unwrap();
        let environments = Held::new(Level::Environments, lock());
        let esp = Held::new(Level::Esp, lock());
        let image = Held::new(Level::Image, lock());
        let second_image = Held::new(Level::Image, lock());
        drop((second_image, image));
        let efivars = Held::new(Level::Efivars, lock());
        drop((efivars, esp, environments));
        let image = Held::new(Level::Image, lock());
        let inverted = std::panic::catch_unwind(|| Held::new(Level::Esp, lock()));
        assert_eq!(inverted.is_err(), cfg!(debug_assertions));
        drop(image);
    }
}
