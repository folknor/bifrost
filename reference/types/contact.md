# Contacts

This page covers how a display name edit treats a structured name. The
contact types are in `crates/types/src/contact.rs`, and the rule is in
`contact/name.rs`.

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
