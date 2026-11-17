//! The Notion side: one database per workspace, one page per [`Page`].
//!
//! Three requests cover it (API version `2022-06-28`): create the database
//! below a parent page that the integration can see, create a page, and
//! update the properties of a page. The request bodies are built by pure
//! functions so that tests can read them.
//!
//! Limits of the API that shape the bodies: a text object holds at most
//! 2000 characters, a block list at most 100 blocks.

use std::time::Duration;

use serde_json::{json, Value};

use crate::outbox::Pending;
use crate::{Kind, Page, Section, Status};

const API_BASE: &str = "https://api.notion.com";
const API_VERSION: &str = "2022-06-28";
/// Below the 2000 limit, which Notion counts in UTF-16 units.
const TEXT_CHUNK: usize = 1800;
const MAX_BLOCKS: usize = 100;
/// The most text objects in one block.
const MAX_CHUNKS: usize = 90;

pub struct NotionClient {
    http: reqwest::Client,
    token: String,
    base: String,
}

impl NotionClient {
    pub fn new(token: impl Into<String>) -> Self {
        Self::with_base(token, API_BASE)
    }

    /// A client for another host (test seam).
    pub fn with_base(token: impl Into<String>, base: impl Into<String>) -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .unwrap_or_default();
        NotionClient {
            http,
            token: token.into(),
            base: base.into().trim_end_matches('/').to_string(),
        }
    }

    async fn send(&self, method: reqwest::Method, path: &str, body: Option<&Value>) -> Result<Value, String> {
        let mut req = self
            .http
            .request(method, format!("{}{path}", self.base))
            .bearer_auth(&self.token)
            .header("Notion-Version", API_VERSION);
        if let Some(body) = body {
            req = req.json(body);
        }
        let res = req
            .send()
            .await
            .map_err(|e| format!("Notion is not reachable: {e}"))?;
        let status = res.status();
        let value: Value = res.json().await.unwrap_or(Value::Null);
        if status.is_success() {
            return Ok(value);
        }
        let message = value.get("message").and_then(Value::as_str).unwrap_or("no message");
        Err(format!("Notion {}: {message}", status.as_u16()))
    }

    /// Find out what `target.url` names and make it ready.
    ///
    /// The URL (or id) is of a database or of a page:
    /// - a database gets one row per entry. The properties that it lacks
    ///   are added; its own columns and rows are not touched. The entry
    ///   title goes into the title column it already has, whatever its name.
    /// - a page gets a new database below it, named `database_title`.
    /// - a page with `target.journal` becomes a journal instead: each entry
    ///   is appended to the end of the page as text, and nothing is created.
    pub async fn prepare(&self, target: &Target) -> Result<Database, String> {
        let id = normalize_id(&target.url).ok_or("The Notion URL is not valid")?;
        // Not a database (or not shared): Notion answers with an error
        // either way, so try the page. When nothing is shared, the page
        // error says so.
        let Ok(db) = self
            .send(reqwest::Method::GET, &format!("/v1/databases/{id}"), None)
            .await
        else {
            if target.journal {
                let page = self
                    .send(reqwest::Method::GET, &format!("/v1/pages/{id}"), None)
                    .await?;
                return Ok(Database {
                    id: id_of(&page)?,
                    url: url_of(&page),
                    title_prop: String::new(),
                    journal: true,
                });
            }
            let body = database_body(&id, &target.database_title);
            let v = self
                .send(reqwest::Method::POST, "/v1/databases", Some(&body))
                .await?;
            return Ok(Database {
                id: id_of(&v)?,
                url: url_of(&v),
                title_prop: TITLE_PROP.to_string(),
                journal: false,
            });
        };
        let missing = missing_properties(&db);
        if !missing.is_empty() {
            let body = json!({ "properties": missing });
            self.send(reqwest::Method::PATCH, &format!("/v1/databases/{id}"), Some(&body))
                .await?;
        }
        Ok(Database {
            id: id_of(&db)?,
            url: url_of(&db),
            title_prop: title_property(&db).unwrap_or_else(|| TITLE_PROP.to_string()),
            journal: false,
        })
    }

    /// Append `blocks` to the end of the page `page_id`.
    pub async fn append(&self, page_id: &str, blocks: Vec<Value>) -> Result<(), String> {
        let body = json!({ "children": blocks });
        self.send(
            reqwest::Method::PATCH,
            &format!("/v1/blocks/{page_id}/children"),
            Some(&body),
        )
        .await
        .map(|_| ())
    }

    /// Create a page in `database`. Returns the page id.
    pub async fn create_page(&self, database: &Database, page: &Page) -> Result<String, String> {
        let body = json!({
            "parent": { "database_id": database.id },
            "properties": page_properties(page, &database.title_prop),
            "children": blocks(page),
        });
        id_of(&self.send(reqwest::Method::POST, "/v1/pages", Some(&body)).await?)
    }

    /// Replace the properties of a page. The body stays as it is.
    pub async fn update_page(&self, database: &Database, page_id: &str, page: &Page) -> Result<(), String> {
        let body = json!({ "properties": page_properties(page, &database.title_prop) });
        self.send(reqwest::Method::PATCH, &format!("/v1/pages/{page_id}"), Some(&body))
            .await
            .map(|_| ())
    }
}

