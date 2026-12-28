//! The components of a JSContact address (RFC 9553 section 2.5.1) as the
//! fields of the shared one, and what an edit of those does to them.
//!
//! The reader and the writer both take an address apart with [`Pieces::read`],
//! so a line the user corrects is the one they saw.

use bifrost_types::ContactAddress;
use bifrost_types::contact::entries::{pair_lines, without_empty_parts};
use serde_json::{Map, Value, json};

use super::merge::set;

/// Between the texts of a field that several components share.
const LISTED: &str = ", ";

pub(super) fn component(kind: &str, value: &str) -> Value {
    json!({"@type": "AddressComponent", "kind": kind, "value": value})
}

/// The kinds with a shared field of their own.
fn scalars(address: &ContactAddress) -> [(&'static str, Option<&str>); 4] {
    [
        ("locality", address.locality.as_deref()),
        ("region", address.region.as_deref()),
        ("postcode", address.postal_code.as_deref()),
        ("country", address.country.as_deref()),
    ]
}

fn is_scalar(component: &Value) -> bool {
    ["locality", "region", "postcode", "country"]
        .iter()
        .any(|kind| component["kind"] == *kind)
}

/// Text between two parts of an ordered address, and no part itself.
fn is_separator(component: &Value) -> bool {
    component["kind"] == "separator"
}

fn text(component: &Value) -> Option<&str> {
    component["value"].as_str().filter(|text| !text.is_empty())
}

/// Whether the component is a street line, or a part of one. That is every one
/// with a text and without a field of its own: also a district, or a kind this
/// crate doesn't know. An Outlook user writes those between the street and the
/// city, and an address without one, or no contact at all, is worse than a
/// line of an unusual kind.
fn is_street(component: &Value) -> bool {
    !is_scalar(component) && !is_separator(component) && text(component).is_some()
}

fn breaks_line(separator: &str) -> bool {
    separator.contains(['\n', '\r'])
}

/// The components of one street line with the separators between them, or one
/// other component.
#[derive(Clone)]
struct Piece {
    components: Vec<Value>,
    line: Option<String>,
    /// Where the text of each component of a street line is in it: the index
    /// of the component, and the start and end of the text.
    spans: Vec<(usize, usize, usize)>,
}

impl Piece {
    fn new(component: Value) -> Self {
        let line = text(&component)
            .filter(|_| is_street(&component))
            .map(str::to_string);
        Self {
            spans: line.iter().map(|line| (0, 0, line.len())).collect(),
            line,
            components: vec![component],
        }
    }

    fn append(&mut self, separators: Vec<Value>, between: &str, component: Value) {
        let (Some(line), Some(text)) = (&mut self.line, text(&component)) else {
            return;
        };
        line.push_str(between);
        self.components.extend(separators);
        self.spans
            .push((self.components.len(), line.len(), line.len() + text.len()));
        line.push_str(text);
        self.components.push(component);
    }

    /// The piece with the text `new`. In a line of several components the one
    /// that alone can hold the whole change takes it. Where none or several
    /// can, nothing says which part the user meant, and the line is written
    /// undivided.
    fn respelled(mut self, new: &str) -> Self {
        let line = self.line.take().unwrap_or_default();
        self.line = Some(new.to_string());
        if line == new {
            return self;
        }
        let texts = self.spans.iter().map(|(_, start, end)| (*start, *end));
        if let Some((index, text)) = absorbed(&line, texts, new) {
            let changed = &mut self.components[self.spans[index].0];
            *changed = with_text(changed.take(), text);
        } else {
            self.components = vec![component("name", new)];
        }
        self
    }

    fn only(&self) -> &Value {
        &self.components[0]
    }
}

/// Which of the `texts` in `line`, given by where they start and end, alone can
/// hold the change to `new`, and what it becomes. `None` where none or several
/// can.
fn absorbed<'a>(
    line: &str,
    texts: impl Iterator<Item = (usize, usize)>,
    new: &'a str,
) -> Option<(usize, &'a str)> {
    let mut changes = texts.enumerate().filter_map(|(index, (start, end))| {
        let text = new
            .strip_prefix(&line[..start])?
            .strip_suffix(&line[end..])?;
        (!text.trim().is_empty()).then_some((index, text))
    });
    changes.next().filter(|_| changes.next().is_none())
}

