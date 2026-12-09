//! PipeWire graph, from `pw-dump` (one-shot) or `pw-dump --monitor` (live).
use anyhow::{Context, Result, bail};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::Duration;

#[derive(Debug, Clone, Default)]
pub struct Node {
    pub id: u32,
    pub media_class: String,
    pub node_name: String,
    /// Lowercased process binary, falling back to application name / node name.
    pub app_key: String,
    pub app_name: String,
    pub media_name: String,
    /// Capture stream recording a sink monitor (not a microphone).
    pub capture_sink: bool,
    /// Peak-meter style stream (e.g. pavucontrol level meters).
    pub monitor: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Port {
    pub id: u32,
    pub node_id: u32,
    pub output: bool,
    pub name: String,
    pub channel: String,
    pub is_monitor: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Link {
    pub id: u32,
    pub out_port: u32,
    pub in_port: u32,
    pub in_node: u32,
}

#[derive(Debug, Clone, Default)]
pub struct Graph {
    pub nodes: Vec<Node>,
    pub ports: Vec<Port>,
    pub links: Vec<Link>,
}

fn s(props: &Map<String, Value>, k: &str) -> String {
    match props.get(k) {
        Some(Value::String(v)) => v.clone(),
        Some(Value::Null) | None => String::new(),
        Some(v) => v.to_string(),
    }
}

fn b(props: &Map<String, Value>, k: &str) -> bool {
    match props.get(k) {
        Some(Value::Bool(v)) => *v,
        Some(Value::String(v)) => v == "true" || v == "1",
        _ => false,
    }
}

impl Graph {
    pub fn snapshot() -> Result<Graph> {
        let out = Command::new("pw-dump")
            .arg("--no-colors")
            .output()
            .context("running pw-dump")?;
        if !out.status.success() {
            bail!(
                "pw-dump failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        let objs: Vec<Value> =
            serde_json::from_slice(&out.stdout).context("parsing pw-dump output")?;
        Ok(Self::from_objects(&objs))
    }

    pub fn from_objects<'a>(objs: impl IntoIterator<Item = &'a Value>) -> Graph {
        let empty = Map::new();
        let mut g = Graph::default();
        for o in objs {
            let Some(id) = o["id"].as_u64().map(|v| v as u32) else {
                continue;
            };
            let info = &o["info"];
            let props = info["props"].as_object().unwrap_or(&empty);
            match o["type"].as_str().unwrap_or("") {
                "PipeWire:Interface:Node" => {
                    let node_name = s(props, "node.name");
                    let app_name = s(props, "application.name");
                    // The PipeWire ALSA plugin names streams "PipeWire ALSA [binary]" and sets no binary.
                    let app_name = match app_name
                        .strip_prefix("PipeWire ALSA [")
                        .and_then(|r| r.strip_suffix(']'))
                    {
                        Some(inner) if !inner.is_empty() => inner.to_string(),
                        _ => app_name,
                    };
                    let binary = s(props, "application.process.binary");
                    let key = [&binary, &app_name, &node_name]
                        .into_iter()
                        .find(|v| !v.is_empty())
                        .cloned()
                        .unwrap_or_default()
                        .to_lowercase();
                    g.nodes.push(Node {
                        id,
                        media_class: s(props, "media.class"),
                        app_name: if app_name.is_empty() {
                            key.clone()
                        } else {
                            app_name
                        },
                        app_key: key,
                        node_name,
                        media_name: s(props, "media.name"),
                        capture_sink: b(props, "stream.capture.sink"),
                        monitor: b(props, "stream.monitor"),
                    });
                }
                "PipeWire:Interface:Port" => {
                    let name = s(props, "port.name");
                    g.ports.push(Port {
                        id,
                        node_id: props.get("node.id").and_then(Value::as_u64).unwrap_or(0) as u32,
                        output: info["direction"].as_str() == Some("output"),
                        is_monitor: b(props, "port.monitor") || name.starts_with("monitor_"),
                        channel: s(props, "audio.channel"),
                        name,
                    });
                }
                "PipeWire:Interface:Link" => {
                    let n = |k: &str| info[k].as_u64().unwrap_or(0) as u32;
                    g.links.push(Link {
                        id,
                        out_port: n("output-port-id"),
                        in_port: n("input-port-id"),
                        in_node: n("input-node-id"),
                    });
                }
                _ => {}
            }
        }
        g
    }

    pub fn node_by_name(&self, name: &str) -> Option<&Node> {
        self.nodes.iter().find(|n| n.node_name == name)
    }

    pub fn port(&self, node_id: u32, name: &str) -> Option<&Port> {
        self.ports
            .iter()
            .find(|p| p.node_id == node_id && p.name == name)
    }

    /// One output port of `node_id` (monitor or regular), preferring FL/MONO so a
    /// stereo source is not summed twice into one recording channel.
    pub fn pick_output(&self, node_id: u32, monitor: bool) -> Option<&Port> {
        self.ports
            .iter()
            .filter(|p| p.node_id == node_id && p.output && p.is_monitor == monitor)
            .min_by_key(|p| (!matches!(p.channel.as_str(), "FL" | "MONO"), p.id))
    }
}

/// Messages on the main loop's channel.
pub enum Msg {
    /// Changed PipeWire objects from the monitor.
    Batch(Vec<Value>),
    /// The PipeWire monitor exited.
    Eof,
    /// Stop request (signal).
    Term,
}

/// Live object map fed by a long-running `pw-dump --monitor` (no polling cost).
pub struct Monitor {
    child: Child,
    objects: BTreeMap<u64, Value>,
}

/// Why waiting cannot go on.
pub enum Stop {
    /// The PipeWire monitor exited.
    Dead,
    Term,
}

impl Monitor {
    /// Batches are sent to `tx`, followed by `Msg::Eof` when pw-dump exits.
    pub fn spawn(tx: Sender<Msg>) -> Result<Monitor> {
        let mut child = Command::new("pw-dump")
            .args(["--monitor", "--no-colors"])
            .stdout(Stdio::piped())
            .stdin(Stdio::null())
            .spawn()
            .context("spawning pw-dump --monitor")?;
        let out = child.stdout.take().expect("piped stdout");
        std::thread::spawn(move || {
            // Output is a stream of JSON arrays: full dump first, then changed/removed objects.
            for batch in serde_json::Deserializer::from_reader(std::io::BufReader::new(out))
                .into_iter::<Vec<Value>>()
            {
                match batch {
                    Ok(b) => {
                        if tx.send(Msg::Batch(b)).is_err() {
                            return;
                        }
                    }
                    Err(e) => {
                        eprintln!("callrec: pw-dump stream: {e}");
                        break;
                    }
                }
            }
            let _ = tx.send(Msg::Eof);
        });
        Ok(Monitor {
            child,
            objects: BTreeMap::new(),
        })
    }

    /// Apply pending changes; false if the timeout elapsed without a graph update.
    pub fn wait(&mut self, rx: &Receiver<Msg>, timeout: Option<Duration>) -> Result<bool, Stop> {
        let first = match timeout {
            Some(t) => match rx.recv_timeout(t) {
                Ok(m) => m,
                Err(RecvTimeoutError::Timeout) => return Ok(false),
                Err(RecvTimeoutError::Disconnected) => return Err(Stop::Dead),
            },
            None => match rx.recv() {
                Ok(m) => m,
                Err(_) => return Err(Stop::Dead),
            },
        };
        for msg in std::iter::once(first).chain(rx.try_iter()) {
            match msg {
                Msg::Batch(b) => self.apply(b),
                Msg::Eof => return Err(Stop::Dead),
                Msg::Term => return Err(Stop::Term),
            }
        }
        Ok(true)
    }

    fn apply(&mut self, batch: Vec<Value>) {
        for o in batch {
            let Some(id) = o["id"].as_u64() else { continue };
            if o.get("info").is_some_and(Value::is_null) {
                self.objects.remove(&id);
            } else {
                self.objects.insert(id, o);
            }
        }
    }

    pub fn graph(&self) -> Graph {
        Graph::from_objects(self.objects.values())
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn output_selection_prefers_channel_then_lowest_id_among_eligible_ports() {
        let port = |id, node_id, output, is_monitor, channel: &str| Port {
            id,
            node_id,
            output,
            is_monitor,
            channel: channel.into(),
            ..Default::default()
        };
        let g = Graph {
            ports: vec![
                port(1, 7, false, false, "FL"),
                port(2, 8, true, false, "FL"),
                port(3, 7, true, true, "FR"),
                port(4, 7, true, false, "FR"),
                port(6, 7, true, false, "FL"),
                port(5, 7, true, false, "MONO"),
            ],
            ..Default::default()
        };
        assert_eq!(g.pick_output(7, false).unwrap().id, 5);
        assert_eq!(g.pick_output(7, true).unwrap().id, 3);
        assert!(g.pick_output(9, false).is_none());
    }

    #[test]
    fn alsa_plugin_stream_keyed_by_program() {
        let o = json!({"id": 7, "type": "PipeWire:Interface:Node", "info": {"props": {
            "node.name": "alsa_capture.audacity", "application.name": "PipeWire ALSA [audacity]"}}});
        let g = Graph::from_objects([&o]);
        assert_eq!(g.nodes[0].app_key, "audacity");
        assert_eq!(g.nodes[0].app_name, "audacity");
    }
}
