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
    AddressChange, ContactEntry, ContactEntryId, EntryIds, address_id, pair, settled, unchanged,
};
use bifrost_types::{ContactAddress, ContactEmail, ContactOrganization, ContactPhone};
use serde::Serialize;
use serde_json::{Map, Value};

use super::people_kind;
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
    let primary = metadata.and_then(|metadata| metadata.primary);
    entry.show(id, primary.unwrap_or(false))
}

fn is_own(metadata: Option<&FieldMetadata>) -> bool {
    metadata
        .and_then(|metadata| metadata.source_member("type"))
        .is_none_or(|kind| kind == "CONTACT")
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
    super::non_empty(rows.iter().map(|row| {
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
    let new = new.iter().map(E::settle).collect::<Vec<_>>();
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
        let mut row = ContactAddress {
            id: None,
            kind: people_kind(self.kind.clone(), self.formatted_type.clone()),
            formatted: self.formatted_value.clone(),
            street: self
                .street_address
                .as_deref()
                .map(|street| street.lines().map(ToString::to_string).collect())
                .unwrap_or_default(),
            locality: self.city.clone(),
            region: self.region.clone(),
            postal_code: self.postal_code.clone(),
            country: self.country.clone(),
            is_primary: primary,
        };
        row.id = Some(address_id(id, &row));
        Some(row)
    }

    fn new(row: &ContactAddress) -> Self {
        let row = row.clone();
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
            street_address,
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
            self.street_address = street_address;
        }
        self.city = city;
        self.region = region;
        self.postal_code = postal_code;
        self.country = country;
        self.kind = kind;
        // The user was not shown these as parts, so they stay beside a
        // correction, and go when the place they are in does.
        for (stale, member) in [
            (change.country, "countryCode"),
            (change.locality, "poBox"),
            (
                change.street && !share_a_word(&old.street, &new.street),
                "extendedAddress",
            ),
        ] {
            if stale {
                self.extra.remove(member);
            }
        }
    }

    fn settle(row: &ContactAddress) -> ContactAddress {
        settled(row)
    }

    fn is_primary(row: &ContactAddress) -> bool {
        row.is_primary
    }
}

/// Whether one street can be a correction of the other.
fn share_a_word(old: &[String], new: &[String]) -> bool {
    let words = |lines: &[String]| {
        lines
            .iter()
            .flat_map(|line| line.split_whitespace())
            .map(str::to_lowercase)
            .collect::<Vec<_>>()
    };
    let old = words(old);
    words(new).iter().any(|word| old.contains(word))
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
            name: self.name.clone()?,
            title: self.title.clone(),
        })
    }

    fn new(row: &ContactOrganization) -> Self {
        Self {
            name: Some(row.name.clone()),
            title: row.title.clone(),
            ..Self::default()
        }
    }

    fn edit(&mut self, old: &ContactOrganization, new: &ContactOrganization) {
        if old.name != new.name {
            self.name = Some(new.name.clone());
            // They say which company it is, as the name does.
            for member in ["phoneticName", "symbol", "domain"] {
                self.extra.remove(member);
            }
        }
        self.title.clone_from(&new.title);
    }

    fn is_primary(_row: &ContactOrganization) -> bool {
        false
    }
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
                |row| row.street = vec!["3 High St".into()],
                vec!["formattedValue"],
                ("streetAddress", "3 High St"),
            ),
            (
                |row| row.street = vec!["90 River Road".into()],
                vec!["formattedValue", "extendedAddress"],
                ("streetAddress", "90 River Road"),
            ),
            (
                |row| row.locality = Some("Bergen".into()),
                vec!["formattedValue", "poBox"],
                ("city", "Bergen"),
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
            edited::<Organization>(&stored, |rows| rows[0].name = "Acme Ltd".into()),
            Some(expected)
        );
    }
}
