//! Optional Codex rollout telemetry. Missing or ambiguous data stays unknown.
use crate::{parse_iso, Task, Usage};
use serde_json::Value;
use std::{
    collections::HashMap,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};

#[derive(Clone, Default)]
pub struct Data {
    pub model: String,
    pub needs_probe: bool,
    pub thread_id: String,
    pub task: String,
    pub provider: String,
    pub ctx: Option<u16>,
    pub last_response: Option<u64>,
    pub working: Option<bool>,
    pub ask: bool,
    pub last: String,
    pending_questions: Vec<String>,
    pub plan: Vec<Task>,
    pub quotas: Vec<Usage>,
    quota_at: Option<u64>,
    quota_resets: Vec<Option<u64>>,
}

pub fn is_process(args: &str) -> bool {
    let mut words = args.split_whitespace();
    let exe = words.next().unwrap_or("").rsplit('/').next().unwrap_or("");
    exe == "codex" || (exe == "node" && words.next().is_some_and(|p| p.ends_with("/codex") || p.ends_with("/codex.js")))
}

fn same_dir(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// Only associate files actually held open by this agent, with a matching cwd.
/// Never pick the newest transcript by directory: two agents can share a cwd.
fn rollout(pid: u32, cwd: &str) -> Option<PathBuf> {
    let mut paths: Vec<_> = std::fs::read_dir(format!("/proc/{pid}/fd"))
        .ok()?
        .flatten()
        .filter_map(|e| std::fs::read_link(e.path()).ok())
        .filter(|p| {
            p.file_name()
                .and_then(|x| x.to_str())
                .is_some_and(|n| n.starts_with("rollout-") && n.ends_with(".jsonl"))
        })
        .filter(|p| {
            let Ok(f) = std::fs::File::open(p) else { return false };
            let mut head = String::new();
            if std::io::BufRead::read_line(&mut std::io::BufReader::new(f.take(256 << 10)), &mut head).is_err() {
                return false;
            }
            let Some(v) = head.lines().next().and_then(|s| serde_json::from_str::<Value>(s).ok()) else {
                return false;
            };
            v["type"] == "session_meta" && v["payload"]["cwd"].as_str().is_some_and(|d| same_dir(Path::new(d), Path::new(cwd)))
        })
        .collect();
    paths.sort();
    paths.dedup();
    if paths.len() == 1 {
        paths.pop()
    } else {
        None
    }
}

impl Data {
    fn refresh_quota(&mut self) {
        for (q, reset) in self.quotas.iter_mut().zip(&self.quota_resets) {
            q.age = self.quota_at.map(|t| crate::now().saturating_sub(t));
            q.resets_in = reset.map(|t| t.saturating_sub(crate::now()));
        }
    }
}

type Memo = HashMap<PathBuf, (u64, std::time::SystemTime, Data)>;
thread_local! { static MEMO: std::cell::RefCell<Memo> = std::cell::RefCell::new(HashMap::new()); }

pub fn read(pid: u32, cwd: &str, args: &str) -> Option<Data> {
    let direct = rollout(pid, cwd);
    let binding = if direct.is_none() {
        crate::codex_store::lookup(pid, cwd, args)
    } else {
        None
    };
    let needs_probe = direct.is_none() && args.split_whitespace().any(|a| a == "resume");
    let path = direct.or_else(|| binding.as_ref().map(|b| b.path.clone()))?;
    let meta = std::fs::metadata(&path).ok()?;
    let (size, modified) = (meta.len(), meta.modified().ok()?);
    if let Some(mut d) = MEMO.with(|m| {
        m.borrow()
            .get(&path)
            .filter(|(s, t, _)| *s == size && *t == modified)
            .map(|(_, _, d)| d.clone())
    }) {
        d.needs_probe = needs_probe;
        d.refresh_quota();
        crate::codex_store::refresh_session(pid, &mut d);
        return Some(d);
    }
    let mut f = std::fs::File::open(&path).ok()?;
    let mut data = Data {
        needs_probe,
        ..Data::default()
    };
    if let Some(b) = binding {
        data.model = b.model;
        data.provider = b.provider;
        data.task = b.title;
    }
    let mut header = String::new();
    std::io::BufRead::read_line(&mut std::io::BufReader::new((&mut f).take(256 << 10)), &mut header).ok()?;
    if let Ok(v) = serde_json::from_str::<Value>(header.trim()) {
        apply(&mut data, &v);
    }
    let start = size.saturating_sub(2 << 20);
    f.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::new();
    f.take(2 << 20).read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);
    let mut lines = text.lines();
    if start > 0 {
        lines.next();
    } // first line may be truncated
    for line in lines {
        if let Ok(v) = serde_json::from_str::<Value>(line) {
            apply(&mut data, &v);
        }
    }
    crate::codex_store::refresh_session(pid, &mut data);
    MEMO.with(|m| {
        let mut m = m.borrow_mut();
        if m.len() > 256 {
            m.clear();
        }
        m.insert(path, (size, modified, data.clone()));
    });
    Some(data)
}