/// What the settings say about where the entries go.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Target {
    /// The URL or the id of a database or of a page.
    pub url: String,
    /// The name of the database that a page gets.
    pub database_title: String,
    /// Write to a page as a running journal, not into a database below it.
    pub journal: bool,
}

/// The body of the request that creates the log database below a page.
pub fn database_body(parent_page_id: &str, title: &str) -> Value {
    let mut properties = property_schemas();
    properties.insert(TITLE_PROP.to_string(), json!({ "title": {} }));
    json!({
        "parent": { "type": "page_id", "page_id": parent_page_id },
        "title": [{ "type": "text", "text": { "content": title } }],
        "properties": properties,
    })
}

/// Where the entries go: a database, or a page that is a journal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Database {
    pub id: String,
    pub url: String,
    /// The name of the database's title column, often `Name`. Empty for a
    /// journal.
    pub title_prop: String,
    /// The target is a page: entries are appended to it as text.
    pub journal: bool,
}

/// The title column of a database that Jade creates, and the fallback when
/// a database does not say which one it has.
const TITLE_PROP: &str = "Title";

/// The name of the title column in a database object from the API.
fn title_property(db: &Value) -> Option<String> {
    db.get("properties")?
        .as_object()?
        .iter()
        .find(|(_, p)| p.get("type").and_then(Value::as_str) == Some("title"))
        .map(|(name, _)| name.clone())
}

/// The log's properties that `db` does not have yet, by name.
fn missing_properties(db: &Value) -> serde_json::Map<String, Value> {
    let have = db.get("properties").and_then(Value::as_object);
    property_schemas()
        .into_iter()
        .filter(|(name, _)| !have.is_some_and(|h| h.contains_key(name)))
        .collect()
}

fn id_of(v: &Value) -> Result<String, String> {
    v.get("id")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| "Notion sent a reply without an id".to_string())
}

fn url_of(v: &Value) -> String {
    v.get("url").and_then(Value::as_str).unwrap_or("").to_string()
}

/// The 32 hex digits of a Notion id, from a bare id, a dashed id, or the URL
/// of the page.
pub fn normalize_id(input: &str) -> Option<String> {
    let path = input.trim().split(['?', '#']).next().unwrap_or("");
    let tail: String = path
        .chars()
        .rev()
        .filter(|c| *c != '-')
        .take_while(char::is_ascii_hexdigit)
        .take(32)
        .collect();
    (tail.len() == 32).then(|| tail.chars().rev().collect::<String>().to_ascii_lowercase())
}

fn select_options(names: impl Iterator<Item = &'static str>) -> Value {
    json!({ "select": { "options": names.map(|n| json!({ "name": n })).collect::<Vec<_>>() } })
}

/// Every property of the log except the title column.
fn property_schemas() -> serde_json::Map<String, Value> {
    let schemas = json!({
        "Date": { "date": {} },
        "Kind": select_options(Kind::ALL.iter().map(|k| k.label())),
        "Status": select_options(Status::ALL.iter().map(|s| s.label())),
        "Notable": { "checkbox": {} },
        "Attempts": { "number": {} },
        "Time spent": { "number": {} },
        "Files": { "rich_text": {} },
        "Commit": { "rich_text": {} },
        "Builds": { "number": {} },
        "Runs": { "number": {} },
        "Failures": { "number": {} },
    });
    schemas.as_object().cloned().unwrap_or_default()
}

