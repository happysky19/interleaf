//! Loopback wire contract: real HTTP, WebSocket framing and durable receipts.
use super::*;
use std::io::{BufRead, BufReader};
use std::net::{TcpListener, TcpStream};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::thread;
use tungstenite::{Message, accept_hdr};

const PROJECT: &str = "111111111111111111111111";
const DOC: &str = "222222222222222222222222";
const ACCOUNT: &str = "333333333333333333333333";
const ORIGINAL: &str = "444444444444444444444444";
const OP: &str = "8de99b00-0647-4092-b169-b16258e60e81";
const COMMENT: &str = "959a0d15-f177-43f7-904a-63f56eb75dd4";
const TEXT: &str = "α😀 The old model.\nTail";

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Normal,
    LostAck,
    NoOp,
    Race,
    CommentRace,
    NoMessage,
    IdlessMessage,
    /// A collaborator edits the document while it is being joined.
    Typing,
}
struct State {
    text: String,
    version: u64,
    changes: Vec<Value>,
    comments: Vec<Value>,
    threads: Map<String, Value>,
    writes: usize,
    posts: usize,
    mode: Mode,
    tracking: bool,
    doc_type: Option<&'static str>,
    uploads: Vec<Value>,
    /// Further text documents: id, name, text.
    extra: Vec<(&'static str, &'static str, &'static str)>,
    /// What any uploaded file downloads as.
    upload_text: &'static str,
}
struct World {
    origin: String,
    state: Arc<Mutex<State>>,
    stopped: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
    root: tempfile::TempDir,
}
impl World {
    fn new(mode: Mode) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let state = Arc::new(Mutex::new(State {
            text: TEXT.into(),
            version: 95,
            changes: vec![
                json!({"id":ORIGINAL,"op":{"p":19,"i":"Tail"},"metadata":{"user_id":"555555555555555555555555","ts":"2026-11-26T00:00:00Z"}}),
            ],
            comments: vec![],
            threads: Map::new(),
            writes: 0,
            posts: 0,
            mode,
            tracking: true,
            doc_type: Some("sharejs-text-ot"),
            uploads: vec![],
            extra: vec![],
            upload_text: "",
        }));
        let stopped = Arc::new(AtomicBool::new(false));
        let (shared, stop) = (state.clone(), stopped.clone());
        let thread = thread::spawn(move || {
            let mut clients = Vec::new();
            while !stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        stream.set_nonblocking(false).unwrap();
                        let state = shared.clone();
                        clients.push(thread::spawn(move || connection(stream, state)));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(2)),
                    Err(e) => panic!("{e}"),
                }
            }
            for client in clients {
                client.join().unwrap();
            }
        });
        Self {
            origin,
            state,
            stopped,
            thread: Some(thread),
            root: tempfile::tempdir().unwrap(),
        }
    }
    fn call(&self, tool: &str, args: Value) -> Result<Value> {
        let native = NativeSession {
            identity: None,
            upload_roots: Vec::new(),
            projects: None,
            operations: None,
            origin: self.origin.clone(),
            cookie: "overleaf_session2=fixture-session".into(),
            receipts: self.root.path().join("receipts"),
        };
        serde_json::from_str(&native.call(tool, args.as_object().unwrap())?).map_err(Into::into)
    }
}
impl Drop for World {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.thread.take().unwrap().join().unwrap();
    }
}
fn packed(value: &str) -> String {
    value.as_bytes().iter().map(|b| char::from(*b)).collect()
}
fn connection(mut stream: TcpStream, state: Arc<Mutex<State>>) {
    stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    stream.set_write_timeout(Some(Duration::from_secs(3))).unwrap();
    let mut peek = [0; 4096];
    let size = stream.peek(&mut peek).unwrap();
    if std::str::from_utf8(&peek[..size])
        .unwrap()
        .starts_with("GET /socket.io/1/websocket/")
    {
        // tungstenite fixes the callback's error type in its public trait.
        #[allow(clippy::result_large_err)]
        let mut ws = accept_hdr(stream, |req: &tungstenite::handshake::server::Request, response| {
            let cookie = req.headers()["Cookie"].to_str().unwrap();
            assert!(cookie.contains("overleaf_session2=fixture-session") && cookie.contains("GCLB=fixture-sticky"));
            Ok(response)
        })
        .unwrap();
        ws.send(Message::text("1::")).unwrap();
        loop {
            let frame = match ws.read() {
                Ok(Message::Text(s)) => s,
                Ok(Message::Close(_)) | Err(_) => break,
                Ok(_) => continue,
            };
            if frame == "2::" {
                continue;
            }
            if frame.starts_with("0:") {
                break;
            }
            let Some((sequence, payload)) = frame.strip_prefix("5:").and_then(|s| s.split_once("+::")) else {
                panic!("bad frame {frame}")
            };
            let event: Value = serde_json::from_str(payload).unwrap();
            let mut s = state.lock().unwrap();
            let values = match event["name"].as_str().unwrap() {
                "joinProject" => {
                    assert_eq!(event["args"][0]["project_id"], PROJECT);
                    let project = json!({"_id":PROJECT,"features":{"trackChanges":s.tracking},"rootFolder":[{"_id":"777777777777777777777777","docs":std::iter::once(json!({"_id":DOC,"name":"main.tex"})).chain(s.extra.iter().map(|(id, name, _)| json!({"_id":id,"name":name}))).collect::<Vec<_>>(),"folders":[],"fileRefs":s.uploads} ]});
                    if s.mode == Mode::Normal {
                        ws.send(Message::text(format!("5:::{}",json!({"name":"joinProjectResponse","args":[{"project":project,"permissionsLevel":"readAndWrite"}]})))).unwrap();
                        continue;
                    }
                    json!([null, project, "readAndWrite", 2])
                }
                "joinDoc" if event["args"][0] != DOC => {
                    let (_, _, text) = s.extra.iter().find(|(id, ..)| event["args"][0] == *id).unwrap();
                    let lines: Vec<_> = text.split('\n').map(packed).collect();
                    json!([null, lines, 1, [], {"changes":[],"comments":[]}, "sharejs-text-ot"])
                }
                "joinDoc" => {
                    if s.mode == Mode::Typing {
                        ws.send(Message::text(format!(
                            "5:::{}",
                            json!({"name":"otUpdateApplied","args":[{"doc":DOC,"op":[{"p":0,"i":"%"}]}]})
                        )))
                        .unwrap();
                    }
                    // Unlike HTTP ranges, joinDoc packs lines and range text.
                    let mut ranges = json!({"changes":s.changes,"comments":s.comments});
                    for (key, field) in [("changes", "i"), ("changes", "d"), ("comments", "c")] {
                        for range in ranges[key].as_array_mut().unwrap() {
                            if let Some(text) = range["op"][field].as_str() {
                                range["op"][field] = packed(text).into();
                            }
                        }
                    }
                    let lines: Vec<_> = s.text.split('\n').map(packed).collect();
                    let mut reply = json!([null, lines, s.version, [], ranges]);
                    if let Some(kind) = s.doc_type {
                        reply
                            .as_array_mut()
                            .unwrap()
                            .extend([json!(kind), json!({"canSkipLeaveDoc":true})]);
                    }
                    reply
                }
                "leaveDoc" => json!([null]),
                "applyOtUpdate" => {
                    assert_eq!(event["args"][0], DOC);
                    let update = &event["args"][1];
                    assert_eq!(update["v"], s.version);
                    s.writes += 1;
                    let mode = s.mode;
                    if mode != Mode::NoOp {
                        let seed = update["meta"]["tc"].as_str();
                        let mut previous = usize::MAX;
                        for (index, op) in update["op"].as_array().unwrap().iter().enumerate() {
                            let p = op["p"].as_u64().unwrap() as usize;
                            assert!(p <= previous, "later pieces must come first");
                            previous = p;
                            if let Some(quote) = op["c"].as_str() {
                                assert!(seed.is_none(), "comment anchors must not fabricate text changes");
                                s.comments
                                    .push(json!({"id":"range-1","op":{"p":p,"c":quote,"t":op["t"]}}));
                                continue;
                            }
                            let seed = seed.expect("untracked edit submitted");
                            assert_eq!(seed.len(), 18);
                            let mut units: Vec<_> = s.text.encode_utf16().collect();
                            if let Some(old) = op["d"].as_str() {
                                let deleted: Vec<_> = old.encode_utf16().collect();
                                assert_eq!(&units[p..p + deleted.len()], &deleted);
                                units.drain(p..p + deleted.len());
                                for range in &mut s.changes {
                                    let start = range["op"]["p"].as_u64().unwrap() as usize;
                                    if start >= p + deleted.len() {
                                        range["op"]["p"] = json!(start - deleted.len());
                                    }
                                }
                            } else {
                                let inserted: Vec<_> = op["i"].as_str().unwrap().encode_utf16().collect();
                                units.splice(p..p, inserted.iter().copied());
                                for range in &mut s.changes {
                                    let start = range["op"]["p"].as_u64().unwrap() as usize;
                                    if start >= p {
                                        range["op"]["p"] = json!(start + inserted.len());
                                    }
                                }
                            }
                            s.text = String::from_utf16(&units).unwrap();
                            let mut change_op = op.clone();
                            if op.get("d").is_some() {
                                change_op["p"] = json!(p);
                            }
                            s.changes.push(json!({"id":format!("{seed}{:06x}",index+1),"op":change_op,"metadata":{"user_id":ACCOUNT,"ts":"2026-11-26T01:00:00Z"}}));
                        }
                    }
                    s.version += 1;
                    if mode == Mode::Race {
                        s.text.push('!');
                        s.version += 1;
                        ws.send(Message::text(format!(
                            "5:::{}",
                            json!({"name":"otUpdateApplied","args":[{"doc":DOC,"op":[{"p":25,"i":"!"}]}]})
                        )))
                        .unwrap();
                    }
                    if mode == Mode::LostAck {
                        drop(s);
                        let _ = ws.close(None);
                        break;
                    }
                    json!([null])
                }
                other => panic!("unexpected event {other}"),
            };
            drop(s);
            ws.send(Message::text(format!("6:::{sequence}+{values}"))).unwrap();
        }
        return;
    }
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut first = String::new();
    reader.read_line(&mut first).unwrap();
    let path = first.split_whitespace().nth(1).unwrap();
    let mut headers = String::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        if line == "\r\n" {
            break;
        }
        headers.push_str(&line);
    }
    assert!(headers.contains("overleaf_session2=fixture-session"));
    let mut s = state.lock().unwrap();
    let (media, body, extra) = if first.starts_with("POST ") {
        assert!(headers.to_lowercase().contains("x-csrf-token: fixture-csrf"));
        let len = headers
            .lines()
            .find_map(|l| {
                l.to_lowercase()
                    .strip_prefix("content-length: ")
                    .and_then(|n| n.trim().parse::<usize>().ok())
            })
            .unwrap();
        let mut body = vec![0; len];
        reader.read_exact(&mut body).unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        let thread = path.split('/').nth(4).unwrap();
        assert_eq!(thread.len(), 24);
        assert!(path.ends_with("/messages"));
        s.posts += 1;
        if s.mode == Mode::CommentRace {
            s.version += 1;
        }
        let message = format!("message-{}", s.posts);
        if s.mode != Mode::NoMessage {
            s.threads.insert(thread.into(),json!({"messages":[{"id":message,"content":body["content"],"timestamp":1,"user":{"_id":ACCOUNT}}],"resolved":false}));
        }
        if s.mode == Mode::IdlessMessage {
            drop(s);
            write!(stream, "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n").unwrap();
            return;
        }
        (
            "application/json",
            if s.mode == Mode::NoMessage {
                json!({}).to_string()
            } else {
                json!({"id":message}).to_string()
            },
            "",
        )
    } else if path.starts_with("/socket.io/1/?") {
        (
            "text/plain",
            "fixture:60:60:websocket".into(),
            "Set-Cookie: GCLB=fixture-sticky; Path=/\r\n",
        )
    } else if path.starts_with(&format!("/project/{PROJECT}/file/")) {
        ("application/octet-stream", s.upload_text.to_owned(), "")
    } else if path.ends_with("/threads") {
        ("application/json", Value::Object(s.threads.clone()).to_string(), "")
    } else if path.ends_with("/ranges") {
        (
            "application/json",
            json!([{"id":DOC,"ranges":{"changes":s.changes,"comments":s.comments}}]).to_string(),
            "",
        )
    } else {
        assert_eq!(path, format!("/project/{PROJECT}"));
        (
            "text/html",
            format!(
                "<meta name='ol-project_id' content='{PROJECT}'><meta name='ol-user' content='{{&quot;_id&quot;:&quot;{ACCOUNT}&quot;}}'><meta name='ol-csrfToken' content='fixture-csrf'>"
            ),
            "",
        )
    };
    drop(s);
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: {media}\r\nContent-Length: {}\r\n{extra}Connection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
}
fn args(version: u64) -> Value {
    json!({"project_id":PROJECT,"path":"main.tex","old_string":"The old model.","new_string":"The newer model.","expected_version":version,"operation_id":OP,"granularity":"word"})
}
#[test]
fn pending_edits_and_anchors_are_verified_without_replay() {
    for mode in [Mode::Normal, Mode::LostAck, Mode::NoOp, Mode::Race] {
        let world = World::new(mode);
        let read = world
            .call("native_read_file", json!({"project_id":PROJECT,"path":"main.tex"}))
            .unwrap();
        assert_eq!(read["text"], TEXT);
        assert_eq!(read["version"], 95);
        let pending = world
            .call("native_list_tracked_changes", json!({"project_id":PROJECT}))
            .unwrap();
        assert_eq!(pending["count"], 1);
        assert_eq!(pending["truncated"], false);
        let result = world.call("native_suggest_edit", args(95)).unwrap();
        assert_eq!(result["verified"], mode == Mode::Normal);
        assert_eq!(
            result["state"],
            if mode == Mode::Normal { "confirmed" } else { "uncertain" }
        );
        let repeated = world.call("native_suggest_edit", args(95)).unwrap();
        assert_eq!(repeated["state"], result["state"]);
        assert_eq!(world.state.lock().unwrap().writes, 1);
        let read = world
            .call("native_read_file", json!({"project_id":PROJECT,"path":"main.tex"}))
            .unwrap();
        assert_eq!(
            read["text"],
            if mode == Mode::NoOp {
                TEXT
            } else if mode == Mode::Race {
                "α😀 The newer model.\nTail!"
            } else {
                "α😀 The newer model.\nTail"
            }
        );
        let pending = world
            .call("native_list_tracked_changes", json!({"project_id":PROJECT}))
            .unwrap();
        assert_eq!(pending["count"], if mode == Mode::NoOp { 1 } else { 3 });
        assert!(
            pending["changes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c["change_id"] == ORIGINAL)
        );
        if mode == Mode::Normal {
            assert_eq!(result["tracked"], true);
            assert_eq!(result["version_after"], 96);
            let comment_args = json!({"project_id":PROJECT,"path":"main.tex","quoted_text":"newer model","content":"Clarify this approximation.","expected_version":96,"operation_id":COMMENT});
            let comment = world.call("native_add_comment", comment_args.clone()).unwrap();
            assert_eq!(comment["verified"], true);
            assert_eq!(comment["anchored"], true);
            assert_eq!(comment["version_after"], 97);
            let again = world.call("native_add_comment", comment_args).unwrap();
            assert_eq!(again["state"], "confirmed");
            let state = world.state.lock().unwrap();
            assert_eq!(state.posts, 1);
            assert_eq!(state.writes, 2);
            assert_eq!(state.changes.len(), 3);
        }
    }
    let idless = World::new(Mode::IdlessMessage);
    let comment=idless.call("native_add_comment",json!({"project_id":PROJECT,"path":"main.tex","quoted_text":"old model","content":"Clarify this approximation.","expected_version":95,"operation_id":COMMENT})).unwrap();
    assert_eq!(comment["verified"], true);
    assert_eq!(comment["anchored"], true);
    assert_eq!(idless.state.lock().unwrap().writes, 1);
    for mode in [Mode::LostAck, Mode::CommentRace, Mode::NoMessage] {
        let world = World::new(mode);
        let args = json!({"project_id":PROJECT,"path":"main.tex","quoted_text":"old model","content":"Clarify this approximation.","expected_version":95,"operation_id":COMMENT});
        let result = world.call("native_add_comment", args.clone()).unwrap();
        assert_eq!(result["state"], "uncertain");
        assert_eq!(result["verified"], false);
        let again = world.call("native_add_comment", args).unwrap();
        assert_eq!(again["state"], "uncertain");
        let state = world.state.lock().unwrap();
        assert_eq!(state.posts, 1);
        assert_eq!(state.writes, if mode == Mode::LostAck { 1 } else { 0 });
    }
}
#[test]
fn suggestions_are_marked_by_word_or_sentence() {
    for (granularity, added) in [("word", 4), ("sentence", 2)] {
        let world = World::new(Mode::Normal);
        let mut edit = args(95);
        edit["new_string"] = json!("A old model!");
        edit["granularity"] = json!(granularity);
        assert_eq!(world.call("native_suggest_edit", edit).unwrap()["verified"], true);
        let state = world.state.lock().unwrap();
        assert_eq!(state.text, "α😀 A old model!\nTail");
        assert_eq!(state.changes.len(), 1 + added);
        assert_eq!(state.changes[0]["op"]["p"], 17);
    }
}
#[test]
fn stale_overlapping_or_untracked_requests_never_mutate() {
    let world = World::new(Mode::Normal);
    assert_eq!(
        world
            .call("native_read_file", json!({"project_id":PROJECT,"path":"main.tex"}))
            .unwrap()["version"],
        95
    );
    assert!(world.call("native_suggest_edit", args(94)).is_err());
    let mut off = args(95);
    off["track"] = json!("off");
    assert!(world.call("native_suggest_edit", off).is_err());
    let mut loose = args(95);
    loose["strict_version"] = json!(false);
    assert!(world.call("native_suggest_edit", loose).is_err());
    let mut lines = args(95);
    lines["granularity"] = json!("line");
    assert!(world.call("native_suggest_edit", lines).is_err());
    {
        let mut state = world.state.lock().unwrap();
        state.changes[0]["op"] = json!({"p":8,"i":"old"});
    }
    assert!(world.call("native_suggest_edit", args(95)).is_err());
    {
        let mut state = world.state.lock().unwrap();
        state.changes.clear();
        state.tracking = false;
    }
    assert!(world.call("native_suggest_edit", args(95)).is_err());
    let state = world.state.lock().unwrap();
    assert_eq!(state.writes, 0);
    assert_eq!(state.posts, 0);
    assert_eq!(state.text, TEXT);
}
#[test]
fn joined_documents_follow_the_overleaf_reply() {
    let world = World::new(Mode::Normal);
    let read = || world.call("native_read_file", json!({"project_id":PROJECT,"path":"main.tex"}));
    world.state.lock().unwrap().changes[0]["op"] = json!({"p":0,"d":"α😀"});
    assert_eq!(read().unwrap()["ranges"]["changes"][0]["op"]["d"], "α😀");
    world.state.lock().unwrap().doc_type = None;
    assert_eq!(read().unwrap()["text"], TEXT);
    world.state.lock().unwrap().doc_type = Some("history-ot");
    assert!(format!("{:#}", read().unwrap_err()).contains("unsupported native document type \"history-ot\""));
    assert_eq!(world.state.lock().unwrap().writes, 0);
}
/// The rule a host's discovery check applies: the 33 capabilities stay fixed and each helper maps to one.
#[test]
fn every_native_tool_maps_to_one_of_the_33_capabilities() {
    let names: Vec<String> = definitions()
        .iter()
        .map(|d| d["name"].as_str().unwrap().to_owned())
        .collect();
    let operations = native_operations();
    assert_eq!(operations.len(), 33);
    assert_eq!(
        names.iter().collect::<std::collections::BTreeSet<_>>().len(),
        names.len()
    );
    assert!(names.iter().all(|name| native_operation(name).is_some()));
    assert!(operations.iter().all(|op| names.contains(&format!("native_{op}"))));
    let helpers: Vec<&String> = names
        .iter()
        .filter(|name| !operations.contains(&name.trim_start_matches("native_").to_owned()))
        .collect();
    assert_eq!(
        helpers,
        [
            "native_compile_local",
            "native_suggest_edit",
            "native_check",
            "native_outline",
            "native_cite_check",
            "native_cite_context"
        ]
    );
}
#[test]
fn checks_run_on_the_live_text_without_writing() {
    let world = World::new(Mode::Normal);
    {
        let mut s = world.state.lock().unwrap();
        s.text = "\\documentclass{article}\n\\begin{document}\n\\section{Intro}\\label{sec:intro}\nSee \\ref{sec:none} and \\cite{absent}.\n\\includegraphics{plot}\\includegraphics{lost}\n\\end{document}".into();
        s.uploads = vec![json!({"_id":"888888888888888888888888","name":"plot.pdf"})];
    }
    let check = world.call("native_check", json!({"project_id":PROJECT})).unwrap();
    assert_eq!(check["main"], "main.tex");
    assert_eq!(check["documents"], json!([{"path":"main.tex","version":95}]));
    let report = check["report"].as_str().unwrap();
    for expected in [
        "undefined \\ref (1)",
        "sec:none",
        "absent",
        "missing graphics (1)",
        "lost",
        "pending Track Changes: main.tex 1",
    ] {
        assert!(report.contains(expected), "{expected} in {report}");
    }
    assert!(!report.contains("plot"), "{report}");
    let outline = world
        .call("native_outline", json!({"project_id":PROJECT,"path":"main.tex"}))
        .unwrap();
    assert!(outline["report"].as_str().unwrap().contains("Intro"));
    assert!(
        world
            .call("native_check", json!({"project_id":PROJECT,"path":"other.tex"}))
            .is_err()
    );
    assert_eq!(native_operation("native_check").as_deref(), Some("read_file"));
    assert_eq!(native_operation("native_outline").as_deref(), Some("read_file"));
    assert!(!native_operations().iter().any(|op| op == "check" || op == "outline"));
    let state = world.state.lock().unwrap();
    assert_eq!((state.writes, state.posts), (0, 0));
    assert_eq!(state.changes.len(), 1);
}
#[test]
fn the_reference_check_reads_cited_entries_from_text_and_uploaded_bib_files() {
    let world = World::new(Mode::Normal);
    {
        let mut s = world.state.lock().unwrap();
        s.text = "\\documentclass{article}\n\\begin{document}\nSee \\cite{Mine2026,Draft2026}.\n\\bibliography{refs,big}\n\\end{document}".into();
        s.extra = vec![(
            "999999999999999999999999",
            "refs.bib",
            "@article{Mine2026, author={Me, A.}, title={Work in progress}, journal={Icarus, submitted}, year={2026}}\n@article{Unused, title={Never cited}, doi={10.1000/unused}}",
        )];
        s.uploads = vec![json!({"_id":"888888888888888888888888","name":"big.bib"})];
        // A large uploaded library: read whole, and only its cited entry is looked at.
        let library: String = (0..4000)
            .map(|n| format!("@article{{Filler{n}, author={{Author, A.}}, title={{Filler work number {n}}}, journal={{Journal}}, year={{2001}}, volume={{{n}}}, pages={{1--9}}, doi={{10.1000/filler.{n}}}}}\n"))
            .chain(["@article{Draft2026, author={Me, A.}, title={Second draft}, note={in preparation}}".to_owned()])
            .collect();
        assert!(library.len() > 500_000);
        s.upload_text = Box::leak(library.into_boxed_str());
    }
    // Both cited entries are marked unpublished, so nothing is sent to a database.
    let check = world.call("native_cite_check", json!({"project_id":PROJECT})).unwrap();
    let report = check["report"].as_str().unwrap();
    assert!(
        report.starts_with("2 entries against Crossref, DataCite, doi.org and arXiv: 0 agree, 0 with findings, 0 not found, 2 not checked"),
        "{report}"
    );
    for key in ["Mine2026", "Draft2026"] {
        assert!(
            report.contains(&format!("{key}: not checked: marked as unpublished; nothing was sent")),
            "{report}"
        );
    }
    assert!(!report.contains("Unused"), "{report}");
    assert!(check["limitations"].to_string().contains("may still exist"));
    assert_eq!(check["documents"].as_array().unwrap().len(), 2);
    let context = world
        .call("native_cite_context", json!({"project_id":PROJECT}))
        .unwrap();
    let shown = context["report"].as_str().unwrap();
    assert!(
        shown.starts_with("1 citing sentences in the document; 2 works cited\n[1] main.tex:3  Mine2026, Draft2026\n    See \\cite{Mine2026,Draft2026}."),
        "{shown}"
    );
    assert_eq!(
        shown
            .matches("not checked: marked as unpublished; nothing was sent")
            .count(),
        2,
        "{shown}"
    );
    assert_eq!(context["documents"].as_array().unwrap().len(), 2);
    for helper in ["native_cite_check", "native_cite_context"] {
        assert_eq!(native_operation(helper).as_deref(), Some("read_file"));
    }
    assert!(!native_operations().iter().any(|op| op.starts_with("cite_")));
    let state = world.state.lock().unwrap();
    assert_eq!((state.writes, state.posts), (0, 0));
}
#[test]
fn checks_follow_interleaf_toml_and_tolerate_concurrent_edits() {
    let world = World::new(Mode::Typing);
    {
        let mut s = world.state.lock().unwrap();
        s.text = "\\documentclass{article}\n\\begin{document}\nThis is clearly new.\n\\end{document}".into();
        s.extra = vec![
            (
                "999999999999999999999999",
                "interleaf.toml",
                "[lint]\nignore = ['\\bclearly\\b']\nextra = ['\\bnew\\b']",
            ),
            (
                "aaaaaaaaaaaaaaaaaaaaaaaa",
                "letter.tex",
                "\\documentclass{letter}\n\\begin{document}\nHi\n\\end{document}",
            ),
        ];
    }
    let check = world
        .call(
            "native_check",
            json!({"project_id":PROJECT,"path":"main.tex","journal":"apjl"}),
        )
        .unwrap();
    let report = check["report"].as_str().unwrap();
    assert!(report.contains("'new'  (project rule)"), "{report}");
    assert!(!report.contains("clearly"), "{report}");
    assert!(report.contains("ApJ Letters"), "{report}");
    assert_eq!(check["concurrent_changes"], true);
    assert!(check["limitations"].to_string().contains("changed while it was read"));
    assert_eq!(check["documents"].as_array().unwrap().len(), 3);
    let outline = world.call("native_outline", json!({"project_id":PROJECT})).unwrap();
    assert_eq!(outline["main"], "main.tex");
    let build = world.call("native_compile_local", json!({"project_id":PROJECT,"path":"main.tex"}));
    assert!(format!("{:#}", build.unwrap_err()).contains("changed during text snapshot"));
    let state = world.state.lock().unwrap();
    assert_eq!((state.writes, state.posts), (0, 0));
}
