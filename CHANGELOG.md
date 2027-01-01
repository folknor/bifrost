# Changelog

All crates in this workspace share one version. An entry belongs here if a
consumer has to change code or configuration for it, or can notice it at
runtime. Internal work stays in the git history.

## Unreleased

### Upgrading from 0.2.0

Code that has to change. The sections below have the details.

- **Contact lists.** `ContactEmail`, `ContactPhone`, `ContactAddress` and
  `ContactOrganization` have an `id`. They implement `Default` now, so a row the
  user adds can end in `..Default::default()`.
- **Companies.** `ContactOrganization::name` is `company`, beside `units`.
- **Notes.** `notes` is a `ContactNote` on `ContactCard` and `ContactCreate`, and
  a `ContactNoteEdit` on `ContactPatch`. A patch of `Some(None)` becomes
  `Some(ContactNoteEdit::Clear(id))`.
- **Event ends.** `EventCreate::end` and `EventPatch::end` take an `EventEnd`.
  `CalendarEvent` has a `duration`.
- **Cancelled and abandoned sends.** `CancelSendReceipt::WithdrawalUnconfirmed`
  holds a `DraftRestoration`. `abandon_scheduled_send_claim` returns an
  `AbandonedClaim`. `StagingAction::Destroy` is gone.
- **Clock warnings.** `WarningKind::ClockSkew` has fields, and
  `BackfillConfig::clock_skew_warn` moved to `EngineConfig::clock`.
- **Message bodies.** `Message::body_html` is a list of `BodyPart`, and so is
  `DecodedBody::html` in bifrost-mime. Show the parts one below the other, each
  as a document of its own: `BodyPart::to_html()` gives the HTML of one.
  `body_text` is `None` when a part of the message is HTML only, so take the
  text from `body_html` then. `ComposedMessage` has `body` in place of
  `body_text` and `body_html`: use `BodySection::compose(text, html)`.
- **Files in a MIME message.** `DecodedAttachment` has `content`, an
  `AttachmentContent`, in place of `data`, and `size` is an `Option`.
- **Damaged files.** `truncated` is `damaged` on `MessageAttachment` and
  `DecodedAttachment`.
- **MIME.** `MimePart` and `MimeLimits` have new fields. A match on
  `Defect::Truncated` that should also catch an unclosed multipart needs
  `Defect::UnclosedMultipart`.

What still compiles but works differently:

- **Your own `Account`.** If it advertises `TimeWindowed`, treat a missing
  window edge as no limit. If it wraps another account, forward the new
  `settle_sends` and `server_clocks`.
- **JMAP without bifrost-sync.** Call the new `Account::settle_sends` after a
  send and from time to time. It removes messages sent without a Sent copy from
  Drafts.
- **JMAP drafts left over after a send.** Read `SendReceipt::source_draft`
  instead of `draft_discard`.
- **Graph schedules.** `reschedule_send` returns a new handle. Store it, since
  the old one stops working.
- **Graph drafts.** `draft_update` refuses to clear one body form while the other
  is `None`. Leave both `None` when the user did not touch the body, and clear
  both when they emptied it. After a `draft_update` that was saved in part or
  whose answer was lost, read the draft again before saving.
- **Gmail drafts.** After a `draft_update` whose answer was lost, read the draft
  again before saving.

Contacts stored by 0.2.0 have to be read again before the user edits them. They
have no entry ids, and sending them back can change more than the user did:

- **CardDAV.** A company with departments is stored as one text such as
  `Acme;Research`, which becomes the name of the company. A contact can hold the
  phones and emails of its assistant, which are then added to it, or a blank
  name, which clears the stored one.
- **JMAP.** Job titles can be missing, and are then removed.
- **Google.** A note, job or address can hold text from the person's Google
  profile, which is then saved. Lines of an address can be missing.

Events stored from JMAP servers such as Cyrus 3.8 and 3.12 can miss guests. Read
them again before editing the attendees, or those guests are removed.

The sync state that 0.2.0 stored is kept. Going back is not free: 0.2.0 can't read
the state once 0.3.0 has written it, and syncs each account from the start.

### All crates

- A PEM client identity can have its key as PKCS#1 or SEC 1, not only PKCS#8.
- A huge timeout, such as `Duration::MAX`, no longer panics in the IMAP, SMTP,
  ManageSieve and HTTP clients or in the sync engine. A timeout over 30 years
  counts as 30 years.
- An absurdly long `Retry-After`, or a hold until a date far in the future, no
  longer panics. A wait of up to 10,000 years is kept in full, where some
  retries stopped waiting after 30.