pub fn page_properties(page: &Page, title_prop: &str) -> Value {
    let mut p = json!({
        title_prop: { "title": rich_text(&page.title) },
        "Date": { "date": { "start": crate::time::iso_local(page.created_epoch) } },
        "Kind": { "select": { "name": page.kind.label() } },
        "Notable": { "checkbox": page.notable },
    });
    let map = p.as_object_mut().expect("an object literal");
    if let Some(s) = page.status {
        map.insert("Status".into(), json!({ "select": { "name": s.label() } }));
    }
    if let Some(n) = page.attempts {
        map.insert("Attempts".into(), json!({ "number": n }));
    }
    if let Some(n) = page.minutes {
        map.insert("Time spent".into(), json!({ "number": n }));
    }
    if !page.files.is_empty() {
        let files = crate::clip(&page.files.join(", "), TEXT_CHUNK);
        map.insert("Files".into(), json!({ "rich_text": rich_text(&files) }));
    }
    if let Some(c) = &page.commit {
        let short: String = c.chars().take(12).collect();
        map.insert("Commit".into(), json!({ "rich_text": rich_text(&short) }));
    }
    if let Some([builds, runs, failures]) = page.counts {
        map.insert("Builds".into(), json!({ "number": builds }));
        map.insert("Runs".into(), json!({ "number": runs }));
        map.insert("Failures".into(), json!({ "number": failures }));
    }
    p
}

/// `text` as a list of text objects, each within the size limit.
fn rich_text(text: &str) -> Vec<Value> {
    let chars: Vec<char> = text.chars().collect();
    chars
        .chunks(TEXT_CHUNK)
        .take(MAX_CHUNKS)
        .map(|c| json!({ "type": "text", "text": { "content": c.iter().collect::<String>() } }))
        .collect()
}

/// The body of a page as Notion blocks.
pub fn blocks(page: &Page) -> Vec<Value> {
    let mut out = Vec::new();
    for section in &page.sections {
        match section {
            Section::Heading(t) => out.push(json!({
                "object": "block", "type": "heading_3",
                "heading_3": { "rich_text": rich_text(t) },
            })),
            Section::Text(t) => out.push(json!({
                "object": "block", "type": "paragraph",
                "paragraph": { "rich_text": rich_text(t) },
            })),
            Section::Bullets(items) => {
                for item in items {
                    out.push(json!({
                        "object": "block", "type": "bulleted_list_item",
                        "bulleted_list_item": { "rich_text": rich_text(item) },
                    }));
                }
            }
            Section::Code { lang, text } => out.push(json!({
                "object": "block", "type": "code",
                "code": { "rich_text": rich_text(text), "language": lang },
            })),
        }
    }
    out.truncate(MAX_BLOCKS);
    out
}

/// What one sync pass did.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SyncReport {
    /// The database, when this pass prepared it.
    pub database: Option<Database>,
    /// Outbox id and Notion page id of every page that got through.
    pub done: Vec<(i64, String)>,
    /// The error that stopped the pass. The pages after it stay pending.
    pub error: Option<String>,
    /// The local date of the last journal entry, when this pass wrote one.
    pub journal_day: Option<String>,
}

/// One text object with a style.
fn styled(text: &str, bold: bool, gray: bool) -> Value {
    let content: String = text.chars().take(TEXT_CHUNK).collect();
    json!({
        "type": "text",
        "text": { "content": content },
        "annotations": { "bold": bold, "color": if gray { "gray" } else { "default" } },
    })
}

/// Whether an entry belongs in a journal. A journal has no filter, so it
/// takes what a reader wants in the text: the notable entries, and the
/// ones that still wait for a decision. A day page is a row of counters
/// and has no place in prose.
pub fn in_journal(page: &Page) -> bool {
    page.kind != Kind::Day && (page.notable || page.status == Some(Status::Review))
}

