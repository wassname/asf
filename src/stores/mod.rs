pub mod agy;
pub mod hermes;

use std::path::Path;
use std::process::Command;

pub fn db_title(agent: &str, id: &str) -> Option<String> {
    use crate::sessions::home;
    use std::path::PathBuf;
    let dir = |var, default| {
        std::env::var_os(var)
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home().join(default))
    };
    let (db, table) = match agent {
        "opencode" => (
            dir("XDG_DATA_HOME", ".local/share").join("opencode/opencode.db"),
            "session",
        ),
        "hermes" => (dir("HERMES_HOME", ".hermes").join("state.db"), "sessions"),
        _ => return None,
    };
    if !db.is_file() {
        return None;
    }
    let id = id.replace('\'', "''");
    let sql = format!("SELECT title FROM {table} WHERE id = '{id}'");
    match query::<serde_json::Value>(&db, &sql) {
        Ok(rows) => Some(crate::record::clean(rows.first()?["title"].as_str()?, 110)),
        Err(e) => {
            eprintln!("asf: {e}");
            None
        }
    }
}

pub fn query<T: serde::de::DeserializeOwned>(path: &Path, sql: &str) -> Result<Vec<T>, String> {
    let out = Command::new("sqlite3")
        .args([
            "-init",
            "/dev/null",
            "-readonly",
            "-batch",
            "-cmd",
            ".timeout 1000",
            "-json",
        ])
        .arg(path)
        .arg(sql)
        .output()
        .map_err(|err| format!("{}: sqlite3: {err}", path.display()))?;
    if !out.status.success() {
        return Err(format!(
            "{}: {}",
            path.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    if out.stdout.is_empty() {
        return Ok(Vec::new());
    }
    serde_json::from_slice(&out.stdout)
        .map_err(|err| format!("{}: invalid SQLite output: {err}", path.display()))
}
