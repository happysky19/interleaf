//! Citations: .bib entries, and NASA ADS for records and BibTeX.
use crate::config::ADS_TOKEN;
use crate::text::{group, head, re};
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

const API: &str = "https://api.adsabs.harvard.edu/v1";
const FIELDS: &str = "bibcode,doi,title,author,year,pub,volume,page,doctype,identifier";

/// A .bib entry: type, key, lower-case fields.
#[derive(Clone)]
pub struct Entry {
    pub kind: String,
    pub key: String,
    fields: HashMap<String, String>,
}

impl Entry {
    pub fn get(&self, field: &str) -> &str {
        self.fields.get(field).map_or("", |v| v.as_str())
    }

    /// The entry with one field replaced.
    #[cfg(test)]
    pub(crate) fn with(&self, field: &str, value: &str) -> Entry {
        let mut entry = self.clone();
        entry.fields.insert(field.into(), value.into());
        entry
    }
}

/// Entries of the .bib files the document names, read from under `root`; absent files are skipped.
pub fn entries(root: &Path, doc: &crate::tex::Doc) -> Result<Vec<Entry>> {
    let mut all = vec![];
    for b in crate::tex::bib_files(doc) {
        let f = crate::text::project_path(root, Path::new(&b))?;
        if f.is_file() {
            all.extend(parse_bib(&crate::text::read(&f)?));
        }
    }
    Ok(all)
}

pub fn parse_bib(text: &str) -> Vec<Entry> {
    let mut out = vec![];
    for c in re!(r"@(\w+)\s*\{").captures_iter(text) {
        let kind = c[1].to_lowercase();
        if ["string", "preamble", "comment"].contains(&kind.as_str()) {
            continue;
        }
        let open = c.get(0).unwrap().end() - 1;
        let inner = group(text, open).map_or(open + 1..text.len(), |(r, _)| r);
        let (key, body) = text[inner].split_once(',').unwrap_or((&text[open + 1..], ""));
        let mut fields = HashMap::new();
        let mut pos = 0;
        while let Some(f) = re!(r"^[\s,]*([\w:.+-]+)\s*=\s*").captures(&body[pos..]) {
            let v = pos + f.get(0).unwrap().end();
            let Some(first) = body[v..].chars().next() else { break };
            let (val, next) = match first {
                '{' => match group(body, v) {
                    Some((r, end)) => (&body[r], end),
                    None => (&body[v + 1..], body.len()),
                },
                '"' => {
                    // The closing quote stands outside braces: "M{\"u}ller".
                    let mut depth = 0i32;
                    let close = |(_, c): &(usize, char)| {
                        depth += (*c == '{') as i32 - (*c == '}') as i32;
                        *c == '"' && depth <= 0
                    };
                    let k = body[v + 1..]
                        .char_indices()
                        .find(close)
                        .map_or(body.len(), |(k, _)| v + 1 + k);
                    (&body[v + 1..k], (k + 1).min(body.len()))
                }
                _ => {
                    let len = body[v..]
                        .find([',', '}', ' ', '\t', '\n', '\r'])
                        .unwrap_or(body.len() - v);
                    (&body[v..v + len], v + len)
                }
            };
            fields.entry(f[1].to_lowercase()).or_insert_with(|| val.to_owned());
            pos = next;
        }
        out.push(Entry {
            kind,
            key: key.trim().to_owned(),
            fields,
        });
    }
    out
}

/// A letter with a diacritic, as the plain letters a database may give instead.
fn fold(c: char) -> Option<&'static str> {
    const PLAIN: &str = "àáâãäåāăą a çćĉċč c ďđð d èéêëēĕėęě e ĝğġģ g ĥħ h ìíîïĩīĭįı i ĵ j ķ k ĺļľŀł l ñńņň n òóôõöøōŏő o ŕŗř r śŝşšș s ţťŧț t ùúûüũūŭůűų u ŵ w ýÿŷ y źżž z ß ss æ ae œ oe þ th";
    let mut parts = PLAIN.split(' ');
    std::iter::from_fn(|| Some((parts.next()?, parts.next()?)))
        .find(|(from, _)| from.contains(c))
        .map(|(_, to)| to)
}

