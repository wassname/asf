//! Where the sessions live, how each agent names one, and how to read one back.

use crate::metadata::MetadataIndex;
use crate::record::*;
use crate::scan::{self, Hits, JSONISH, Scan};
use crate::{agy, hermes, saved};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Instant, SystemTime};

/// Session stores; name metadata is read by name_sessions. -- PI/OpenAI
pub const SOURCES: [(&str, &str); 8] = [
    ("claude", ".claude/projects"),
    ("codex", ".codex/sessions"),
    ("pi", ".pi/agent/sessions"),
    ("gemini", ".gemini/tmp"),
    ("opencode", ".local/share/opencode/storage"),
    ("copilot", ".copilot/session-state"),
    ("hermes", ".hermes/state.db"),
    ("agy", agy::CLI),
];

/// how to reopen a session, by agent. gemini is absent: its --resume takes `latest` or a
/// list index, never an id.
const RESUME: [(&str, &str); 7] = [
    ("claude", "claude --resume {sid}"),
    ("codex", "codex resume {sid}"),
    ("pi", "pi --session {sid}"),
    ("opencode", "opencode --session {sid}"),
    ("copilot", "copilot --resume={sid}"),
    ("hermes", "hermes --resume {sid}"),
    ("agy", "agy --conversation {sid}"),
];

/// the three records claude writes for a session's name; TITLE_FIELDS is their order of rank
const TITLES: &str = r#""type":"(ai-title|custom-title|agent-name)""#;
const TITLE_FIELDS: [&str; 3] = ["aiTitle", "customTitle", "agentName"];

