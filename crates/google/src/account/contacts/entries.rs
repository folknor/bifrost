//! Writes a submitted list of emails, phones, addresses or organizations onto
//! the entries People has.
//!
//! `updateContact` replaces a whole array, so an entry the form did not change
//! has to go back with everything it came with, what the shared contact does
//! not show included. `bifrost_types::contact::entries` decides which entry
//! each row edits.
//!
//! People merges a linked profile's entries into the same arrays. They are not
//! the contact's: "Any non-contact data will not be modified". So they are
//! never sent, and a row the user made of one is an entry of the contact.
//! <https://developers.google.com/people/api/rest/v1/people/updateContact>

use bifrost_types::contact::entries::{
    AddressChange, ContactEntry, ContactEntryId, EntryIds, address_id, is_blank, pair, pair_lines,
    settled, unchanged, without_empty_parts,
};
use bifrost_types::{ContactAddress, ContactEmail, ContactOrganization, ContactPhone};
use serde::Serialize;
use serde_json::{Map, Value};

use super::people_kind;
use super::source::{is_own, is_primary};
use crate::people::types::{EmailAddress, FieldMetadata, Organization, PeopleAddress, PhoneNumber};

pub(super) trait Entry: Clone + Serialize {
    type Row: ContactEntry + Clone;

    fn metadata(&mut self) -> &mut Option<FieldMetadata>;
    fn extra(&mut self) -> &mut Map<String, Value>;
    /// The row the entry shows, given its id.
    fn show(&self, id: ContactEntryId, primary: bool) -> Option<Self::Row>;
    fn new(row: &Self::Row) -> Self;
    /// Change the entry, shown as `old`, to show `new`.
    fn edit(&mut self, old: &Self::Row, new: &Self::Row);
    fn is_primary(row: &Self::Row) -> bool;
    /// What an edit means by the row.
    fn settle(row: &Self::Row) -> Self::Row {
        row.clone()
    }
    /// Whether the row says nothing. A stored entry that shows such a row is
    /// hidden instead, and a submitted one is a row the user emptied, which is
    /// no entry: what it did not show would otherwise stay stored where the
    /// user can neither see nor remove it.
    fn is_blank(_row: &Self::Row) -> bool {
        false
    }
}

fn row<E: Entry>(entry: &E, ids: &mut EntryIds<'_>) -> Option<E::Row> {
    let mut stored = entry.clone();
    let metadata = stored.metadata().take();
    // Computed by People, which can change it without an edit.
    stored.extra().remove("canonicalForm");
    let text = serde_json::to_string(&stored).ok()?;
    let source = |member| {
        metadata
            .as_ref()
            .and_then(|metadata| metadata.source_member(member))
            .unwrap_or_default()
    };
    let id = ids.mint(&format!("{} {} {text}", source("type"), source("id")));
    let id = if is_own(metadata.as_ref()) {
        id
    } else {
        id.read_only()
    };
    entry
        .show(id, is_primary(metadata.as_ref()))
        .filter(|row| !E::is_blank(row))
}

/// The rows a list shows. `owner` is the person's resource name.
pub(super) fn shown<E: Entry>(owner: &str, entries: Option<&[E]>) -> Vec<E::Row> {
    let mut ids = EntryIds::new(owner);
    entries
        .unwrap_or_default()
        .iter()
        .filter_map(|entry| row(entry, &mut ids))
        .collect()
}

pub(super) fn created<E: Entry>(rows: &[E::Row]) -> Option<Vec<E>> {
    super::non_empty(rows.iter().filter(|row| !E::is_blank(row)).map(|row| {
        let mut entry = E::new(row);
        *entry.metadata() = FieldMetadata::for_preference(E::is_primary(row));
        entry
    }))
}