/// An address taken apart.
pub(super) struct Pieces {
    ordered: bool,
    /// The separator where the address states none.
    between: String,
    pieces: Vec<Piece>,
    /// The separators ahead of each piece, and last those after them all.
    gaps: Vec<Vec<Value>>,
}

/// What stands between two parts with the separators `gap`.
fn spelled(gap: &[Value], between: &str) -> String {
    if gap.is_empty() {
        return between.to_string();
    }
    gap.iter()
        .filter_map(|separator| separator["value"].as_str())
        .collect()
}

impl Pieces {
    /// Neighbouring street components of an ordered address are one line, as
    /// "12" and "Main" are to an Outlook user, unless a line break separates
    /// them. An address in no order doesn't say what belongs together.
    pub(super) fn read(address: &Map<String, Value>) -> Self {
        let ordered = address.get("isOrdered") == Some(&Value::Bool(true));
        let between = address
            .get("defaultSeparator")
            .and_then(Value::as_str)
            .unwrap_or(" ")
            .to_string();
        let mut pieces: Vec<Piece> = Vec::new();
        let mut gaps = vec![Vec::new()];
        let components = address.get("components").and_then(Value::as_array);
        for component in components.into_iter().flatten().cloned() {
            let gap = gaps.last_mut().expect("one more gap than pieces");
            if is_separator(&component) {
                gap.push(component);
                continue;
            }
            let stated = spelled(gap, &between);
            if let Some(piece) = pieces.last_mut().filter(|piece| {
                ordered && piece.line.is_some() && is_street(&component) && !breaks_line(&stated)
            }) {
                piece.append(std::mem::take(gap), &stated, component);
            } else {
                pieces.push(Piece::new(component));
                gaps.push(Vec::new());
            }
        }
        Self {
            ordered,
            between,
            pieces,
            gaps,
        }
    }

    pub(super) fn street(&self) -> Vec<String> {
        self.pieces
            .iter()
            .filter_map(|piece| piece.line.clone())
            .collect()
    }

    /// The text of a kind with a field of its own. A second city shows beside
    /// the first.
    pub(super) fn scalar(&self, kind: &str) -> Option<String> {
        let texts = self
            .pieces
            .iter()
            .filter(|piece| piece.only()["kind"] == kind)
            .filter_map(|piece| text(piece.only()))
            .collect::<Vec<_>>();
        (!texts.is_empty()).then(|| texts.join(LISTED))
    }
}

/// A new address.
pub(super) fn value(address: &ContactAddress) -> Value {
    let address = without_empty_parts(address.clone());
    let components = address
        .street
        .iter()
        .map(|line| component("name", line))
        .chain(
            scalars(&address)
                .into_iter()
                .filter_map(|(kind, value)| Some(component(kind, value?))),
        )
        .collect::<Vec<_>>();
    let mut object = json!({"@type": "Address"});
    if let Some(kind) = &address.kind {
        object["contexts"] = json!({ kind: true });
    }
    if let Some(full) = &address.formatted {
        object["full"] = json!(full);
    }
    if !components.is_empty() {
        object["components"] = json!(components);
        object["isOrdered"] = json!(false);
    }
    object
}

/// A piece, and where it stood among those of the stored address.
type Part = (Option<usize>, Piece);

