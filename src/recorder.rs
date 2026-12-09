//! One recording = `pw-record --target 0` (unlinked 2ch node) piped into `callrec encode`.
//! We link: app capture-stream monitor ports -> input_FL (local mic),
//!          app playback-stream output ports  -> input_FR (remote side).
use crate::cmd::{output_with_timeout, wait_or_kill};
use crate::config::Config;
use crate::detect::{AppStreams, OWN_PREFIX};
use crate::graph::Graph;
use crate::opus;
use anyhow::{Context, Result};
use chrono::{DateTime, Local};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::OpenOptions;
use std::io::ErrorKind;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

pub struct Recording {
    pub app: String,
    pub label: String,
    pub path: PathBuf,
    pub node_name: String,
    pub started: DateTime<Local>,
    pw: Child,
    enc: Child,
}

pub enum Outcome {
    Saved(Finished),
    Partial(PathBuf),
    Failed(PathBuf),
}

pub struct Finished {
    pub app: String,
    pub label: String,
    pub path: PathBuf,
    pub started: DateTime<Local>,
    pub ended: DateTime<Local>,
}

fn sanitize(s: &str) -> String {
    let s: String = s
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    s.trim_matches('-').chars().take(40).collect()
}

fn reserve_path(dir: &Path, stem: &str) -> Result<PathBuf> {
    let mut path = dir.join(format!("{stem}.ogg"));
    let mut suffix = 2;
    loop {
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(_) => return Ok(path),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                path = dir.join(format!("{stem}_{suffix}.ogg"));
                suffix += 1;
            }
            Err(e) => return Err(e).with_context(|| format!("reserving {}", path.display())),
        }
    }
}

fn discard_reservation(path: &Path) {
    if let Err(e) = std::fs::remove_file(path)
        && e.kind() != ErrorKind::NotFound
    {
        eprintln!("callrec: cannot remove {}: {e}", path.display());
    }
}

impl Recording {
    /// `name` goes into the file name; `label` into the title metadata.
    pub fn start(
        cfg: &Config,
        app: &AppStreams,
        label: &str,
        name: &str,
        seq: u64,
    ) -> Result<Recording> {
        let dir = &cfg.output_dir;
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        let started = Local::now();
        let path = reserve_path(
            dir,
            &format!("{}_{}", started.format("%Y-%m-%d_%H-%M-%S"), sanitize(name)),
        )?;
        let node_name = format!("{OWN_PREFIX}{}-{seq}", std::process::id());

        let mut pw = Command::new("pw-record")
            .args(["--target", "0", "--raw", "--format", "f32", "--channel-map", "FL,FR"])
            .args(["--rate", &opus::RATE.to_string(), "--channels", &opus::CHANNELS.to_string()])
            .arg("-P")
            .arg(format!(
                "{{ node.name = \"{node_name}\" node.description = \"Call recorder\" media.role = \"Production\" }}"
            ))
            .arg("-")
            .stdout(Stdio::piped())
            .stdin(Stdio::null())
            .process_group(0)
            .spawn()
            .inspect_err(|_| discard_reservation(&path))
            .context("spawning pw-record")?;
        let pcm = pw.stdout.take().expect("piped stdout");

        // /proc/self/exe uses the running binary even if an upgrade replaced it on disk.
        let program =
            std::env::var_os("CALLREC_ENCODER").unwrap_or_else(|| "/proc/self/exe".into());
        let enc = Command::new(program)
            .arg0("callrec")
            .arg("encode")
            .arg(cfg.bitrate.to_string())
            .arg(format!("title={label}"))
            .arg(format!("application={}", app.key))
            .arg(format!("date={}", started.to_rfc3339()))
            .arg("comment=left: local microphone, right: remote (app output)")
            .arg(&path)
            .stdin(Stdio::from(pcm))
            .process_group(0)
            .spawn();
        let enc = match enc {
            Ok(enc) => enc,
            Err(e) => {
                let _ = pw.kill();
                let _ = pw.wait();
                discard_reservation(&path);
                return Err(e).context("spawning the encoder");
            }
        };

        Ok(Recording {
            app: app.key.clone(),
            label: label.into(),
            path,
            node_name,
            started,
            pw,
            enc,
        })
    }

