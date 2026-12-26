//! The EAV ARC board (<https://github.com/alexraddas/eav-arc>): eight HDMI
//! outputs, each playing one EAV-Bridge channel into an amplifier over ARC.
//! HomeControl sees an `avswitch`: input 1000 + channel, outputs 2001 to 2008.
//! The board's HTTP API is described in its `API.md`; firmware 0.3 or later.
use anyhow::{Context, anyhow, bail};
use async_trait::async_trait;
use hc_driver_sdk::Driver;
use hc_driver_sdk::ctx::Ctx;
use hc_driver_sdk::http;
use hc_driver_sdk::protocol::{Json, Status};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const PORTS: u32 = 8;
/// More presses than any amp needs from one end to the other.
const MAX_PRESSES: u32 = 110;

#[derive(Clone, Debug, PartialEq)]
pub struct Port {
    pub number: u32,
    pub fitted: bool,
    /// 0 = off.
    pub channel: u32,
    pub streaming: bool,
    pub amp: bool,
    pub arc: bool,
    pub volume: Option<u32>,
    pub muted: Option<bool>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Board {
    pub uptime_s: u64,
    pub ports: Vec<Port>,
}

fn parse_port(v: &Value) -> Option<Port> {
    let flag = |k: &str| v.get(k).and_then(Value::as_bool);
    let num = |k: &str| {
        v.get(k)
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
    };
    Some(Port {
        number: num("port").filter(|n| (1..=PORTS).contains(n))?,
        fitted: flag("fitted")?,
        channel: num("channel")?,
        streaming: flag("streaming")?,
        amp: flag("amp_connected")?,
        arc: flag("arc")?,
        volume: num("volume"),
        muted: flag("muted"),
    })
}

pub fn parse_board(body: &str) -> Option<Board> {
    let v: Value = serde_json::from_str(body).ok()?;
    let ports: Vec<Port> = v
        .get("ports")?
        .as_array()?
        .iter()
        .map(parse_port)
        .collect::<Option<_>>()?;
    (!ports.is_empty()).then_some(Board {
        uptime_s: v.get("uptime_s")?.as_u64()?,
        ports,
    })
}

/// Volume and mute from a CEC Report Audio Status ("50 7A 11").
pub fn parse_audio_status(reply: &str) -> Option<(u32, bool)> {
    let b: Vec<u8> = reply
        .split(' ')
        .map(|h| u8::from_str_radix(h, 16).ok())
        .collect::<Option<_>>()?;
    match b[..] {
        [_, 0x7A, s] if s & 0x7F <= 100 => Some((u32::from(s & 0x7F), s & 0x80 != 0)),
        _ => None,
    }
}

/// Which way to press, or `None` when another press would not get closer.
/// `step` is what a press was last seen to change.
pub fn next_press(now: u32, target: u32, step: u32) -> Option<&'static str> {
    // Silence means silence, not one step short of it.
    let close = if target == 0 { 0 } else { step.max(1) };
    if now.abs_diff(target) * 2 <= close {
        None
    } else if now < target {
        Some("volume_up")
    } else {
        Some("volume_down")
    }
}

fn number(params: &Json, name: &str) -> Option<f64> {
    match params.get(name)? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
    .filter(|n| n.is_finite() && *n >= 0.0)
}

fn obj(v: Value) -> Json {
    match v {
        Value::Object(o) => o,
        _ => Json::new(),
    }
}

#[derive(Default)]
struct St {
    online: Option<bool>,
    board: Option<Board>,
    /// Outputs switched from here: put back if the board restarts.
    ours: BTreeSet<u32>,
}

struct Inner {
    ctx: Ctx,
    binding: u32,
    host: String,
    port: u16,
    st: Mutex<St>,
    /// One request at a time, applied in order: the board serves few at once,
    /// and an older reading must not overwrite a newer one.
    io: tokio::sync::Mutex<()>,
    /// Counts volume requests per output, so a newer one ends an older one.
    volume_turn: [AtomicU64; PORTS as usize],
}

pub struct EavArc(Arc<Inner>);