- Requests waiting for an OAuth token no longer hang when the runtime that ran
  the refresh shuts down or the token source panics. They use the cached token
  until it expires, or fail with a retryable error.
- An empty username or password is refused before it is sent with PLAIN on IMAP,
  ManageSieve and SMTP. The error is the new `AuthErrorKind::CredentialUnusable`,
  message key `auth.credential-unusable`, with the recovery `AuthLost` that a
  login refused by the server has. Ask the user to check the username and
  password, and say that the saved ones can't be used rather than that the
  server refused them. Characters that PLAIN, SCRAM or the IMAP LOGIN command
  can't carry give the same error, where they were reported as a malformed
  request.
- JMAP, CalDAV and CardDAV give that error too, before anything is sent, for a
  Basic username with a colon or a login with control characters. The server read
  the username `a:b` as the user `a`. An empty password is still sent.
- An OAuth token that can't be sent in an HTTP header, such as one that ends in
  a line feed, is reported as a malformed request before it is sent, naming
  `authorization`. The request went out without the token, and the answer asked
  the user to sign in again. This applies to JMAP, Google, Graph, CalDAV and
  CardDAV.
- A connection lost while reading an event before an RSVP or a delete, or a
  Graph contact before a delete, is a retry, not a write to reconcile.

### bifrost-types and every mail provider

- A message below a mail gateway's notice shows with the notice, on IMAP and
  Gmail as on JMAP. In plain text the notice hid it. In HTML it hid the notice.
  The same goes for a mailing list footer, and for text on both sides of an
  attachment.
- On a full read, `Message::body_text` is the text of the whole message or
  `None`. With `incomplete` set it can end early. JMAP put HTML markup there when
  a message had no plain text, and Graph the first lines of an HTML message. A
  `Preview` read still returns an excerpt, which JMAP now keeps within the limit.
- `Message::body_html` on JMAP is `None` for a message without HTML. It held the
  plain text, unescaped.
- `Message::incomplete` is set on JMAP when the server cut a body, could not
  decode it or left it out. IMAP, Gmail and JMAP set it when some bytes of the
  text are invalid in its charset, and IMAP now sets it for an unknown charset as
  the other two do.
- A `Preview` read no longer sets `Message::incomplete` for its excerpt. IMAP did
  for a message with several parts, and JMAP when the text was cut.
- A `Preview` read on IMAP has an excerpt for HTML mail too, and no longer returns
  HTML that is cut somewhere. Lists showed nothing for such mail. A long header
  takes nothing from the excerpt any more.
- The limit of a `Preview` read is in bytes on Gmail and Graph too, as
  documented. They counted characters, so text that is not ASCII could be up to
  four times as long.
- A `Preview` read on JMAP takes the text of the HTML when the plain version is
  blank, as in much advertising. Lists showed nothing for such mail. HTML-only
  mail shows the start of its HTML, up to your limit. The server's own preview
  only stands in if that is blank. `bifrost_mime::excerpt` is the rule, for your own provider.
- Graph sets `Message::incomplete` when a sender, recipient or Reply-To entry has
  no address, such as an unresolved recipient of a draft. The entry was left out
  without a word.
- A public-folder message on Graph has its Reply-To and Bcc, and an excerpt on a
  `Preview` read. All three were always empty, so a reply went to the sender even
  if another address was asked for. To, Cc and the read state are no longer at
  risk of missing when the message is opened before the folder has synced.
- IMAP sets `Message::incomplete` when an address in From, To, Cc, Bcc or Reply-To
  can't be read, as Gmail does. The address was left out without a word, or showed
  as one that the server made up, such as `bob@MISSING_DOMAIN`.
- On IMAP, `Message::reply_to` is empty for a message without a Reply-To, as on
  the other providers. It repeated From. Reply to From then. A `Headers` read has
  `date` and `references`.
- Images that a JMAP server counts as part of the body are listed as
  attachments.
- `MessageAttachment::damaged`, which was `truncated`, is set on IMAP for the file
  that may be cut, not for all files of the message. A forwarded message that is
  damaged inside no longer sets it, nor `Message::incomplete`.
- IMAP also sets `damaged` and `incomplete` for a file with broken base64, an
  unknown or contradictory transfer encoding, or content that ended up in its
  header. Such a file could open empty without a warning. Damaged text in the
  message sets `incomplete`.
- A multipart without a boundary sets `incomplete` on IMAP, and is listed as a file
  whichever version of the text is shown. It could go missing. One whose boundary
  matches no line is listed as a file too.
- `MessageAttachment::inline` on IMAP and Gmail is set for a part without a
  disposition only when the HTML shows it. A longer Content-ID that starts the
  same, or an id in a comment or a link, could hide a file that nothing shows.
  Percent-encoded references are recognized.
