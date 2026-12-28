# Changelog

All crates in this workspace share one version. An entry belongs here if a
consumer has to change code or configuration for it, or can notice it at
runtime. Internal work stays in the git history.

## Unreleased

### All crates

- A PEM client identity can have its key as PKCS#1 or SEC 1, not only PKCS#8.

### bifrost-caldav

- A property line with a parameter that has no value is malformed even where
  another parameter follows, and its resource is reported as unreadable.

### bifrost-smtp

- Ask `Error::phase` which step of the session failed, to tell a refused
  login from a refused message whatever code the server used.

### bifrost-imap and bifrost-types

- Set `ImapAccountConfig::folder_roles` to disable guesses per role or
  assign exact personal folder names in priority order. The same policy
  selects Sent, Drafts and Trash targets. Set the field to `Default::default()`
  in existing struct literals to keep the built-in name matching.
- Read the full decoded LIST name and the server's SPECIAL-USE declaration
  from `Container::imap`, independently of the effective role.

### bifrost-mime

- Inspect defects, transfer recovery, header separation, multipart closure
  and the original media type on each `MimePart`. Struct literals need
  `defects`, `decoded_len` and `original_content_type`.
- Set `MimeLimits::opaque_rfc822` to keep forwarded messages as files.
  The default remains recursive. Multipart parsing now bounds segment
  storage by the part limit and borrows identity-encoded bodies.
- Correct padding no longer reports malformed base64. A missing multipart
  close reports `UnclosedMultipart`. `Truncated` means the input byte limit.

## 0.2.0

### All crates

#### Changed

- TLS, HTTP, proxying and WebSockets run on straumr instead of native-tls,
  reqwest, hyper and tokio-websockets. OpenSSL is no longer needed to build.
- Certificates, client identities and connectors are the types in
  `bifrost_net_core::tls`, also exported as `bifrost_net::tls` and
  `bifrost_imap::tls`. Trust is the operating system's store plus your own roots.
- TLS 1.0 and 1.1 are gone, as are Ed25519 and P-521 certificate keys.
- A TLS 1.2 server without Extended Master Secret is refused. Turn off
  `require_extended_master_secret` to reach one.
- Some page cursors from 0.1.0 are refused, and the listing or search restarts.

### bifrost-types

#### Added

- `Container::selectable` says whether a container can be opened.
- `DraftUpdated::recovery_keyword` helps find a saved draft whose id the server
  did not return.
- For `Account` implementers: `PayloadSchema` and `validate_cursor_payload` for
  cursor versions, `inventory_partition_resume` for interrupted walks,
  `inventory_resume_covers_prefix`, and `can_read_back_move`.

#### Changed

- `EventAttendee::kind` tells people, groups, rooms and equipment apart.
  `AttendeeRole::Resource` is removed.
- Rebaseline sweeps can send `Rebaseline::Listed`: an object's memberships and
  flags without its content. Consumers must handle it.
- `WarningKind::StrategyDowngraded` carries its payload, replacing
  `Warning::strategy_downgrade`. Unsupported flags and public folder limits have
  warning kinds of their own.
- `RecoveryClass::Cancelled` no longer converts to `Fatal`. Use `is_fatal` and
  `is_cancelled` to tell the two apart.
- `GmailSignal` is renamed `GoogleSignal`.
- `OpaqueChangeState::open` is replaced by `PayloadSchema::open`.
- A caller-chosen Message-ID must be a valid RFC 5322 id.

#### Fixed

- A malformed scheduling address no longer panics.

### bifrost-net and bifrost-net-core

#### Added

- `TokenSource::refresh_with_claims` lets a token source answer a claims
  challenge before the user is asked to sign in.

#### Changed

- `into_account_error_with_throttle_scope` is renamed `into_account_error`.
- `AccountTransport::open` replaces `AccountNet::bind_account`, and
  `transfer_registration` replaces `retag`.
- URLs with embedded credentials are refused.

### bifrost-sync

#### Added

- `SyncEngine::bulk_across_accounts` runs a bulk operation over several accounts.
- Bulk operations report progress through `MutationCampaign::with_progress`.
- `stream_conformance` tests how a consumer applies the change stream.
- More metrics: delivered items, inbound bytes, warnings, retries, page size and
  server latency.

#### Changed

- Live changes keep arriving during a rebaseline sweep, between its `Begin` and
  `End`. When an `End` deletes an object's membership, drop its flags too.
- The bulk methods take the protocol from `IdempotencyVendor` instead of an
  argument.
- `fanout::partition_by_account` takes a callback for items it cannot deliver.
- `Control::bandwidth_observed` returns `None` until there is a sample.
- Inbox and viewed folders always poll at the fastest interval, and new mail
  announced by push no longer waits behind backfill.

#### Fixed

- Interrupted backfills continue where they stopped instead of starting over.
- Mail deleted around an interrupted sync no longer stays visible.
- Polling returns to its normal pace after an outage.
- Pause and checkpoint requests no longer hang on a receiver that has gone away.

### bifrost-mime

#### Fixed

- Unusual but valid ids in `References` are kept, so replies thread correctly.
  This applies to every mail provider.

### bifrost-smtp

#### Changed

- `TlsVersion::Tlsv10` and `Tlsv11` are removed.
- Malformed custom envelope parameters, and MIME parts that break their declared
  transfer encoding, are refused before sending.

#### Fixed

- Permanent refusals are no longer retried, and temporary ones no longer end the
  send for good.
- Bracketed IPv6 server addresses connect.

### bifrost-imap

#### Fixed

- Searching a large folder reads it in bounded steps instead of fetching the
  whole result for every page.
- A search the server may have answered incompletely says so.
- Flag changes by another client are no longer lost when they coincide with ours.
- A failed ManageSieve login after STARTTLS is reported.

### bifrost-jmap

#### Changed

- Creating, changing or deleting a meeting as its organizer notifies the guests.
- The guests of a single occurrence can be edited.

#### Fixed

- WebSocket push answers pings while the consumer is idle.

### bifrost-google

#### Changed

- Changing whether an existing guest is a room is refused, since Google ignores it.

#### Fixed

- Label searches and filters use the names Gmail expects instead of label ids.
- Messages read or starred elsewhere are reported as updated.
- A short Gmail rate limit pauses the whole account instead of each request
  running into it.
- A refused Drive upload no longer asks the user to sign in again.

### bifrost-graph

#### Changed

- `GraphClient::with_net` and `with_cloud_net` take a `Net` or an `AccountNet`
  and replace `with_account_net` and `with_cloud_account_net`.

#### Fixed

- All-day events are written correctly when start and end name different zones.
- A refused attachment upload no longer asks the user to sign in again.
- A damaged public folder cursor is rebuilt instead of stopping the folder.

### bifrost-caldav

#### Fixed

- Answering an invitation no longer sends two replies.
- Events deleted after a partially failed sync no longer stay in the calendar.
- Attendee search finds addresses the server stores percent-encoded.
- Text search no longer misses matches or cuts results short silently.

### bifrost-carddav

#### Changed

- Photo values that cannot be stored faithfully are refused before any request.

#### Fixed

- Contacts deleted after a partially failed sync no longer stay in the address
  book.
- Quoted-printable text in old vCards is decoded.
- Photo links, media types and photo removal work for more vCard variants.
- Text search no longer misses matches or cuts results short silently.

## 0.1.0

First release on crates.io, covering every crate in the workspace.
