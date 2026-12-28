# bifrost

Rust client crates for email, calendar, and contact protocols, built for
[ratatoskr](https://github.com/folknor/ratatoskr). Every crate is published
on [crates.io](https://crates.io/search?q=bifrost-) and is pre-1.0: the API
is still stabilizing and may break between minor versions.

> **Bifrost**: the rainbow bridge that connects Asgard to the other realms in
> Norse cosmology. These crates connect a single client to many email-server
> realms.

## What bifrost does

Bifrost puts multiple mail, calendar, and contact protocols behind one Rust
interface and ships the transport and sync layers underneath it:

- **One account interface**: `bifrost-types` defines the `Account` and
  `AccountFactory` traits, capability discovery, sync events, and the shared
  `AccountError` model. Six account crates implement this surface across
  JMAP, IMAP, Google, Microsoft Graph, CalDAV, and CardDAV.
- **Multi-account sync engine**: `bifrost-sync` drives any `AccountFactory`
  with concurrency scheduling, incremental change streams, resumable
  backfill, push reconciliation, and a mutation pipeline.
- **Standalone mail building and submission**: `bifrost-smtp` handles SMTP
  and LMTP delivery with connection pooling and optional DKIM signing, and
  `bifrost-mime` parses, decodes, and renders RFC 5322 / MIME messages.
- **No OpenSSL dependency**: TLS, HTTP, proxying, and WebSockets run on the
  `straumr` crates (`straumr-tls`, `straumr-http`, `straumr-proxy`,
  `straumr-ws`), trusting the operating system certificate store plus
  caller-supplied root certificates.
- **Hermetic test suite**: bifrost's own tests run in-process against test
  doubles and scripted wire transcripts. Live-server round-trips are
  exercised downstream rather than in this repository.

## Crates

The workspace contains 15 crates that share a single version number and
require Rust 1.97 or newer (Edition 2024).

### Accounts

Each crate below implements `Account` and `AccountFactory` from
`bifrost-types`, so one client drives every provider through the same
surface.

| Crate | Description |
|---|---|
| [`bifrost-jmap`](crates/jmap) | JMAP mail, contacts, calendars, and sieve (RFC 8620 / 8621 / 8887 / 9404 / 9425 / 9610 / 9670, calendars draft-26, sieve draft-14) |
| [`bifrost-imap`](crates/imap) | IMAP mail (daaki-derived, tokio + straumr-tls), with SMTP submission, ManageSieve filters, and optional CalDAV / CardDAV composition (`dav` feature, on by default) |
| [`bifrost-google`](crates/google) | Gmail mail, Google Calendar, and People contacts |
| [`bifrost-graph`](crates/graph) | Microsoft Graph mail, calendars, and contacts, with Exchange Web Services and Autodiscover where Graph falls short |
| [`bifrost-caldav`](crates/caldav) | Standalone CalDAV calendars |
| [`bifrost-carddav`](crates/carddav) | Standalone CardDAV contacts |

Two feature flags matter when choosing account crates:

- **`bifrost-jmap`**: default features export the `Account` API with mail,
  contacts, and calendars. For mail only, set `default-features = false` and
  enable `sync`. `contacts` and `calendars` each add their family and enable
  `sync` themselves.
- **`bifrost-imap`**: default features enable `dav` (composed CalDAV and
  CardDAV sub-accounts, which pull in `bifrost-net` and the HTTP stack). Set
  `default-features = false` for a mail-only, HTTP-free build.

### Protocols and shared layers

These crates supply the shared traits, sync engine, mail submission, MIME
handling, SASL authentication, and transport plumbing beneath the accounts.

| Crate | Description |
|---|---|
| [`bifrost-smtp`](crates/smtp) | SMTP submission and LMTP (lettre-derived, straumr-tls); blocking by default, async with `features = ["tokio"]`, optional `dkim` signing |
| [`bifrost-sync`](crates/sync) | Sync engine over any `Account`: scheduling, backfill, push reconciliation, and mutation pipeline |
| [`bifrost-types`](crates/types) | The `Account` trait, sync events, capabilities, and the shared error model |
| [`bifrost-mime`](crates/mime) | RFC 5322 / MIME parsing, header decoding, body selection, and message rendering |
| [`bifrost-sasl`](crates/sasl) | SASL clients (SCRAM, CRAM-MD5, OAuth) and zeroizing `Secret` credential storage |
| [`bifrost-net`](crates/net) | Shared HTTP transport for the HTTP-based accounts |
| [`bifrost-net-core`](crates/net-core) | HTTP-free account plumbing: credentials, TLS connectors, token sources, bandwidth budgets, and transport errors |
| [`bifrost-dav-core`](crates/dav-core) | Shared WebDAV layer under the CalDAV and CardDAV crates |
| [`bifrost-types-macros`](crates/types-macros) | Code generation for the `Account` trait |

## Getting started

Add `bifrost-types` and the protocol crate you want to `Cargo.toml`. Include
`bifrost-sync` if you want the multi-account sync engine instead of driving
an `Account` directly.

```toml
[dependencies]
bifrost-types = "0.2"
bifrost-imap = "0.2"
# For JMAP. Release 0.2.0 needs `sync` named; later releases enable it by default:
# bifrost-jmap = { version = "0.2", features = ["sync"] }
# Optional multi-account sync engine:
# bifrost-sync = "0.2"
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

Construct a provider's `AccountFactory` and open it as a `dyn AccountFactory`
to inspect capabilities and list containers directly:

```rust
use std::sync::Arc;

use bifrost_imap::{
    AuthPolicy, Credentials, ImapAccountConfig, ImapAccountFactory, ImapConfig,
};
use bifrost_types::{AccountFactory, AccountId};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let config = ImapAccountConfig::new(
        ImapConfig::tls("imap.example.com"),
        Credentials::password("user@example.com", "app-password"),
        AuthPolicy::default(),
    );
    let factory: Arc<dyn AccountFactory> =
        Arc::new(ImapAccountFactory::new(config));

    let opened = factory.open(AccountId("personal".to_owned())).await?;
    let containers = opened.account.containers_list().await?;
    println!("Found {} containers", containers.containers.len());
    opened.account.close().await?;
    Ok(())
}
```

To drive one or more factories with `bifrost-sync`, construct a `SyncEngine`
with a `CheckpointStore` (such as `InMemoryCheckpointStore` for testing) and
call `engine.attach(account_id, factory).await`.

Working examples live in the `examples/` directories of
[`bifrost-imap`](crates/imap/examples),
[`bifrost-jmap`](crates/jmap/examples),
[`bifrost-google`](crates/google/examples),
[`bifrost-graph`](crates/graph/examples), and
[`bifrost-smtp`](crates/smtp/examples). Per-crate architecture references
live in [`reference/`](reference/), and consumer-visible changes between
releases are recorded in [`CHANGELOG.md`](CHANGELOG.md).

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE) or http://www.apache.org/licenses/LICENSE-2.0)
- MIT license ([LICENSE-MIT](LICENSE-MIT) or http://opensource.org/licenses/MIT)

at your option, except for `bifrost-smtp`, which is under the MIT license only.

## Acknowledgements

bifrost. Copyright 2026 the bifrost authors.

This product includes software originally developed by Stalwart Labs LLC <hello@stalw.art> as the [`jmap-client`](https://github.com/stalwartlabs/jmap-client) crate, licensed under Apache-2.0 OR MIT. The `bifrost-jmap` crate descends from that work; substantial portions have been rewritten since the fork point.

This product includes software originally developed by the lettre authors as the [`lettre`](https://github.com/lettre/lettre) crate, licensed under MIT:

- Copyright (c) 2014-2024 Alexis Mousset <contact@amousset.me>
- Copyright (c) 2019-2025 Paolo Barbolini <paolo@paolo565.org>
- Copyright (c) 2018 K. <kayo@illumium.org>

The `bifrost-smtp` crate descends from that work.

This product includes software originally developed by Anees Iqbal as the [`daaki-imap`](https://github.com/steelbrain/daaki) crate, licensed under MIT. The `bifrost-imap` crate descends from daaki commit `e81a169c52afee65eb8a2fdfd252f8ebaacdb997`; local changes include bifrost workspace metadata, a tokio plus straumr-tls transport policy, and parser migration work for nom 8.
