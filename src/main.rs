//! asf: find a past coding-agent session by its name, or by anything said inside it.
//!
//!     asf                      pick a session in a terminal; print help when piped
//!     asf -n 20                the newest sessions
//!     asf steer                sessions whose NAME matches (default)
//!     asf -c "staging dir"     sessions whose TRANSCRIPT matches, assistant text included
//!     asf -i steer             pick one in skim; enter prints the resume command
//!     asf --read 019ffeb2      that session as markdown, by the id its resume command shows
//!     asf --paths -c steer     just the transcript paths, for piping
//!

mod grep;
mod metadata;
mod pick;
mod record;
mod saved;
mod scan;
mod sessions;
mod stores;
mod transcript;

use clap::{Parser, ValueEnum};
use sessions::{Row, SOURCES};
use std::cell::RefCell;
use std::collections::HashMap;
use std::io::{BufReader, BufWriter, Cursor, IsTerminal, Write};
use std::os::unix::net::UnixStream;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::AtomicBool;
use stores::{agy, hermes};

#[derive(Clone, Copy, ValueEnum)]
enum Role {
    User,
    Assistant,
    Tool,
}

impl Role {
    fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::Tool => "tool",
        }
    }
}

const EXAMPLES: &str = "\
Find a session:
  asf                        pick one (in a terminal; prints these examples when piped)
  asf -n 20                  the newest sessions
  asf --since 24h            sessions active in the last day; also 7d or 2026-12-25
  asf --cwd .                sessions from this directory
  asf lucid                  sessions whose name, project or first message says lucid
  asf -c \"staging dir\"       sessions whose transcript says it (slower)

Read one, by name, id, id prefix or transcript path:
  asf -r lucid --tail 40     the newest match as markdown, last 40 messages
  asf -r 019ffeb2 --role user    user messages only, including those before compaction
  asf -r 019ffeb2 --after 42     only messages numbered after #42 (cursor for follow-ups)
  asf -p lucid               one-screen preview
  asf -u lucid               the command that reopens it

Search or dump messages across sessions:
  asf grep --cwd . --role user -B1 -A1 \"staging dir\"    matching messages and their neighbors
  asf --cwd . --paths -n 999 | xargs -d '\\n' -I{} asf -r {} --role user --jsonl
                             every user message from this directory, as JSONL for jq
";

const NOTES: &str = "\
-n limits matches; put the session name in the query.

Name search matches cached IDs, names, working directories, paths, and opening messages.
Results are newest-first, limited by -n. Sessions can share an exact name.
Read/preview/resume selects the newest match. Queries ignore case; --re uses a regex.
Name search uses a saved list plus any new sessions, and refreshes that list in the background,
so a rename in Pi or Claude can take one search to appear. --fresh scans every store now.
The first run has no list and must scan.
Content search, -c, still scans full transcripts, including assistant and tool messages.

A name is whichever the agent kept: the one you typed (claude /rename, a codex thread name,
a pi --session-id), then the one its UI shows, then your opening message. Where a session was
renamed part way through, this is the name it ended with.

Subagent sessions are hidden unless you use --sub.
Pi sessions with non-UUID IDs are treated as subagents; renaming a session does not hide it.

Read your current Pi transcript when you need exact earlier wording, decisions, or context:
`asf -r \"$PI_INTERCOM_SESSION_ID\" --tail 40`.

-r/--read exports the session as Markdown with headings like `## user #42`.
`asf -r SESSION --around 42` reads that message and its neighbors, and `--after 42` reads only
messages after #42 (exiting 0 with no output when nothing new arrived). --tools
and --think put the tool calls and the reasoning back, a line each; --head and --tail cut it.
--role user, assistant, or tool filters records before --head and --tail. --role tool enables
--tools: it selects tool records, while --tools also retains tool details in user and assistant
records. SESSION is the id in the resume command asf just printed you, which is also the id your
agent shows. `asf -u lucid` says `codex resume 019ffeb2-9c72-7ad0`, so `asf -r 019ffeb2` or
`asf -p 019ffeb2` reads that same session back. A transcript path works too, and so does nothing
at all, which takes the newest session the query matched: `asf lucid -r`.