- `MessageAttachment::filename` and `DraftPart::filename` have no path separators
  and no control characters on any provider, and are `None` if nothing usable is
  left. Only IMAP cleaned them. A sender could choose a name such as `../a.pdf`.
  `attachment_file_name` is the rule, for your own provider.
- A Gmail draft with several body sections keeps all of them when you edit
  something else. A new `body_html` or `body_text` in a `DraftPatch` replaces
  everything shown in that field.

### bifrost-types and every calendar provider

- `EventCreate::end` and `EventPatch::end` take an `EventEnd`: `At(time)` for a
  bound, `After(duration)` for a length. Add `.into()` to an `EventTime` you
  pass today.
- `CalendarEvent` gains `duration`, an `EventDuration` that keeps whole days
  apart from elapsed hours. JMAP and CalDAV fill it in. Google and Graph leave
  it `None`.
- A 24-hour repeating meeting can be written as 24 hours rather than one day on
  JMAP and CalDAV. Use `CalendarEvent::restated_end()` to copy an event without
  changing which one it is.
- An event can be given a new length without sending its start.

### bifrost-types and every contact provider

- `ContactEmail`, `ContactPhone`, `ContactAddress` and `ContactOrganization`
  gain `id`. To edit a contact, keep the `id` of each row you read, and use
  `None` for a row you add. A row without one is a new entry, so a cached
  contact needs its ids stored (`ContactEntryId::as_str`) or a fresh read
  before you edit a list.
- Editing a contact's emails, phones, addresses or organizations keeps what the
  shared contact doesn't show: other labels and ranks, address parts, the dates
  of a Google job, and labels set in Apple's clients, which could also move to
  another entry. Unchanged lists are left alone.
- `ContactEntryId::is_read_only` marks what the contact can't change, such as a
  row from a linked Google profile or a derived vCard line. Lock it in your
  form. Removing such a row has no effect, and clearing such a note fails.
- `ContactOrganization::name` is now `company`, with the departments in `units`.
  A semicolon is plain text in both. Google and Graph store one department and
  refuse more before sending anything, naming `ContactSlot::Department`.
- `ContactCard::notes` and `ContactCreate::notes` hold a `ContactNote`: use
  `ContactNote::new(text)` for a new one. `ContactPatch::notes` takes a
  `ContactNoteEdit`: `Set(note)` with the id you read, or `Clear(id)`. A `Set`
  with an id and an empty text clears the note too. Repeating a clear never
  removes another note.
- Google and Graph have one note per contact. A note sent back as read is left
  alone, even if someone else rewrote it since, and clearing one that was
  rewritten is a `ConcurrencyConflict`. A changed note replaces what is there:
  send `expected_version` to notice.
- Read a Google or Graph contact again after saving or moving it. A note or
  Graph organization changed back under its old id counts as unchanged.
- Read a CardDAV contact again after moving it. Its entry ids change with the
  address book.
- Changing or emptying the parts of an address drops a `formatted` text sent
  back unchanged, which described the old one.
- Correcting one part of a contact's name changes only that part on Google, JMAP
  and CardDAV. Middle names, titles and suffixes are no longer repeated on
  Google or lost on JMAP. Any other new name, or one where the edited part is
  not certain, is stored undivided: on Google in the first name, for new
  contacts too.
- Sending a contact's unchanged name back leaves it alone. On Google, JMAP and
  CardDAV a name of only spaces counts as no name.
- `bifrost_types::contact::entries` and `bifrost_types::contact::name` hold the
  rules, for your own provider.

### bifrost-net and bifrost-net-core

- An HTTPS proxy that ends TLS during CONNECT, for instance because it wants a
  client certificate, is reported as `TunnelError::ProxyTls`. It was a plain I/O
  error. This applies to `AccountNet::connect_tunnel` and JMAP push.
- A tunnel or JMAP push connection that the system gave up on is a timeout over
  TLS too. It was an aborted connection.
- `bearer_authorization` and `basic_authorization` build a checked
  `Authorization` value, and `RequestBuilder::authorization` sends it. A login
  that can't be sent is the new `Error::CredentialUnusable`.
- Ask `TlsError::of` and `tls::is_timeout` what went wrong on a TLS stream of
  your own.

### bifrost-sync and bifrost-types

- `SyncEngineBuilder::build` returns `Error::InvalidConfig` for a
  `MultiplexerConfig::changes_capacity` of zero, and for a capacity or permit
  pool above Tokio's semaphore limit. These panicked, some only at attach. A
  huge capacity below the limit works too.