/// Put each separator back between the two parts it was written for. Beside
/// another part it would say something nobody wrote: the hyphen between a block
/// and a number does not join the block to the street name. Where two parts
/// changed places, a space still fits, and the " #" ahead of an apartment does
/// not. Elsewhere `defaultSeparator` applies, but for two street lines, which
/// only a line break keeps apart.
fn separated(parts: Vec<Part>, stored: &Pieces) -> Vec<Value> {
    let gaps = &stored.gaps;
    let end = gaps.len() - 1;
    let last = parts.len();
    let mut out = Vec::new();
    // Counted from 1, with the start of the address as 0.
    let mut before = Some(0);
    let mut after_line = false;
    for (index, (origin, piece)) in parts.into_iter().enumerate() {
        let origin = origin.map(|origin| origin + 1);
        let mut gap = Vec::new();
        if let Some((before, origin)) = before.zip(origin) {
            if before + 1 == origin {
                gap.clone_from(&gaps[before]);
            } else if origin + 1 == before {
                let blank = |separator: &Value| {
                    separator["value"]
                        .as_str()
                        .is_some_and(|text| text.trim().is_empty())
                };
                if gaps[origin].iter().all(blank) {
                    gap.clone_from(&gaps[origin]);
                }
            }
        }
        if stored.ordered
            && after_line
            && piece.line.is_some()
            && !breaks_line(&spelled(&gap, &stored.between))
        {
            gap = vec![component("separator", "\n")];
        }
        out.append(&mut gap);
        after_line = piece.line.is_some();
        out.extend(piece.components);
        before = origin;
        if index + 1 == last && origin == Some(end) {
            out.extend_from_slice(&gaps[end]);
        }
    }
    out
}

/// Change the components of the parts that differ, each in its place and with
/// its kind. `old` is what `entry` shows.
pub(super) fn edit(entry: &mut Value, old: &ContactAddress, new: &ContactAddress) {
    let empty = Map::new();
    let stored = Pieces::read(entry.as_object().unwrap_or(&empty));
    let mut parts = stored
        .pieces
        .iter()
        .cloned()
        .enumerate()
        .map(|(at, piece)| (Some(at), piece))
        .collect::<Vec<Part>>();
    // Joined in order they spell the address. A new one has no known place.
    let mut unplaced = false;
    if old.street != new.street {
        unplaced = edit_street(&mut parts, &old.street, &new.street);
    }
    for ((kind, was), (_, text)) in scalars(old).into_iter().zip(scalars(new)) {
        if was != text {
            unplaced |= edit_scalar(&mut parts, kind, text);
        }
    }
    let shows = |(_, piece): &Part| {
        piece.line.is_some() || (is_scalar(piece.only()) && text(piece.only()).is_some())
    };
    // What is left besides is no component anyone could read.
    if !parts.iter().any(shows) {
        for member in ["components", "isOrdered", "defaultSeparator"] {
            set(entry, member, None);
        }
        return;
    }
    // An address in no order has no separators (RFC 9553 section 2.5.1.1), so
    // the parts of one line would come apart.
    let components = if unplaced {
        set(entry, "isOrdered", Some(json!(false)));
        set(entry, "defaultSeparator", None);
        parts
            .into_iter()
            .flat_map(|(_, piece)| match piece.line {
                Some(line) if piece.components.len() > 1 => vec![component("name", &line)],
                _ => piece.components,
            })
            .collect()
    } else {
        separated(parts, &stored)
    };
    set(entry, "components", Some(Value::Array(components)));
}

