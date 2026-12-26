//! WebDAV responses: multistatus, properties, escaping and REPORT kinds.

use std::collections::HashMap;

use axum::{
    body::Body,
    http::{HeaderValue, StatusCode, header},
    response::Response,
};
use roxmltree::{Document, Node, ParsingOptions};

const CALDAV: &str = "urn:ietf:params:xml:ns:caldav";

#[derive(Debug, PartialEq)]
pub(super) enum Report {
    Tasks,
    TasksOnly,
    EventsOnly,
    SyncCollection,
    MultiGet(Vec<String>),
    Invalid,
}

/// Classify the root before looking for component filters. A multiget can
/// also mention VEVENT or VTODO inside the requested calendar-data property.
pub(super) fn report_kind(body: &str) -> Report {
    let options = ParsingOptions {
        nodes_limit: 100_000,
        ..Default::default()
    };
    let Ok(doc) = Document::parse_with_options(body, options) else {
        return Report::Invalid;
    };
    let root = doc.root_element();
    if root.has_tag_name(("DAV:", "sync-collection")) {
        return Report::SyncCollection;
    }
    if root.has_tag_name((CALDAV, "calendar-multiget")) {
        return multiget_hrefs(root).map_or(Report::Invalid, Report::MultiGet);
    }
    if !root.has_tag_name((CALDAV, "calendar-query")) {
        return Report::Invalid;
    }
    let asks = |name| {
        root.descendants()
            .any(|n| n.has_tag_name((CALDAV, "comp-filter")) && n.attribute("name") == Some(name))
    };
    match (asks("VEVENT"), asks("VTODO")) {
        (true, false) => Report::EventsOnly,
        (false, true) => Report::TasksOnly,
        _ => Report::Tasks,
    }
}

/// CoreDAV declares `xmlns` separately on each href. Only direct DAV:href
/// children name resources; never mistake a property for a requested URL.
fn multiget_hrefs(root: Node<'_, '_>) -> Option<Vec<String>> {
    let mut hrefs = Vec::new();
    for node in root.children().filter(|n| n.has_tag_name(("DAV:", "href"))) {
        if node.first_element_child().is_some() {
            return None;
        }
        let text: String = node
            .children()
            .filter(|n| n.is_text())
            .filter_map(|n| n.text())
            .collect();
        let uri = text.trim().parse::<axum::http::Uri>().ok()?;
        if !uri.path().starts_with('/') {
            return None;
        }
        hrefs.push(uri.path().to_owned());
    }
    (!hrefs.is_empty()).then_some(hrefs)
}

/// Answer a multiget in request order, including missing resources. Ordinary
/// calendar queries already had their members filtered by the caller.
pub(super) fn calendar_report<E: AsRef<str>, I: AsRef<str>>(
    report: &Report,
    members: impl Iterator<Item = (String, E, I)>,
) -> Response {
    let data = |href: &str, etag: &E, ics: &I| {
        response(
            href,
            &[
                prop_text("d:getetag", etag.as_ref()),
                prop_text("d:getcontenttype", "text/calendar"),
                prop_text("c:calendar-data", ics.as_ref()),
            ],
        )
    };
    let Report::MultiGet(hrefs) = report else {
        return multistatus(
            members
                .map(|(href, etag, ics)| data(&href, &etag, &ics))
                .collect(),
        );
    };
    let by_href: HashMap<_, _> = members
        .map(|(href, etag, ics)| (href, (etag, ics)))
        .collect();
    multistatus(hrefs.iter().map(|href| match by_href.get(href) {
        Some((etag, ics)) => data(href, etag, ics),
        None => format!(
            "<d:response><d:href>{}</d:href><d:status>HTTP/1.1 404 Not Found</d:status></d:response>",
            escape(href)
        ),
    }).collect())
}

pub(super) fn collection_props(
    components: &[&str],
    properties: &[String],
    ctag: &str,
    writable: bool,
) -> Vec<String> {
    let components: String = components
        .iter()
        .map(|component| format!("<c:comp name=\"{component}\"/>"))
        .collect();
    let mut props = vec![
        "<d:resourcetype><d:collection/><c:calendar/></d:resourcetype>".to_string(),
        format!(
            "<c:supported-calendar-component-set>{components}</c:supported-calendar-component-set>"
        ),
        // Changes whenever any member changes, so Calino can skip an unchanged
        // collection without listing it.
        prop_text("cs:getctag", ctag),
        if writable {
            "<d:current-user-privilege-set><d:privilege><d:read/></d:privilege><d:privilege><d:write/></d:privilege><d:privilege><d:write-content/></d:privilege><d:privilege><d:bind/></d:privilege><d:privilege><d:unbind/></d:privilege></d:current-user-privilege-set>".to_string()
        } else {
            "<d:current-user-privilege-set><d:privilege><d:read/></d:privilege></d:current-user-privilege-set>".to_string()
        },
    ];
    props.extend_from_slice(properties);
    props
}