/// Put the submitted rows into `entries`, and answer whether they change it.
/// People promises no order, so one the user changed alone does not.
pub(super) fn patch<E: Entry>(
    owner: &str,
    entries: &mut Option<Vec<E>>,
    new: Option<&[E::Row]>,
) -> bool {
    let Some(new) = new else {
        return false;
    };
    let new = new
        .iter()
        .map(E::settle)
        .filter(|row| !E::is_blank(row))
        .collect::<Vec<_>>();
    let mut ids = EntryIds::new(owner);
    let mut hidden = Vec::new();
    let mut stored = Vec::new();
    let mut rows = Vec::new();
    for entry in entries.as_deref().unwrap_or_default() {
        if let Some(row) = row(entry, &mut ids) {
            stored.push(entry);
            rows.push(row);
        } else {
            hidden.push(entry.clone());
        }
    }
    if unchanged(&rows, &new, false) {
        return false;
    }
    let mut written = Vec::new();
    // Each source has at most one preferred entry, and the one the merged
    // person shows can be another source's. So the contact's own choice stays
    // until the user makes a new one.
    let mut chosen = None;
    for (row, pair) in new.iter().zip(pair(&rows, &new)) {
        let primary = E::is_primary(row);
        let stored = pair.map(|index| (stored[index], &rows[index]));
        let entry = match stored {
            Some((entry, old)) if is_own(entry.clone().metadata().as_ref()) => {
                let mut entry = entry.clone();
                entry.edit(old, row);
                if primary != E::is_primary(old) {
                    *entry.metadata() = FieldMetadata::for_preference(primary);
                    chosen = primary.then_some(written.len()).or(chosen);
                }
                entry
            }
            // Turning the preference off leaves the profile's entry as it is.
            Some((_, old)) if E::shows_same(old, row) => continue,
            _ => {
                let mut entry = E::new(row);
                *entry.metadata() = FieldMetadata::for_preference(primary);
                chosen = primary.then_some(written.len()).or(chosen);
                entry
            }
        };
        written.push((entry, primary));
    }
    // The user was never shown these, so they were not removed either.
    written.extend(
        hidden
            .into_iter()
            .filter_map(|mut entry| is_own(entry.metadata().as_ref()).then_some((entry, false))),
    );
    *entries = super::non_empty(written.into_iter().map(|(mut entry, primary)| {
        if chosen.is_some() && !primary {
            *entry.metadata() = None;
        }
        let preferred = entry
            .metadata()
            .as_ref()
            .and_then(|metadata| metadata.source_primary)
            .unwrap_or(false);
        *entry.metadata() = FieldMetadata::for_preference(preferred);
        entry.extra().remove("canonicalForm");
        entry
    }));
    true
}

trait Shows: Entry {
    /// Whether a row still shows a profile's entry, which needs no entry of
    /// the contact's own.
    fn shows_same(old: &Self::Row, new: &Self::Row) -> bool;
}

impl<E: Entry> Shows for E {
    fn shows_same(old: &Self::Row, new: &Self::Row) -> bool {
        use bifrost_types::contact::entries::Likeness;
        match old.likeness(new) {
            Some(Likeness::Exact) => true,
            Some(Likeness::Labelled) => !E::is_primary(new),
            _ => false,
        }
    }
}

impl Entry for EmailAddress {
    type Row = ContactEmail;

    fn metadata(&mut self) -> &mut Option<FieldMetadata> {
        &mut self.metadata
    }

    fn extra(&mut self) -> &mut Map<String, Value> {
        &mut self.extra
    }

    fn show(&self, id: ContactEntryId, primary: bool) -> Option<ContactEmail> {
        Some(ContactEmail {
            id: Some(id),
            value: self.value.clone()?,
            kind: people_kind(self.kind.clone(), self.formatted_type.clone()),
            is_primary: primary,
        })
    }

    fn new(row: &ContactEmail) -> Self {
        Self {
            value: Some(row.value.clone()),
            kind: row.kind.clone(),
            ..Self::default()
        }
    }

    fn edit(&mut self, _old: &ContactEmail, new: &ContactEmail) {
        self.value = Some(new.value.clone());
        self.kind.clone_from(&new.kind);
    }

    fn is_primary(row: &ContactEmail) -> bool {
        row.is_primary
    }
}

impl Entry for PhoneNumber {
    type Row = ContactPhone;

    fn metadata(&mut self) -> &mut Option<FieldMetadata> {
        &mut self.metadata
    }

    fn extra(&mut self) -> &mut Map<String, Value> {
        &mut self.extra
    }

    fn show(&self, id: ContactEntryId, primary: bool) -> Option<ContactPhone> {
        Some(ContactPhone {
            id: Some(id),
            value: self.value.clone()?,
            kind: people_kind(self.kind.clone(), self.formatted_type.clone()),
            is_primary: primary,
        })
    }

    fn new(row: &ContactPhone) -> Self {
        Self {
            value: Some(row.value.clone()),
            kind: row.kind.clone(),
            ..Self::default()
        }
    }

