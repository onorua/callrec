//! One recording = `pw-record --target 0` (unlinked 2ch node) piped into ffmpeg/Opus.
//! We link: app capture-stream monitor ports -> input_FL (local mic),
//!          app playback-stream output ports  -> input_FR (remote side).
use crate::config::Config;
use crate::detect::{AppStreams, OWN_PREFIX};
use crate::graph::Graph;
use anyhow::{Context, Result};
use chrono::{DateTime, Local};
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

pub struct Recording {
    pub app: String,
    pub label: String,
    pub path: PathBuf,
    pub node_name: String,
    pub started: DateTime<Local>,
    pw: Child,
    ff: Child,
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
        .map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
        .collect();
    s.trim_matches('-').chars().take(40).collect()
}

fn unique_path(dir: &Path, stem: &str) -> PathBuf {
    let mut p = dir.join(format!("{stem}.ogg"));
    let mut i = 2;
    while p.exists() {
        p = dir.join(format!("{stem}_{i}.ogg"));
        i += 1;
    }
    p
}

impl Recording {
    /// `name` goes into the file name; `label` into the title metadata.
    pub fn start(cfg: &Config, app: &AppStreams, label: &str, name: &str, seq: u64) -> Result<Recording> {
        let dir = cfg.output_dir();
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let started = Local::now();
        let path = unique_path(
            &dir,
            &format!("{}_{}", started.format("%Y-%m-%d_%H-%M-%S"), sanitize(name)),
        );
        let node_name = format!("{OWN_PREFIX}{}-{seq}", std::process::id());

        let mut pw = Command::new("pw-record")
            .args(["--target", "0", "--raw", "--format", "f32", "--rate", "48000"])
            .args(["--channels", "2", "--channel-map", "FL,FR"])
            .arg("-P")
            .arg(format!(
                "{{ node.name = \"{node_name}\" node.description = \"Call recorder\" media.role = \"Production\" }}"
            ))
            .arg("-")
            .stdout(Stdio::piped())
            .stdin(Stdio::null())
            .process_group(0)
            .spawn()
            .context("spawning pw-record")?;
        let pcm = pw.stdout.take().expect("piped stdout");

        let ff = Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-nostdin"])
            .args(["-f", "f32le", "-ar", "48000", "-ac", "2", "-i", "pipe:0"])
            .args(["-c:a", "libopus", "-b:a", &cfg.bitrate])
            // ~30% less encoder CPU than the defaults (10, 20 ms) with no audible loss for speech.
            .args(["-compression_level", "5", "-frame_duration", "60"])
            .arg("-metadata")
            .arg(format!("title={label}"))
            .arg("-metadata")
            .arg(format!("application={}", app.key))
            .arg("-metadata")
            .arg(format!("date={}", started.to_rfc3339()))
            .arg("-metadata")
            .arg("comment=left: local microphone, right: remote (app output)")
            .arg(&path)
            .stdin(Stdio::from(pcm))
            .process_group(0)
            .spawn();
        let ff = match ff {
            Ok(ff) => ff,
            Err(e) => {
                let _ = pw.kill();
                let _ = pw.wait();
                return Err(e).context("spawning ffmpeg");
            }
        };

        Ok(Recording { app: app.key.clone(), label: label.into(), path, node_name, started, pw, ff })
    }

    /// Make our node's input links exactly match the app's current streams.
    pub fn sync_links(&self, g: &Graph, app: &AppStreams) {
        let Some(rec) = g.node_by_name(&self.node_name) else { return };
        let (Some(in_l), Some(in_r)) = (g.port(rec.id, "input_FL"), g.port(rec.id, "input_FR")) else {
            return;
        };
        let mut want = BTreeSet::new();
        for &m in &app.mics {
            if let Some(p) = g.pick_output(m, true) {
                want.insert((p.id, in_l.id));
            }
        }
        for &p in &app.players {
            if let Some(p) = g.pick_output(p, false) {
                want.insert((p.id, in_r.id));
            }
        }
        let have: BTreeMap<(u32, u32), u32> = g
            .links
            .iter()
            .filter(|l| l.in_node == rec.id)
            .map(|l| ((l.out_port, l.in_port), l.id))
            .collect();
        for (pair, link_id) in &have {
            if !want.contains(pair) {
                pw_link(&["-d", &link_id.to_string()]);
            }
        }
        for (out, inp) in &want {
            if !have.contains_key(&(*out, *inp)) {
                pw_link(&[&out.to_string(), &inp.to_string()]);
            }
        }
    }

