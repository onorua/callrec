mod config;
mod detect;
mod graph;
mod recorder;
mod sway;

use anyhow::{Result, bail};
use config::Config;
use detect::{AppStreams, browser_call_title, group_streams, recording_name};
use graph::{Graph, Monitor, Msg, Update};
use recorder::{Recording, notify, run_hooks};
use regex::Regex;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::channel;
use std::time::{Duration, Instant};

const USAGE: &str = "usage: callrec [--config PATH] [run|status]
  run     (default) watch PipeWire and record calls
  status  print apps currently using audio and whether they count as a call";

struct Active {
    rec: Recording,
    /// When the app stopped having both mic and playback streams; None while it has both.
    lost_at: Option<Instant>,
}

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let mut cfg_path: Option<PathBuf> = None;
    let mut cmd = "run".to_string();
    while let Some(a) = args.next() {
        match a.as_str() {
            "--config" | "-c" => match args.next() {
                Some(p) => cfg_path = Some(p.into()),
                None => bail!("--config needs a path\n{USAGE}"),
            },
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(());
            }
            "run" | "status" => cmd = a,
            _ => bail!("unknown argument {a}\n{USAGE}"),
        }
    }
    let cfg = Config::load(cfg_path.as_deref())?;
    let re = Regex::new(&cfg.browser_title_regex)?;
    match cmd.as_str() {
        "status" => status(&cfg, &re),
        _ => run(&cfg, &re),
    }
}

/// Returns Some(label) if this app should be recorded now.
fn call_label(cfg: &Config, re: &Regex, app: &AppStreams, windows: &mut Option<Vec<sway::Window>>) -> Option<String> {
    if !app.uses_mic_and_output() {
        return None;
    }
    if cfg.is_browser(&app.key, &app.app_name) {
        let w = windows.get_or_insert_with(sway::windows);
        return browser_call_title(app, re, w);
    }
    Some(app.app_name.clone())
}

fn status(cfg: &Config, re: &Regex) -> Result<()> {
    let g = Graph::snapshot()?;
    let mut windows = None;
    for app in group_streams(&g, cfg).values() {
        let verdict = match call_label(cfg, re, app, &mut windows) {
            Some(l) => format!("CALL ({l})"),
            None if app.uses_mic_and_output() => "no (browser without Meet/Jitsi title)".into(),
            None => "no".into(),
        };
        println!(
            "{:<24} mic={} out={} -> {}  names={:?}",
            app.key,
            app.mics.len(),
            app.players.len(),
            verdict,
            app.media_names
        );
    }
    Ok(())
}

fn run(cfg: &Config, re: &Regex) -> Result<()> {
    let (tx, rx) = channel();
    let mut signals = signal_hook::iterator::Signals::new([
        signal_hook::consts::SIGTERM,
        signal_hook::consts::SIGINT,
        signal_hook::consts::SIGHUP,
    ])?;
    let sig_tx = tx.clone();
    std::thread::spawn(move || {
        for _ in signals.forever() {
            if sig_tx.send(Msg::Term).is_err() {
                return;
            }
        }
    });
    let grace = Duration::from_secs_f64(cfg.end_grace_secs);
    let poll = Duration::from_millis(cfg.poll_interval_ms);
    let mut active: HashMap<String, Active> = HashMap::new();
    let mut seq = 0u64;
    // A browser has mic + playback but no call title yet; Sway titles change without
    // PipeWire events, so re-check them on a timer.
    let mut title_pending = false;
    let mut mon = Monitor::spawn(tx.clone())?;
    eprintln!("callrec: watching; recordings go to {}", cfg.output_dir().display());

    loop {
        // Event-driven. The timeout only drives grace-period expiry and browser title rechecks;
        // with neither, sleep until PipeWire changes or a signal arrives.
        let timeout = (title_pending || !active.is_empty()).then_some(poll);
        let reevaluate = match mon.wait(&rx, timeout) {
            Update::Term => break,
            Update::Dead => {
                eprintln!("callrec: pw-dump monitor exited; restarting");
                std::thread::sleep(Duration::from_secs(2));
                mon = Monitor::spawn(tx.clone())?;
                continue;
            }
            Update::Changed => true,
            Update::Idle => title_pending,
        };
        let now = Instant::now();

        if reevaluate {
            let g = mon.graph();
            let apps = group_streams(&g, cfg);
            let mut windows = None;
            title_pending = false;
            for (key, a) in active.iter_mut() {
                // Once a call is recording, the browser title check is sticky (user may switch tabs).
                let app = apps.get(key);
                if app.is_some_and(AppStreams::uses_mic_and_output) {
                    a.lost_at = None;
                } else {
                    a.lost_at.get_or_insert(now);
                }
                if let Some(app) = app {
                    a.rec.sync_links(&g, app);
                }
            }
            for app in apps.values() {
                if active.contains_key(&app.key) || !app.uses_mic_and_output() {
                    continue;
                }
                let Some(label) = call_label(cfg, re, app, &mut windows) else {
                    title_pending = true;
                    continue;
                };
                let name = recording_name(app, &label, re, cfg.is_browser(&app.key, &app.app_name));
                seq += 1;
                match Recording::start(cfg, app, &label, &name, seq) {
                    Ok(rec) => {
                        eprintln!("callrec: start [{}] \"{label}\" -> {}", app.key, rec.path.display());
                        notify(cfg, "Call recording started", &label);
                        active.insert(app.key.clone(), Active { rec, lost_at: None });
                    }
                    Err(e) => eprintln!("callrec: cannot start recording for {}: {e:#}", app.key),
                }
            }
        }

        let ended: Vec<String> = active
            .iter_mut()
            .filter_map(|(k, a)| {
                let alive = a.rec.is_alive();
                if !alive {
                    eprintln!("callrec: recorder for {k} exited unexpectedly");
                }
                (!alive || a.lost_at.is_some_and(|t| now.duration_since(t) > grace)).then(|| k.clone())
            })
            .collect();
        for k in ended {
            finish(cfg, active.remove(&k).unwrap());
        }
    }

    for (_, a) in active.drain() {
        finish(cfg, a);
    }
    eprintln!("callrec: stopped");
    Ok(())
}

fn finish(cfg: &Config, a: Active) {
    let f = a.rec.stop();
    eprintln!(
        "callrec: saved [{}] {} ({}s)",
        f.app,
        f.path.display(),
        (f.ended - f.started).num_seconds()
    );
    notify(cfg, "Call recording saved", &f.path.display().to_string());
    run_hooks(cfg, &f);
}