    fn edit(&mut self, _old: &ContactPhone, new: &ContactPhone) {
        self.value = Some(new.value.clone());
        self.kind.clone_from(&new.kind);
    }

    fn is_primary(row: &ContactPhone) -> bool {
        row.is_primary
    }
}

impl Entry for PeopleAddress {
    type Row = ContactAddress;

    fn metadata(&mut self) -> &mut Option<FieldMetadata> {
        &mut self.metadata
    }

    fn extra(&mut self) -> &mut Map<String, Value> {
        &mut self.extra
    }

    fn show(&self, id: ContactEntryId, primary: bool) -> Option<ContactAddress> {
        let mut row = without_empty_parts(ContactAddress {
            id: None,
            kind: people_kind(self.kind.clone(), self.formatted_type.clone()),
            formatted: self.formatted_value.clone(),
            street: [&self.po_box, &self.extended_address, &self.street_address]
                .into_iter()
                .flat_map(|member| lines(member.as_deref()))
                .map(ToString::to_string)
                .collect(),
            locality: self.city.clone(),
            region: self.region.clone(),
            postal_code: self.postal_code.clone(),
            country: self.country.clone(),
            is_primary: primary,
        });
        row.id = Some(address_id(id, &row));
        Some(row)
    }

    fn new(row: &ContactAddress) -> Self {
        let row = without_empty_parts(row.clone());
        Self {
            formatted_value: row.formatted,
            street_address: (!row.street.is_empty()).then(|| row.street.join("\n")),
            city: row.locality,
            region: row.region,
            postal_code: row.postal_code,
            country: row.country,
            kind: row.kind,
            ..Self::default()
        }
    }

    fn edit(&mut self, old: &ContactAddress, new: &ContactAddress) {
        let change = AddressChange::between(old, new);
        let Self {
            formatted_value,
            city,
            region,
            postal_code,
            country,
            kind,
            ..
        } = Self::new(new);
        // People composes the text again from the parts when there is none.
        self.formatted_value = formatted_value;
        if change.street {
            place(self, &new.street);
        }
        self.city = city;
        self.region = region;
        self.postal_code = postal_code;
        self.country = country;
        self.kind = kind;
        if change.country {
            self.extra.remove("countryCode");
        }
    }

    fn settle(row: &ContactAddress) -> ContactAddress {
        settled(row)
    }

    fn is_blank(row: &ContactAddress) -> bool {
        is_blank(row)
    }

    fn is_primary(row: &ContactAddress) -> bool {
        row.is_primary
    }
}

/// The lines a member of the street shows. An empty one says nothing, and
/// could not be told from the end of the member before it.
fn lines(text: Option<&str>) -> impl Iterator<Item = &str> {
    text.unwrap_or_default()
        .lines()
        .filter(|line| !line.is_empty())
}

/// Put the new street lines into the po box, extended address and street the
/// old ones came from. The reader shows the three in that order, as CardDAV
/// does, so where the lines no longer follow it they all go into the street.
fn place(address: &mut PeopleAddress, new: &[String]) {
    const STREET: usize = 2;
    let members = [
        &mut address.po_box,
        &mut address.extended_address,
        &mut address.street_address,
    ];
    let (from, old): (Vec<_>, Vec<_>) = members
        .iter()
        .enumerate()
        .flat_map(|(at, member)| lines(member.as_deref()).map(move |line| (at, line.to_string())))
        .unzip();
    let mut to = pair_lines(&old, new)
        .into_iter()
        .map(|pair| pair.map_or(STREET, |index| from[index]))
        .collect::<Vec<_>>();
    if !to.is_sorted() {
        to.fill(STREET);
    }
    for (at, member) in members.into_iter().enumerate() {
        let placed = to
            .iter()
            .zip(new)
            .filter(|(to, _)| **to == at)
            .map(|(_, line)| line.as_str())
            .collect::<Vec<_>>();
        if !lines(member.as_deref()).eq(placed.iter().copied()) {
            *member = Some(placed.join("\n")).filter(|text| !text.is_empty());
        }
    }
}

impl Entry for Organization {
    type Row = ContactOrganization;

    fn metadata(&mut self) -> &mut Option<FieldMetadata> {
        &mut self.metadata
    }

