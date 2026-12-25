//! Ember desk pet: home server.
//!
//! Runs Ember. The brain (ember-core) lives here, in memory: one Ember for the whole house.
//! Screens and phones are windows onto it: they send actions and get live updates pushed to them
//! (Server-Sent Events on /api/stream). It also serves the pages, bridges to Home Assistant
//! (the token never leaves this machine) and relays the MTA subway feeds for the porch train board.
//!
//! LAN only by design:
//!   * requests from addresses outside your local network are refused;
//!   * requests whose Host isn't an IP / localhost / a local name are refused (stops DNS rebinding);
//!   * POSTs sent by other websites' pages (Origin doesn't match) are refused (stops drive-by commands);
//!   * Home Assistant must live at a local address, so the token can't be sent off your network;
//!   * the only internet traffic is the MTA feed, and `"trains": false` in ember.json turns that off.
//!
//! Environment: EMBER_HOST (0.0.0.0), EMBER_PORT (8080), EMBER_DIR (folder with index.html; default: current),
//! EMBER_STATE (ember_state.json), EMBER_CONFIG (ember.json), EMBER_API_DOMAINS, EMBER_API_TOKEN,
//! EMBER_HOSTNAMES (extra local names allowed in the Host header, comma separated).

use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Cursor, Read};
use std::net::{IpAddr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::path::PathBuf;
use ember_core::{Brain, Local};
use std::io::Write;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tiny_http::{Header, Method, Request, Response, Server};

const PET_ACTIONS: &[&str] = &["feed", "mischief", "pet", "play", "sleep", "spray", "tidy", "wake"];
const TOYS: &[&str] = &["ball", "bubbles", "feather", "music"];
const FOODS: &[&str] = &["log", "oil", "pepper", "pinecone", "wax"];
const DEVICE_SERVICES: &[&str] = &[
    "color", "mute", "next", "pause", "play", "play_pause", "press", "previous", "select_source", "set_fan_mode",
    "set_hvac_mode", "set_temperature", "toggle", "turn_off", "turn_on", "volume_down", "volume_set", "volume_up",
];
/// Everything Ember may ask Home Assistant to do: (domain, services, data keys besides entity_id).
/// Anything else is refused. In particular: a script's own name is also a service (`script.unlock_door`), and
/// `area_id`/`device_id`/`label_id`/`floor_id` in the data would reach devices that aren't in ember.json.
const ALLOWED_CALLS: &[(&str, &[&str], &[&str])] = &[
    ("light", &["turn_on", "turn_off", "toggle"], &["brightness", "brightness_pct", "rgb_color", "color_temp_kelvin", "transition"]),
    ("climate", &["turn_on", "turn_off", "set_temperature", "set_hvac_mode", "set_fan_mode"], &["temperature", "hvac_mode", "fan_mode"]),
    ("media_player", &["turn_on", "turn_off", "toggle", "media_play_pause", "media_play", "media_pause", "media_stop", "media_next_track",
        "media_previous_track", "volume_up", "volume_down", "volume_set", "volume_mute", "select_source"], &["volume_level", "is_volume_muted", "source"]),
    ("remote", &["turn_on", "turn_off", "send_command"], &["command"]),
    ("button", &["press"], &[]),
    ("switch", &["turn_on", "turn_off", "toggle"], &[]),
    ("fan", &["turn_on", "turn_off", "toggle"], &[]),
    ("input_boolean", &["turn_on", "turn_off", "toggle"], &[]),
    ("scene", &["turn_on"], &["transition"]),
    ("script", &["turn_on", "turn_off"], &[]),
];
/// Attributes that carry Home Assistant access tokens (artwork and camera links): never passed on to screens.
const SECRET_ATTRS: &[&str] = &["access_token", "entity_picture", "entity_picture_local"];
/// Live-update connections open at once, and how many updates one may fall behind before it's dropped.
const MAX_STREAMS: usize = 32;
const STREAM_BACKLOG: usize = 16;
const FEEDS: &[&str] = &["gtfs", "gtfs-ace", "gtfs-bdfm", "gtfs-g", "gtfs-jz", "gtfs-nqrw", "gtfs-l", "gtfs-si"];
const MTA_BASE: &str = "https://api-endpoint.mta.info/Dataservice/mtagtfsfeeds/nyct%2F";
const STATIC_FILES: &[(&str, &str, &str)] = &[
    ("/", "index.html", "text/html; charset=utf-8"),
    ("/index.html", "index.html", "text/html; charset=utf-8"),
    ("/remote", "remote.html", "text/html; charset=utf-8"),
    ("/remote.html", "remote.html", "text/html; charset=utf-8"),
    ("/config.local.js", "config.local.js", "text/javascript; charset=utf-8"),
    ("/vendor/qrcode.js", "vendor/qrcode.js", "text/javascript; charset=utf-8"),
    ("/brain.js", "brain.js", "text/javascript; charset=utf-8"),
];
const MTA_CACHE: Duration = Duration::from_secs(20);
const MAX_BODY: u64 = 2_000_000;

// ---------------------------------------------------------------------------------------------
// small helpers
// ---------------------------------------------------------------------------------------------
fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}
fn env(k: &str, d: &str) -> String {
    std::env::var(k).ok().filter(|v| !v.is_empty()).unwrap_or_else(|| d.to_string())
}
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}
fn rand_hex(n: usize) -> String {
    let mut b = vec![0u8; n.div_ceil(2)];
    if fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut b)).is_err() {
        let t = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(7);
        for (i, x) in b.iter_mut().enumerate() {
            *x = (t >> ((i % 16) * 8)) as u8 ^ (i as u8).wrapping_mul(97);
        }
    }
    b.iter().map(|x| format!("{x:02x}")).collect::<String>()[..n].to_string()
}
fn clean(v: Option<&Value>, n: usize) -> String {
    let s = match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(o) => o.to_string(),
    };
    s.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(n).collect()
}
fn s(v: &Value) -> &str {
    v.as_str().unwrap_or("")
}
fn domain(entity: &str) -> &str {
    entity.split('.').next().unwrap_or("")
}

