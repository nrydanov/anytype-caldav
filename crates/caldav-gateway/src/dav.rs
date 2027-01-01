//! Read a single CalDAV collection and translate resource URLs for the proxy.

use crate::{
    db::{Checkpoint, Resource, Snapshot},
    schedule,
};
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use reqwest::{Client, Url};
use roxmltree::{Document, Node};
use std::time::Duration;

pub const DAV: &str = "DAV:";
pub const CAL: &str = "urn:ietf:params:xml:ns:caldav";
pub const LOCAL: &str = "/dav/calendars/work/";

const QUERY: &str = "<c:calendar-query xmlns:d=\"DAV:\" xmlns:c=\"urn:ietf:params:xml:ns:caldav\">\
    <d:prop><d:getetag/><c:calendar-data/></d:prop>\
    <c:filter>\
        <c:comp-filter name=\"VCALENDAR\"><c:comp-filter name=\"VEVENT\"/></c:comp-filter>\
    </c:filter>\
</c:calendar-query>";

pub struct Dav {
    pub collection: Url,
    pub anytype_tasks: bool,
    client: Client,
    user: String,
    pass: String,
}

impl Dav {
    pub fn new(
        collection: Url,
        user: String,
        pass: String,
        upstream_ip: Option<std::net::IpAddr>,
    ) -> Result<Self> {
        ensure!(
            collection.username().is_empty()
                && collection.password().is_none()
                && collection.query().is_none()
                && collection.fragment().is_none()
                && collection.path().ends_with('/'),
            "expect a collection URL ending in /"
        );
        let mut client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(25));
        if let Some(ip) = upstream_ip {
            let host = collection
                .host_str()
                .context("collection has no hostname")?;
            let port = collection
                .port_or_known_default()
                .context("collection has no port")?;
            client = client.no_proxy().resolve(host, (ip, port).into());
        }
        Ok(Self {
            collection,
            anytype_tasks: false,
            user,
            pass,
            client: client.build()?,
        })
    }

    pub fn request(&self, method: reqwest::Method, url: Url) -> Result<reqwest::RequestBuilder> {
        self.request_as(method, url, None)
    }

    pub fn request_as(
        &self,
        method: reqwest::Method,
        url: Url,
        auth: Option<&reqwest::header::HeaderValue>,
    ) -> Result<reqwest::RequestBuilder> {
        self.suffix(&url)?;
        let request = self.client.request(method, url);
        Ok(match auth {
            Some(h) => request.header(reqwest::header::AUTHORIZATION, h.clone()),
            None => request.basic_auth(&self.user, Some(&self.pass)),
        })
    }

    pub fn account(&self) -> &str {
        &self.user
    }

    /// Synthetic DAV discovery and private push routes do not themselves hit CalDAV.
    /// Ask the upstream root for an authenticated principal; never follow a redirect.
    pub async fn verify_principal(&self, auth: &reqwest::header::HeaderValue) -> Result<bool> {
        let response = self
            .client
            .request(
                reqwest::Method::from_bytes(b"PROPFIND")?,
                self.collection.join("/")?,
            )
            .header(reqwest::header::AUTHORIZATION, auth.clone())
            .header("Depth", "0")
            .header("Content-Type", "application/xml")
            .body(
                "<d:propfind xmlns:d=\"DAV:\">\
                    <d:prop><d:current-user-principal/></d:prop>\
                </d:propfind>",
            )
            .send()
            .await?;
        if matches!(response.status().as_u16(), 401 | 403) {
            return Ok(false);
        }
        ensure!(
            response.status().as_u16() == 207,
            "upstream principal unavailable"
        );
        let bytes = limited_body(response).await?;
        let doc = Document::parse(std::str::from_utf8(&bytes)?)?;
        Ok(doc
            .root_element()
            .children()
            .filter(|n| n.has_tag_name((DAV, "response")))
            .flat_map(|n| n.children())
            .filter(|n| n.has_tag_name((DAV, "propstat")))
            .any(|n| {
                child(n, DAV, "status")
                    .and_then(|s| s.text())
                    .and_then(|s| s.split_whitespace().nth(1))
                    == Some("200")
                    && child(n, DAV, "prop")
                        .and_then(|p| child(p, DAV, "current-user-principal"))
                        .and_then(|p| child(p, DAV, "href"))
                        .and_then(|h| h.text())
                        .is_some_and(|s| !s.trim().is_empty())
            }))
    }

    pub fn suffix<'a>(&self, url: &'a Url) -> Result<&'a str> {
        ensure!(
            url.origin() == self.collection.origin()
                && url.query().is_none()
                && url.fragment().is_none(),
            "outside configured collection"
        );
        let suffix = url
            .path()
            .strip_prefix(self.collection.path())
            .context("outside configured collection")?;
        valid_suffix(suffix)?;
        Ok(suffix)
    }

    async fn report(&self, body: String) -> Result<reqwest::Response> {
        self.request(
            reqwest::Method::from_bytes(b"REPORT")?,
            self.collection.clone(),
        )?
        .header("Depth", "1")
        .header("Content-Type", "application/xml; charset=utf-8")
        .body(body)
        .send()
        .await
        .map_err(Into::into)
    }

    pub async fn read(
        &self,
        tz: Tz,
        now: DateTime<Utc>,
        checkpoint: &Checkpoint,
    ) -> Result<Snapshot> {
        // Even an unchanged recurring resource needs a fresh expansion before its 7-day horizon ends.
        let refresh = checkpoint
            .full_at
            .is_none_or(|t| now.timestamp() - t >= 86400 || t > now.timestamp());
        if refresh || checkpoint.token.is_some() {
            let previous = if refresh {
                None
            } else {
                checkpoint.token.as_deref()
            };
            let body = format!(
                "<d:sync-collection xmlns:d=\"DAV:\" xmlns:c=\"urn:ietf:params:xml:ns:caldav\">\
                    <d:sync-token>{}</d:sync-token>\
                    <d:sync-level>1</d:sync-level>\
                    <d:prop><d:getetag/><c:calendar-data/></d:prop>\
                </d:sync-collection>",
                escape(previous.unwrap_or_default())
            );
            let res = self.report(body).await?;
            if res.status().as_u16() == 207 {
                let bytes = limited_body(res).await?;
                if let Ok(snapshot) = self.parse_snapshot(
                    std::str::from_utf8(&bytes)?,
                    tz,
                    now,
                    previous.is_none(),
                    true,
                ) {
                    return Ok(snapshot);
                }
                // Some servers ignore the requested properties in sync reports. Never commit a partial delta.
            } else {
                ensure!(
                    matches!(res.status().as_u16(), 400 | 403 | 405 | 409 | 410 | 501),
                    "sync REPORT failed: {}",
                    res.status().as_u16()
                );
            }
        }
        let res = self
            .report(if self.anytype_tasks {
                QUERY.replace("<c:comp-filter name=\"VEVENT\"/>", "")
            } else {
                QUERY.into()
            })
            .await?;
        ensure!(
            res.status().as_u16() == 207,
            "query REPORT failed: {}",
            res.status().as_u16()
        );
        let bytes = limited_body(res).await?;
        self.parse_snapshot(std::str::from_utf8(&bytes)?, tz, now, true, false)
    }

    fn parse_snapshot(
        &self,
        xml: &str,
        tz: Tz,
        now: DateTime<Utc>,
        full: bool,
        sync: bool,
    ) -> Result<Snapshot> {
        let doc = Document::parse(xml)?;
        let root = doc.root_element();
        ensure!(
            root.has_tag_name((DAV, "multistatus")),
            "expected DAV multistatus"
        );
        let token = if sync {
            Some(
                child(root, DAV, "sync-token")
                    .and_then(|n| n.text())
                    .filter(|s| !s.is_empty())
                    .context("missing sync token")?
                    .to_owned(),
            )
        } else {
            None
        };
        let mut removed = Vec::new();
        let mut result = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for r in root.children().filter(|n| n.is_element()) {
            if r.has_tag_name((DAV, "sync-token")) {
                continue;
            }
            ensure!(
                r.has_tag_name((DAV, "response")),
                "unexpected or incomplete REPORT"
            );
            let href = child(r, DAV, "href")
                .and_then(|n| n.text())
                .context("missing resource href")?;
            let url = self.collection.join(href)?;
            let suffix = self.suffix(&url)?;
            ensure!(!suffix.is_empty(), "expected resource");
            ensure!(seen.insert(suffix.to_string()), "duplicate response href");
            if !full
                && child(r, DAV, "status")
                    .and_then(|n| n.text())
                    .and_then(|s| s.split_whitespace().nth(1))
                    == Some("404")
            {
                removed.push(suffix.into());
                continue;
            }
            let mut ics = None;
            let mut etag = None;
            ensure!(child(r, DAV, "status").is_none(), "resource read failed");
            for ps in r.children().filter(|n| n.has_tag_name((DAV, "propstat"))) {
                if child(ps, DAV, "status")
                    .and_then(|n| n.text())
                    .and_then(|s| s.split_whitespace().nth(1))
                    != Some("200")
                {
                    continue;
                }
                if let Some(p) = child(ps, DAV, "prop") {
                    ics = ics.or_else(|| child(p, CAL, "calendar-data").and_then(|n| n.text()));
                    etag = etag.or_else(|| child(p, DAV, "getetag").and_then(|n| n.text()));
                }
            }
            let alarms = schedule::alarms_for_collection(
                ics.context("incomplete calendar-data")?,
                tz,
                now - chrono::Duration::hours(1),
                now + chrono::Duration::days(7),
                self.anytype_tasks,
            )?;
            result.push(Resource {
                href: suffix.into(),
                etag: etag.context("missing ETag")?.into(),
                alarms,
            });
        }
        Ok(Snapshot {
            full,
            token,
            updates: result,
            removed,
        })
    }
}