    /// Make our node's input links exactly match the app's current streams.
    /// False if a command failed and needs a timed retry. Missing ports need a graph event instead.
    pub fn sync_links(&self, g: &Graph, app: &AppStreams) -> bool {
        let plan = link_plan(g, &self.node_name, app);
        let mut ok = true;
        for link_id in &plan.delete {
            ok &= pw_link(&["-d", &link_id.to_string()]);
        }
        for (out, inp) in &plan.create {
            ok &= pw_link(&[&out.to_string(), &inp.to_string()]);
        }
        ok
    }

    /// False if pw-record or the encoder died on its own.
    pub fn is_alive(&mut self) -> bool {
        matches!(self.pw.try_wait(), Ok(None)) && matches!(self.enc.try_wait(), Ok(None))
    }

    /// Stop capture, let the encoder finalize the file.
    pub fn stop(mut self, unexpected: bool) -> Outcome {
        // is_alive may already have reaped a dead child. Never signal a recycled PID.
        let capturing = matches!(self.pw.try_wait(), Ok(None));
        if capturing {
            signal(&self.pw, libc::SIGINT);
        }
        let capture_status = wait_or_kill(&mut self.pw, Duration::from_secs(3));
        let capture_ok = match capture_status {
            Some(s) if s.success() || (capturing && s.signal() == Some(libc::SIGINT)) => true,
            Some(s) => {
                eprintln!("callrec: pw-record for {} exited with {s}", self.app);
                false
            }
            None => {
                eprintln!("callrec: pw-record for {} did not stop in time", self.app);
                false
            }
        };
        // The encoder sees EOF on stdin and writes the last page.
        let encoded = wait_or_kill(&mut self.enc, Duration::from_secs(10));
        match self.path.metadata() {
            Ok(m) if m.is_file() && m.len() == 0 => {
                discard_reservation(&self.path);
                return Outcome::Failed(self.path);
            }
            Ok(m) if m.is_file() => (),
            _ => return Outcome::Failed(self.path),
        }
        if unexpected || !capturing || !capture_ok || !encoded.is_some_and(|s| s.success()) {
            return Outcome::Partial(self.path);
        }
        Outcome::Saved(Finished {
            app: self.app,
            label: self.label,
            path: self.path,
            started: self.started,
            ended: Local::now(),
        })
    }
}

/// Link changes for one recorder node: link ids to remove, (output port, input port) to add.
#[derive(Debug, Default, PartialEq)]
struct LinkPlan {
    delete: Vec<u32>,
    create: Vec<(u32, u32)>,
}

/// What makes the inputs of the recorder node `node_name` exactly match the app's streams:
/// capture-stream monitor ports into input_FL, playback-stream output ports into input_FR.
/// Empty while the recorder node or its input ports are not in the graph yet.
fn link_plan(g: &Graph, node_name: &str, app: &AppStreams) -> LinkPlan {
    let Some(rec) = g.node_by_name(node_name) else {
        return LinkPlan::default();
    };
    let (Some(in_l), Some(in_r)) = (g.port(rec.id, "input_FL"), g.port(rec.id, "input_FR")) else {
        return LinkPlan::default();
    };
    let mics = app.mics.iter().map(|&m| (m, true, in_l.id));
    let players = app.players.iter().map(|&p| (p, false, in_r.id));
    let want: BTreeSet<(u32, u32)> = mics
        .chain(players)
        .filter_map(|(node, monitor, input)| Some((g.pick_output(node, monitor)?.id, input)))
        .collect();
    let have: BTreeMap<(u32, u32), u32> = g
        .links
        .iter()
        .filter(|l| l.in_node == rec.id)
        .map(|l| ((l.out_port, l.in_port), l.id))
        .collect();
    LinkPlan {
        delete: have
            .iter()
            .filter(|(pair, _)| !want.contains(pair))
            .map(|(_, &id)| id)
            .collect(),
        create: want
            .into_iter()
            .filter(|pair| !have.contains_key(pair))
            .collect(),
    }
}

/// A pw-link that takes longer than this is stuck; the caller's loop must keep running.
const PW_LINK_TIMEOUT: Duration = Duration::from_secs(2);

