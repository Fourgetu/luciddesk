use super::everything;
use luciddesk_storage::WorkspaceStore;

pub(in crate::pane) fn configured_enabled(store: &WorkspaceStore) -> Result<bool, String> {
    Ok(store
        .preference("search_enabled")
        .map_err(|e| e.to_string())?
        .as_deref()
        == Some("1"))
}

pub(in crate::pane) fn set_enabled(store: &WorkspaceStore, enabled: bool) -> Result<(), String> {
    store
        .save_preference("search_enabled", if enabled { "1" } else { "0" })
        .map_err(|e| e.to_string())
}

pub(in crate::pane) fn running() -> bool {
    #[cfg(test)]
    if let Some(running) = test_availability::current() {
        return running;
    }
    everything::running()
}

#[cfg(test)]
pub(in crate::pane) use test_availability::{
    everything_available_for_test, everything_running_for_test,
};

#[cfg(test)]
mod test_availability {
    use std::{cell::Cell, marker::PhantomData, rc::Rc};

    thread_local! {
        static OVERRIDE: Cell<Option<bool>> = const { Cell::new(None) };
    }

    pub(super) fn current() -> Option<bool> {
        OVERRIDE.with(Cell::get)
    }

    pub(in crate::pane) fn everything_available_for_test() -> impl Drop {
        everything_running_for_test(true)
    }

    pub(in crate::pane) fn everything_running_for_test(running: bool) -> impl Drop {
        Availability {
            previous: OVERRIDE.with(|slot| slot.replace(Some(running))),
            _thread_bound: PhantomData,
        }
    }

    struct Availability {
        previous: Option<bool>,
        _thread_bound: PhantomData<Rc<()>>,
    }

    impl Drop for Availability {
        fn drop(&mut self) {
            OVERRIDE.with(|slot| slot.set(self.previous));
        }
    }
}