pub fn valid_suffix(s: &str) -> Result<()> {
    let low = s.to_ascii_lowercase();
    ensure!(
        !s.contains(['/', ':', '\\', '?', '#'])
            && !matches!(s, "." | "..")
            && !["%2f", "%5c", "%2e", "%00", "%25"]
                .iter()
                .any(|x| low.contains(x)),
        "invalid resource path"
    );
    Ok(())
}

pub async fn limited_body(mut res: reqwest::Response) -> Result<Vec<u8>> {
    const MAX: usize = 16 * 1024 * 1024;
    let mut bytes = Vec::new();
    while let Some(chunk) = res.chunk().await? {
        ensure!(
            bytes.len() + chunk.len() <= MAX,
            "DAV response exceeds size limit"
        );
        bytes.extend_from_slice(&chunk)
    }
    Ok(bytes)
}

fn child<'a, 'i>(n: Node<'a, 'i>, ns: &str, name: &str) -> Option<Node<'a, 'i>> {
    n.children().find(|c| c.has_tag_name((ns, name)))
}

pub fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Change DAV href text only; calendar-data, ETags and XML namespaces stay intact.
pub fn rewrite(xml: &str, mut map: impl FnMut(&str) -> Result<String>) -> Result<String> {
    let doc = Document::parse(xml)?;
    let mut out = xml.to_string();
    let mut edits = Vec::new();
    for n in doc.descendants().filter(|n| n.has_tag_name((DAV, "href"))) {
        if let Some(text) = n.first_child() {
            ensure!(
                text.is_text() && text.next_sibling().is_none(),
                "invalid href"
            );
            edits.push((text.range(), escape(&map(text.text().unwrap_or_default())?)));
        }
    }
    for (range, text) in edits.into_iter().rev() {
        out.replace_range(range, &text);
    }
    Ok(out)
}

