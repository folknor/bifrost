# Changelog

All crates in this workspace share one version. Each release has one section
per crate that changed, and within it `Added`, `Changed` and `Fixed` lists as
needed. The format otherwise follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## Unreleased

### bifrost-types

#### Added

- `Account::can_read_back_move` lets a provider decline source-id read-back
  when an uncertain move can change the item's identity.
- `Account::inventory_resume_covers_prefix` tells the engine whether live
  changes cover the acknowledged part of a resumed inventory.
- `Container::selectable` and `with_selectable` expose whether a container can
  be opened for reading. The constructor defaults to selectable.
- `InventoryEvent::Listed` and `Rebaseline::Listed` let a rebaseline sweep
  state an object's memberships and flags without reading its content. The
  consumer creates the ones it lacks and reads only those.
- `cursor::PayloadSchema` lets a provider declare what each cursor payload
  version bump means: migrate the payload, reset the scope, or reset the
  account. `Account::validate_cursor_payload` checks the same policy before
  the engine resumes a stored cursor.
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

- Account error support diagnostics include the attempt count and stop
  reason when HTTP retries stop with `RetryBudgetExhausted`.
- `tls`: the TLS connector, root certificate, client identity and error types
  every crate now takes, in place of native-tls types. Trust is the operating
  system's store plus caller-supplied roots.

#### Changed

- TLS comes from straumr-tls. TLS 1.0 and 1.1 are gone, and a TLS 1.2 server
  without Extended Master Secret is refused unless
  `require_extended_master_secret(false)` is set.
- Ed25519 and P-521 keys are not accepted, for servers or client identities.
  Use RSA of at least 2048 bits, P-256 or P-384.

### bifrost-net

#### Added

- Request spans report the retry stop reason. JMAP and DAV use
  `AccountNet::with_server_url_for_tracing` to identify requests to the
  configured server without registering a rate limit.

#### Changed

- `AccountTransport::open` replaces `AccountNet::bind_account` for factories.
  Use `account.transfer_registration(id)` for a direct handoff in place of
  `retag`. Clone the handle first to retain the original for in-flight work.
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
- A proxy that refuses the login just as the request times out latches like any
  other refusal, so the rejected password is not sent again.
- After `Net::clear_proxy_rejections`, a connection attempt from before the
  call can no longer block the route again.
- The shared `Net` constructors no longer panic on a host without usable
  certificate trust. Requests fail with the reason instead.

### bifrost-dav-core

#### Fixed

- Text search prefiltering is complete, honours result limits reported inside
  a 207 response, and never slices a page from a candidate set missing a leg.
- Range queries are bound, `DAV:error` conditions are read by structure, an
  encoded `%3B` stays distinct from `;`, and page candidates are sorted once.

### bifrost-caldav

#### Fixed

- Attendee search matches on the decoded address.
- Calendar sync rechecks events seen during a partial report or a change
  of sync token so a later deletion can remove them from the calendar.

### bifrost-carddav

#### Fixed

- Quoted-printable text in legacy vCards is decoded.
- A matching address book tag no longer hides deletions of contacts first
  seen in a partial listing or after the initial tag read.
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
- Gmail history reports flag changes as object updates and looks up missing
  labels before announcing new mail.
- Gmail system labels are searched with Gmail's native query operators.
- Gmail search and saved rules resolve user label ids to display names in
  query text and refuse ambiguous matches. Listed rules recognize both
  legacy label ids and names.

### bifrost-graph

#### Changed

- Pass an attached `AccountNet` to `GraphClient::with_net` or
  `with_cloud_net` in place of `with_account_net` or `with_cloud_account_net`.
  Both keep the caller's policy and share the first engine id across clones.
- Cursor versions 2 through 5 restart only the affected scope. Version 1
  still requires an account reset to rebuild shared thread ids.
- Reads and writes `References` through the shared contract.

#### Fixed

- Both EWS move endpoints are invalidated together.

### bifrost-imap

#### Added

- Folder listings expose selectability from the live registry.

#### Changed

- IMAP enables SMTP submission tracing for account sends.
- A folder whose server stops keeping mod-sequences reports every message as
  updated once, so flag changes missed in the switch are read.
- A changes pass gives its session or retained lease back before sending pages.
- Reads and writes `References` through the shared contract.
- `with_tls_connector` on the IMAP, ManageSieve and submission configs takes
  `bifrost_imap::tls::TlsConnector`.
- A refusal for missing Extended Master Secret carries the native code
  `TLS_EXTENDED_MASTER_SECRET_REQUIRED`.

#### Fixed

- ManageSieve reads the capabilities the server sends after STARTTLS instead of
  asking again, so a leftover reply cannot hide a failed login.
- A flag change by another client that the server reports in the answer to our
  own flag change on the same message is no longer lost.
- Message search is bounded to UID windows.
- An ESEARCH answer that may omit matches on the search page says so.
- Folder repair can continue after yielding the session to an open or a slow
  consumer, with membership still checked against the first selection.
- A retained poll withholds its checkpoint if the selection expires while the
  consumer drains the stream.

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
- Giving up on an async send over TLS no longer sends the rest of the message.
- A blocking send deadline also bounds what a TLS read has to write.

### bifrost-sync

#### Changed

- Live changes keep arriving while a rebaseline sweep runs. A consumer can
  receive them between a `Rebaseline::Begin` and its `End`, on batches without
  `Rebaseline::Entries`, and must drop an object's flags when an `End` deletes
  its membership. `stream_conformance` checks the first with the new
  `interleaved` script.

#### Added

- `PagePublisher::with_backfill_attempt` publishes a custom backfill's pages
  under the attempt its `BackfillCheckpointWriter` was issued for. A publisher
  given only `with_lane_generation` publishes no backfill page once its scope
  has lost one.
- The `metrics` feature counts delivered items, inbound bytes, warnings and
  worker retries. Histograms report page size in items and server latency.

#### Fixed

- Pause and checkpoint requests stop waiting for an unread rebaseline End
  when the last receiver that could read it leaves.
- A second writer on the same control returns a closed handle and leaves
  the first writer's store and retirements alone.
- Backfill keeps queued acknowledgements when a reader leaves and permits
  end-of-walk acknowledgements across more than 1,024 partitions.
- Checks stored payload versions before a purge, selection check or lineage
  restart can discard evidence of an account reset.
- Sync schedules a sweep of the affected scope when a live drive ends with
  changes beyond its last checkpoint. This removes mail that arrived before
  a pause and disappeared before the next poll.
- Backfill rejects pages for another scope and checks the folder generation
  before recording or waiving a barrier.
- Held backfill pages preserve `LiveSupersedes` exclusions through delivery.
- A backfill whose stream reader went away continues from the last
  acknowledged page instead of starting over.
- A checkpoint store that refuses deletes no longer stops a backfill or its
  checkpoint helper after a lost page.

## 0.1.0

First release on crates.io, covering every crate in the workspace.
