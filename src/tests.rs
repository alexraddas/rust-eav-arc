use super::*;
use hc_driver_sdk::protocol::{DeviceConfig, ProxyBinding};
use std::collections::HashMap;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc::UnboundedReceiver;

/// A board with a module in ports 1 to 3 and an amp on port 1, two points a press.
struct Fake {
    uptime: u64,
    channels: [u32; 8],
    volume: u32,
    max: u32,
    muted: bool,
    amps: u32,
    deaf: bool,
    refuse_switch: bool,
    got: Vec<String>,
}

type Shared = Arc<Mutex<Fake>>;

fn port_json(f: &Fake, n: u32) -> Value {
    let amp = n <= f.amps;
    json!({ "port": n, "fitted": n <= 3, "channel": f.channels[n as usize - 1], "streaming": n == 1, "delay_ms": 0,
        "source": "link", "amp_connected": amp, "amp_answered": amp, "arc": amp, "link_locked": true, "underruns": 0,
        "volume": amp.then_some(f.volume), "muted": amp.then_some(f.muted) })
}

fn answer(f: &mut Fake, line: &str, head: &str, body: &str) -> (u16, Value) {
    if !line.starts_with("GET") {
        assert!(
            head.to_lowercase()
                .contains("content-type: application/json"),
            "the board wants its content type"
        );
        f.got.push(format!("{line} {body}"));
    }
    let b: Value = serde_json::from_str(body).unwrap_or_default();
    let mut w = line.split(' ');
    let (method, path) = (w.next().unwrap(), w.next().unwrap());
    let port = path
        .split('/')
        .nth(4)
        .and_then(|n| n.parse::<u32>().ok())
        .unwrap_or(0);
    match (method, path.rsplit('/').next().unwrap()) {
        ("GET", "status") => {
            let ports: Vec<Value> = (1..=8).map(|n| port_json(f, n)).collect();
            (
                200,
                json!({ "id": "eav-arc-1234", "uptime_s": f.uptime, "ports": ports }),
            )
        }
        ("PUT", _) => {
            if !f.refuse_switch {
                f.channels[port as usize - 1] = b["channel"].as_u64().unwrap() as u32;
            }
            (200, port_json(f, port))
        }
        ("POST", "cec") if port > f.amps => {
            (409, json!({ "error": "no amp connected to this port" }))
        }
        ("POST", "cec") => {
            if !f.deaf {
                match b["command"].as_str().unwrap() {
                    "volume_up" => f.volume = (f.volume + 2).min(f.max),
                    "volume_down" => f.volume = f.volume.saturating_sub(2),
                    "mute_on" => f.muted = true,
                    "mute_off" => f.muted = false,
                    c => panic!("{c}"),
                }
            }
            let s = f.volume as u8 | (f.muted as u8) << 7;
            (
                200,
                json!({ "result": "ack", "reply": format!("50 7A {s:02X}") }),
            )
        }
        _ => (404, json!({ "error": "not found" })),
    }
}

