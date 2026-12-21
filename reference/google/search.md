# Gmail search and filters

This page covers how the shared `SearchRequest` tree and stored filter rules
become Gmail query strings, how search pages and their cursors work, and how
Gmail filters map to typed rules. Search and stored filters share one encoder,
`account/query.rs`; the public predicate types stay separate, and search
predicates adapt to filter conditions before encoding.

## Search requests

Thread-shaped search uses `users.threads.list` and message-shaped search uses
`users.messages.list`. Both send `includeSpamTrash=true`, so search sees the
same Spam and Trash containers that history changes name; the inventory walk
uses the same `mail_list_query` builder. Each call requests one provider page
and returns its `nextPageToken`, so it resumes at a page boundary.

`provider_query` passes Gmail operators such as `larger:5M` through. Alone it
is the whole `q`, trimmed and otherwise sent as typed (whitespace-only is
absent). Beside a structured filter it becomes a `SearchFilter::ProviderQuery`
leaf, parenthesised inside the tree.

## Raw expression screen

A `ProviderQuery` leaf is `Request(Malformed)` when blank or when it fails the
shared `embeddable_raw_query` screen in bifrost-types under Gmail's delimiter
pairs: `()` and `{}` nest on one stack outside double quotes, quotes close, and
no backslash appears, since no escape grammar is modelled. The screen keeps the
text from closing a group or quote it didn't open; it doesn't prove the text a
well-formed Gmail expression.

## Operand rules

The encoder renders each predicate as follows:

