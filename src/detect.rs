//! Pure call-detection logic: which apps currently look like they are in a call.
use crate::config::Config;
use crate::graph::Graph;
use crate::sway::Window;
use regex::Regex;
use std::collections::BTreeMap;

/// Node-name prefix of our own recorder streams; never treated as an app.
pub const OWN_PREFIX: &str = "callrec-";

#[derive(Debug, Clone, Default)]
pub struct AppStreams {
    pub key: String,
    pub app_name: String,
    /// Capture streams (microphone use).
    pub mics: Vec<u32>,
    /// Playback streams.
    pub players: Vec<u32>,
    pub media_names: Vec<String>,
}

impl AppStreams {
    pub fn uses_mic_and_output(&self) -> bool {
        !self.mics.is_empty() && !self.players.is_empty()
    }
}

/// Group audio streams by app, dropping excluded apps and non-microphone captures.
pub fn group_streams(g: &Graph, cfg: &Config) -> BTreeMap<String, AppStreams> {
    let mut apps: BTreeMap<String, AppStreams> = BTreeMap::new();
    for n in &g.nodes {
        if n.node_name.starts_with(OWN_PREFIX) || n.monitor || n.app_key.is_empty() {
            continue;
        }
        let is_mic = n.media_class == "Stream/Input/Audio" && !n.capture_sink;
        let is_player = n.media_class == "Stream/Output/Audio";
        if !(is_mic || is_player) || cfg.is_excluded(&n.app_key, &n.app_name) {
            continue;
        }
        let a = apps.entry(n.app_key.clone()).or_insert_with(|| AppStreams {
            key: n.app_key.clone(),
            app_name: n.app_name.clone(),
            ..Default::default()
        });
        if is_mic {
            a.mics.push(n.id);
        } else {
            a.players.push(n.id);
        }
        if !n.media_name.is_empty() {
            a.media_names.push(n.media_name.clone());
        }
    }
    apps
}

/// For a browser, a matching title from its stream names or its Sway windows.
pub fn browser_call_title<'a>(
    app: &AppStreams,
    re: &Regex,
    windows: impl FnOnce() -> &'a [Window],
) -> Option<String> {
    if let Some(t) = app.media_names.iter().find(|t| re.is_match(t)) {
        return Some(t.clone());
    }
    let name = app.app_name.to_lowercase();
    windows()
        .iter()
        .filter(|w| {
            let id = w.app_id.to_lowercase();
            !id.is_empty() && (id.contains(&app.key) || app.key.contains(&id) || id.contains(&name))
        })
        .find(|w| re.is_match(&w.title))
        .map(|w| w.title.clone())
}

/// Name used in the file name: the app, plus the matched keyword for browser calls
/// ("Firefox WhatsApp", "Google Chrome Meet").
pub fn recording_name(app: &AppStreams, label: &str, re: &Regex, is_browser: bool) -> String {
    match re.find(label).filter(|_| is_browser) {
        Some(m) => format!("{} {}", app.app_name, m.as_str()),
        None => app.app_name.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::Node;

    fn node(id: u32, class: &str, key: &str, media: &str) -> Node {
        Node {
            id,
            media_class: class.into(),
            node_name: key.into(),
            app_key: key.into(),
            app_name: key.into(),
            media_name: media.into(),
            ..Default::default()
        }
    }
    const IN: &str = "Stream/Input/Audio";
    const OUT: &str = "Stream/Output/Audio";

    fn calls(g: &Graph, cfg: &Config) -> Vec<String> {
        group_streams(g, cfg)
            .into_values()
            .filter(|a| a.uses_mic_and_output())
            .map(|a| a.key)
            .collect()
    }

    #[test]
    fn mic_plus_output_from_same_app_is_call() {
        let g = Graph {
            nodes: vec![node(1, IN, "signal", ""), node(2, OUT, "signal", "")],
            ..Default::default()
        };
        assert_eq!(calls(&g, &Config::default()), vec!["signal"]);
    }

    #[test]
    fn output_only_or_mic_only_or_split_apps_is_not_call() {
        let g = Graph {
            nodes: vec![node(1, OUT, "mpv", ""), node(2, IN, "audacity", "")],
            ..Default::default()
        };
        assert!(calls(&g, &Config::default()).is_empty());
    }

    #[test]
    fn excluded_own_monitor_and_sink_capture_streams_ignored() {
        let cfg = Config {
            exclude: vec!["Telegram".into()],
            ..Config::default()
        };
        let mut meter = node(5, IN, "pavucontrol", "");
        meter.monitor = true;
        let mut obs = node(7, IN, "obs", "");
        obs.capture_sink = true;
        let g = Graph {
            nodes: vec![
                node(1, IN, "telegram", ""),
                node(2, OUT, "telegram", ""),
                node(3, IN, "callrec-1-1", ""),
                node(4, OUT, "pavucontrol", ""),
                meter,
                node(6, OUT, "obs", ""),
                obs,
            ],
            ..Default::default()
        };
        assert!(calls(&g, &cfg).is_empty());
    }

    #[test]
    fn browser_title_from_stream_or_window() {
        let re = Config::default().title_re;
        let app = |media: &str| AppStreams {
            key: "chrome".into(),
            app_name: "Google Chrome".into(),
            media_names: vec![media.into()],
            ..Default::default()
        };
        let win = |id: &str, t: &str| Window {
            app_id: id.into(),
            title: t.into(),
        };

        let title = |media, w: &[Window]| browser_call_title(&app(media), &re, || w);
        assert!(title("Meet - abc-defg-hij", &[]).is_some());
        assert!(
            title(
                "Playback",
                &[win("google-chrome", "Meet - xyz - Google Chrome")]
            )
            .is_some()
        );
        assert!(title("Playback", &[win("google-chrome", "room42 | Jitsi Meet")]).is_some());
        assert!(title("(3) WhatsApp", &[]).is_some());
        assert!(title("Zoom Meeting", &[]).is_some());
        assert!(
            title(
                "Playback",
                &[win("firefox-esr", "Zoom Workplace — Mozilla Firefox")]
            )
            .is_none()
        );
        assert!(
            title(
                "Playback",
                &[win("chrome", "Zoom Workplace - Google Chrome")]
            )
            .is_some()
        );
        // Not a call: YouTube, or a Meet title in an unrelated app's window, or "Meeting notes".
        assert!(title("YouTube", &[win("firefox-esr", "Meet - x")]).is_none());
        assert!(
            title(
                "Playback",
                &[win("google-chrome", "Meeting notes - Google Docs")]
            )
            .is_none()
        );
    }

    #[test]
    fn recording_name_adds_browser_keyword() {
        let re = Config::default().title_re;
        let app = |name: &str| AppStreams {
            app_name: name.into(),
            ..Default::default()
        };
        assert_eq!(
            recording_name(&app("Firefox"), "(3) WhatsApp", &re, true),
            "Firefox WhatsApp"
        );
        assert_eq!(
            recording_name(
                &app("Google Chrome"),
                "Meet - abc - Google Chrome",
                &re,
                true
            ),
            "Google Chrome Meet"
        );
        assert_eq!(recording_name(&app("Zoom"), "Zoom", &re, false), "Zoom");
    }
}