/// Loopback, private (RFC 1918), link-local, or IPv6 unique-local / link-local.
fn is_local_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => v.is_loopback() || v.is_private() || v.is_link_local(),
        IpAddr::V6(v) => {
            if let Some(m) = v.to_ipv4_mapped() {
                return m.is_loopback() || m.is_private() || m.is_link_local();
            }
            let s0 = v.segments()[0];
            v.is_loopback() || (s0 & 0xfe00) == 0xfc00 || (s0 & 0xffc0) == 0xfe80
        }
    }
}

/// Host header must be an IP, localhost, a local-only name (.local/.lan/.home.arpa/.internal/.home)
/// or one listed in EMBER_HOSTNAMES. Anything else is likely DNS rebinding from a website.
fn host_ok(host: &str, extra: &[String]) -> bool {
    let h = host.trim().to_ascii_lowercase();
    let name = if h.starts_with('[') {
        h.split(']').next().unwrap_or("").trim_start_matches('[').to_string()
    } else {
        h.rsplit_once(':').map(|(a, p)| if p.chars().all(|c| c.is_ascii_digit()) { a } else { h.as_str() }).unwrap_or(&h).to_string()
    };
    if name.parse::<IpAddr>().is_ok() || name == "localhost" || !name.contains('.') {
        return true; // bare names like "ember" only resolve on your own network
    }
    [".local", ".lan", ".home.arpa", ".internal", ".home", ".localhost"].iter().any(|t| name.ends_with(t))
        || extra.iter().any(|e| e == &name)
}

/// With a house key set, every POST needs it except joining the karaoke queue, so guests can sign up.
fn needs_key(path: &str) -> bool {
    path != "/api/karaoke/join"
}

/// Compare secrets without revealing, through timing, how much of a guess was right.
fn same_secret(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}

/// `http://host:port` of a URL, if it's safe to put in a response header.
fn origin_of(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    let host = rest.split('/').next().unwrap_or("");
    let ok = matches!(scheme, "http" | "https") && !host.is_empty()
        && host.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '[' | ']'));
    ok.then(|| format!("{scheme}://{host}"))
}

/// Resolves names for the Home Assistant connection and refuses anything off the local network. It runs for
/// every new connection, so the token can't leave even if the name later starts pointing somewhere else.
fn resolve_local(netloc: &str) -> std::io::Result<Vec<SocketAddr>> {
    let addrs: Vec<SocketAddr> = netloc.to_socket_addrs()?.collect();
    if addrs.is_empty() || addrs.iter().any(|a| !is_local_ip(a.ip())) {
        return Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied,
            format!("{netloc} isn't on your local network; refusing to send the token there")));
    }
    Ok(addrs)
}

fn lan_url(port: u16) -> String {
    let ip = UdpSocket::bind("0.0.0.0:0")
        .and_then(|s| s.connect("10.255.255.255:1").map(|_| s)) // no packets are sent
        .and_then(|s| s.local_addr())
        .map(|a| a.ip().to_string())
        .unwrap_or_else(|_| "127.0.0.1".into());
    format!("http://{ip}:{port}")
}

// ---------------------------------------------------------------------------------------------
// settings
// ---------------------------------------------------------------------------------------------
struct Settings {
    host: String,
    port: u16,
    dir: PathBuf,
    state_file: PathBuf,
    api_domains: Vec<String>,
    api_token: String,
    /// who may show Ember in a frame (Home Assistant dashboards); everyone else can't, which stops clickjacking
    frame_policy: String,
    hostnames: Vec<String>,
    trains: bool,
}

// ---------------------------------------------------------------------------------------------
// Home Assistant bridge
// ---------------------------------------------------------------------------------------------
struct Ha {
    url: String,
    token: String,
    poll: Duration,
    devices: Vec<Value>,
    ember: Value,
    /// may be read (shown on screens)
    wanted: HashSet<String>,
    /// may be controlled: `wanted` minus what only the server closet mentions
    controllable: HashSet<String>,
    agent: ureq::Agent,
    live: Mutex<(Vec<Value>, String)>, // (entities, status)
    wake: (Mutex<bool>, Condvar),
}

