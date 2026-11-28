//! Pending-only editing and comment anchors. All writes use fresh versions and the shared journal.
use super::socket::{Snapshot, Socket};
use super::{Client, NativeSession, Receipt, author, existing, id, need, outcome, reserve, save};
use anyhow::{Result, anyhow, ensure};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

pub(super) fn path(value: &str) -> Result<()> {
    ensure!(
        !value.is_empty()
            && value.len() <= 1024
            && !value.contains(['\\', '\0'])
            && value
                .split('/')
                .all(|p| !p.is_empty() && p != "." && p != ".." && !p.chars().any(char::is_control)),
        "native path must be a normalized project-relative text document path"
    );
    Ok(())
}
pub(super) fn documents(project: &Value) -> Result<BTreeMap<String, String>> {
    fn walk(
        folder: &Value,
        prefix: &str,
        depth: usize,
        out: &mut BTreeMap<String, String>,
        ids: &mut BTreeSet<String>,
    ) -> Result<()> {
        ensure!(depth < 64 && out.len() <= 1024, "native project tree too large");
        for doc in folder["docs"]
            .as_array()
            .ok_or_else(|| anyhow!("invalid native document tree"))?
        {
            let name = doc["name"]
                .as_str()
                .ok_or_else(|| anyhow!("native document name missing"))?;
            ensure!(!name.contains('/'), "invalid native document name");
            let full = format!("{prefix}{name}");
            path(&full)?;
            let doc_id = doc["_id"]
                .as_str()
                .ok_or_else(|| anyhow!("native document ID missing"))?;
            id(doc_id)?;
            ensure!(
                out.insert(full, doc_id.into()).is_none() && ids.insert(doc_id.into()),
                "ambiguous native document identity"
            );
        }
        for sub in folder["folders"]
            .as_array()
            .ok_or_else(|| anyhow!("invalid native folder tree"))?
        {
            let name = sub["name"]
                .as_str()
                .ok_or_else(|| anyhow!("native folder name missing"))?;
            path(name)?;
            ensure!(!name.contains('/'), "invalid native folder name");
            walk(sub, &format!("{prefix}{name}/"), depth + 1, out, ids)?;
        }
        Ok(())
    }
    let roots = project["rootFolder"]
        .as_array()
        .ok_or_else(|| anyhow!("native project root missing"))?;
    ensure!(roots.len() == 1, "ambiguous native project root");
    let mut out = BTreeMap::new();
    walk(&roots[0], "", 0, &mut out, &mut BTreeSet::new())?;
    ensure!(out.len() <= 1024, "native project tree too large");
    Ok(out)
}
pub(super) fn ranges(client: &mut Client) -> Result<Vec<Value>> {
    let raw = client.get(&format!("/project/{}/ranges", client.project), "application/json")?;
    let value: Value = serde_json::from_str(&raw).map_err(|_| anyhow!("invalid native ranges response"))?;
    let docs = value
        .as_array()
        .ok_or_else(|| anyhow!("complete native ranges list required"))?;
    let mut ids = BTreeSet::new();
    for doc in docs {
        let doc_id = doc["id"]
            .as_str()
            .ok_or_else(|| anyhow!("native range document missing"))?;
        id(doc_id)?;
        ensure!(ids.insert(doc_id), "duplicate native range document");
        if let Some(changes) = doc["ranges"].get("changes") {
            let mut seen = BTreeSet::new();
            for change in changes.as_array().ok_or_else(|| anyhow!("invalid pending changes"))? {
                let change_id = change["id"]
                    .as_str()
                    .ok_or_else(|| anyhow!("pending change ID missing"))?;
                id(change_id)?;
                ensure!(seen.insert(change_id), "duplicate pending change ID");
                let op = &change["op"];
                ensure!(
                    op["p"].as_u64().is_some_and(|p| p <= 9_007_199_254_740_991)
                        && (op["i"].is_string() != op["d"].is_string())
                        && op
                            .get("i")
                            .or_else(|| op.get("d"))
                            .and_then(Value::as_str)
                            .is_some_and(|s| !s.is_empty()),
                    "invalid pending text change"
                );
            }
        }
    }
    Ok(docs.clone())
}
pub(super) fn changes(client: &mut Client, doc: &str) -> Result<Vec<Value>> {
    Ok(ranges(client)?
        .into_iter()
        .find(|row| row["id"] == doc)
        .and_then(|row| row["ranges"]["changes"].as_array().cloned())
        .unwrap_or_default())
}
/// Byte offsets stay inside Rust strings; only OT positions are UTF-16 units.
fn locate(text: &str, quote: &str, occurrence: Option<u64>) -> Result<usize> {
    ensure!(
        !quote.is_empty() && quote.len() <= 32768,
        "matched text must contain 1–32768 bytes"
    );
    let mut matches = text
        .char_indices()
        .map(|(i, _)| i)
        .filter(|i| text[*i..].starts_with(quote));
    if let Some(n) = occurrence {
        ensure!(
            (1..=1_000_000).contains(&n),
            "occurrence must be a positive bounded index"
        );
        matches
            .nth((n - 1) as usize)
            .ok_or_else(|| anyhow!("requested text occurrence not found"))
    } else {
        let first = matches
            .next()
            .ok_or_else(|| anyhow!("matched text not found in current document"))?;
        ensure!(
            matches.next().is_none(),
            "matched text is ambiguous; supply occurrence or a longer quote"
        );
        Ok(first)
    }
}
struct Replacement {
    ops: Vec<Value>,
    position: usize,
    deleted: String,
    inserted: String,
}
/// The document after replacing one located occurrence of `old`.
fn replacement(before: &str, old: &str, new: &str, occurrence: Option<u64>) -> Result<String> {
    ensure!(new.len() <= 32768, "replacement exceeds 32768 bytes");
    ensure!(old != new, "replacement makes no change");
    let offset = locate(before, old, occurrence)?;
    Ok(format!("{}{}{}", &before[..offset], new, &before[offset + old.len()..]))
}
/// Whether the UTF-16 span `start..end` touches a pending change.
fn touches(pending: &[Value], start: usize, end: usize) -> bool {
    pending.iter().any(|range| {
        let op = &range["op"];
        let p = op["p"].as_u64().unwrap() as usize;
        let range_end = p + op["i"].as_str().map(|s| s.encode_utf16().count()).unwrap_or(0);
        !(end < p || start > range_end)
    })
}
fn no_overlap(before: &[Value], edit: &Replacement) -> Result<()> {
    ensure!(
        !touches(
            before,
            edit.position,
            edit.position + edit.deleted.encode_utf16().count()
        ),
        "edit touches an existing pending change; choose unchanged surrounding text"
    );
    Ok(())
}
fn baseline(socket: &mut Socket, doc: &str, expected: u64) -> Result<Snapshot> {
    let snap = socket.join(doc)?;
    ensure!(
        snap.version == expected,
        "native document version changed; read the file again"
    );
    ensure!(!socket.concurrent, "concurrent native change detected");
    Ok(snap)
}
fn unchanged(socket: &mut Socket, doc: &str, before: &Snapshot) -> Result<()> {
    let fresh = socket.refresh(doc)?;
    ensure!(
        fresh.version == before.version && fresh.text == before.text && !socket.concurrent,
        "native baseline changed; no further mutation attempted"
    );
    Ok(())
}
/// The review inventory always keeps full text internally; output limits never select writes.
pub(super) fn inventory(client: &mut Client, project: &Value) -> Result<Vec<Value>> {
    let docs = documents(project)?;
    let by_id: BTreeMap<_, _> = docs.iter().map(|(p, d)| (d.as_str(), p.as_str())).collect();
    let mut users = BTreeMap::new();
    for user in std::iter::once(&project["owner"]).chain(project["members"].as_array().into_iter().flatten()) {
        if let Some(id) = user["_id"].as_str() {
            users.insert(id, user);
        }
    }
    let mut rows = Vec::new();
    let mut ids = BTreeSet::new();
    for doc in ranges(client)? {
        let doc_id = doc["id"].as_str().unwrap();
        let path = by_id
            .get(doc_id)
            .ok_or_else(|| anyhow!("pending changes refer to a missing document"))?;
        for change in doc["ranges"]["changes"].as_array().into_iter().flatten() {
            ensure!(
                ids.insert(change["id"].as_str().unwrap().to_owned()),
                "ambiguous pending change identity"
            );
            let user_id = author(&change["metadata"]);
            let user = user_id.and_then(|id| users.get(id)).copied().unwrap_or(&Value::Null);
            let author_name = [user["first_name"].as_str(), user["last_name"].as_str()]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" ");
            let insert = change["op"]["i"].is_string();
            rows.push(
                json!({"change_id":change["id"],"doc_id":doc_id,"path":path,"doc_path":path,
                "op":change["op"],"metadata":change["metadata"],"pending":true,
                "kind":if insert {"insert"} else {"delete"},"position":change["op"]["p"],
                "text":change["op"][if insert {"i"} else {"d"}],"user_id":user_id,
                "author_name":author_name,"author_email":user["email"],"timestamp":change["metadata"]["ts"]}),
            );
        }
    }
    Ok(rows)
}
pub(super) fn matches_filter(row: &Value, args: &Map<String, Value>) -> Result<bool> {
    for key in [
        "path",
        "path_contains",
        "author_email",
        "author_id_endswith",
        "text_contains",
    ] {
        if let Some(value) = args.get(key) {
            ensure!(
                value.as_str().is_some_and(|s| !s.is_empty() && s.len() <= 32768),
                "invalid native change filter {key}"
            );
        }
    }
    let kind = args.get("kind").map(|v| v.as_str().unwrap_or("")).unwrap_or("any");
    ensure!(matches!(kind, "any" | "insert" | "delete"), "invalid change kind");
    Ok(args.get("path").is_none_or(|p| row["path"] == *p)
        && args.get("path_contains").is_none_or(|p| {
            row["path"]
                .as_str()
                .unwrap_or("")
                .to_lowercase()
                .contains(&p.as_str().unwrap().to_lowercase())
        })
        && args.get("author_email").is_none_or(|p| {
            row["author_email"]
                .as_str()
                .is_some_and(|email| email.eq_ignore_ascii_case(p.as_str().unwrap()))
        })
        && args
            .get("author_id_endswith")
            .is_none_or(|p| row["user_id"].as_str().unwrap_or("").ends_with(p.as_str().unwrap()))
        && (kind == "any" || row["kind"] == kind)
        && args.get("text_contains").is_none_or(|p| {
            row["text"]
                .as_str()
                .unwrap_or("")
                .to_lowercase()
                .contains(&p.as_str().unwrap().to_lowercase())
        }))
}
pub(super) fn filter_properties() -> Value {
    json!({"path":{"type":"string"},"path_contains":{"type":"string","minLength":1},"author_email":{"type":"string","minLength":1},
        "author_id_endswith":{"type":"string","minLength":1},"kind":{"type":"string","enum":["any","insert","delete"]},"text_contains":{"type":"string","minLength":1}})
}
pub(super) fn definitions() -> Vec<Value> {
    let mut filter = filter_properties().as_object().unwrap().clone();
    filter.extend(json!({"project_id":{"type":"string"},"limit":{"type":"integer","minimum":1,"maximum":2000},"full_text":{"type":"boolean"}}).as_object().unwrap().clone());
    let edit = json!({"project_id":{"type":"string"},"path":{"type":"string","description":"Defaults to the project root document."},
        "new_content":{"type":"string","description":"Desired complete file content; exclusive with old_string/new_string."},
        "content":{"type":"string","description":"Alias for new_content."},
        "old_string":{"type":"string","minLength":1},"new_string":{"type":"string"},
        "occurrence":{"type":"integer","minimum":1},"replace_all":{"type":"boolean"},
        "expected_version":{"type":"integer","minimum":0},"operation_id":{"type":"string","format":"uuid"},
        "track":{"type":"string","enum":["on","off","auto"],"default":"on"},"strict_version":{"type":"boolean","const":true},"granularity":super::granularity_schema()});
    [
        ("native_list_tracked_changes", "Read pending changes with author, document, kind and text filters. A supplied limit reports truncation explicitly.", Value::Object(filter), vec!["project_id"], true),
        ("native_edit_file", "Edit live text with a minimal versioned diff or exact replacement. Explicit tracking and pending-change preservation are verified; direct editing requires its own capability.", edit.clone(), vec!["project_id","expected_version","operation_id"], false),
        ("native_find_and_replace", "Replace an exact occurrence or all nonoverlapping matches in a live document at its exact version, with explicit tracking mode.", edit, vec!["project_id","old_string","new_string","expected_version","operation_id"], false),
    ].into_iter().map(|(name,description,properties,required,read)| json!({"name":name,"description":description,
        "inputSchema":{"type":"object","properties":properties,"required":required,"additionalProperties":false},
        "annotations":{"readOnlyHint":read,"destructiveHint":false,"idempotentHint":true}})).collect()
}
/// Words (letters, digits, `_`), control words such as `\citep`, whitespace
/// runs and single other characters; together they spell the text exactly.
fn tokens(text: &str) -> Vec<&str> {
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        let len = if c.is_whitespace() {
            rest.find(|c: char| !c.is_whitespace()).unwrap_or(rest.len())
        } else if word(c) {
            rest.find(|c: char| !word(c)).unwrap_or(rest.len())
        } else if c == '\\' && rest[1..].starts_with(|c: char| c.is_ascii_alphabetic()) {
            1 + rest[1..]
                .find(|c: char| !c.is_ascii_alphabetic())
                .unwrap_or(rest.len() - 1)
        } else {
            c.len_utf8()
        };
        let (token, tail) = rest.split_at(len);
        out.push(token);
        rest = tail;
    }
    out
}
/// How tracked changes are marked: `word` changes whole words, `sentence` and
/// `paragraph` replace each changed sentence or paragraph whole, and `auto`
/// marks words but turns a sentence whose deleted plus inserted words outnumber
/// its words into one change. Changes split only by spaces or punctuation within
/// a sentence always join. Unchanged text next to a pending change is never
/// absorbed, so those suggestions survive.
fn components(before: &str, after: &str, pending: &[Value], granularity: &str) -> Result<Vec<Replacement>> {
    ensure!(before != after, "edit makes no change");
    let prefix: usize = before
        .chars()
        .zip(after.chars())
        .take_while(|(a, b)| a == b)
        .map(|(c, _)| c.len_utf8())
        .sum();
    let suffix: usize = before[prefix..]
        .chars()
        .rev()
        .zip(after[prefix..].chars().rev())
        .take_while(|(a, b)| a == b)
        .map(|(c, _)| c.len_utf8())
        .sum();
    // Diff whole paragraphs, so sentences and paragraphs keep their unchanged words.
    let start = before[..prefix].rfind("\n\n").map_or(0, |i| i + 2);
    let tail = before[before.len() - suffix..].find("\n\n").unwrap_or(suffix);
    let old = tokens(&before[start..before.len() - suffix + tail]);
    let new = tokens(&after[start..after.len() - suffix + tail]);
    let mut at = vec![before[..start].encode_utf16().count()];
    for t in &old {
        at.push(at[at.len() - 1] + t.encode_utf16().count());
    }
    let word = |t: &&str| t.starts_with(char::is_alphanumeric);
    let count = |ts: &[&str]| ts.iter().filter(|t| word(t)).count();
    let blank = |ts: &[&str]| ts.iter().all(|t| t.trim().is_empty());
    // A level: the unit of every old token (one more for the end), and per unit
    // its word count and its span without trailing space.
    let level = |end: &dyn Fn(usize, &str) -> bool| {
        let mut unit = vec![0];
        for (i, t) in old.iter().enumerate() {
            unit.push(unit[i] + (t.trim().is_empty() && end(i, t)) as usize);
        }
        let mut words = vec![0; unit[old.len()] + 1];
        let mut span = vec![(usize::MAX, 0); unit[old.len()] + 1];
        for (i, t) in old.iter().enumerate() {
            let u = unit[i];
            words[u] += word(t) as usize;
            span[u].0 = span[u].0.min(i);
            if !t.trim().is_empty() {
                span[u].1 = i + 1;
            }
        }
        (unit, words, span)
    };
    // A sentence ends at a blank line, or at . ? ! before a capital or a command,
    // so "et al. (2020)" and "e.g. the" do not end one.
    let sentence = level(&|i, t| {
        t.contains("\n\n")
            || (i > 0
                && matches!(old[i - 1], "." | "?" | "!")
                && old
                    .get(i + 1)
                    .is_none_or(|n| n.starts_with(|c: char| c.is_uppercase() || c == '\\')))
    });
    let paragraph = level(&|_, t| t.contains("\n\n"));
    let kept = |a: usize, b: usize| a >= b || !touches(pending, at[a], at[b]);
    // [old start, old end, new start, new end] in tokens.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
    let mut hunks: Vec<[usize; 4]> = Vec::new();
    for op in similar::capture_diff_slices_deadline(similar::Algorithm::Histogram, &old, &new, Some(deadline)) {
        let (tag, o, n) = op.as_tag_tuple();
        if tag == similar::DiffTag::Equal {
            continue;
        }
        match hunks.last_mut() {
            Some(h)
                if (h[1], h[3]) == (o.start, n.start)
                    || (old[h[1]..o.start].iter().all(|t| !word(t))
                        && sentence.0[h[1]] == sentence.0[o.start]
                        && kept(h[1], o.start)) =>
            {
                [h[1], h[3]] = [o.end, n.end]
            }
            _ => hunks.push([o.start, o.end, n.start, n.end]),
        }
    }
    let levels = match granularity {
        "word" => vec![],
        "sentence" => vec![(&sentence, true)],
        "paragraph" => vec![(&paragraph, true)],
        _ => vec![(&sentence, false)],
    };
    for ((unit, words, span), whole) in levels {
        // A pure insertion at the edge of a unit, such as a new sentence, stays
        // an insertion and leaves its neighbours unmarked.
        let edge = |h: &[usize; 4]| {
            let u = unit[h[0]];
            blank(&old[h[0]..h[1]]) && (h[0] <= span[u].0 || h[0] >= span[u].1)
        };
        let mut out: Vec<[usize; 4]> = Vec::new();
        for group in hunks.chunk_by(|a, b| unit[a[0]] == unit[b[0]] && !edge(a) && !edge(b)) {
            let (first, last) = (group[0], group[group.len() - 1]);
            let u = unit[first[0]];
            let changed: usize = group
                .iter()
                .map(|h| count(&old[h[0]..h[1]]) + count(&new[h[2]..h[3]]))
                .sum();
            let (a, b) = if whole {
                let floor = out.last().map_or(0, |h| h[1]);
                (first[0].min(span[u].0.max(floor)), last[1].max(span[u].1))
            } else {
                (first[0], last[1])
            };
            let mut gaps = vec![(a, first[0]), (last[1], b)];
            gaps.extend(group.windows(2).map(|w| (w[0][1], w[1][0])));
            let clear = gaps.into_iter().all(|(x, y)| kept(x, y));
            // Moved line breaks alone never turn a unit into one change.
            let real = group
                .iter()
                .any(|h| !blank(&old[h[0]..h[1]]) || !blank(&new[h[2]..h[3]]));
            if real && !edge(&first) && (whole || changed > words[u]) && clear {
                out.push([a, b, first[2] - (first[0] - a), last[3] + (b - last[1])]);
            } else {
                out.extend_from_slice(group);
            }
        }
        hunks = out;
    }
    let out = hunks;
    ensure!(
        out.len() <= 4096,
        "too many disjoint edits; submit a smaller versioned edit"
    );
    Ok(out
        .into_iter()
        .map(|[a, b, c, d]| {
            let (deleted, inserted) = (old[a..b].concat(), new[c..d].concat());
            // Spaces and line breaks both sides share at the ends stay unmarked.
            let shared = |x: &mut dyn Iterator<Item = char>, y: &mut dyn Iterator<Item = char>| -> usize {
                x.zip(y)
                    .take_while(|(p, q)| p == q && p.is_whitespace())
                    .map(|(p, _)| p.len_utf8())
                    .sum()
            };
            let lead = shared(&mut deleted.chars(), &mut inserted.chars());
            let trail = shared(&mut deleted[lead..].chars().rev(), &mut inserted[lead..].chars().rev());
            let position = at[a] + deleted[..lead].encode_utf16().count();
            let deleted = deleted[lead..deleted.len() - trail].to_owned();
            let inserted = inserted[lead..inserted.len() - trail].to_owned();
            let mut ops = Vec::new();
            if !deleted.is_empty() {
                ops.push(json!({"p":position,"d":deleted}));
            }
            if !inserted.is_empty() {
                ops.push(json!({"p":position,"i":inserted}));
            }
            Replacement {
                ops,
                position,
                deleted,
                inserted,
            }
        })
        .collect())
}
/// Plans the tracked pieces of an edit and refuses credentials or contact
/// with pending changes before anything is sent.
fn pieces(
    client: &Client,
    before: &str,
    after: &str,
    pending: &[Value],
    granularity: &str,
) -> Result<Vec<Replacement>> {
    let pieces = components(before, after, pending, granularity)?;
    for piece in &pieces {
        ensure!(
            client.redact(&piece.deleted) == piece.deleted && client.redact(&piece.inserted) == piece.inserted,
            "edit must not contain credentials"
        );
        no_overlap(pending, piece)?;
    }
    Ok(pieces)
}
fn granularity(args: &Map<String, Value>) -> Result<&str> {
    let value = args.get("granularity").map_or(Some("auto"), Value::as_str);
    value
        .filter(|g| matches!(*g, "auto" | "word" | "sentence" | "paragraph"))
        .ok_or_else(|| anyhow!("granularity must be auto, word, sentence or paragraph"))
}
/// Ops for one submission: later pieces first, so earlier positions hold.
fn ops(pieces: &[Replacement]) -> Value {
    json!(
        pieces
            .iter()
            .rev()
            .flat_map(|piece| piece.ops.clone())
            .collect::<Vec<_>>()
    )
}
fn batch_preserved(before: &[Value], after: &[Value], edits: &[Replacement]) -> bool {
    before.iter().all(|old| {
        after.iter().find(|new| new["id"] == old["id"]).is_some_and(|new| {
            let p = old["op"]["p"].as_u64().unwrap() as i64;
            let shift: i64 = edits
                .iter()
                .filter(|edit| p >= (edit.position + edit.deleted.encode_utf16().count()) as i64)
                .map(|edit| edit.inserted.encode_utf16().count() as i64 - edit.deleted.encode_utf16().count() as i64)
                .sum();
            new["op"]["p"].as_i64() == Some(p + shift)
                && new["op"]["i"] == old["op"]["i"]
                && new["op"]["d"] == old["op"]["d"]
                && new["metadata"] == old["metadata"]
        })
    })
}
fn batch_tracked(
    after: &[Value],
    before: &[Value],
    edits: &[Replacement],
    seed: &str,
    account: &str,
) -> Option<Vec<String>> {
    if !batch_preserved(before, after, edits) {
        return None;
    }
    let old: BTreeSet<_> = before.iter().map(|v| v["id"].as_str().unwrap()).collect();
    let added: Vec<_> = after
        .iter()
        .filter(|v| !old.contains(v["id"].as_str().unwrap()))
        .collect();
    let mut expected = Vec::new();
    let mut shift = 0i64;
    for edit in edits {
        let start = (edit.position as i64 + shift) as u64;
        let end = start + edit.inserted.encode_utf16().count() as u64;
        for op in &edit.ops {
            expected.push((
                op.get("i").is_some(),
                op.get("i").or_else(|| op.get("d")).unwrap().as_str().unwrap(),
                start,
                end,
            ));
        }
        shift += edit.inserted.encode_utf16().count() as i64 - edit.deleted.encode_utf16().count() as i64;
    }
    if added.len() != expected.len() {
        return None;
    }
    let mut ids = Vec::new();
    for row in added {
        let op = &row["op"];
        let id = row["id"].as_str().unwrap();
        let p = op["p"].as_u64().unwrap();
        let inserted = op.get("i").is_some();
        let text = op.get("i").or_else(|| op.get("d")).unwrap().as_str().unwrap();
        if !id.starts_with(seed) || author(&row["metadata"]) != Some(account) {
            return None;
        }
        let found = expected
            .iter()
            .position(|(kind, value, start, end)| inserted == *kind && text == *value && p >= *start && p <= *end)?;
        expected.remove(found);
        ids.push(id.to_owned());
    }
    expected.is_empty().then_some(ids)
}
fn full_edit(client: &mut Client, session: &NativeSession, name: &str, args: &Map<String, Value>) -> Result<Value> {
    let mut socket = client.socket()?;
    ensure!(
        matches!(socket.permissions.as_str(), "readAndWrite" | "owner"),
        "native project is not writable"
    );
    let docs = documents(&socket.project)?;
    let selected = args
        .get("path")
        .map(|v| v.as_str().ok_or_else(|| anyhow!("path must be text")))
        .transpose()?;
    let (path, doc) = if let Some(path) = selected {
        self::path(path)?;
        docs.get_key_value(path)
            .ok_or_else(|| anyhow!("native text document path not found"))?
    } else {
        let root = socket.project["rootDoc_id"]
            .as_str()
            .or_else(|| socket.project["rootDocId"].as_str())
            .ok_or_else(|| anyhow!("project root document missing; supply path"))?;
        docs.iter()
            .find(|(_, id)| id.as_str() == root)
            .ok_or_else(|| anyhow!("project root document is not text"))?
    };
    let expected = args
        .get("expected_version")
        .and_then(Value::as_u64)
        .filter(|v| *v < 9_007_199_254_740_991)
        .ok_or_else(|| anyhow!("exact expected_version is required"))?;
    ensure!(
        args.get("strict_version").is_none_or(|v| v == true),
        "strict_version must remain true"
    );
    ensure!(
        args.get("replace_all").is_none_or(Value::is_boolean),
        "replace_all must be boolean"
    );
    let track = args.get("track").map(|v| v.as_str().unwrap_or("")).unwrap_or("on");
    ensure!(matches!(track, "on" | "off" | "auto"), "track must be on, off or auto");
    let forced = super::manage::tracking_on(&socket.project, &client.account)?;
    let tracked_mode = track == "on" || forced;
    if tracked_mode {
        ensure!(
            socket.project["features"]["trackChanges"] == true,
            "native Track Changes unavailable"
        );
    }
    let before = baseline(&mut socket, doc, expected)?;
    ensure!(
        !args.contains_key("content") || !args.contains_key("new_content"),
        "use new_content or content, never both"
    );
    let text = if let Some(content) = args.get("new_content").or_else(|| args.get("content")) {
        ensure!(
            name == "native_edit_file"
                && !args.contains_key("old_string")
                && !args.contains_key("new_string")
                && !args.contains_key("occurrence")
                && !args.contains_key("replace_all"),
            "content cannot be combined with replacement selectors"
        );
        let content = content
            .as_str()
            .filter(|s| s.len() <= super::LIMIT as usize)
            .ok_or_else(|| anyhow!("content must be bounded text"))?;
        content.to_owned()
    } else {
        let old = need(args, "old_string")?;
        ensure!(old.len() <= 32768, "old_string too large");
        let new = args
            .get("new_string")
            .and_then(Value::as_str)
            .filter(|s| s.len() <= 32768)
            .ok_or_else(|| anyhow!("new_string must be bounded text"))?;
        let occurrence = args
            .get("occurrence")
            .map(|v| v.as_u64().ok_or_else(|| anyhow!("occurrence must be integer")))
            .transpose()?;
        if args.get("replace_all") == Some(&Value::Bool(true)) {
            ensure!(occurrence.is_none(), "replace_all cannot be combined with occurrence");
            ensure!(before.text.contains(old), "matched text not found");
            let matches = before.text.match_indices(old).count();
            let projected = before.text.len().checked_sub(old.len() * matches).and_then(|size| {
                new.len()
                    .checked_mul(matches)
                    .and_then(|growth| size.checked_add(growth))
            });
            ensure!(
                projected.is_some_and(|size| size <= super::LIMIT as usize),
                "replacement result exceeds native size limit"
            );
            let after = before.text.replace(old, new);
            ensure!(after.len() <= super::LIMIT as usize, "result too large");
            after
        } else {
            replacement(&before.text, old, new, occurrence)?
        }
    };
    let original = changes(client, doc)?;
    let pieces = pieces(client, &before.text, &text, &original, granularity(args)?)?;
    unchanged(&mut socket, doc, &before)?;
    let seed = format!("{:x}", Sha256::digest(need(args, "operation_id")?.as_bytes()));
    let seed = &seed[..18];
    super::once(
        client,
        session,
        name,
        args,
        json!({"operation":name,"doc_id":doc,"path":path,"version_before":before.version,
        "before_sha256":format!("{:x}",Sha256::digest(before.text.as_bytes())),"after_sha256":format!("{:x}",Sha256::digest(text.as_bytes())),"tracked":tracked_mode,"requested_track":track,"track_mode":track,"track_overridden":track=="off" && forced}),
        |client, receipt| {
            unchanged(&mut socket, doc, &before)?;
            ensure!(
                changes(client, doc)? == original,
                "pending changes changed; no edit submitted"
            );
            socket.apply(doc, ops(&pieces), before.version, tracked_mode.then_some(seed))?;
            let after = socket.refresh(doc)?;
            let pending = changes(client, doc)?;
            let final_read = socket.refresh(doc)?;
            let ids = if tracked_mode {
                batch_tracked(&pending, &original, &pieces, seed, &client.account)
            } else {
                Some(Vec::new())
            };
            let original_ids: BTreeSet<_> = original.iter().map(|v| v["id"].as_str().unwrap()).collect();
            let no_new = pending.iter().all(|v| original_ids.contains(v["id"].as_str().unwrap()));
            receipt.verified = after.version == before.version + 1
                && after.text == text
                && final_read.version == after.version
                && final_read.text == text
                && !socket.concurrent
                && batch_preserved(&original, &pending, &pieces)
                && ids.is_some()
                && (tracked_mode || no_new);
            receipt.details["change_ids"] = json!(ids.unwrap_or_default());
            receipt.details["version_after"] = json!(after.version);
            receipt.details["originals_preserved"] = json!(batch_preserved(&original, &pending, &pieces));
            Ok(json!({}))
        },
    )
}