- If you construct `BudgetGate` directly and assign zero permits to an
  account pool, `Scheduler::admit` returns `Error::InvalidConfig` for that
  pool instead of waiting forever.
- `SyncEngine::clock_health` says whether JMAP, Google, Graph, CalDAV and
  CardDAV servers agree with this computer's clock. The change stream warns
  once when they don't. `WarningKind::ClockSkew` now has a `source` and an
  `offset`.
- Set `EngineConfig::clock.skew_warn` instead of
  `BackfillConfig::clock_skew_warn`. The default is still 5 minutes.
- Implement `Account::server_clocks` in your own provider to take part. Over
  an `AccountNet`, forward its `server_clocks`.
- `time_windows` leaves the newest window open at the top, so mail dated after
  the local clock's now is no longer missed. Clip that window with
  `TimeWindow::new` if you need an inventory that ends at an instant.
- If your provider advertises `TimeWindowed`, treat a missing window edge as no
  limit. A folder that already finished its first download is not walked
  again. To redo it, call `CheckpointStore::invalidate_scope` with
  `PurgeLane::Backfill` while the account is detached.

### bifrost-jmap

#### Features

- The `Account` API is exported under default features. Naming
  `features = ["sync"]` still works and is no longer needed.
- The `contacts` and `calendars` features each enable `sync`. With default
  features off, name one of them to add it to mail, or `sync` for mail only.

#### Accounts

- Shared mailbox owner lookups use the directory each share names.
  Answers for another principal can no longer supply the owner address
  or add aliases to your own sending addresses.

#### Sending

- `draft_send` honours `save_to_sent = Some(false)`. The draft leaves
  Drafts once it was sent, and stays in any other mailbox it is filed in. The
  receipt reports `SentCopy::NotRequested`. An account with no Drafts
  mailbox refuses the decline before sending.
- Cancelling an immediate send that declined its Sent copy returns the
  message to Drafts. It was deleted as soon as the server accepted it, even
  while the server could still stop it. Until the server reports it sent, the
  message stays in Drafts and the receipt says `Held`. bifrost-sync removes it
  soon after it was sent. Without the engine, call the new
  `Account::settle_sends` after a send and from time to time.
- `StagingAction` gains `RemoveFromDrafts` and loses `Destroy`, which nothing
  reports any more. `StagingOutcome` gains `NotAttempted`, `Deferred` and
  `Held`. Leave a `Deferred` message in place until the draft in
  `source_draft` no longer exists.
- Read `SendReceipt::source_draft` instead of `draft_discard` for a draft
  that could not be removed after a send. It is a message id. Take the message
  out of Drafts, and don't pass it to `draft_discard`.
- A `draft_send` with an origination date no longer deletes a draft that
  is also filed outside Drafts. It keeps the draft's flags and labels on the
  sent message, unless the server refuses them there.
- Repeating a `draft_send` with an origination date no longer sends the
  message twice when the server has dropped its record of the first send. If a
  cancelled send of the draft is listed and nothing says whether it stopped the
  message, `draft_send` and `draft_update` refuse with `Unsupported`.
- A `draft_send` no longer deletes an unsent draft and reports it sent when
  a sent message copied from another account or server is linked to the same
  draft id. For a message bifrost 0.2 sent that cannot be told from such a copy,
  `draft_send` and `draft_update` refuse with `Unsupported`.
- Repeating a `draft_send` reports what the first send was. It could report
  a scheduled message as sent, or the reverse.
- A draft send no longer retries an import conflict when the server also
  acknowledged the submission. A conflicting answer reports the accepted
  submission and leaves the draft alone.
- `SendRequest::message_id` is kept on a scheduled send without a Sent copy. It
  got another id.

- `draft_update` drops a DKIM signature, which the edit breaks, and the trace
  fields of an earlier delivery. A new From address also drops the stored
  `Sender`, and moves a receipt request from the old author to the new one.

#### Scheduled sends

- Cancelling a scheduled send returns one draft, not two, when the draft it
  was sent from could not be removed at the time. A cancel that cannot remove it
  either reports `Unconfirmed`, and `settle_sends` finishes later.
- A draft returned by a cancel can be scheduled and cancelled again without
  getting stuck in Drafts.
- A cancel that could not read the schedule first still returns the
  message to Drafts.
- Cancelling an immediate send whose move to Sent failed returns an editable
  draft. The message was stuck in Drafts.
- A scheduled message without a Sent copy that is cancelled in another
  mail client comes back as a draft with the next `settle_sends`. It was stuck
  in Drafts.
- `reschedule_send` leaves a schedule as it was when the server will not
  let the message be marked for it, or when another send of the same message
  stands in the way. It could cancel the send and leave the message stuck.