impl Ha {
    fn new(cfg: &Value) -> Ha {
        let ha = &cfg["home_assistant"];
        let devices = cfg["devices"].as_array().cloned().unwrap_or_default();
        let ember = if cfg["ember"].is_object() { cfg["ember"].clone() } else { json!({}) };
        let mut wanted = HashSet::new();
        for d in &devices {
            for k in ["entity_id", "remote"] {
                if let Some(v) = d[k].as_str() {
                    wanted.insert(v.to_string());
                }
            }
            for c in d["controls"].as_array().into_iter().flatten() {
                if let Some(v) = c["entity"].as_str() {
                    wanted.insert(v.to_string());
                }
            }
        }
        for sc in ember["scenes"].as_array().into_iter().flatten() {
            if let Some(v) = sc["entity"].as_str() {
                wanted.insert(v.to_string());
            }
        }
        // every entity named anywhere in the "ember" section (room props, the server closet's sensors…).
        // Sensors are read-only: their domains aren't in ALLOWED_CALLS, so they can be shown but never changed.
        fn walk(v: &Value, out: &mut HashSet<String>) {
            match v {
                Value::String(x) => {
                    let ok = x.split_once('.').is_some_and(|(d, o)| !d.is_empty() && !o.is_empty()
                        && x.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '.'));
                    if ok && x.matches('.').count() == 1 { out.insert(x.clone()); }
                }
                Value::Array(a) => a.iter().for_each(|x| walk(x, out)),
                Value::Object(o) => o.values().for_each(|x| walk(x, out)),
                _ => {}
            }
        }
        // The server closet ("lab") is for looking only, whatever kind of entity is listed there.
        let mut house = ember.clone();
        let lab = house.as_object_mut().and_then(|o| o.remove("lab")).unwrap_or_default();
        walk(&house, &mut wanted);
        let controllable = wanted.clone();
        walk(&lab, &mut wanted);
        Ha {
            url: s(&ha["url"]).trim_end_matches('/').to_string(),
            token: s(&ha["token"]).to_string(),
            poll: Duration::from_secs_f64(cfg["poll_seconds"].as_f64().unwrap_or(2.0).clamp(0.5, 60.0)),
            devices,
            ember,
            wanted,
            controllable,
            agent: ureq::AgentBuilder::new().timeout_connect(Duration::from_secs(4)).timeout(Duration::from_secs(10))
                .redirects(0).resolver(resolve_local).build(),
            live: Mutex::new((vec![], "not configured".into())),
            wake: (Mutex::new(false), Condvar::new()),
        }
    }

    /// Filled in with a usable address. Whether it's reachable is in `live.1`.
    fn configured(&self) -> bool {
        origin_of(&self.url).is_some() && !self.token.is_empty() && !self.token.starts_with("PASTE")
    }

    fn get(&self, path: &str) -> Result<Value, String> {
        self.agent
            .get(&format!("{}{}", self.url, path))
            .set("Authorization", &format!("Bearer {}", self.token))
            .call()
            .map_err(ha_err)?
            .into_json()
            .map_err(|e| e.to_string())
    }

    fn poll_loop(self: Arc<Self>) {
        let mut fails = 0u32;
        loop {
            let res = self.get("/api/states");
            let rejected = matches!(&res, Err(e) if e.contains("(401)"));
            fails = if res.is_ok() { 0 } else { fails.saturating_add(1) };
            {
                let mut live = lock(&self.live);
                match res {
                    Ok(Value::Array(all)) => {
                        live.0 = all
                            .into_iter()
                            .filter(|e| self.wanted.contains(s(&e["entity_id"])))
                            .map(|e| json!({"entity_id": e["entity_id"], "state": e["state"], "attributes": public_attrs(&e["attributes"])}))
                            .collect();
                        if live.1 != "connected" { println!("Home Assistant: connected"); }
                        live.1 = "connected".into();
                    }
                    Ok(_) => live.1 = "unexpected reply from Home Assistant".into(),
                    Err(e) => {
                        let msg = format!("can't reach Home Assistant ({e})");
                        if live.1 != msg { eprintln!("!! {msg}"); }
                        live.1 = msg;
                    }
                }
            }
            let (m, cv) = &self.wake;
            let g = lock(m);
            // Keep trying forever, but ease off. A rejected token waits longest: Home Assistant reports every bad
            // login to its owner and may ban the address that keeps making them.
            let wait = if rejected { Duration::from_secs(60) } else { (self.poll * (1 << fails.min(5))).min(self.poll.max(Duration::from_secs(30))) };
            let (mut g, _) = cv.wait_timeout_while(g, wait, |woken| !*woken).unwrap_or_else(|e| e.into_inner());
            *g = false;
        }
    }

    /// Is this exactly a button from a tile's "controls" in ember.json? Those may carry extra data the owner wrote.
    fn is_configured_control(&self, action: &str, data: &Value) -> bool {
        self.devices.iter().any(|d| {
            d["controls"].as_array().into_iter().flatten().any(|c| {
                let mut want = c["data"].as_object().cloned().unwrap_or_default();
                want.insert("entity_id".into(), if c["entity"].is_string() { c["entity"].clone() } else { d["entity_id"].clone() });
                c["service"] == action && *data == Value::Object(want)
            })
        })
    }

    /// The gatekeeper: every action sent to Home Assistant passes through here.
    fn check_call(&self, dom: &str, service: &str, data: &Value) -> Result<(), (u16, String)> {
        let Some((_, services, keys)) = ALLOWED_CALLS.iter().find(|(d, _, _)| *d == dom) else {
            return Err((400, format!("'{dom}' actions aren't allowed")));
        };
        let ids: Vec<&str> = match &data["entity_id"] {
            Value::String(x) => vec![x.as_str()],
            Value::Array(a) => a.iter().map(s).collect(),
            _ => vec![],
        };
        if ids.is_empty() {
            return Err((400, "entity_id is required".into()));
        }
        if let Some(bad) = ids.iter().find(|i| !self.controllable.contains(**i)) {
            return Err((400, if self.wanted.contains(*bad) { format!("{bad} is read-only") } else { format!("{bad} isn't in ember.json") }));
        }
        if let Some(bad) = ids.iter().find(|i| domain(i) != dom) {
            return Err((400, format!("{bad} isn't a {dom}")));
        }
        let name_ok = !service.is_empty() && service.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
        if name_ok && dom != "script" && self.is_configured_control(&format!("{dom}.{service}"), data) {
            return Ok(());
        }
        if !services.contains(&service) {
            return Err((400, format!("'{dom}.{service}' isn't allowed")));
        }
        if let Some(bad) = data.as_object().into_iter().flatten().map(|(k, _)| k).find(|k| *k != "entity_id" && !keys.contains(&k.as_str())) {
            return Err((400, format!("'{bad}' isn't allowed with {dom}.{service}")));
        }
        Ok(())
    }

    fn call(&self, dom: &str, service: &str, data: &Value) -> Result<(), (u16, String)> {
        if !self.configured() {
            return Err((503, "Home Assistant isn't connected".into()));
        }
        self.check_call(dom, service, data)?;
        self.agent
            .post(&format!("{}/api/services/{dom}/{service}", self.url))
            .set("Authorization", &format!("Bearer {}", self.token))
            .send_json(data.clone())
            .map_err(|e| (502, format!("Home Assistant: {}", ha_err(e))))?;
        let (m, cv) = &self.wake;
        *lock(m) = true;
        cv.notify_all();
        Ok(())
    }

    fn device(&self, id: &str) -> Option<&Value> {
        self.devices.iter().find(|d| s(&d["entity_id"]) == id)
    }

    fn current(&self, id: &str) -> Value {
        lock(&self.live).0.iter().find(|e| s(&e["entity_id"]) == id).cloned().unwrap_or(Value::Null)
    }

    /// Friendly API verb → Home Assistant action(s).
    fn translate(&self, entity: &str, service: &str, body: &Value) -> Result<Vec<(String, String, Value)>, String> {
        let dom = domain(entity);
        let cur = self.current(entity);
        let st = cur["state"].as_str();
        let pick = |keys: &[&str]| -> Map<String, Value> {
            keys.iter().filter_map(|k| body.get(*k).map(|v| (k.to_string(), v.clone()))).collect()
        };
        let one = |d: &str, sv: &str, extra: Map<String, Value>| {
            let mut m = extra;
            m.insert("entity_id".into(), json!(entity));
            vec![(d.to_string(), sv.to_string(), Value::Object(m))]
        };
        let remote = self.device(entity).and_then(|d| d["remote"].as_str()).map(String::from);
        let off = matches!(st, None | Some("off") | Some("standby"));
        match service {
            "turn_on" | "turn_off" if dom == "media_player" && remote.is_some() => Ok(vec![(
                "remote".into(),
                "send_command".into(),
                json!({"entity_id": remote, "command": if service == "turn_on" { "wakeup" } else { "suspend" }}),
            )]),
            "toggle" => match dom {
                "button" => Ok(one("button", "press", Map::new())),
                "climate" => Ok(one("climate", if off { "turn_on" } else { "turn_off" }, Map::new())),
                "media_player" if remote.is_some() => self.translate(entity, if off { "turn_on" } else { "turn_off" }, body),
                _ => Ok(one(dom, "toggle", Map::new())),
            },
            "turn_on" => Ok(one(dom, "turn_on", if dom == "light" { pick(&["brightness_pct", "rgb_color", "color_temp_kelvin"]) } else { Map::new() })),
            "turn_off" => Ok(one(dom, "turn_off", Map::new())),
            "color" => Ok(one("light", "turn_on", pick(&["rgb_color", "color_temp_kelvin", "brightness_pct"]))),
            "mute" => {
                let muted = cur["attributes"]["is_volume_muted"].as_bool().unwrap_or(false);
                let mut m = Map::new();
                m.insert("is_volume_muted".into(), json!(!muted));
                Ok(one("media_player", "volume_mute", m))
            }
            _ => {
                let (d, sv, keys): (&str, &str, &[&str]) = match service {
                    "set_temperature" => ("climate", "set_temperature", &["temperature"]),
                    "set_hvac_mode" => ("climate", "set_hvac_mode", &["hvac_mode"]),
                    "set_fan_mode" => ("climate", "set_fan_mode", &["fan_mode"]),
                    "play_pause" => ("media_player", "media_play_pause", &[]),
                    "play" => ("media_player", "media_play", &[]),
                    "pause" => ("media_player", "media_pause", &[]),
                    "next" => ("media_player", "media_next_track", &[]),
                    "previous" => ("media_player", "media_previous_track", &[]),
                    "volume_up" => ("media_player", "volume_up", &[]),
                    "volume_down" => ("media_player", "volume_down", &[]),
                    "volume_set" => ("media_player", "volume_set", &["volume_level"]),
                    "select_source" => ("media_player", "select_source", &["source"]),
                    "press" => ("button", "press", &[]),
                    _ => return Err("unknown service".into()),
                };
                let missing: Vec<&str> = keys.iter().copied().filter(|k| body.get(*k).is_none()).collect();
                if !missing.is_empty() {
                    return Err(format!("{} is required", missing.join(", ")));
                }
                Ok(one(d, sv, pick(keys)))
            }
        }
    }

    /// Devices as the phone remote and /api/state expect them.
    fn device_list(&self) -> Vec<Value> {
        let live = lock(&self.live);
        self.devices
            .iter()
            .filter_map(|d| {
                let id = s(&d["entity_id"]);
                let e = live.0.iter().find(|e| s(&e["entity_id"]) == id)?;
                let name = d["name"].as_str().or(e["attributes"]["friendly_name"].as_str()).unwrap_or(id);
                Some(json!({"entity_id": id, "name": name, "room": d["room"], "state": e["state"], "attributes": e["attributes"]}))
            })
            .collect()
    }
}

