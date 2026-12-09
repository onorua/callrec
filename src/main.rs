mod cmd;
mod config;
mod detect;
mod graph;
mod opus;
mod recorder;
mod sway;
mod tracker;

use anyhow::{Result, bail};
use config::Config;
use detect::{AppStreams, browser_call_title, group_streams, recording_name};
use graph::{Graph, Monitor, Msg, Stop};
use recorder::{Outcome, Recording, notify, run_hooks};
use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::mpsc::channel;
use std::time::{Duration, Instant};
use tracker::{Host, Tracker};

const USAGE: &str = "usage: callrec [--config PATH] [run|status]
  run     (default) watch PipeWire and record calls
  status  print apps currently using audio and whether they count as a call";

/// How long after a stop request hooks may keep the process alive. Encoders drain first and
/// get up to 13 s, all of it inside TimeoutStopSec=20 in contrib/callrec.service.
const SHUTDOWN_HOOK_BUDGET: Duration = Duration::from_secs(15);

fn main() -> Result<()> {
    // The encoder child may receive a non-UTF-8 output path.
    let mut raw = std::env::args_os().skip(1);
    if raw.next().is_some_and(|a| a == "encode") {
        return opus::encode_stdin(&raw.collect::<Vec<_>>());
    }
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
    match cmd.as_str() {
        "status" => status(&cfg),
        _ => run(&cfg),
    }
}

/// Sway windows for one evaluation, fetched at most once and only if a browser needs them.
struct Windows<'a> {
    fetched: Option<Vec<sway::Window>>,
    /// Whether the last query failed. Outlives the evaluation, so a failure is logged when
    /// it starts and when it ends, not on every poll.
    failing: &'a mut bool,
}

impl<'a> Windows<'a> {
    fn new(failing: &'a mut bool) -> Self {
        Self {
            fetched: None,
            failing,
        }
    }

    /// Empty if Sway cannot be queried: its titles then match nothing, and the log says why.
    fn get(&mut self) -> &[sway::Window] {
        self.fetched.get_or_insert_with(|| match sway::windows() {
            Ok(windows) => {
                if std::mem::replace(self.failing, false) {
                    eprintln!("callrec: Sway window titles are available again");
                }
                windows
            }
            Err(e) => {
                if !std::mem::replace(self.failing, true) {
                    eprintln!(
                        "callrec: cannot read Sway window titles; browser calls are detected \
                         only from stream names until this works: {e:#}"
                    );
                }
                vec![]
            }
        })
    }
}

/// Returns Some(label) if this app should be recorded now.
fn call_label(cfg: &Config, app: &AppStreams, windows: &mut Windows) -> Option<String> {
    if !app.uses_mic_and_output() {
        return None;
    }
    if cfg.is_browser(&app.key, &app.app_name) {
        return browser_call_title(app, &cfg.title_re, || windows.get());
    }
    Some(app.app_name.clone())
}