/// Lower-case words without markup; LaTeX accents and accented letters become the plain letter.
pub(crate) fn plain(s: &str) -> String {
    let s = re!(r#"\\[`'^"~=.]\s*\{?\s*\\?([A-Za-z])\s*\}?|\\[cvHuktbdr]\s*\{\s*\\?([A-Za-z])\s*\}"#)
        .replace_all(s, "$1$2");
    let s = re!(r"\\(ss|ae|oe|aa|AE|OE|AA|[oOlLij])\b\s*").replace_all(&s, |c: &regex::Captures| {
        let name = c[1].to_lowercase();
        if name == "aa" { "a".to_owned() } else { name }
    });
    let s = re!(r"\\[a-zA-Z]+\s*|[$\\]")
        .replace_all(&s, " ")
        .replace(['{', '}'], "")
        .to_lowercase();
    let mut folded = String::with_capacity(s.len());
    for c in s.chars() {
        match fold(c) {
            Some(letters) => folded.push_str(letters),
            None => folded.push(c),
        }
    }
    re!(r"[^a-z0-9]+")
        .replace_all(&folded, " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Share of the shorter title's words found in the other (shortened titles still match).
pub(crate) fn same_title(a: &str, b: &str) -> f64 {
    let (pa, pb) = (plain(a), plain(b));
    let x: std::collections::HashSet<&str> = pa.split(' ').filter(|w| !w.is_empty()).collect();
    let y: std::collections::HashSet<&str> = pb.split(' ').filter(|w| !w.is_empty()).collect();
    if x.is_empty() || y.is_empty() {
        return 0.0;
    }
    x.intersection(&y).count() as f64 / x.len().min(y.len()) as f64
}

pub(crate) fn surname(author: &str) -> String {
    let first = re!(r"\s+and\s+").split(author).next().unwrap_or("");
    let name = match first.split_once(',') {
        Some((last, _)) => last,
        None => first.split_whitespace().last().unwrap_or(""),
    };
    plain(name)
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(60)))
        .build()
        .into()
}

fn token() -> Result<String> {
    ADS_TOKEN.get().ok_or_else(|| ADS_TOKEN.missing())
}

pub(crate) fn search(q: &str, rows: usize) -> Result<Vec<Value>> {
    let res: Value = agent()
        .get(format!("{API}/search/query"))
        .query("q", q)
        .query("fl", FIELDS)
        .query("rows", rows.to_string())
        .header("Authorization", format!("Bearer {}", token()?))
        .call()
        .context("ADS search failed (check the token and the network)")?
        .body_mut()
        .read_json()?;
    Ok(res["response"]["docs"].as_array().cloned().unwrap_or_default())
}

fn s<'a>(d: &'a Value, field: &str) -> &'a str {
    match &d[field] {
        Value::Array(a) => a.first().and_then(Value::as_str).unwrap_or(""),
        v => v.as_str().unwrap_or(""),
    }
}

pub(crate) fn arxiv_id(e: &Entry) -> Option<String> {
    let re = re!(r"(?i)(?:arXiv:)?(\d{4}\.\d{4,5}|[a-z\-]+/\d{7})(?:v\d+)?$");
    ["eprint", "arxiv", "journal", "note"]
        .iter()
        .find_map(|f| re.captures(e.get(f).trim()).map(|c| c[1].to_owned()))
}

/// ADS records for a DOI, arXiv id, bibcode, ADS URL or free query.
pub fn find(identifier: &str) -> Result<Vec<Value>> {
    let mut s = identifier.trim().to_owned();
    if let Some(c) = re!(r"abs/([^/\s]+)").captures(&s) {
        s = c[1].replace("%26", "&");
    }
    let lower = s.to_lowercase();
    if lower.starts_with("10.") || lower.starts_with("doi:") {
        return search(&format!("doi:\"{}\"", s.trim_start_matches("doi:")), 1);
    }
    if let Some(c) = re!(r"(?i)^(?:arXiv:)?(\d{4}\.\d{4,5}|[a-z\-]+/\d{7})(?:v\d+)?$").captures(&s) {
        return search(&format!("identifier:\"arXiv:{}\"", &c[1]), 1);
    }
    if re!(r"^\d{4}[A-Za-z&.]{5}[\w.]{9}[A-Z.]$").is_match(&s) {
        return search(&format!("bibcode:\"{s}\""), 1);
    }
    search(&s, 5)
}

pub fn bibtex(bibcode: &str, key: Option<&str>) -> Result<String> {
    let res: Value = agent()
        .post(format!("{API}/export/bibtex"))
        .header("Authorization", format!("Bearer {}", token()?))
        .send_json(json!({ "bibcode": [bibcode] }))
        .context("ADS export failed")?
        .body_mut()
        .read_json()?;
    let text = res["export"].as_str().unwrap_or("").trim().to_owned();
    Ok(match key {
        Some(k) => re!(r"^(@\w+\{)[^,]+,")
            .replace(&text, format!("${{1}}{k},").as_str())
            .into_owned(),
        None => text,
    })
}

pub fn label(d: &Value) -> String {
    let authors: Vec<&str> = d["author"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .take(2)
        .collect();
    format!(
        "{}  {} {}  {}",
        s(d, "bibcode"),
        authors.join(", "),
        s(d, "year"),
        head(s(d, "title"), 80)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const BIB: &str = "@article{Smith2020, author={Smith, J. A.}, title={Dust trails of short-period comets}, journal={Icarus}, year={2020}}\n\
        @article{Jones2021, author={Jones, Mary and Lee, Ann}, title={Radar shapes of small asteroids}, journal={AJ}, year={2021}}\n\
        @article{Gone2099, author = \"Nobody, A.\", title = {Never written}, year = 2099}\n";

    #[test]
    fn parses_fields() {
        let e = parse_bib(BIB);
        assert_eq!(e.len(), 3);
        assert_eq!((e[1].key.as_str(), e[1].get("year")), ("Jones2021", "2021"));
        assert_eq!((e[2].get("author"), e[2].get("year")), ("Nobody, A.", "2099"));
        assert_eq!(surname(e[1].get("author")), "jones");
    }

    #[test]
    fn accents_and_braces_do_not_split_a_word() {
        assert_eq!(plain("Molli{\\`e}re"), "molliere");
        assert_eq!(surname("Hern{\\'a}ndez, J. and Other, A."), "hernandez");
        assert_eq!(
            plain("Ro\\.zek / Rożek / M{\\\"u}ller / Stra{\\ss}e / {\\O}rsted"),
            "rozek rozek muller strasse orsted"
        );
        assert_eq!(
            plain("{G}lobal {C}irculation \\emph{Model} of $\\tau$ Ceti"),
            "global circulation model of ceti"
        );
    }
}