pub(super) fn response(href: &str, props: &[String]) -> String {
    format!(
        "<d:response><d:href>{}</d:href><d:propstat><d:prop>{}</d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>",
        escape(href),
        props.concat()
    )
}

/// What a PROPFIND tells of a task or an event. Thunderbird fetches only the
/// members listed as `text/calendar` (`CalDavRequestHandlers.sys.mjs`).
pub(super) fn member_props(etag: &str) -> [String; 2] {
    [
        prop_text("d:getetag", etag),
        prop_text("d:getcontenttype", "text/calendar"),
    ]
}

pub(super) fn prop_text(name: &str, value: &str) -> String {
    format!("<{name}>{}</{name}>", escape(value))
}

pub(super) fn prop_href(name: &str, href: &str) -> String {
    format!("<{name}><d:href>{}</d:href></{name}>", escape(href))
}

pub(super) fn multistatus(responses: Vec<String>) -> Response {
    let body = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<d:multistatus xmlns:d=\"DAV:\" xmlns:c=\"urn:ietf:params:xml:ns:caldav\" xmlns:cs=\"http://calendarserver.org/ns/\" xmlns:a=\"http://apple.com/ns/ical/\" xmlns:i=\"urn:ietf:params:xml:ns:icalendar\">{}</d:multistatus>",
        responses.concat()
    );
    Response::builder()
        .status(StatusCode::MULTI_STATUS)
        .header(header::CONTENT_TYPE, "application/xml; charset=utf-8")
        .body(Body::from(body))
        .expect("valid response")
}

pub(super) fn options() -> Response {
    let mut response = status(StatusCode::OK);
    let out = response.headers_mut();
    out.insert(
        header::ALLOW,
        HeaderValue::from_static("OPTIONS, GET, HEAD, PROPFIND, PROPPATCH, REPORT, PUT, DELETE"),
    );
    out.insert("DAV", HeaderValue::from_static("1, 3, calendar-access"));
    response
}

pub(super) fn status(code: StatusCode) -> Response {
    Response::builder()
        .status(code)
        .body(Body::empty())
        .expect("static response")
}

/// XML text escaping. `calendar-data` must be escaped, not raw: a SUMMARY
/// with `&` or `<` would otherwise break the document for the whole listing.
pub(super) fn escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Calino's own bodies, from `CalDAVClient.ts` and tsdav's calendar-query.
    #[test]
    fn reports_are_classified_by_root_and_component_filters() {
        let todo = r#"<c:calendar-query xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav"><d:prop><d:getetag/><c:calendar-data/></d:prop><c:filter><c:comp-filter name="VCALENDAR"><c:comp-filter name="VTODO"/></c:comp-filter></c:filter></c:calendar-query>"#;
        let event = todo.replace("VTODO", "VEVENT");
        let sync = r#"<D:sync-collection xmlns:D="DAV:"><D:sync-token/><D:sync-level>1</D:sync-level></D:sync-collection>"#;
        assert_eq!(report_kind(todo), Report::TasksOnly);
        assert_eq!(
            report_kind(r#"<calendar-query xmlns="urn:ietf:params:xml:ns:caldav"/>"#),
            Report::Tasks
        );
        assert_eq!(report_kind(&event), Report::EventsOnly);
        assert_eq!(report_kind(sync), Report::SyncCollection);
    }

    /// Thunderbird's body after a PUT (`CalDavRequestHandlers.sys.mjs`).
    #[test]
    fn a_multiget_names_the_resources_it_asks_for() {
        let multiget = r#"<C:calendar-multiget xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav"><D:prop><D:getetag/><C:calendar-data/></D:prop><D:href>/dav/calendars/events/a.ics</D:href><D:href>https://host:8444/dav/calendars/events/b.ics</D:href></C:calendar-multiget>"#;
        assert_eq!(
            report_kind(multiget),
            Report::MultiGet(vec![
                "/dav/calendars/events/a.ics".to_string(),
                "/dav/calendars/events/b.ics".to_string()
            ])
        );
    }

    #[test]
    fn multiget_only_uses_direct_dav_hrefs_and_decodes_xml_once() {
        let body = r#"<calendar-multiget xmlns="urn:ietf:params:xml:ns:caldav">
          <prop xmlns="DAV:"><href>/not-a-resource</href></prop>
          <href xmlns="urn:other">/other</href>
          <href xmlns="DAV:"> /a&#46;ics </href>
          <d:href xmlns:d="DAV:" >/b&amp;amp;c.ics</d:href>
        </calendar-multiget>"#;
        assert_eq!(
            report_kind(body),
            Report::MultiGet(vec!["/a.ics".into(), "/b&amp;c.ics".into()])
        );
    }

    #[test]
    fn calendar_data_is_escaped() {
        let prop = prop_text("c:calendar-data", "SUMMARY:Tom & Jerry <3");
        assert_eq!(
            prop,
            "<c:calendar-data>SUMMARY:Tom &amp; Jerry &lt;3</c:calendar-data>"
        );
    }
}
