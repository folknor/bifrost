# bifrost

Rust clients for email/calendar/contact protocols, built for [ratatoskr](https://github.com/folknor/ratatoskr).

> **Bifrost** - the rainbow bridge that connects Asgard to the other realms in Norse cosmology. These crates connect a single client to many email-server realms.

## Crates

Every crate is published on [crates.io](https://crates.io/search?q=bifrost-) and is pre-1.0: the API is still being stabilized and may break between minor versions.

### Accounts

Each of these implements the shared `Account` trait from `bifrost-types`, so a client drives every provider through one surface.

| Crate | Description |
|---|---|
| [`bifrost-jmap`](crates/jmap) | JMAP mail, contacts, calendars and sieve (RFC 8620 / 8621 / 8887 / 9404 / 9425 / 9610 / 9670, calendars draft-26, sieve draft-14) |
| [`bifrost-imap`](crates/imap) | IMAP mail (daaki-derived, tokio + straumr-tls), with ManageSieve filters and optional CalDAV / CardDAV composition |
| [`bifrost-google`](crates/google) | Gmail, Google Calendar and People contacts |
| [`bifrost-graph`](crates/graph) | Microsoft Graph mail, calendars and contacts, with Exchange Web Services and Autodiscover where Graph falls short |
| [`bifrost-caldav`](crates/caldav) | CalDAV calendars |
| [`bifrost-carddav`](crates/carddav) | CardDAV contacts |

### Protocols and shared layers

| Crate | Description |
|---|---|
| [`bifrost-smtp`](crates/smtp) | SMTP submission and LMTP (lettre-derived, straumr-tls) |
| [`bifrost-sync`](crates/sync) | Sync engine over any `Account`: scheduling, backfill, push reconciliation, mutation pipeline |
| [`bifrost-types`](crates/types) | The `Account` trait, sync events, capabilities and the shared error model |
| [`bifrost-mime`](crates/mime) | RFC 5322 / MIME parsing, header decoding, body selection and message rendering |
| [`bifrost-sasl`](crates/sasl) | SASL clients (SCRAM, CRAM-MD5, OAuth) and zeroizing credential storage |
| [`bifrost-net`](crates/net) | Shared HTTP transport for the HTTP-based accounts |
| [`bifrost-net-core`](crates/net-core) | HTTP-free account plumbing: credentials, token sources, bandwidth budgets, transport errors |
| [`bifrost-dav-core`](crates/dav-core) | WebDAV layer under the CalDAV and CardDAV crates |
| [`bifrost-types-macros`](crates/types-macros) | Code generation for the `Account` trait |

Per-crate architecture references live in [`reference/`](reference/). Working examples live under each crate's `examples/` directory.

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE) or http://www.apache.org/licenses/LICENSE-2.0)
- MIT license ([LICENSE-MIT](LICENSE-MIT) or http://opensource.org/licenses/MIT)

at your option.

## Acknowledgements

bifrost. Copyright 2026 the bifrost authors.

This product includes software originally developed by Stalwart Labs LLC <hello@stalw.art> as the [`jmap-client`](https://github.com/stalwartlabs/jmap-client) crate, licensed under Apache-2.0 OR MIT. The `bifrost-jmap` crate descends from that work; substantial portions have been rewritten since the fork point.

This product includes software originally developed by the lettre authors as the [`lettre`](https://github.com/lettre/lettre) crate, licensed under MIT:

- Copyright (c) 2014-2024 Alexis Mousset <contact@amousset.me>
- Copyright (c) 2019-2025 Paolo Barbolini <paolo@paolo565.org>
- Copyright (c) 2018 K. <kayo@illumium.org>

The `bifrost-smtp` crate descends from that work.

This product includes software originally developed by Anees Iqbal as the [`daaki-imap`](https://github.com/steelbrain/daaki) crate, licensed under MIT. The `bifrost-imap` crate descends from daaki commit `e81a169c52afee65eb8a2fdfd252f8ebaacdb997`; local changes include bifrost workspace metadata, a tokio plus straumr-tls transport policy, and parser migration work for nom 8.