/// One journal entry as blocks for the end of the page:
///
/// - a date heading, when `new_day` (the first entry of that day),
/// - a heading with the time, the kind and the title,
/// - one gray line of facts (status, attempts, time, files, commit),
/// - the text sections as paragraphs with a bold label,
/// - each code section (error, output, diff) folded into a toggle, so the
///   journal stays readable and the detail is one click away.
pub fn journal_blocks(page: &Page, new_day: bool) -> Vec<Value> {
    let local = crate::time::local(page.created_epoch);
    let mut out = Vec::new();
    if new_day {
        out.push(json!({ "object": "block", "type": "divider", "divider": {} }));
        out.push(json!({
            "object": "block", "type": "heading_2",
            "heading_2": { "rich_text": rich_text(&crate::time::local_date(page.created_epoch)) },
        }));
    }
    let head = format!("{:02}:{:02} · {} · {}", local.hour, local.minute, page.kind.label(), page.title);
    out.push(json!({
        "object": "block", "type": "heading_3",
        "heading_3": { "rich_text": rich_text(&head) },
    }));

    let mut facts = Vec::new();
    if let Some(s) = page.status {
        facts.push(s.label().to_string());
    }
    if let Some(n) = page.attempts {
        facts.push(format!("{n} attempt{}", if n == 1 { "" } else { "s" }));
    }
    if let Some(m) = page.minutes.filter(|_| page.kind != Kind::Milestone && page.kind != Kind::Note) {
        facts.push(format!("{m} min"));
    }
    if !page.files.is_empty() {
        facts.push(crate::clip(&page.files.join(", "), 200));
    }
    if let Some(c) = &page.commit {
        facts.push(format!("checkpoint {}", c.chars().take(12).collect::<String>()));
    }
    if !facts.is_empty() {
        out.push(json!({
            "object": "block", "type": "paragraph",
            "paragraph": { "rich_text": [styled(&facts.join(" · "), false, true)] },
        }));
    }

    let mut label: Option<&str> = None;
    for section in &page.sections {
        match section {
            Section::Heading(h) => label = Some(h),
            Section::Text(t) => {
                let mut parts = Vec::new();
                if let Some(l) = label.take() {
                    parts.push(styled(&format!("{l}. "), true, false));
                }
                parts.extend(rich_text(t));
                out.push(json!({
                    "object": "block", "type": "paragraph",
                    "paragraph": { "rich_text": parts },
                }));
            }
            Section::Bullets(items) => {
                if let Some(l) = label.take() {
                    out.push(json!({
                        "object": "block", "type": "paragraph",
                        "paragraph": { "rich_text": [styled(&format!("{l}."), true, false)] },
                    }));
                }
                for item in items {
                    out.push(json!({
                        "object": "block", "type": "bulleted_list_item",
                        "bulleted_list_item": { "rich_text": rich_text(item) },
                    }));
                }
            }
            Section::Code { lang, text } => {
                let title = label.take().unwrap_or("Code");
                out.push(json!({
                    "object": "block", "type": "toggle",
                    "toggle": {
                        "rich_text": [styled(title, false, true)],
                        "children": [{
                            "object": "block", "type": "code",
                            "code": { "rich_text": rich_text(text), "language": lang },
                        }],
                    },
                }));
            }
        }
    }
    out.truncate(MAX_BLOCKS);
    out
}

