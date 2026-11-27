//! Read-only Codex SQLite lookup plus a PID/start-time scoped Fleet binding file.
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use std::{
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

pub struct Binding {
    pub path: PathBuf,
    pub model: String,
    pub provider: String,
    pub title: String,
}

fn database(path: &Path) -> Option<Connection> {
    let c = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX).ok()?;
    c.busy_timeout(std::time::Duration::from_millis(100)).ok()?;
    Some(c)
}

fn process_start(pid: u32) -> Option<(u64, u64)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let ticks = stat.rsplit_once(')')?.1.split_whitespace().nth(19)?.parse::<u64>().ok()?;
    let boot = std::fs::read_to_string("/proc/stat")
        .ok()?
        .lines()
        .find_map(|l| l.strip_prefix("btime ")?.parse::<u64>().ok())?;
    // CLK_TCK is 100 on Linux procfs, independent of kernel CONFIG_HZ.
    Some((ticks, boot + ticks / 100))
}

fn find_home(pid: u32) -> Option<PathBuf> {
    // Idle frontends can close every DB descriptor. Their original environment
    // still identifies the same home and lets us recover the persisted binding.
    if let Some(home) = std::fs::read_dir(format!("/proc/{pid}/fd"))
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| std::fs::read_link(e.path()).ok())
        .find(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("state_") && n.ends_with(".sqlite"))
        })
        .and_then(|p| p.parent().map(Path::to_path_buf))
    {
        return Some(home);
    }
    let env = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
    let get = |key: &[u8]| {
        env.split(|b| *b == 0).find_map(|entry| {
            let i = entry.iter().position(|b| *b == b'=')?;
            (entry[..i] == *key).then(|| <std::ffi::OsString as std::os::unix::ffi::OsStringExt>::from_vec(entry[i + 1..].to_vec()))
        })
    };
    let home = get(b"CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| get(b"HOME").map(|p| PathBuf::from(p).join(".codex")))?;
    let home = if home.is_absolute() {
        home
    } else {
        std::fs::read_link(format!("/proc/{pid}/cwd")).ok()?.join(home)
    };
    home.is_dir().then_some(home)
}

fn valid_path(home: &Path, path: &Path) -> bool {
    let Some(root) = home.join("sessions").canonicalize().ok() else {
        return false;
    };
    path.canonicalize()
        .is_ok_and(|p| p.starts_with(root) && p.extension().is_some_and(|e| e == "jsonl"))
}

fn thread_name(c: &Connection, id: &str) -> Option<String> {
    // Newer Codex stores its generated/renamed name separately from the initial
    // prompt title. Older databases may have only the title column.
    c.query_row(
        "SELECT COALESCE(NULLIF(TRIM(name),''),title,'') FROM threads WHERE id=?1",
        [id],
        |r| r.get(0),
    )
    .or_else(|_| c.query_row("SELECT title FROM threads WHERE id=?1", [id], |r| r.get(0)))
    .ok()
}

fn thread(c: &Connection, home: &Path, id: &str) -> Option<Binding> {
    let b = c
        .query_row(
            "SELECT rollout_path,model,model_provider,title FROM threads WHERE id=?1 AND archived=0",
            [id],
            |r| {
                Ok(Binding {
                    path: PathBuf::from(r.get::<_, String>(0)?),
                    model: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    provider: r.get(2)?,
                    title: r.get(3)?,
                })
            },
        )
        .ok()?;
    let mut b = b;
    if let Some(name) = thread_name(c, id) {
        b.title = name;
    }
    valid_path(home, &b.path).then_some(b)
}

/// A bootstrap only accepts one new thread within the CLI startup interval,
/// never the most recently updated conversation. Resume/picker commands skip it.
fn new_thread(c: &Connection, cwd: &str, started: u64) -> Option<String> {
    let mut q = c
        .prepare("SELECT id FROM threads WHERE cwd=?1 AND archived=0 AND created_at BETWEEN ?2 AND ?3 LIMIT 2")
        .ok()?;
    let ids: Vec<String> = q
        .query_map(rusqlite::params![cwd, started.saturating_sub(1), started + 5], |r| r.get(0))
        .ok()?
        .filter_map(Result::ok)
        .collect();
    (ids.len() == 1).then(|| ids[0].clone())
}