fn public_attrs(a: &Value) -> Value {
    let mut a = a.clone();
    if let Some(m) = a.as_object_mut() { m.retain(|k, _| !SECRET_ATTRS.contains(&k.as_str())); }
    a
}

fn ha_err(e: ureq::Error) -> String {
    match e {
        ureq::Error::Status(401, _) => "the token was rejected (401)".into(),
        ureq::Error::Status(c, r) => format!("HTTP {c}: {}", r.into_string().unwrap_or_default().chars().take(200).collect::<String>()),
        ureq::Error::Transport(t) => std::error::Error::source(&t).map(|e| e.to_string()).unwrap_or_else(|| t.to_string()),
    }
}

// ---------------------------------------------------------------------------------------------
// local clock (the Pi's timezone) for bedtime and "favourite toy of the day"
// ---------------------------------------------------------------------------------------------
fn local_now() -> Local {
    let t = unsafe { libc::time(std::ptr::null_mut()) };
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&t, &mut tm) }.is_null() { return Local { hour: 12.0, mday: 1 }; }
    Local { hour: tm.tm_hour as f64 + tm.tm_min as f64 / 60.0 + tm.tm_sec as f64 / 3600.0, mday: tm.tm_mday as u32 }
}
fn now_ms() -> f64 { now() * 1000.0 }

// ---------------------------------------------------------------------------------------------
// app state
// ---------------------------------------------------------------------------------------------
struct App {
    cfg: Settings,
    ha: Arc<Ha>,
    brain: Mutex<Brain>,
    karaoke: Mutex<Value>,
    subs: Mutex<Vec<SyncSender<Arc<String>>>>,
    streams: AtomicUsize,
    sent_seq: Mutex<u64>,
    last_disk: Mutex<f64>,
    mta: Mutex<HashMap<String, (Instant, Vec<u8>)>>,
    web: ureq::Agent,
}

impl App {
    fn save(&self, force: bool) {
        let mut last = lock(&self.last_disk);
        if !force && now() - *last < 10.0 { return; }
        *last = now();
        let data = json!({"brain": lock(&self.brain).export(), "karaoke": *lock(&self.karaoke)});
        let tmp = self.cfg.state_file.with_extension("json.tmp");
        if fs::write(&tmp, data.to_string()).and_then(|_| fs::rename(&tmp, &self.cfg.state_file)).is_err() {
            eprintln!("!! couldn't write {}", self.cfg.state_file.display());
        }
    }

    /// One message for every screen: the current state plus anything that just happened.
    fn message(&self, since: Option<u64>) -> (String, u64) {
        let b = lock(&self.brain);
        let local = local_now();
        let snap = b.snapshot(local);
        let seq = b.s.seq;
        let events = match since { Some(s) => serde_json::to_value(b.events_since(s)).unwrap_or_default(), None => json!([]) };
        (json!({"state": snap, "events": events}).to_string(), seq)
    }

