use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use bifrost_net_core::BandwidthRegistry;
use bifrost_types::AccountId;
use tracing_subscriber::prelude::*;

struct Warnings(Arc<AtomicUsize>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Warnings {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        if event.metadata().target() == "bifrost_net::bandwidth"
            && *event.metadata().level() == tracing::Level::WARN
        {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[test]
fn bandwidth_registry_warns_only_for_overlapping_independent_budgets() {
    let count = Arc::new(AtomicUsize::new(0));
    let subscriber = tracing_subscriber::registry().with(Warnings(Arc::clone(&count)));
    let _guard = tracing::subscriber::set_default(subscriber);
    let shared = BandwidthRegistry::shared();
    let private = Arc::new(BandwidthRegistry::new());
    let id = AccountId("split".into());
    let first = private.budget(id.clone());
    let same = private.budget(id.clone());
    let _other = shared.budget(AccountId("other".into()));
    first.set_cap(Some(17));
    assert_eq!(same.cap(), Some(17));
    assert_eq!(count.load(Ordering::Relaxed), 0);

    let second = shared.budget(id.clone());
    assert_eq!(second.cap(), None);
    drop(shared.budget(id.clone()));
    assert_eq!(count.load(Ordering::Relaxed), 1);

    drop((first, same, second));
    let _fresh = private.budget(id);
    assert_eq!(count.load(Ordering::Relaxed), 1);
}