impl EavArc {
    pub fn new(ctx: Ctx) -> Self {
        let d = ctx.device();
        let binding = d.proxies.first().map(|p| p.binding_id).unwrap_or(5001);
        let host = match ctx.prop("Host").trim() {
            "" => d.address.clone().unwrap_or_default(),
            h => h.to_string(),
        };
        let port = ctx.prop("Port").trim().parse().unwrap_or(80);
        EavArc(Arc::new(Inner {
            ctx,
            binding,
            host,
            port,
            st: Mutex::default(),
            io: tokio::sync::Mutex::default(),
            volume_turn: Default::default(),
        }))
    }
}

impl Inner {
    async fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> anyhow::Result<Value> {
        let body = body.map(Value::to_string);
        let headers = [("Content-Type", "application/json")];
        let mut tries = 0;
        let r = loop {
            let r = http::request_with(
                &self.host,
                self.port,
                method,
                path,
                &headers,
                body.as_deref(),
                Duration::from_secs(6),
            )
            .await;
            match r {
                // The board refuses a connection while it serves two others. Nothing was sent yet.
                Err(e) if tries < 3 && e.to_string().contains("ECONNREFUSED") => {
                    tries += 1;
                    tokio::time::sleep(Duration::from_millis(150 * tries)).await;
                }
                r => break r?,
            }
        };
        let v: Value = serde_json::from_str(&r.body)
            .with_context(|| format!("HTTP {}: not an EAV ARC board's answer", r.status))?;
        if r.status != 200 {
            bail!(
                "{}",
                v.get("error")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or(format!("HTTP {}", r.status))
            );
        }
        Ok(v)
    }

    async fn poll(&self) -> anyhow::Result<()> {
        let _io = self.io.lock().await;
        match self.read_board().await {
            Ok(b) => {
                self.apply(b);
                Ok(())
            }
            Err(e) => {
                let first = {
                    let mut st = self.st.lock().unwrap();
                    st.online.replace(false) != Some(false)
                };
                if first {
                    self.ctx.set_status(Status::Offline, Some(format!("{e:#}")));
                }
                Err(e)
            }
        }
    }

    async fn read_board(&self) -> anyhow::Result<Board> {
        let read = async || {
            let v = self.request("GET", "/api/v1/status", None).await?;
            parse_board(&v.to_string()).ok_or_else(|| anyhow!("unrecognised status reply"))
        };
        let b = read().await?;
        // Restarted: it is back on its saved channels. Put back what was chosen here.
        let lost: Vec<(u32, u32)> = {
            let st = self.st.lock().unwrap();
            match &st.board {
                Some(old) if b.uptime_s < old.uptime_s => old
                    .ports
                    .iter()
                    .filter(|p| st.ours.contains(&p.number))
                    .filter(|p| {
                        b.ports
                            .iter()
                            .any(|n| n.number == p.number && n.channel != p.channel)
                    })
                    .map(|p| (p.number, p.channel))
                    .collect(),
                _ => vec![],
            }
        };
        if lost.is_empty() {
            return Ok(b);
        }
        self.ctx.info(format!(
            "the board restarted: putting back {} channel(s)",
            lost.len()
        ));
        for (port, channel) in lost {
            self.put_channel(port, channel).await?;
        }
        read().await
    }

    async fn put_channel(&self, port: u32, channel: u32) -> anyhow::Result<()> {
        let v = self
            .request(
                "PUT",
                &format!("/api/v1/ports/{port}"),
                Some(&json!({ "channel": channel })),
            )
            .await?;
        if v.get("channel").and_then(Value::as_u64) != Some(u64::from(channel)) {
            bail!("the board did not switch output {port} to channel {channel}");
        }
        Ok(())
    }

    /// Publish what changed.
    fn apply(&self, b: Board) {
        let (came_online, old) = {
            let mut st = self.st.lock().unwrap();
            let came = st.online.replace(true) != Some(true);
            (came, st.board.replace(b.clone()))
        };
        if came_online {
            self.ctx.set_status(Status::Online, None);
        }
        if old.as_ref().is_some_and(|o| o.ports == b.ports) {
            return;
        }
        for (p, was) in b
            .ports
            .iter()
            .zip(old.iter().flat_map(|o| &o.ports))
            .filter(|(p, was)| p.number == was.number)
        {
            let output = 2000 + p.number;
            if p.channel != was.channel {
                self.emit(
                    "INPUT_OUTPUT_CHANGED",
                    json!({ "input": 1000 + p.channel, "output": output }),
                );
            }
            if let Some(v) = p.volume.filter(|v| was.volume.is_some_and(|w| w != *v)) {
                self.emit(
                    "VOLUME_LEVEL_CHANGED",
                    json!({ "level": v, "output": output }),
                );
            }
            if let Some(m) = p.muted.filter(|m| was.muted.is_some_and(|w| w != *m)) {
                self.emit("MUTE_CHANGED", json!({ "mute": m, "output": output }));
            }
        }
        self.ctx.update_state(self.binding, state(&b));
    }