    /// Push the latest state + new events to every connected screen.
    fn broadcast(&self) {
        let mut sent = lock(&self.sent_seq);
        let (msg, seq) = self.message(Some(*sent));
        *sent = seq;
        let msg = Arc::new(msg);
        lock(&self.subs).retain(|tx| tx.try_send(msg.clone()).is_ok());
    }

    fn act(&self, action: Value) -> Value {
        let res = lock(&self.brain).act(&action, now_ms(), local_now());
        self.broadcast();
        self.save(false);
        res
    }

    fn mta(&self, feed: &str) -> Result<Vec<u8>, String> {
        let mut cache = lock(&self.mta);
        if let Some((t, body)) = cache.get(feed) {
            if t.elapsed() < MTA_CACHE { return Ok(body.clone()); }
        }
        let resp = self.web.get(&format!("{MTA_BASE}{feed}")).set("User-Agent", "ember-desk-pet").call().map_err(|e| e.to_string())?;
        let mut body = Vec::new();
        resp.into_reader().take(20_000_000).read_to_end(&mut body).map_err(|e| e.to_string())?;
        cache.insert(feed.to_string(), (Instant::now(), body.clone()));
        Ok(body)
    }
}

// ---------------------------------------------------------------------------------------------
// HTTP
// ---------------------------------------------------------------------------------------------
type Resp = Response<Cursor<Vec<u8>>>;

fn hdr(k: &str, v: &str) -> Header {
    Header::from_bytes(k.as_bytes(), v.as_bytes()).expect("valid header")
}
fn reply(code: u16, v: Value) -> Resp {
    Response::from_data(v.to_string().into_bytes())
        .with_status_code(code)
        .with_header(hdr("Content-Type", "application/json"))
        .with_header(hdr("Cache-Control", "no-store"))
}
fn err(code: u16, msg: impl Into<String>) -> Resp {
    reply(code, json!({"error": msg.into()}))
}
fn header<'a>(req: &'a Request, name: &'static str) -> Option<&'a str> {
    req.headers().iter().find(|h| h.field.equiv(name)).map(|h| h.value.as_str())
}

/// LAN-only gate, applied to every request (including the live stream).
fn gate(app: &App, req: &Request) -> Option<Resp> {
    let peer_ok = req.remote_addr().map(|a| is_local_ip(a.ip())).unwrap_or(false);
    if !peer_ok { return Some(err(403, "Ember only talks to your local network")); }
    if !host_ok(header(req, "Host").unwrap_or(""), &app.cfg.hostnames) {
        return Some(err(403, "unknown host name (add it to EMBER_HOSTNAMES if it's yours)"));
    }
    None
}

fn handle(app: &App, req: &mut Request) -> Resp {
    if let Some(r) = gate(app, req) { return r; }
    let url = req.url().to_string();
    let (path, query) = url.split_once('?').unwrap_or((&url, ""));
    let path = path.to_string();
    let method = req.method().clone();

    if method == Method::Options {
        return Response::from_data(vec![]).with_status_code(204);
    }
    if method == Method::Post {
        // Pages from other websites can't drive Ember: a browser always sends Origin on cross-site POSTs.
        if let Some(origin) = header(req, "Origin") {
            let host = header(req, "Host").unwrap_or("");
            let o = origin.trim_end_matches('/');
            if o != format!("http://{host}") && o != format!("https://{host}") {
                return err(403, "requests from other websites aren't allowed");
            }
        }
        if !app.cfg.api_token.is_empty() && needs_key(&path) && !same_secret(header(req, "X-Ember-Token").unwrap_or(""), &app.cfg.api_token) {
            return err(401, "missing or wrong X-Ember-Token");
        }
        let mut raw = Vec::new();
        if req.as_reader().take(MAX_BODY).read_to_end(&mut raw).is_err() {
            return err(400, "couldn't read body");
        }
        let body: Value = serde_json::from_slice(&raw).ok().filter(|v: &Value| v.is_object()).unwrap_or_else(|| json!({}));
        return post(app, &path, &body);
    }
    if method != Method::Get && method != Method::Head {
        return err(405, "use GET or POST");
    }
    get(app, &path, query)
}

/// Live updates: `text/event-stream`, one `data:` line per change, a comment every 15 s to keep it open.
fn stream(app: Arc<App>, req: Request) {
    if app.streams.fetch_add(1, Ordering::SeqCst) >= MAX_STREAMS {
        app.streams.fetch_sub(1, Ordering::SeqCst);
        let _ = req.respond(err(503, "too many screens are connected"));
        return;
    }
    // Bounded, so a screen that stops reading is dropped (it reconnects) instead of filling the Pi's memory.
    let (tx, rx): (SyncSender<Arc<String>>, Receiver<Arc<String>>) = mpsc::sync_channel(STREAM_BACKLOG);
    lock(&app.subs).push(tx); // before the first snapshot, so nothing falls in between
    let (first, _) = app.message(None);
    thread::spawn(move || {
        struct Slot(Arc<App>);
        impl Drop for Slot { fn drop(&mut self) { self.0.streams.fetch_sub(1, Ordering::SeqCst); } }
        let _slot = Slot(app);
        let mut w = req.into_writer();
        let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-store\r\nConnection: keep-alive\r\nX-Accel-Buffering: no\r\n\r\n";
        if w.write_all(head.as_bytes()).and_then(|_| w.write_all(format!("retry: 2000\ndata: {first}\n\n").as_bytes())).and_then(|_| w.flush()).is_err() { return; }
        loop {
            let chunk = match rx.recv_timeout(Duration::from_secs(15)) {
                Ok(msg) => format!("data: {msg}\n\n"),
                Err(mpsc::RecvTimeoutError::Timeout) => ": still here\n\n".to_string(),
                Err(_) => return,
            };
            if w.write_all(chunk.as_bytes()).and_then(|_| w.flush()).is_err() { return; }
        }
    });
}