| Predicate | Gmail query |
|---|---|
| Blank `From`, `To`, `Subject`, `Body`, `In` or `Labeled` | `Request(Malformed)`, judged on the tree as written, before folding |
| A value that would lex as syntax (colon, leading `-` or `+`, bare `OR` or `AND`) | Quoted, in every field, so `Body("in:trash")` is a phrase |
| `Labeled`, or `In` with any id but Archive | The `labelIds` list parameter where [hoisted](#label-ids), otherwise a [Gmail query operator](#label-ids) |
| `Attachment(Any)` | `has:attachment` |
| `Attachment(Name)` | `filename:` (name or extension, word matching); blank is `Request(Malformed)` |
| `Attachment(MediaType)` | `Unsupported`: `filename:application/pdf` would be a filename search |

A blank operand would render as a valueless operator such as `subject:`, which
Gmail gives no meaning, and folding it to "every message" could widen a rule
that moves or deletes mail. A rule listed from Gmail with a blank criterion is
read back unchanged, so recreating it is refused.

### Label ids

Gmail documents `label:` as taking a label's display name, while the shared
types carry label ids; the documented id form is the `labelIds` list
parameter. Search therefore sends every label a match must carry (a positive
conjunct at the top of the tree, through nested `And`s, after constants fold)
as repeated `labelIds`, with known system and category ids in Gmail's
upper-case spelling and user ids as given. A user who opens a label and
searches in it expects that label's mail, whatever it is named.

- Message search hoists every such label; `labelIds` and the residual `q`
  restrict the same message. A raw query leaf keeps its group even when it is
  all of `q`; a label-only search sends no `q`. A hoisted label is true
  wherever else the tree names it, and the residual folds again, so
  `And(L, Not(L))` matches nothing rather than leaving `-label:L` to a second
  reading of the id.
- Thread search hoists only a search that is exactly one label. A thread's
  labels are the union of its messages', and Gmail does not say whether
  `labelIds` and `q` must hold of one message, so any other thread search
  keeps its whole query in `q`.
- Archive is a predicate, not a label, and is never hoisted.

Labels under `Or` or `Not`, in mixed thread searches, and in stored rules use
query operators. Inbox, Sent, Draft, Trash and Spam use `in:`. Starred, Unread
and Important use `is:`. The five inbox category labels use `category:`,
with `CATEGORY_PERSONAL` rendered as `category:primary`. These operators
follow [Gmail's search vocabulary](https://support.google.com/mail/answer/7190)
so a search or rule can name the same states and categories Gmail displays.
The mappings recognize system ids case-insensitively.

### Label names in query text

For any other structured label in query text, the encoder looks up the id
and writes `label:` with the display name. Both
[messages.list](https://developers.google.com/workspace/gmail/api/reference/rest/v1/users.messages/list)
and [filter criteria](https://developers.google.com/workspace/gmail/api/reference/rest/v1/users.settings.filters)
use Gmail search syntax. Only the list parameter takes ids.

Search resolves names after folding and hoisting. Each page that needs a name
forces one `labels.list` through the shared scope cache. Filter validation,
creation and listing also refresh once per call when they need names. The
ordinary five-minute snapshot can stay in use indefinitely on refresh failure.
A stale name under negation could match every message, so these calls
propagate refresh errors even with a warm cache. A lost lookup before filter
creation permits retry because the POST hasn't started. Searches with only hoisted
labels, native operators or raw text skip the lookup.

Gmail Help shows label names and quoted phrases but gives no full escape
grammar. The encoder follows the Gmail convention of replacing each ASCII
space and path slash with a hyphen. It preserves case and quotes punctuation
such as braces and colons, leading signs, keywords and non-ASCII text.
It refuses double quotes, backslashes, control characters, blank names and
outer whitespace that the term encoder would trim. Gmail reserves
`label:encryptedmail` for client-side encryption.

Interactive search and saved rules both refuse missing ids and ambiguous
spellings. The comparison uses Unicode lowercase after substitution and
checks exact legacy ids too. An Outlook user expects a search to exclude
exactly the selected label, even under negation. A destructive filter must
never choose between `a b`, `a/b` and `a-b`. Validation reports a diagnostic,
and creation checks again before posting. Raw provider text remains under
the caller's control.

Live Gmail matching of quoted names, punctuation, Unicode and nested paths
remains unverified. Gmail offers no atomic check between lookup and use,
and no stable label binding for a stored query. Changes after the lookup
can affect server-side matching.

### Body matching

The shared contract lets a provider widen `Body` to message text. Gmail has no
body-only operator, so search and stored rules send `Body` as a free-text term,
which also matches headers such as the subject. A subject-only hit can appear
in results or trigger a rule, and `Not(Body(...))` excludes it. This follows
Gmail's own message-text search and keeps body search available on Gmail.

## Date bounds

Date bounds use Unix seconds, keeping time of day without timezone-dependent
date reading. Fractional bounds round by Boolean polarity: outward (`after`
floors, `before` ceils) when asserted, inward beneath an odd number of `Not`s,
so rounding never drops a real match of the whole query. Only bounds Gmail
can't represent (pre-epoch, or past signed Unix seconds) are
`Request(Malformed)`. Stored negations compile into `query` with their
polarity rather than putting a positive child in `negatedQuery`.

## Constants and grouping

An unbounded `DateRange` and an empty `And` are true; an empty `Or` is false.
Constants fold through the tree before rendering. A fully constant query uses
`has:attachment` paired with its complement (OR for true, AND for false), so it
composes with provider terms without changing the mailbox scope. An unfolded
constant or empty fragment is refused as `Request(Malformed)` rather than
emitting empty groups or operands.

Gmail binds OR tighter than juxtaposition (`a b OR c` is `a AND (b OR c)`), so
every `Or` operand is parenthesised, `((x) OR (y))`; a two-sided date range, the
Archive container and an `And` are several terms.

## Stored filters

Gmail filters map to typed rules, with list, create and delete plus
validation. Direct criteria (`from`, `to`, `subject`, attachment, size)
map to typed conditions. Writes refuse names, disabled rules, stop-processing
and unstorable actions. Move and
delete actions use the [relocation rule](mail.md#relocation-rule). Stored
filters keep their native criteria fields, routing query fallbacks through the
same encoder.

`To`, `Cc` and `Recipient` all collapse into `criteria.to` on write, since
Gmail's `to` matches every recipient field, and `criteria.to` reads back as
`Recipient`. A created `To` filter therefore lists as `Recipient`, which a
create-then-compare consumer must expect.

A raw `ProviderExpression` that fills its whole native field (the only `query`
fragment, or the only negated raw expression, which becomes `negatedQuery`) is
sent as written, so a filter listed from Gmail recreates as read, even one
whose escaped quotes the screen refuses. Composed with another fragment or
nested in a group, it passes the [screen](#raw-expression-screen) and is
parenthesised: criteria join fragments with spaces, so `"invoice` and
`urgent"` would merge into one phrase. Expressions the encoder builds itself
(`filename:`, `label:`) are not screened, since its own escaped quote would
fail.

### Reading stored labels

The reader recognizes label terms in `query` and `negatedQuery`, including
conjunctions, grouped alternatives and negation. A unique legacy id or
encoded name becomes `InContainer` with the stable id. Bare `Label_123`
remains an id even after deletion. The writer quotes a name of that form.
Unknown, ambiguous or unrecognized expressions stay intact as Gmail
`ProviderExpression` text so you can inspect the original criterion.

An open account remembers the first binding of each recognized token per
filter on creation or listing. A missing name or a name now bound to another
id leaves the expression native. An Outlook user expects a renamed folder
to stay distinct from a new folder with its former name. Gmail stores no
original id alongside the name, so reuse before first observation or across
account reopenings cannot be detected. Listing doesn't repair rules on Gmail.

## Search cursors

Thread and message search bind the exact selection the token was issued for,
the `labelIds` list and the `q` (empty when none was sent), length-prefixed so
no `q` can pass for a label list, inside the [page cursor
envelope](account.md#caller-owned-page-cursors). `search` compiles the plan
once, checks a resumed cursor against it, sends it and binds the next cursor
to it. A mismatch is `invalid_page_cursor`: Gmail doesn't define a
`pageToken` sent with another selection, and a user who changes a query
expects fresh results. Two requests compiling to the same selection continue
each other, and `limit` is not bound. Any change to the encoder's output therefore invalidates cursors minted
for the old string, and the caller restarts.

Message-list search reads the typed wire response.
