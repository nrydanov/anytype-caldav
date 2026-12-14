//! Meeting membership is a pair of object relations, not space membership.
//! Email identifies a person on the wire; a profile id identifies them at rest.
use std::collections::{BTreeMap, BTreeSet};

use anytype::{
    objects::Object,
    properties::{PropertyValue, SetProperty},
};
use futures::StreamExt;
use icalendar::{Component, Property};

use super::{AnytypeEvents, EventWriteError, SourceError, transport};
use crate::anytype_source::{PARTICIPANT_PREFIX, PROFILE_TYPE_KEY};

#[derive(Clone, PartialEq, Eq)]
pub struct Person {
    pub email: String,
    pub name: Option<String>,
}

// Event plans are logged at info level. Don't copy addresses into the log.
impl std::fmt::Debug for Person {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Person")
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct People {
    pub attendees: Vec<Person>,
    pub organizer: Option<Person>,
    /// Anytype-only links (e.g. a person without email). A client that
    /// couldn't see them cannot remove them by editing the other guests.
    pub unlisted: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct PeoplePatch {
    pub attendees: Option<Vec<Person>>,
    pub keep: Vec<String>,
    pub organizer: Option<Option<Person>>,
}

/// Only single mailboxes, never a mailto recipient list or header fields.
fn email(raw: &str) -> Option<String> {
    let raw = raw.trim();
    let (local, domain) = raw.split_once('@')?;
    if local.is_empty()
        || domain.is_empty()
        || domain.contains('@')
        || raw.chars().any(|c| c.is_whitespace() || c.is_control())
        || raw.contains([',', ';', ':', '?', '#', '<', '>', '"', '\\'])
        || raw.len() > 254
    {
        return None;
    }
    Some(raw.to_lowercase())
}

impl Person {
    pub(super) fn profile(object: &Object) -> Option<Self> {
        let PropertyValue::Email { email: value } = &object.get_property("email")?.value else {
            return None;
        };
        Some(Self {
            email: email(value)?,
            name: object.name.clone(),
        })
    }

    fn parse(prop: &Property) -> Result<Self, EventWriteError> {
        let address = prop
            .value()
            .split_once(':')
            .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("mailto"))
            .and_then(|(_, address)| email(address))
            .ok_or(EventWriteError::InvalidMailbox)?;
        let name = prop
            .params()
            .get("CN")
            .map(|cn| cn.value().trim())
            .filter(|s| !s.is_empty())
            .map(|s| s.replace("^'", "\"").replace("^^", "^"));
        Ok(Self {
            email: address,
            name,
        })
    }

    fn property(&self, key: &str) -> Property {
        let mut prop = Property::new(key, format!("mailto:{}", self.email));
        if let Some(name) = &self.name {
            // RFC 6868; quote commas as well as colons and semicolons.
            let name = name
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .replace('^', "^^")
                .replace('"', "^'");
            if !name.is_empty() && !name.chars().any(char::is_control) {
                prop.add_parameter("CN", &format!("\"{name}\""));
            }
        }
        prop
    }
}

impl People {
    pub(super) fn parse(event: &icalendar::Event) -> Result<Self, EventWriteError> {
        let mut seen = BTreeSet::new();
        let mut attendees = Vec::new();
        for prop in event
            .multi_properties()
            .get("ATTENDEE")
            .into_iter()
            .flatten()
        {
            let person = Person::parse(prop)?;
            if seen.insert(person.email.clone()) {
                attendees.push(person);
            }
        }
        Ok(Self {
            attendees,
            organizer: event
                .properties()
                .get("ORGANIZER")
                .map(Person::parse)
                .transpose()?,
            unlisted: vec![],
        })
    }

    pub(super) fn render(&self, event: &mut icalendar::Event) {
        if let Some(person) = &self.organizer {
            event.append_property(person.property("ORGANIZER"));
        }
        for person in &self.attendees {
            event.append_multi_property(person.property("ATTENDEE"));
        }
    }

    fn addresses(&self) -> BTreeSet<&str> {
        self.attendees.iter().map(|p| p.email.as_str()).collect()
    }

