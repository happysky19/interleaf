//! References: check .bib entries against Crossref, DataCite, doi.org and arXiv, and show each citing
//! sentence with the abstract of what it cites. No key. Only DOIs, arXiv ids and, for a published entry
//! with neither, its title, first author and year are sent.
use crate::cite::{Entry, arxiv_id, plain, same_title, surname};
use crate::tex::Doc;
use crate::text::{head, re};
use anyhow::Result;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use serde_json::Value;
use std::cell::Cell;
use std::collections::BTreeMap;
use std::ops::Range;
use std::path::Path;
use std::time::{Duration, Instant};

/// What the check tools say of themselves, in Git and native mode alike.
macro_rules! check_text {
    () => {
        "Check every cited .bib entry (or the given keys, comma-separated) against Crossref, DataCite, doi.org and arXiv, without a key: exists, another work under the identifier, title, first author, year, volume, pages, retraction and correction notices, preprint since published, missing DOI, a key used twice, one record for two keys. Sends DOIs and arXiv ids, and for an entry with neither its title, first author, year and journal (titles=false sends none; an entry marked unpublished is never searched). What is not found there may still exist. A call asks for about 90 seconds and lists what it did not reach. Edits nothing."
    };
}
pub(crate) use check_text;
pub const CHECK: &str = check_text!();
/// What the context tools say of themselves.
pub const CONTEXT: &str = "The material for judging whether each cited work supports the sentence that cites it: every citing sentence of a section (section: number, label or part of the title; the whole document when omitted) and, for each cited work, its abstract from Crossref, DataCite, arXiv or OpenAlex and an open full-text link when one is known. No key; up to 20 works a call, more with keys (comma-separated). Sends DOIs and arXiv ids, and for an entry with neither its title, first author, year and journal (titles=false sends none; an entry marked unpublished is never searched). Judge only from text you have read: an abstract that does not mention the claim settles nothing, so say so or open the full text. Edits nothing.";
const CROSSREF: &str = "https://api.crossref.org/works";
const DATACITE: &str = "https://api.datacite.org/dois/";
const HANDLE: &str = "https://doi.org/api/handles/";
const ARXIV: &str = "https://export.arxiv.org/api/query";
const OPENALEX: &str = "https://api.openalex.org/works/";
const AGENT: &str = concat!("interleaf/", env!("CARGO_PKG_VERSION"));
const DOI_PATH: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'/')
    .remove(b'.')
    .remove(b'-')
    .remove(b'_')
    .remove(b'(')
    .remove(b')')
    .remove(b':')
    .remove(b';');
/// How long one call may spend asking; a tool call must return in time.
pub const BUDGET: Duration = Duration::from_secs(90);
const UNREACHED: &str = "not reached in this call";

/// Where records come from: the status and body of a GET, status 0 when the service was not reached.
/// Tests answer from canned replies.
pub trait Fetch {
    fn get(&self, url: &str) -> (u16, String);
}

/// The public services for one tool call: one request at a time with the pause each asks for, no
/// redirects, and no request once the call has lasted half a minute beyond its budget.
pub struct Net {
    http: ureq::Agent,
    last: Cell<Option<Instant>>,
    until: Instant,
}

impl Net {
    pub fn new() -> Self {
        let config = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(20)))
            .max_redirects(0)
            .http_status_as_error(false);
        Self {
            http: config.build().into(),
            last: Cell::new(None),
            until: Instant::now() + BUDGET + Duration::from_secs(30),
        }
    }
}

/// The pause in milliseconds a service asks for before a request; None for any other address.
fn pause(url: &str) -> Option<u64> {
    let known = [ARXIV, CROSSREF, DATACITE, HANDLE, OPENALEX]
        .iter()
        .any(|base| url.starts_with(base));
    let ms = if url.starts_with(ARXIV) {
        3000
    } else if url.contains("query.bibliographic=") {
        1100
    } else {
        200
    };
    known.then_some(ms)
}

impl Fetch for Net {
    fn get(&self, url: &str) -> (u16, String) {
        let Some(pause) = pause(url) else {
            return (0, String::new());
        };
        for attempt in 0..3 {
            if Instant::now() >= self.until {
                break;
            }
            if let Some(last) = self.last.get() {
                std::thread::sleep(Duration::from_millis(pause).saturating_sub(last.elapsed()));
            }
            let answer = self.http.get(url).header("User-Agent", AGENT).call();
            self.last.set(Some(Instant::now()));
            let Ok(mut response) = answer else { continue };
            let status = response.status().as_u16();
            if status == 429 && attempt < 2 {
                let wait = response
                    .headers()
                    .get("retry-after")
                    .and_then(|h| h.to_str().ok()?.parse::<u64>().ok());
                std::thread::sleep(Duration::from_secs(wait.unwrap_or(3).min(20)));
                continue;
            }
            let body = response.body_mut().with_config().limit(8 << 20).read_to_string();
            return body.map_or((0, String::new()), |body| (status, body));
        }
        (0, String::new())
    }
}

/// A database record, reduced to what a .bib entry can be compared with.
#[derive(Clone, Default)]
pub struct Work {
    source: &'static str,
    doi: String,
    /// Title with its subtitle.
    title: String,
    /// Title alone, as some records and some .bib entries give it.
    main: String,
    authors: Vec<String>,
    /// The first author who is a person, when a team is listed first.
    person: String,
    years: Vec<String>,
    volume: String,
    pages: Vec<String>,
    kind: String,
    /// Retraction, correction and similar notices that point at this work.
    notices: Vec<String>,
    /// Where a preprint was later published.
    published: Option<String>,
    /// The abstract, when the record carries one.
    summary: String,
    /// Where the text can be read openly, when the record says.
    link: String,
}

/// What the databases say about one entry.
pub enum Found {
    Work(Box<Work>),
    /// Looked for and not there.
    Absent(String),
    /// Not looked for, or the service did not answer: says nothing about the entry.
    Unchecked(String),
}

fn s(v: &Value, field: &str) -> String {
    match &v[field] {
        Value::Array(a) => a.first().and_then(Value::as_str).unwrap_or("").to_owned(),
        Value::Number(n) => n.to_string(),
        v => v.as_str().unwrap_or("").to_owned(),
    }
}

/// The items in their order, each once.
fn unique(items: impl Iterator<Item = String>) -> Vec<String> {
    let mut out = vec![];
    for item in items {
        if !out.contains(&item) {
            out.push(item);
        }
    }
    out
}