- `reschedule_send` no longer panics when the connection drops after the
  old schedule was cancelled. The message goes back to Drafts.
- `abandon_scheduled_send_claim` turns a stuck message without a Sent copy
  into an ordinary draft, and returns an `AbandonedClaim` instead of a `bool`.
  Offer it when a message refuses every change and its send is no longer
  listed. Warn that the message may already have gone out. Where it can, it also
  removes the draft the message was sent from, so that another device does not
  send that one.
- Scheduled sends work on Stalwart servers that count a waiting message as sent
  in their lists (0.14.0 and 0.15.5 do). `scheduled_sends_list` shows them, a
  move or delete of such a message is refused, and one without a Sent copy is
  no longer deleted before it goes out.
- `scheduled_sends_list` can return sends of an account and list the same
  account as skipped, when it could not find out whether there are more.

#### Contacts

- A contact whose card states its name only in parts shows that name.
- A contact with a district, a separator or an unknown part in an address no
  longer fails to read, nor the whole list or search page with it. A part
  without a field of its own shows in the street.
- A house number and a street name show as one line of an address's `street`,
  where the card says in which order they go. A second city, region, postcode
  or country shows beside the first.
- Emptying an address removes it. A new one with nothing in it is refused with
  the new `FieldConstraint::Empty`. A stored one that has no text, such as
  coordinates alone, no longer shows, and an edit leaves it.
- A job title without a company shows as an organization with an empty
  `company`, and is stored without one. A second job title at a company shows as
  an organization of its own. An organization with only units shows those.
- A role, such as leading a project, no longer shows as the job title, and
  editing the job title no longer overwrites it.
- Editing a contact keeps roles, extra notes and media, including photos
  stored as blobs. Clearing a note or photo URL removes only the one shown.
- Contact edits skip unchanged fields. Except for a move alone, they read
  the card first and fail with `ConcurrencyConflict` if contacts change
  before the write. Read the contact again and retry.

#### Calendars

- Creating a repeating event, or making an event repeat, works on calendar
  servers that only know the older `recurrenceRules` property, such as
  Cyrus 3.8. A server that knows neither form refuses with `Unsupported`.
- Replacing or clearing a recurrence no longer fails on servers that do not
  know `excludedDates`.
- Guests and organizers show on calendar servers that keep them in the older
  `sendTo` and `replyTo` properties, such as Cyrus 3.8 and 3.12. Inviting guests
  and answering invitations work there too.
- On another user's calendar, answering an invitation answers for that user
  instead of for the signed-in one. When the server does not show which address
  is theirs, the answer is refused with `Unsupported`, and a meeting created
  there with an organizer sends no invitations.
- Adding an attendee who is already on an event with details that cannot be
  shown is refused with `Unsupported`.
- Sending an event's unchanged times back in another spelling, such as `Z` or
  without the zone name, no longer changes its length or its zone. To move an
  event to UTC, name `Etc/UTC`. A rule and dates sent with a start that equals
  the stored one and names no zone are read in the event's zone.
- Sending unchanged times back with a personal change to a received invitation
  is no longer refused.
- An empty time zone name counts as no zone. Saving a guest list unchanged
  keeps a null guest name and avoids an unintended meeting update.

### bifrost-imap

#### Folders

- Set `ImapAccountConfig::folder_roles` to disable guesses per role or
  assign exact personal folder names in priority order. The same policy
  selects Sent, Drafts and Trash targets. `ImapAccountConfig::new` keeps the
  built-in name matching.
- Read the full decoded LIST name and the server's SPECIAL-USE declaration
  from `Container::imap`, independently of the effective role.
- An account with very many shared folders gets the user's rights on them. The
  question could time out for all of them at once.

#### Sending

- `draft_send` keeps the draft's flags and labels on the Sent copy, unless the
  server refuses them there.
- `draft_send` and `draft_discard` refuse a message that a JMAP account on the
  same mailbox holds for a scheduled send. Sending one made it go out twice.

#### Moving and deleting

- Moving a conversation to its current folder leaves it in place. IMAP could
  delete the originals when the server supplied the conversation ID.
- `move_thread` refuses a source folder that a conversation found by search is
  not in before it copies anything. It left copies in the target folder.
- Moving, copying or deleting a message that a JMAP account on the same mailbox
  holds for a scheduled send, or is changing the schedule of, is refused with
  `Unsupported`, and so is adding `\Deleted` to it. A deleted one still went
  out. Cancel the send over JMAP instead. `move_thread` and `delete_thread`
  leave such a message where it is, finish the rest of the conversation and
  return the refusal.