    fn extra(&mut self) -> &mut Map<String, Value> {
        &mut self.extra
    }

    fn show(&self, id: ContactEntryId, _primary: bool) -> Option<ContactOrganization> {
        Some(ContactOrganization {
            id: Some(id),
            // A job can have a title alone.
            company: self.name.clone().unwrap_or_default(),
            units: filled(self.department.as_deref()).into_iter().collect(),
            title: filled(self.title.as_deref()),
        })
    }

    fn new(row: &ContactOrganization) -> Self {
        Self {
            name: filled(Some(&row.company)),
            department: department(row),
            title: filled(row.title.as_deref()),
            ..Self::default()
        }
    }

    fn edit(&mut self, old: &ContactOrganization, new: &ContactOrganization) {
        self.name = filled(Some(&new.company));
        self.department = department(new);
        if old.company != new.company {
            // They say which company it is, as the name does.
            for member in ["phoneticName", "symbol", "domain"] {
                self.extra.remove(member);
            }
        }
        self.title = filled(new.title.as_deref());
    }

    fn is_primary(_row: &ContactOrganization) -> bool {
        false
    }

    fn settle(row: &ContactOrganization) -> ContactOrganization {
        ContactOrganization {
            // A form's empty box is an unset field.
            units: row
                .units
                .iter()
                .filter(|unit| !unit.is_empty())
                .cloned()
                .collect(),
            title: filled(row.title.as_deref()),
            ..row.clone()
        }
    }

    fn is_blank(row: &ContactOrganization) -> bool {
        row.company.is_empty()
            && row.units.iter().all(String::is_empty)
            && row.title.as_deref().is_none_or(str::is_empty)
    }
}

/// The one unit with a name. An empty one ahead of it only gives its level, as
/// in a contact copied from CardDAV.
fn department(row: &ContactOrganization) -> Option<String> {
    row.units.iter().find(|unit| !unit.is_empty()).cloned()
}