    fn emit(&self, name: &str, data: Value) {
        self.ctx.emit(self.binding, name, Some(obj(data)));
    }

    /// The port an OUTPUT parameter means. Without one: the only amp there is.
    fn port_of(&self, params: &Json) -> anyhow::Result<u32> {
        if params.contains_key("OUTPUT") {
            let n = number(params, "OUTPUT").ok_or_else(|| anyhow!("OUTPUT must be a number"))?;
            return port_number(n).ok_or_else(|| anyhow!("output out of range: {n}"));
        }
        let st = self.st.lock().unwrap();
        let mut amps = st
            .board
            .iter()
            .flat_map(|b| &b.ports)
            .filter(|p| p.amp)
            .map(|p| p.number);
        match (amps.next(), amps.next()) {
            (Some(p), None) => Ok(p),
            (None, _) => bail!("no amp is connected"),
            _ => bail!("several amps are connected: say which OUTPUT"),
        }
    }

    /// Send a CEC command. The volume and mute, if the amp answered with them.
    async fn cec(&self, port: u32, command: &str) -> anyhow::Result<Option<(u32, bool)>> {
        let _io = self.io.lock().await;
        let v = self
            .request(
                "POST",
                &format!("/api/v1/ports/{port}/cec"),
                Some(&json!({ "command": command })),
            )
            .await?;
        match v.get("result").and_then(Value::as_str) {
            Some("ack") => Ok(v
                .get("reply")
                .and_then(Value::as_str)
                .and_then(parse_audio_status)),
            Some("no_answer") => bail!("the amp on output {port} didn't answer"),
            _ => bail!("the command to the amp on output {port} failed"),
        }
    }

    async fn known_volume(&self, port: u32) -> anyhow::Result<u32> {
        self.poll().await?;
        let st = self.st.lock().unwrap();
        st.board
            .iter()
            .flat_map(|b| &b.ports)
            .find(|p| p.number == port)
            .and_then(|p| p.volume)
            .ok_or_else(|| anyhow!("the amp on output {port} hasn't said how loud it is"))
    }

    /// CEC has volume keys, not levels: press until as close as they get.
    async fn set_volume(&self, port: u32, target: u32) -> anyhow::Result<()> {
        let turn = &self.volume_turn[port as usize - 1];
        let mine = turn.fetch_add(1, Relaxed) + 1;
        let mut now = self.known_volume(port).await?;
        let mut step = 1;
        let mut still = 0;
        for _ in 0..MAX_PRESSES {
            if turn.load(Relaxed) != mine {
                return Ok(()); // a newer request took over
            }
            let Some(key) = next_press(now, target, step) else {
                break;
            };
            let after = match self.cec(port, key).await? {
                Some((v, _)) => v,
                None => {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    self.known_volume(port).await?
                }
            };
            if after == now {
                still += 1;
                if still == 3 {
                    // At the end of its range, or not listening.
                    self.poll().await?;
                    bail!("the amp on output {port} stays at volume {now}");
                }
                continue;
            }
            still = 0;
            step = after.abs_diff(now);
            // Went past it: as close as it gets.
            let passed = (now < target) != (after < target);
            now = after;
            if passed {
                break;
            }
        }
        self.poll().await
    }