    /// False if pw-record or ffmpeg died on its own.
    pub fn is_alive(&mut self) -> bool {
        matches!(self.pw.try_wait(), Ok(None)) && matches!(self.ff.try_wait(), Ok(None))
    }

    /// Stop capture, let ffmpeg finalize the file.
    pub fn stop(mut self) -> Finished {
        signal(&self.pw, libc::SIGINT);
        wait_or_kill(&mut self.pw, Duration::from_secs(3));
        // ffmpeg sees EOF on stdin and writes the trailer.
        if !wait_or_kill(&mut self.ff, Duration::from_secs(10)) {
            eprintln!("callrec: ffmpeg had to be killed; {} may be truncated", self.path.display());
        }
        Finished {
            app: self.app,
            label: self.label,
            path: self.path,
            started: self.started,
            ended: Local::now(),
        }
    }
}

fn pw_link(args: &[&str]) {
    match Command::new("pw-link").args(args).stdout(Stdio::null()).stderr(Stdio::piped()).output() {
        Ok(o) if !o.status.success() => {
            eprintln!("callrec: pw-link {}: {}", args.join(" "), String::from_utf8_lossy(&o.stderr).trim())
        }
        Err(e) => eprintln!("callrec: pw-link: {e}"),
        _ => {}
    }
}

fn signal(c: &Child, sig: i32) {
    // SAFETY: plain kill(2) on our own child's pid.
    unsafe {
        libc::kill(c.id() as i32, sig);
    }
}

/// Wait up to `t`; SIGKILL afterwards. Returns true if it exited by itself.
fn wait_or_kill(c: &mut Child, t: Duration) -> bool {
    let deadline = Instant::now() + t;
    while Instant::now() < deadline {
        if let Ok(Some(_)) = c.try_wait() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = c.kill();
    let _ = c.wait();
    false
}

/// Run every executable in the hooks dir: `hook <file>` plus CALLREC_* env vars. Non-blocking.
pub fn run_hooks(cfg: &Config, f: &Finished) {
    let Ok(entries) = std::fs::read_dir(cfg.hooks_dir()) else { return };
    let mut hooks: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            use std::os::unix::fs::PermissionsExt;
            p.is_file() && p.metadata().map(|m| m.permissions().mode() & 0o111 != 0).unwrap_or(false)
        })
        .collect();
    hooks.sort();
    for hook in hooks {
        let res = Command::new(&hook)
            .arg(&f.path)
            .env("CALLREC_FILE", &f.path)
            .env("CALLREC_APP", &f.app)
            .env("CALLREC_TITLE", &f.label)
            .env("CALLREC_STARTED_AT", f.started.to_rfc3339())
            .env("CALLREC_ENDED_AT", f.ended.to_rfc3339())
            .env("CALLREC_DURATION_SECS", (f.ended - f.started).num_seconds().to_string())
            .env("CALLREC_CHANNELS", "left=local,right=remote")
            .stdin(Stdio::null())
            .spawn();
        match res {
            // Reap in background so hooks can run long (e.g. transcription).
            Ok(mut child) => {
                std::thread::spawn(move || {
                    if let Ok(st) = child.wait() {
                        if !st.success() {
                            eprintln!("callrec: hook {} exited with {st}", hook.display());
                        }
                    }
                });
            }
            Err(e) => eprintln!("callrec: hook {}: {e}", hook.display()),
        }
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