fn filled(text: Option<&str>) -> Option<String> {
    text.filter(|text| !text.is_empty()).map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Edit the rows a list shows and return the array to send, or `None`
    /// when nothing is.
    fn edited<E: Entry + serde::de::DeserializeOwned>(
        stored: &Value,
        change: impl Fn(&mut Vec<E::Row>),
    ) -> Option<Value> {
        let mut entries: Option<Vec<E>> = serde_json::from_value(stored.clone()).expect("entries");
        let mut rows = shown("people/c1", entries.as_deref());
        change(&mut rows);
        patch("people/c1", &mut entries, Some(&rows))
            .then(|| serde_json::to_value(entries).expect("json"))
    }

    fn sourced(kind: &str, id: &str, primary: bool, source_primary: bool) -> Value {
        json!({"primary": primary, "sourcePrimary": source_primary, "verified": true,
            "source": {"type": kind, "id": id}})
    }

    #[test]
    fn an_edit_sends_back_what_the_form_did_not_show() {
        let stored = json!([
            {"value": "a@x", "type": "work", "formattedType": "Work", "displayName": "Accounts",
                "metadata": sourced("CONTACT", "c", true, true)},
            {"value": "b@x", "type": "custom", "formattedType": "Lab", "displayName": "Bee"},
            {"type": "home", "displayName": "No address"},
        ]);
        let hidden = json!({"type": "home", "displayName": "No address"});
        let preferred = json!({"sourcePrimary": true});
        let a = json!({"value": "a@x", "type": "work", "displayName": "Accounts", "metadata": preferred});
        let b = json!({"value": "b@x", "type": "Lab", "displayName": "Bee"});
        let send = |change: fn(&mut Vec<ContactEmail>)| edited::<EmailAddress>(&stored, change);
        assert_eq!(send(|_| {}), None);
        assert_eq!(send(|rows| rows.reverse()), None);
        assert_eq!(
            send(|rows| rows.iter_mut().for_each(|row| row.id = None)),
            None
        );
        let mut c = b.clone();
        c["value"] = json!("c@x");
        assert_eq!(
            send(|rows| rows[1].value = "c@x".into()),
            Some(json!([a, c, hidden]))
        );
        assert_eq!(
            send(|rows| {
                rows.remove(0);
            }),
            Some(json!([b, hidden]))
        );
        // Typed again, it is another entry.
        assert_eq!(
            send(|rows| rows[1].id = None),
            Some(json!([a, {"value": "b@x", "type": "Lab"}, hidden]))
        );
    }

    #[test]
    fn a_profiles_entry_is_not_sent_as_the_contacts() {
        let stored = json!([
            {"value": "p@x", "type": "work", "displayName": "Private",
                "metadata": sourced("PROFILE", "p", true, true)},
            {"value": "a@x", "metadata": sourced("CONTACT", "c", false, true)},
            {"value": "b@x", "metadata": sourced("CONTACT", "c", false, false)},
        ]);
        let preferred = json!({"sourcePrimary": true});
        let a = json!({"value": "a@x", "metadata": preferred});
        let send = |change: fn(&mut Vec<ContactEmail>)| edited::<EmailAddress>(&stored, change);
        let rows = shown::<EmailAddress>(
            "people/c1",
            serde_json::from_value::<Option<Vec<_>>>(stored.clone())
                .expect("entries")
                .as_deref(),
        );
        assert_eq!(
            rows.iter()
                .map(|row| row.id.as_ref().is_some_and(ContactEntryId::is_read_only))
                .collect::<Vec<_>>(),
            [true, false, false]
        );
        // The contact's own preference is hidden behind the profile's.
        assert_eq!(
            send(|rows| rows[2].value = "c@x".into()),
            Some(json!([a, {"value": "c@x"}]))
        );
        assert_eq!(
            send(|rows| {
                rows.remove(0);
            }),
            Some(json!([a, {"value": "b@x"}]))
        );
        assert_eq!(
            send(|rows| rows[0].value = "q@x".into()),
            Some(
                json!([{"value": "q@x", "type": "work", "metadata": preferred},
                {"value": "a@x"}, {"value": "b@x"}])
            )
        );
        // One preference to a source.
        assert_eq!(
            send(|rows| {
                rows[0].is_primary = false;
                rows[2].is_primary = true;
            }),
            Some(json!([{"value": "a@x"}, {"value": "b@x", "metadata": preferred}]))
        );
    }

    #[test]
    fn an_address_keeps_the_parts_that_still_fit() {
        let stored = json!([{
            "formattedValue": "1 High St, Oslo", "streetAddress": "1 High St", "city": "Oslo",
            "country": "Norway", "countryCode": "NO", "poBox": "12", "extendedAddress": "Suite 4"
        }]);
        for (change, gone, set) in [
            (
                (|row| row.postal_code = Some("0150".into())) as fn(&mut ContactAddress),
                vec!["formattedValue"],
                ("postalCode", "0150"),
            ),
            (
                |row| row.street[2] = "3 High St".into(),
                vec!["formattedValue"],
                ("streetAddress", "3 High St"),
            ),
            (
                |row| row.street = vec!["90 River Road".into()],
                vec!["formattedValue", "poBox", "extendedAddress"],
                ("streetAddress", "90 River Road"),
            ),
            (
                |row| row.locality = Some("Bergen".into()),
                vec!["formattedValue"],
                ("city", "Bergen"),
            ),
            (
                |row| row.street[1] = "Suite 5".into(),
                vec!["formattedValue"],
                ("extendedAddress", "Suite 5"),
            ),
            (
                |row| {
                    row.street.remove(1);
                },
                vec!["formattedValue", "extendedAddress"],
                ("poBox", "12"),
            ),
            // Shown again in the order the user gave them.
            (
                |row| row.street.swap(1, 2),
                vec!["formattedValue", "poBox", "extendedAddress"],
                ("streetAddress", "12\n1 High St\nSuite 4"),
            ),
            (
                |row| row.country = Some("Sweden".into()),
                vec!["formattedValue", "countryCode"],
                ("country", "Sweden"),
            ),
            (
                |row| row.formatted = Some("Here".into()),
                vec![],
                ("formattedValue", "Here"),
            ),
        ] {
            let mut expected = stored.clone();
            for member in gone {
                expected[0].as_object_mut().expect("object").remove(member);
            }
            expected[0][set.0] = json!(set.1);
            assert_eq!(
                edited::<PeopleAddress>(&stored, |rows| change(&mut rows[0])),
                Some(expected)
            );
        }
    }

    #[test]
    fn an_address_shows_every_street_line() {
        let stored: Vec<PeopleAddress> = serde_json::from_value(json!([{
            "streetAddress": "1 High St\nFloor 2", "poBox": "12", "extendedAddress": "Suite 4"
        }]))
        .expect("entries");
        let rows = shown("people/c1", Some(&stored));
        assert_eq!(rows[0].street, ["12", "Suite 4", "1 High St", "Floor 2"]);

        // A form can empty a line in place, and the update can be repeated.
        let mut rows = rows;
        rows[0].street[1].clear();
        let mut entries = Some(stored);
        assert!(patch("people/c1", &mut entries, Some(&rows)));
        assert_eq!(
            serde_json::to_value(&entries).expect("json"),
            json!([{"streetAddress": "1 High St\nFloor 2", "poBox": "12"}])
        );
        patch("people/c1", &mut entries, Some(&rows));
        assert_eq!(
            serde_json::to_value(&entries).expect("json"),
            json!([{"streetAddress": "1 High St\nFloor 2", "poBox": "12"}])
        );
    }

    /// The last part goes with the text composed of it, and an address that
    /// was text alone keeps it, whichever way a form spells an empty part.
    #[test]
    fn an_emptied_address_is_removed() {
        let empty = |row: &mut ContactAddress| {
            row.street = vec![String::new()];
            row.locality = Some(String::new());
        };
        let text = json!([{"formattedValue": "Reception", "type": "work"}]);
        assert_eq!(
            edited::<PeopleAddress>(&text, |rows| empty(&mut rows[0])),
            None
        );
        let hidden = json!({"type": "home", "countryCode": "NO"});
        for part in ["poBox", "city"] {
            let stored = json!([{"formattedValue": "12", part: "12"}, hidden]);
            assert_eq!(
                edited::<PeopleAddress>(&stored, |rows| empty(&mut rows[0])),
                Some(json!([hidden]))
            );
            // The same update again, once it is stored.
            let entries: Vec<PeopleAddress> = serde_json::from_value(stored).expect("entries");
            let mut rows = shown("people/c1", Some(&entries));
            empty(&mut rows[0]);
            let mut left = serde_json::from_value::<Option<Vec<PeopleAddress>>>(json!([hidden]))
                .expect("entries");
            assert!(!patch("people/c1", &mut left, Some(&rows)));
        }
    }

    /// A create is no edit of the entry its rows were copied from.
    #[test]
    fn a_copied_address_is_created_as_submitted() {
        let entry = PeopleAddress {
            formatted_value: Some("Main, Oslo".into()),
            city: Some("Oslo".into()),
            ..PeopleAddress::default()
        };
        let mut rows = shown("people/c1", Some(&[entry]));
        rows[0].locality = Some("Bergen".into());
        let new: Vec<PeopleAddress> = created(&rows).expect("rows");
        assert_eq!(new[0].formatted_value.as_deref(), Some("Main, Oslo"));
    }

    #[test]
    fn a_job_keeps_its_details_through_a_new_title() {
        let stored = json!([{
            "name": "Acme", "title": "Clerk", "department": "Payroll", "jobDescription": "Pays",
            "startDate": {"year": 2020}, "current": true, "type": "work",
            "domain": "acme.test", "symbol": "ACM", "phoneticName": "akmi",
            "metadata": sourced("CONTACT", "c", true, true)
        }, {"title": "Volunteer"}]);
        assert_eq!(edited::<Organization>(&stored, |_| {}), None);
        let mut expected = stored.clone();
        expected[0]["title"] = json!("Manager");
        expected[0]["metadata"] = json!({"sourcePrimary": true});
        assert_eq!(
            edited::<Organization>(&stored, |rows| rows[0].title = Some("Manager".into())),
            Some(expected.clone())
        );
        expected[0]["title"] = json!("Clerk");
        expected[0]["name"] = json!("Acme Ltd");
        for member in ["domain", "symbol", "phoneticName"] {
            expected[0].as_object_mut().expect("object").remove(member);
        }
        assert_eq!(
            edited::<Organization>(&stored, |rows| rows[0].company = "Acme Ltd".into()),
            Some(expected)
        );
    }

    /// The first write gives both entries new ids and the same visible row, and
    /// People composes the address text again.
    #[test]
    fn an_update_made_twice_writes_once() {
        let mut jobs: Option<Vec<Organization>> = serde_json::from_value(json!([
            {"title": "Clerk", "jobDescription": "Pays"}, {"title": "Buyer", "location": "2"}
        ]))
        .expect("entries");
        let mut rows = shown("people/c1", jobs.as_deref());
        rows.iter_mut()
            .for_each(|row| row.title = Some("Manager".into()));
        assert!(patch("people/c1", &mut jobs, Some(&rows)));
        assert!(!patch("people/c1", &mut jobs, Some(&rows)));

        let mut addresses: Option<Vec<PeopleAddress>> = serde_json::from_value(json!([
            {"formattedValue": "Oslo", "city": "Oslo", "countryCode": "NO"},
            {"formattedValue": "Moss", "city": "Moss", "countryCode": "NO"}
        ]))
        .expect("entries");
        let mut rows = shown("people/c1", addresses.as_deref());
        rows.iter_mut()
            .for_each(|row| row.locality = Some("Bergen".into()));
        assert!(patch("people/c1", &mut addresses, Some(&rows)));
        for entry in addresses.iter_mut().flatten() {
            entry.formatted_value = Some("Bergen".into());
        }
        assert!(!patch("people/c1", &mut addresses, Some(&rows)));
    }

    #[test]
    fn a_department_below_an_unnamed_level_is_copied() {
        let row = ContactOrganization {
            units: vec![String::new(), "Lab".into()],
            ..ContactOrganization::default()
        };
        let copy: Vec<Organization> = created(&[row]).expect("rows");
        assert_eq!(copy[0].department.as_deref(), Some("Lab"));
    }

    #[test]
    fn a_department_alone_can_be_read_edited_and_copied() {
        let stored = json!([{"department":"R;D","jobDescription":"Lab"}]);
        assert_eq!(
            edited::<Organization>(&stored, |rows| {
                assert_eq!(rows[0].units, ["R;D"]);
                assert!(rows[0].company.is_empty());
                let copy: Vec<Organization> = created(rows).unwrap();
                assert_eq!(copy[0].department.as_deref(), Some("R;D"));
            }),
            None
        );
        assert_eq!(
            edited::<Organization>(&stored, |rows| rows[0].units[0] = "Sales".into()),
            Some(json!([{"department":"Sales","jobDescription":"Lab"}]))
        );
    }

    #[test]
    fn a_job_can_have_a_title_alone() {
        let hidden = json!({"name": "", "jobDescription": "Payroll"});
        let stored = json!([{"title": "Clerk", "department": "Sales"}, hidden]);
        let entries: Vec<Organization> = serde_json::from_value(stored.clone()).expect("entries");
        let rows = shown("people/c1", Some(&entries));
        assert_eq!(rows.len(), 1);
        assert_eq!(
            (rows[0].company.as_str(), rows[0].title.as_deref()),
            ("", Some("Clerk"))
        );
        let send =
            |change: fn(&mut Vec<ContactOrganization>)| edited::<Organization>(&stored, change);
        assert_eq!(send(|_| {}), None);
        assert_eq!(
            send(|rows| rows[0].title = Some("Manager".into())),
            Some(json!([{"title": "Manager", "department": "Sales"}, hidden]))
        );
        assert_eq!(
            send(|rows| rows[0].company = "Acme".into()),
            Some(json!([{"name": "Acme", "title": "Clerk", "department": "Sales"}, hidden]))
        );
        // A form's empty box is an absent title, and no empty name is written.
        let named = json!([{"name": "Acme"}]);
        assert_eq!(
            edited::<Organization>(&named, |rows| {
                rows[0].title = Some(String::new());
                rows[0].units = vec![String::new()];
            }),
            None
        );
        assert_eq!(
            edited::<Organization>(&json!([{"name": "", "title": "Clerk"}]), |rows| {
                rows[0].title = Some("Manager".into());
            }),
            Some(json!([{"title": "Manager"}]))
        );
        // Emptied, it is removed with what it did not show.
        assert_eq!(
            send(|rows| {
                rows[0].title = Some(String::new());
                rows[0].units[0].clear();
            }),
            Some(json!([hidden]))
        );
        let row = |name: &str, title: &str| ContactOrganization {
            id: None,
            units: Vec::new(),
            company: name.into(),
            title: Some(title.into()),
        };
        let new: Vec<Organization> =
            created(&[row("", "Clerk"), row("", ""), row("Acme", "")]).expect("rows");
        assert_eq!(
            serde_json::to_value(new).expect("json"),
            json!([{"title": "Clerk"}, {"name": "Acme"}])
        );
    }
}