/// Markup and entities removed, whitespace collapsed.
fn clean(text: &str) -> String {
    // Inline markup sits inside a word (SO<sub>2</sub>); other tags separate words.
    let inline = re!(
        r"(?i)</?(?:sub|sup|i|b|em|strong|scp|tt|u|span|font|mml:[a-z]+|jats:(?:italic|bold|sub|sup|sc|monospace))\b[^>]*>"
    );
    let text = inline.replace_all(text, "");
    let text = re!(r"</?[A-Za-z][^>]*>").replace_all(&text, " ");
    // Some records are escaped twice.
    let once = html_escape::decode_html_entities(&text);
    html_escape::decode_html_entities(&once)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// An abstract as plain text, without the heading some records put in front.
fn summary(raw: &str) -> String {
    let text = clean(raw);
    text.strip_prefix("Abstract ").unwrap_or(&text).to_owned()
}

fn crossref(m: &Value) -> Work {
    let list = |field: &str| m[field].as_array().into_iter().flatten();
    let years = ["published-print", "published-online", "published", "issued"];
    Work {
        source: "Crossref",
        doi: s(m, "DOI").to_lowercase(),
        title: clean(&format!("{} {}", s(m, "title"), s(m, "subtitle"))),
        main: clean(&s(m, "title")),
        // In the record's order; a team may be listed before the people, and a .bib entry may name either first.
        authors: list("author")
            .filter_map(|a| a["family"].as_str().or(a["name"].as_str()))
            .map(str::to_owned)
            .collect(),
        person: list("author")
            .find_map(|a| a["family"].as_str())
            .unwrap_or("")
            .to_owned(),
        years: unique(
            years
                .iter()
                .filter_map(|f| m[*f]["date-parts"][0][0].as_u64())
                .map(|y| y.to_string()),
        ),
        volume: s(m, "volume"),
        pages: [s(m, "page"), s(m, "article-number")]
            .into_iter()
            .filter(|p| !p.is_empty())
            .collect(),
        kind: s(m, "type"),
        notices: unique(list("updated-by").map(|u| {
            let kind = u["type"].as_str().unwrap_or("update").replace('_', " ");
            format!("{kind} notice, doi {}", u["DOI"].as_str().unwrap_or("unknown"))
        })),
        published: m["relation"]["is-preprint-of"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|r| r["id-type"] == "doi")
            .and_then(|r| r["id"].as_str())
            .map(|doi| format!("doi {doi}")),
        summary: summary(&s(m, "abstract")),
        link: String::new(),
    }
}

fn datacite(a: &Value) -> Work {
    let list = |field: &str| a[field].as_array().into_iter().flatten();
    let doi = s(a, "doi").to_lowercase();
    // arXiv registers its DOIs here and links the journal version; elsewhere such a link is a release.
    let preprint = doi.starts_with("10.48550/");
    Work {
        source: "DataCite",
        title: clean(a["titles"][0]["title"].as_str().unwrap_or("")),
        authors: list("creators")
            .filter_map(|c| c["familyName"].as_str().or(c["name"].as_str()))
            .map(str::to_owned)
            .collect(),
        years: Some(s(a, "publicationYear"))
            .filter(|y| !y.is_empty())
            .into_iter()
            .collect(),
        kind: if preprint {
            "preprint".into()
        } else {
            s(&a["types"], "resourceTypeGeneral")
        },
        published: list("relatedIdentifiers")
            .find(|r| preprint && r["relationType"] == "IsVersionOf" && r["relatedIdentifierType"] == "DOI")
            .and_then(|r| r["relatedIdentifier"].as_str())
            .map(|doi| format!("doi {doi}")),
        summary: list("descriptions")
            .find(|d| d["descriptionType"] == "Abstract")
            .map(|d| summary(d["description"].as_str().unwrap_or("")))
            .unwrap_or_default(),
        doi,
        ..Default::default()
    }
}

/// Papers in an arXiv Atom feed, by id without version.
fn arxiv_feed(xml: &str) -> BTreeMap<String, Work> {
    let mut out = BTreeMap::new();
    for entry in re!(r"(?s)<entry>(.*?)</entry>").captures_iter(xml) {
        let entry = &entry[1];
        let one = |r: &regex::Regex| r.captures(entry).map(|c| clean(&c[1])).unwrap_or_default();
        let Some(id) = re!(r"<id>\s*https?://arxiv\.org/abs/([^<\s]+?)(?:v\d+)?\s*</id>").captures(entry) else {
            continue;
        };
        let dates = [
            one(re!(r"<published>([^<]*)</published>")),
            one(re!(r"<updated>([^<]*)</updated>")),
        ];
        let doi = one(re!(r"(?s)<arxiv:doi[^>]*>(.*?)</arxiv:doi>"));
        let journal = one(re!(r"(?s)<arxiv:journal_ref[^>]*>(.*?)</arxiv:journal_ref>"));
        let work = Work {
            source: "arXiv",
            doi: doi.to_lowercase(),
            title: one(re!(r"(?s)<title>(.*?)</title>")),
            authors: re!(r"(?s)<name>(.*?)</name>")
                .captures_iter(entry)
                .map(|c| clean(&c[1]))
                .collect(),
            years: unique(dates.iter().map(|d| head(d, 4).to_owned()).filter(|y| y.len() == 4)),
            kind: "preprint".into(),
            published: match (journal.is_empty(), doi.is_empty()) {
                (true, true) => None,
                (false, true) => Some(journal),
                (true, false) => Some(format!("doi {doi}")),
                (false, false) => Some(format!("{journal}, doi {doi}")),
            },
            summary: one(re!(r"(?s)<summary>(.*?)</summary>")),
            link: format!("https://arxiv.org/abs/{}", &id[1]),
            ..Default::default()
        };
        out.insert(id[1].to_owned(), work);
    }
    out
}

fn answered(service: &str, status: u16) -> String {
    match status {
        0 => format!("{service} could not be reached"),
        429 => format!("{service} is limiting requests; run the check again later"),
        n => format!("{service} answered {n}"),
    }
}

fn by_doi(net: &dyn Fetch, doi: &str) -> Found {
    let path = utf8_percent_encode(doi, DOI_PATH).to_string();
    type Read = fn(&Value) -> Work;
    let sources: [(&str, String, Read); 2] = [
        ("Crossref", format!("{CROSSREF}/{path}"), |v| crossref(&v["message"])),
        ("DataCite", format!("{DATACITE}{path}"), |v| {
            datacite(&v["data"]["attributes"])
        }),
    ];
    for (name, url, record) in sources {
        match net.get(&url) {
            (200, body) => {
                return match serde_json::from_str::<Value>(&body) {
                    Ok(value) => Found::Work(Box::new(record(&value))),
                    Err(_) => Found::Unchecked(format!("{name} sent an unreadable reply")),
                };
            }
            (404, _) => {}
            (n, _) => return Found::Unchecked(answered(name, n)),
        }
    }
    match net.get(&format!("{HANDLE}{path}")).0 {
        200 => Found::Unchecked(format!(
            "doi {doi} is registered, but not with Crossref or DataCite; its record was not compared"
        )),
        404 => Found::Absent(format!("doi {doi} does not exist (Crossref, DataCite, doi.org)")),
        n => Found::Unchecked(answered("doi.org", n)),
    }
}

/// The year of an entry: BibTeX's `year`, or the start of biblatex's `date`.
fn year(e: &Entry) -> &str {
    Some(e.get("year").trim())
        .filter(|y| !y.is_empty())
        .unwrap_or_else(|| head(e.get("date").trim(), 4))
}

fn doi(e: &Entry) -> String {
    let url = re!(r"(?i)^https?://(?:dx\.)?doi\.org/(10\.\S+)$").captures(e.get("url").trim());
    let field = Some(e.get("doi").trim()).filter(|d| !d.is_empty());
    let field = field.unwrap_or_else(|| url.map_or("", |c| c.get(1).unwrap().as_str()));
    // A prefix, LaTeX escapes (10.1175/a\_b), URL escapes and a closing full stop are not part of the DOI.
    let field = percent_encoding::percent_decode_str(field).decode_utf8_lossy();
    re!(r"(?i)^(?:https?://(?:dx\.)?doi\.org/|doi:\s*)|[\\{}]|[.,;]+$")
        .replace_all(&field, "")
        .trim()
        .to_lowercase()
}

fn arxiv(e: &Entry) -> Option<String> {
    let url = re!(r"(?i)arxiv\.org/abs/(\d{4}\.\d{4,5}|[a-z\-]+/\d{7})");
    arxiv_id(e).or_else(|| url.captures(e.get("url")).map(|c| c[1].to_owned()))
}

fn preprint(e: &Entry) -> bool {
    plain(&format!("{} {}", e.get("journal"), e.kind)).contains("arxiv")
        || (e.get("journal").is_empty() && arxiv(e).is_some())
        || doi(e).starts_with("10.48550/")
}

/// Why an entry without an identifier is not looked up: it is unpublished, or no database holds such items.
pub(crate) fn unsent(e: &Entry) -> Option<&'static str> {
    let stage = re!(
        r"(?i)\b(submitted|in prep|in preparation|under review|in review|in revision|to be submitted|forthcoming|unpublished|draft|(?:private|personal) communication)\b"
    );
    let marked = [
        "journal",
        "journaltitle",
        "note",
        "howpublished",
        "year",
        "pubstate",
        "addendum",
    ]
    .iter()
    .any(|f| stage.is_match(e.get(f)));
    let empty = |fields: &[&str]| fields.iter().all(|f| e.get(f).trim().is_empty());
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let this_year = 1970 + (now / 31_556_952) as i32;
    if marked || e.kind == "unpublished" {
        Some("marked as unpublished; nothing was sent")
    } else if empty(&["volume", "pages", "eid", "number"]) && year(e).parse::<i32>().is_ok_and(|y| y >= this_year) {
        Some("looks unpublished (this year or later, no volume or pages); nothing was sent")
    } else if empty(&["journal", "journaltitle", "booktitle"])
        && ["online", "software", "manual", "booklet", "electronic"].contains(&e.kind.as_str())
    {
        Some("a web page, software or manual without DOI; nothing to look up")
    } else {
        None
    }
}

fn first_author(e: &Entry, w: &Work) -> bool {
    // Words of a surname without "Jr" or "III", between spaces so that whole words are compared.
    let bare = |name: &str| {
        let words = name.split(' ').filter(|w| !["jr", "sr", "ii", "iii", "iv"].contains(w));
        format!(" {} ", words.collect::<Vec<_>>().join(" "))
    };
    let mine = bare(&surname(e.get("author")));
    // A surname ends a full name or stands before its comma, so "Yang" is not found in "Jian-Yang Li";
    // a family name may also be the first of two; old records join a compound one (DEPATER).
    let same = |theirs: &str| {
        let theirs = bare(&plain(theirs.split(',').next().unwrap_or("")));
        mine.replace(' ', "") == theirs.replace(' ', "")
            || theirs.ends_with(&mine)
            || mine.ends_with(&theirs)
            || (w.source != "arXiv" && (theirs.starts_with(&mine) || mine.starts_with(&theirs)))
    };
    let first = w.authors.first().map_or("", |a| a.as_str());
    mine.trim().is_empty() || plain(first).is_empty() || same(first) || (!w.person.is_empty() && same(&w.person))
}

/// The record's years as numbers.
fn years(w: &Work) -> impl Iterator<Item = i32> + '_ {
    w.years.iter().filter_map(|y| y.parse().ok())
}

fn year_near(e: &Entry, w: &Work) -> bool {
    year(e).parse::<i32>().map_or(true, |mine| {
        w.years.is_empty() || years(w).any(|y| (y - mine).abs() <= 1)
    })
}

fn same_volume(mine: &str, theirs: &str) -> bool {
    mine == theirs || theirs.split(['-', '–']).any(|part| part.trim() == mine)
}

fn first_page(pages: &str) -> String {
    pages.split(['-', '–', '—']).next().unwrap_or("").trim().to_lowercase()
}

/// A page or article number as citations print it. Some records carry a manuscript number instead.
fn page_number(page: &str) -> bool {
    re!(r"^[a-z]{0,2}\d+$").is_match(page)
}

/// The first page or article number an entry gives.
fn entry_page(e: &Entry) -> Option<String> {
    ["pages", "eid", "articleno", "article-number"]
        .iter()
        .map(|f| first_page(e.get(f)))
        .find(|p| !p.is_empty())
}

/// The record's first pages that are page numbers.
fn record_pages(w: &Work) -> Vec<String> {
    w.pages
        .iter()
        .map(|p| first_page(p))
        .filter(|p| page_number(p))
        .collect()
}

/// None when volume or first page rule the record out as the entry's work; else whether one of them
/// confirms it. A first page of 1 is the numbering inside one article and says nothing; a first page
/// that agrees settles it, whatever volume the entry gives.
fn fits(e: &Entry, w: &Work) -> Option<bool> {
    let (volume, theirs) = (e.get("volume").trim(), record_pages(w));
    let page = entry_page(e).filter(|p| page_number(p) && p != "1" && !theirs.is_empty());
    let agree = [
        (!volume.is_empty()).then(|| same_volume(volume, &w.volume)),
        page.map(|p| theirs.contains(&p)),
    ];
    (agree[1] == Some(true) || !agree.contains(&Some(false))).then(|| agree.contains(&Some(true)))
}

/// Whether the record's title is the entry's and of about its length: a short title is part of many.
fn alike(e: &Entry, w: &Work) -> bool {
    let words = |t: &str| plain(t).split(' ').filter(|w| !w.is_empty()).count() as f64;
    let mine = words(e.get("title"));
    same_title(e.get("title"), &w.title) >= 0.8
        && [&w.title, &w.main]
            .iter()
            .any(|t| mine.min(words(t)) >= 0.5 * mine.max(words(t)))
}