    pub(super) fn changes_from(&self, stored: &Self) -> PeoplePatch {
        // CN is a hint for *new* cards, never permission to rename a person.
        let changed = self.addresses() != stored.addresses();
        let organizer_changed = self.organizer.as_ref().map(|p| &p.email)
            != stored.organizer.as_ref().map(|p| &p.email);
        PeoplePatch {
            attendees: changed.then(|| self.attendees.clone()),
            keep: if changed {
                stored.unlisted.clone()
            } else {
                vec![]
            },
            organizer: organizer_changed.then(|| self.organizer.clone()),
        }
    }
}

impl PeoplePatch {
    pub(super) fn is_empty(&self) -> bool {
        self.attendees.is_none() && self.organizer.is_none()
    }
}

#[derive(Default)]
pub(super) struct Directory {
    by_id: BTreeMap<String, Person>,
    // None indicates an ambiguous email. Never choose a profile arbitrarily.
    by_email: BTreeMap<String, Option<String>>,
}

impl Directory {
    fn insert(&mut self, profile: &Object) {
        if profile.archived {
            return;
        }
        let Some(person) = Person::profile(profile) else {
            return;
        };
        self.by_email
            .entry(person.email.clone())
            .and_modify(|id| {
                if id.as_ref() != Some(&profile.id) {
                    *id = None;
                }
            })
            .or_insert_with(|| Some(profile.id.clone()));
        for id in profile.get_property_array("links").unwrap_or_default() {
            if id.starts_with(PARTICIPANT_PREFIX) {
                self.by_id.insert(id, person.clone());
            }
        }
        self.by_id.insert(profile.id.clone(), person);
    }

    pub(super) fn people(&self, object: &Object) -> People {
        let mut people = People::default();
        let mut seen = BTreeSet::new();
        for id in object.get_property_array("attendees").unwrap_or_default() {
            if let Some(person) = self.by_id.get(&id) {
                if seen.insert(&person.email) {
                    people.attendees.push(person.clone());
                }
            } else {
                people.unlisted.push(id);
            }
        }
        people.organizer = object
            .get_property_array("organizer")
            .unwrap_or_default()
            .iter()
            .find_map(|id| self.by_id.get(id).cloned());
        people
    }
}

impl AnytypeEvents {
    // One paged search for the whole event collection, not one GET per guest.
    pub(super) async fn directory(&self) -> Result<Directory, SourceError> {
        let page = self
            .client
            .search_in(&self.space_id)
            .types([PROFILE_TYPE_KEY])
            .execute()
            .await
            .map_err(transport)?;
        let mut stream = page.into_stream();
        let mut directory = Directory::default();
        while let Some(profile) = stream.next().await {
            directory.insert(&profile.map_err(transport)?);
        }
        Ok(directory)
    }

    pub(super) async fn people_properties(
        &self,
        patch: &PeoplePatch,
    ) -> Result<Vec<serde_json::Value>, SourceError> {
        if !self.event_people || patch.is_empty() {
            return Ok(vec![]);
        }
        // Serialize lookup + creation across concurrent PUTs to this space.
        let _guard = self.profile_writes.lock().await;
        let mut ids = self.directory().await?.by_email;
        let attendees = patch.attendees.as_deref().unwrap_or_default();
        let organizer = patch.organizer.as_ref().and_then(Option::as_ref);
        let wanted = attendees.iter().chain(organizer);
        if wanted
            .clone()
            .any(|p| matches!(ids.get(&p.email), Some(None)))
        {
            return Err(SourceError::AmbiguousEmail);
        }
        for person in wanted {
            if ids.contains_key(&person.email) {
                continue;
            }
            let profile = self
                .client
                .new_object(&self.space_id, PROFILE_TYPE_KEY)
                .name(person.name.as_deref().unwrap_or(&person.email))
                .set_email("email", &person.email)
                .create()
                .await
                .map_err(transport)?;
            ids.insert(person.email.clone(), Some(profile.id));
        }
        let mut properties = vec![];
        if patch.attendees.is_some() {
            let links: Vec<_> = attendees
                .iter()
                .filter_map(|p| ids[&p.email].as_ref())
                .chain(&patch.keep)
                .collect();
            properties.push(serde_json::json!({"key":"attendees", "objects":links}));
        }
        if patch.organizer.is_some() {
            let links: Vec<_> = organizer
                .and_then(|p| ids[&p.email].as_ref())
                .into_iter()
                .collect();
            properties.push(serde_json::json!({"key":"organizer", "objects":links}));
        }
        Ok(properties)
    }
}
