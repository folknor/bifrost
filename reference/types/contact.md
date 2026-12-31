# Contacts

This page covers how an edit treats what a contact stores beyond the shared
fields: the parts of its name, and the entries of its lists. The contact types
are in `crates/types/src/contact.rs`, and the rules are in `contact/name.rs`
and `contact/entries.rs`.

## Renaming a contact

`ContactCard` and `ContactPatch` have one `display_name`, while vCard,
JSContact and Google People store parts. `contact::name::edit` decides which
parts a new name touches, so CardDAV, JMAP and Google give the same answer.
Each provider keeps its own wire form. Graph takes a display name directly and
doesn't use the rule.

A display name can be a company, a department or a person in any name order, so
it is never split into guessed parts. An Outlook user who corrects a surname
expects the middle name and title to stay, and one who edits a phone number
expects the name to stay as it is. The first of these that fits applies:

1. A name of `None`, or empty or only spaces, clears the name. The provider
   handles this before the rule runs.
2. The name the contact already shows changes nothing.
3. A name the parts already spell keeps the parts: "Ada Lovelace", the filing
   form "Lovelace, Ada", or the spelling the provider states. So does a change
   of spacing alone.
4. A name that shows every part the old one did, in the same order, and adds
   stored parts it left out, such as a hidden middle name, keeps the parts. Both
   names have to fit the parts in exactly one way. A new name that shows a
   hidden part and drops a shown one, or fits the parts in several ways, is
   written undivided, since a correction could store a hidden part twice.
5. A change inside one part changes that part alone, by the rules below.
6. Any other name is written undivided.

A one-part change has to be certain:

- The old display name shows the whole given and family name and fits the parts
  in exactly one way. A middle name, title or suffix can be hidden, each on its
  own.
- The new text has the same number of words, with the same commas around them.
  A part or a new word with a comma inside is not edited this way.
- Removed words leave the part, or are a whole middle name, title, suffix or
  second surname. The only given or family name can't be removed.
- Parts the display name did not show stay, since replacing one word is usually
  a correction.

A provider that states the order and separators of a name passes them as
`NameSegment`s. When they spell the shown name, the change is found between the
separators instead of between words, so "Jean-Pierre" and a name written without
spaces divide where the server says. If more than one part could have changed,
the name is written undivided. Text of an unknown kind is never edited.

## Editing a list

An email, phone, address or organization row shows less than the server holds:
one label where there can be several, and nothing of a client's own label or a
country code. An Outlook user who corrects a number expects the rest of it to
stay. One who deletes a number and adds another expects nothing of the old one
on the new. Both send the same visible rows, so a read gives each row an `id`.

| Row in the patch | Meaning |
|---|---|
| `id` as read | Edit that entry and keep what the row doesn't show |
| `id: None` | A new entry |
| Missing | The entry is removed |

To edit a contact, change the rows a read returned and send the whole list
back. Rows built without ids are all new, so the entries they replace lose
their hidden details. `ContactCreate` ignores ids.

Graph uses a list id only for its [single organization](../graph/calendar-contacts.md).
It records what the form showed in each field. A row without that id
replaces the whole job.

JMAP, Google and CardDAV use these rules for list ids:

- **An unchanged list writes nothing.** JMAP and Google keep no order, so the
  order alone is no change there. Equal rows whose ids changed places are an
  edit. A list without a single id that equals the one shown is unchanged too,
  so a caller that drops the ids doesn't lose details by echoing a form. So is
  one whose outdated ids stand on rows the contact shows already, which is what
  the same update made twice looks like.
- **An id that names nothing** belongs to an entry whose text changed since the
  read, by another client or by this update made before. The row takes the
  entry that shows the same value, if exactly one does and no id claims it.
  Otherwise it is a new entry. It is never matched by label or position.
  `expected_version` is what detects a stale edit.
- **Two rows with one id**: the one that still shows the entry edits it, and
  the other is new.
- **Entries the reader skips**, such as an email without an address, stay.
- **Read-only entries** (`ContactEntryId::is_read_only`) are shown but not the
  contact's to change: one from a linked Google profile, or a vCard line marked
  `DERIVED`. A list without one leaves it, and a changed one is stored as an
  entry of the contact beside it. A form can lock the row.

What an edit does to the details of its entry:

- **Preference.** Ranks the user wasn't shown stay while they read as the
  submitted flags. A new primary gets rank 1 and the others follow in their
  order. Without a primary there are no ranks, because any rank reads as one.
- **Address parts.** What describes a changed part goes with it: coordinates
  with any part, the time zone with the locality, region or country, and the
  country code with the country.
- **Formatted address.** A `formatted` text sent back as read beside changed
  parts is the rendering of the old ones, so it is dropped, also when no part is
  left: a user who emptied them all expects the address gone. An empty part is
  an absent one. The id carries what the read showed, so the answer is the same
  when the update is repeated.
- **Street lines** keep the kind of part they were (`pair_lines`). This is best
  effort, because the shared street is plain lines. Lines match in order, then
  in any order, and one line in the place of one other is a correction of it.
  Any other line has no known kind.

## Companies and units

`ContactOrganization.company` holds only the company. `units` lists its
divisions in order, outermost first. A semicolon is text in either field.
Keep the empty company of a job with just a department or title. An Outlook
user who deletes the company expects the department to stay a department.

CardDAV and JMAP store an ordered list. Graph and Google each store one
`department` per organization, the unit that isn't empty. More than one such
unit fails the whole create or
update before I/O. `Organizations` with `MaxItems` of 1 and
`slot: Some(ContactSlot::Department)` names the offending rows by index.
Graph also limits the contact to one organization. That violation has
`slot: None`, so a form can explain both limits at once.

## Editing the shown note

`ContactCard.notes` holds one `ContactNote` or `None`. A read gives the note
a `ContactEntryId`. Lock the field when `id.is_read_only()`. A create takes
`ContactNote::new(text)` or a copied note and ignores the id.

| `ContactPatch.notes` | Effect |
|---|---|
| `None` | Leave every note alone |
| `Some(ContactNoteEdit::Set(note))` | Edit the note by id |
| `Some(ContactNoteEdit::Clear(id))` | Clear only the note with that id |

Keep the id while you edit `note.text`. A `Set` with an id and an empty text
clears that note, since a user who empties the box expects it gone, so a form
can send back what it holds. `ContactNoteEdit::text` answers `None` for it, and
a provider that reads the edit through `id` and `text` needs no rule of its own.

A `Set` without an id writes the note the contact shows now, or creates one. Use
it for a new note, and send no edit if that is empty: without an id there is
nothing to say which note to remove, and providers differ on what they do.

On CardDAV and JMAP, clearing a missing note does nothing. An Outlook user
retrying a save expects any other note to survive, even if it now appears
first. Google and Graph have one slot each. The id names the slot on that
contact and records the text shown, so a note sent back as read is left alone
even if it was rewritten since, and clearing a rewritten note gives
`ConcurrencyConflict`. A changed note replaces what is there: use
`expected_version` to detect that. A different contact's slot id gives
`ConcurrencyConflict`.
