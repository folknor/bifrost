# Changelog

All crates in this workspace share one version. Each release has one section
per crate that changed, and within it `Added`, `Changed` and `Fixed` lists as
needed. The format otherwise follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## Unreleased

### bifrost-types

#### Changed

- Defines the shared `References` header contract every account crate now
  reads and writes through.
- Validates the grammar of a caller-chosen Message-ID.

### bifrost-mime

#### Changed

- Implements the shared `References` reader and writer.
- Validates the grammar of a caller-chosen Message-ID.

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

### bifrost-graph

#### Changed

- Reads and writes `References` through the shared contract.

#### Fixed

- Both EWS move endpoints are invalidated together.

### bifrost-imap

#### Changed

- Reads and writes `References` through the shared contract.

#### Fixed

- Message search is bounded to UID windows.
- An ESEARCH answer that may omit matches on the search page says so.

### bifrost-jmap

#### Changed

- Reads and writes `References` through the shared contract.

### bifrost-smtp

#### Fixed

- Malformed custom envelope parameters are rejected.

## 0.1.0

First release on crates.io, covering every crate in the workspace.