The picker prints its own keys. README.md and RESEARCH_JOURNAL.md have the rest.";

#[derive(Parser)]
#[command(
    name = "asf",
    about = "Find a past coding-agent session by name, or by anything said inside it",
    args_conflicts_with_subcommands = true,
    after_help = format!("{EXAMPLES}\n{NOTES}")
)]
struct Args {
    #[command(subcommand)]
    command: Option<Command>,
    /// words to look for. With only flags, e.g. -n 20, lists the newest sessions.
    query: Vec<String>,
    /// search the whole transcript, not the name
    #[arg(short, long)]
    content: bool,
    /// refresh all session metadata without searching
    #[arg(long)]
    refresh: bool,
    #[arg(long, hide = true, requires = "refresh")]
    background: bool,
    /// scan every session store now instead of using the saved list
    #[arg(long)]
    fresh: bool,
    /// treat the query as a regular expression, not a phrase
    #[arg(long = "re")]
    regex: bool,
    /// choose one in skim, print its resume command
    #[arg(short = 'i', long = "pick")]
    pick: bool,
    /// only this agent
    #[arg(short, long)]
    agent: Option<String>,
    /// include subagent sessions
    #[arg(long)]
    sub: bool,
    /// maximum matches; name search stops here, content search limits output only
    #[arg(short = 'n', long, default_value_t = 20)]
    limit: usize,
    /// print transcript paths only
    #[arg(long)]
    paths: bool,
    /// the tab separated rows the picker gets, for checking
    #[arg(long)]
    rows: bool,
    #[arg(long, hide = true)]
    stream_rows: bool,
    /// print a session as markdown. Nothing given: the newest session the query matched
    #[arg(short = 'r', long, value_name = "SESSION", num_args = 0..=1, default_missing_value = "")]
    read: Option<String>,
    /// one screen about a session: where it ran, its model, files it named, first and last words
    #[arg(short = 'p', long, value_name = "SESSION", num_args = 0..=1, default_missing_value = "")]
    preview: Option<String>,
    /// print the command that reopens a session
    #[arg(short = 'u', long, value_name = "SESSION", num_args = 0..=1, default_missing_value = "")]
    resume: Option<String>,
    /// with --read, keep only user, assistant, or tool records; --role tool also enables --tools
    #[arg(long, value_enum, requires = "read")]
    role: Option<Role>,
    /// with --read, emit normalized messages as JSONL for jq or other tools
    #[arg(long, requires = "read")]
    jsonl: bool,
    /// sessions last active at or after this time (24h, 7d, a local date, or RFC3339); with --read, its messages
    #[arg(long, value_parser = parse_time)]
    since: Option<jiff::Timestamp>,
    /// sessions last active at or before this time; with --read, its messages
    #[arg(long, value_parser = parse_time)]
    until: Option<jiff::Timestamp>,
    /// only sessions from this exact directory; relative paths resolve from here
    #[arg(long, value_parser = normalize_path)]
    cwd: Option<PathBuf>,
    /// with --read, only the first N messages
    #[arg(long, default_value_t = 0)]
    head: usize,
    /// with --read, only the last N messages
    #[arg(long, default_value_t = 0)]
    tail: usize,
    /// with --read, keep the tool calls and their results, a line each
    #[arg(long)]
    tools: bool,
    /// with --read, keep the reasoning blocks, quoted
    #[arg(long)]
    think: bool,
    /// with --read or --preview, the record on that line
    #[arg(long, default_value_t = 0)]
    line: u64,
    /// with --read, only messages numbered strictly after N (the #N in headings)
    #[arg(long, value_name = "N", requires = "read", conflicts_with_all = ["line", "around"])]
    after: Option<u64>,
    /// show message N and the visible message before and after it
    #[arg(long, value_name = "N", requires = "read", conflicts_with_all = ["role", "since", "until", "head", "tail", "line", "after", "jsonl"], value_parser = clap::value_parser!(u64).range(1..))]
    around: Option<u64>,
}