fn apply(d: &mut Data, v: &Value) {
    let p = &v["payload"];
    let timestamp = v["timestamp"].as_str().and_then(parse_iso);
    match v["type"].as_str().unwrap_or("") {
        "session_meta" => {
            if let Some(id) = p["id"].as_str().or_else(|| p["session_id"].as_str()) {
                d.thread_id = id.into();
            }
            if let Some(provider) = p["model_provider"].as_str() {
                d.provider = provider.into();
            }
            if let Some(m) = p["model"].as_str() {
                d.model = m.into();
            }
        }
        "turn_context" => {
            if let Some(m) = p["model"].as_str() {
                d.model = m.into();
            }
        }
        "event_msg" => {
            // Child turns in a shared rollout must not change the parent turn's state.
            let child = p["root_turn_id"].as_str().zip(p["turn_id"].as_str()).is_some_and(|(a, b)| a != b);
            if child {
                return;
            }
            match p["type"].as_str().unwrap_or("") {
                "task_started" | "turn_started" => {
                    d.working = Some(true);
                    d.ask = false;
                    d.pending_questions.clear();
                }
                "task_complete" | "turn_complete" => {
                    d.working = Some(false);
                    d.ask = false;
                    d.pending_questions.clear();
                    if let Some(text) = p["last_agent_message"].as_str() {
                        d.last = text
                            .lines()
                            .find(|s| !s.trim().is_empty())
                            .unwrap_or("")
                            .chars()
                            .take(200)
                            .collect();
                    }
                    d.last_response = timestamp.or(d.last_response);
                }
                "turn_aborted" => {
                    d.working = Some(false);
                    d.ask = false;
                    d.pending_questions.clear();
                }
                "agent_message" => d.last_response = timestamp.or(d.last_response),
                "token_count" => {
                    let info = &p["info"];
                    if let (Some(used), Some(window)) = (
                        info["last_token_usage"]["total_tokens"].as_u64(),
                        info["model_context_window"].as_u64(),
                    ) {
                        if let Some(percent) = used.saturating_mul(100).checked_div(window) {
                            d.ctx = Some(percent.min(100) as u16);
                        }
                    }
                    let limits = &p["rate_limits"];
                    let windows: Vec<_> = ["primary", "secondary"]
                        .iter()
                        .filter_map(|key| {
                            let q = &limits[key];
                            let pct = q["used_percent"].as_f64()?;
                            let minutes = q["window_minutes"].as_u64();
                            let label = match minutes {
                                Some(m) if m > 0 && m % 1440 == 0 => format!("Codex {}d quota", m / 1440),
                                Some(m) if m > 0 && m % 60 == 0 => format!("Codex {}h quota", m / 60),
                                Some(m) => format!("Codex {m}m quota"),
                                None => format!("Codex {key} quota"),
                            };
                            let reset = q["resets_at"].as_u64();
                            Some((
                                Usage {
                                    label,
                                    pct: Some(pct.clamp(0.0, 100.0)),
                                    resets_in: reset.map(|r| r.saturating_sub(crate::now())),
                                    age: timestamp.map(|t| crate::now().saturating_sub(t)),
                                },
                                reset,
                            ))
                        })
                        .collect();
                    if !windows.is_empty() {
                        d.quota_at = timestamp;
                        (d.quotas, d.quota_resets) = windows.into_iter().unzip();
                    }
                }
                _ => {}
            }
        }
        "response_item" => {
            if p["type"] == "function_call"
                && p["name"]
                    .as_str()
                    .is_some_and(|n| n == "request_user_input" || n.ends_with(".request_user_input"))
            {
                if let Some(id) = p["call_id"].as_str() {
                    d.pending_questions.push(id.into());
                    d.ask = true;
                }
            }
            if p["type"] == "function_call_output" {
                if let Some(id) = p["call_id"].as_str() {
                    d.pending_questions.retain(|q| q != id);
                    d.ask = !d.pending_questions.is_empty();
                }
            }
            if p["role"] == "assistant" {
                d.last_response = timestamp.or(d.last_response);
                if let Some(parts) = p["content"].as_array() {
                    if let Some(text) = parts.iter().find_map(|p| p["text"].as_str()) {
                        d.last = text
                            .lines()
                            .find(|s| !s.trim().is_empty())
                            .unwrap_or("")
                            .chars()
                            .take(200)
                            .collect();
                    }
                }
            }
            if p["type"] == "function_call"
                && p["name"]
                    .as_str()
                    .is_some_and(|n| n == "update_plan" || n.ends_with(".update_plan"))
            {
                if let Some(args) = p["arguments"].as_str().and_then(|s| serde_json::from_str::<Value>(s).ok()) {
                    if let Some(plan) = args["plan"].as_array() {
                        d.plan = plan
                            .iter()
                            .filter_map(|t| {
                                Some(Task {
                                    subject: t["step"].as_str()?.into(),
                                    status: t["status"].as_str().unwrap_or("pending").into(),
                                    active: String::new(),
                                })
                            })
                            .collect();
                    }
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn rollout_association_refuses_two_sessions_in_the_same_directory() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!("fleet-rollout-test-{}-{}", std::process::id(), crate::now()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut one = std::fs::File::create(dir.join("rollout-one.jsonl")).unwrap();
        let header = json!({"type":"session_meta","payload":{"cwd":dir}}).to_string();
        writeln!(one, "{header}").unwrap();
        writeln!(one, "{}", json!({"type":"turn_context","payload":{"model":"test-model"}})).unwrap();
        assert_eq!(
            read(std::process::id(), dir.to_str().unwrap(), "codex").unwrap().model,
            "test-model"
        );
        // Appending new records must invalidate the cached snapshot.
        writeln!(one, "{}", json!({"type":"event_msg","payload":{"type":"task_started"}})).unwrap();
        assert_eq!(
            read(std::process::id(), dir.to_str().unwrap(), "codex").unwrap().working,
            Some(true)
        );
        let mut two = std::fs::File::create(dir.join("rollout-two.jsonl")).unwrap();
        writeln!(two, "{header}").unwrap();
        assert!(read(std::process::id(), dir.to_str().unwrap(), "codex").is_none());
        drop(two);
        assert!(read(std::process::id(), "/a-different-project", "codex").is_none());
        drop(one);
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn context_is_last_request_usage_and_quota_has_its_real_window() {
        let mut d = Data::default();
        apply(
            &mut d,
            &json!({"type":"event_msg","timestamp":"2026-11-28T00:00:00Z","payload":{"type":"token_count","info":{"total_token_usage":{"total_tokens":9999999},"last_token_usage":{"total_tokens":25000},"model_context_window":100000},"rate_limits":{"primary":{"used_percent":42,"window_minutes":10080}}}}),
        );
        assert_eq!(d.ctx, Some(25));
        assert_eq!(d.quotas[0].label, "Codex 7d quota");
    }
    #[test]
    fn preserves_both_quota_windows_and_refreshes_timers() {
        let mut d = Data::default();
        apply(
            &mut d,
            &json!({"type":"event_msg","timestamp":"2026-11-28T00:00:00Z","payload":{
            "type":"token_count","rate_limits":{
                "primary":{"used_percent":20,"window_minutes":300,"resets_at":2000000000_u64},
                "secondary":{"used_percent":75,"window_minutes":10080,"resets_at":2100000000_u64}
            }}}),
        );
        assert_eq!(d.quotas.len(), 2);
        assert_eq!(d.quotas[0].label, "Codex 5h quota");
        assert_eq!(d.quotas[1].label, "Codex 7d quota");
        assert_eq!(d.quotas[1].pct, Some(75.0));
        d.refresh_quota();
        assert_eq!(d.quotas[1].resets_in, Some(2100000000_u64.saturating_sub(crate::now())));
        apply(
            &mut d,
            &json!({"type":"event_msg","payload":{"type":"token_count","rate_limits":null}}),
        );
        assert_eq!(d.quotas.len(), 2); // missing data does not invent a fresh quota
    }
    #[test]
    fn third_party_provider_with_null_limits_does_not_invent_a_quota() {
        let mut d = Data::default();
        apply(&mut d, &json!({"type":"session_meta","payload":{"model_provider":"aios_qwen"}}));
        apply(
            &mut d,
            &json!({"type":"event_msg","payload":{"type":"token_count","rate_limits":{"primary":null,"secondary":null}}}),
        );
        assert_eq!(d.provider, "aios_qwen");
        assert!(d.quotas.is_empty());
    }
    #[test]
    fn ask_requires_an_unanswered_structured_call_not_message_text() {
        let mut d = Data::default();
        apply(&mut d, &json!({"type":"event_msg","payload":{"type":"task_started"}}));
        apply(
            &mut d,
            &json!({"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"text":"Would you like to run? 25% left. esc to interrupt"}]}}),
        );
        assert!(!d.ask);
        assert_eq!(d.working, Some(true));
        assert!(d.quotas.is_empty());
        apply(
            &mut d,
            &json!({"type":"response_item","payload":{"type":"function_call","name":"functions.request_user_input","call_id":"question"}}),
        );
        assert!(d.ask);
        apply(
            &mut d,
            &json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"question","output":"answered"}}),
        );
        assert!(!d.ask);
        apply(&mut d, &json!({"type":"event_msg","payload":{"type":"task_complete"}}));
        assert_eq!(d.working, Some(false));
    }
    #[test]
    fn lifecycle_plan_and_malformed_records() {
        let mut d = Data::default();
        apply(
            &mut d,
            &json!({"type":"event_msg","payload":{"type":"task_started","turn_id":"a","root_turn_id":"a"}}),
        );
        apply(
            &mut d,
            &json!({"type":"event_msg","payload":{"type":"task_complete","turn_id":"b","root_turn_id":"a"}}),
        );
        assert_eq!(d.working, Some(true));
        apply(
            &mut d,
            &json!({"type":"response_item","payload":{"type":"function_call","name":"functions.update_plan","arguments":"{\"plan\":[{\"step\":\"Build\",\"status\":\"in_progress\"}]}"}}),
        );
        assert_eq!(d.plan[0].subject, "Build");
        apply(&mut d, &json!({"type":"event_msg","payload":{"type":"token_count","info":null}}));
        assert_eq!(d.ctx, None);
        apply(&mut d, &json!({"type":"event_msg","payload":{"type":"turn_aborted"}}));
        assert_eq!(d.working, Some(false));
    }
    #[test]
    fn recognizes_native_and_npm_wrapper_without_matching_prompts() {
        assert!(is_process("/opt/codex/bin/codex"));
        assert!(is_process("node /usr/bin/codex"));
        assert!(!is_process("node server.js codex"));
    }
}
