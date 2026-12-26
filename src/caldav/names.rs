//! Per-reader calendar properties. Display names retain their original keys.

use axum::{http::StatusCode, response::Response};
use roxmltree::{Document, ParsingOptions};
use tracing::warn;

use super::SETTINGS;
use super::xml::{escape, multistatus, prop_text, response, status};
use crate::{http::AppState, state::StateStore};

const DAV: &str = "DAV:";
const APPLE: &str = "http://apple.com/ns/ical/";
const CALDAV: &str = "urn:ietf:params:xml:ns:caldav";
const ICAL: &str = "urn:ietf:params:xml:ns:icalendar";
const CALINO: &str = "http://calino.app/ns/";

// XML prefixes here are for responses only; clients choose their own.
const FIELDS: &[(&str, &str, &str)] = &[
    (DAV, "displayname", "d:displayname"),
    (APPLE, "calendar-color", "a:calendar-color"),
    (APPLE, "calendar-order", "a:calendar-order"),
    (CALDAV, "calendar-description", "c:calendar-description"),
    (ICAL, "COLOR", "i:COLOR"),
];

fn key(path: &str, field: &str) -> String {
    if field == "d:displayname" {
        path.into()
    } else {
        format!("{path}{field}")
    }
}

pub(super) fn named(state: &AppState, names: &str, path: &str, default: &str) -> Vec<String> {
    properties(state.documents.as_deref(), names, path, default)
}

pub(super) fn properties(
    store: Option<&StateStore>,
    names: &str,
    path: &str,
    default: &str,
) -> Vec<String> {
    let saved = store
        .and_then(|s| s.documents_with_prefix(names, path).ok())
        .unwrap_or_default();
    let mut props = Vec::new();
    for &(_, _, field) in FIELDS {
        let name = key(path, field);
        if let Some((_, value)) = saved.iter().find(|(k, _)| *k == name) {
            props.push(prop_text(field, value));
        } else if field == "d:displayname" {
            props.push(prop_text(field, default));
        }
    }
    props
}

/// Validate the entire patch before writing. A failed property cancels even
/// a valid rename in the same request (RFC 4918 §9.2).
pub(super) fn patch(store: &StateStore, names: &str, path: &str, body: &str) -> Response {
    let bad = || status(StatusCode::BAD_REQUEST);
    let options = ParsingOptions {
        nodes_limit: 1024,
        ..Default::default()
    };
    let Ok(doc) = Document::parse_with_options(body, options) else {
        return bad();
    };
    let root = doc.root_element();
    if !root.has_tag_name((DAV, "propertyupdate")) {
        return bad();
    }
    let mut writes = Vec::new();
    let mut accepted = Vec::new();
    let mut denied = Vec::new();
    for instruction in root.children().filter(|n| n.is_element()) {
        let remove = instruction.has_tag_name((DAV, "remove"));
        if !remove && !instruction.has_tag_name((DAV, "set")) {
            return bad();
        }
        let Some(props) = instruction.first_element_child() else {
            return bad();
        };
        if !props.has_tag_name((DAV, "prop"))
            || props.next_sibling_element().is_some()
            || props.first_element_child().is_none()
        {
            return bad();
        }
        for node in props.children().filter(|n| n.is_element()) {
            if remove && node.has_children() {
                return bad();
            }
            let tag = node.tag_name();
            // This marker is built in, not a document in the settings collection.
            if path == SETTINGS
                && node.has_tag_name((CALINO, "X-CALINO-SETTINGS-CALENDAR"))
                && !remove
                && node.text() == Some("1")
                && node.first_element_child().is_none()
            {
                accepted.push(format!("<X-CALINO-SETTINGS-CALENDAR xmlns=\"{CALINO}\"/>"));
                continue;
            }
            let Some(&(_, _, field)) = FIELDS
                .iter()
                .find(|&&(ns, local, _)| node.has_tag_name((ns, local)))
            else {
                denied.push(format!(
                    "<{} xmlns=\"{}\"/>",
                    tag.name(),
                    escape(tag.namespace().unwrap_or_default())
                ));
                continue;
            };
            if node.first_element_child().is_some() {
                return bad();
            }
            let text: String = node
                .children()
                .filter(|n| n.is_text())
                .filter_map(|n| n.text())
                .collect();
            let value = if remove || (field == "d:displayname" && text.trim().is_empty()) {
                None
            } else if field == "d:displayname" {
                Some(text.trim().to_owned())
            } else {
                Some(text)
            };
            writes.push((key(path, field), value));
            accepted.push(format!("<{field}/>"));
        }
    }
    if !denied.is_empty() {
        let mut result = format!("<d:response><d:href>{}</d:href>", escape(path));
        for (props, code) in [
            (denied, "403 Forbidden"),
            (accepted, "424 Failed Dependency"),
        ] {
            if !props.is_empty() {
                result.push_str(&format!("<d:propstat><d:prop>{}</d:prop><d:status>HTTP/1.1 {code}</d:status></d:propstat>", props.concat()));
            }
        }
        result.push_str("</d:response>");
        return multistatus(vec![result]);
    }
    if accepted.is_empty() {
        return bad();
    }
    if let Err(err) = store.patch_documents(
        names,
        writes.iter().map(|(k, v)| (k.as_str(), v.as_deref())),
    ) {
        warn!(path, %err, "caldav properties not stored");
        return status(StatusCode::INTERNAL_SERVER_ERROR);
    }
    multistatus(vec![response(path, &accepted)])
}