#[derive(clap::Subcommand)]
enum Command {
    /// Show matching messages and their source locations.
    Grep(grep::Args),
    /// Print one saved title per exact ID or path, blank if unnamed. Prefix IDs with e.g. agy: for direct lookup.
    Title {
        #[arg(required = true)]
        sessions: Vec<String>,
    },
}

fn parse_time(value: &str) -> Result<jiff::Timestamp, String> {
    transcript::time_bound(value, jiff::Timestamp::now())
}

fn normalize_path(value: &str) -> Result<PathBuf, String> {
    let absolute = std::path::absolute(value).map_err(|error| error.to_string())?;
    let mut normalized = PathBuf::new();
    for part in absolute.components() {
        match part {
            Component::ParentDir => {
                normalized.pop();
            }
            Component::CurDir => {}
            _ => normalized.push(part.as_os_str()),
        }
    }
    Ok(normalized.canonicalize().unwrap_or(normalized))
}

fn matches_directory(recorded: &str, cwd: &Path) -> bool {
    Path::new(recorded).is_absolute() && normalize_path(recorded).is_ok_and(|path| path == cwd)
}

fn matches_cwd(row: &Row, cwd: Option<&Path>) -> bool {
    cwd.is_none_or(|cwd| matches_directory(&row.cwd, cwd))
}

/// matches_cwd, resolving each recorded directory once.
fn in_directory(cwd: Option<&Path>) -> impl FnMut(&Row) -> bool {
    let mut checked: HashMap<String, bool> = HashMap::new();
    move |row| {
        cwd.is_none_or(|cwd| {
            *checked
                .entry(row.cwd.clone())
                .or_insert_with(|| matches_directory(&row.cwd, cwd))
        })
    }
}

fn path_matches_cwd(path: &str, cwd: Option<&Path>) -> bool {
    cwd.is_none_or(|cwd| {
        sessions::indexed_row(path).is_some_and(|row| matches_cwd(&row, Some(cwd)))
    })
}

fn picker_filters(args: &Args) -> String {
    let mut filters = String::new();
    if args.sub {
        filters.push_str(" --sub");
    }
    if let Some(cwd) = &args.cwd {
        filters.push_str(&format!(
            " --cwd '{}'",
            cwd.to_string_lossy().replace('\'', "'\\''")
        ));
    }
    for (flag, time) in [("since", args.since), ("until", args.until)] {
        if let Some(time) = time {
            filters.push_str(&format!(" --{flag} {time}"));
        }
    }
    filters
}

/// --since and --until pick sessions, except with --read, where they pick messages.
fn in_window(args: &Args) -> impl Fn(&Row) -> bool + use<> {
    let seconds = |time: Option<jiff::Timestamp>| {
        time.filter(|_| args.read.is_none())
            .map(|time| time.as_millisecond() as f64 / 1e3)
    };
    let (since, until) = (seconds(args.since), seconds(args.until));
    move |row| since.is_none_or(|t| row.mtime >= t) && until.is_none_or(|t| row.mtime <= t)
}

fn project(row: &Row) -> String {
    if !row.cwd.is_empty() {
        return Path::new(&row.cwd)
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
    }
    let parent = Path::new(&row.path)
        .parent()
        .and_then(Path::file_name)
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let chars: Vec<char> = parent.chars().collect();
    chars[chars.len().saturating_sub(24)..].iter().collect()
}

fn or_dash(text: &str, width: usize) -> String {
    let short = record::cut(text, width);
    if short.is_empty() {
        "-".to_string()
    } else {
        short
    }
}