/// Operator-only discovery. Never follow a cross-origin principal/home href with credentials.
pub async fn discover(entry: Url, user: &str, pass: &str) -> Result<Vec<Url>> {
    ensure!(
        entry.scheme() == "https"
            && entry.username().is_empty()
            && entry.password().is_none()
            && entry.fragment().is_none()
            && entry.query().is_none(),
        "use a credential-free HTTPS discovery URL"
    );
    let client = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(25))
        .build()?;
    let mut target = entry.clone();
    for (prop, ns) in [
        ("current-user-principal", DAV),
        ("calendar-home-set", CAL),
        ("resourcetype", DAV),
    ] {
        let depth = if prop == "resourcetype" { "1" } else { "0" };
        let req = format!(
            r#"<d:propfind xmlns:d="DAV:"><d:prop><p:{prop} xmlns:p="{ns}"/></d:prop></d:propfind>"#
        );
        let res = client
            .request(reqwest::Method::from_bytes(b"PROPFIND")?, target.clone())
            .basic_auth(user, Some(pass))
            .header("Depth", depth)
            .header("Content-Type", "application/xml")
            .body(req)
            .send()
            .await?;
        ensure!(
            res.status().as_u16() == 207,
            "discovery returned {} (use the final DAV entry URL)",
            res.status()
        );
        let bytes = limited_body(res).await?;
        let doc = Document::parse(std::str::from_utf8(&bytes)?)?;
        let mut found = Vec::new();
        for r in doc
            .root_element()
            .children()
            .filter(|n| n.has_tag_name((DAV, "response")))
        {
            for ps in r.children().filter(|n| n.has_tag_name((DAV, "propstat"))) {
                if child(ps, DAV, "status")
                    .and_then(|n| n.text())
                    .and_then(|s| s.split_whitespace().nth(1))
                    != Some("200")
                {
                    continue;
                }
                let Some(v) = child(ps, DAV, "prop").and_then(|p| child(p, ns, prop)) else {
                    continue;
                };
                let h = if prop == "resourcetype" {
                    if child(v, CAL, "calendar").is_none() {
                        continue;
                    }
                    child(r, DAV, "href")
                } else {
                    child(v, DAV, "href")
                };
                if let Some(href) = h.and_then(|n| n.text()) {
                    let url = target.join(href)?;
                    ensure!(
                        url.origin() == entry.origin()
                            && url.username().is_empty()
                            && url.password().is_none()
                            && url.query().is_none()
                            && url.fragment().is_none(),
                        "unexpected discovery origin or credentials"
                    );
                    found.push(url);
                }
            }
        }
        if prop == "resourcetype" {
            return Ok(found);
        }
        target = found
            .into_iter()
            .next()
            .context("missing DAV discovery property")?;
    }
    unreachable!()
}