/// Write the street lines `new` over `old`, and answer whether the place of one
/// is unknown.
fn edit_street(parts: &mut Vec<Part>, old: &[String], new: &[String]) -> bool {
    let is_line = |(_, piece): &Part| piece.line.is_some();
    let stored = parts
        .iter()
        .filter(|part| is_line(part))
        .cloned()
        .collect::<Vec<_>>();
    let pairs = pair_lines(old, new);
    // The number of other parts ahead of each: equal between two that no other
    // part stands between.
    let ahead = parts
        .iter()
        .enumerate()
        .filter(|(_, part)| is_line(part))
        .enumerate()
        .map(|(slot, (index, _))| index - slot)
        .collect::<Vec<_>>();
    let mut slots = vec![Vec::new(); stored.len()];
    let mut lines = Vec::new();
    // Lines that only changed places among neighbours are each where the user
    // put them.
    let swapped = pairs.len() == stored.len()
        && pairs
            .iter()
            .zip(&ahead)
            .all(|(pair, ahead_here)| pair.is_some_and(|index| ahead[index] == *ahead_here));
    let in_order = !swapped && pairs.iter().flatten().is_sorted();
    let mut slot = None;
    for (at, (pair, line)) in pairs.into_iter().zip(new).enumerate() {
        lines.push(match pair {
            Some(index) => {
                let (origin, piece) = stored[index].clone();
                (origin, piece.respelled(line))
            }
            None => (None, Piece::new(component("name", line))),
        });
        // A kept line stays where it stood, and a new one follows it.
        if swapped {
            slot = Some(at);
        } else if let Some(index) = pair.filter(|_| in_order) {
            slot = Some(index);
        }
        if let Some(slot) = slot {
            slots[slot].append(&mut lines);
        }
    }
    let first = parts.iter().position(is_line);
    let last = parts.iter().rposition(is_line);
    let mut unplaced = false;
    if !lines.is_empty() {
        // None of the lines says where it stands but among the others.
        unplaced = first.zip(last).map(|(first, last)| last - first + 1) != Some(stored.len());
        if let Some(slot) = slots.first_mut() {
            *slot = lines;
        } else {
            parts.splice(0..0, lines);
            return unplaced;
        }
    }
    let mut slots = slots.into_iter();
    let mut edited = Vec::new();
    for part in parts.drain(..) {
        if is_line(&part) {
            edited.extend(slots.next().unwrap_or_default());
        } else {
            edited.push(part);
        }
    }
    *parts = edited;
    unplaced
}

/// Write the text of a kind with a field of its own, and answer whether its
/// place is unknown.
fn edit_scalar(parts: &mut Vec<Part>, kind: &str, new: Option<&str>) -> bool {
    let is_kind = |(_, piece): &Part| piece.only()["kind"] == kind;
    let Some(new) = new else {
        parts.retain(|part| !is_kind(part));
        return false;
    };
    let shown = (0..parts.len())
        .filter(|at| is_kind(&parts[*at]) && text(parts[*at].1.only()).is_some())
        .collect::<Vec<_>>();
    if shown.is_empty() {
        // One without a text has a place all the same.
        if let Some((_, piece)) = parts.iter_mut().find(|part| is_kind(part)) {
            piece.components = vec![with_text(piece.only().clone(), new)];
            return false;
        }
        parts.push((None, Piece::new(component(kind, new))));
        return true;
    }
    let old = shown
        .iter()
        .filter_map(|at| text(parts[*at].1.only()).map(str::to_string))
        .collect::<Vec<_>>();
    let texts = spread(&old, new);
    for (at, text) in shown.into_iter().zip(texts).rev() {
        if let Some(text) = text {
            let piece = &mut parts[at].1;
            piece.components = vec![with_text(piece.only().clone(), &text)];
        } else {
            parts.remove(at);
        }
    }
    false
}

/// What each of the components `old` of one field becomes when its text is
/// `new`, with `None` for one that goes. Where the text doesn't say, the first
/// takes it whole.
fn spread(old: &[String], new: &str) -> Vec<Option<String>> {
    let mut spread = vec![None; old.len()];
    let mut whole = (0..old.len()).filter(|at| old[*at] == new);
    if let (Some(at), None) = (whole.next(), whole.next()) {
        spread[at] = Some(new.to_string());
        return spread;
    }
    let mut end = 0;
    let places = old.iter().map(|text| {
        let start = end;
        end = start + text.len() + LISTED.len();
        (start, start + text.len())
    });
    if let Some((at, text)) = absorbed(&old.join(LISTED), places, new) {
        let mut spread = old.iter().cloned().map(Some).collect::<Vec<_>>();
        spread[at] = Some(text.to_string());
        return spread;
    }
    let texts = new.split(LISTED).map(str::to_string).collect::<Vec<_>>();
    let pairs = pair_lines(old, &texts);
    if old.len() > 1
        && pairs.iter().all(Option::is_some)
        && pairs.is_sorted()
        && texts.iter().all(|text| !text.is_empty())
    {
        for (at, text) in pairs.into_iter().flatten().zip(texts) {
            spread[at] = Some(text);
        }
    } else {
        spread[0] = Some(new.to_string());
    }
    spread
}

