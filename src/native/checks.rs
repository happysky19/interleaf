//! The Git-mode paper checks, run on a versioned snapshot of the live native text.
use super::{Client, NativeSession, build, edits, files};
use anyhow::{Result, anyhow, ensure};
use serde_json::{Map, Value, json};
use std::{fs, path::Path};

const LIMITATIONS: [&str; 1] = ["Uploaded files such as figures are checked by name only."];

pub(super) fn definitions() -> Vec<Value> {
    let project = json!({"type":"string","pattern":"^[0-9a-f]{24}$"});
    let path = json!({"type":"string","minLength":1,"description":"Main .tex document; found from \\documentclass when omitted"});
    [
        ("native_check", "Check the live text as Git-mode check does: refs, citations against the .bib, graphics, environments, TODOs, wording (claims, machine-like phrasing), journal limits and pending Track Changes, with the project's interleaf.toml. Reports document versions; edits nothing.",
            json!({"project_id":project,"path":path,"journal":{"type":"string","description":"Journal whose length limits to report; overrides interleaf.toml"}})),
        ("native_outline", "Sections of the live text with numbers, word counts and file:line; floats; labelled equations. Reports document versions.",
            json!({"project_id":project,"path":path})),
        ("native_cite_check", crate::refs::CHECK,
            json!({"project_id":project,"path":path,"titles":{"type":"boolean","default":true},"keys":{"type":"string"}})),
        ("native_cite_context", crate::refs::CONTEXT,
            json!({"project_id":project,"path":path,"section":{"type":"string"},"keys":{"type":"string"},"titles":{"type":"boolean","default":true}})),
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
    let snapshot = build::snapshot(client)?;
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
    let mut settings: crate::config::Settings = match snapshot.docs.get(crate::config::PROJECT_FILE) {
        Some(file) => {
            toml::from_str(&file.text).map_err(|e| anyhow!("{} in the project: {e}", crate::config::PROJECT_FILE))?
        }
        None => Default::default(),
    };
    if let Some(journal) = args.get("journal").and_then(Value::as_str) {
        settings.journal = Some(journal.into());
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
        None => {
            let main = crate::tex::find_main(root, settings.main.as_deref())?;
            crate::text::project_path(root, Path::new(&main))?;
            main
        }
    };
    let doc = crate::tex::Doc::new(root, &main)?;
    let mut limitations: Vec<String> = LIMITATIONS.map(String::from).to_vec();
    if snapshot.concurrent {
        limitations.push("The project changed while it was read; each document matches its listed version.".into());
    }
    let report = if name == "native_outline" {
        crate::tex::outline(&doc)
    } else if name != "native_check" {
        // The references live in .bib files, which may be uploads.
        for bib in crate::tex::bib_files(&doc) {
            if !snapshot.docs.contains_key(&bib)
                && let Some(bytes) = files::upload(client, &snapshot.project, &bib)?
            {
                fs::write(crate::text::project_path(root, Path::new(&bib))?, bytes)?;
            }
        }
        limitations[0] = "Only public databases were asked; what they lack may still exist.".into();
        let keys = crate::refs::keys(args.get("keys").and_then(Value::as_str));
        let titles = args.get("titles").and_then(Value::as_bool).unwrap_or(true);
        let net = crate::refs::Net::new();
        if name == "native_cite_check" {
            crate::refs::run(root, &doc, &keys, titles, &net)?.1.text()
        } else {
            let section = args
                .get("section")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty());
            crate::refs::context(&doc, &crate::cite::entries(root, &doc)?, &net, section, &keys, titles)
        }
    } else {
        for bib in crate::tex::bib_files(&doc) {
            if !snapshot.docs.contains_key(&bib)
                && crate::text::project_path(root, Path::new(&bib)).is_ok_and(|p| p.is_file())
            {
                limitations.push(format!("{bib} is an uploaded file; its entries were not read."));
            }
        }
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
        "project_id":client.project,"main":main,"documents":documents,"concurrent_changes":snapshot.concurrent,
        "report":crate::text::head(&report, 64000),"limitations":limitations
    }))
}