- Every move, copy and delete reads the messages' flags first. A message that is
  already gone reports `Skipped` instead of `Applied`.
- When a folder cannot be opened and a bulk change stops, the messages it had
  not reached are reported as `StoppedBeforeDispatch`, or with the same error
  when a retry can pass, as after a failed token refresh. They got no answer.

#### Flags

- Changing flags no longer removes the `$bifrost-` keywords that mark a message
  held for a scheduled send. A flag write that names one is refused, and
  `Message::flags` and `FlagsOnly` leave them out.
- Replacing a message's flags reads them first. If another client changes them
  in between, a server with CONDSTORE refuses the write as a
  `ConcurrencyConflict`. Without CONDSTORE the change goes out as an add and a
  remove, so two clients replacing flags at once can leave a mixture. A message
  the read finds gone reports `Skipped`.
- Invalid IMAP keywords fail before either half of a flag patch runs. Adding or
  removing `\Recent`, or naming `\*`, fails instead of being dropped from the
  request. A `FlagOp::Set` may still carry the `\Recent` you read.
- A flag patch that adds and removes the same flag under two names, such as
  `$seen` and `\Seen`, is refused.
- When a server refuses a guarded flag change for some messages only, the ones
  it changed are reported as changed. They were reported as failed.

### bifrost-google

- Gmail now lists attachments delivered in the message itself and keeps
  them when you edit a draft.
- Editing a Gmail draft changes only what the `DraftPatch` names. A new subject
  leaves the body as it was stored, with files between texts, pictures inside
  their HTML and a signature. Fields bifrost doesn't know, such as `Sensitivity`
  or a receipt request, stay on every edit. So does an address list that doesn't
  parse, which made every save fail.
- Editing the body of a Gmail draft copies its files as stored. A text file lost
  its charset.
- A new `attachments_inline` list on a Gmail draft leaves the text and the files
  that are in both lists alone. A broken file can be taken out of a draft.
- A Gmail draft save no longer downloads the attachments one by one, and damaged
  content stops only an edit that would write it again. The error is then
  `Unsupported(DataRepresentation)`. An empty `DraftPatch` writes nothing.
- A new From address on a Gmail draft drops the stored `Sender`, and moves a
  receipt request from the old author to the new one.
- `draft_update` no longer repeats a write whose answer was lost. The repeat
  could overwrite what another client saved in the draft meanwhile. The error
  asks for the draft to be checked.
- `draft_discard` on Gmail succeeds for a draft that was deleted or sent
  elsewhere, where it reported `NotFound`.
- A Gmail part that is named only in its own header is listed as a file. A text
  part like that was shown as part of the message.
- Text that Gmail keeps apart from the message, under an attachment id, is
  fetched and shown. It was missing, and the message was marked `incomplete`.
  Reading such a message takes one more request per part, and fails if that
  request fails in a way a retry can fix.
- Where Gmail keeps a file no longer matters for how it is listed. A picture that
  the HTML shows is `inline` without a disposition. Pictures of an HTML version
  that is not shown, and an invitation that is one more version of the text, are
  not listed. Attachments come in the order of the message.
- A message forwarded as an attachment is one file. Files inside it that have an
  attachment id were listed beside it.
- A Gmail answer about another message or thread than the one asked for fails
  with `Protocol(ContractViolation)`. Its content could show under the wrong
  message.
- A contact shows the name you saved for it, not one from the person's Google
  profile, in whatever order Google sends them.
- A contact's `notes` is the note you saved, not text from the person's Google
  profile. An unchanged note is left alone, and correcting a word in a formatted
  (HTML) note keeps the formatting.
- Editing a contact no longer copies entries of the person's Google profile into
  it.
- A job title without a company shows as an organization with an empty
  `company`. An organization sent with nothing in it is removed.
- A PO box and an extended address, such as a suite, show as lines of an
  address's `street` before the street itself, and an edit keeps each in its
  place. An address sent with nothing in it is removed.
- An error about one event names that event as its scope instead of the whole
  calendar.

### bifrost-graph

- A message or draft with only plain text is sent and saved with its text. A send
  went out empty, as did a draft update that set the text and cleared the HTML.
- `draft_update` refuses with `Unsupported(RequestShape)` to clear one body form
  while the other is `None`. It emptied a draft stored in the other form, such
  as an HTML draft when the `None` it reads with as `body_text` was sent back as
  a clear. Nothing of the update is saved.
- `draft_update` no longer repeats a write whose answer was lost. The repeat
  could overwrite what another client saved in the draft meanwhile. The error
  asks for the draft to be checked, and so does a failure after part of the
  update was saved, which could advise to send the whole update again.