fn with_text(mut component: Value, text: &str) -> Value {
    if component["value"] != text {
        set(&mut component, "value", Some(json!(text)));
        set(&mut component, "phonetic", None);
        // The reader shows a component without the kind RFC 9553 requires, and
        // a server can refuse one that is written.
        if !component["kind"].is_string() {
            set(&mut component, "kind", Some(json!("name")));
        }
    }
    component
}

#[cfg(test)]
mod tests {
    use super::super::contact_from_jmap;
    use super::super::merge::tests::{patched, written};
    use super::*;
    use crate::contact_card::ContactCard;

    fn part(kind: &str, value: &str) -> Value {
        json!({"kind": kind, "value": value})
    }

    fn gap(value: &str) -> Value {
        component("separator", value)
    }

    fn lines(lines: &[&str]) -> Vec<String> {
        lines.iter().map(ToString::to_string).collect()
    }

    fn read(address: &Value) -> Vec<ContactAddress> {
        let card = json!({"id": "c1", "addresses": {"a": address}});
        contact_from_jmap(
            "a",
            serde_json::from_value::<ContactCard>(card).expect("card"),
        )
        .addresses
    }

    /// Edit the address as a form does. What is stored shows what the form had,
    /// and the same update again writes nothing.
    fn edited(address: &Value, change: impl Fn(&mut ContactAddress)) -> Value {
        let stored = json!({"addresses": {"a": address}});
        let write = |onto: &Value| {
            patched(&stored, onto, |card| change(&mut card.addresses[0])).expect("patch")
        };
        let after = written(&stored, &write(&stored));
        assert_eq!(write(&after), json!({}), "again: {after}");
        let mut form = read(address).remove(0);
        change(&mut form);
        let form = bifrost_types::contact::entries::settled(&form);
        match read(&after["addresses"]["a"]).pop() {
            Some(mut shown) => {
                shown.id.clone_from(&form.id);
                assert_eq!(shown, form, "{after}");
            }
            None => assert!(bifrost_types::contact::entries::is_blank(&form), "{after}"),
        }
        after["addresses"]["a"].clone()
    }

    #[test]
    fn neighbouring_parts_of_an_ordered_address_are_one_line() {
        let address = |default: Option<&str>, components: Value| {
            let mut address = json!({"isOrdered": true, "components": components});
            if let Some(default) = default {
                address["defaultSeparator"] = json!(default);
            }
            read(&address).remove(0)
        };
        let [number, name] = [part("number", "12"), part("name", "Main")];
        for (default, components, expected) in [
            (None, json!([number, name]), &["12 Main"][..]),
            (Some(""), json!([number, name]), &["12Main"]),
            (Some("\n"), json!([number, name]), &["12", "Main"]),
            (Some("\n"), json!([number, gap(""), name]), &["12Main"]),
            (None, json!([number, gap("-"), name]), &["12-Main"]),
            // A line break shows nowhere, nor does what stands beside it.
            (None, json!([number, gap(",\n"), name]), &["12", "Main"]),
            (None, json!([gap("<"), number, gap(">")]), &["12"]),
            (
                None,
                json!([number, part("locality", "Oslo"), name]),
                &["12", "Main"],
            ),
            (None, json!([part("number", ""), gap("-"), name]), &["Main"]),
        ] {
            assert_eq!(
                address(default, components.clone()).street,
                lines(expected),
                "{components}"
            );
        }
        let unordered = json!({"components": [number, name]});
        assert_eq!(read(&unordered)[0].street, lines(&["12", "Main"]));
        let nothing = json!({"isOrdered": true, "timeZone": "Europe/Oslo",
            "components": [part("number", ""), gap("-"), part("name", "")]});
        assert!(read(&nothing).is_empty());
    }