/// Push `items` in order. Prepares the target first when `database` is
/// `None` ([`NotionClient::prepare`]). A database gets rows; a journal page
/// gets text at its end. `journal_day` is the date of the last journal
/// entry, so that a date heading is written once per day. Stops at the
/// first error.
pub async fn sync(
    client: &NotionClient,
    database: Option<Database>,
    target: &Target,
    journal_day: Option<String>,
    items: Vec<Pending>,
) -> SyncReport {
    let mut report = SyncReport::default();
    let mut journal_day = journal_day;
    let database = match database {
        Some(db) => db,
        None => match client.prepare(target).await {
            Ok(db) => {
                report.database = Some(db.clone());
                db
            }
            Err(e) => {
                report.error = Some(e);
                return report;
            }
        },
    };
    for item in items {
        if database.journal {
            // An entry that the journal does not take is done: it must not
            // wait in the outbox for ever.
            if in_journal(&item.page) {
                let day = crate::time::local_date(item.page.created_epoch);
                let new_day = journal_day.as_deref() != Some(day.as_str());
                if let Err(e) = client.append(&database.id, journal_blocks(&item.page, new_day)).await {
                    report.error = Some(e);
                    break;
                }
                journal_day = Some(day.clone());
                report.journal_day = Some(day);
            }
            report.done.push((item.id, String::new()));
            continue;
        }
        let result = match &item.notion_page_id {
            Some(page_id) => client
                .update_page(&database, page_id, &item.page)
                .await
                .map(|()| page_id.clone()),
            None => client.create_page(&database, &item.page).await,
        };
        match result {
            Ok(page_id) => report.done.push((item.id, page_id)),
            Err(e) => {
                report.error = Some(e);
                break;
            }
        }
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{day_page, note_page, DayStats, NoteContext};
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn ids_come_out_of_urls_and_dashed_forms() {
        let id = "0123456789abcdef0123456789abcdef";
        assert_eq!(normalize_id(id).as_deref(), Some(id));
        assert_eq!(
            normalize_id("01234567-89ab-cdef-0123-456789ABCDEF").as_deref(),
            Some(id)
        );
        assert_eq!(
            normalize_id(&format!("https://www.notion.so/me/Dev-logs-{id}?pvs=4")).as_deref(),
            Some(id)
        );
        assert_eq!(normalize_id("not an id"), None);
        assert_eq!(normalize_id(""), None);
    }

    #[test]
    fn long_code_is_split_into_text_objects() {
        let mut page = note_page(Kind::Note, "n", 0, &NoteContext::default(), None);
        page.sections.push(Section::Code {
            lang: "diff".into(),
            text: "x".repeat(TEXT_CHUNK * 2 + 5),
        });
        let b = blocks(&page);
        let parts = b[0]["code"]["rich_text"].as_array().unwrap();
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[2]["text"]["content"].as_str().unwrap().len(), 5);
    }

    #[test]
    fn properties_carry_the_page() {
        let mut page = note_page(Kind::Problem, "loss is NaN after step 40", 1_794_700_000, &NoteContext::default(), None);
        page.commit = Some("0123456789abcdef0123".into());
        let p = page_properties(&page, "Name");
        assert_eq!(p["Name"]["title"][0]["text"]["content"], "loss is NaN after step 40");
        assert!(p.get("Title").is_none(), "the title goes into the column that the database has");
        assert_eq!(p["Kind"]["select"]["name"], "Problem");
        assert_eq!(p["Status"]["select"]["name"], "open");
        assert_eq!(p["Notable"]["checkbox"], true);
        assert_eq!(p["Commit"]["rich_text"][0]["text"]["content"], "0123456789ab");
        assert!(p.get("Builds").is_none());
    }

    /// A one-thread HTTP server that answers every request with the next
    /// canned reply and records what it got.
    async fn mock(replies: Vec<(u16, Value)>) -> (String, Arc<Mutex<Vec<(String, Value)>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            for (status, reply) in replies {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = Vec::new();
                let (head_end, length) = loop {
                    let mut chunk = [0u8; 4096];
                    let n = sock.read(&mut chunk).await.unwrap();
                    buf.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&buf);
                    if let Some(i) = text.find("\r\n\r\n") {
                        let length = text[..i]
                            .lines()
                            .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap()))
                            .unwrap_or(0);
                        break (i + 4, length);
                    }
                };
                while buf.len() < head_end + length {
                    let mut chunk = [0u8; 4096];
                    let n = sock.read(&mut chunk).await.unwrap();
                    buf.extend_from_slice(&chunk[..n]);
                }
                let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
                let request_line = head.lines().next().unwrap_or("").to_string();
                let body: Value = serde_json::from_slice(&buf[head_end..head_end + length]).unwrap_or(Value::Null);
                assert!(head.to_ascii_lowercase().contains("authorization: bearer secret"));
                assert!(head.to_ascii_lowercase().contains("notion-version: 2022-06-28"));
                log.lock().unwrap().push((request_line, body));
                let payload = reply.to_string();
                let response = format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                sock.write_all(response.as_bytes()).await.unwrap();
                let _ = sock.shutdown().await;
            }
        });
        (base, seen)
    }

    fn pending(id: i64, page: Page, notion_page_id: Option<&str>) -> Pending {
        Pending {
            id,
            page,
            notion_page_id: notion_page_id.map(str::to_string),
        }
    }

    const PAGE_ID: &str = "0123456789abcdef0123456789abcdef";

    fn db(title_prop: &str) -> Database {
        Database {
            id: "db1".into(),
            url: "https://notion.so/db1".into(),
            title_prop: title_prop.into(),
            journal: false,
        }
    }

    fn target(url: &str, journal: bool) -> Target {
        Target {
            url: url.into(),
            database_title: "jade dev log".into(),
            journal,
        }
    }

    /// The target is a page: the database lookup fails, so a new database
    /// is created below the page, and the entries are its rows.
    #[tokio::test]
    async fn sync_creates_a_database_below_a_page_then_the_rows() {
        let (base, seen) = mock(vec![
            (400, json!({ "message": "is a page, not a database" })),
            (200, json!({ "id": "db1", "url": "https://notion.so/db1" })),
            (200, json!({ "id": "p1" })),
            (200, json!({ "id": "p2" })),
        ])
        .await;
        let client = NotionClient::with_base("secret", base);
        let note = note_page(Kind::Milestone, "first token", 0, &NoteContext::default(), None);
        let day = day_page(&DayStats { date: "2026-11-16".into(), builds: 4, ..DayStats::default() });
        let items = vec![pending(7, note, None), pending(8, day, Some("p2"))];
        let report = sync(&client, None, &target(PAGE_ID, false), None, items).await;
        assert_eq!(report.error, None);
        assert_eq!(report.database, Some(db("Title")));
        assert_eq!(report.done, vec![(7, "p1".to_string()), (8, "p2".to_string())]);
        assert_eq!(report.journal_day, None);

        let seen = seen.lock().unwrap();
        assert!(seen[0].0.starts_with(&format!("GET /v1/databases/{PAGE_ID}")));
        assert!(seen[1].0.starts_with("POST /v1/databases"));
        assert_eq!(seen[1].1["parent"]["page_id"], PAGE_ID);
        assert_eq!(seen[1].1["title"][0]["text"]["content"], "jade dev log");
        assert!(seen[1].1["properties"]["Title"].get("title").is_some());
        assert!(seen[2].0.starts_with("POST /v1/pages"));
        assert_eq!(seen[2].1["parent"]["database_id"], "db1");
        assert_eq!(seen[2].1["properties"]["Title"]["title"][0]["text"]["content"], "first token");
        assert!(seen[3].0.starts_with("PATCH /v1/pages/p2"));
        assert_eq!(seen[3].1["properties"]["Builds"]["number"], 4);
    }

    /// The target is a page and the journal setting is on. Each entry is
    /// appended to the page; nothing is created. The date heading comes once a day,
    /// and an entry that a journal does not take leaves the outbox.
    #[tokio::test]
    async fn sync_appends_entries_to_a_journal_page() {
        let (base, seen) = mock(vec![
            (400, json!({ "message": "is a page, not a database" })),
            (200, json!({ "id": "page1", "url": "https://notion.so/page1" })),
            (200, json!({ "results": [] })),
            (200, json!({ "results": [] })),
        ])
        .await;
        let client = NotionClient::with_base("secret", base);
        let mut note = note_page(Kind::Milestone, "first token", 1000, &NoteContext::default(), None);
        note.sections.push(Section::Heading("Problem".into()));
        note.sections.push(Section::Text("The cache was stale.".into()));
        note.sections.push(Section::Heading("Fix".into()));
        note.sections.push(Section::Code { lang: "diff".into(), text: "+x".into() });
        let later = note_page(Kind::Note, "second", 1060, &NoteContext::default(), None);
        let mut skipped = note_page(Kind::Note, "model said no", 1070, &NoteContext::default(), None);
        skipped.notable = false;
        let day = day_page(&DayStats { date: "2026-11-16".into(), ..DayStats::default() });
        let items = vec![
            pending(1, note, None),
            pending(2, day, None),
            pending(3, skipped, None),
            pending(4, later, None),
        ];
        let report = sync(&client, None, &target(PAGE_ID, true), None, items).await;
        assert_eq!(report.error, None);
        let target = report.database.clone().expect("the target is reported");
        assert!(target.journal);
        assert_eq!(target.id, "page1");
        assert_eq!(report.done.iter().map(|d| d.0).collect::<Vec<_>>(), [1, 2, 3, 4]);
        assert_eq!(report.journal_day, Some(crate::time::local_date(1060)));

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 4, "the day page and the skipped entry send nothing");
        assert!(seen[1].0.starts_with(&format!("GET /v1/pages/{PAGE_ID}")));
        assert!(seen[2].0.starts_with("PATCH /v1/blocks/page1/children"));
        let blocks = seen[2].1["children"].as_array().unwrap();
        let kinds: Vec<&str> = blocks.iter().map(|b| b["type"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["divider", "heading_2", "heading_3", "paragraph", "toggle"]);
        let head = blocks[2]["heading_3"]["rich_text"][0]["text"]["content"].as_str().unwrap();
        assert!(head.ends_with(" · Milestone · first token"), "{head}");
        assert_eq!(blocks[3]["paragraph"]["rich_text"][0]["text"]["content"], "Problem. ");
        assert_eq!(blocks[3]["paragraph"]["rich_text"][1]["text"]["content"], "The cache was stale.");
        assert_eq!(blocks[4]["toggle"]["rich_text"][0]["text"]["content"], "Fix");
        assert_eq!(blocks[4]["toggle"]["children"][0]["code"]["language"], "diff");

        // The second entry of the same day has no date heading.
        let blocks = seen[3].1["children"].as_array().unwrap();
        assert_eq!(blocks[0]["type"], "heading_3");
    }

    /// The target is a database that the user made: Jade adds only the
    /// columns that are missing and writes titles into the column it has.
    #[tokio::test]
    async fn sync_adopts_an_existing_database() {
        let existing = json!({
            "id": "db1",
            "url": "https://notion.so/db1",
            "properties": {
                "Name": { "id": "title", "type": "title", "title": {} },
                "Status": { "id": "a", "type": "select", "select": { "options": [] } },
            },
        });
        let (base, seen) = mock(vec![
            (200, existing),
            (200, json!({ "id": "db1" })),
            (200, json!({ "id": "p1" })),
        ])
        .await;
        let client = NotionClient::with_base("secret", base);
        let note = note_page(Kind::Milestone, "first token", 0, &NoteContext::default(), None);
        let url = format!("https://app.notion.com/p/{PAGE_ID}?v=41a9b331a6a680538bab000cefe7b764");
        let report = sync(&client, None, &target(&url, false), None, vec![pending(1, note, None)]).await;
        assert_eq!(report.error, None);
        assert_eq!(report.database, Some(db("Name")));

        let seen = seen.lock().unwrap();
        assert!(seen[0].0.starts_with(&format!("GET /v1/databases/{PAGE_ID}")));
        assert!(seen[1].0.starts_with(&format!("PATCH /v1/databases/{PAGE_ID}")));
        let added = seen[1].1["properties"].as_object().unwrap();
        assert!(added.contains_key("Kind") && added.contains_key("Notable"));
        assert!(!added.contains_key("Status"), "a column that exists is left alone");
        assert!(!added.contains_key("Name") && !added.contains_key("Title"));
        assert_eq!(seen[2].1["properties"]["Name"]["title"][0]["text"]["content"], "first token");
    }

    #[tokio::test]
    async fn sync_stops_at_the_first_error_and_keeps_the_rest() {
        let (base, _) = mock(vec![
            (200, json!({ "id": "p1" })),
            (401, json!({ "message": "API token is invalid." })),
        ])
        .await;
        let client = NotionClient::with_base("secret", base);
        let note = note_page(Kind::Note, "n", 0, &NoteContext::default(), None);
        let items = vec![
            pending(1, note.clone(), None),
            pending(2, note.clone(), None),
            pending(3, note, None),
        ];
        let report = sync(&client, Some(db("Title")), &Target::default(), None, items).await;
        assert_eq!(report.done, vec![(1, "p1".to_string())]);
        assert_eq!(report.error.as_deref(), Some("Notion 401: API token is invalid."));
    }

    #[tokio::test]
    async fn a_bad_url_fails_before_any_request() {
        let client = NotionClient::with_base("secret", "http://127.0.0.1:9");
        let report = sync(&client, None, &target("nope", false), None, Vec::new()).await;
        assert_eq!(report.error.as_deref(), Some("The Notion URL is not valid"));
    }
}