/// The column beside the name: why the row matched, or what you opened the session with.
fn said(row: &Row) -> &str {
    if !row.matched.is_empty() {
        return &row.matched;
    }
    // a name replaced the opening message in the title, so there is room to show both
    if row.opening != row.title {
        &row.opening
    } else {
        ""
    }
}

fn table(rows: &[Row], content: bool) -> String {
    let home = sessions::home().to_string_lossy().into_owned();
    let matched = rows.iter().any(|r| !said(r).is_empty());
    let mut head: Vec<String> = ["when", "agent", "project", "name"]
        .iter()
        .map(|h| h.to_string())
        .collect();
    if matched {
        head.push(if content { "match" } else { "opening" }.to_string());
    }
    head.push("file".to_string());

    let body: Vec<Vec<String>> = rows
        .iter()
        .map(|r| {
            let mut cells = vec![
                sessions::day(r.mtime, "%Y-%m-%d %H:%M"),
                r.agent.clone(),
                record::cut(&project(r), 20),
                or_dash(&r.title, 60),
            ];
            if matched {
                cells.push(or_dash(said(r), 60));
            }
            cells.push(r.path.replace(&home, "~"));
            cells
        })
        .collect();

    let widths: Vec<usize> = (0..head.len())
        .map(|i| {
            std::iter::once(&head)
                .chain(body.iter())
                .map(|row| row[i].chars().count())
                .max()
                .unwrap_or(0)
        })
        .collect();
    let pad = |cell: &str, width: usize| {
        format!(
            "{cell}{}",
            " ".repeat(width.saturating_sub(cell.chars().count()))
        )
    };
    let row_line = |cells: &Vec<String>| {
        let padded: Vec<String> = cells.iter().zip(&widths).map(|(c, w)| pad(c, *w)).collect();
        format!("| {} |", padded.join(" | "))
    };

    let mut lines = vec![
        row_line(&head),
        format!(
            "|{}|",
            widths
                .iter()
                .map(|w| "-".repeat(w + 2))
                .collect::<Vec<_>>()
                .join("|")
        ),
    ];
    lines.extend(body.iter().map(row_line));
    lines.join("\n")
}