    #[test]
    fn a_corrected_line_changes_the_part_that_differs() {
        let [block, number, district] = [
            json!({"kind": "block", "value": "2-7", "phonetic": "b"}),
            json!({"kind": "number", "value": "2", "phonetic": "n"}),
            json!({"kind": "district", "value": "Marunouchi", "phonetic": "d"}),
        ];
        let stored = json!({"isOrdered": true, "components":
            [gap("<"), block, gap("-"), number, district, gap(">"), part("locality", "Tokyo")]});
        let write = |line: &str| {
            edited(&stored, |address| {
                assert_eq!(address.street, lines(&["2-7-2 Marunouchi"]));
                address.street = lines(&[line]);
            })["components"]
                .clone()
        };
        let city = part("locality", "Tokyo");
        assert_eq!(
            write("2-7-2 Otemachi"),
            json!([
                gap("<"),
                block,
                gap("-"),
                number,
                part("district", "Otemachi"),
                gap(">"),
                city
            ])
        );
        assert_eq!(
            write("2-7-34 Marunouchi"),
            json!([
                gap("<"),
                block,
                gap("-"),
                part("number", "34"),
                district,
                gap(">"),
                city
            ])
        );
        // A part gone, one that could be of either, and all of it.
        for line in ["2-7 Marunouchi", "2-7-2 B Marunouchi", "Main"] {
            assert_eq!(
                write(line),
                json!([gap("<"), component("name", line), gap(">"), city])
            );
        }
    }

    #[test]
    fn lines_stay_apart_and_keep_their_separators() {
        let [number, name, rear, flat] = [
            part("number", "12"),
            part("name", "Main"),
            part("building", "Rear"),
            part("apartment", "4"),
        ];
        let city = part("locality", "Oslo");
        // A city that goes does not join the lines around it.
        let around = json!({"isOrdered": true, "defaultSeparator": ", ",
            "components": [number, name, city, rear]});
        assert_eq!(
            edited(&around, |address| address.locality = None)["components"],
            json!([number, name, gap("\n"), rear])
        );
        let three = json!({"isOrdered": true, "components":
            [number, name, gap(",\n"), rear, gap("\n"), flat, gap(" "), city]});
        for (street, expected) in [
            (
                &["12 Main", "4"][..],
                json!([number, name, gap("\n"), flat, gap(" "), city]),
            ),
            (
                &["Rear", "4"],
                json!([rear, gap("\n"), flat, gap(" "), city]),
            ),
            (&["12 Main"], json!([number, name, city])),
            (
                &["12 Main", "Hut", "Rear", "4"],
                json!([
                    number,
                    name,
                    gap("\n"),
                    component("name", "Hut"),
                    gap("\n"),
                    rear,
                    gap("\n"),
                    flat,
                    gap(" "),
                    city
                ]),
            ),
            (
                &["12 Main", "4", "Rear"],
                json!([number, name, gap("\n"), flat, gap("\n"), rear, city]),
            ),
        ] {
            assert_eq!(
                edited(&three, |address| address.street = lines(street))["components"],
                expected,
                "{street:?}"
            );
        }
        // The default keeps lines apart, and one line holds its own separator.
        let listed = json!({"isOrdered": true, "defaultSeparator": "\n",
            "components": [number, gap(""), name, rear]});
        assert_eq!(
            edited(&listed, |address| address.street =
                lines(&["Rear", "12Main"]))["components"],
            json!([rear, number, gap(""), name])
        );
    }