- `draft_update` and `draft_discard` take the handle that a failed
  `send_message` names its draft by when Graph returned no id. Only `draft_send`
  did. `DraftUpdated::draft` is then the draft's own handle.
- `draft_discard` refuses a message that is waiting to be sent with
  `Unsupported(RequestShape)`, as JMAP and IMAP do. It stopped the send without
  saying so. Use `cancel_scheduled_send` to stop one. A message that is no longer
  a draft is refused too, and one already in Deleted Items is left there.
- `draft_discard` succeeds for a draft that no longer exists, where it reported
  `NotFound`.
- A draft that Graph does not list yet, looked up by the handle of a failed
  `send_message`, is a `ConcurrencyConflict` that you can retry with the same
  handle. It was a permanent `Protocol(ContractViolation)`. Limit the retries:
  a draft that was never created is never found.
- The Graph code `ErrorAccessDenied` is read as `GraphSignal::AccessDenied`, so an
  answer with it is a permission error whatever its HTTP status. With a 404 it
  could pass for a message that is gone.
- A message version that Graph states as empty, `*` or without quotes is no
  longer used to guard a change or reported as a version. The change key is used
  when there is one. A failed read of one message drops the version kept for it.
- `cancel_scheduled_send` puts the message back in Drafts and reports
  `Withdrawn` when Exchange deleted it well before it was due. Otherwise
  `CancelSendReceipt::WithdrawalUnconfirmed` says what became of the draft.
- `reschedule_send` works on messages Exchange already holds. It returns a new
  handle, and the old one stops working.
- `scheduled_sends_list` lists the queued sends of your own and each
  configured shared mailbox.
- Saving a contact nobody edited writes nothing, and moving one with unchanged
  fields only moves it. An unchanged save with an `expected_version` is a
  `ConcurrencyConflict` when the server's version differs.
- A contact's department shows in `units`, also in public folders. Keep the `id`
  of the organization on the row you send back, so a department someone else
  added meanwhile stays.
- An empty job, note or address no longer shows. An empty company, department or
  title sent back clears that field.
- Editing or moving a contact fails with `Protocol(MissingField)` before the
  write when Graph states a malformed ETag for it. It could overwrite a newer
  version.
- An answer about another contact than the one asked for fails with
  `Protocol(ContractViolation)`. It could show under the wrong contact, or
  supply the version for an edit or a delete.

### bifrost-caldav

- An invitation to one occurrence of a series can be answered under the id it is
  listed with, where the server sends the reply. That id was always refused.
- An RSVP by a user invited to one occurrence of a series no longer answers for
  the entire series. Where the server does not send the reply itself, it is
  refused with `Unsupported`.
- Answering an invitation with the answer it already holds writes nothing to
  the event. A reply the client sends itself is still sent.
- Saving an event nobody edited writes nothing, and moving one with unchanged
  fields only moves it. An unchanged save in place with an `expected_version`
  is a `ConcurrencyConflict` when the server's version differs, and
  `Unsupported` when the server states no strong one.
- An update keeps the stored line of every field sent back unchanged. A series
  with edited occurrences can be saved with its schedule sent back unchanged,
  where that was `Unsupported`.
- A parameter without a value (`X-FOO;BAR:x`) no longer makes the whole event
  unreadable. It reads as empty, and an update keeps the line as it was.
- A `TZID` with an empty value reads as no time zone instead of an empty name.
- A resource with multiple master events or a nested or unfinished VEVENT
  fails to read. This prevents edits to the wrong meeting and keeps a
  truncated cancellation from restoring a meeting.
- `is_default` stays on the calendar that calls without a calendar go to, even
  when the server changes the listing order. If that calendar is gone, no other
  gets the flag.
- An empty privilege set marks a calendar read-only. Privileges for other users
  no longer affect the calendar's write flags.

### bifrost-carddav

- Saving a contact nobody edited writes nothing, and moving one with unchanged
  fields only moves it. An unchanged save in place with an `expected_version`
  is a `ConcurrencyConflict` when the server's version differs, and
  `Unsupported` when the server states no strong one.
- Renaming a contact also updates the structured name other clients show and
  sort by, and clearing the name clears it.
- A contact whose display name is only spaces shows the name from its
  structured name, as does one with an empty structured name after a filled
  one.
- Editing an organization or job title keeps the labels, languages and empty
  company or department parts that other clients stored with it.
- A job title stored ahead of its company shows as one organization, not as one
  without a name and one without a title. Company and title are matched within
  their vCard group, whatever stands between them.
- Changing or clearing the note leaves the contact's other notes, so an earlier
  one can show after a clear. A change is a `ConcurrencyConflict` when the note
  was rewritten or removed since, or when another note would hide the new text.