/// Whether a record a search returned is the entry's work: title, first author and year agree.
/// Papers in parts, their abstracts and their reviews share a title: volume and page must not contradict,
/// a title of quite another length counts only when one of them confirms it, and something besides the
/// title must have been compared.
fn agrees(e: &Entry, w: &Work) -> bool {
    // A correction carries the title of the work it corrects.
    let notice = |t: &str| {
        re!(r"(?i)^\W*(?:corrigendum|erratum|errata|correction|addendum|retraction|retracted|comment on|reply to|author correction|publisher correction|expression of concern)\b")
            .is_match(t)
    };
    let Some(confirmed) = fits(e, w) else { return false };
    let named = (!surname(e.get("author")).is_empty() && !w.authors.is_empty())
        || (year(e).parse::<i32>().is_ok() && !w.years.is_empty());
    (alike(e, w) || (confirmed && same_title(e.get("title"), &w.title) >= 0.8))
        && notice(e.get("title")) == notice(&w.title)
        && first_author(e, w)
        && year_near(e, w)
        && (named || confirmed)
}

/// A record in a few words.
fn label(w: &Work) -> String {
    let (author, year) = (
        w.authors.first().map_or("", |a| a.as_str()),
        w.years.first().map_or("", |y| y.as_str()),
    );
    format!("{author} {year} \"{}\"", head(&w.title, 90))
}

/// A record in a few words, with where it appeared.
fn located(w: &Work) -> String {
    let none = String::new();
    [
        ("vol.", &w.volume),
        ("p.", w.pages.first().unwrap_or(&none)),
        ("doi", &w.doi),
    ]
    .iter()
    .filter(|(_, v)| !v.is_empty())
    .fold(label(w), |all, (name, v)| format!("{all} {name} {v}"))
}

/// Crossref's records nearest to an entry: by first author and title, and with `full` also year and venue.
fn search(net: &dyn Fetch, e: &Entry, full: bool) -> std::result::Result<Vec<Work>, String> {
    let venue = ["journal", "journaltitle", "booktitle"]
        .iter()
        .map(|f| e.get(f))
        .find(|v| !v.is_empty())
        .unwrap_or("");
    let parts = [
        surname(e.get("author")),
        if full { year(e).to_owned() } else { String::new() },
        plain(e.get("title")),
        if full { plain(venue) } else { String::new() },
    ];
    let query = parts
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let url = format!(
        "{CROSSREF}?rows=5&query.bibliographic={}",
        utf8_percent_encode(&query, NON_ALPHANUMERIC)
    );
    let (status, body) = net.get(&url);
    if status != 200 {
        return Err(answered("Crossref", status));
    }
    let value: Value = serde_json::from_str(&body).map_err(|_| "Crossref sent an unreadable reply".to_owned())?;
    Ok(value["message"]["items"]
        .as_array()
        .into_iter()
        .flatten()
        .map(crossref)
        .collect())
}

/// A search always returns something; a hit counts only when title, first author and year agree.
fn by_title(net: &dyn Fetch, e: &Entry) -> Found {
    let hits = match search(net, e, true) {
        Ok(hits) => hits,
        Err(why) => return Found::Unchecked(why),
    };
    if let Some(hit) = hits
        .iter()
        .filter(|w| agrees(e, w))
        .min_by_key(|w| w.kind != "journal-article")
    {
        return Found::Work(Box::new(hit.clone()));
    }
    let near: Vec<String> = hits.iter().filter(|w| alike(e, w)).take(2).map(located).collect();
    let near = if near.is_empty() {
        String::new()
    } else {
        format!("; close in title: {}", near.join("; "))
    };
    Found::Absent(format!(
        "no DOI or arXiv id, and Crossref has no record that agrees in title, first author, year, volume and pages (books, reports and older volumes are often absent){near}"
    ))
}

/// The journal article a preprint became, when Crossref has one with its title and first author
/// from the year before the preprint to five years after.
fn journal_version(net: &dyn Fetch, e: &Entry, w: &Work) -> Option<String> {
    let first = years(w).min()?;
    let hits = search(net, e, false).ok()?;
    let hit = hits.iter().find(|hit| {
        hit.kind == "journal-article"
            && same_title(e.get("title"), &hit.title) >= 0.8
            && first_author(e, hit)
            && years(hit).any(|y| (first - 1..=first + 5).contains(&y))
    })?;
    Some(format!(
        "doi {} (Crossref has a journal article with this title and first author)",
        hit.doi
    ))
}

/// The record of each entry, in order: by DOI, else by arXiv id, else by a title search when `titles`
/// allows it. Entries the budget does not reach stay unchecked.
pub fn lookup(entries: &[Entry], net: &dyn Fetch, titles: bool, budget: Duration) -> Vec<Found> {
    let started = Instant::now();
    let late = || started.elapsed() >= budget;
    // One result per entry: two entries may share a key.
    let mut found: Vec<Option<Found>> = entries.iter().map(|_| None).collect();
    let mut papers: Vec<(usize, String)> = vec![];
    for (n, e) in entries.iter().enumerate() {
        let doi = doi(e);
        found[n] = Some(if late() {
            Found::Unchecked(UNREACHED.into())
        } else if !doi.is_empty() && !re!(r"^10\.\d{4,9}/\S+$").is_match(&doi) {
            Found::Unchecked("its doi field does not hold a DOI; nothing was sent".into())
        } else if !doi.is_empty() {
            by_doi(net, &doi)
        } else if let Some(id) = arxiv(e) {
            papers.push((n, id));
            continue;
        } else if let Some(why) = unsent(e) {
            Found::Unchecked(why.into())
        } else if plain(e.get("title")).is_empty() {
            Found::Unchecked("no DOI, arXiv id or title".into())
        } else if !titles {
            Found::Unchecked("no DOI or arXiv id, and the title search is off".into())
        } else {
            by_title(net, e)
        });
    }
    for chunk in papers.chunks(40) {
        let ids: Vec<&str> = chunk.iter().map(|(_, id)| id.as_str()).collect();
        let reply = (!late()).then(|| net.get(&format!("{ARXIV}?id_list={}&max_results={}", ids.join(","), ids.len())));
        let works = reply
            .as_ref()
            .filter(|(status, _)| *status == 200)
            .map(|(_, body)| arxiv_feed(body));
        for (n, id) in chunk {
            found[*n] = Some(match (&reply, &works) {
                (None, _) => Found::Unchecked(UNREACHED.into()),
                (Some((status, _)), None) => Found::Unchecked(answered("arXiv", *status)),
                (_, Some(works)) => match works.get(id) {
                    Some(work) => Found::Work(Box::new(work.clone())),
                    None => Found::Absent(format!("arXiv has no paper {id}")),
                },
            });
        }
    }
    // A preprint may have appeared in a journal without its record saying so.
    for (e, record) in entries.iter().zip(&mut found) {
        if let Some(Found::Work(w)) = record
            && titles
            && w.published.is_none()
            && (preprint(e) || w.kind == "posted-content")
            && !late()
        {
            w.published = journal_version(net, e, w);
        }
    }
    found.into_iter().flatten().collect()
}

/// How an entry differs from its record, and what the record adds.
fn compare(e: &Entry, w: &Work) -> Vec<String> {
    let src = w.source;
    let mut out = vec![];
    let author = first_author(e, w);
    let known = w.years.first().map_or("", |y| y.as_str());
    if !plain(e.get("title")).is_empty() && !w.title.is_empty() && same_title(e.get("title"), &w.title) < 0.8 {
        if !author {
            return vec![format!("the identifier belongs to another work in {src}: {}", label(w))];
        }
        out.push(format!("title differs; {src}: \"{}\"", head(&w.title, 90)));
    }
    if !author {
        out.push(format!(
            "first author '{}' vs {src} '{}'",
            surname(e.get("author")),
            w.authors[0]
        ));
    }
    let mine = year(e);
    let is_preprint = preprint(e) || w.kind == "posted-content";
    if let Some(place) = w.published.as_ref().filter(|_| is_preprint) {
        out.push(format!("preprint now published: {place}"));
    } else if (src != "arXiv" || is_preprint)
        && !mine.is_empty()
        && !w.years.is_empty()
        && !w.years.iter().any(|y| y == mine)
    {
        let near = mine.parse::<i32>().is_ok_and(|m| years(w).any(|y| (y - m).abs() == 1));
        let note = if near {
            " (one year apart; online and print years often differ)"
        } else {
            ""
        };
        out.push(format!("year {mine} vs {src} {known}{note}"));
    }
    let article = w.kind == "journal-article";
    let volume = e.get("volume").trim();
    if !volume.is_empty() && !w.volume.is_empty() && !same_volume(volume, &w.volume) {
        out.push(format!("volume {volume} vs {src} {}", w.volume));
    } else if volume.is_empty() && !w.volume.is_empty() && article {
        out.push(format!("no volume in .bib; {src} has {}", w.volume));
    }
    let theirs = record_pages(w);
    match entry_page(e) {
        Some(page) if page_number(&page) && !theirs.is_empty() && !theirs.contains(&page) => {
            out.push(format!("pages {page} vs {src} {}", theirs[0]))
        }
        None if !w.pages.is_empty() && article => out.push(format!("no pages in .bib; {src} has {}", w.pages[0])),
        _ => {}
    }
    if doi(e).is_empty() && !w.doi.is_empty() && !(is_preprint && w.published.is_some()) {
        let how = if src == "arXiv" {
            "for the published version"
        } else {
            "for this title, first author and year"
        };
        out.push(format!("no doi in .bib; {src} has {} {how}", w.doi));
    }
    out.extend(w.notices.iter().cloned());
    out
}

/// The outcome for a set of entries: one line per finding, and how many entries fell in each class.
#[derive(Default)]
pub struct Report {
    pub lines: Vec<String>,
    pub agree: usize,
    pub findings: usize,
    pub absent: Vec<String>,
    pub unchecked: usize,
    /// Preprints the databases know no published version of.
    pub preprints: Vec<String>,
}

impl Report {
    /// The counts, then the findings.
    pub fn text(&self) -> String {
        let (lost, total) = (
            self.absent.len(),
            self.agree + self.findings + self.absent.len() + self.unchecked,
        );
        let (agree, findings, unchecked) = (self.agree, self.findings, self.unchecked);
        let head = format!(
            "{total} entries against Crossref, DataCite, doi.org and arXiv: {agree} agree, {findings} with findings, {lost} not found, {unchecked} not checked"
        );
        [head].iter().chain(&self.lines).cloned().collect::<Vec<_>>().join("\n")
    }
}

