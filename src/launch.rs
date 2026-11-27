//! Resolve supported agent names while preserving shell aliases and functions.
use std::{
    ffi::{OsStr, OsString},
    io,
    os::unix::fs::PermissionsExt,
    process::Command,
};

pub fn supported(command: &OsStr) -> bool {
    command.to_str().is_some_and(|s| {
        (s.starts_with("codex") || s.starts_with("claude"))
            && s.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.'))
    })
}

pub fn resolve(command: &OsStr) -> io::Result<Vec<OsString>> {
    if !supported(command) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a command beginning with codex or claude",
        ));
    }
    let shell = std::env::var_os("SHELL").unwrap_or_else(|| "/bin/bash".into());
    let shell_name = std::path::Path::new(&shell).file_name().and_then(|x| x.to_str());
    let probe = match shell_name {
        Some("bash") => Some("case \"$(type -t -- \"$1\")\" in alias|function) printf fleet-shell-command;; esac"),
        Some("zsh") => Some("if (( $+aliases[$1] || $+functions[$1] )); then printf fleet-shell-command; fi"),
        _ => None,
    };
    if let Some(probe) = probe {
        let output = Command::new(&shell).args(["-ic", probe, "fleet-resolve"]).arg(command).output();
        if output.is_ok_and(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).ends_with("fleet-shell-command")) {
            // Only the validated command name enters shell syntax. User arguments
            // remain positional parameters, so quoting and metacharacters survive.
            let script = format!("{} \"$@\"", command.to_string_lossy());
            return Ok(vec![shell, "-ic".into(), script.into(), "fleet-agent".into()]);
        }
    }
    let executable = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|p| p.join(command))
        .find(|p| p.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0))
        .and_then(|p| p.canonicalize().ok())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "{} is not installed or not in PATH (and no shell alias/function was found)",
                    command.to_string_lossy()
                ),
            )
        })?;
    Ok(vec![
        "/bin/sh".into(),
        "-c".into(),
        "exec \"$@\"".into(),
        "fleet-agent".into(),
        executable.into_os_string(),
    ])
}

/// Transfer the caller's environment over a private socket, not process arguments
/// or tmux's long-lived server environment. The pane keeps its tmux identity.
pub struct Environment {
    dir: std::path::PathBuf,
    listener: std::os::unix::net::UnixListener,
}
impl Environment {
    pub fn new() -> io::Result<Self> {
        use std::os::unix::fs::DirBuilderExt;
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("fleet-env-{}-{stamp}", std::process::id()));
        std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
        match std::os::unix::net::UnixListener::bind(dir.join("env.sock")) {
            Ok(listener) => Ok(Self { dir, listener }),
            Err(e) => {
                let _ = std::fs::remove_dir(&dir);
                Err(e)
            }
        }
    }
    pub fn socket(&self) -> std::path::PathBuf {
        self.dir.join("env.sock")
    }
    pub fn send(&self) -> io::Result<()> {
        use std::{io::Write, os::unix::ffi::OsStrExt};
        self.listener.set_nonblocking(true)?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let (mut stream, _) = loop {
            match self.listener.accept() {
                Ok(client) => break client,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock && std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(10))
                }
                Err(e) => return Err(e),
            }
        };
        stream.set_write_timeout(Some(std::time::Duration::from_secs(5)))?;
        let env: Vec<_> = std::env::vars_os()
            .map(|(k, v)| (k.as_bytes().to_vec(), v.as_bytes().to_vec()))
            .collect();
        serde_json::to_writer(&mut stream, &env)?;
        stream.flush()?;
        stream.shutdown(std::net::Shutdown::Write)
    }
}
impl Drop for Environment {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.socket());
        let _ = std::fs::remove_dir(&self.dir);
    }
}

pub fn run_agent(mut args: impl Iterator<Item = OsString>) -> io::Result<()> {
    use std::{
        io::Read,
        os::unix::{ffi::OsStringExt, process::CommandExt},
    };
    let socket = args
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing environment socket"))?;
    let executable = args
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing agent executable"))?;
    let mut stream = std::os::unix::net::UnixStream::connect(socket)?;
    stream.set_read_timeout(Some(std::time::Duration::from_secs(5)))?;
    let mut packet = Vec::new();
    stream.by_ref().take(16 << 20).read_to_end(&mut packet)?;
    let env: Vec<(Vec<u8>, Vec<u8>)> = serde_json::from_slice(&packet)?;
    let pane_env: Vec<_> = ["TMUX", "TMUX_PANE", "TERM"]
        .into_iter()
        .filter_map(|k| std::env::var_os(k).map(|v| (k, v)))
        .collect();
    let mut command = Command::new(executable);
    command.args(args).env_clear();
    for (k, v) in env {
        command.env(OsString::from_vec(k), OsString::from_vec(v));
    }
    for (k, v) in pane_env {
        command.env(k, v);
    }
    Err(command.exec())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn accepts_agent_prefixes_but_rejects_shell_syntax_and_unrelated_commands() {
        for name in ["codex", "codexq", "codex-api", "codex.foo", "claude", "claude_custom"] {
            assert!(supported(OsStr::new(name)));
        }
        for name in [
            "bash",
            "unknown",
            "codex;touch",
            "codex$(id)",
            "codex q",
            "../codex",
            "codex\nwhoami",
        ] {
            assert!(!supported(OsStr::new(name)));
        }
    }
}
