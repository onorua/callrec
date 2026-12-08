use anyhow::{Context, Result};
use serde::Deserialize;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Where recordings are written. `~` is expanded.
    pub output_dir: String,
    /// Apps never recorded. Case-insensitive match on process binary or application name.
    pub exclude: Vec<String>,
    /// Apps treated as browsers: recorded only when a title matches `browser_title_regex`.
    pub browsers: Vec<String>,
    /// Regex matched against browser stream names (Firefox: tab title) and Sway window titles.
    pub browser_title_regex: String,
    /// A call ends once mic or playback stream has been gone for this long.
    pub end_grace_secs: f64,
    pub poll_interval_ms: u64,
    /// Desktop notification on start/stop (notify-send).
    pub notify: bool,
    /// Opus bitrate passed to ffmpeg.
    pub bitrate: String,
    /// Every executable in this directory runs after a recording is finalized.
    pub hooks_dir: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            output_dir: "~/Recordings/calls".into(),
            // Audio editors open mic + playback together while recording; not calls.
            exclude: vec!["audacity".into()],
            browsers: [
                "firefox", "firefox-esr", "firefox-bin", "librewolf", "chrome", "google-chrome",
                "google chrome", "chromium", "chromium-browser", "brave", "brave-browser",
                "vivaldi", "vivaldi-bin", "opera", "msedge", "microsoft-edge",
            ]
            .map(String::from)
            .to_vec(),
            browser_title_regex: r"(?i)\b(meet|jitsi|whatsapp|zoom)\b".into(),
            end_grace_secs: 5.0,
            poll_interval_ms: 500,
            notify: false,
            bitrate: "64k".into(),
            hooks_dir: "~/.config/callrec/hooks.d".into(),
        }
    }
}

impl Config {
    pub fn default_path() -> PathBuf {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home().join(".config"));
        base.join("callrec/config.toml")
    }

    /// Load `path`; a missing file at the default location means defaults.
    pub fn load(path: Option<&Path>) -> Result<Self> {
        let (path, explicit) = match path {
            Some(p) => (p.to_path_buf(), true),
            None => (Self::default_path(), false),
        };
        let cfg: Config = match std::fs::read_to_string(&path) {
            Ok(s) => toml::from_str(&s).with_context(|| format!("parsing {}", path.display()))?,
            Err(e) if !explicit && e.kind() == std::io::ErrorKind::NotFound => Config::default(),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        regex::Regex::new(&cfg.browser_title_regex).context("invalid browser_title_regex")?;
        Ok(cfg)
    }

    pub fn output_dir(&self) -> PathBuf {
        expand(&self.output_dir)
    }

    pub fn hooks_dir(&self) -> PathBuf {
        expand(&self.hooks_dir)
    }

    fn list_has(list: &[String], key: &str, app_name: &str) -> bool {
        list.iter()
            .any(|e| e.eq_ignore_ascii_case(key) || e.eq_ignore_ascii_case(app_name))
    }

    pub fn is_excluded(&self, key: &str, app_name: &str) -> bool {
        Self::list_has(&self.exclude, key, app_name)
    }

    pub fn is_browser(&self, key: &str, app_name: &str) -> bool {
        Self::list_has(&self.browsers, key, app_name)
    }
}

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| "/".into())
}

fn expand(p: &str) -> PathBuf {
    match p.strip_prefix("~/") {
        Some(rest) => home().join(rest),
        None if p == "~" => home(),
        None => PathBuf::from(p),
    }
}