pub fn check(entries: &[Entry], found: &[Found]) -> Report {
    let mut r = Report::default();
    let mut unreached: Vec<&str> = vec![];
    let mut used: BTreeMap<&str, usize> = BTreeMap::new();
    let mut works: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (e, record) in entries.iter().zip(found) {
        let key = &e.key;
        *used.entry(key).or_default() += 1;
        match record {
            Found::Work(w) if plain(e.get("title")).is_empty() || plain(&w.title).is_empty() => {
                r.unchecked += 1;
                r.lines.push(format!(
                    "{key}: not checked: no title to compare with the {} record",
                    w.source
                ));
            }
            Found::Work(w) => {
                let lines = compare(e, w);
                *(if lines.is_empty() {
                    &mut r.agree
                } else {
                    &mut r.findings
                }) += 1;
                if (preprint(e) || w.kind == "posted-content") && w.published.is_none() {
                    r.preprints.push(key.clone());
                }
                let keys = works.entry(&w.doi).or_default();
                if !w.doi.is_empty() && !keys.contains(&key.as_str()) {
                    keys.push(key);
                }
                r.lines.extend(lines.into_iter().map(|line| format!("{key}: {line}")));
            }
            Found::Absent(why) => {
                r.absent.push(key.clone());
                r.lines.push(format!("{key}: not found: {why}"));
            }
            Found::Unchecked(why) if why == UNREACHED => unreached.push(key),
            Found::Unchecked(why) => {
                r.unchecked += 1;
                r.lines.push(format!("{key}: not checked: {why}"));
            }
        }
    }
    // What concerns the bibliography as a whole.
    for (key, times) in used.iter().filter(|(_, times)| **times > 1) {
        r.lines.push(format!(
            "{key}: key used {times} times in the .bib; BibTeX keeps the first"
        ));
    }
    for (doi, keys) in works.iter().filter(|(_, keys)| keys.len() > 1) {
        r.lines.push(format!(
            "{}: {} keys for one record (doi {doi})",
            keys.join(", "),
            keys.len()
        ));
    }
    if !unreached.is_empty() {
        r.unchecked += unreached.len();
        r.lines.push(format!(
            "{} entries not reached in this call; ask again with keys: {}",
            unreached.len(),
            unreached.join(",")
        ));
    }
    r
}