pub fn lookup(pid: u32, cwd: &str, args: &str) -> Option<Binding> {
    let (ticks, started) = process_start(pid)?;
    let home = find_home(pid)?;
    let db = std::fs::read_dir(&home)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("state_") && n.ends_with(".sqlite"))
        })
        .max()?;
    let c = database(&db)?;
    let registry = home.join("fleet-bindings");
    let file = registry.join(format!("{pid}-{ticks}.json"));
    // An explicit process-scoped thread ID from Codex's own log DB takes priority.
    let logs = std::fs::read_dir(&home)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("logs_") && n.ends_with(".sqlite"))
        })
        .max();
    let logged = logs.and_then(|p| database(&p)).and_then(|log| {
        log.query_row(
            "SELECT thread_id FROM logs WHERE process_uuid LIKE ?1 AND ts>=?2 AND thread_id IS NOT NULL ORDER BY id DESC LIMIT 1",
            rusqlite::params![format!("pid:{pid}:%"), started],
            |r| r.get::<_, String>(0),
        )
        .ok()
    });
    let saved_record = std::fs::read_to_string(&file)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok());
    let saved = saved_record.as_ref().and_then(|v| v["thread_id"].as_str()).map(str::to_string);
    let verified = saved_record.as_ref().is_some_and(|v| v["source"] == "status");
    // Read argv boundaries: a UUID mentioned in a prompt is not a resume target.
    let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
    let argv: Vec<_> = cmdline.split(|b| *b == 0).collect();
    let explicit = argv
        .windows(2)
        .find(|w| w[0] == b"resume" || w[0] == b"fork")
        .and_then(|w| std::str::from_utf8(w[1]).ok())
        .filter(|id| {
            id.len() == 36
                && id.bytes().enumerate().all(|(i, b)| {
                    if [8, 13, 18, 23].contains(&i) {
                        b == b'-'
                    } else {
                        b.is_ascii_hexdigit()
                    }
                })
        })
        .map(str::to_string);
    let id = (if verified { saved.clone() } else { None })
        .or(logged)
        .or(explicit)
        .or(saved)
        .or_else(|| {
            if args.split_whitespace().any(|a| matches!(a, "resume" | "fork" | "--remote")) {
                return None;
            }
            // Refuse overlapping CLI startups in the same cwd.
            for entry in std::fs::read_dir("/proc").ok()?.flatten() {
                let Some(other) = entry.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
                    continue;
                };
                if other == pid
                    || std::fs::read_to_string(entry.path().join("comm"))
                        .ok()
                        .is_none_or(|s| s.trim() != "codex")
                {
                    continue;
                }
                if std::fs::read_link(entry.path().join("cwd"))
                    .ok()
                    .is_some_and(|p| p == Path::new(cwd))
                    && process_start(other).is_some_and(|(_, t)| t.abs_diff(started) <= 6)
                {
                    return None;
                }
            }
            new_thread(&c, cwd, started)
        })?;
    let binding = thread(&c, &home, &id)?;
    if !verified {
        let _ = save_binding(&home, pid, ticks, &id, &binding, false);
    }
    Some(binding)
}