/// (first user message, session header) per agent. The header carries the working directory.
const NAME_PATTERNS: [(&str, &str, &str); 5] = [
    ("claude", r#""type":"user""#, ""),
    ("codex", r#""role":"user""#, r#""type":"session_meta""#),
    ("pi", r#""role":"user""#, r#""type":"session""#),
    (
        "copilot",
        r#""type": ?"user\."#,
        r#""type": ?"session\.start""#,
    ),
    ("gemini", r#""type":"user""#, r#""projectHash""#),
];

pub fn home() -> PathBuf {
    PathBuf::from(std::env::var("HOME").expect("HOME is not set"))
}

pub fn store(agent: &str) -> PathBuf {
    let (_, tail) = SOURCES
        .iter()
        .find(|(a, _)| *a == agent)
        .expect("no such agent");
    home().join(tail)
}

#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct Row {
    pub id: String,
    pub path: String,
    #[serde(skip)]
    pub hit: String,
    pub agent: String,
    pub cwd: String,
    pub title: String,
    #[serde(skip)]
    pub matched: String,
    /// the first thing you said, kept even when a name replaces it in the title
    pub opening: String,
    #[serde(skip)]
    pub raw: String,
    pub mtime: f64,
    pub line: u64,
    /// a run the agent started for itself, which you cannot resume
    pub sub: bool,
}

/// What one scan learned about a session.
#[derive(Default)]
struct Found {
    cwd: String,
    title: String,
    line: u64,
    /// the name the agent keeps for itself beats the first message
    force: bool,
    sub: bool,
}

/// Rows in the order they were first seen, which breaks ties after sorting by mtime.
#[derive(Default)]
pub struct Rows {
    order: Vec<String>,
    by_path: HashMap<String, Row>,
}

impl Rows {
    fn touch(&mut self, path: &str) -> &mut Row {
        if !self.by_path.contains_key(path) {
            self.order.push(path.to_string());
            self.by_path.insert(
                path.to_string(),
                Row {
                    path: path.to_string(),
                    hit: path.to_string(),
                    agent: agent_of(path),
                    line: 1,
                    // claude keeps its subagent logs in a directory of their own
                    sub: path.contains("/subagents/"),
                    ..Row::default()
                },
            );
        }
        self.by_path.get_mut(path).unwrap()
    }

    fn add_name(&mut self, path: &str, found: Found) {
        let row = self.touch(path);
        if row.cwd.is_empty() {
            row.cwd = found.cwd;
        }
        if found.line != 0 {
            row.line = found.line;
            row.opening = found.title.clone();
        }
        if (found.force && !found.title.is_empty()) || row.title.is_empty() {
            row.title = found.title;
        }
        row.sub |= found.sub;
    }

    pub fn into_vec(self) -> Vec<Row> {
        let mut by_path = self.by_path;
        self.order
            .into_iter()
            .filter_map(|p| by_path.remove(&p))
            .collect()
    }
}

pub fn agent_of(path: &str) -> String {
    let home = home();
    let file = Path::new(path);
    if file.starts_with(home.join(agy::CLI)) || file.starts_with(home.join(agy::IDE)) {
        return "agy".to_string();
    }
    for (agent, tail) in SOURCES {
        if path.starts_with(&home.join(tail).to_string_lossy().to_string()) {
            return agent.to_string();
        }
    }
    "?".to_string()
}

/// The id its own agent wants back. Claude subagent logs resume their parent.
pub fn session_id(path: &str, agent: &str) -> String {
    let p = Path::new(path);
    let stem = p
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();
    let dir = |up: &Path| {
        up.file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string()
    };
    if p.parent()
        .and_then(Path::file_name)
        .is_some_and(|n| n == "subagents")
        && let Some(parent) = p.parent().and_then(Path::parent)
    {
        return dir(parent);
    }
    match agent {
        "opencode" => stem,
        // a hermes session is a row in a database, and its path is <db>#<id>
        "hermes" => hermes::id_of(path),
        "agy" => agy::id(p).unwrap_or(&stem).to_string(),
        // the id is inside the record: a pi filename truncates it at an underscore, and for
        // 8 of 1216 sessions here the filename uuid is not the one pi answers to
        "pi" => first_record(path).map_or(stem, |e| find_value(&e, "id")),
        // copilot names the session directory, not the events.jsonl inside it
        "copilot" => p.parent().map_or(stem, dir),
        _ => match UUID.find(&stem) {
            Some(found) => found.as_str().to_string(),
            None => stem,
        },
    }
}

/// Resolve IDs from session filenames and Pi headers before reading message bodies. -- PI/OpenAI
pub fn resolve_id(query: &str, agent: Option<&str>, sub: bool) -> Vec<String> {
    let mut index = MetadataIndex::load();
    let cached = index.exact_id(query, agent, sub);
    if !cached.is_empty() {
        return cached;
    }
    if let Some((mut rows, since)) = saved::load() {
        let known = rows.iter().map(|row| row.path.clone()).collect();
        rows.retain(|row| (sub || !row.sub) && agent.is_none_or(|agent| row.agent == agent));
        rows.retain(|row| row.id.starts_with(query));
        if !rows.iter().any(|row| row.id == query) {
            new_sessions(agent, sub, &known, since, |row| {
                if row.id.starts_with(query) {
                    rows.push(row);
                }
                true
            });
        }
        let exact = rows.iter().any(|row| row.id == query);
        rows.retain(|row| !exact || row.id == query);
        rows.retain(|row| row.path.contains('#') || Path::new(&row.path).exists());
        return rows.into_iter().map(|row| row.path).collect();
    }
    let mut matches: Vec<(String, String)> = Vec::new();
    let mut pi_paths = Vec::new();
    for (source, _) in SOURCES {
        if ["hermes", "agy"].contains(&source) || agent.is_some_and(|a| a != source) {
            continue;
        }
        let root = if source == "opencode" {
            store(source).join("session")
        } else {
            store(source)
        };
        let depth = match source {
            "codex" => 4,
            "gemini" => 3,
            _ => 2,
        };
        for path in scan::session_files(&root, depth) {
            let stem = path.file_stem().unwrap_or_default().to_string_lossy();
            if (source == "copilot" && stem != "events")
                || (source == "opencode" && !stem.starts_with("ses_"))
                || (["pi", "claude"].contains(&source)
                    && path.extension().is_none_or(|ext| ext != "jsonl"))
                || path.to_string_lossy().contains("/subagents/")
            {
                continue;
            }
            let path = path.to_string_lossy().into_owned();
            let id = if source == "pi" {
                pi_paths.push(path.clone());
                stem.split_once('_')
                    .map_or(stem.as_ref(), |(_, id)| id)
                    .to_string()
            } else {
                session_id(&path, source)
            };
            if !id.starts_with(query) {
                continue;
            }
            let id = session_id(&path, source);
            let child = match source {
                "pi" => UUID.find(&id).is_none(),
                "codex" => {
                    first_record(&path).is_some_and(|h| h.to_string().contains("\"subagent\""))
                }
                "opencode" => {
                    read_json(Path::new(&path)).is_some_and(|h| h.get("parentID").is_some())
                }
                _ => false,
            };
            if id.starts_with(query) && (sub || !child) {
                matches.push((id, path));
            }
        }
    }
    if agent.is_none_or(|a| a == "agy") {
        matches.extend(agy::paths().into_iter().filter_map(|path| {
            let id = agy::id(&path)?;
            if !id.starts_with(query) {
                return None;
            }
            let row = index.refresh(&path, "agy").into_iter().next()?;
            (sub || !row.sub).then_some((row.id, row.path))
        }));
    }
    if agent.is_none_or(|a| a == "hermes") {
        matches.extend(
            hermes::sessions()
                .into_iter()
                .filter(|row| (sub || !row.sub) && hermes::id_of(&row.path).starts_with(query))
                .map(|row| (hermes::id_of(&row.path), row.path)),
        );
    }
    if !matches.iter().any(|(id, _)| id == query)
        && (sub || !matches.is_empty() || query.bytes().all(|c| c.is_ascii_hexdigit() || c == b'-'))
    {
        for path in pi_paths {
            let id = session_id(&path, "pi");
            if id.starts_with(query) && (sub || UUID.find(&id).is_some()) {
                matches.push((id, path));
            }
        }
    }
    let exact = matches.iter().any(|(id, _)| id == query);
    let mut paths: Vec<String> = matches
        .into_iter()
        .filter(|(id, _)| !exact || id == query)
        .map(|(_, path)| path)
        .collect();
    paths.sort();
    paths.dedup();
    paths
}

pub fn looks_like_id(query: &str) -> bool {
    (query.len() >= 8
        && query.bytes().all(|c| c.is_ascii_hexdigit() || c == b'-')
        && query.bytes().take(8).all(|c| c.is_ascii_hexdigit()))
        || query.starts_with("ses_")
        || (query.len() >= 16
            && query.bytes().take(8).all(|c| c.is_ascii_digit())
            && query.as_bytes()[8] == b'_')
}

fn first_record(path: &str) -> Option<Value> {
    parse(
        std::io::BufRead::lines(std::io::BufReader::new(std::fs::File::open(path).ok()?))
            .next()?
            .ok()?
            .as_str(),
    )
}

pub fn resume_command(row: &Row) -> String {
    let Some((_, template)) = RESUME.iter().find(|(a, _)| *a == row.agent) else {
        return format!(
            "# {} has no resume command; transcript: {}",
            row.agent, row.path
        );
    };
    let id = if row.id.is_empty() {
        session_id(&row.path, &row.agent)
    } else {
        row.id.clone()
    };
    if row.agent == "agy" && (!UUID.is_match(&id) || id.len() != 36) {
        return format!(
            "# Antigravity session has no valid conversation ID: {}",
            row.path
        );
    }
    let cmd = template.replace("{sid}", &id);
    if row.cwd.is_empty() {
        return cmd;
    }
    if !Path::new(&row.cwd).exists() {
        // codex resumes by id from anywhere; claude, pi and opencode scope the lookup to the
        // directory, so for those this command is the proof that the session is stranded
        return format!("# the directory it ran in is gone: {}\n{cmd}", row.cwd);
    }
    format!("cd '{}' && {cmd}", row.cwd.replace('\'', "'\\''"))
}

/// The resume command for one transcript path, read fresh. The picker needs this: after a
/// reload its rows are new sessions the caller never scanned.
pub fn resume_for_path(hit: &str) -> String {
    let path = session_of(hit);
    let agent = agent_of(&path);
    if agent == "hermes" {
        let Some(row) = hermes::session_of(&path) else {
            return format!(
                "# hermes has no session {}, or its store could not be read",
                hermes::id_of(&path)
            );
        };
        return resume_command(&row);
    }
    if agent == "agy" && Path::new(&path).starts_with(home().join(agy::IDE)) {
        return format!(
            "# Open conversation {} in the Antigravity IDE",
            session_id(&path, &agent)
        );
    }
    let mut index = MetadataIndex::load();
    let row = index
        .refresh(Path::new(&path), &agent)
        .into_iter()
        .next()
        .unwrap_or(Row {
            path,
            agent,
            ..Row::default()
        });
    resume_command(&row)
}

/// An opencode hit is one shard; every shard names the session it belongs to.
pub fn session_of(hit: &str) -> String {
    let stem = Path::new(hit)
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();
    if agent_of(hit) != "opencode" || stem.starts_with("ses_") {
        return hit.to_string();
    }
    let id = read_json(Path::new(hit)).map_or(String::new(), |e| find_value(&e, "sessionID"));
    opencode_sessions()
        .get(&id)
        .cloned()
        .unwrap_or_else(|| hit.to_string())
}

/// (line number, text) of the first message that is not a harness preamble.
fn first_real(hits: &[scan::Hit]) -> (u64, String) {
    for hit in hits {
        let Some(entry) = parse(&hit.text) else {
            continue;
        };
        let said = texts(&entry).join(" ");
        if !said.trim().is_empty() && !is_junk(&said) {
            return (hit.line, said);
        }
    }
    (1, String::new())
}

pub(crate) fn read_json(path: &Path) -> Option<Value> {
    parse(&std::fs::read_to_string(path).ok()?)
}

// A complete tail rename is current; missing or lower-priority names need the full scan. -- PI/OpenAI
fn tail_title(path: &Path, agent: &str) -> Option<String> {
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let start = len.saturating_sub(64 * 1024);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    let raw = String::from_utf8_lossy(&bytes);
    let mut lines = raw.lines();
    if start != 0 {
        lines.next();
    }
    for line in lines.collect::<Vec<_>>().into_iter().rev() {
        let key = if agent == "pi" {
            "session_info"
        } else {
            "agent-name"
        };
        if !line.contains(key) {
            continue;
        }
        let Some(entry) = parse(line) else { continue };
        if entry.get("type").and_then(Value::as_str) != Some(key) {
            continue;
        }
        let field = if agent == "pi" { "name" } else { "agentName" };
        let name = find_value(&entry, field);
        if agent == "claude" {
            return (!name.is_empty()).then(|| clean(&name, 110));
        }
        if !name.is_empty() {
            return Some(clean(&name, 110));
        }
    }
    None
}

// Stop at the first real prompt rather than reading on to find four user records. -- PI/OpenAI
fn opening_hits(path: &Path, pattern: &regex::Regex) -> Vec<scan::Hit> {
    let Ok(file) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let mut hits = Vec::new();
    for (index, line) in BufReader::new(file).lines().enumerate() {
        let Ok(text) = line else { continue };
        if !pattern.is_match(&text) {
            continue;
        }
        hits.push(scan::Hit {
            line: index as u64 + 1,
            text,
        });
        if hits.len() == 4 || !first_real(&hits).1.is_empty() {
            break;
        }
    }
    hits
}

/// Fill in name and working directory from the session's own metadata. -- PI/OpenAI
fn name_sessions<F>(stores: &[(String, Vec<PathBuf>)], mut add: F)
where
    F: FnMut(&str, Found),
{
    let names = |pattern: &str, paths: &[PathBuf], max_count: usize| -> Hits {
        scan::search(
            pattern,
            paths,
            &Scan {
                literal: false,
                icase: false,
                globs: &JSONISH,
                max_count,
            },
        )
    };
    for (agent, paths) in stores {
        let found = NAME_PATTERNS.iter().find(|(a, _, _)| a == agent);
        if let Some((_, _, header)) = found.filter(|(_, _, h)| !h.is_empty()) {
            for (path, hits) in names(header, paths, 1) {
                let header = parse(&hits[0].text);
                let cwd = header
                    .as_ref()
                    .map_or(String::new(), |e| find_value(e, "cwd"));
                // codex records a run it started for itself like any other session.
                // pi records nothing, but its own sessions get a uuid, and only a program
                // passes --session-id, so a named pi session is one a tool started.
                let sub = hits[0].text.contains(r#""subagent""#)
                    || (agent == "pi"
                        && header.map_or(false, |e| UUID.find(&find_value(&e, "id")).is_none()));
                add(
                    &path,
                    Found {
                        cwd,
                        sub,
                        ..Found::default()
                    },
                );
            }
        }
        if let Some((_, pattern, _)) = found.filter(|(_, p, _)| !p.is_empty()) {
            let pattern = regex::Regex::new(pattern).expect("bad metadata pattern");
            for path in paths {
                let hits = opening_hits(path, &pattern);
                if hits.is_empty() {
                    continue;
                }
                let path = path.to_string_lossy();
                let (line, said) = first_real(&hits);
                let cwd = parse(&hits[0].text).map_or(String::new(), |e| find_value(&e, "cwd"));
                add(
                    &path,
                    Found {
                        cwd,
                        title: clean(&said, 110),
                        line,
                        ..Found::default()
                    },
                );
            }
        }
        let mut title_paths = Vec::new();
        if agent == "pi" || agent == "claude" {
            for path in paths {
                if path.is_file()
                    && let Some(title) = tail_title(path, agent)
                {
                    add(
                        &path.to_string_lossy(),
                        Found {
                            title,
                            force: true,
                            ..Found::default()
                        },
                    );
                } else {
                    title_paths.push(path.clone());
                }
            }
        }
        if agent == "claude" {
            // a name beats the first message. Each record is rewritten as the session goes
            // on and the old ones stay in the file, so the last of its kind is the live one.
            for (path, hits) in names(TITLES, &title_paths, usize::MAX) {
                let mut title = String::new();
                for field in TITLE_FIELDS {
                    let key = format!("\"{field}\"");
                    let Some(last) = hits.iter().rev().find(|h| h.text.contains(&key)) else {
                        continue;
                    };
                    let found = parse(&last.text).map_or(String::new(), |e| find_value(&e, field));
                    if !found.is_empty() {
                        title = found;
                    }
                }
                add(
                    &path,
                    Found {
                        title: clean(&title, 110),
                        force: true,
                        ..Found::default()
                    },
                );
            }
        }
        if agent == "pi" {
            // pi files its own name for a session as a record of its own, rewritten as the
            // session is renamed, so the last one is the live name
            for (path, hits) in names(r#""type":"session_info""#, &title_paths, usize::MAX) {
                let name = hits
                    .iter()
                    .rev()
                    .filter_map(|h| parse(&h.text))
                    .map(|e| find_value(&e, "name"))
                    .find(|n| !n.is_empty())
                    .unwrap_or_default();
                add(
                    &path,
                    Found {
                        title: clean(&name, 110),
                        force: true,
                        ..Found::default()
                    },
                );
            }
        }
        if agent == "opencode" {
            // its metadata file already holds a title, and names its parent if it has one
            for path in paths {
                let meta = read_json(path).unwrap_or(Value::Null);
                let cwd = meta.get("directory").and_then(Value::as_str).unwrap_or("");
                let title = meta.get("title").and_then(Value::as_str).unwrap_or("");
                add(
                    &path.to_string_lossy(),
                    Found {
                        cwd: cwd.to_string(),
                        title: clean(title, 110),
                        sub: meta.get("parentID").is_some(),
                        ..Found::default()
                    },
                );
            }
        }
        if agent == "gemini" {
            // one logs.json of prompts per project, no per-session split
            for path in paths.iter().filter(|p| p.ends_with("logs.json")) {
                let Some(Value::Array(log)) = read_json(path) else {
                    continue;
                };
                let first = log
                    .iter()
                    .filter_map(|e| e.get("message").and_then(Value::as_str))
                    .find(|m| !m.is_empty())
                    .unwrap_or("");
                let project = path.parent().and_then(Path::file_name).unwrap_or_default();
                add(
                    &path.to_string_lossy(),
                    Found {
                        cwd: project.to_string_lossy().into_owned(),
                        title: clean(first, 110),
                        ..Found::default()
                    },
                );
            }
        }
    }
}

/// The name you typed, where the transcript itself does not hold it. codex keeps a thread
/// name in its own index; a pi session you started with `--session-id <name>` is named by its
/// own file, and only a generated session gets a uuid there.
fn typed_names(rows: &mut [Row]) {
    for row in rows.iter_mut().filter(|r| r.agent == "pi") {
        let stem = Path::new(&row.path)
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy();
        let Some((_, id)) = stem.split_once('_') else {
            continue;
        };
        if UUID.find(id).is_none() {
            row.title = id.to_string();
        }
    }
    for row in rows.iter_mut().filter(|r| r.agent == "codex") {
        if let Some(name) = codex_title(&session_id(&row.path, "codex")) {
            row.title = name;
        }
    }
    for row in rows.iter_mut().filter(|r| r.agent == "agy") {
        if let Some(name) = agy::saved_title(Path::new(&row.path)) {
            row.title = name.clone();
        }
    }
}

fn codex_title(id: &str) -> Option<String> {
    static NAMES: std::sync::LazyLock<HashMap<String, String>> = std::sync::LazyLock::new(|| {
        std::fs::read_to_string(home().join(".codex/session_index.jsonl"))
            .unwrap_or_default()
            .lines()
            .filter_map(parse)
            .map(|e| (find_value(&e, "id"), find_value(&e, "thread_name")))
            .filter(|(id, name)| !id.is_empty() && !name.is_empty())
            .collect()
    });
    NAMES.get(id).map(|name| clean(name, 110))
}

/// Display only saved names: unlike search, never use a prompt or partial ID. -- PI/OpenAI
pub fn saved_title(session: &str, agent: Option<&str>) -> Option<String> {
    let (agent, key) = session
        .split_once(':')
        .filter(|(a, _)| SOURCES.iter().any(|(s, _)| s == a))
        .map_or((agent, session), |(a, key)| (Some(a), key));
    if key.contains('/') {
        let path = std::path::absolute(key).ok()?;
        let key = path.to_str()?;
        let kind = agent_of(key);
        let parent = std::path::Component::ParentDir;
        if agent.is_some_and(|a| a != kind) || path.components().any(|c| c == parent) {
            return None;
        }
        return match kind.as_str() {
            "agy" => agy::saved_title(&path).map(|s| clean(s, 110)),
            "hermes" => crate::stores::db_title("hermes", key.split_once('#')?.1),
            "codex" => codex_title(&session_id(key, "codex")),
            "pi" | "claude" | "opencode" if path.is_file() => {
                let row = indexed_row(key)?;
                (row.title != row.opening).then_some(row.title)
            }
            _ => None,
        };
    }
    // Database-backed agents don't need transcript discovery or message decoding.
    if key.is_empty() || (agent.is_none() && !looks_like_id(key)) {
        return None;
    }
    let agy_path = store("agy").join(format!("{key}.db"));
    let agent = agent.or_else(|| {
        if key.starts_with("ses_") {
            Some("opencode")
        } else if key.contains('_') {
            Some("hermes")
        } else if agy_path.is_file() {
            Some("agy")
        } else if codex_title(key).is_some() {
            Some("codex")
        } else {
            None
        }
    });
    match agent {
        Some("agy") => agy::saved_title(&agy_path).map(|s| clean(s, 110)),
        Some("codex") => codex_title(key),
        Some(a @ ("hermes" | "opencode")) => crate::stores::db_title(a, key),
        _ => {
            let paths = resolve_id(key, agent, true);
            let [hit] = paths.as_slice() else { return None };
            if session_id(hit, &agent_of(hit)) != key {
                return None;
            }
            saved_title(hit, agent)
        }
    }
}

pub(crate) fn standalone_metadata(path: &Path, agent: &str) -> Option<Row> {
    let mut rows = Rows::default();
    name_sessions(
        &[(agent.to_string(), vec![path.to_path_buf()])],
        |path, found| rows.add_name(path, found),
    );
    rows.into_vec().into_iter().next()
}

pub fn indexed_row(path: &str) -> Option<Row> {
    let agent = agent_of(path);
    let mut rows = if agent == "hermes" {
        hermes::session_of(path).into_iter().collect()
    } else {
        MetadataIndex::load().refresh(Path::new(path), &agent)
    };
    typed_names(&mut rows);
    rows.into_iter().next()
}

/// Each directory an agent keeps sessions in, and how many levels of it to read.
fn store_roots(agent: &str, sub: bool) -> Vec<(PathBuf, usize)> {
    let root = store(agent);
    match agent {
        "agy" => vec![(home().join(agy::CLI), 1), (home().join(agy::IDE), 1)],
        "opencode" => vec![(root.join("session"), 2)],
        "codex" => vec![(root, 4)],
        "gemini" => vec![(root, 3)],
        "claude" if sub => vec![(root, 4)],
        _ => vec![(root, 2)],
    }
}

fn is_session_file(agent: &str, path: &Path) -> bool {
    if agent == "agy" {
        return agy::id(path).is_some();
    }
    let extension = path.extension().unwrap_or_default();
    match agent {
        "pi" | "claude" => extension == "jsonl",
        "copilot" => path.ends_with("events.jsonl"),
        "opencode" => {
            extension == "json"
                && path.file_stem().unwrap_or_default().to_string_lossy().starts_with("ses_")
        }
        _ => extension == "json" || extension == "jsonl",
    }
}

fn session_files(agent: &str, sub: bool) -> Vec<PathBuf> {
    if agent == "agy" {
        return agy::paths();
    }
    store_roots(agent, sub)
        .into_iter()
        .flat_map(|(root, depth)| scan::session_files(&root, depth))
        .filter(|path| is_session_file(agent, path))
        .collect()
}

pub fn store_summary(agent: &str, sub: bool) -> String {
    let (count, latest) = if agent == "hermes" {
        let rows = hermes::sessions();
        (
            rows.len(),
            rows.iter().map(|row| row.mtime).reduce(f64::max),
        )
    } else {
        let paths = session_files(agent, sub);
        let modified = if agent == "agy" { agy::modified } else { mtime };
        (
            paths.len(),
            paths
                .iter()
                .map(|path| modified(&path.to_string_lossy()))
                .reduce(f64::max),
        )
    };
    let unit = match agent {
        "agy" | "hermes" => "session",
        _ => "file",
    };
    let plural = |n| if n == 1 { "" } else { "s" };
    let mut summary = format!("{count} {unit}{}", plural(count));
    if let Some(latest) = latest {
        summary.push_str(&format!("  |  Latest: {}", day(latest, "%Y-%m-%d %H:%M")));
    }
    summary
}

/// Fill in what the metadata index does not hold.
fn finished(mut rows: Vec<Row>, changed: f64) -> Vec<Row> {
    typed_names(&mut rows);
    for row in &mut rows {
        row.mtime = changed;
        if row.agent == "gemini" && row.cwd.is_empty() {
            let parts: Vec<_> = Path::new(&row.path).components().collect();
            if parts.len() >= 3 {
                row.cwd = parts[parts.len() - 3].as_os_str().to_string_lossy().to_string();
            }
        }
        if row.id.is_empty() {
            row.id = session_id(&row.path, &row.agent);
        }
    }
    rows
}

fn name_pattern(query: &str, regex: bool) -> Option<regex::Regex> {
    (!query.is_empty()).then(|| {
        let wanted = if regex { query.into() } else { regex::escape(query) };
        regex::RegexBuilder::new(&wanted)
            .case_insensitive(true)
            .build()
            .expect("bad query")
    })
}

fn name_matches(row: &Row, pattern: Option<&regex::Regex>) -> bool {
    pattern.is_none_or(|pattern| {
        [&row.id, &row.title, &row.cwd, &row.opening, &row.path]
            .into_iter()
            .any(|field| pattern.is_match(field))
    })
}

/// Sessions the saved list lacks. Adding a file changes its directory's time, so only the
/// directories changed since the list was made are read, newest first.
fn new_sessions(
    agent: Option<&str>,
    sub: bool,
    known: &HashSet<String>,
    since: SystemTime,
    mut send: impl FnMut(Row) -> bool,
) {
    let mut directories = Vec::new();
    for (source, _) in SOURCES {
        if source != "hermes" && agent.is_none_or(|a| a == source) {
            for (root, depth) in store_roots(source, sub) {
                let mut changed = Vec::new();
                scan::changed_directories(&root, depth, since, &mut changed);
                directories.extend(changed.into_iter().map(|(time, path)| (time, source, path)));
            }
        }
    }
    directories.sort_by(|a, b| b.0.cmp(&a.0));
    let mut cache = MetadataIndex::load();
    for (_, source, directory) in directories {
        let modified = if source == "agy" { agy::modified } else { mtime };
        let mut files: Vec<_> = scan::directory_files(&directory)
            .into_iter()
            .filter(|path| is_session_file(source, path))
            .filter(|path| !known.contains(path.to_string_lossy().as_ref()))
            .map(|path| (modified(&path.to_string_lossy()), path))
            .collect();
        files.sort_by(|a, b| b.0.total_cmp(&a.0));
        for (changed, path) in files {
            for row in finished(cache.refresh(&path, source), changed) {
                if (sub || !row.sub) && !send(row) {
                    return;
                }
            }
        }
    }
    if agent.is_none_or(|a| a == "hermes") {
        for row in hermes::sessions() {
            if (sub || !row.sub) && !known.contains(&row.path) && !send(row) {
                return;
            }
        }
    }
}

/// How many of the newest saved sessions are checked for new activity or a new name.
const RECHECKED: usize = 200;

/// Newest matches first: the saved list, plus sessions made since. Returns when that list was
/// made, or None after a full scan. `follow` keeps sending new sessions as they are found.
pub fn quick_names(
    query: &str,
    regex: bool,
    agent: Option<&str>,
    sub: bool,
    follow: bool,
    mut keep: impl FnMut(&Row) -> bool,
    mut send: impl FnMut(Row) -> bool,
) -> Option<SystemTime> {
    let Some((mut rows, since)) = saved::load() else {
        if std::env::var_os("ASF_FRESH").is_none() {
            eprintln!("asf: first run, scanning every session store");
            saved::refresh_in_background();
        }
        stream_names(query, regex, agent, sub, &AtomicBool::new(false), |row| {
            !keep(&row) || send(row)
        });
        return None;
    };
    if since.elapsed().unwrap_or_default().as_secs() >= 10 {
        saved::refresh_in_background();
    }

    let known = rows.iter().map(|row| row.path.clone()).collect();
    let (sender, receiver) = mpsc::channel();
    let recheck = sender.clone();
    let source = agent.map(str::to_owned);
    // not joined: a listing may finish first, and the process exit ends this
    std::thread::spawn(move || {
        new_sessions(source.as_deref(), sub, &known, since, |row| {
            sender.send(row).is_ok()
        });
    });

    let pattern = name_pattern(query, regex);
    rows.retain(|row| (sub || !row.sub) && agent.is_none_or(|agent| row.agent == agent));
    typed_names(&mut rows);
    let recent: Vec<_> = rows
        .iter()
        .filter(|row| row.agent != "hermes")
        .take(RECHECKED)
        .map(|row| (row.agent.clone(), row.path.clone(), row.mtime))
        .collect();
    std::thread::spawn(move || {
        let mut cache = MetadataIndex::load();
        for (agent, path, saved) in recent {
            let changed = if agent == "agy" { agy::modified(&path) } else { mtime(&path) };
            if changed > 0.0 && (changed - saved).abs() > 1e-3 {
                for row in finished(cache.refresh(Path::new(&path), &agent), changed) {
                    if recheck.send(row).is_err() {
                        return;
                    }
                }
            }
        }
    });
    let mut wanted = |row: &Row| name_matches(row, pattern.as_ref()) && keep(row);
    rows.retain(&mut wanted);
    let deadline = Instant::now() + saved::WAIT;
    while let Ok(row) = receiver.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        rows.retain(|old| old.path != row.path);
        if wanted(&row) {
            rows.push(row);
        }
    }
    rows.sort_by(|a, b| b.mtime.total_cmp(&a.mtime));
    let nothing_yet = rows.is_empty();
    let mut shown = HashSet::new();
    for row in rows {
        shown.insert(row.path.clone());
        if !send(row) {
            return Some(since);
        }
    }
    if follow || nothing_yet {
        for row in receiver {
            if wanted(&row) && shown.insert(row.path.clone()) && !send(row) {
                break;
            }
        }
    }
    Some(since)
}

pub fn stream_names(
    query: &str,
    regex: bool,
    agent: Option<&str>,
    sub: bool,
    stop: &AtomicBool,
    mut send: impl FnMut(Row) -> bool,
) {
    enum Candidate {
        File(String, PathBuf),
        Hermes(Row),
    }
    let mut cache = MetadataIndex::load();
    let pattern = name_pattern(query, regex);
    // each agy session is its own SQLite file, so reuse the saved row until that file changes
    let known: HashMap<String, Row> = saved::load()
        .filter(|_| agent.is_none_or(|a| a == "agy"))
        .map_or_else(HashMap::new, |(rows, _)| {
            rows.into_iter()
                .filter(|row| row.agent == "agy")
                .map(|row| (row.path.clone(), row))
                .collect()
        });
    let mut files: Vec<(f64, Candidate)> = SOURCES
        .iter()
        .filter(|(source, _)| *source != "hermes" && agent.is_none_or(|a| a == *source))
        .flat_map(|(source, _)| {
            let modified = if *source == "agy" {
                agy::modified
            } else {
                mtime
            };
            session_files(source, sub).into_iter().map(move |path| {
                (
                    modified(&path.to_string_lossy()),
                    Candidate::File(source.to_string(), path),
                )
            })
        })
        .collect();
    if agent.is_none_or(|a| a == "hermes") {
        files.extend(
            hermes::sessions()
                .into_iter()
                .map(|row| (row.mtime, Candidate::Hermes(row))),
        );
    }
    files.sort_by(|a, b| b.0.total_cmp(&a.0));
    for (changed, candidate) in files {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        let rows = match candidate {
            Candidate::File(source, path) => match known.get(path.to_string_lossy().as_ref()) {
                Some(row) if (row.mtime - changed).abs() < 1e-3 => vec![row.clone()],
                _ => cache.refresh(&path, &source),
            },
            Candidate::Hermes(row) => vec![row],
        };
        for row in finished(rows, changed) {
            if !sub && row.sub {
                continue;
            }
            if name_matches(&row, pattern.as_ref()) && !send(row) {
                return;
            }
        }
    }
}

pub fn day(mtime: f64, format: &str) -> String {
    jiff::Timestamp::from_second(mtime as i64)
        .expect("mtime out of range")
        .to_zoned(jiff::tz::TimeZone::system())
        .strftime(format)
        .to_string()
}

pub fn mtime(path: &str) -> f64 {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0.0, |d| d.as_secs_f64())
}

/// {session id: its metadata file}. opencode shards a session over thousands of files, and
/// every shard names its own sessionID.
fn opencode_sessions() -> HashMap<String, String> {
    scan::files_under(&store("opencode").join("session"), "ses_")
        .into_iter()
        .map(|p| {
            let stem = p
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();
            (stem, p.to_string_lossy().to_string())
        })
        .collect()
}

// Read only far enough to find the header or first user record. -- PI/OpenAI
fn recorded_cwd(path: &Path, opening: &regex::Regex, header: Option<&regex::Regex>) -> Option<String> {
    let file = std::fs::File::open(path).ok()?;
    for line in BufReader::new(file).lines().map_while(Result::ok) {
        let is_opening = opening.is_match(&line);
        if !is_opening && !header.is_some_and(|pattern| pattern.is_match(&line)) {
            continue;
        }
        let Some(entry) = parse(&line) else { continue };
        let cwd = find_value(&entry, "cwd");
        if is_opening || !cwd.is_empty() {
            return Some(cwd);
        }
    }
    None
}

fn scoped_session_files(
    agent: &str,
    sub: bool,
    cache: &MetadataIndex,
    in_cwd: &dyn Fn(&str) -> bool,
) -> Vec<PathBuf> {
    let files = session_files(agent, sub);
    if agent == "opencode" {
        return files
            .into_iter()
            .filter(|path| {
                cache.cached_cwd(path).map_or_else(
                    || {
                        read_json(path)
                            .is_some_and(|entry| entry["directory"].as_str().is_some_and(in_cwd))
                    },
                    in_cwd,
                )
            })
            .collect();
    }
    let (_, opening, header) = NAME_PATTERNS.iter().find(|(a, _, _)| *a == agent).unwrap();
    let opening = regex::Regex::new(opening).unwrap();
    let header = (!header.is_empty()).then(|| regex::Regex::new(header).unwrap());
    files
        .into_iter()
        .filter(|path| {
            // Legacy Gemini logs have a project hash, not a recorded working directory.
            !(agent == "gemini" && path.ends_with("logs.json"))
                && cache.cached_cwd(path).map_or_else(
                    || recorded_cwd(path, &opening, header.as_ref()).is_some_and(|cwd| in_cwd(&cwd)),
                    in_cwd,
                )
        })
        .collect()
}

fn content_files(path: PathBuf, agent: &str) -> Vec<PathBuf> {
    let mut files = Vec::new();
    if agent == "opencode" {
        for (message, parts) in opencode_messages(&path.to_string_lossy()) {
            files.push(message);
            files.extend(parts);
        }
    }
    files.push(path);
    files
}

// Collect paths before parsing any message bodies. -- PI/OpenAI
pub fn visit_transcripts(
    agent: Option<&str>,
    sub: bool,
    in_cwd: Option<&dyn Fn(&str) -> bool>,
    mut visit: impl FnMut(&Row) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let cache = MetadataIndex::load();
    let mut candidates = Vec::new();
    for (source, _) in SOURCES {
        if agent.is_some_and(|a| a != source) {
            continue;
        }
        if source == "hermes" || source == "agy" {
            let rows = if source == "hermes" {
                hermes::sessions()
            } else {
                agy::paths()
                    .into_iter()
                    .filter_map(|path| agy::session_metadata(path.to_str()?).ok())
                    .collect()
            };
            candidates.extend(rows.into_iter().filter(|row| {
                (sub || !row.sub) && in_cwd.is_none_or(|matches| matches(&row.cwd))
            }));
        } else {
            let files = in_cwd.map_or_else(
                || session_files(source, sub),
                |matches| scoped_session_files(source, sub, &cache, matches),
            );
            candidates.extend(files.into_iter().map(|file| {
                let path = file.to_string_lossy().into_owned();
                Row {
                    mtime: mtime(&path),
                    path,
                    agent: source.to_owned(),
                    title: cache.cached_row(&file).map_or_else(String::new, |row| row.title.clone()),
                    sub: file.components().any(|part| part.as_os_str() == "subagents"),
                    ..Row::default()
                }
            }));
        }
    }
    if !sub {
        mark_subagents(&mut candidates);
    }
    candidates.sort_by(|a, b| b.mtime.total_cmp(&a.mtime).then(a.path.cmp(&b.path)));
    for row in candidates.iter().filter(|row| sub || !row.sub) {
        visit(row)?;
    }
    Ok(())
}

/// One row per matching session, at its first hit.
pub fn search_content(
    query: &str,
    regex: bool,
    agent: Option<&str>,
    sub: bool,
    in_cwd: Option<&dyn Fn(&str) -> bool>,
) -> Vec<Row> {
    let roots: Vec<PathBuf> = SOURCES
        .iter()
        .filter(|(a, _)| {
            !["hermes", "agy", "copilot"].contains(a) && agent.is_none_or(|source| source == *a)
        })
        .map(|(a, _)| store(a))
        .collect();
    let mut globs = scan::CONTENT_GLOBS.to_vec();
    if !sub {
        globs.push("!**/subagents/**");
    }
    let scan = |paths: &[PathBuf], max_count: usize| -> Hits {
        scan::search(
            query,
            paths,
            &Scan {
                literal: !regex,
                icase: true,
                globs: &globs,
                max_count,
            },
        )
    };
    let mut hits = if let Some(in_cwd) = in_cwd {
        let cache = MetadataIndex::load();
        let paths: Vec<_> = SOURCES
            .iter()
            .filter(|(a, _)| {
                !["hermes", "agy"].contains(a) && agent.is_none_or(|source| source == *a)
            })
            .flat_map(|(a, _)| {
                scoped_session_files(a, sub, &cache, in_cwd)
                    .into_iter()
                    .flat_map(|path| content_files(path, a))
            })
            .collect();
        scan(&paths, 1)
    } else {
        scan(&roots, 1)
    };
    if in_cwd.is_none() && agent.is_none_or(|a| a == "copilot") {
        let events: Vec<_> = scan::session_files(&store("copilot"), 2)
            .into_iter()
            .filter(|p| p.ends_with("events.jsonl"))
            .collect();
        hits.extend(scan(&events, 1));
    }

    // where the only hit is harness-injected text, look deeper in those files alone
    let noisy: Vec<PathBuf> = hits
        .iter()
        .filter(|(_, h)| injected(&h[0].text, query))
        .map(|(p, _)| PathBuf::from(p))
        .collect();
    hits.extend(scan(&noisy, 6));

    // an opencode hit is one shard of a session; one more search tells us which session
    let shards: Vec<PathBuf> = hits
        .keys()
        .filter(|p| p.contains("/opencode/"))
        .map(PathBuf::from)
        .collect();
    let mut owner: HashMap<String, String> = HashMap::new();
    if !shards.is_empty() {
        let sessions = opencode_sessions();
        let found = scan::search(
            r#""sessionID""#,
            &shards,
            &Scan {
                literal: false,
                icase: false,
                globs: &[],
                max_count: 1,
            },
        );
        for (path, hits) in found {
            let session = SES
                .find(&hits[0].text)
                .and_then(|m| sessions.get(m.as_str()).cloned())
                .unwrap_or_else(|| path.clone());
            owner.insert(path, session);
        }
    }

    let mut rows = Rows::default();
    for (hit_path, hits) in &hits {
        // every hit in this file may be harness-injected text, not conversation
        let Some(real) = hits.iter().find(|h| !injected(&h.text, query)) else {
            continue;
        };
        let path = owner.get(hit_path).unwrap_or(hit_path).clone();
        if rows.by_path.contains_key(&path) {
            continue;
        }
        let row = rows.touch(&path);
        row.hit = hit_path.clone();
        row.raw = real.text.clone();
        row.line = real.line;
        row.mtime = mtime(hit_path);
    }
    let mut rows = rows.into_vec();
    let wanted = if regex {
        query.to_string()
    } else {
        regex::escape(query)
    };
    if let Ok(pattern) = regex::Regex::new(&format!("(?i){wanted}")) {
        if agent.is_none_or(|a| a == "hermes") {
            rows.extend(hermes::search_content(&pattern, query, in_cwd));
        }
        if agent.is_none_or(|a| a == "agy") {
            rows.extend(agy::search_content(&pattern, query, in_cwd));
        }
    }
    rows
}

/// Fill in the match text, the session name and the working directory. Only for the rows you
/// will show: a common word matches thousands of files, and this reads them.
pub fn hydrate(rows: &mut [Row], query: &str) {
    for row in rows.iter_mut() {
        if row.raw.is_empty() || !row.matched.is_empty() {
            continue;
        }
        let said = parse(&row.raw).map_or(String::new(), |e| texts(&e).join(" "));
        // a match inside a tool call is not in the speech, so fall back to the raw line
        let spoken = if query.is_empty() {
            !said.is_empty()
        } else {
            regex::Regex::new(&format!("(?i){}", regex::escape(query)))
                .is_ok_and(|re| re.is_match(&said))
        };
        row.matched = window(if spoken { &said } else { &row.raw }, query, 110);
    }

    let unnamed: Vec<usize> = rows
        .iter()
        .enumerate()
        .filter(|(_, r)| r.title.is_empty() && r.id.is_empty())
        .map(|(i, _)| i)
        .collect();
    if unnamed.is_empty() {
        return;
    }
    let mut by_agent: Vec<(String, Vec<PathBuf>)> = Vec::new();
    for &i in &unnamed {
        let agent = rows[i].agent.clone();
        match by_agent.iter_mut().find(|(a, _)| *a == agent) {
            Some((_, paths)) => paths.push(PathBuf::from(&rows[i].path)),
            None => by_agent.push((agent, vec![PathBuf::from(&rows[i].path)])),
        }
    }
    let mut named: HashMap<String, (String, String)> = HashMap::new();
    name_sessions(&by_agent, |path, found| {
        let entry = named.entry(path.to_string()).or_default();
        if entry.0.is_empty() {
            entry.0 = found.cwd;
        }
        if (found.force && !found.title.is_empty()) || entry.1.is_empty() {
            entry.1 = found.title;
        }
    });
    for row in rows.iter_mut() {
        let Some((cwd, title)) = named.get(&row.path) else {
            continue;
        };
        if row.cwd.is_empty() {
            row.cwd = cwd.clone();
        }
        if row.title.is_empty() {
            row.title = title.clone();
        }
    }
    typed_names(rows);
}

pub(crate) fn opencode_messages(session_json: &str) -> Vec<(PathBuf, Vec<PathBuf>)> {
    let root = store("opencode");
    let session = Path::new(session_json).file_stem().unwrap_or_default();
    let mut messages = scan::files_under(&root.join("message").join(session), "msg_");
    messages.sort();
    messages
        .into_iter()
        .map(|message| {
            let stem = message.file_stem().unwrap_or_default();
            let mut parts = scan::files_under(&root.join("part").join(stem), "prt_");
            parts.sort();
            (message, parts)
        })
        .collect()
}

/// Content hits need only the session header to decide whether to hide subagents. -- PI/OpenAI
pub fn mark_subagents(rows: &mut [Row]) {
    for row in rows.iter_mut().filter(|row| !row.sub) {
        row.sub = match row.agent.as_str() {
            "pi" => first_record(&row.path).is_some_and(|header| {
                header["type"] == "session" && !UUID.is_match(&find_value(&header, "id"))
            }),
            "codex" | "copilot" => first_record(&row.path)
                .is_some_and(|header| header.to_string().contains(r#""subagent""#)),
            "opencode" => read_json(Path::new(&row.path))
                .is_some_and(|header| header.get("parentID").is_some()),
            _ => false,
        };
    }
}

/// Where it ran, the files it named, the record that matched, then its first and last words.
pub fn preview(path: &str, at: u64) -> Result<String, String> {
    let agent = agent_of(path);
    let mut cwd = String::new();
    let mut title = String::new();
    let agy_preview = (agent == "agy")
        .then(|| agy::conversation(path, 0, Show::default()))
        .transpose()?;
    let mut at_time = mtime(path);
    if let Some((row, _)) = &agy_preview {
        cwd.clone_from(&row.cwd);
        title.clone_from(&row.title);
        at_time = row.mtime;
    } else if agent == "hermes" {
        if let Some(row) = hermes::session_of(path) {
            cwd = row.cwd;
            title = row.title;
            at_time = row.mtime;
        }
    } else {
        name_sessions(&[(agent.clone(), vec![PathBuf::from(path)])], |_, found| {
            if cwd.is_empty() {
                cwd = found.cwd;
            }
            if (found.force && !found.title.is_empty()) || title.is_empty() {
                title = found.title;
            }
        });
    }

    let raw = if agent == "agy" {
        String::new()
    } else {
        raw_text(path)
    };
    let files = files_named(&raw);
    let model = if agent == "hermes" {
        hermes::model_of(path)
    } else {
        model_used(&raw)
    };
    let label = |name: &str, value: String| format!("\x1b[2m{name:7}\x1b[0m{value}");
    let mut out = vec![
        label(
            "client",
            if model.is_empty() {
                agent.clone()
            } else {
                format!("{agent}  {model}")
            },
        ),
        label("date", day(at_time, "%Y-%m-%d %H:%M")),
        label("name", clean(&title, 200)),
        label(
            "dir",
            if cwd.is_empty() {
                path.to_string()
            } else {
                cwd.clone()
            },
        ),
    ];
    if !files.is_empty() {
        out.push(label("files", cut(&files.join(" "), 220)));
    }
    out.push(label(
        "file",
        path.replace(&home().to_string_lossy().to_string(), "~"),
    ));
    let messages = match agy_preview {
        Some((_, messages)) => messages,
        None => crate::transcript::messages(path, 0, Show::default())?,
    };
    let matched = if at == 0 {
        String::new()
    } else if agent == "agy" {
        let (_, hit) = agy::conversation(path, at, Show { tools: true, think: false })?;
        hit.first().map_or_else(String::new, crate::transcript::Message::markdown)
    } else {
        crate::transcript::read(
            path,
            crate::transcript::ReadOptions {
                at,
                ..Default::default()
            },
        )?
    };
    let said: Vec<_> = crate::transcript::deduplicate(messages)
        .iter()
        .map(crate::transcript::Message::markdown)
        .collect();
    if !matched.is_empty() && said.first() != Some(&matched) {
        let unit = if agent == "agy" { "step" } else { "line" };
        out.push(format!("--- match, {unit} {at} ---"));
        out.push(cut(&matched, 220));
    }
    out.push(String::new());
    out.extend(ends(&said, 1, 2).iter().map(|block| cut(block, 220)));
    Ok(out.join("\n"))
}

/// The whole session as text, whatever it is split over.
fn raw_text(path: &str) -> String {
    match Path::new(path)
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
    {
        // opencode keeps the tool calls and the model in its part shards, not the session file
        stem if stem.starts_with("ses_") => opencode_messages(path)
            .into_iter()
            .flat_map(|(message, parts)| std::iter::once(message).chain(parts))
            .filter_map(|p| std::fs::read_to_string(p).ok())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::from_utf8_lossy(&std::fs::read(path).unwrap_or_default()).into_owned(),
    }
}

/// The model the session last ran on. Every agent writes it on each turn, under its own
/// spelling, so the last one is the one you were on when you stopped.
fn model_used(raw: &str) -> String {
    MODEL_KEY
        .captures_iter(raw)
        .last()
        .map_or(String::new(), |found| found[1].to_string())
}

/// Files the session named in a tool call, read from the raw records: each agent has its own key.
fn files_named(raw: &str) -> Vec<String> {
    let mut seen: Vec<String> = Vec::new();
    for found in FILE_ARG.captures_iter(raw) {
        let name = &found[1];
        let short = name.rsplit('/').next().unwrap_or(name).to_string();
        if !short.is_empty() && !seen.contains(&short) {
            seen.push(short);
        }
    }
    seen.truncate(12);
    seen
}

/// The first `head` and last `tail` blocks, with a marker for the dropped middle. 0,0 is all.
fn ends(blocks: &[String], head: usize, tail: usize) -> Vec<String> {
    if head + tail == 0 || blocks.len() <= head + tail {
        return blocks.to_vec();
    }
    let mut kept: Vec<String> = blocks[..head].to_vec();
    kept.push(format!(
        "---\n\n... {} messages omitted ...\n\n---",
        blocks.len() - head - tail
    ));
    kept.extend_from_slice(&blocks[blocks.len() - tail..]);
    kept
}