/// Keys from a comma- or space-separated list.
pub fn keys(list: Option<&str>) -> Vec<String> {
    list.unwrap_or("")
        .split([',', ' '])
        .filter(|k| !k.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Check the entries a document cites (all of them under \nocite{*}), or just `only`: the entries and the report.
pub fn run(root: &Path, doc: &Doc, only: &[String], titles: bool, net: &dyn Fetch) -> Result<(Vec<Entry>, Report)> {
    let cited: Vec<String> = crate::tex::cites(doc).into_iter().map(|(k, _)| k).collect();
    let all = doc.text.contains("\\nocite{*}");
    let wanted = if only.is_empty() { &cited } else { only };
    let entries: Vec<Entry> = crate::cite::entries(root, doc)?
        .into_iter()
        .filter(|e| (all && only.is_empty()) || wanted.contains(&e.key))
        .collect();
    let mut report = check(&entries, &lookup(&entries, net, titles, BUDGET));
    let missing: Vec<&str> = wanted
        .iter()
        .filter(|k| !entries.iter().any(|e| &e.key == *k))
        .map(String::as_str)
        .collect();
    if !missing.is_empty() {
        report.lines.push(format!(
            "{} cited keys have no .bib entry: {}",
            missing.len(),
            missing.join(", ")
        ));
    }
    Ok((entries, report))
}

fn ads_work(d: &Value) -> Work {
    let list = |field: &str| {
        let items = d[field].as_array().into_iter().flatten();
        items.filter_map(Value::as_str).map(str::to_owned)
    };
    let kind = s(d, "doctype");
    let preprint = kind == "eprint" || plain(&s(d, "pub")).contains("arxiv");
    let journal = kind == "article" && !preprint;
    let doi = list("doi").find(|x| !x.starts_with("10.48550/")).unwrap_or_default();
    let title = clean(&s(d, "title"));
    Work {
        source: "ADS",
        published: journal.then(|| {
            let doi = if doi.is_empty() { "none" } else { &doi };
            format!("{} {}, doi {doi}", s(d, "pub"), s(d, "year"))
        }),
        doi: doi.to_lowercase(),
        main: title.clone(),
        title,
        authors: list("author").collect(),
        years: Some(s(d, "year")).filter(|y| !y.is_empty()).into_iter().collect(),
        volume: s(d, "volume"),
        pages: list("page").collect(),
        kind: match (journal, preprint) {
            (true, _) => "journal-article".into(),
            (_, true) => "posted-content".into(),
            _ => kind,
        },
        ..Work::default()
    }
}

/// What ADS has for entries the open databases lack or know only as preprints: it holds older papers
/// and joins a preprint to its journal version. By DOI, arXiv id, then title; an entry it lacks gets
/// candidates by first author and year. `ask` runs one ADS query for at most that many records.
pub fn ads(entries: &[Entry], ask: &(dyn Fn(&str, usize) -> Result<Vec<Value>> + Sync)) -> Result<Vec<String>> {
    let one = |e: &Entry| -> Result<Vec<String>> {
        let (key, mine, title) = (&e.key, doi(e), plain(e.get("title")));
        // "and" and "not" are operators to ADS.
        let words = title.split(' ').filter(|w| w.len() > 2 && !["and", "not"].contains(w));
        let words: Vec<&str> = words.take(8).collect();
        let year = Some(year(e)).filter(|y| y.parse::<u16>().is_ok());
        let year = year.map(|y| format!(" year:{y}")).unwrap_or_default();
        let mut tries = vec![];
        if !mine.is_empty() {
            tries.push((format!("doi:\"{mine}\""), true));
        }
        if let Some(id) = arxiv(e) {
            tries.push((format!("identifier:\"arXiv:{id}\""), true));
        } else if !words.is_empty() {
            // The phrase query is fast; the word query (slow at ADS) only when the phrase misses.
            tries.push((format!("title:\"{title}\""), false));
            tries.push((format!("title:({}){year}", words.join(" ")), false));
        }
        let mut near = vec![];
        for (query, identified) in tries {
            let docs = ask(&query, 5)?;
            let works: Vec<(String, Work)> = docs.iter().map(|d| (s(d, "bibcode"), ads_work(d))).collect();
            if let Some((bibcode, w)) = works.iter().find(|(_, w)| identified || agrees(e, w)) {
                let mut lines = vec![format!("in ADS: {bibcode} {}", label(w))];
                if !mine.is_empty() && !w.doi.is_empty() && mine != w.doi && !mine.starts_with("10.48550/") {
                    lines.push(format!("doi {mine} vs ADS {}", w.doi));
                }
                lines.extend(compare(e, w));
                return Ok(lines.iter().map(|line| format!("{key}: {line}")).collect());
            }
            near.extend(works.into_iter().filter(|(_, w)| alike(e, w)));
        }
        // The title under another volume, page, year or first author; else what the first author
        // published that year.
        near.sort_by_key(|(_, w)| !first_author(e, w));
        let near = unique(near.iter().map(|(bibcode, w)| format!("{bibcode} {}", located(w))));
        if !near.is_empty() {
            return Ok(vec![format!(
                "{key}: no ADS record agrees in title, first author, year, volume and pages; close in title: {}",
                near[..near.len().min(2)].join("; ")
            )]);
        }
        let name = surname(e.get("author"));
        let near = if name.is_empty() {
            vec![]
        } else {
            ask(&format!("first_author:\"{name}\"{year}"), 3)?
        };
        let near: Vec<String> = near
            .iter()
            .map(|c| format!("{} \"{}\"", s(c, "bibcode"), head(&s(c, "title"), 60)))
            .collect();
        let near = if near.is_empty() {
            String::new()
        } else {
            format!(" (same author and year: {})", near.join("; "))
        };
        Ok(vec![format!("{key}: not in ADS{near}")])
    };
    let one = &one;
    let lines = std::thread::scope(|scope| {
        let workers: Vec<_> = entries
            .chunks(entries.len().div_ceil(6).max(1))
            .map(|part| scope.spawn(move || part.iter().map(one).collect::<Vec<_>>()))
            .collect();
        let done = workers.into_iter().flat_map(|w| w.join().unwrap());
        done.collect::<Result<Vec<_>>>()
    })?;
    Ok(lines.concat())
}

/// What OpenAlex has for a DOI: the abstract, an open full-text link, and whether it marks the work
/// retracted; None when it does not answer.
fn openalex(net: &dyn Fetch, doi: &str) -> Option<(String, String, bool)> {
    let path = utf8_percent_encode(doi, DOI_PATH);
    let (status, body) = net.get(&format!(
        "{OPENALEX}https://doi.org/{path}?select=abstract_inverted_index,open_access,is_retracted"
    ));
    let value = serde_json::from_str::<Value>(&body).ok().filter(|_| status == 200)?;
    let mut words: Vec<(u64, &str)> = value["abstract_inverted_index"]
        .as_object()
        .into_iter()
        .flatten()
        .flat_map(|(word, at)| {
            at.as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_u64)
                .map(move |p| (p, word.as_str()))
        })
        .collect();
    words.sort_unstable();
    let link = value["open_access"]["oa_url"].as_str().unwrap_or("").to_owned();
    Some((
        words.iter().map(|(_, word)| *word).collect::<Vec<_>>().join(" "),
        link,
        value["is_retracted"] == true,
    ))
}

/// Offsets where a sentence starts: after a blank line, the edge of a non-math environment, an item,
/// a caption or heading opening, and after . ? ! before a capital or a command that can begin one.
fn sentence_starts(text: &str) -> Vec<usize> {
    const MATH: [&str; 7] = [
        "equation", "align", "eqnarray", "gather", "multline", "split", "aligned",
    ];
    const SHORT: [&str; 24] = [
        "al", "et~al", "e.g", "i.e", "cf", "fig", "figs", "eq", "eqs", "eqn", "eqns", "sec", "secs", "sect", "tab",
        "vs", "ref", "refs", "no", "ca", "approx", "dr", "prof", "u.s",
    ];
    // Commands that continue a sentence: a parenthetical citation or a reference after "et al." or "Fig.".
    let inside = re!(
        r"^\\(?:cite(?:p|alp|alt|year|yearpar|num)?|(?:paren|auto|foot|super)cite|(?:eq|auto|c|page)?ref|footnote)$"
    );
    let mut at = vec![0];
    let hard = re!(r"\n[ \t]*\n\s*|\\(?:begin|end)\s*\{([a-zA-Z]+)\*?\}|\\item\b|\\caption\s*(?:\[[^\]]*\]\s*)?\{");
    for c in hard.captures_iter(text) {
        if c.get(1).is_none_or(|name| !MATH.contains(&name.as_str())) {
            at.push(c.get(0).unwrap().end());
        }
    }
    // A heading and the label behind it belong to no sentence.
    for m in re!(r"\\(?:(?:sub)*section|paragraph)\*?\s*(?:\[[^\]]*\]\s*)?\{").find_iter(text) {
        let end = crate::text::group(text, m.end() - 1).map_or(m.end(), |(_, end)| end);
        at.push(
            end + re!(r"^\s*\\label\s*\{[^}]*\}\s*")
                .find(&text[end..])
                .map_or(0, |l| l.end()),
        );
    }
    for c in re!(r#"(\S*)[.?!]["')\]}]*\s+(\\[a-zA-Z]+|[A-Z])"#).captures_iter(text) {
        let word = c[1].trim_start_matches(['(', '[', '{', '~']);
        let initial = word.chars().count() == 1 && word.chars().all(char::is_uppercase);
        if !initial && !SHORT.contains(&word.to_lowercase().as_str()) && !inside.is_match(&c[2]) {
            at.push(c.get(2).unwrap().start());
        }
    }
    // Chinese and Japanese text ends a sentence with its own marks, whatever follows.
    at.extend(re!(r"[。！？][”’」』）]*\s*").find_iter(text).map(|m| m.end()));
    at.sort_unstable();
    at.dedup();
    at
}

/// The text of a span on one line; a long one keeps the part around `around`.
fn excerpt(text: &str, span: Range<usize>, around: Range<usize>) -> String {
    let floor = |mut i: usize| {
        while !text.is_char_boundary(i) {
            i -= 1;
        }
        i
    };
    let (mut start, mut end) = (span.start, span.end);
    let (mut before, mut after) = ("", "");
    if end - start > 600 {
        if around.start.saturating_sub(start) > 380 {
            (start, before) = (floor(around.start - 380), "… ");
        }
        if end.saturating_sub(around.end) > 180 {
            (end, after) = (floor(around.end + 180), " …");
        }
    }
    format!(
        "{before}{}{after}",
        text[start..end].split_whitespace().collect::<Vec<_>>().join(" ")
    )
}

/// A sentence that cites: its span, the span of its citations, and its keys in order.
type Citing = (Range<usize>, Range<usize>, Vec<String>);

/// The sentences that cite within `range`; with `only`, just those keys.
fn citing(doc: &Doc, range: &Range<usize>, only: &[String]) -> Vec<Citing> {
    let cites = crate::tex::cite_spans(doc);
    // A sentence does not start inside a citation, whatever its note says ("Fig. A1").
    let mut starts = sentence_starts(&doc.text);
    starts.retain(|s| !cites.iter().any(|(c, _)| c.start < *s && *s < c.end));
    let mut sentences: Vec<Citing> = vec![];
    for (at, list) in cites {
        let keys: Vec<String> = list
            .split(',')
            .map(str::trim)
            .filter(|k| !k.is_empty() && *k != "*" && (only.is_empty() || only.iter().any(|a| a == k)))
            .map(str::to_owned)
            .collect();
        if keys.is_empty() || !range.contains(&at.start) || doc.text[at.clone()].starts_with("\\nocite") {
            continue;
        }
        let i = starts.partition_point(|s| *s <= at.start) - 1;
        let end = starts.get(i + 1).copied().unwrap_or(doc.text.len());
        // The tail of a displayed equation before the sentence is not part of it.
        let tail =
            re!(r"^(?:\s*\\label\s*\{[^}]*\}|\s*\\end\s*\{[a-zA-Z*]+\})+\s*").find(&doc.text[starts[i]..at.start]);
        let span = starts[i] + tail.map_or(0, |m| m.end())..end;
        match sentences.last_mut() {
            Some((last, cites, have)) if *last == span => {
                cites.end = at.end;
                have.extend(keys.into_iter().filter(|k| !have.contains(k)).collect::<Vec<_>>());
            }
            _ => sentences.push((span, at, keys)),
        }
    }
    sentences
}

/// Each citing sentence of a section (number, label or part of its title; else the document), or just
/// those citing `only`, and for each cited work its abstract and an open link: the material for judging
/// whether the work supports the sentence. At most 20 works a call.
pub fn context(
    doc: &Doc,
    entries: &[Entry],
    net: &dyn Fetch,
    section: Option<&str>,
    only: &[String],
    titles: bool,
) -> String {
    const WORKS: usize = 20;
    let sections = doc.sections();
    let (range, place) = match section {
        None => (0..doc.text.len(), "the document".to_owned()),
        Some(query) => match crate::tex::find_section(&sections, query) {
            Some(s) => (s.start..s.end, format!("{} {}", s.num, s.title).trim().to_owned()),
            None => {
                let all: Vec<String> = sections.iter().map(|s| format!("{} {}", s.num, s.title)).collect();
                return format!("no section matches; sections: {}", all.join("; "));
            }
        },
    };
    let sentences = citing(doc, &range, only);
    let order = unique(sentences.iter().flat_map(|(_, _, keys)| keys).cloned());
    let (shown, rest) = order.split_at(order.len().min(WORKS));
    let more = if rest.is_empty() {
        String::new()
    } else {
        format!(", the first {WORKS} shown")
    };
    let mut out = vec![format!(
        "{} citing sentences in {place}; {} works cited{more}",
        sentences.len(),
        order.len()
    )];
    let listed = sentences
        .iter()
        .filter(|(_, _, keys)| keys.iter().any(|k| shown.contains(k)));
    for (n, (span, cites, keys)) in listed.enumerate() {
        out.push(format!("[{}] {}  {}", n + 1, doc.at(cites.start), keys.join(", ")));
        out.push(format!("    {}", excerpt(&doc.text, span.clone(), cites.clone())));
    }
    let cited: Vec<Entry> = shown
        .iter()
        .filter_map(|k| entries.iter().find(|e| &e.key == k))
        .cloned()
        .collect();
    let records = lookup(&cited, net, titles, BUDGET);
    out.push("works".into());
    for key in shown {
        let Some((e, record)) = cited.iter().zip(&records).find(|(e, _)| &e.key == key) else {
            out.push(format!("{key}: no .bib entry"));
            continue;
        };
        let plain_text = |field: &str| {
            field
                .replace(['{', '}'], "")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        };
        let author = plain_text(re!(r"\s+and\s+").split(e.get("author")).next().unwrap_or(""));
        let who = [author.as_str(), year(e)]
            .into_iter()
            .filter(|p| !p.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        out.push(format!(
            "{key}: {who}{}\"{}\"",
            if who.is_empty() { "" } else { ", " },
            head(&plain_text(e.get("title")), 160)
        ));
        let w = match record {
            Found::Work(w) => w,
            Found::Absent(why) => {
                out.push(format!("  not found: {why}"));
                continue;
            }
            Found::Unchecked(why) => {
                out.push(format!("  not checked: {why}"));
                continue;
            }
        };
        let findings = compare(e, w);
        if let Some(other) = findings.iter().find(|f| f.starts_with("the identifier belongs")) {
            out.push(format!("  {other}"));
            continue;
        }
        out.extend(
            findings
                .iter()
                .filter(|f| f.starts_with("title differs") || f.contains("notice"))
                .map(|f| format!("  {f}")),
        );
        let (mut text, mut link, mut source) = (w.summary.clone(), w.link.clone(), w.source);
        let mut none = "no abstract in Crossref, DataCite, arXiv or OpenAlex";
        if !w.doi.is_empty() && (text.is_empty() || link.is_empty()) {
            let reply = openalex(net, &w.doi);
            if reply.is_none() {
                none = "no abstract in the record, and OpenAlex did not answer";
            }
            let (theirs, open, retracted) = reply.unwrap_or_default();
            if text.is_empty() && !theirs.is_empty() {
                (text, source) = (theirs, "OpenAlex");
            }
            if link.is_empty() {
                link = open;
            }
            if retracted {
                out.push("  OpenAlex marks this work as retracted".into());
            }
        }
        // A publisher that deposits no abstract often has the same paper on arXiv.
        if text.is_empty()
            && let Some(id) = re!(r"arxiv\.org/(?:abs|pdf)/(\d{4}\.\d{4,5})").captures(&link)
            && let Some(paper) =
                arxiv_feed(&net.get(&format!("{ARXIV}?id_list={}&max_results=1", &id[1])).1).remove(&id[1])
            && same_title(e.get("title"), &paper.title) >= 0.8
        {
            (text, source) = (paper.summary, "arXiv");
        }
        let cut = if text.chars().count() > 1800 { " …" } else { "" };
        out.push(if text.is_empty() {
            format!("  {none}")
        } else {
            format!("  abstract ({source}): {}{cut}", head(&text, 1800))
        });
        if !link.is_empty() {
            out.push(format!("  open text: {link}"));
        }
    }
    if !rest.is_empty() {
        out.push(format!("not shown; ask again with keys: {}", rest.join(",")));
    }
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cite::parse_bib;
    use serde_json::json;
    use std::cell::RefCell;
    use std::collections::HashMap;

    const WORKS: &str = "https://api.crossref.org/works";
    const FIND: &str = "https://api.crossref.org/works?rows=5&query.bibliographic=";

    /// Canned replies by URL, JSON or raw text; anything else is 404. Records the requests.
    struct Canned(HashMap<String, (u16, String)>, RefCell<Vec<String>>);
    impl Fetch for Canned {
        fn get(&self, url: &str) -> (u16, String) {
            self.1.borrow_mut().push(url.into());
            self.0.get(url).cloned().unwrap_or((404, String::new()))
        }
    }
    fn canned(replies: Vec<(String, u16, Value)>) -> Canned {
        let text = |body: Value| body.as_str().map_or_else(|| body.to_string(), str::to_owned);
        Canned(
            replies
                .into_iter()
                .map(|(url, status, body)| (url, (status, text(body))))
                .collect(),
            RefCell::new(vec![]),
        )
    }
    /// The report for a .bib text, with its lines joined.
    fn checked(bib: &str, net: &Canned, titles: bool) -> (Report, String) {
        let entries = parse_bib(bib);
        let report = check(&entries, &lookup(&entries, net, titles, Duration::from_secs(3600)));
        let text = report.lines.join("\n");
        (report, text)
    }
    /// A Crossref journal article.
    fn article(doi: &str, title: &str, family: &str, year: u64, volume: &str, page: &str) -> Value {
        json!({"DOI": doi, "type": "journal-article", "title": [title], "author": [{"family": family}],
            "issued": {"date-parts": [[year]]}, "volume": volume, "page": page})
    }
    fn message(work: Value) -> Value {
        json!({"message": work})
    }
    fn project(tex: &str, bib: &str) -> (tempfile::TempDir, Doc) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("main.tex"), tex).unwrap();
        std::fs::write(dir.path().join("refs.bib"), bib).unwrap();
        let doc = Doc::new(dir.path(), "main.tex").unwrap();
        (dir, doc)
    }

    #[test]
    fn a_doi_record_is_compared_field_by_field() {
        let mut smith = article(
            "10.1000/J.2020.01",
            "Dust trails of short-period <i>comets</i>",
            "Smíth",
            2020,
            "340",
            "113-120",
        );
        smith["published-print"] = json!({"date-parts": [[2020, 3]]});
        smith["published-online"] = json!({"date-parts": [[2019, 12, 30]]});
        smith["updated-by"] = json!([{"type": "retraction", "DOI": "10.1000/j.2021.99", "source": "retraction-watch"},
            {"type": "retraction", "DOI": "10.1000/j.2021.99", "source": "publisher"}]);
        let net = canned(vec![
            (format!("{WORKS}/10.1000/j.2020.01"), 200, message(smith)),
            (
                format!("{WORKS}/10.1000/agu"),
                200,
                message(article(
                    "10.1000/agu",
                    "Radar shapes",
                    "Lee",
                    2008,
                    "113",
                    "2008JD009944",
                )),
            ),
        ]);
        // The DOI is given with its prefix and a LaTeX escape; the year is the online one; the title has markup.
        let bib = "@article{Smith2020, author={Sm{\\'\\i}th, J.}, title={Dust trails of short-period comets}, date={2019-12-30}, volume={34}, doi={https://doi.org/10.1000/J.2020.01.}}\n\
            @article{Lee2008, author={Lee, A.}, title={Radar shapes}, year={2008}, volume={113}, pages={D13103}, doi={10.1000/{agu}}}\n\
            @article{Other, author={Kim, C.}, title={Thermal inertia}, year={2020}, doi={10.1000/j.2020.01}}";
        let (report, text) = checked(bib, &net, true);
        assert_eq!(
            report.lines,
            [
                "Smith2020: volume 34 vs Crossref 340",
                "Smith2020: no pages in .bib; Crossref has 113-120",
                "Smith2020: retraction notice, doi 10.1000/j.2021.99",
                // A manuscript number in the record is not a page; another work under the DOI is named.
                "Other: the identifier belongs to another work in Crossref: Smíth 2020 \"Dust trails of short-period comets\"",
                "Smith2020, Other: 2 keys for one record (doi 10.1000/j.2020.01)",
            ],
            "{text}"
        );
        assert_eq!((report.agree, report.findings), (1, 2));
    }

    #[test]
    fn records_are_read_as_publishers_deposit_them() {
        // Subtitle apart, markup inside a word, entities escaped twice, a joined surname, a team listed first,
        // a volume range, and a year one off.
        let record = json!({"DOI": "10.1000/venus", "type": "journal-article",
            "title": ["HDO and SO<sub>2</sub> mapping of Venus&amp;#8217;s clouds"], "subtitle": ["III. Variations"],
            "author": [{"name": "The Venus Team"}, {"family": "DEPATER", "given": "I"}],
            "issued": {"date-parts": [[2016]]}, "volume": "341-344", "page": "74"});
        let net = canned(vec![(format!("{WORKS}/10.1000/venus"), 200, message(record))]);
        let bib = "@article{dePater2015, author={de Pater, Imke}, title={{HDO} and {SO2} mapping of {Venus}'s clouds - {III}. {Variations}}, year={2015}, volume={341}, pages={74}, doi={10.1000/venus}}\n\
            @article{Team2016, author={{The Venus Team} and de Pater, Imke}, title={HDO and SO2 mapping of Venus's clouds}, year={2016}, volume={344}, pages={74}, doi={10.1000/venus}}";
        assert_eq!(
            checked(bib, &net, true).0.lines,
            [
                "dePater2015: year 2015 vs Crossref 2016 (one year apart; online and print years often differ)",
                "dePater2015, Team2016: 2 keys for one record (doi 10.1000/venus)"
            ]
        );
    }

    #[test]
    fn absent_and_unanswered_are_kept_apart() {
        let net = canned(vec![
            (format!("{WORKS}/10.1000/busy"), 429, json!({})),
            (
                "https://doi.org/api/handles/10.1000/elsewhere".into(),
                200,
                json!({"responseCode": 1}),
            ),
        ]);
        let bib = "@article{Gone, title={A}, doi={10.1000/gone}}\n@article{Busy, title={B}, doi={10.1000/busy}}\n@article{Else, title={C}, doi={10.1000/elsewhere}}";
        let (report, text) = checked(bib, &net, true);
        assert_eq!((report.absent.clone(), report.unchecked), (vec!["Gone".to_owned()], 2));
        for want in [
            "Gone: not found: doi 10.1000/gone does not exist",
            "Busy: not checked: Crossref is limiting requests",
            "Else: not checked: doi 10.1000/elsewhere is registered",
        ] {
            assert!(text.contains(want), "{want}\n{text}");
        }
    }

    #[test]
    fn preprints_report_where_they_were_published() {
        let datacite = json!({"data": {"attributes": {"doi": "10.48550/arXiv.2001.00001", "titles": [{"title": "Dust trails"}],
            "creators": [{"name": "Smith, J.", "familyName": "Smith"}], "publicationYear": 2020, "types": {"resourceTypeGeneral": "Text"},
            "relatedIdentifiers": [{"relationType": "IsVersionOf", "relatedIdentifier": "10.1000/j.2020.01", "relatedIdentifierType": "DOI"}]}}});
        let paper = |id: &str, title: &str, name: &str, more: &str| {
            format!(
                "<entry><id>http://arxiv.org/abs/{id}v3</id><published>2020-02-01T00:00:00Z</published><updated>2021-05-01T00:00:00Z</updated>\
                <title>{title}</title><author><name>{name}</name></author>{more}</entry>"
            )
        };
        let feed = format!(
            "<feed>{}{}</feed>",
            paper(
                "2002.00002",
                "Radar shapes of\n  small asteroids",
                "Ann Lee",
                "<arxiv:journal_ref xmlns:arxiv=\"x\">AJ 161, 1</arxiv:journal_ref>"
            ),
            paper("2004.00004", "Thermal inertia of small bodies", "C. Kim", "")
        );
        let net = canned(vec![
            (
                "https://api.datacite.org/dois/10.48550/arxiv.2001.00001".into(),
                200,
                datacite,
            ),
            (
                "https://export.arxiv.org/api/query?id_list=2002.00002,2003.00003,2004.00004&max_results=3".into(),
                200,
                Value::String(feed),
            ),
            // The arXiv record of the last one names no journal; Crossref has the article it became.
            (
                format!("{FIND}kim%20thermal%20inertia%20of%20small%20bodies"),
                200,
                json!({"message": {"items": [
                article("10.1000/kim", "Thermal inertia of small bodies", "Kim", 2022, "5", "1-9")]}}),
            ),
        ]);
        let bib = "@article{Smith2020, author={Smith, J.}, title={Dust trails}, journal={arXiv e-prints}, year={2020}, doi={10.48550/arXiv.2001.00001}}\n\
            @misc{Lee2020, author={Lee, Ann}, title={Radar shapes of small asteroids}, year={2020}, eprint={2002.00002}}\n\
            @misc{Ghost, author={Nobody, A.}, title={Never written}, eprint={arXiv:2003.00003v1}}\n\
            @misc{Kim2020, author={Kim, C.}, title={Thermal inertia of small bodies}, year={2020}, url={https://arxiv.org/abs/2004.00004}}";
        let (report, _) = checked(bib, &net, true);
        assert_eq!(
            report.lines,
            [
                "Smith2020: preprint now published: doi 10.1000/j.2020.01",
                "Lee2020: preprint now published: AJ 161, 1",
                "Ghost: not found: arXiv has no paper 2003.00003",
                "Kim2020: preprint now published: doi 10.1000/kim (Crossref has a journal article with this title and first author)",
            ]
        );
        assert!(report.preprints.is_empty());
    }

    #[test]
    fn a_title_search_needs_title_author_and_year_to_agree() {
        let hits = json!({"message": {"items": [
            article("10.1000/other", "Dust trails of short-period comets", "Other", 2020, "", ""),
            article("10.1000/j.2020.01", "Dust trails of short-period comets", "Smith", 2020, "340", "113-120")]}});
        let net = canned(vec![
            (
                format!("{FIND}smith%202020%20dust%20trails%20of%20short%20period%20comets%20icarus"),
                200,
                hits,
            ),
            (
                format!("{FIND}old%201988%20continuous%20absorption%20reconsidered%20a%20a"),
                200,
                json!({"message": {"items": []}}),
            ),
        ]);
        let bib = "@article{Smith2020, author={Smith, J.}, title={Dust trails of short-period comets}, journal={Icarus}, year={2020}, volume={340}, pages={113--120}}\n\
            @article{Old1988, author={Old, A.}, title={Continuous absorption reconsidered}, journal={A\\&A}, year={1988}}\n\
            @article{Mine2026, author={Me, A.}, title={Work in progress}, journal={Icarus, submitted}, year={2026}}\n\
            @article{Next2999, author={Me, A.}, title={Later work}, journal={Icarus}, year={2999}}\n\
            @software{Code, author={Me, A.}, title={A code}, url={https://example.org}, year={2020}}";
        let (report, text) = checked(bib, &net, true);
        for want in [
            "Smith2020: no doi in .bib; Crossref has 10.1000/j.2020.01",
            "Old1988: not found: no DOI or arXiv id, and Crossref has no record that agrees in title",
            "Mine2026: not checked: marked as unpublished; nothing was sent",
            "Next2999: not checked: looks unpublished",
            "Code: not checked: a web page, software or manual without DOI; nothing to look up",
        ] {
            assert!(text.contains(want), "{want}\n{text}");
        }
        assert_eq!((report.findings, report.absent.len(), report.unchecked), (1, 1, 3));
        // What is unpublished or not in any database never left; with the title search off nothing does.
        assert_eq!(net.1.borrow().len(), 2);
        let quiet = canned(vec![]);
        assert_eq!(
            (checked(bib, &quiet, false).0.unchecked, quiet.1.borrow().len()),
            (5, 0)
        );
    }

    #[test]
    fn a_title_alone_does_not_pick_between_papers_that_share_it() {
        let title = "Infrared observations of the Jovian system";
        let mut r#abstract = article("10.1000/abstract", title, "Hanel", 1979, "", "");
        r#abstract["type"] = json!("posted-content");
        let hits = json!({"message": {"items": [r#abstract,
            article("10.1000/voyager1", title, "Hanel", 1979, "204", "972-976"),
            article("10.1000/voyager2", title, "Hanel", 1979, "206", "952-956")]}});
        let query = "infrared%20observations%20of%20the%20jovian%20system";
        let net = canned(vec![
            (format!("{FIND}hanel%201979%20{query}%20science"), 200, hits.clone()),
            (format!("{FIND}hanel%201979%20{query}%20icarus"), 200, hits.clone()),
            (format!("{FIND}{query}%20icarus"), 200, hits.clone()),
            (format!("{FIND}corrigendum%20to%20{query}%20icarus"), 200, hits),
        ]);
        // The first names volume 206, page 952: neither the abstract nor the other paper may be taken.
        // A correction is not the paper it corrects, and a bare title has nothing to be checked against.
        let bib = format!(
            "@article{{Hanel1979, author={{Hanel, R.}}, title={{{title}}}, journal={{Science}}, year={{1979}}, volume={{206}}, pages={{952--956}}}}\n\
             @article{{Hanel1979b, author={{Hanel, R.}}, title={{{title}}}, journal={{Icarus}}, year={{1979}}, volume={{40}}, pages={{1--9}}}}\n\
             @article{{Bare, title={{{title}}}, journal={{Icarus}}}}\n\
             @article{{Fix, title={{Corrigendum to “{{Infrared}} observations of the Jovian system”}}, journal={{Icarus}}}}"
        );
        let (report, text) = checked(&bib, &net, true);
        assert!(
            text.contains("Hanel1979: no doi in .bib; Crossref has 10.1000/voyager2"),
            "{text}"
        );
        assert!(
            text.contains("Hanel1979b: not found: no DOI or arXiv id, and Crossref has no record that agrees in title, first author, year, volume and pages")
                && text.contains(&format!("close in title: Hanel 1979 \"{title}\" doi 10.1000/abstract; Hanel 1979 \"{title}\" vol. 204 p. 972-976 doi 10.1000/voyager1")),
            "{text}"
        );
        assert_eq!(
            (report.findings, report.absent.as_slice()),
            (
                1,
                ["Hanel1979b".to_owned(), "Bare".to_owned(), "Fix".to_owned()].as_slice()
            )
        );
    }

    #[test]
    fn two_entries_under_one_key_each_keep_their_own_record() {
        let part = |n: &str, doi: &str, page: &str| {
            message(article(
                doi,
                &format!("Weather layer. Part {n}"),
                "Young",
                2019,
                "326",
                page,
            ))
        };
        let net = canned(vec![
            (format!("{WORKS}/10.1000/one"), 200, part("I", "10.1000/one", "225-252")),
            (
                format!("{WORKS}/10.1000/two"),
                200,
                part("II", "10.1000/two", "253-268"),
            ),
        ]);
        let bib = "@article{Young2019, author={Young, R.}, title={Weather layer. Part I}, year={2019}, volume={326}, pages={225--252}, doi={10.1000/one}}\n\
            @article{Young2019, author={Young, R.}, title={Weather layer. Part II}, year={2019}, volume={326}, pages={253--268}, doi={10.1000/two}}\n\
            @article{Young2019b, author={Young, R.}, title={Weather layer. Part II}, year={2019}, volume={326}, pages={253--268}, doi={10.1000/two}}";
        let (report, text) = checked(bib, &net, true);
        assert_eq!(report.agree, 3, "{text}");
        assert_eq!(
            report.lines,
            [
                "Young2019: key used 2 times in the .bib; BibTeX keeps the first",
                "Young2019, Young2019b: 2 keys for one record (doi 10.1000/two)"
            ]
        );
        // Entries beyond the time budget are listed for another call, and nothing is asked.
        let late = canned(vec![]);
        let entries =
            parse_bib("@article{A, title={One}, doi={10.1000/a}}\n@misc{B, title={Two}, eprint={2001.00001}}");
        let report = check(&entries, &lookup(&entries, &late, true, Duration::ZERO));
        assert_eq!(
            report.lines,
            ["2 entries not reached in this call; ask again with keys: A,B"]
        );
        assert_eq!((report.unchecked, late.1.borrow().len()), (2, 0));
    }

    #[test]
    fn context_pairs_each_citing_sentence_with_the_abstracts() {
        let (dir, doc) = project(
            "\\documentclass{article}\n\\begin{document}\n\\section{Intro}\n\
             Dust trails were mapped by Smith et al. \\citep{Smith2020}. Their shapes follow Fig. \\ref{f}\n\\citep{Lee2021,Smith2020}. Nothing is cited here.\n\n\
             \\section{Method}\\label{sec:m}\n\\citet{Lee2021} used radar. See e.g. \\citet{Ghost} and \\citep{Kim2019}.\n\
             \\begin{equation}\nx = 1 .\n\\label{eq:x}\n\\end{equation}\nHere $x$ follows \\citet{Lee2021}。这一形式见 \\cite{Kim2019}。下一句。\n\
             Shapes vary \\citep[see their Sect. 3. Also Fig. 2]{Lee2021} and \\citep[][Fig. A1]{Kim2019} widely. After this.\n\
             \\appendix\n\\section{Details}\nMore in \\citet{Lee2021}.\n\\bibliography{refs}\n\\end{document}\n",
            "@article{Smith2020, author={Smith, J. and Other, B.}, title={Dust trails of short-period comets}, year={2020}, doi={10.1000/j.2020.01}}\n\
             @article{Lee2021, author={Lee, Ann}, title={Radar shapes}, year={2021}, doi={10.1000/lee}}\n\
             @article{Kim2019, author={Kim, C.}, title={Thermal inertia}, year={2019}, doi={10.1000/kim}}",
        );
        let mut smith = article(
            "10.1000/j.2020.01",
            "Dust trails of short-period comets",
            "Smith",
            2020,
            "340",
            "113-120",
        );
        smith["abstract"] = json!("<jats:title>Abstract</jats:title><jats:p>We map dust trails.</jats:p>");
        let feed = "<feed><entry><id>http://arxiv.org/abs/1901.00001v2</id><published>2019-01-01T00:00:00Z</published>\
            <title>Thermal inertia</title><summary>We measure\n thermal inertia.</summary><author><name>C. Kim</name></author></entry></feed>";
        let open = |doi: &str| {
            format!(
                "https://api.openalex.org/works/https://doi.org/{doi}?select=abstract_inverted_index,open_access,is_retracted"
            )
        };
        let net = canned(vec![
            (format!("{WORKS}/10.1000/j.2020.01"), 200, message(smith)),
            (
                format!("{WORKS}/10.1000/lee"),
                200,
                message(article("10.1000/lee", "Radar shapes", "Lee", 2021, "", "")),
            ),
            (
                format!("{WORKS}/10.1000/kim"),
                200,
                message(article("10.1000/kim", "Thermal inertia", "Kim", 2019, "", "")),
            ),
            (
                open("10.1000/j.2020.01"),
                200,
                json!({"abstract_inverted_index": {"ignored": [0]}, "open_access": {"oa_url": "https://arxiv.org/abs/2001.00001"}, "is_retracted": true}),
            ),
            (
                open("10.1000/lee"),
                200,
                json!({"abstract_inverted_index": {"shapes": [1, 3], "Radar": [0], "measure": [2]}, "open_access": {"oa_url": null}}),
            ),
            (
                open("10.1000/kim"),
                200,
                json!({"abstract_inverted_index": null, "open_access": {"oa_url": "https://arxiv.org/pdf/1901.00001"}}),
            ),
            (
                "https://export.arxiv.org/api/query?id_list=1901.00001&max_results=1".into(),
                200,
                Value::String(feed.into()),
            ),
        ]);
        let entries = crate::cite::entries(dir.path(), &doc).unwrap();
        let ask = |section, list: &str| context(&doc, &entries, &net, section, &keys(Some(list)), true);
        let all = ask(None, "");
        for want in [
            "8 citing sentences in the document; 4 works cited",
            // "et al." and "Fig." end no sentence; a heading, its label and an equation's tail belong to none;
            // a note inside a citation does not cut it; Chinese full stops end one.
            "[1] main.tex:4  Smith2020\n    Dust trails were mapped by Smith et al. \\citep{Smith2020}.",
            "[2] main.tex:5  Lee2021, Smith2020\n    Their shapes follow Fig. \\ref{f} \\citep{Lee2021,Smith2020}.",
            "[3] main.tex:8  Lee2021\n    \\citet{Lee2021} used radar.",
            "[4] main.tex:8  Ghost, Kim2019\n    See e.g. \\citet{Ghost} and \\citep{Kim2019}.",
            "[5] main.tex:13  Lee2021\n    Here $x$ follows \\citet{Lee2021}。",
            "[6] main.tex:13  Kim2019\n    这一形式见 \\cite{Kim2019}。",
            "[7] main.tex:14  Lee2021, Kim2019\n    Shapes vary \\citep[see their Sect. 3. Also Fig. 2]{Lee2021} and \\citep[][Fig. A1]{Kim2019} widely.",
            "Smith2020: Smith, J. 2020, \"Dust trails of short-period comets\"\n  OpenAlex marks this work as retracted\n  abstract (Crossref): We map dust trails.\n  open text: https://arxiv.org/abs/2001.00001",
            "Lee2021: Lee, Ann 2021, \"Radar shapes\"\n  abstract (OpenAlex): Radar shapes measure shapes",
            "Kim2019: Kim, C. 2019, \"Thermal inertia\"\n  abstract (arXiv): We measure thermal inertia.\n  open text: https://arxiv.org/pdf/1901.00001",
            "Ghost: no .bib entry",
        ] {
            assert!(all.contains(want), "{want}\n{all}");
        }
        assert!(
            !all.contains("Nothing is cited") && !all.contains("After this"),
            "{all}"
        );
        let method = ask(Some("sec:m"), "Lee2021");
        assert!(
            method.starts_with("3 citing sentences in 2 Method; 1 works cited\n[1] main.tex:8  Lee2021"),
            "{method}"
        );
        // An appendix is lettered from A.
        assert!(ask(Some("nowhere"), "").starts_with("no section matches; sections: 1 Intro; 2 Method; A Details"));
        assert!(ask(Some("A"), "").starts_with("1 citing sentences in A Details; 1 works cited"));
        // The check of the same document names the cited key that has no entry.
        let (checked, report) = run(dir.path(), &doc, &[], true, &net).unwrap();
        assert_eq!(checked.len(), 3);
        assert!(report.text().starts_with("3 entries against Crossref, DataCite, doi.org and arXiv: 2 agree, 1 with findings, 0 not found, 0 not checked"), "{}", report.text());
        assert_eq!(report.lines.last().unwrap(), "1 cited keys have no .bib entry: Ghost");
    }

    #[test]
    fn fields_are_read_as_people_write_them() {
        let e = parse_bib(
            "@article{A, author={Yang, X.}, title={T}, date-added={2020-01-01}, doi={doi:10.1007/978-3{\\_}7%3C1.}, note={Unpublished manuscript}}\n\
             @unpublished{B, title={T}}\n@article{C, title={T}, doi={TBD}, year={1990}, volume={1}}\n\
             @article{D, author = \"M{\\\"u}ller, K.\", title = \"T\", url={https://arxiv.org/abs/2004.00004v2}}",
        );
        assert_eq!(
            (doi(&e[0]).as_str(), unsent(&e[0]).is_some(), unsent(&e[1]).is_some()),
            ("10.1007/978-3_7<1", true, true)
        );
        assert_eq!(
            (surname(e[3].get("author")), arxiv(&e[3])),
            ("muller".to_owned(), Some("2004.00004".to_owned()))
        );
        // A surname is the end of a full name: "Yang" is not the first author "Jian-Yang Li".
        let li = Work {
            authors: vec!["Jian-Yang Li".into()],
            ..Default::default()
        };
        assert!(!first_author(&e[0], &li) && first_author(&e[0].with("author", "Li, J.-Y."), &li));
        // "Jr" and "III" are no part of it; a family name may be the first of two.
        let dalton = Work {
            authors: vec!["Dalton".into()],
            source: "Crossref",
            ..Default::default()
        };
        assert!(first_author(&e[0].with("author", "Dalton III, J. B."), &dalton));
        assert!(
            first_author(&e[0].with("author", "Dalton Smith, J."), &dalton)
                && !first_author(&e[0].with("author", "Dal, J."), &dalton)
        );
        let net = canned(vec![]);
        let report = check(&e[2..3], &lookup(&e[2..3], &net, true, BUDGET));
        assert_eq!(
            report.lines,
            ["C: not checked: its doi field does not hold a DOI; nothing was sent"]
        );
        assert!(net.1.borrow().is_empty());
        // Text between < and > is kept unless it is a tag.
        assert_eq!(clean("x < 1 and <i>y</i> > 2"), "x < 1 and y > 2");
    }

    #[test]
    fn ads_is_compared_like_the_open_databases() {
        let entries = parse_bib(
            "@article{Old1975, author={Old, A.}, title={Thermal inertia of the lunar surface}, journal={Moon}, year={1975}, volume={21}, pages={100--120}}\n\
            @article{Pre2021, author={Jones, Mary}, title={Radar shapes of small asteroids}, journal={arXiv e-prints}, eprint={2101.01234}, year={2021}}\n\
            @article{Typo2020, author={Smith, J. A.}, title={Dust trails of short-period comets}, journal={Icarus}, year={2020}, doi={10.1016/j.icarus.2020.999999}}\n\
            @article{Part1980, author={Lee, Ann}, title={Voyager at Saturn}, journal={Science}, year={1980}, volume={212}}\n\
            @article{Gone1999, author={Nobody, A.}, title={Winds and waves and}, year={1999}}\n",
        );
        let doc = |bibcode: &str, title: &str, author: &str, year: &str, journal: &str, volume: &str, dois: Value| {
            json!({"bibcode": bibcode, "title": [title], "author": [author], "year": year, "pub": journal,
                "volume": volume, "page": ["100"], "doctype": "article", "doi": dois})
        };
        let asked = std::sync::Mutex::new(vec![]);
        let ask = |q: &str, _: usize| -> Result<Vec<Value>> {
            asked.lock().unwrap().push(q.to_owned());
            Ok(match q {
                "title:\"thermal inertia of the lunar surface\"" => vec![doc(
                    "1975Moon...12..100O",
                    "Thermal inertia of the lunar surface",
                    "Old, Adam",
                    "1975",
                    "Moon",
                    "12",
                    json!(["10.1007/BF00000001"]),
                )],
                "identifier:\"arXiv:2101.01234\"" => vec![doc(
                    "2022AJ....163....1J",
                    "Radar shapes of small asteroids",
                    "Jones, Mary",
                    "2022",
                    "The Astronomical Journal",
                    "163",
                    json!(["10.48550/arXiv.2101.01234", "10.3847/1538-3881/ac0001"]),
                )],
                "title:\"dust trails of short period comets\"" => vec![doc(
                    "2020Icar..340..100S",
                    "Dust trails of short-period comets",
                    "Smith, John A.",
                    "2020",
                    "Icarus",
                    "340",
                    json!(["10.1016/j.icarus.2020.000001"]),
                )],
                // The other part of a paper in two parts: the volume rules it out.
                "title:\"voyager at saturn\"" => vec![doc(
                    "1981Sci...215..100L",
                    "Voyager at Saturn",
                    "Lee, Ann",
                    "1981",
                    "Science",
                    "215",
                    json!([]),
                )],
                "first_author:\"nobody\" year:1999" => {
                    vec![json!({"bibcode": "1999Icar..100....1N", "title": ["Something else"]})]
                }
                _ => vec![],
            })
        };
        let text = ads(&entries, &ask).unwrap().join("\n");
        for want in [
            "Old1975: in ADS: 1975Moon...12..100O Old, Adam 1975 \"Thermal inertia of the lunar surface\"",
            "Old1975: volume 21 vs ADS 12",
            "Old1975: no doi in .bib; ADS has 10.1007/bf00000001",
            "Pre2021: preprint now published: The Astronomical Journal 2022, doi 10.3847/1538-3881/ac0001",
            "Typo2020: doi 10.1016/j.icarus.2020.999999 vs ADS 10.1016/j.icarus.2020.000001",
            "Part1980: no ADS record agrees in title, first author, year, volume and pages; close in title: 1981Sci...215..100L Lee, Ann 1981 \"Voyager at Saturn\" vol. 215 p. 100",
            "Gone1999: not in ADS (same author and year: 1999Icar..100....1N \"Something else\")",
        ] {
            assert!(text.contains(want), "{want}\n{text}");
        }
        assert!(
            !text.contains("Pre2021: year") && !text.contains("Typo2020: no doi"),
            "{text}"
        );
        let asked = asked.lock().unwrap();
        // By DOI first, and a title only once the DOI misses; an arXiv id is not followed by a title query.
        assert!(
            asked.contains(&"doi:\"10.1016/j.icarus.2020.999999\"".to_owned()),
            "{asked:?}"
        );
        assert!(!asked.iter().any(|q| q.contains("radar shapes")), "{asked:?}");
        // Words ADS reads as operators are left out of a word query.
        assert!(asked.contains(&"title:(winds waves) year:1999".to_owned()), "{asked:?}");
    }

    #[test]
    fn only_the_known_services_are_ever_called() {
        assert_eq!(pause("https://example.org/works/10.1/x"), None);
        assert_eq!(Net::new().get("https://example.org/works/10.1/x").0, 0);
        assert_eq!(pause(&format!("{FIND}x")), Some(1100));
        assert_eq!(pause("https://export.arxiv.org/api/query?id_list=1"), Some(3000));
    }

    /// The real services on a real project: REFS_PROJECT=<clone> [REFS_SECTION=<number or title>]
    /// cargo test live -- --ignored --nocapture
    #[test]
    #[ignore = "asks the real services"]
    fn live() {
        let root = std::path::PathBuf::from(std::env::var("REFS_PROJECT").unwrap());
        let doc = Doc::new(&root, &crate::tex::find_main(&root, None).unwrap()).unwrap();
        println!("{}", run(&root, &doc, &[], true, &Net::new()).unwrap().1.text());
        if let Ok(section) = std::env::var("REFS_SECTION") {
            let entries = crate::cite::entries(&root, &doc).unwrap();
            println!("{}", context(&doc, &entries, &Net::new(), Some(&section), &[], true));
        }
    }
}
