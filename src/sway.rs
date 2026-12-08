//! Window titles from Sway (used only to decide whether a browser is in a call).
use serde_json::Value;
use std::process::Command;

#[derive(Debug, Clone, Default)]
pub struct Window {
    /// Wayland app_id, or X11 class for XWayland windows.
    pub app_id: String,
    pub title: String,
}

/// All Sway windows; empty if Sway is not reachable.
pub fn windows() -> Vec<Window> {
    let mut cmd = Command::new("swaymsg");
    cmd.args(["-t", "get_tree", "-r"]);
    // systemd's environment may lack SWAYSOCK or carry a stale one from a previous login.
    let env_ok = std::env::var_os("SWAYSOCK").is_some_and(|p| std::path::Path::new(&p).exists());
    if !env_ok {
        if let Some(sock) = find_socket() {
            cmd.arg("-s").arg(sock);
        }
    }
    let Ok(out) = cmd.output() else { return vec![] };
    let Ok(tree) = serde_json::from_slice::<Value>(&out.stdout) else { return vec![] };
    let mut acc = vec![];
    walk(&tree, &mut acc);
    acc
}

fn walk(n: &Value, acc: &mut Vec<Window>) {
    if n["pid"].is_u64() {
        let app_id = n["app_id"]
            .as_str()
            .or_else(|| n["window_properties"]["class"].as_str())
            .unwrap_or("");
        acc.push(Window { app_id: app_id.into(), title: n["name"].as_str().unwrap_or("").into() });
    }
    for key in ["nodes", "floating_nodes"] {
        for c in n[key].as_array().into_iter().flatten() {
            walk(c, acc);
        }
    }
}

/// Fallback when SWAYSOCK is not in the environment (e.g. started before Sway exported it).
fn find_socket() -> Option<std::path::PathBuf> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")?;
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("sway-ipc."))
        .max_by_key(|e| e.metadata().and_then(|m| m.modified()).ok())
        .map(|e| e.path())
}