    /// A line says the same when the address loses its order.
    #[test]
    fn an_address_without_an_order_has_no_separators() {
        let stored = json!({"isOrdered": true, "defaultSeparator": " ", "components":
            [part("block", "2-7"), gap("-"), part("number", "2"), gap("\n"), part("name", "Main")]});
        let after = edited(&stored, |address| address.country = Some("Japan".into()));
        assert_eq!(
            after,
            json!({"isOrdered": false, "components":
                [component("name", "2-7-2"), part("name", "Main"), component("country", "Japan")]})
        );
    }

    #[test]
    fn a_second_city_shows_beside_the_first() {
        let city = |value: &str| json!({"kind": "locality", "value": value, "phonetic": value});
        let write = |stored: &[&str], new: Option<&str>| {
            let mut components = vec![part("name", "Main"), part("locality", "")];
            components.extend(stored.iter().map(|value| city(value)));
            let after = edited(&json!({"components": components}), |address| {
                assert_eq!(address.locality, Some(stored.join(", ")));
                address.locality = new.map(str::to_string);
            });
            let mut left = after["components"].as_array().expect("components").clone();
            left.retain(|part| part["kind"] == "locality" && part["value"] != "");
            left
        };
        let fresh = |value: &str| part("locality", value);
        for (stored, new, expected) in [
            (
                &["Westminster", "London"][..],
                "London",
                vec![city("London")],
            ),
            (
                &["Westminster", "London"],
                "Westminster, Paris",
                vec![city("Westminster"), fresh("Paris")],
            ),
            (&["A", "B", "C"], "A, C", vec![city("A"), city("C")]),
            // A comma of its own.
            (
                &["Georgetown", "Washington, D.C."],
                "Washington, D.C.",
                vec![city("Washington, D.C.")],
            ),
            (
                &["Georgetown", "Washington, D.C."],
                "Downtown, Washington, D.C.",
                vec![fresh("Downtown"), city("Washington, D.C.")],
            ),
            (&["Paris"], "Paris, Texas", vec![fresh("Paris, Texas")]),
            // The text doesn't say which is which.
            (&["A", "B"], "B, A", vec![fresh("B, A")]),
            (&["A", "B"], "A, ", vec![fresh("A, ")]),
            (&["A", "B"], "Oslo", vec![fresh("Oslo")]),
        ] {
            assert_eq!(write(stored, Some(new)), expected, "{stored:?} to {new}");
        }
        assert!(write(&["A", "B"], None).is_empty());
    }

    #[test]
    fn an_emptied_address_is_removed_with_what_it_did_not_show() {
        for blank in [None, Some(String::new())] {
            let empty = |address: &mut ContactAddress| {
                address.locality.clone_from(&blank);
                address.street = vec![String::new()];
            };
            let stored = json!({"full": "Oslo", "countryCode": "NO", "timeZone": "Europe/Oslo",
                "components": ["junk", part("locality", "Oslo"), part("locality", "")]});
            assert_eq!(edited(&stored, empty), Value::Null);
            // A text that never had parts stays.
            let text = json!({"full": "Reception"});
            assert_eq!(edited(&text, empty), text);
        }
        // A new text in place of the parts leaves none of them.
        let stored = json!({"components": ["junk", part("locality", "Oslo")], "isOrdered": false});
        let after = edited(&stored, |address| {
            address.locality = None;
            address.formatted = Some("Reception".into());
        });
        assert_eq!(after, json!({"full": "Reception"}));
    }

    #[test]
    fn an_address_that_shows_nothing_is_left_alone() {
        let hidden = json!({"timeZone": "Europe/Oslo", "pref": 1});
        let stored = json!({"addresses": {"a": hidden, "b": {"full": "Oslo", "pref": 2}}});
        let patch = patched(&stored, &stored, |card| {
            assert_eq!(card.addresses.len(), 1);
            assert!(card.addresses[0].is_primary);
            card.addresses[0].kind = Some("work".into());
        })
        .expect("patch");
        assert_eq!(
            patch,
            json!({"addresses": {"a": hidden,
                "b": {"full": "Oslo", "pref": 2, "contexts": {"work": true}}}})
        );
    }
}
