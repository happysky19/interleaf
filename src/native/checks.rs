//! The Git-mode paper checks, run on a versioned snapshot of the live native text.
use super::{Client, NativeSession, build, edits, files};
use anyhow::{Result, ensure};
use serde_json::{Map, Value, json};
use std::{fs, path::Path};

const LIMITATIONS: [&str; 2] = [
    "Uploaded files such as figures are checked by name only.",
    "Project lint and journal settings come from the call, not from an interleaf project file.",
];

pub(super) fn definitions() -> Vec<Value> {
    let project = json!({"type":"string","pattern":"^[0-9a-f]{24}$"});
    let path = json!({"type":"string","minLength":1,"description":"Main .tex document; found from \\documentclass when omitted"});
    [
        ("native_check", "Check the live text as Git-mode check does: refs, citations against the .bib, graphics, environments, TODOs, wording (claims, machine-like phrasing), journal limits and pending Track Changes. Reports document versions; edits nothing.",
            json!({"project_id":project,"path":path,"journal":{"type":"string","description":"Journal whose length limits to report"}})),
        ("native_outline", "Sections of the live text with numbers, word counts and file:line; floats; labelled equations. Reports document versions.",
            json!({"project_id":project,"path":path})),
    ].into_iter().map(|(name,description,properties)|json!({
        "name":name,"description":description,"inputSchema":{"type":"object","properties":properties,"required":["project_id"],"additionalProperties":false},
        "annotations":{"readOnlyHint":true,"destructiveHint":false,"idempotentHint":true}
    })).collect()
}

pub(super) fn call(
    client: &mut Client,
    session: &NativeSession,
    name: &str,
    args: &Map<String, Value>,
) -> Result<Value> {
    let snapshot = build::capture(client)?;
    let scratch = tempfile::tempdir_in(build::build_root(session, &client.project)?)?;
    let root = scratch.path();
    build::overlay(root, &snapshot)?;
    for upload in files::uploads(&snapshot.project)? {
        let target = crate::text::project_path(root, Path::new(&upload))?;
        if !target.exists() {
            fs::create_dir_all(target.parent().unwrap())?;
            fs::write(target, b"")?;
        }
    }
    let main = match args.get("path").and_then(Value::as_str) {
        Some(path) => {
            edits::path(path)?;
            ensure!(
                path.ends_with(".tex") && snapshot.docs.contains_key(path),
                "main document must be a .tex document in this project"
            );
            path.to_owned()
        }
        None => crate::tex::find_main(root, None)?,
    };
    let doc = crate::tex::Doc::new(root, &main)?;
    let mut limitations: Vec<String> = LIMITATIONS.map(String::from).to_vec();
    let report = if name == "native_outline" {
        crate::tex::outline(&doc)
    } else {
        for bib in crate::tex::bib_files(&doc) {
            if !snapshot.docs.contains_key(&bib)
                && crate::text::project_path(root, Path::new(&bib)).is_ok_and(|p| p.is_file())
            {
                limitations.push(format!("{bib} is an uploaded file; its entries were not read."));
            }
        }
        let settings = crate::config::Settings {
            journal: args.get("journal").and_then(Value::as_str).map(String::from),
            ..Default::default()
        };
        let mut out = crate::rules::findings(root, &doc, &settings)?;
        let pending: Vec<_> = snapshot
            .pending
            .iter()
            .filter(|(_, n)| **n > 0)
            .map(|(path, n)| format!("{path} {n}"))
            .collect();
        if !pending.is_empty() {
            out.push(format!("pending Track Changes: {}", pending.join(", ")));
        }
        if out.is_empty() {
            "nothing to report".into()
        } else {
            out.join("\n")
        }
    };
    let documents: Vec<_> = snapshot
        .docs
        .iter()
        .map(|(path, d)| json!({"path":path,"version":d.version}))
        .collect();
    Ok(json!({
        "project_id":client.project,"main":main,"documents":documents,
        "report":crate::text::head(&report, 64000),"limitations":limitations
    }))
}
