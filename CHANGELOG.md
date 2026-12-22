# Changelog

All crates in this workspace share one version. Each release has one section
per crate that changed, and within it `Added`, `Changed` and `Fixed` lists as
needed. The format otherwise follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## Unreleased

### bifrost-types

#### Added

- `Container::selectable` and `with_selectable` expose whether a container can
  be opened for reading. The constructor defaults to selectable.
- `cursor::PayloadSchema` lets a provider declare what each cursor payload
  version bump means: migrate the payload, reset the scope, or reset the
  account.
- `InventoryEvent::Position`, `InventoryEvent::PositionRefused` and
  `Account::inventory_partition_resume` let an account continue an interrupted
  partition walk. JMAP and Gmail mail backfills do.

#### Changed

- `OpaqueChangeState::open` is replaced by `PayloadSchema::open`.
  `PayloadSchema::new` alone keeps its behavior of resetting the account for
  every older version.
- Defines the shared `References` header contract every account crate now
  reads and writes through.
- Validates the grammar of a caller-chosen Message-ID.

### bifrost-mime

#### Changed

- Implements the shared `References` reader and writer.
- Validates the grammar of a caller-chosen Message-ID.

### bifrost-net-core

#### Added

- `tls`: the TLS connector, root certificate, client identity and error types
  every crate now takes, in place of native-tls types. Trust is the operating
  system's store plus caller-supplied roots.

#### Changed

- TLS comes from straumr-tls. TLS 1.0 and 1.1 are gone, and a TLS 1.2 server
  without Extended Master Secret is refused unless
  `require_extended_master_secret(false)` is set.
- On Windows and macOS, accepting invalid hostnames cannot be combined with the
  system trust store. Supply the roots explicitly instead.

### bifrost-net

#### Changed

- HTTP, proxying and tunnels run on straumr-http and straumr-proxy instead of
  reqwest and hyper.
- `NetConfig::root_certs` and `with_root_cert` take `tls::RootCertificate`, and
  `upgrade_tls_connector` returns `tls::TlsConnector`.
- `AccountNet::request` takes `impl AsRef<str>` for the URL.
- URLs with embedded credentials are refused, and an invalid proxy setting fails
  when the `Net` is built.
- A stray percent sign in a request target is sent as `%25`.

#### Fixed

- A request too large for the transport fails at once instead of being retried.

### bifrost-dav-core

#### Fixed

- Text search prefiltering is complete, honours result limits reported inside
  a 207 response, and never slices a page from a candidate set missing a leg.
- Range queries are bound, `DAV:error` conditions are read by structure, an
  encoded `%3B` stays distinct from `;`, and page candidates are sorted once.

### bifrost-caldav

#### Fixed

- Attendee search matches on the decoded address.

### bifrost-carddav

#### Fixed

- Quoted-printable text in legacy vCards is decoded.
- Bare `PHOTO` URIs are read as links, media type parameters are kept
  (including non-image types on vCard 3.0 writes), and URI schemes match
  case-insensitively.
- Inline patches can remove opaque `PHOTO` lines, and a patch that cannot be
  written is refused before the card is fetched, so every accepted photo write
  reads back.

### bifrost-google

#### Changed

- Reads and writes `References` through the shared contract.

#### Fixed

- Required Gmail labels are sent through `labelIds`.
- Gmail system labels are searched with Gmail's native query operators.
- Gmail search and saved rules resolve user label ids to display names in
  query text and refuse ambiguous matches. Listed rules recognize both
  legacy label ids and names.

### bifrost-graph

#### Changed

- Reads and writes `References` through the shared contract.

#### Fixed

- Both EWS move endpoints are invalidated together.

### bifrost-imap

#### Added

- Folder listings expose selectability from the live registry.

#### Changed

- Reads and writes `References` through the shared contract.
- `with_tls_connector` on the IMAP, ManageSieve and submission configs takes
  `bifrost_imap::tls::TlsConnector`.
- A refusal for missing Extended Master Secret carries the native code
  `TLS_EXTENDED_MASTER_SECRET_REQUIRED`.

#### Fixed

- ManageSieve reads the capabilities the server sends after STARTTLS instead of
  asking again, so a leftover reply cannot hide a failed login.
- Message search is bounded to UID windows.
- An ESEARCH answer that may omit matches on the search page says so.

### bifrost-jmap

#### Added

- A mailbox whose rights deny reading is listed as not selectable.

#### Changed

- Reads and writes `References` through the shared contract.
- WebSocket push runs on straumr-ws and answers pings while the consumer is
  idle. A consumer that falls too far behind is reconnected from its last push
  state.

#### Fixed

- A late response on a replaced WebSocket cannot answer a request made on the
  new one.

### bifrost-smtp

#### Changed

- `TlsParameters`, `Certificate` and `Identity` convert from the shared `tls`
  types instead of native-tls types.
- `TlsVersion::Tlsv10` and `Tlsv11` are removed. `Tlsv13` works as a minimum.
- A refusal for missing Extended Master Secret carries the native code
  `TLS_EXTENDED_MASTER_SECRET_REQUIRED`.

#### Fixed

- Bracketed IPv6 server addresses connect.
- Malformed custom envelope parameters are rejected.

## 0.1.0

First release on crates.io, covering every crate in the workspace.