pub(super) fn call(
    client: &mut Client,
    session: &NativeSession,
    name: &str,
    args: &Map<String, Value>,
) -> Result<Value> {
    if matches!(name, "native_edit_file" | "native_find_and_replace") {
        return full_edit(client, session, name, args);
    }
    let writing = matches!(name, "native_suggest_edit" | "native_add_comment");
    let operation = args.get("operation_id").and_then(Value::as_str).unwrap_or("");
    let binding = format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&json!([
            name,
            client.origin,
            client.account,
            client.project,
            args
        ]))?)
    );
    if writing && let Some(receipt) = existing(&session.receipts, operation, &binding, &client.project)? {
        return Ok(outcome(&receipt, true));
    }
    let mut socket = client.socket()?;
    let docs = documents(&socket.project)?;
    if name == "native_list_tracked_changes" {
        if let Some(path) = args.get("path") {
            ensure!(
                path.as_str().is_some_and(|p| docs.contains_key(p)),
                "native text document path not found"
            );
        }
        ensure!(
            args.get("full_text").is_none_or(Value::is_boolean),
            "full_text must be boolean"
        );
        let limit = args
            .get("limit")
            .map(|v| {
                v.as_u64()
                    .filter(|v| (1..=2000).contains(v))
                    .ok_or_else(|| anyhow!("limit must be 1–2000"))
            })
            .transpose()?;
        let mut rows = Vec::new();
        for row in inventory(client, &socket.project)? {
            if matches_filter(&row, args)? {
                rows.push(row);
            }
        }
        let total = rows.len();
        if let Some(limit) = limit {
            rows.truncate(limit as usize);
        }
        let truncated = rows.len() < total;
        let mut text_truncated = false;
        if args.get("full_text") == Some(&Value::Bool(false)) {
            for row in &mut rows {
                let text = row["text"].as_str().unwrap();
                if text.chars().count() > 200 {
                    let shortened = text.chars().take(200).collect::<String>();
                    row["text"] = json!(shortened);
                    row["text_truncated"] = json!(true);
                    row.as_object_mut().unwrap().remove("op");
                    text_truncated = true;
                }
            }
        }
        return Ok(
            json!({"project_id":client.project,"changes":rows,"count":rows.len(),"total":total,"complete":!truncated,"truncated":truncated,"text_truncated":text_truncated}),
        );
    }
    let path = need(args, "path")?;
    let doc = docs
        .get(path)
        .ok_or_else(|| anyhow!("native text document path not found"))?;
    if name == "native_read_file" {
        let snap = socket.join(doc)?;
        return Ok(
            json!({"project_id":client.project,"path":path,"doc_id":doc,"text":snap.text,"version":snap.version,"complete":true}),
        );
    }
    ensure!(
        matches!(socket.permissions.as_str(), "readAndWrite" | "owner"),
        "native project is not writable"
    );
    let expected = args["expected_version"].as_u64().unwrap();
    let before = baseline(&mut socket, doc, expected)?;
    let occurrence = args.get("occurrence").and_then(Value::as_u64);
    if name == "native_suggest_edit" {
        ensure!(
            socket.project["features"]["trackChanges"] == true,
            "native Track Changes unavailable for this project; no edit attempted"
        );
        let text = replacement(
            &before.text,
            need(args, "old_string")?,
            args["new_string"].as_str().unwrap(),
            occurrence,
        )?;
        let original = changes(client, doc)?;
        let pieces = pieces(client, &before.text, &text, &original, granularity(args)?)?;
        unchanged(&mut socket, doc, &before)?;
        let seed = &binding[..18];
        let details = json!({"operation":name,"doc_id":doc,"path":path,"version_before":before.version,"tracked":false,"change_ids":[],"seed":seed});
        let (file, mut receipt, fresh) =
            reserve(&session.receipts, operation, &binding, &client.project, None, details)?;
        if !fresh {
            return Ok(outcome(&receipt, true));
        }
        let attempt = (|| -> Result<()> {
            socket.apply(doc, ops(&pieces), before.version, Some(seed))?;
            let after = socket.refresh(doc)?;
            receipt.details["version_after"] = json!(after.version);
            let pending = changes(client, doc)?;
            let final_read = socket.refresh(doc)?;
            let ids = batch_tracked(&pending, &original, &pieces, seed, &client.account);
            let verified = after.version == before.version + 1
                && final_read.version == after.version
                && after.text == text
                && final_read.text == text
                && !socket.concurrent
                && ids.is_some();
            receipt.details["tracked"] = json!(ids.is_some());
            receipt.details["originals_preserved"] = json!(batch_preserved(&original, &pending, &pieces));
            receipt.details["change_ids"] = json!(ids.unwrap_or_default());
            receipt.details["pending_count"] = json!(pending.len());
            receipt.verified = verified;
            receipt.state = if verified { "confirmed" } else { "uncertain" }.into();
            Ok(())
        })();
        if attempt.is_err() {
            receipt.details["readback_incomplete"] = json!(true);
        }
        return Ok(finish(&file, &receipt));
    }
    let quote = need(args, "quoted_text")?;
    let content = need(args, "content")?;
    ensure!(
        client.redact(content) == content && client.redact(quote) == quote,
        "comment must not contain credentials"
    );
    let position = before.text[..locate(&before.text, quote, occurrence)?]
        .encode_utf16()
        .count();
    let thread = format!("{}000001", &binding[..18]);
    ensure!(
        client.threads()?.get(&thread).is_none(),
        "generated thread already exists; no comment attempted"
    );
    unchanged(&mut socket, doc, &before)?;
    let details = json!({"operation":name,"doc_id":doc,"path":path,"version_before":before.version,"anchored":false,"stage":"prepared"});
    let (file, mut receipt, fresh) = reserve(
        &session.receipts,
        operation,
        &binding,
        &client.project,
        Some(&thread),
        details,
    )?;
    if !fresh {
        return Ok(outcome(&receipt, true));
    }
    let attempt = (|| -> Result<()> {
        receipt.details["stage"] = json!("message_attempted");
        save(&file, &receipt)?;
        let returned = client.message(&thread, content)?;
        receipt.message_id = returned.clone();
        receipt.details["stage"] = json!("message_posted");
        save(&file, &receipt)?;
        let verified = client.posted_message_id(&thread, content, returned.as_deref(), &BTreeSet::new())?;
        ensure!(verified.is_some(), "native message unverified; no anchor attempted");
        receipt.message_id = verified;
        receipt.details["stage"] = json!("message_verified");
        save(&file, &receipt)?;
        unchanged(&mut socket, doc, &before)?;
        receipt.details["stage"] = json!("anchor_attempted");
        save(&file, &receipt)?;
        socket.apply(doc, json!([{"p":position,"c":quote,"t":thread}]), before.version, None)?;
        let after = socket.refresh(doc)?;
        receipt.details["version_after"] = json!(after.version);
        let messages = client.threads()?;
        let message_verified = receipt.message_id.as_ref().is_some_and(|id| {
            messages[&thread]["messages"].as_array().is_some_and(|rows| {
                rows.iter()
                    .any(|m| m["id"] == *id && m["content"] == content && author(m) == Some(client.account.as_str()))
            })
        });
        let anchored = ranges(client)?
            .iter()
            .filter(|row| row["id"] == *doc)
            .filter_map(|row| row["ranges"]["comments"].as_array())
            .flatten()
            .any(|range| {
                range["op"]["t"] == thread
                    && range["op"]["p"].as_u64() == Some(position as u64)
                    && range["op"]["c"] == quote
            });
        let final_read = socket.refresh(doc)?;
        receipt.details["anchored"] = json!(anchored);
        receipt.verified = message_verified
            && anchored
            && after.version == before.version + 1
            && final_read.version == after.version
            && after.text == before.text
            && final_read.text == before.text
            && !socket.concurrent;
        receipt.state = if receipt.verified { "confirmed" } else { "uncertain" }.into();
        receipt.details["stage"] = json!(if receipt.verified {
            "confirmed"
        } else {
            "verification_incomplete"
        });
        Ok(())
    })();
    if attempt.is_err() {
        receipt.details["readback_incomplete"] = json!(true);
    }
    Ok(finish(&file, &receipt))
}
fn finish(path: &std::path::Path, receipt: &Receipt) -> Value {
    outcome(receipt, save(path, receipt).is_ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn apply(before: &str, pieces: &[Replacement]) -> String {
        let mut units: Vec<u16> = before.encode_utf16().collect();
        for piece in pieces.iter().rev() {
            let end = piece.position + piece.deleted.encode_utf16().count();
            assert_eq!(String::from_utf16(&units[piece.position..end]).unwrap(), piece.deleted);
            units.splice(piece.position..end, piece.inserted.encode_utf16());
        }
        String::from_utf16(&units).unwrap()
    }
    fn marked(before: &str, after: &str, pending: &[Value], granularity: &str) -> Vec<(String, String)> {
        let pieces = components(before, after, pending, granularity).unwrap();
        assert_eq!(apply(before, &pieces), after);
        pieces.into_iter().map(|p| (p.deleted, p.inserted)).collect()
    }
    fn changed(before: &str, after: &str, pending: &[Value]) -> Vec<(String, String)> {
        marked(before, after, pending, "auto")
    }
    fn pair(deleted: &str, inserted: &str) -> (String, String) {
        (deleted.into(), inserted.into())
    }
    #[test]
    fn tracked_edits_change_whole_words_and_rewritten_sentences() {
        let text = r"See \citep{li_2020}, H$_2$O.";
        assert_eq!(tokens(text).concat(), text);
        assert!(tokens(text).contains(&r"\citep") && tokens(text).contains(&"li_2020"));
        assert_eq!(changed("α😀 model!", "α😀 better model!", &[]).len(), 1);
        assert_eq!(changed("", "😀", &[]), vec![pair("", "😀")]);
        assert!(components("same", "same", &[], "auto").is_err());
        assert_eq!(
            changed("the vapor abundance is large", "the vapour abundance is large", &[]),
            vec![pair("vapor", "vapour")]
        );
        let before = "Condensation can inhibit moist convection when the vapor abundance is large.";
        let after = "Condensation may inhibit moist convection when the vapor abundance is high.";
        assert_eq!(
            changed(before, after, &[]),
            vec![pair("can", "may"), pair("large", "high")]
        );
        let before = "This figure uses red, green and other colours in the panels.";
        let after = "This figure uses blue, yellow and other colours in the panels.";
        assert_eq!(changed(before, after, &[]), vec![pair("red, green", "blue, yellow")]);
        let before = "We keep this one. The old model was very slow here. Last one stays.\n\nNext paragraph.";
        let after = "We keep this one. A new method runs much faster here. Last one stays.\n\nNext paragraph.";
        assert_eq!(
            changed(before, after, &[]),
            vec![pair("The old model was very slow", "A new method runs much faster")]
        );
        let before = "Old words fill this. More old words here.\n\nKeep.";
        let after = "New text fills that. Other new lines there.\n\nKeep.";
        assert_eq!(
            changed(before, after, &[]),
            vec![
                pair("Old words fill this", "New text fills that"),
                pair("More old words here", "Other new lines there")
            ]
        );
        assert_eq!(
            changed("Alpha beta gamma.", "One beta two.", &[]),
            vec![pair("Alpha beta gamma", "One beta two")]
        );
        let pending = vec![json!({"id":"original","op":{"p":6,"i":"beta"},"metadata":{"user_id":"author"}})];
        let kept = vec![pair("Alpha", "One"), pair("gamma", "two")];
        assert_eq!(changed("Alpha beta gamma.", "One beta two.", &pending), kept);
        assert_eq!(marked("Alpha beta gamma.", "One beta two.", &pending, "sentence"), kept);
    }
    #[test]
    fn word_sentence_and_paragraph_modes_mark_whole_units() {
        assert_eq!(
            marked("Alpha beta gamma.", "One beta two.", &[], "word"),
            vec![pair("Alpha", "One"), pair("gamma", "two")]
        );
        let before = "We keep this one. The old model was slow. Last one stays.";
        let after = "We keep this one. The old model was fast. Last one stays.";
        assert_eq!(marked(before, after, &[], "auto"), vec![pair("slow", "fast")]);
        assert_eq!(
            marked(before, after, &[], "sentence"),
            vec![pair("The old model was slow.", "The old model was fast.")]
        );
        let before = "First sentence here. Second one too.\n\nOther paragraph.";
        let after = "First sentence there. Second one also.\n\nOther paragraph.";
        assert_eq!(
            marked(before, after, &[], "sentence"),
            vec![
                pair("First sentence here.", "First sentence there."),
                pair("Second one too.", "Second one also.")
            ]
        );
        assert_eq!(
            marked(before, after, &[], "paragraph"),
            vec![pair(
                "First sentence here. Second one too.",
                "First sentence there. Second one also."
            )]
        );
        assert_eq!(
            marked("pressure later\n\\citep{x}.", "pressure \n\\citep{x}.", &[], "word"),
            vec![pair("later", "")]
        );
        assert_eq!(
            marked(
                "Keep this. The first is a\nseparation.",
                "Keep this. The first\nis a separation.",
                &[],
                "sentence"
            )
            .len(),
            2
        );
        let before = "As shown by Li et al. (2020), the model works. Next one.";
        let after = "As shown by Li et al. (2020), the model fails. Next one.";
        assert_eq!(
            marked(before, after, &[], "sentence"),
            vec![pair(
                "As shown by Li et al. (2020), the model works.",
                "As shown by Li et al. (2020), the model fails."
            )]
        );
        let (before, after) = ("First one. Second one.", "First one. New middle. Second one.");
        for g in ["auto", "sentence"] {
            let pieces = marked(before, after, &[], g);
            assert!(pieces.len() == 1 && pieces[0].0.is_empty(), "{g}: {pieces:?}");
        }
        assert_eq!(marked(before, after, &[], "paragraph"), vec![pair(before, after)]);
        let args = |g: Value| json!({ "granularity": g }).as_object().unwrap().clone();
        assert_eq!(granularity(&Map::new()).unwrap(), "auto");
        assert_eq!(granularity(&args(json!("paragraph"))).unwrap(), "paragraph");
        assert!(granularity(&args(json!("line"))).is_err());
        assert!(granularity(&args(json!(1))).is_err());
    }
    #[test]
    fn pending_changes_between_pieces_survive_and_filters_stay_precise() {
        let pending = vec![json!({"id":"original","op":{"p":4,"i":"KEEP"},"metadata":{"user_id":"author"}})];
        let pieces = components("bad KEEP bad", "good KEEP good", &pending, "auto").unwrap();
        assert_eq!(pieces.len(), 2);
        for piece in &pieces {
            assert!(no_overlap(&pending, piece).is_ok());
        }
        let shifted = vec![json!({"id":"original","op":{"p":5,"i":"KEEP"},"metadata":{"user_id":"author"}})];
        assert!(batch_preserved(&pending, &shifted, &pieces));
        let row = json!({"path":"Sections/Intro.tex","kind":"insert","user_id":"abcdef","author_email":"A@example.invalid","text":"New result"});
        assert!(matches_filter(&row,json!({"path_contains":"intro","author_email":"a@example.invalid","author_id_endswith":"def","kind":"insert","text_contains":"RESULT"}).as_object().unwrap()).unwrap());
        assert!(!matches_filter(&row, json!({"kind":"delete"}).as_object().unwrap()).unwrap());
        assert!(matches_filter(&row, json!({"kind":"unknown"}).as_object().unwrap()).is_err());
    }
    #[test]
    fn replacement_keeps_utf16_boundaries_and_rejects_overlapping_ambiguity() {
        assert!(replacement("α😀 aaa", "aa", "X", None).is_err());
        assert_eq!(replacement("α😀 aaa", "aa", "X", Some(2)).unwrap(), "α😀 aX");
        assert_eq!(replacement("α😀 old!", "old", "", None).unwrap(), "α😀 !");
        assert!(replacement("same", "same", "same", None).is_err());
    }
}
