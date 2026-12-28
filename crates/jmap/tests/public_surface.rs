//! The Account factory is reachable from outside the crate under default
//! features and under either optional family alone.
//!
//! The gate names those selections and not `sync`: a selection that stops
//! enabling `sync` must fail to compile here, not skip the test.
#![cfg(any(feature = "default", feature = "calendars", feature = "contacts"))]

use std::sync::Arc;

use bifrost_jmap::sync::{
    JmapAccountFactory, JmapAccountFactoryBuilder, JmapCredentials, ReconnectPolicy,
};
use bifrost_types::AccountFactory;

#[test]
fn account_factory_is_public() {
    let builder: JmapAccountFactoryBuilder = JmapAccountFactory::builder(
        "https://jmap.example.test/session",
        JmapCredentials::bearer("token"),
    )
    .reconnect_policy(ReconnectPolicy::default());
    let _factory: Arc<dyn AccountFactory> = Arc::new(builder.build());
}