async fn board() -> (Shared, u16) {
    let f = Arc::new(Mutex::new(Fake {
        uptime: 100,
        channels: [3, 2, 3, 4, 5, 6, 7, 8],
        volume: 17,
        max: 100,
        muted: false,
        amps: 1,
        deaf: false,
        refuse_switch: false,
        got: vec![],
    }));
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let shared = f.clone();
    tokio::spawn(async move {
        loop {
            let (mut s, _) = l.accept().await.unwrap();
            let mut got = Vec::new();
            let mut b = [0u8; 2048];
            let (head, body) = loop {
                let n = s.read(&mut b).await.unwrap();
                got.extend_from_slice(&b[..n]);
                let text = String::from_utf8_lossy(&got).to_string();
                if let Some((h, body)) = text.split_once("\r\n\r\n") {
                    let len: usize = h
                        .lines()
                        .find_map(|l| l.strip_prefix("Content-Length: ")?.parse().ok())
                        .unwrap_or(0);
                    if body.len() >= len {
                        break (h.to_string(), body.to_string());
                    }
                }
                assert!(n > 0, "cut short");
            };
            let line = head.lines().next().unwrap().replace(" HTTP/1.1", "");
            let (code, v) = answer(&mut f.lock().unwrap(), &line, &head, &body);
            let v = v.to_string();
            s.write_all(
                format!(
                    "HTTP/1.1 {code} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{v}",
                    v.len()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        }
    });
    (shared, port)
}

struct Rig {
    d: Arc<EavArc>,
    rx: UnboundedReceiver<String>,
    state: Json,
    events: Vec<Value>,
    status: Vec<Value>,
}

impl Rig {
    async fn new(port: u16) -> Self {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let props = [
            ("Host", "127.0.0.1".to_string()),
            ("Port", port.to_string()),
            ("Poll Interval (ms)", "600000".into()),
        ];
        let device = DeviceConfig {
            device_id: 1,
            name: "ARC".into(),
            address: None,
            properties: props.into_iter().map(|(k, v)| (k.into(), v)).collect(),
            proxies: vec![ProxyBinding {
                proxy_id: 10,
                kind: "avswitch".into(),
                binding_id: 5001,
                name: "ARC".into(),
            }],
        };
        let d = Arc::new(EavArc::new(Ctx::new(1, tx, device, HashMap::new())));
        d.clone().start().await.unwrap();
        let mut r = Rig {
            d,
            rx,
            state: Json::new(),
            events: vec![],
            status: vec![],
        };
        r.drain();
        r
    }
    fn drain(&mut self) {
        while let Ok(l) = self.rx.try_recv() {
            let v: Value = serde_json::from_str(&l).unwrap();
            let m = &v["m"];
            match m["t"].as_str().unwrap() {
                "state" => self.state.extend(m["patch"].as_object().unwrap().clone()),
                "event" => self.events.push(m.clone()),
                "status" => self.status.push(m.clone()),
                _ => {}
            }
        }
    }
    async fn cmd(&mut self, c: &str, p: Value) -> Result<(), String> {
        let r = self.d.command(5001, c, &obj(p)).await;
        self.drain();
        r.map_err(|e| format!("{e:#}"))
    }
    async fn poll(&mut self) {
        let _ = self.d.0.poll().await;
        self.drain();
    }
}

#[tokio::test]
async fn reads_and_switches() {
    let (f, port) = board().await;
    let mut r = Rig::new(port).await;
    assert_eq!(
        r.state["routes"],
        json!({ "2001": 1003, "2002": 1002, "2003": 1003 }),
        "only fitted outputs"
    );
    assert_eq!(r.state["amps"], json!({ "2001": "playing" }));
    assert_eq!(
        (&r.state["volume"], &r.state["mute"]),
        (&json!(17), &json!(false))
    );
    assert_eq!(r.status[0]["status"], "online");
    r.cmd("SET_INPUT", json!({ "INPUT": 1002, "OUTPUT": 2001 }))
        .await
        .unwrap();
    assert_eq!(
        f.lock().unwrap().got,
        [r#"PUT /api/v1/ports/1 {"channel":2}"#]
    );
    assert_eq!(r.state["routes"]["2001"], 1002);
    assert_eq!(r.events.len(), 1);
    r.cmd("SET_INPUT", json!({ "INPUT": 1000, "OUTPUT": 1 }))
        .await
        .unwrap();
    assert_eq!(r.state["routes"].get("2001"), None, "channel 0 is off");
    for (i, o) in [(1002, 2009), (3001, 2001), (1002, 0)] {
        let e = r
            .cmd("SET_INPUT", json!({ "INPUT": i, "OUTPUT": o }))
            .await
            .unwrap_err();
        assert!(e.contains("out of range"), "{e}");
    }
    assert!(r.cmd("SET_INPUT", json!({ "INPUT": 1002 })).await.is_err());
    f.lock().unwrap().refuse_switch = true;
    let e = r
        .cmd("SET_INPUT", json!({ "INPUT": 1003, "OUTPUT": 2002 }))
        .await
        .unwrap_err();
    assert_eq!(e, "the board did not switch output 2 to channel 3");
    r.cmd("ON", json!({})).await.unwrap();
    assert_eq!(
        r.cmd("PULSE", json!({})).await.unwrap_err(),
        "unsupported command PULSE"
    );
}

#[tokio::test]
async fn volume_by_keys() {
    let (f, port) = board().await;
    let mut r = Rig::new(port).await;
    r.cmd("SET_VOLUME_LEVEL", json!({ "LEVEL": 24, "OUTPUT": 2001 }))
        .await
        .unwrap();
    // 17, 19, 21, 23: another press would be no closer.
    assert_eq!(f.lock().unwrap().volume, 23);
    assert_eq!(f.lock().unwrap().got.len(), 3);
    assert_eq!(r.state["volume"], 23);
    r.cmd("SET_VOLUME_LEVEL", json!({ "LEVEL": 0 }))
        .await
        .unwrap();
    assert_eq!(f.lock().unwrap().volume, 0);
    r.cmd("MUTE_ON", json!({ "OUTPUT": 2001 })).await.unwrap();
    assert_eq!(r.state["mute"], true);
    r.cmd("MUTE_OFF", json!({})).await.unwrap();
    assert_eq!(r.state["mutes"], json!({ "2001": false }));

    f.lock().unwrap().max = 6;
    let e = r
        .cmd("SET_VOLUME_LEVEL", json!({ "LEVEL": 50 }))
        .await
        .unwrap_err();
    assert_eq!(e, "the amp on output 1 stays at volume 6");
    f.lock().unwrap().deaf = true;
    let e = r.cmd("MUTE_ON", json!({})).await.unwrap_err();
    assert_eq!(e, "the amp on output 1 did not mute");
    assert!(
        r.cmd("SET_VOLUME_LEVEL", json!({ "LEVEL": 101 }))
            .await
            .is_err()
    );
    let e = r
        .cmd("MUTE_ON", json!({ "OUTPUT": 2002 }))
        .await
        .unwrap_err();
    assert_eq!(e, "no amp connected to this port");
    f.lock().unwrap().amps = 2;
    r.poll().await;
    let e = r.cmd("MUTE_ON", json!({})).await.unwrap_err();
    assert!(e.contains("several amps"), "{e}");
}

#[tokio::test]
async fn newer_volume_wins() {
    let (f, port) = board().await;
    let r = Rig::new(port).await;
    let (a, b) = tokio::join!(r.d.0.set_volume(1, 90), async {
        tokio::time::sleep(Duration::from_millis(5)).await;
        r.d.0.set_volume(1, 11).await
    });
    a.unwrap();
    b.unwrap();
    assert_eq!(f.lock().unwrap().volume, 11);
}

#[tokio::test]
async fn puts_channels_back_after_a_restart() {
    let (f, port) = board().await;
    let mut r = Rig::new(port).await;
    r.cmd("SET_INPUT", json!({ "INPUT": 1002, "OUTPUT": 2001 }))
        .await
        .unwrap();
    {
        // Saved channels are back; somebody else had changed port 2.
        let mut f = f.lock().unwrap();
        f.uptime = 3;
        f.channels = [3, 9, 3, 4, 5, 6, 7, 8];
        f.got.clear();
    }
    r.poll().await;
    assert_eq!(
        f.lock().unwrap().got,
        [r#"PUT /api/v1/ports/1 {"channel":2}"#]
    );
    assert_eq!(r.state["routes"]["2001"], 1002);
    assert_eq!(r.state["routes"]["2002"], 1009, "not ours: left alone");
}

#[tokio::test]
async fn offline_is_said_once() {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    drop(l);
    let mut r = Rig::new(port).await;
    r.poll().await;
    assert_eq!(r.status.len(), 1);
    assert_eq!(r.status[0]["status"], "offline");
}

#[test]
fn parsing() {
    assert_eq!(parse_audio_status("50 7A 91"), Some((17, true)));
    assert_eq!(parse_audio_status("50 7A 7F"), None, "unknown");
    assert_eq!(parse_audio_status("50 90 00"), None);
    assert_eq!(parse_board("{}"), None);
    assert_eq!(parse_board("<html>"), None);
    assert_eq!(next_press(17, 18, 2), None);
    assert_eq!(next_press(17, 18, 1), Some("volume_up"));
    assert_eq!(next_press(18, 10, 2), Some("volume_down"));
    assert_eq!(next_press(1, 0, 2), Some("volume_down"));
    assert_eq!(next_press(0, 0, 2), None);
    assert_eq!(channel_number(1999.0), Some(999));
    assert_eq!(channel_number(2001.0), None);
}