fn get(app: &App, p: &str, _query: &str) -> Resp {
    let ha = &app.ha;
    if let Some(feed) = p.strip_prefix("/mta/") {
        if !app.cfg.trains { return err(404, "trains are turned off in ember.json"); }
        if !FEEDS.contains(&feed) { return err(404, "unknown feed"); }
        return match app.mta(feed) {
            Ok(b) => Response::from_data(b).with_header(hdr("Content-Type", "application/x-protobuf")),
            Err(e) => err(502, e),
        };
    }
    match p {
        "/api" | "/api/" => {
            let lan = lan_url(app.cfg.port);
            return reply(200, json!({
                "name": "Ember API", "docs": "See API.md", "server": "rust",
                "pet_actions": PET_ACTIONS, "toys": TOYS, "foods": FOODS,
                "device_domains": app.cfg.api_domains, "device_services": DEVICE_SERVICES,
                "token_required_for_post": !app.cfg.api_token.is_empty(), "trains": app.cfg.trains,
                "lan_url": lan, "remote": format!("{lan}/remote")}));
        }
        "/api/config" => {
            let status = lock(&ha.live).1.clone();
            return reply(200, json!({"ha": {"configured": ha.configured(), "status": status},
                                     "devices": ha.devices, "ember": ha.ember, "trains": app.cfg.trains, "brain": true}));
        }
        "/api/ha/states" => {
            let live = lock(&ha.live);
            return reply(200, json!({"configured": ha.configured(), "status": live.1, "entities": live.0}));
        }
        "/api/ping" => return reply(200, json!({"ok": true, "brain": true})),
        "/api/brain" => return reply(200, serde_json::from_str(&app.message(None).0).unwrap_or_default()),
        "/api/log" => return reply(200, lock(&app.brain).log()),
        "/api/state" => {
            let devices = if ha.configured() { ha.device_list() } else { vec![] };
            let pet = lock(&app.brain).summary();
            return reply(200, json!({"pet": pet, "devices": devices, "updated": now()}));
        }
        "/api/karaoke" => return reply(200, lock(&app.karaoke).clone()),
        _ => {}
    }
    if p.starts_with("/api/") { return err(404, "not found"); }
    // ---- static files: only the page files, never state/config/source ----
    if let Some((_, file, ctype)) = STATIC_FILES.iter().find(|(u, _, _)| *u == p) {
        return match fs::read(app.cfg.dir.join(file)) {
            Ok(b) => Response::from_data(b).with_header(hdr("Content-Type", ctype)).with_header(hdr("Cache-Control", "no-cache"))
                .with_header(hdr("Content-Security-Policy", &app.cfg.frame_policy)).with_header(hdr("X-Content-Type-Options", "nosniff"))
                .with_header(hdr("Referrer-Policy", "no-referrer")),
            Err(_) => err(404, "not found"),
        };
    }
    err(404, "not found")
}

fn post(app: &App, p: &str, body: &Value) -> Resp {
    let by = clean(body.get("by"), 24);
    let by = if by.is_empty() { "Someone".to_string() } else { by };
    let ha = &app.ha;

    // ---- screens: any brain action ----
    if p == "/api/act" {
        let Some(action) = body.get("action").filter(|a| a.is_object()) else { return err(400, "send {\"action\":{\"type\":...}}") };
        let res = app.act(action.clone());
        return reply(if res["ok"] == true { 200 } else { 409 }, res);
    }

    // ---- pet interactions (friendly API for phones and scripts) ----
    if let Some(action) = p.strip_prefix("/api/pet/") {
        if !PET_ACTIONS.contains(&action) { return err(400, format!("unknown action; try one of {PET_ACTIONS:?}")); }
        let toy = &body["toy"];
        if action == "play" && !toy.is_null() && !TOYS.contains(&s(toy)) { return err(400, format!("unknown toy; try one of {TOYS:?}")); }
        let food = &body["food"];
        if action == "feed" && !food.is_null() && !FOODS.contains(&s(food)) { return err(400, format!("unknown food; try one of {FOODS:?}")); }
        let mut a = json!({"type": action, "by": by, "screen": "api"});
        if !toy.is_null() { a["toy"] = toy.clone(); }
        if !food.is_null() { a["food"] = food.clone(); }
        if action == "play" { a["screen"] = json!(""); }   // no screen runs the mini-game: Ember plays on its own
        let res = app.act(a);
        return reply(if res["ok"] == true { 200 } else { 409 }, res);
    }

    // ---- karaoke queue ----
    if let Some(op) = p.strip_prefix("/api/karaoke/") {
        let mut k = lock(&app.karaoke);
        if !k["queue"].is_array() { *k = json!({"current": null, "queue": []}); }
        let mut out = match op {
            "join" => {
                let name = clean(body.get("name"), 24);
                if name.is_empty() { return err(400, "name is required"); }
                let entry = json!({"id": rand_hex(8), "name": name, "song": clean(body.get("song"), 60), "added": now()});
                let q = k["queue"].as_array_mut().expect("array");
                q.push(entry.clone());
                let n = q.len();
                if n > 50 { q.drain(..n - 50); }
                let pos = k["queue"].as_array().map_or(0, |q| q.len()) + usize::from(!k["current"].is_null());
                json!({"ok": true, "entry": entry, "position": pos})
            }
            "next" => {
                let q = k["queue"].as_array_mut().expect("array");
                let mut cur = if q.is_empty() { Value::Null } else { q.remove(0) };
                if cur.is_object() { cur["started"] = json!(now()); }
                k["current"] = cur.clone();
                json!({"ok": true, "current": cur})
            }
            "remove" => {
                let rid = body["id"].clone();
                let q = k["queue"].as_array_mut().expect("array");
                let before = q.len();
                q.retain(|e| e["id"] != rid);
                let mut changed = before != q.len();
                if !k["current"].is_null() && k["current"]["id"] == rid { k["current"] = Value::Null; changed = true; }
                json!({"ok": changed})
            }
            "clear" => { *k = json!({"current": null, "queue": []}); json!({"ok": true}) }
            _ => return err(400, "use join, next, remove or clear"),
        };
        out["karaoke"] = k.clone();
        drop(k);
        app.save(true);
        return reply(200, out);
    }

    // ---- Home Assistant (screens use this) ----
    if p == "/api/ha/call" {
        if !ha.configured() { return err(503, "Home Assistant isn't set up in ember.json"); }
        let data = if body["data"].is_object() { body["data"].clone() } else { json!({}) };
        return match ha.call(s(&body["domain"]), s(&body["service"]), &data) {
            Ok(()) => reply(200, json!({"ok": true})),
            Err((c, m)) => err(c, m),
        };
    }

    // ---- smart-home control (friendly verbs) ----
    if let Some(rest) = p.strip_prefix("/api/devices/") {
        let Some((entity, service)) = rest.split_once('/').filter(|(_, sv)| !sv.contains('/')) else {
            return err(400, "use /api/devices/<entity_id>/<service>");
        };
        let dom = domain(entity);
        if !app.cfg.api_domains.iter().any(|d| d == dom) {
            return err(403, format!("'{dom}' devices aren't controllable over the API (EMBER_API_DOMAINS)"));
        }
        if !DEVICE_SERVICES.contains(&service) { return err(400, format!("unknown service; try one of {DEVICE_SERVICES:?}")); }
        if !ha.configured() { return err(503, "Home Assistant isn't set up in ember.json (demo devices live on each screen)"); }
        if ha.device(entity).is_none() {
            let known: Vec<&str> = ha.devices.iter().map(|d| s(&d["entity_id"])).collect();
            return reply(404, json!({"error": "unknown device", "known": known}));
        }
        let calls = match ha.translate(entity, service, body) { Ok(c) => c, Err(e) => return err(400, e) };
        for (d, sv, data) in calls {
            if let Err((c, m)) = ha.call(&d, &sv, &data) { return err(c, m); }
        }
        return reply(200, json!({"ok": true, "by": by}));
    }
    err(404, "not found")
}

