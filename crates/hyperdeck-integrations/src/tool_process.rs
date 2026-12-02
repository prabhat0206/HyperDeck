use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

#[derive(Debug, Clone)]
pub struct ToolOutput {
    pub exit_code: i32,
    pub output: String,
    pub error: String,
}

pub fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

/// Finds a CLI binary on PATH or standard macOS/Unix locations (including Homebrew & ~/.local/bin).
pub fn find_tool(tool: &str) -> Option<PathBuf> {
    let p = Path::new(tool);
    if p.is_absolute() {
        return p.is_file().then(|| p.to_path_buf());
    }

    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(path_var) = std::env::var_os("PATH") {
        for entry in std::env::split_paths(&path_var) {
            if !entry.as_os_str().is_empty() {
                dirs.push(entry);
            }
        }
    }
    let home = home_dir();
    dirs.push(home.join(".local/bin"));
    for extra in [
        "/opt/homebrew/bin",
        "/usr/local/bin",
        "/usr/bin",
        "/Volumes/Drive/.system/homebrew/bin",
        "/Applications/Warp.app/Contents/Resources/bin",
    ] {
        dirs.push(PathBuf::from(extra));
    }

    for dir in dirs {
        let candidate = dir.join(tool);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Bounded command execution; kills process on timeout or cancellation.
pub async fn run_tool(
    program: &str,
    args: &[&str],
    timeout: Duration,
    stdin_data: Option<&str>,
    extra_env: &[(&str, Option<&str>)],
) -> std::io::Result<ToolOutput> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .current_dir(std::env::temp_dir())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(if stdin_data.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .kill_on_drop(true);

    for (k, v) in extra_env {
        match v {
            Some(val) => {
                cmd.env(k, val);
            }
            None => {
                cmd.env_remove(k);
            }
        }
    }

    let mut child = cmd.spawn()?;
    if let Some(input) = stdin_data {
        if let Some(mut stdin) = child.stdin.take() {
            let bytes = input.as_bytes().to_vec();
            tokio::spawn(async move {
                let _ = stdin.write_all(&bytes).await;
                let _ = stdin.shutdown().await;
            });
        }
    }

    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();

    let out_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(ref mut s) = stdout {
            let mut tmp = [0u8; 8192];
            while let Ok(n) = s.read(&mut tmp).await {
                if n == 0 {
                    break;
                }
                if buf.len() < 4 * 1024 * 1024 {
                    let take = n.min(4 * 1024 * 1024 - buf.len());
                    buf.extend_from_slice(&tmp[..take]);
                }
            }
        }
        String::from_utf8_lossy(&buf).into_owned()
    });

    let err_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(ref mut s) = stderr {
            let mut tmp = [0u8; 8192];
            while let Ok(n) = s.read(&mut tmp).await {
                if n == 0 {
                    break;
                }
                if buf.len() < 256 * 1024 {
                    let take = n.min(256 * 1024 - buf.len());
                    buf.extend_from_slice(&tmp[..take]);
                }
            }
        }
        String::from_utf8_lossy(&buf).into_owned()
    });

    let wait_res = tokio::time::timeout(timeout, child.wait()).await;
    let status = match wait_res {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            let _ = child.kill().await;
            out_task.abort();
            err_task.abort();
            return Err(e);
        }
        Err(_) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            out_task.abort();
            err_task.abort();
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("{} timed out", program),
            ));
        }
    };

    let output = out_task.await.unwrap_or_default();
    let error = err_task.await.unwrap_or_default();
    Ok(ToolOutput {
        exit_code: status.code().unwrap_or(-1),
        output,
        error,
    })
}

pub fn run_tool_blocking(
    program: &str,
    args: &[&str],
    timeout: Duration,
) -> Option<String> {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        let prog = program.to_string();
        let arg_vec: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
        tokio::task::block_in_place(|| {
            handle.block_on(async move {
                let refs: Vec<&str> = arg_vec.iter().map(String::as_str).collect();
                run_tool(&prog, &refs, timeout, None, &[])
                    .await
                    .ok()
                    .filter(|r| r.exit_code == 0)
                    .map(|r| r.output)
            })
        })
    } else {
        std::process::Command::new(program)
            .args(args)
            .current_dir(std::env::temp_dir())
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
    }
}

pub fn is_pid_alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    #[cfg(target_os = "macos")]
    {
        hyperdeck_macos::processes::is_pid_alive(pid)
    }
    #[cfg(not(target_os = "macos"))]
    {
        unsafe { libc::kill(pid, 0) == 0 }
    }
}

pub fn pid_start_time_ms(pid: i32) -> Option<i64> {
    #[cfg(target_os = "macos")]
    {
        hyperdeck_macos::processes::pid_start_time_ms(pid)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = pid;
        None
    }
}

pub fn any_process_named(names: &[&str]) -> bool {
    #[cfg(target_os = "macos")]
    {
        hyperdeck_macos::processes::any_process_named(names)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = names;
        false
    }
}

pub fn list_process_cmdlines(names: &[&str]) -> Vec<(i32, String)> {
    #[cfg(target_os = "macos")]
    {
        hyperdeck_macos::processes::list_process_cmdlines_for_names(names)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = names;
        Vec::new()
    }
}
