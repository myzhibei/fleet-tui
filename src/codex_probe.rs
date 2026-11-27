//! Recover an unbound resumed CLI without changing user input or starting a turn.
use std::{
    collections::HashMap,
    process::Command,
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

fn tmux(args: &[&str]) -> Option<String> {
    let out = Command::new("tmux").args(args).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

fn prompt(text: &str, cursor_y: usize, cursor_x: usize) -> Option<&str> {
    let line = text.lines().nth(cursor_y)?.trim_start();
    if cursor_x < 2 {
        return None;
    }
    line.strip_prefix('›').map(str::trim)
}
fn empty_input(text: &str, y: usize, x: usize) -> bool {
    if x != 2 || !matches!(prompt(text, y, x), Some("" | "Ask Codex to do anything")) {
        return false;
    }
    // Locate the actual footer at the bottom, not footer-shaped text in a draft.
    let lines: Vec<_> = text.lines().collect();
    let last = lines.iter().rposition(|l| !l.trim().is_empty());
    let mut end = lines.len();
    if let Some(i) = last.filter(|i| *i > y) {
        if lines[i].trim().starts_with("← for agents") && lines[i].contains("? for shortcuts") {
            end = i;
            if let Some(j) = (y + 1..i).rev().find(|j| !lines[*j].trim().is_empty()) {
                let fields: Vec<_> = lines[j].trim().split(" · ").collect();
                if fields.len() >= 2 && (fields[1].starts_with('/') || fields[1].starts_with('~')) {
                    end = j;
                }
            }
        }
    }
    lines[y + 1..end].iter().all(|line| line.trim().is_empty())
}

/// Parse the last complete status card, not arbitrary UUIDs in conversation text.
fn status_id(text: &str, cwd: &str) -> Option<String> {
    let lines: Vec<_> = text.lines().map(|s| s.trim().trim_start_matches(['│', '|']).trim()).collect();
    for i in (0..lines.len()).rev() {
        let Some(id) = lines[i].strip_prefix("Session:").map(str::trim) else {
            continue;
        };
        if id.len() != 36
            || !id.bytes().enumerate().all(|(i, b)| {
                if [8, 13, 18, 23].contains(&i) {
                    b == b'-'
                } else {
                    b.is_ascii_hexdigit()
                }
            })
        {
            continue;
        }
        let card = &lines[i.saturating_sub(16)..=i];
        let directory = card.iter().find_map(|l| l.strip_prefix("Directory:").map(str::trim));
        if directory == Some(cwd) && card.iter().any(|l| l.starts_with("Model:")) && card.iter().any(|l| l.starts_with("Model provider:")) {
            return Some(id.into());
        }
    }
    None
}
fn view(pane: &str) -> Option<(String, usize, usize)> {
    let meta = tmux(&[
        "display-message",
        "-p",
        "-t",
        pane,
        "#{session_attached}\t#{pane_in_mode}\t#{cursor_x}\t#{cursor_y}",
    ])?;
    let fields: Vec<_> = meta.trim().split('\t').collect();
    if fields.len() != 4 || fields[0] != "0" || fields[1] != "0" {
        return None;
    }
    Some((
        tmux(&["capture-pane", "-p", "-t", pane])?,
        fields[3].parse().ok()?,
        fields[2].parse().ok()?,
    ))
}
fn send_keys(pane: &str, root: u32, keys: &[&str]) -> Option<String> {
    if !pane
        .strip_prefix('%')
        .is_some_and(|s| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit()))
    {
        return None;
    }
    let condition = format!("#{{&&:#{{==:#{{session_attached}},0}},#{{&&:#{{==:#{{pane_in_mode}},0}},#{{==:#{{pane_pid}},{root}}}}}}}");
    let command = format!("send-keys -t {pane} {}", keys.join(" "));
    tmux(&["if-shell", "-F", "-t", pane, &condition, &command])
}

fn recover(pane: &str) {
    let Some(root) = tmux(&["display-message", "-p", "-t", pane, "#{pane_pid}"]).and_then(|s| s.trim().parse().ok()) else {
        return;
    };
    let ps = crate::procs();
    let Some(pid) = ps.agent(root).filter(|p| crate::codex::is_process(ps.args(*p))) else {
        return;
    };
    if !ps.args(pid).split_whitespace().any(|s| s == "resume") {
        return;
    }
    let Some(cwd) = tmux(&["display-message", "-p", "-t", pane, "#{pane_current_path}"]).map(|s| s.trim().to_string()) else {
        return;
    };
    let Some((text, y, x)) = view(pane) else { return };
    let Some(_lock) = crate::codex_store::probe_lock(pid) else { return };
    let before = tmux(&["capture-pane", "-p", "-t", pane, "-S", "-200"]).unwrap_or_default();
    let before_id = status_id(&before, &cwd);
    let before_count = before.lines().filter(|l| l.trim().starts_with("Session:")).count();
    if !empty_input(&text, y, x) {
        return;
    }
    // Recheck before typing so a newly attached client or draft aborts the probe.
    // The request never interrupts the model or clears pre-existing input.
    std::thread::sleep(Duration::from_millis(80));
    let Some((current, y2, x2)) = view(pane) else { return };
    if y2 != y || x2 != x || !empty_input(&current, y2, x2) {
        return;
    }
    if send_keys(pane, root, &["-l", "--", "/status"]).is_none() {
        return;
    }
    let _ = send_keys(pane, root, &["Enter"]);
    let mut entered_again = false;
    for _ in 0..30 {
        std::thread::sleep(Duration::from_millis(100));
        let Some((text, y, x)) = view(pane) else { return };
        let history = tmux(&["capture-pane", "-p", "-t", pane, "-S", "-200"]).unwrap_or_default();
        if let Some(id) = status_id(&history, &cwd) {
            let count = history.lines().filter(|l| l.trim().starts_with("Session:")).count();
            if before_id.as_ref() != Some(&id) || count > before_count {
                let _ = crate::codex_store::bind_status(pid, &cwd, &id);
                return;
            }
        }
        // Some Codex versions first accept the slash completion, then submit.
        if !entered_again && prompt(&text, y, x) == Some("/status") {
            let _ = send_keys(pane, root, &["Enter"]);
            entered_again = true;
        }
    }
    // Remove only our own unsubmitted command if the CLI did not process it.
    if let Some((text, y, x)) = view(pane) {
        if x == 9 && prompt(&text, y, x) == Some("/status") {
            let _ = send_keys(pane, root, &["BSpace", "BSpace", "BSpace", "BSpace", "BSpace", "BSpace", "BSpace"]);
        }
    }
}

static ATTEMPTS: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
pub fn forget_all() {
    if let Some(attempts) = ATTEMPTS.get() {
        if let Ok(mut m) = attempts.lock() {
            m.clear();
        }
    }
}
pub fn schedule(pane: &str) {
    if std::env::var("FLEET_CODEX_STATUS_PROBE").is_ok_and(|v| v == "0") {
        return;
    }
    let Ok(mut attempts) = ATTEMPTS.get_or_init(|| Mutex::new(HashMap::new())).lock() else {
        return;
    };
    if attempts.get(pane).is_some_and(|t| t.elapsed() < Duration::from_secs(60)) {
        return;
    }
    attempts.insert(pane.into(), Instant::now());
    let pane = pane.to_string();
    std::thread::spawn(move || recover(&pane));
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn status_card_requires_model_provider_directory_and_session() {
        let id = "00000000-0000-0000-0000-000000000001";
        let card = format!("Model: GPT\nModel provider: openai\nDirectory: /project\nSession: {id}\n");
        assert_eq!(status_id(&card, "/project"), Some(id.into()));
        assert_eq!(status_id(&card, "/other"), None);
        assert_eq!(status_id(&format!("Session: {id}"), "/project"), None);
    }
    #[test]
    fn only_empty_input_is_eligible() {
        assert!(empty_input("› Ask Codex to do anything", 0, 2));
        assert!(empty_input("› ", 0, 2));
        assert!(!empty_input("› my draft", 0, 10));
        assert!(!empty_input("› my draft", 0, 2));
        assert!(!empty_input("› /status", 0, 9));
        assert!(!empty_input("› \nexisting multiline draft", 0, 2));
    }
}