// ---------------------------------------------------------------------------------------------
fn main() {
    let dir = PathBuf::from(env("EMBER_DIR", "."));
    let config_file = PathBuf::from(env("EMBER_CONFIG", &dir.join("ember.json").to_string_lossy()));
    let cfg_json: Value = match fs::read_to_string(&config_file) {
        Ok(t) => serde_json::from_str(&t).unwrap_or_else(|e| { eprintln!("!! {} isn't valid JSON: {e}", config_file.display()); json!({}) }),
        Err(_) => json!({}),
    };
    let settings = Settings {
        host: env("EMBER_HOST", "0.0.0.0"),
        port: env("EMBER_PORT", "8080").parse().unwrap_or(8080),
        state_file: PathBuf::from(env("EMBER_STATE", &dir.join("ember_state.json").to_string_lossy())),
        api_domains: env("EMBER_API_DOMAINS", "light,climate,media_player,button,switch")
            .split(',').map(|d| d.trim().to_string()).filter(|d| !d.is_empty()).collect(),
        api_token: env("EMBER_API_TOKEN", s(&cfg_json["api_token"])),
        frame_policy: {
            let hosts = [&cfg_json["home_assistant"]["url"]].into_iter().chain(cfg_json["embed_from"].as_array().into_iter().flatten());
            let hosts: Vec<String> = hosts.filter_map(|u| origin_of(s(u))).collect();
            format!("frame-ancestors 'self' {}", hosts.join(" "))
        },
        hostnames: env("EMBER_HOSTNAMES", "").split(',').map(|d| d.trim().to_ascii_lowercase()).filter(|d| !d.is_empty()).collect(),
        trains: cfg_json["trains"].as_bool().unwrap_or(true),
        dir,
    };

    let ha = Arc::new(Ha::new(&cfg_json));
    #[cfg(unix)]
    if let Ok(m) = fs::metadata(&config_file) {
        use std::os::unix::fs::PermissionsExt;
        if m.permissions().mode() & 0o077 != 0 {
            eprintln!("!! other users of this machine can read {0}, which holds your token. Run: chmod 600 {0}", config_file.display());
        }
    }
    if ha.configured() {
        lock(&ha.live).1 = "connecting".into();
        let h = ha.clone();
        thread::spawn(move || h.poll_loop());
        println!("Home Assistant: {}  ({} devices from {})", ha.url, ha.devices.len(), config_file.display());
    } else {
        println!("Home Assistant: not set up (demo devices). Copy ember.example.json to ember.json to connect.");
    }
    println!("  House controls: {}", if settings.api_token.is_empty() { "open to everyone on your network (set \"api_token\" in ember.json to require a key)" } else { "need the key" });

    // Ember's saved state ("brain"; older servers saved the page's state as "full")
    let saved: Value = fs::read_to_string(&settings.state_file).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
    let brain_state = [&saved["brain"], &saved["full"]].into_iter().find(|v| v.is_object()).cloned();
    let brain = Brain::new(brain_state, now_ms());
    let karaoke = if saved["karaoke"].is_object() { saved["karaoke"].clone() } else { json!({"current": null, "queue": []}) };

    let addr = format!("{}:{}", settings.host, settings.port);
    let server = Arc::new(Server::http(&addr).unwrap_or_else(|e| { eprintln!("!! can't listen on {addr}: {e}"); std::process::exit(1) }));
    println!("Ember is running on your local network: {}", lan_url(settings.port));
    println!("  {} is {} (friendship {})", brain.s.name, brain.mood(), brain.level());
    println!("  API: /api   remote: /remote   controllable device domains: {}", settings.api_domains.join(", "));
    println!("  Internet: {}", if settings.trains { "only the MTA train feed (api-endpoint.mta.info). Set \"trains\": false in ember.json for none." } else { "none (trains off)" });

    let seq = brain.s.seq;
    let app = Arc::new(App {
        cfg: settings, ha, brain: Mutex::new(brain), karaoke: Mutex::new(karaoke), subs: Mutex::new(vec![]), streams: AtomicUsize::new(0), sent_seq: Mutex::new(seq),
        last_disk: Mutex::new(0.0), mta: Mutex::new(HashMap::new()), web: ureq::AgentBuilder::new().timeout(Duration::from_secs(10)).build(),
    });

    // Ember's heartbeat: advance the brain, push to screens once a second (sooner when something happens)
    {
        let app = app.clone();
        thread::spawn(move || {
            let mut beat = 0u32;
            loop {
                thread::sleep(Duration::from_millis(250));
                let before = { let mut b = lock(&app.brain); let s = b.s.seq; b.tick(now_ms(), local_now()); s };
                beat += 1;
                let changed = lock(&app.brain).s.seq != before;
                if changed || beat.is_multiple_of(4) { app.broadcast(); }
                app.save(false);
            }
        });
    }

    let workers: Vec<_> = (0..8)
        .map(|_| {
            let (server, app) = (server.clone(), app.clone());
            thread::spawn(move || {
                for mut req in server.incoming_requests() {
                    let is_stream = req.method() == &Method::Get && req.url().split('?').next() == Some("/api/stream");
                    if is_stream {
                        match gate(&app, &req) { Some(r) => { let _ = req.respond(r); } None => stream(app.clone(), req) }
                        continue;
                    }
                    let resp = handle(&app, &mut req);
                    let _ = req.respond(resp);
                }
            })
        })
        .collect();
    for w in workers { let _ = w.join(); }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ha() -> Ha {
        Ha::new(&json!({
            "home_assistant": {"url": "http://192.168.1.20:8123", "token": "t"},
            "devices": [
                {"entity_id": "light.desk"},
                {"entity_id": "media_player.tv", "remote": "remote.tv",
                 "controls": [{"label": "Sleep", "service": "remote.send_command", "entity": "remote.tv", "data": {"command": "suspend", "num_repeats": 2}}]},
                {"entity_id": "lock.front_door"}],
            "ember": {"scenes": [{"entity": "script.movie"}], "lab": {"vms": [{"entity": "switch.nas_plug"}], "router": {"cpu": "sensor.cpu"}}}
        }))
    }
    fn allowed(dom: &str, sv: &str, data: Value) -> bool { ha().check_call(dom, sv, &data).is_ok() }

    #[test]
    fn normal_controls_work() {
        assert!(allowed("light", "turn_on", json!({"entity_id": "light.desk", "brightness_pct": 40})));
        assert!(allowed("light", "turn_off", json!({"entity_id": ["light.desk"]})));
        assert!(allowed("media_player", "volume_set", json!({"entity_id": "media_player.tv", "volume_level": 0.2})));
        assert!(allowed("remote", "send_command", json!({"entity_id": "remote.tv", "command": "wakeup"})));
        assert!(allowed("script", "turn_on", json!({"entity_id": "script.movie"})));
    }
    #[test]
    fn a_script_name_is_not_a_service() {
        assert!(!allowed("script", "unlock_everything", json!({"entity_id": "light.desk"})));
        assert!(!allowed("script", "unlock_everything", json!({"entity_id": "script.movie"})));
        assert!(!allowed("script", "turn_on", json!({"entity_id": "script.movie", "variables": {"door": "front"}})));
    }
    #[test]
    fn other_targets_cannot_be_smuggled_in() {
        for k in ["area_id", "device_id", "label_id", "floor_id"] {
            assert!(!allowed("light", "turn_off", json!({"entity_id": "light.desk", k: "x"})), "{k}");
        }
        assert!(!allowed("light", "turn_off", json!({"entity_id": ["light.desk", "light.other"]})));
        assert!(!allowed("light", "turn_off", json!({"entity_id": "all"})));
        assert!(!allowed("light", "turn_off", json!({})));
    }
    #[test]
    fn locks_and_dangerous_services_stay_out() {
        assert!(!allowed("lock", "unlock", json!({"entity_id": "lock.front_door"})));
        assert!(!allowed("light", "turn_on", json!({"entity_id": "lock.front_door"})));
        assert!(!allowed("scene", "apply", json!({"entity_id": "script.movie", "entities": {"lock.front_door": "unlocked"}})));
        assert!(!allowed("media_player", "play_media", json!({"entity_id": "media_player.tv", "media_content_id": "http://x"})));
        assert!(!allowed("homeassistant", "restart", json!({"entity_id": "light.desk"})));
    }
    #[test]
    fn the_server_closet_is_read_only() {
        assert!(ha().wanted.contains("switch.nas_plug") && ha().wanted.contains("sensor.cpu"));
        assert!(!allowed("switch", "turn_off", json!({"entity_id": "switch.nas_plug"})));
    }
    #[test]
    fn tile_controls_may_only_send_what_ember_json_says() {
        assert!(allowed("remote", "send_command", json!({"entity_id": "remote.tv", "command": "suspend", "num_repeats": 2})));
        assert!(!allowed("remote", "send_command", json!({"entity_id": "remote.tv", "command": "suspend", "num_repeats": 99})));
    }
    #[test]
    fn the_token_only_goes_to_local_addresses() {
        assert!(resolve_local("127.0.0.1:8123").is_ok());
        assert!(resolve_local("192.168.1.20:8123").is_ok());
        assert!(resolve_local("8.8.8.8:80").is_err());
        assert!(resolve_local("[2001:4860:4860::8888]:80").is_err());
    }
    #[test]
    fn strangers_hosts_are_refused() {
        assert!(host_ok("192.168.1.5:8080", &[]) && host_ok("ember.local:8080", &[]) && host_ok("ember", &[]));
        assert!(!host_ok("evil.example.com", &[]) && !host_ok("ember.local.evil.com:8080", &[]));
        assert!(host_ok("ember.mine.com", &["ember.mine.com".into()]));
    }
    #[test]
    fn guests_can_only_join_karaoke() {
        assert!(!needs_key("/api/karaoke/join"));
        for p in ["/api/karaoke/next", "/api/karaoke/remove", "/api/karaoke/clear", "/api/karaoke/join/", "/api/act", "/api/pet/feed",
                  "/api/ha/call", "/api/devices/light.desk/toggle"] { assert!(needs_key(p), "{p}"); }
    }
    #[test]
    fn helpers() {
        assert!(same_secret("abc", "abc") && !same_secret("abc", "abd") && !same_secret("abc", ""));
        assert_eq!(origin_of("http://192.168.1.20:8123/x").as_deref(), Some("http://192.168.1.20:8123"));
        assert_eq!(origin_of("http://a; script-src *"), None);
        assert_eq!(origin_of("javascript:alert(1)"), None);
        let a = public_attrs(&json!({"entity_picture": "/x?token=1", "access_token": "t", "volume_level": 1}));
        assert_eq!(a, json!({"volume_level": 1}));
    }
}