fn save_binding(home: &Path, pid: u32, ticks: u64, id: &str, binding: &Binding, verified: bool) -> std::io::Result<()> {
    let registry = home.join("fleet-bindings");
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&registry)?;
    let tmp = registry.join(format!(".{pid}-{ticks}-{}.tmp", std::process::id()));
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
    let result = (|| {
        let record = serde_json::json!({"thread_id":id,"pid":pid,"start_ticks":ticks,"rollout_path":binding.path,"source":if verified {"status"} else {"process"}});
        write!(f, "{record}")?;
        std::fs::rename(&tmp, registry.join(format!("{pid}-{ticks}.json")))
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Kernel-held lock prevents two dashboards from typing into one pane at once.
pub fn probe_lock(pid: u32) -> Option<std::fs::File> {
    let (ticks, _) = process_start(pid)?;
    let dir = find_home(pid)?.join("fleet-bindings");
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir).ok()?;
    let f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(dir.join(format!(".status-{pid}-{ticks}.lock")))
        .ok()?;
    f.try_lock().ok()?;
    Some(f)
}

/// Persist an exact ID obtained from Codex's own status card, never a cwd guess.
pub fn bind_status(pid: u32, cwd: &str, id: &str) -> bool {
    let Some((ticks, _)) = process_start(pid) else { return false };
    let Some(home) = find_home(pid) else { return false };
    let Some(path) = std::fs::read_dir(&home)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("state_") && n.ends_with(".sqlite"))
        })
        .max()
    else {
        return false;
    };
    let Some(c) = database(&path) else { return false };
    let matches = c
        .query_row("SELECT cwd FROM threads WHERE id=?1 AND archived=0", [id], |r| {
            r.get::<_, String>(0)
        })
        .ok()
        .is_some_and(|d| matches!((Path::new(&d).canonicalize(),Path::new(cwd).canonicalize()),(Ok(a),Ok(b)) if a==b));
    if !matches {
        return false;
    }
    let Some(binding) = thread(&c, &home, id) else { return false };
    process_start(pid).is_some_and(|(now, _)| now == ticks) && save_binding(&home, pid, ticks, id, &binding, true).is_ok()
}

/// Modern Codex maintains the active turn projection separately from the rollout.
/// This remains available when a long tool result pushes lifecycle events out of
/// the bounded transcript tail.
pub fn refresh_session(pid: u32, data: &mut crate::codex::Data) {
    if data.thread_id.is_empty() {
        return;
    }
    let Some(home) = find_home(pid) else { return };
    if let Some(path) = std::fs::read_dir(&home)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("state_") && n.ends_with(".sqlite"))
        })
        .max()
    {
        if let Some(name) = database(&path).and_then(|c| thread_name(&c, &data.thread_id)) {
            data.task = name;
        }
    }
    let Some(path) = std::fs::read_dir(home)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("thread_history_") && n.ends_with(".sqlite"))
        })
        .max()
    else {
        return;
    };
    let Some(c) = database(&path) else { return };
    let row=c.query_row("SELECT status,completed_at FROM thread_turns WHERE thread_id=?1 AND (root_turn_id IS NULL OR root_turn_id=turn_id) ORDER BY rollout_ordinal DESC LIMIT 1",[&data.thread_id],|r|Ok((r.get::<_,String>(0)?,r.get::<_,Option<u64>>(1)?)));
    if let Ok((status, completed)) = row {
        match status.as_str() {
            "inProgress" | "in_progress" => data.working = Some(true),
            "completed" | "interrupted" | "failed" => {
                data.working = Some(false);
                data.ask = false;
                data.last_response = completed.or(data.last_response);
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn session_name_precedes_prompt_title_and_supports_old_databases() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE threads(id TEXT,name TEXT,title TEXT); INSERT INTO threads VALUES('a','Generated name','Original prompt'),('b','  ','Fallback title');").unwrap();
        assert_eq!(thread_name(&c, "a"), Some("Generated name".into()));
        assert_eq!(thread_name(&c, "b"), Some("Fallback title".into()));
        c.execute_batch("DROP TABLE threads; CREATE TABLE threads(id TEXT,title TEXT); INSERT INTO threads VALUES('old','Legacy title');")
            .unwrap();
        assert_eq!(thread_name(&c, "old"), Some("Legacy title".into()));
    }
    #[test]
    fn startup_binding_never_chooses_latest_or_ambiguous_thread() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE threads(id TEXT,cwd TEXT,archived INTEGER,created_at INTEGER); INSERT INTO threads VALUES('old','/project',0,10),('new','/project',0,101);").unwrap();
        assert_eq!(new_thread(&c, "/project", 100), Some("new".into()));
        assert_eq!(new_thread(&c, "/other", 100), None);
        c.execute("INSERT INTO threads VALUES('parallel','/project',0,102)", []).unwrap();
        assert_eq!(new_thread(&c, "/project", 100), None);
    }
}