/// The graph snapshot lags our own commands and the apps' streams, so these failures mean the
/// graph already moved on: the link exists (EEXIST), or a port or link is gone (ENOENT) and a
/// graph event will bring the next sync. Neither needs a timed retry.
fn already_settled(stderr: &str) -> bool {
    stderr.contains("File exists") || stderr.contains("No such file or directory")
}

fn pw_link(args: &[&str]) -> bool {
    // LC_ALL=C keeps the strerror text that already_settled matches on.
    let out = output_with_timeout(
        Command::new("pw-link").args(args).env("LC_ALL", "C"),
        PW_LINK_TIMEOUT,
    );
    match out {
        Ok(o) if o.status.success() => return true,
        Ok(o) => {
            let stderr = String::from_utf8_lossy(&o.stderr);
            if already_settled(&stderr) {
                return true;
            }
            eprintln!("callrec: pw-link {}: {}", args.join(" "), stderr.trim());
        }
        Err(e) => eprintln!("callrec: pw-link: {e}"),
    }
    false
}

fn signal(c: &Child, sig: i32) {
    // SAFETY: plain kill(2) on our own child's pid.
    unsafe {
        libc::kill(c.id() as i32, sig);
    }
}

/// Run every executable in the hooks dir, all at once, started in name order:
/// `hook <file>` plus CALLREC_* env vars. Returns when they have all exited, so the caller's
/// thread keeps the process alive for them. Once `stop_by` is set (shutdown) and has passed,
/// the hooks still running are left behind instead.
pub fn run_hooks(cfg: &Config, f: &Finished, stop_by: &OnceLock<Instant>) {
    let Ok(entries) = std::fs::read_dir(&cfg.hooks_dir) else {
        return;
    };
    let mut hooks: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            use std::os::unix::fs::PermissionsExt;
            p.is_file()
                && p.metadata()
                    .map(|m| m.permissions().mode() & 0o111 != 0)
                    .unwrap_or(false)
        })
        .collect();
    hooks.sort();
    let mut running: Vec<(PathBuf, Child)> = vec![];
    for hook in hooks {
        let res = Command::new(&hook)
            .arg(&f.path)
            .env("CALLREC_FILE", &f.path)
            .env("CALLREC_APP", &f.app)
            .env("CALLREC_TITLE", &f.label)
            .env("CALLREC_STARTED_AT", f.started.to_rfc3339())
            .env("CALLREC_ENDED_AT", f.ended.to_rfc3339())
            .env(
                "CALLREC_DURATION_SECS",
                (f.ended - f.started).num_seconds().to_string(),
            )
            .env("CALLREC_CHANNELS", "left=local,right=remote")
            .stdin(Stdio::null())
            .spawn();
        match res {
            Ok(child) => running.push((hook, child)),
            Err(e) => eprintln!("callrec: hook {}: {e}", hook.display()),
        }
    }
    loop {
        running.retain_mut(|(hook, child)| match child.try_wait() {
            Ok(None) => true,
            Ok(Some(st)) => {
                if !st.success() {
                    eprintln!("callrec: hook {} exited with {st}", hook.display());
                }
                false
            }
            Err(e) => {
                eprintln!("callrec: hook {}: {e}", hook.display());
                false
            }
        });
        if running.is_empty() {
            return;
        }
        if stop_by.get().is_some_and(|t| Instant::now() >= *t) {
            for (hook, _) in &running {
                eprintln!(
                    "callrec: hook {} still running at shutdown; not waiting for it",
                    hook.display()
                );
            }
            return;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

pub fn notify(cfg: &Config, summary: &str, body: &str) {
    if !cfg.notify {
        return;
    }
    let (summary, body) = (summary.to_string(), body.to_string());
    std::thread::spawn(move || {
        let _ = Command::new("notify-send")
            .args(["-a", "callrec", "-i", "media-record", &summary, &body])
            .status();
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::{Link, Node, Port};

    const REC: &str = "callrec-1-1";
    // Node ids; port ids below are node * 10 + n.
    const MIC: u32 = 1;
    const MIC2: u32 = 2;
    const PLAYER: u32 = 3;
    const PLAYER2: u32 = 4;
    const OTHER: u32 = 8;
    const RECORDER: u32 = 9;
    const IN_L: u32 = 90;
    const IN_R: u32 = 91;

    fn port(id: u32, node_id: u32, name: &str, channel: &str) -> Port {
        Port {
            id,
            node_id,
            output: !name.starts_with("input_"),
            is_monitor: name.starts_with("monitor_"),
            name: name.into(),
            channel: channel.into(),
        }
    }

    fn link(id: u32, out_port: u32, in_port: u32, in_node: u32) -> Link {
        Link {
            id,
            out_port,
            in_port,
            in_node,
        }
    }

    /// Two capture streams (stereo and mono), two stereo playback streams, the recorder.
    fn graph(links: Vec<Link>) -> Graph {
        Graph {
            nodes: vec![Node {
                id: RECORDER,
                node_name: REC.into(),
                ..Default::default()
            }],
            ports: vec![
                port(10, MIC, "input_FL", "FL"),
                port(11, MIC, "input_FR", "FR"),
                port(13, MIC, "monitor_FR", "FR"),
                port(12, MIC, "monitor_FL", "FL"),
                port(20, MIC2, "input_MONO", "MONO"),
                port(21, MIC2, "monitor_MONO", "MONO"),
                port(31, PLAYER, "output_FR", "FR"),
                port(30, PLAYER, "output_FL", "FL"),
                port(40, PLAYER2, "output_FL", "FL"),
                port(41, PLAYER2, "output_FR", "FR"),
                port(IN_L, RECORDER, "input_FL", "FL"),
                port(IN_R, RECORDER, "input_FR", "FR"),
            ],
            links,
        }
    }

    fn app(mics: &[u32], players: &[u32]) -> AppStreams {
        AppStreams {
            mics: mics.into(),
            players: players.into(),
            ..Default::default()
        }
    }

    #[test]
    fn mic_monitors_go_left_and_playback_outputs_go_right() {
        let plan = link_plan(&graph(vec![]), REC, &app(&[MIC, MIC2], &[PLAYER, PLAYER2]));
        assert!(plan.delete.is_empty());
        // One port per stream: the FL (or MONO) monitor of a mic, the FL output of a player.
        assert_eq!(
            plan.create,
            [(12, IN_L), (21, IN_L), (30, IN_R), (40, IN_R)]
        );
    }

    #[test]
    fn existing_links_are_kept_and_stale_or_misrouted_ones_removed() {
        let g = graph(vec![
            link(100, 12, IN_L, RECORDER), // wanted, already there
            link(101, 40, IN_R, RECORDER), // PLAYER2 is no longer one of the app's streams
            link(102, 30, IN_L, RECORDER), // playback on the mic channel
            link(103, 13, IN_L, RECORDER), // second channel of the same mic
            link(104, 30, 80, OTHER),      // someone else's link from the same port
        ]);
        let plan = link_plan(&g, REC, &app(&[MIC], &[PLAYER]));
        assert_eq!(plan.delete, [103, 102, 101]);
        assert_eq!(plan.create, [(30, IN_R)]);
        // Converged: nothing to do.
        let g = graph(vec![
            link(100, 12, IN_L, RECORDER),
            link(105, 30, IN_R, RECORDER),
        ]);
        assert_eq!(
            link_plan(&g, REC, &app(&[MIC], &[PLAYER])),
            LinkPlan::default()
        );
    }

    #[test]
    fn nothing_is_planned_until_the_recorder_and_stream_ports_exist() {
        let call = app(&[MIC], &[PLAYER]);
        assert_eq!(
            link_plan(&graph(vec![]), "callrec-1-2", &call),
            LinkPlan::default()
        );
        let mut g = graph(vec![]);
        g.ports.retain(|p| p.id != IN_R);
        assert_eq!(link_plan(&g, REC, &call), LinkPlan::default());
        // A stream whose ports have not appeared yet is skipped; the other is linked.
        let mut g = graph(vec![]);
        g.ports.retain(|p| p.node_id != PLAYER);
        assert_eq!(link_plan(&g, REC, &call).create, [(12, IN_L)]);
        // The app losing all streams unlinks everything.
        let g = graph(vec![link(100, 12, IN_L, RECORDER)]);
        assert_eq!(link_plan(&g, REC, &app(&[], &[])).delete, [100]);
    }
}