- An assistant's card inside an old vCard (`AGENT:`) no longer shows as the
  contact's name, phones and emails, and editing the contact no longer deletes
  it.
- Old vCards that name an encoding without `ENCODING=` (`PHOTO;BASE64:`,
  `NOTE;QUOTED-PRINTABLE:`) show their photo and text, and the encoding no
  longer appears as a label.
- Encoded line breaks in old vCards read as LF, not CRLF.
- Editing a contact stored as vCard 2.1 writes the preference, photo, link and
  text in 2.1 form, so older clients can read them.
- Editing a card whose last note is a cut-off quoted-printable one no longer
  loses the end of the card or the edit.
- A photo link is read as `photo_url` even when the card marks it as binary.
- A contact update with an empty photo is refused. Send `Some(None)` to remove
  the photo.
- The default address book flag follows the destination for new contacts
  even when the server changes the listing order. If that book is gone, no other
  gets the flag.
- An empty privilege set marks an address book read-only. Privileges for
  other users no longer affect the book's write flags.

### bifrost-caldav and bifrost-carddav

- When a saved cursor contains two URL spellings for one event or contact,
  polling now reports one of the two ids deleted and keeps the other. It could
  report the id it kept, or leave a copy that no later poll removed.

### bifrost-mime

- `select_body` no longer takes text from a multipart sent as an attachment or
  from a resource of the HTML. That text is listed as an attachment. Images of
  an HTML version that isn't shown are no longer listed.
- A file that a sender put inside the `multipart/alternative` of the text and
  HTML is listed as an attachment. It was missing.
- Several bodies in one mail, such as a gateway's notice and the original below
  it, are one body. `DecodedBody::html` has them all when one of them is HTML,
  and `DecodedBody::text` when all of them have plain text. The byte limits
  bound each of the two as a whole.
- `select_sections` returns the body for an editor that writes it back.
- `FieldEdit` says which header fields an edit of a stored draft drops.
- A file whose `Content-Disposition` names nothing usable, such as `/`, takes the
  name in its `Content-Type`.
- `DecodedBody::incomplete` says whether some of the message may be missing or
  wrong, and `DecodedAttachment::damaged` the same of one file.
- `ConflictingTransferEncoding` is no longer reported for labels that decode
  alike, such as `7bit` and `8bit`, nor `FoldedTransferEncoding` for the signed
  fields listed in a DKIM signature.
- `Defect::UndecodableText` reports text with bytes that are invalid in its
  charset.
- `PartBody::External` stands for a part whose bytes a provider keeps elsewhere,
  in a tree you build yourself. `missing_body_mut` and `missing_sections_mut`
  say which ones to load as text, and `Defect::MissingBody` reports that one was
  not. Put `PartBody::Unavailable` where the bytes cannot be had.
- When nothing is left of the newest version of the text, an older one is shown
  with `incomplete` set. An HTML reader saw a blank mail.
- Inspect defects, transfer recovery, header separation, multipart closure
  and the original media type on each `MimePart`. Struct literals need
  `defects`, `decoded_len` and `original_content_type`.
- Set `MimeLimits::opaque_rfc822` to keep forwarded messages as files.
  The default still parses them. Large messages take less memory to parse.
- Correct padding no longer reports malformed base64. A missing multipart
  close reports `UnclosedMultipart`. `Truncated` means the input byte limit.
- A quoted-printable message no longer loses the space before a wrapped line,
  which joined two words. Spaces that a relay added after a wrapped line no
  longer break it in two.

### bifrost-smtp

- Ask `Error::phase` which step of the session failed, to tell a refused
  login from a refused message whatever code the server used.
- A username or password that the login method cannot use is
  `ErrorKind::CredentialUnusable`, or ask `Error::is_credential_unusable`.
  Previously, PLAIN sent empty usernames and passwords to the server, and SCRAM
  sent usernames that were empty after preparation. Other preparation failures
  returned `InvalidInput`.
- With `serde`, an `Address` object with `user` and `domain` fields now
  loads from an owned JSON value or a reader.

### bifrost-sasl

- PLAIN rejects an empty authentication identity or password locally. SCRAM
  rejects a username that is empty after SASLprep. Both return `InvalidCredential`.
- An OAuth identity or token with a character that breaks the framing returns
  `InvalidOAuthField`, and a bad SCRAM nonce `InvalidNonce`. Both were
  `InvalidCredential`, which now only covers the fields of a password login.
- OAUTHBEARER omits the optional authorization identity when you pass an empty
  string, so the server uses the identity associated with the token.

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