fn status(cfg: &Config) -> Result<()> {
    let g = Graph::snapshot()?;
    let mut sway_failing = false;
    let mut windows = Windows::new(&mut sway_failing);
    for app in group_streams(&g, cfg).values() {
        let verdict = match call_label(cfg, app, &mut windows) {
            Some(l) => format!("CALL ({l})"),
            None if app.uses_mic_and_output() && *windows.failing => {
                "no (browser: no call title in stream names, Sway window titles unavailable)".into()
            }
            None if app.uses_mic_and_output() => {
                "no (browser: no title matches browser_title_regex)".into()
            }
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

fn run(cfg: &Config) -> Result<()> {
    let stop_by = &OnceLock::new();
    // One worker per ended recording, alive while its encoder drains and its hooks run.
    // The scope joins them on every exit.
    std::thread::scope(|scope| {
        let finish_async = |rec: Recording, unexpected| {
            scope.spawn(move || finish(cfg, rec, unexpected, stop_by));
        };
        let mut tracker = Tracker::new(cfg.end_grace);
        let result = watch(cfg, &mut tracker, &finish_async);
        stop_by
            .set(Instant::now() + SHUTDOWN_HOOK_BUDGET)
            .expect("set only here");
        for rec in tracker.into_recordings() {
            finish_async(rec, false);
        }
        result
    })?;
    eprintln!("callrec: stopped");
    Ok(())
}

/// The tracker's view of the real system for one loop iteration.
struct Live<'a, F> {
    cfg: &'a Config,
    graph: &'a Graph,
    windows: Windows<'a>,
    seq: &'a mut u64,
    finish_async: &'a F,
}

impl<F: Fn(Recording, bool)> Host for Live<'_, F> {
    type Rec = Recording;

    fn call_label(&mut self, app: &AppStreams) -> Option<String> {
        call_label(self.cfg, app, &mut self.windows)
    }

    fn start(&mut self, app: &AppStreams, label: &str) -> Option<Recording> {
        let cfg = self.cfg;
        let name = recording_name(
            app,
            label,
            &cfg.title_re,
            cfg.is_browser(&app.key, &app.app_name),
        );
        *self.seq += 1;
        match Recording::start(cfg, app, label, &name, *self.seq) {
            Ok(rec) => {
                eprintln!(
                    "callrec: start [{}] \"{label}\" -> {}",
                    app.key,
                    rec.path.display()
                );
                notify(cfg, "Call recording started", label);
                Some(rec)
            }
            Err(e) => {
                eprintln!("callrec: cannot start recording for {}: {e:#}", app.key);
                None
            }
        }
    }

    fn sync_links(&mut self, rec: &Recording, app: &AppStreams) -> bool {
        rec.sync_links(self.graph, app)
    }

    fn is_alive(&mut self, rec: &mut Recording) -> bool {
        rec.is_alive()
    }

    fn finish(&mut self, key: &str, rec: Recording, unexpected: bool) {
        if unexpected {
            eprintln!("callrec: recorder for {key} exited unexpectedly");
        }
        (self.finish_async)(rec, unexpected);
    }
}

fn watch(
    cfg: &Config,
    tracker: &mut Tracker<Recording>,
    finish_async: &impl Fn(Recording, bool),
) -> Result<()> {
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
    let mut seq = 0u64;
    let mut sway_failing = false;
    // Streams grouped by app, rebuilt only after a PipeWire change: title and command
    // retries need fresh windows, not a fresh graph.
    let mut snapshot = None;
    let mut mon = Monitor::spawn(tx.clone())?;
    eprintln!(
        "callrec: watching; recordings go to {}",
        cfg.output_dir.display()
    );

    loop {
        let poll_titles = tracker.awaiting_title();
        let next_retry = tracker.next_retry();
        // Neither a changed browser title nor a dead recorder sends a graph event.
        let timeout = (poll_titles || tracker.is_recording())
            .then_some(cfg.poll_interval)
            .into_iter()
            .chain(
                [next_retry, tracker.next_grace_deadline()]
                    .into_iter()
                    .flatten()
                    .map(|at| at.saturating_duration_since(Instant::now())),
            )
            .min();
        let graph_changed = match mon.wait(&rx, timeout) {
            Ok(changed) => changed,
            Err(Stop::Term) => break,
            Err(Stop::Dead) => {
                eprintln!("callrec: pw-dump monitor exited; restarting");
                std::thread::sleep(Duration::from_secs(2));
                mon = Monitor::spawn(tx.clone())?;
                snapshot = None;
                continue;
            }
        };
        if graph_changed {
            snapshot = None;
        }
        let now = Instant::now();
        let reevaluate = graph_changed || poll_titles || next_retry.is_some_and(|at| at <= now);
        let (graph, apps) = &*snapshot.get_or_insert_with(|| {
            let g = mon.graph();
            let apps = group_streams(&g, cfg);
            (g, apps)
        });
        let mut host = Live {
            cfg,
            graph,
            windows: Windows::new(&mut sway_failing),
            seq: &mut seq,
            finish_async,
        };
        tracker.update(&mut host, reevaluate.then_some(apps), now);
    }
    Ok(())
}

fn finish(cfg: &Config, rec: Recording, unexpected: bool, stop_by: &OnceLock<Instant>) {
    let f = match rec.stop(unexpected) {
        Outcome::Saved(f) => f,
        Outcome::Partial(path) => {
            eprintln!("callrec: partial recording kept: {}", path.display());
            return;
        }
        Outcome::Failed(path) => {
            eprintln!("callrec: no recording saved: {}", path.display());
            return;
        }
    };
    eprintln!(
        "callrec: saved [{}] {} ({}s)",
        f.app,
        f.path.display(),
        (f.ended - f.started).num_seconds()
    );
    notify(cfg, "Call recording saved", &f.path.display().to_string());
    run_hooks(cfg, &f, stop_by);
}