    async fn set_mute(&self, port: u32, on: bool) -> anyhow::Result<()> {
        let got = self
            .cec(port, if on { "mute_on" } else { "mute_off" })
            .await?;
        if got.is_none() {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        self.poll().await?;
        let muted = got.map(|(_, m)| m).or_else(|| {
            let st = self.st.lock().unwrap();
            let mut ports = st.board.iter().flat_map(|b| &b.ports);
            ports.find(|p| p.number == port).and_then(|p| p.muted)
        });
        if muted.is_some_and(|m| m != on) {
            bail!(
                "the amp on output {port} did not {}",
                if on { "mute" } else { "unmute" }
            );
        }
        Ok(())
    }

    async fn set_input(&self, params: &Json) -> anyhow::Result<()> {
        let (i, o) = (number(params, "INPUT"), number(params, "OUTPUT"));
        let channel = i.and_then(channel_number);
        let port = o.and_then(port_number);
        let (Some(channel), Some(port)) = (channel, port) else {
            let show = |n: Option<f64>| n.map_or("none".into(), |n| n.to_string());
            bail!(
                "input/output out of range: INPUT {}, OUTPUT {}",
                show(i),
                show(o)
            );
        };
        {
            let _io = self.io.lock().await;
            self.put_channel(port, channel).await?;
            self.st.lock().unwrap().ours.insert(port);
        }
        self.poll().await
    }
}

/// 1 to 8 from an output's binding id (2001 to 2008) or its number.
fn port_number(n: f64) -> Option<u32> {
    let n = (n.fract() == 0.0 && n < 10_000.0).then_some(n as u32)?;
    let n = if (2001..=2000 + PORTS).contains(&n) {
        n - 2000
    } else {
        n
    };
    (1..=PORTS).contains(&n).then_some(n)
}

/// A bridge channel from an input's binding id (1000 + channel) or its number. 0 is off.
fn channel_number(n: f64) -> Option<u32> {
    let n = (n.fract() == 0.0 && n < 2000.0).then_some(n as u32)?;
    Some(n % 1000)
}

fn state(b: &Board) -> Json {
    let by_output = |f: &dyn Fn(&Port) -> Option<Value>| -> BTreeMap<String, Value> {
        b.ports
            .iter()
            .filter_map(|p| Some(((2000 + p.number).to_string(), f(p)?)))
            .collect()
    };
    let mut s = obj(json!({
        "power": true,
        "routes": by_output(&|p| (p.fitted && p.channel != 0).then(|| json!(1000 + p.channel))),
        "streaming": by_output(&|p| Some(json!(p.streaming))),
        "amps": by_output(&|p| p.amp.then(|| json!(if p.arc { "playing" } else { "connected" }))),
        "volumes": by_output(&|p| p.volume.map(Value::from)),
        "mutes": by_output(&|p| p.muted.map(Value::from)),
    }));
    // One amp: its volume is the board's.
    let mut amps = b.ports.iter().filter(|p| p.amp);
    if let (Some(p), None) = (amps.next(), amps.next()) {
        if let (Some(v), Some(m)) = (p.volume, p.muted) {
            s.insert("volume".into(), json!(v));
            s.insert("mute".into(), json!(m));
        }
    }
    s
}

#[async_trait]
impl Driver for EavArc {
    async fn start(self: Arc<Self>) -> anyhow::Result<()> {
        let me = &self.0;
        if me.host.is_empty() {
            me.ctx
                .set_status(Status::Error, Some("set the board's address (Host)".into()));
            return Ok(());
        }
        let _ = me.poll().await; // reported by the poll itself
        let every = me.ctx.prop("Poll Interval (ms)").trim().parse::<u64>();
        let every = Duration::from_millis(every.unwrap_or(2000).max(500));
        let inner = me.clone();
        me.ctx.every(every, move || {
            let inner = inner.clone();
            async move {
                let _ = inner.poll().await;
            }
        });
        Ok(())
    }

    async fn command(&self, _binding: u32, command: &str, params: &Json) -> anyhow::Result<()> {
        let me = &self.0;
        if me.host.is_empty() {
            bail!("set the board's address (Host)");
        }
        match command {
            // The board is always on, and an amp wakes by itself when sound arrives.
            "ON" | "OFF" => Ok(()),
            "SET_INPUT" => me.set_input(params).await,
            "SET_VOLUME_LEVEL" => {
                let level = number(params, "LEVEL")
                    .filter(|l| *l <= 100.0)
                    .ok_or_else(|| anyhow!("LEVEL must be 0 to 100"))?;
                me.set_volume(me.port_of(params)?, level.round() as u32)
                    .await
            }
            "MUTE_ON" | "MUTE_OFF" => me.set_mute(me.port_of(params)?, command == "MUTE_ON").await,
            other => bail!("unsupported command {other}"),
        }
    }
}

#[cfg(test)]
mod tests;
