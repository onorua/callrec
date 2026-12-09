use anyhow::{Context, Result, ensure};
use regex::Regex;
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Shorter polls only burn CPU: the timer exists for Sway titles and child exits.
const MIN_POLL_MS: u64 = 10;

/// config.toml as written. The defaults live here and nowhere else;
/// contrib/config.toml lists them commented out and a test keeps the two in step.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Raw {
    output_dir: String,
    exclude: Vec<String>,
    browsers: Vec<String>,
    browser_title_regex: String,
    end_grace_secs: f64,
    poll_interval_ms: u64,
    notify: bool,
    bitrate: String,
    hooks_dir: String,
}

impl Default for Raw {
    fn default() -> Self {
        Self {
            output_dir: "~/Recordings/calls".into(),
            // Audio editors open mic + playback together while recording; not calls.
            exclude: vec!["audacity".into()],
            browsers: [
                "firefox",
                "firefox-esr",
                "firefox-bin",
                "librewolf",
                "chrome",
                "google-chrome",
                "google chrome",
                "chromium",
                "chromium-browser",
                "brave",
                "brave-browser",
                "vivaldi",
                "vivaldi-bin",
                "opera",
                "msedge",
                "microsoft-edge",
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

/// Validated settings, in the types the daemon uses.
#[derive(Debug, Clone)]
pub struct Config {
    /// Where recordings are written (`~` already expanded).
    pub output_dir: PathBuf,
    /// Apps never recorded. Case-insensitive match on process binary or application name.
    pub exclude: Vec<String>,
    /// Apps treated as browsers: recorded only when a title matches `title_re`.
    pub browsers: Vec<String>,
    /// Matched against browser stream names (Firefox: tab title) and Sway window titles.
    pub title_re: Regex,
    /// A call ends once mic or playback stream has been gone for this long.
    pub end_grace: Duration,
    pub poll_interval: Duration,
    /// Desktop notification on start/stop (notify-send).
    pub notify: bool,
    /// Opus bitrate in bit/s.
    pub bitrate: u32,
    /// Every executable in this directory runs after a recording is finalized.
    pub hooks_dir: PathBuf,
}

impl TryFrom<Raw> for Config {
    type Error = anyhow::Error;

    fn try_from(raw: Raw) -> Result<Self> {
        ensure!(!raw.output_dir.is_empty(), "output_dir must not be empty");
        ensure!(
            raw.poll_interval_ms >= MIN_POLL_MS,
            "poll_interval_ms must be at least {MIN_POLL_MS}, got {}",
            raw.poll_interval_ms
        );
        // Rejects negative, NaN and infinite values.
        let end_grace = Duration::try_from_secs_f64(raw.end_grace_secs)
            .ok()
            .with_context(|| {
                format!(
                    "end_grace_secs must be a finite number >= 0, got {}",
                    raw.end_grace_secs
                )
            })?;
        Ok(Self {
            output_dir: expand(&raw.output_dir),
            exclude: raw.exclude,
            browsers: raw.browsers,
            title_re: Regex::new(&raw.browser_title_regex)
                .context("invalid browser_title_regex")?,
            end_grace,
            poll_interval: Duration::from_millis(raw.poll_interval_ms),
            notify: raw.notify,
            bitrate: parse_bitrate(&raw.bitrate)?,
            hooks_dir: expand(&raw.hooks_dir),
        })
    }
}

impl Default for Config {
    fn default() -> Self {
        Raw::default()
            .try_into()
            .expect("built-in defaults are valid")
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
        match std::fs::read_to_string(&path) {
            Ok(s) => Self::parse(&s).with_context(|| format!("in config {}", path.display())),
            Err(e) if !explicit && e.kind() == std::io::ErrorKind::NotFound => {
                Ok(Config::default())
            }
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    fn parse(text: &str) -> Result<Self> {
        toml::from_str::<Raw>(text)?.try_into()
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

/// "64k", "64000" or "1M" as bit/s, within what Opus accepts for stereo.
fn parse_bitrate(b: &str) -> Result<u32> {
    const RANGE: std::ops::RangeInclusive<u32> = 6_000..=510_000;
    let (digits, unit) = match b.strip_suffix(['k', 'K']) {
        Some(d) => (d, 1_000),
        None => b.strip_suffix('M').map_or((b, 1), |d| (d, 1_000_000)),
    };
    digits
        .parse::<u32>()
        .ok()
        .and_then(|n| n.checked_mul(unit))
        .filter(|bps| RANGE.contains(bps))
        .with_context(|| {
            format!("bitrate must be between 6k and 510k, written like 64k or 64000; got {b:?}")
        })
}

fn home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| "/".into())
}

fn expand(p: &str) -> PathBuf {
    match p.strip_prefix("~/") {
        Some(rest) => home().join(rest),
        None if p == "~" => home(),
        None => PathBuf::from(p),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contrib_config_lists_exactly_the_defaults() {
        // Settings are commented out as `#key = value`; prose lines start with `# `.
        let text: String = include_str!("../contrib/config.toml")
            .lines()
            .map(|l| match l.strip_prefix('#') {
                Some(setting) if !setting.starts_with(' ') && !setting.is_empty() => setting,
                _ => l,
            })
            .flat_map(|l| [l, "\n"])
            .collect();
        let listed: toml::Table = toml::from_str(&text).unwrap();
        // Every key present, so a new setting cannot be left out of the file.
        assert_eq!(listed.len(), 9);
        assert_eq!(toml::from_str::<Raw>(&text).unwrap(), Raw::default());
    }

    #[test]
    fn empty_file_is_defaults_and_bad_values_are_rejected() {
        assert_eq!(Config::parse("").unwrap().end_grace, Duration::from_secs(5));
        for bad in [
            "end_grace_secs = -1.0",
            "end_grace_secs = nan",
            "end_grace_secs = inf",
            "poll_interval_ms = 0",
            "bitrate = \"\"",
            "bitrate = \"0k\"",
            "bitrate = \"fast\"",
            "bitrate = \"-64k\"",
            "bitrate = \"5k\"",
            "bitrate = \"1M\"",
            "bitrate = \"99999999999k\"",
            "output_dir = \"\"",
            "browser_title_regex = \"(\"",
            "no_such_key = 1",
        ] {
            assert!(Config::parse(bad).is_err(), "{bad} must be rejected");
        }
        assert_eq!(
            Config::parse("end_grace_secs = 0.0\nbitrate = \"96000\"")
                .unwrap()
                .bitrate,
            96_000
        );
        assert_eq!(Config::default().bitrate, 64_000);
    }
}
