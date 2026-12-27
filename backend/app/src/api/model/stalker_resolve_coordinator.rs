use std::sync::Arc;
use tokio::sync::Mutex;
use tuliprox_core::utils::KeyedLocks;

type StalkerResolveGuardKey = (u16, u32);

/// Instance-scoped serialization for Stalker portal URL resolution.
///
/// A lock stays registered only while a caller holds or waits for it, so
/// cancellation cannot retain an unused per-provider lock.
#[derive(Default)]
pub(crate) struct StalkerResolveCoordinator {
    guards: KeyedLocks<StalkerResolveGuardKey>,
}

impl StalkerResolveCoordinator {
    pub(crate) fn guard_for(&self, input_id: u16, provider_id: u32) -> Arc<Mutex<()>> {
        self.guards.lock_for(&(input_id, provider_id))
    }
}

#[cfg(test)]
mod tests {
    use super::StalkerResolveCoordinator;
    use std::sync::Arc;

    #[test]
    fn same_instance_reuses_only_live_guard_for_the_same_key() {
        let coordinator = StalkerResolveCoordinator::default();
        let first = coordinator.guard_for(1, 2);
        let concurrent = coordinator.guard_for(1, 2);
        assert!(Arc::ptr_eq(&first, &concurrent));

        drop(first);
        drop(concurrent);
        let replacement = coordinator.guard_for(1, 2);
        assert_eq!(Arc::strong_count(&replacement), 1);
    }

    #[test]
    fn separate_instances_do_not_share_guards() {
        let first = StalkerResolveCoordinator::default().guard_for(1, 2);
        let second = StalkerResolveCoordinator::default().guard_for(1, 2);

        assert!(!Arc::ptr_eq(&first, &second));
    }
}