/// One padded block for the eye, then the path and line for the preview and for resuming.
fn rows_tsv(rows: &[Row]) -> String {
    rows.iter()
        .map(|r| {
            let cells = [
                sessions::day(r.mtime, "%Y-%m-%d %H:%M"),
                r.agent.clone(),
                project(r),
                or_dash(&r.title, 60),
                or_dash(said(r), 70),
            ];
            let shown: Vec<String> = cells
                .iter()
                .zip(pick::COLUMNS)
                .map(|(cell, (_, width))| format!("{:width$}", record::cut(cell, width)))
                .collect();
            format!(
                "{}\t{}\t{}",
                shown.join(" "),
                if r.hit.is_empty() { &r.path } else { &r.hit },
                r.line
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn stream_rows(
    query: &str,
    regex: bool,
    agent: Option<&str>,
    sub: bool,
    mut keep: impl FnMut(&Row) -> bool,
    output: impl Write,
) {
    let mut writer = BufWriter::new(output);
    let mut count = 0;
    sessions::quick_names(query, regex, agent, sub, true, &mut keep, |row| {
        count += 1;
        count <= pick::ROWS
            && writeln!(writer, "{}", rows_tsv(&[row])).is_ok()
            && writer.flush().is_ok()
    });
}

/// Whichever of --read/--preview/--resume was asked for, against one transcript.
fn one(args: &Args, path: &str) -> ! {
    let absolute;
    let path = if sessions::agent_of(path) == "hermes" && path.contains('#') {
        path
    } else {
        let file = std::path::absolute(path).expect("cannot resolve session path");
        absolute = agy::db_for_brain_log(&file).unwrap_or(file);
        absolute.to_str().expect("session path is not UTF-8")
    };
    let session = sessions::session_of(path);
    let at = if session == path { args.line } else { 0 };
    let path = session.as_str();
    if !path_matches_cwd(path, args.cwd.as_deref()) {
        eprintln!("asf: session does not match --cwd: {path}");
        std::process::exit(1);
    }
    if sessions::agent_of(path) == "agy" && agy::id(Path::new(path)).is_none() {
        eprintln!("asf: expected a native Antigravity <id>.db session, not {path}");
        std::process::exit(1);
    }
    let out = if args.read.is_some() {
        let show = record::Show {
            tools: args.tools || matches!(args.role, Some(Role::Tool)),
            think: args.think,
        };
        transcript::read(
            path,
            transcript::ReadOptions {
                head: args.head,
                tail: args.tail,
                at,
                after: args.after,
                around: args.around,
                show,
                role: args.role.map(Role::as_str),
                since: args.since,
                until: args.until,
                jsonl: args.jsonl,
            },
        )
        .unwrap_or_else(|error| {
            eprintln!("asf: {error}");
            std::process::exit(1);
        })
    } else if args.preview.is_some() {
        sessions::preview(path, at).unwrap_or_else(|error| {
            eprintln!("asf: {error}");
            std::process::exit(1);
        })
    } else {
        sessions::resume_for_path(path)
    };
    if out.trim().is_empty() {
        let filtered = args.role.is_some()
            || args.since.is_some()
            || args.until.is_some()
            || args.after.is_some();
        if args.read.is_some() && sessions::agent_of(path) == "agy" {
            if !filtered && at == 0 {
                match agy::has_steps(path) {
                    Ok(false) => eprintln!("asf: empty Agy conversation (no saved steps): {path}"),
                    Ok(true) if !args.tools => eprintln!("asf: no visible chat; use --tools to include Agy activity: {path}"),
                    Ok(true) => eprintln!("asf: no visible messages for these export options: {path}"),
                    Err(error) => { eprintln!("asf: {error}"); std::process::exit(1); }
                }
            }
            std::process::exit(0);
        }
        if args.jsonl || (args.read.is_some() && filtered) {
            std::process::exit(0);
        }
        eprintln!("asf: no session records in {path}");
        std::process::exit(1);
    }
    println!("{out}");
    std::process::exit(0);
}

fn main() {
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) }; // let `| head` close the pipe quietly
    let mut args = Args::parse();
    if std::env::args_os().len() == 1 {
        // skim would hang an agent or a pipe, so only a person at a terminal gets the picker
        if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
            args.pick = true;
        } else {
            println!("asf: find and read past coding-agent sessions\n\n{EXAMPLES}\nasf --help lists every flag.");
            return;
        }
    }
    match args.command {
        Some(Command::Grep(args)) => std::process::exit(grep::run(args)),
        Some(Command::Title { sessions }) => {
            for session in sessions {
                let title = sessions::saved_title(&session, args.agent.as_deref());
                println!("{}", title.unwrap_or_default());
            }
            return;
        }
        None => {}
    }
    if args.fresh {
        // the picker reruns asf, so its children need this too
        unsafe { std::env::set_var("ASF_FRESH", "1") };
    }
    if args
        .since
        .zip(args.until)
        .is_some_and(|(since, until)| since > until)
    {
        eprintln!("asf: --since must not be after --until");
        std::process::exit(2);
    }
    if let Some(agent) = &args.agent {
        if !SOURCES.iter().any(|(a, _)| a == agent) {
            eprintln!("asf: no such agent {agent:?}");
            std::process::exit(2);
        }
    }

    if args.refresh {
        let lock = saved::lock();
        if args.background && lock.is_none() {
            return;
        }
        let began = std::time::SystemTime::now();
        let mut rows = Vec::new();
        sessions::stream_names("", false, None, true, &AtomicBool::new(false), |row| {
            rows.push(row);
            true
        });
        saved::save(&rows, began).expect("cannot save asf session list");
        let count = rows
            .iter()
            .filter(|row| args.sub || !row.sub)
            .filter(|row| args.agent.as_ref().is_none_or(|agent| &row.agent == agent))
            .filter(|row| matches_cwd(row, args.cwd.as_deref()))
            .count();
        println!("Refreshed metadata for {count} sessions.");
        return;
    }

    // a path given outright needs no scan; an empty one means "resolve it from the query"
    let one_of = [
        args.read.as_deref(),
        args.preview.as_deref(),
        args.resume.as_deref(),
    ];
    let wants_one = one_of.iter().any(|f| f.is_some());
    let given = one_of.into_iter().flatten().find(|p| !p.is_empty());
    // a hermes session is <db>#<id>, which is no file on disk
    if let Some(path) = given.filter(|p| Path::new(p).exists() || p.contains('#')) {
        one(&args, path);
    }
    // a missing path would fall through to the search below and scan every transcript for it
    if let Some(p) =
        given.filter(|p| p.contains('/') || p.ends_with(".jsonl") || p.ends_with(".json"))
    {
        eprintln!("asf: no such session file: {p}");
        std::process::exit(2);
    }

    // Resolve IDs before name search reads the transcript stores. -- PI/OpenAI
    let mut query = args.query.join(" ");
    if let Some(id) = given {
        if !query.is_empty() {
            eprintln!("asf: give a query or a session, not both: {query:?} and {id:?}");
            std::process::exit(2);
        }
        if !args.content && !args.regex {
            let paths: Vec<String> = sessions::resolve_id(id, args.agent.as_deref(), args.sub)
                .into_iter()
                .filter(|path| path_matches_cwd(path, args.cwd.as_deref()))
                .collect();
            match paths.as_slice() {
                [path] => {
                    eprintln!("asf: session {path}");
                    one(&args, path);
                }
                [] if sessions::looks_like_id(id) => {
                    eprintln!("asf: no such session id: {id}");
                    std::process::exit(1);
                }
                [] => {}
                _ => {
                    eprintln!("asf: ambiguous session id {id:?}:\n{}", paths.join("\n"));
                    std::process::exit(2);
                }
            }
        }
        query = id.to_string();
    }
    if (args.pick || args.stream_rows) && !args.content {
        if args.regex
            && let Err(err) = regex::Regex::new(&format!("(?i){query}"))
        {
            eprintln!("asf: bad pattern {query:?}: {err}");
            std::process::exit(1);
        }
        let in_time = in_window(&args);
        if args.stream_rows {
            let mut in_cwd = in_directory(args.cwd.as_deref());
            stream_rows(
                &query,
                args.regex,
                args.agent.as_deref(),
                args.sub,
                |row| in_time(row) && in_cwd(row),
                std::io::stdout().lock(),
            );
            return;
        }
        let (reader, writer) = UnixStream::pair().expect("cannot open picker stream");
        let worker_query = query.clone();
        let worker_agent = args.agent.clone();
        let sub = args.sub;
        let regex = args.regex;
        let cwd = args.cwd.clone();
        std::thread::spawn(move || {
            let mut in_cwd = in_directory(cwd.as_deref());
            stream_rows(
                &worker_query,
                regex,
                worker_agent.as_deref(),
                sub,
                |row| in_time(row) && in_cwd(row),
                writer,
            );
        });
        let filters = picker_filters(&args);
        pick::pick(
            Box::new(BufReader::new(reader)),
            &filters,
            &query,
            args.agent.as_deref(),
            false,
            args.sub,
        );
        return;
    }
    let mut name_search_stopped = false;
    let mut rows = if args.content && !query.is_empty() {
        let checked = RefCell::new(HashMap::new());
        let in_cwd = args.cwd.as_deref().map(|cwd| {
            move |recorded: &str| {
                *checked
                    .borrow_mut()
                    .entry(recorded.to_owned())
                    .or_insert_with(|| matches_directory(recorded, cwd))
            }
        });
        sessions::search_content(
            &query,
            args.regex,
            args.agent.as_deref(),
            args.sub,
            in_cwd.as_ref().map(|f| f as &dyn Fn(&str) -> bool),
        )
    } else if !args.regex && sessions::looks_like_id(&query) {
        sessions::resolve_id(&query, args.agent.as_deref(), args.sub)
            .into_iter()
            .filter_map(|path| sessions::indexed_row(&path))
            .collect()
    } else {
        if args.regex
            && let Err(err) = regex::Regex::new(&format!("(?i){query}"))
        {
            eprintln!("asf: bad pattern {query:?}: {err}");
            std::process::exit(1);
        }
        let limit = if wants_one { 1 } else { args.limit };
        let mut rows = Vec::new();
        if limit > 0 {
            let in_time = in_window(&args);
            let mut in_cwd = in_directory(args.cwd.as_deref());
            let since = sessions::quick_names(
                &query,
                args.regex,
                args.agent.as_deref(),
                args.sub,
                false,
                |row| in_time(row) && in_cwd(row),
                |row| {
                    rows.push(row);
                    name_search_stopped = rows.len() >= limit;
                    !name_search_stopped
                },
            );
            if let Some(age) = since.and_then(|since| since.elapsed().ok())
                && (age.as_secs() >= 60 || rows.is_empty())
            {
                eprintln!(
                    "asf: searched the list from {}s ago plus new sessions, and is refreshing it; --fresh scans everything now",
                    age.as_secs()
                );
            }
        }
        rows
    };

    if let Some(agent) = &args.agent {
        rows.retain(|r| &r.agent == agent);
    }
    if args.cwd.is_some() && (!args.content || query.is_empty()) {
        rows.retain(|row| matches_cwd(row, args.cwd.as_deref()));
    }
    if !args.sub {
        if args.content {
            sessions::mark_subagents(&mut rows); // name mode marked them as it read the headers
        }
        rows.retain(|r| !r.sub);
    }
    rows.retain(in_window(&args));
    rows.sort_by(|a, b| b.mtime.total_cmp(&a.mtime));

    let total = rows.len();
    if wants_one {
        let Some(row) = rows.first() else {
            eprintln!("asf: nothing matched {query:?}");
            std::process::exit(1);
        };
        let action = if args.read.is_some() {
            "reading"
        } else if args.preview.is_some() {
            "previewing"
        } else {
            "resuming"
        };
        let shown = total.min(3);
        let selection = if name_search_stopped {
            "the newest match (older sessions not searched)".to_string()
        } else if total == 1 {
            "the only match".to_string()
        } else {
            format!("the newest of {total} matches (top {shown} shown)")
        };
        eprintln!(
            "asf: {action} {selection}:\n{}",
            table(&rows[..shown], args.content)
        );
        one(&args, &row.path.clone());
    }
    if args.pick {
        rows.truncate(pick::ROWS);
        sessions::hydrate(&mut rows, &query);
        // the picker reruns me for its transcript search, so it needs the same filters back
        let filters = picker_filters(&args);
        pick::pick(
            Box::new(Cursor::new(rows_tsv(&rows))),
            &filters,
            &query,
            args.agent.as_deref(),
            args.content,
            args.sub,
        );
    } else if args.rows {
        rows.truncate(args.limit);
        if !rows.is_empty() {
            sessions::hydrate(&mut rows, &query);
            println!("{}", rows_tsv(&rows));
        }
    } else if args.paths {
        rows.truncate(args.limit);
        let paths: Vec<String> = rows.iter().map(|r| r.path.clone()).collect();
        println!("{}", paths.join("\n"));
    } else if total > 0 {
        rows.truncate(args.limit);
        sessions::hydrate(&mut rows, &query);
        println!("{}", table(&rows, args.content));
        if name_search_stopped {
            println!(
                "\nshowing the newest {} matches (search stopped at --limit)",
                rows.len()
            );
        } else {
            println!(
                "\n{total} sessions matched, showing {}",
                total.min(args.limit)
            );
        }
    } else {
        println!("nothing matched");
    }
}
