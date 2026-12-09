#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::ffi::c_void;
use std::fs;
use std::io::BufRead;
use std::mem::size_of;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ed25519_dalek::{Signature, VerifyingKey};
use notify::{EventKind, RecursiveMode, Watcher};
use sha2::{Digest, Sha256};
use tauri::menu::{CheckMenuItem, Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, PhysicalPosition, WebviewWindow, WindowEvent, Wry};
use tauri_plugin_autostart::{MacosLauncher, ManagerExt};
use tauri_plugin_global_shortcut::{GlobalShortcutExt, Shortcut, ShortcutState};

const NO_WINDOW: u32 = 0x0800_0000;
const MAX_DEPTH: usize = 6;
const MAX_ENTRIES: usize = 200_000;
const WIN_WIDTH: f64 = 700.0;
const VERSION: &str = env!("CARGO_PKG_VERSION");
const REPO: &str = "xeminz/Quicklaunch";
// Oeffentlicher Schluessel, mit dem jedes Update signiert sein muss (Ed25519, hex)
const UPDATE_KEY: &str = "dc6398079ef671329fda7b65692eb4516327b048c11f6abffb28ff95f090e354";
const SHORTCUT_FALLBACKS: [&str; 2] = ["Ctrl+Alt+Space", "Alt+Shift+Space"];

fn mlock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

// Schreibt erst in eine temporaere Datei und benennt sie dann um, damit nie eine halbe Datei entsteht
fn write_atomic(path: &Path, data: &[u8]) {
    if let Some(d) = path.parent() {
        let _ = fs::create_dir_all(d);
    }
    let tmp = path.with_extension("tmp");
    if fs::write(&tmp, data).is_ok() {
        let _ = fs::rename(&tmp, path);
    }
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Option<T> {
    serde_json::from_str(&fs::read_to_string(path).ok()?).ok()
}

fn write_json<T: Serialize>(path: &Path, v: &T) {
    if let Ok(s) = serde_json::to_string_pretty(v) {
        write_atomic(path, s.as_bytes());
    }
}

// ---------- Einstellungen ----------

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Settings {
    shortcut: String,
    engine: String,
    suggest: bool,
    folders: Vec<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            shortcut: "Alt+Space".into(),
            engine: "google".into(),
            suggest: true,
            folders: vec![],
        }
    }
}

// ---------- Nutzung (zuletzt und oft geoeffnet) ----------

#[derive(Clone, Default, Serialize, Deserialize)]
struct Use {
    n: u32,
    t: u64,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct Usage {
    apps: HashMap<String, Use>,  // AppID -> Nutzung
    paths: HashMap<String, Use>, // Pfad -> Nutzung
}

// Bonus fuer die Sortierung: oft und kuerzlich genutzt = weiter oben
fn boost(u: &Use, t: u64) -> f32 {
    let days = t.saturating_sub(u.t) as f32 / 86400.0;
    ((1.0 + u.n as f32).ln() * 0.6 / (1.0 + days / 14.0)).min(1.5)
}

// ---------- Index (im Speicher, mit Cache auf der Festplatte) ----------

struct Meta {
    lower: String,
    dir: bool,
}

#[derive(Clone, Serialize, Deserialize)]
struct AppEntry {
    name: String,
    id: String,
}

#[derive(Default)]
struct Index {
    files: HashMap<String, Meta>, // Pfad -> Meta
    apps: Vec<AppEntry>,
    dirty: bool,
}

struct Shared {
    dir: PathBuf,
    index: Mutex<Index>,
    icons: Mutex<HashMap<String, String>>,
    update: Mutex<Option<UpdateInfo>>,
    last_check: Mutex<Option<Instant>>,
    settings: Mutex<Settings>,
    usage: Mutex<Usage>,
    active_shortcut: Mutex<String>,
    rescan: Mutex<Option<Sender<()>>>,
    watcher: Mutex<Option<notify::RecommendedWatcher>>,
    pending: AtomicBool,
    closing: AtomicBool,
}

struct TrayItems {
    open: MenuItem<Wry>,
    auto: CheckMenuItem<Wry>,
}

fn bad_name(n: &str) -> bool {
    n.starts_with('.') || n.starts_with("node_modules") || n == "__pycache__" || n == "AppData" || n == "$RECYCLE.BIN"
}

// Nur die Teile unterhalb des Suchordners pruefen, damit eigene Ordner (auch in AppData) funktionieren
fn skipped(p: &Path, roots: &[PathBuf]) -> bool {
    let rel = roots.iter().find_map(|r| p.strip_prefix(r).ok()).unwrap_or(p);
    rel.components().any(|c| bad_name(&c.as_os_str().to_string_lossy()))
}

fn entry(p: &Path, dir: bool) -> Option<(String, Meta)> {
    let name = p.file_name()?.to_string_lossy().to_lowercase();
    Some((p.to_string_lossy().to_string(), Meta { lower: name, dir }))
}

fn walk(dir: &Path, depth: usize, out: &mut Vec<(String, Meta)>) {
    if depth > MAX_DEPTH || out.len() > MAX_ENTRIES {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        if bad_name(&e.file_name().to_string_lossy()) {
            continue;
        }
        let Ok(ft) = e.file_type() else { continue };
        let p = e.path();
        if ft.is_dir() {
            // Cache- und Build-Ordner (z. B. Rusts target) markieren sich mit CACHEDIR.TAG
            if p.join("CACHEDIR.TAG").exists() {
                continue;
            }
            if let Some(x) = entry(&p, true) {
                out.push(x);
            }
            walk(&p, depth + 1, out);
        } else if ft.is_file() {
            if let Some(x) = entry(&p, false) {
                out.push(x);
            }
        }
    }
}

fn known_roots() -> Vec<PathBuf> {
    [
        dirs::desktop_dir(),
        dirs::document_dir(),
        dirs::download_dir(),
        dirs::picture_dir(),
        dirs::video_dir(),
        dirs::audio_dir(),
        dirs::home_dir().map(|h| h.join("OneDrive")),
    ]
    .into_iter()
    .flatten()
    .collect()
}

// Standardordner plus die eigenen Ordner aus den Einstellungen
fn roots(sh: &Shared) -> Vec<PathBuf> {
    let mut v = known_roots();
    for f in &mlock(&sh.settings).folders {
        let f = f.trim();
        if !f.is_empty() {
            v.push(PathBuf::from(f));
        }
    }
    let mut v: Vec<PathBuf> = v.into_iter().filter(|p| p.is_dir()).collect();
    v.sort();
    v.dedup();
    v
}

// nur die obersten Ordner scannen (keine doppelte Arbeit, wenn z. B. Desktop in OneDrive liegt)
fn top_level(all: &[PathBuf]) -> Vec<PathBuf> {
    all.iter()
        .filter(|p| !all.iter().any(|q| q != *p && p.starts_with(q)))
        .cloned()
        .collect()
}

fn full_scan(all: &[PathBuf]) -> HashMap<String, Meta> {
    let mut out = Vec::new();
    for r in all {
        if let Some(x) = entry(r, true) {
            out.push(x);
        }
    }
    for r in top_level(all) {
        walk(&r, 0, &mut out);
    }
    out.into_iter().collect()
}

fn load_apps() -> Vec<AppEntry> {
    let cmd = "[Console]::OutputEncoding=[Text.Encoding]::UTF8; Get-StartApps | ConvertTo-Json";
    let Ok(out) = Command::new("powershell")
        .args(["-NoProfile", "-Command", cmd])
        .creation_flags(NO_WINDOW)
        .output()
    else {
        return vec![];
    };
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    let Ok(v) = serde_json::from_str::<serde_json::Value>(text.trim_start_matches('\u{feff}')) else {
        return vec![];
    };
    let items = match v {
        serde_json::Value::Array(a) => a,
        o @ serde_json::Value::Object(_) => vec![o],
        _ => vec![],
    };
    items
        .iter()
        .filter_map(|x| {
            Some(AppEntry {
                name: x.get("Name")?.as_str()?.to_string(),
                id: x.get("AppID")?.as_str()?.to_string(),
            })
        })
        .collect()
}

fn snapshot(i: &Index) -> (String, String) {
    let mut tsv = String::with_capacity(i.files.len() * 80);
    for (p, m) in &i.files {
        tsv.push(if m.dir { 'D' } else { 'F' });
        tsv.push('\t');
        tsv.push_str(p);
        tsv.push('\n');
    }
    (tsv, serde_json::to_string(&i.apps).unwrap_or_default())
}

fn load_cache(dir: &Path, i: &mut Index) {
    if let Ok(f) = fs::File::open(dir.join("files.tsv")) {
        for line in std::io::BufReader::new(f).lines().map_while(Result::ok) {
            if let Some((k, p)) = line.split_once('\t') {
                if let Some((key, m)) = entry(Path::new(p), k == "D") {
                    i.files.insert(key, m);
                }
            }
        }
    }
    if let Some(a) = read_json::<Vec<AppEntry>>(&dir.join("apps.json")) {
        i.apps = a;
    }
}

fn spawn_background(sh: Arc<Shared>) {
    // Apps: beim Start und danach alle 10 Minuten
    let s = sh.clone();
    std::thread::spawn(move || loop {
        let apps = load_apps();
        if !apps.is_empty() {
            let mut i = mlock(&s.index);
            i.apps = apps;
            i.dirty = true;
        }
        std::thread::sleep(Duration::from_secs(600));
    });
    // Dateien: Vollscan beim Start, danach alle 6 Stunden oder wenn sich die Ordner aendern
    let (tx, rx) = channel::<()>();
    *mlock(&sh.rescan) = Some(tx);
    let s = sh.clone();
    std::thread::spawn(move || loop {
        let files = full_scan(&roots(&s));
        {
            let mut i = mlock(&s.index);
            i.files = files;
            i.dirty = true;
        }
        let _ = rx.recv_timeout(Duration::from_secs(6 * 3600));
        while rx.try_recv().is_ok() {}
    });
    // Cache auf die Festplatte schreiben, wenn sich etwas geaendert hat
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_secs(60));
        let snap = {
            let mut i = mlock(&sh.index);
            if i.dirty {
                i.dirty = false;
                Some(snapshot(&i))
            } else {
                None
            }
        };
        if let Some((t, a)) = snap {
            write_atomic(&sh.dir.join("files.tsv"), t.as_bytes());
            write_atomic(&sh.dir.join("apps.json"), a.as_bytes());
        }
    });
}

fn request_rescan(sh: &Shared) {
    if let Some(tx) = mlock(&sh.rescan).as_ref() {
        let _ = tx.send(());
    }
}

// Live-Updates: neue, geloeschte und umbenannte Dateien werden sofort im Index nachgetragen
fn restart_watcher(sh: &Arc<Shared>) {
    let rts = top_level(&roots(sh));
    let s = sh.clone();
    let rts2 = rts.clone();
    let handler = move |res: notify::Result<notify::Event>| {
        let Ok(ev) = res else { return };
        if !matches!(
            ev.kind,
            EventKind::Create(_) | EventKind::Remove(_) | EventKind::Modify(notify::event::ModifyKind::Name(_))
        ) {
            return;
        }
        let mut adds: Vec<(String, Meta)> = Vec::new();
        let mut gone: Vec<String> = Vec::new();
        for p in &ev.paths {
            if skipped(p, &rts2) {
                continue;
            }
            if p.exists() {
                let dir = p.is_dir();
                if let Some(x) = entry(p, dir) {
                    adds.push(x);
                }
                if dir {
                    walk(p, MAX_DEPTH - 3, &mut adds);
                }
            } else {
                gone.push(p.to_string_lossy().to_string());
            }
        }
        let mut i = mlock(&s.index);
        for k in gone {
            let was_dir = i.files.remove(&k).map(|m| m.dir).unwrap_or(false);
            if was_dir {
                let pre = format!("{}\\", k);
                i.files.retain(|x, _| !x.starts_with(&pre));
            }
        }
        for (k, m) in adds {
            i.files.insert(k, m);
        }
        i.dirty = true;
    };
    let w = notify::recommended_watcher(handler).ok().map(|mut w| {
        for r in &rts {
            let _ = w.watch(r, RecursiveMode::Recursive);
        }
        w
    });
    let old = std::mem::replace(&mut *mlock(&sh.watcher), w);
    drop(old);
}

// ---------- Suche ----------

#[derive(Serialize)]
struct Item {
    kind: String,
    tag: String,
    name: String,
    sub: String,
    id: Option<String>,
    path: Option<String>,
    s: f32,
}

fn name_of(p: &str) -> String {
    Path::new(p)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| p.to_string())
}

fn parent_of(p: &str) -> String {
    Path::new(p)
        .parent()
        .map(|x| x.to_string_lossy().to_string())
        .unwrap_or_default()
}

// Passen die Anfangsbuchstaben der Woerter? "vsc" -> "Visual Studio Code"
fn initials_match(name: &str, q: &str) -> bool {
    let mut qi = q.chars().peekable();
    let mut prev = false;
    for c in name.chars() {
        let alnum = c.is_alphanumeric();
        if alnum && !prev {
            match qi.peek() {
                None => return true,
                Some(&x) if x == c => {
                    qi.next();
                }
                Some(_) => return false,
            }
        }
        prev = alnum;
    }
    qi.peek().is_none()
}

// Alle Zeichen der Suche kommen in der richtigen Reihenfolge vor
fn subsequence(name: &str, q: &str) -> bool {
    let mut it = name.chars();
    q.chars().all(|c| it.any(|x| x == c))
}

// name und q sind kleingeschrieben
fn score(name: &str, q: &str, fuzzy: bool) -> f32 {
    if q.is_empty() {
        return 1.0;
    }
    if name.starts_with(q) {
        return 4.0;
    }
    if name.contains(q) {
        let word_start = name
            .match_indices(q)
            .any(|(i, _)| name[..i].chars().last().is_some_and(|c| !c.is_alphanumeric()));
        return if word_start { 3.5 } else { 3.0 };
    }
    if q.chars().count() >= 2 && !q.contains(' ') && initials_match(name, q) {
        // bei Apps sind Anfangsbuchstaben ein starker Treffer
        return if fuzzy { 4.2 } else { 3.2 };
    }
    if fuzzy && subsequence(name, q) {
        return 1.0;
    }
    0.0
}

fn app_item(a: &AppEntry, s: f32) -> Item {
    Item {
        kind: "app".into(),
        tag: "App".into(),
        name: a.name.clone(),
        sub: "App".into(),
        id: Some(a.id.clone()),
        path: None,
        s,
    }
}

fn path_item(p: &str, dir: bool, s: f32) -> Item {
    Item {
        kind: String::from(if dir { "folder" } else { "file" }),
        tag: String::from(if dir { "Ordner" } else { "Datei" }),
        name: name_of(p),
        sub: parent_of(p),
        id: None,
        path: Some(p.to_string()),
        s,
    }
}

// Leere Suche: zuletzt und oft genutzte Eintraege
fn recent(idx: &Index, u: &Usage, mode: &str, t: u64) -> Vec<Item> {
    let mut list: Vec<Item> = Vec::new();
    if mode != "#" {
        for (id, x) in &u.apps {
            if let Some(a) = idx.apps.iter().find(|a| &a.id == id) {
                list.push(app_item(a, boost(x, t)));
            }
        }
    }
    if mode != "@" {
        for (p, x) in &u.paths {
            let dir = match idx.files.get(p) {
                Some(m) => m.dir,
                None => {
                    let pp = Path::new(p);
                    if !pp.exists() {
                        continue;
                    }
                    pp.is_dir()
                }
            };
            list.push(path_item(p, dir, boost(x, t)));
        }
    }
    list.sort_by(|a, b| b.s.total_cmp(&a.s));
    list.truncate(6);
    for it in list.iter_mut() {
        it.sub = if it.kind == "app" { "Zuletzt verwendet".into() } else { format!("Zuletzt verwendet · {}", it.sub) };
    }
    if mode == "@" {
        let mut apps: Vec<&AppEntry> = idx.apps.iter().filter(|a| !list.iter().any(|x| x.id.as_ref() == Some(&a.id))).collect();
        apps.sort_by_key(|a| a.name.to_lowercase());
        for a in apps.into_iter().take(8usize.saturating_sub(list.len())) {
            list.push(app_item(a, 0.0));
        }
    }
    list
}

#[tauri::command(async)]
fn search(app: AppHandle, q: String, mode: String) -> Vec<Item> {
    let sh = app.state::<Arc<Shared>>();
    let q = q.trim().to_lowercase();
    let t = now();
    let usage = mlock(&sh.usage).clone();
    let idx = mlock(&sh.index);
    if q.is_empty() {
        return recent(&idx, &usage, &mode, t);
    }
    let mut out: Vec<Item> = Vec::new();
    if mode != "#" {
        for a in &idx.apps {
            let s = score(&a.name.to_lowercase(), &q, true);
            if s > 0.0 {
                let b = usage.apps.get(&a.id).map(|u| boost(u, t)).unwrap_or(0.0);
                out.push(app_item(a, s + 0.5 + b)); // Apps vor Dateien mit gleich gutem Treffer
            }
        }
    }
    if mode != "@" && q.chars().count() > 1 {
        let mut hits: Vec<(f32, usize, &String, bool)> = Vec::new();
        for (p, m) in idx.files.iter() {
            let s = score(&m.lower, &q, false);
            if s > 0.0 {
                let b = usage.paths.get(p).map(|u| boost(u, t)).unwrap_or(0.0);
                hits.push((s + b + if m.dir { 0.3 } else { 0.0 }, m.lower.len(), p, m.dir));
            }
        }
        hits.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
        for (s, _, p, dir) in hits.into_iter().take(8) {
            out.push(path_item(p, dir, s));
        }
    }
    out.sort_by(|a, b| b.s.total_cmp(&a.s).then(a.name.len().cmp(&b.name.len())));
    out.truncate(8);
    out
}

// ---------- Starten ----------

#[derive(Deserialize)]
struct LaunchReq {
    kind: String,
    id: Option<String>,
    path: Option<String>,
}

fn target(item: &LaunchReq) -> Option<String> {
    match item.kind.as_str() {
        "app" => item.id.as_ref().map(|id| format!("shell:AppsFolder\\{}", id)),
        "file" | "folder" => item.path.clone(),
        _ => None,
    }
}

fn record(app: &AppHandle, item: &LaunchReq) {
    let sh = app.state::<Arc<Shared>>();
    let snapshot = {
        let mut guard = mlock(&sh.usage);
        let u = &mut *guard;
        let map_key = match item.kind.as_str() {
            "app" => item.id.clone().map(|k| (true, k)),
            "file" | "folder" => item.path.clone().map(|k| (false, k)),
            _ => None,
        };
        let Some((is_app, k)) = map_key else { return };
        let map = if is_app { &mut u.apps } else { &mut u.paths };
        let e = map.entry(k).or_default();
        e.n = e.n.saturating_add(1);
        e.t = now();
        // nicht endlos wachsen lassen
        for m in [&mut u.apps, &mut u.paths] {
            if m.len() > 300 {
                let mut v: Vec<(String, u64)> = m.iter().map(|(k, x)| (k.clone(), x.t)).collect();
                v.sort_by_key(|x| std::cmp::Reverse(x.1));
                for (k, _) in v.into_iter().skip(250) {
                    m.remove(&k);
                }
            }
        }
        u.clone()
    };
    write_json(&sh.dir.join("usage.json"), &snapshot);
}

fn explorer(arg: &str) {
    let _ = Command::new("explorer.exe").arg(arg).creation_flags(NO_WINDOW).spawn();
}

#[tauri::command(async)]
fn launch(app: AppHandle, item: LaunchReq) {
    if let Some(t) = target(&item) {
        explorer(&t);
        record(&app, &item);
    }
}

#[tauri::command(async)]
fn launch_admin(app: AppHandle, item: LaunchReq) -> Result<(), String> {
    use windows::core::{w, HSTRING, PCWSTR};
    use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    let t = target(&item).ok_or("Nichts zum Starten")?;
    let file = HSTRING::from(t.as_str());
    let r = unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        ShellExecuteW(None, w!("runas"), &file, PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL)
    };
    if (r.0 as isize) <= 32 {
        return Err("Start als Administrator fehlgeschlagen".into());
    }
    record(&app, &item);
    Ok(())
}

#[tauri::command(async)]
fn reveal(path: String) {
    if path.contains('"') {
        return;
    }
    let _ = Command::new("explorer.exe")
        .raw_arg(format!("/select,\"{}\"", path))
        .creation_flags(NO_WINDOW)
        .spawn();
}

#[tauri::command(async)]
fn open_url(url: String) {
    if url.starts_with("https://") || url.starts_with("http://") {
        // direkt an die Windows-Shell: oeffnet den Standardbrowser (explorer.exe oeffnete bei Suchlinks einen Ordner)
        let _ = Command::new("rundll32.exe")
            .args(["url.dll,FileProtocolHandler", url.as_str()])
            .creation_flags(NO_WINDOW)
            .spawn();
    }
}

// ---------- Netzwerk ----------

fn http_get(url: &str, headers: &[(&str, &str)], timeout: Duration, max: u64) -> Result<Vec<u8>, ureq::Error> {
    let mut req = ureq::get(url).header("User-Agent", "QuickLaunch");
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let mut resp = req.config().timeout_global(Some(timeout)).build().call()?;
    resp.body_mut().with_config().limit(max).read_to_vec()
}

fn urlencode(s: &str) -> String {
    let mut o = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => o.push(b as char),
            _ => o.push_str(&format!("%{:02X}", b)),
        }
    }
    o
}

fn suggest_url(engine: &str, q: &str) -> String {
    let base = match engine {
        "ddg" => "https://duckduckgo.com/ac/?type=list&q=",
        "bing" => "https://api.bing.com/osjson.aspx?query=",
        "ecosia" => "https://ac.ecosia.org/autocomplete?type=list&q=",
        _ => "https://suggestqueries.google.com/complete/search?client=firefox&hl=de&q=",
    };
    format!("{}{}", base, urlencode(q))
}

#[tauri::command(async)]
fn suggest(app: AppHandle, q: String) -> Vec<String> {
    let sh = app.state::<Arc<Shared>>();
    let (engine, on) = {
        let s = mlock(&sh.settings);
        (s.engine.clone(), s.suggest)
    };
    if !on || q.trim().is_empty() {
        return vec![];
    }
    let Ok(buf) = http_get(&suggest_url(&engine, &q), &[], Duration::from_millis(2500), 1_000_000) else {
        return vec![];
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&String::from_utf8_lossy(&buf)) else {
        return vec![];
    };
    v.get(1)
        .and_then(|a| a.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).take(5).collect())
        .unwrap_or_default()
}

// ---------- Rechner ----------

struct Calc {
    c: Vec<char>,
    i: usize,
}

impl Calc {
    fn peek(&mut self) -> Option<char> {
        while self.c.get(self.i).is_some_and(|c| c.is_whitespace()) {
            self.i += 1;
        }
        self.c.get(self.i).copied()
    }
    fn eat(&mut self, ch: &[char]) -> Option<char> {
        let p = self.peek()?;
        if ch.contains(&p) {
            self.i += 1;
            Some(p)
        } else {
            None
        }
    }
    fn expr(&mut self) -> Option<f64> {
        let mut v = self.term()?;
        while let Some(op) = self.eat(&['+', '-']) {
            let r = self.term()?;
            v = if op == '+' { v + r } else { v - r };
        }
        Some(v)
    }
    fn term(&mut self) -> Option<f64> {
        let mut v = self.unary()?;
        while let Some(op) = self.eat(&['*', '/', '×', '÷']) {
            let r = self.unary()?;
            v = if op == '*' || op == '×' { v * r } else { v / r };
        }
        Some(v)
    }
    fn unary(&mut self) -> Option<f64> {
        if self.eat(&['-']).is_some() {
            return Some(-self.unary()?);
        }
        if self.eat(&['+']).is_some() {
            return self.unary();
        }
        self.power()
    }
    fn power(&mut self) -> Option<f64> {
        let b = self.postfix()?;
        if self.eat(&['^']).is_some() {
            return Some(b.powf(self.unary()?));
        }
        Some(b)
    }
    fn postfix(&mut self) -> Option<f64> {
        let mut v = self.primary()?;
        while self.eat(&['%']).is_some() {
            v /= 100.0;
        }
        Some(v)
    }
    fn primary(&mut self) -> Option<f64> {
        if self.eat(&['(']).is_some() {
            let v = self.expr()?;
            self.eat(&[')'])?;
            return Some(v);
        }
        self.peek()?;
        let start = self.i;
        while self.c.get(self.i).is_some_and(|c| c.is_ascii_digit() || *c == '.' || *c == ',') {
            self.i += 1;
        }
        if start == self.i {
            return None;
        }
        let s: String = self.c[start..self.i].iter().map(|c| if *c == ',' { '.' } else { *c }).collect();
        s.parse().ok()
    }
}

fn calc_expr(input: &str) -> Option<f64> {
    let mut s = input.trim();
    let mut forced = false;
    for pre in ["rechnung ", "rechne ", "calc ", "="] {
        if s.len() >= pre.len() && s[..pre.len()].eq_ignore_ascii_case(pre) {
            s = s[pre.len()..].trim();
            forced = true;
            break;
        }
    }
    let ops = ['+', '-', '*', '/', '^', '%', '×', '÷'];
    if !s.chars().all(|c| c.is_ascii_digit() || c.is_whitespace() || "+-*/().,%^×÷".contains(c))
        || !s.chars().any(|c| c.is_ascii_digit())
        || (!forced && !s.chars().any(|c| ops.contains(&c)))
    {
        return None;
    }
    let mut p = Calc { c: s.chars().collect(), i: 0 };
    let v = p.expr()?;
    if p.peek().is_some() || !v.is_finite() {
        return None;
    }
    Some((v * 1e10).round() / 1e10)
}

#[tauri::command]
fn calc(expr: String) -> Option<f64> {
    calc_expr(&expr)
}

// ---------- Updates ueber GitHub-Releases (mit Pruefsumme und Signatur) ----------

#[derive(Clone, Serialize)]
struct UpdateInfo {
    version: String,
    url: String,
    sha_url: String,
    sig_url: String,
}

fn parse_ver(s: &str) -> Vec<u32> {
    s.trim_start_matches('v')
        .split('.')
        .map(|p| p.chars().take_while(|c| c.is_ascii_digit()).collect::<String>().parse().unwrap_or(0))
        .collect()
}

fn newer(a: &str, b: &str) -> bool {
    let (mut x, mut y) = (parse_ver(a), parse_ver(b));
    let n = x.len().max(y.len());
    x.resize(n, 0);
    y.resize(n, 0);
    x > y
}

fn hex_decode(s: &str) -> Option<Vec<u8>> {
    let s = s.trim();
    if s.len() % 2 != 0 {
        return None;
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok()).collect()
}

fn verify_sig(key_hex: &str, data: &[u8], sig_hex: &str) -> bool {
    let Some(k) = hex_decode(key_hex).and_then(|v| <[u8; 32]>::try_from(v).ok()) else { return false };
    let Some(s) = hex_decode(sig_hex).and_then(|v| <[u8; 64]>::try_from(v).ok()) else { return false };
    let Ok(pk) = VerifyingKey::from_bytes(&k) else { return false };
    pk.verify_strict(data, &Signature::from_bytes(&s)).is_ok()
}

// None = Netzwerkfehler, Some(None) = kein Update, Some(Some(..)) = Update verfuegbar
fn fetch_update() -> Option<Option<UpdateInfo>> {
    let url = format!("https://api.github.com/repos/{}/releases/latest", REPO);
    let body = match http_get(&url, &[("Accept", "application/vnd.github+json")], Duration::from_secs(6), 2_000_000) {
        Ok(b) => b,
        Err(ureq::Error::StatusCode(404)) => return Some(None), // noch kein Release
        Err(_) => return None,
    };
    let v: serde_json::Value = serde_json::from_slice(&body).ok()?;
    let tag = v.get("tag_name")?.as_str()?;
    let clean: String = tag
        .trim_start_matches('v')
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '-')
        .collect();
    if !newer(&clean, VERSION) {
        return Some(None);
    }
    let assets = v.get("assets")?.as_array()?;
    let find = |name: &str| -> Option<String> {
        assets
            .iter()
            .find(|a| a.get("name").and_then(|n| n.as_str()) == Some(name))
            .and_then(|a| a.get("browser_download_url"))
            .and_then(|u| u.as_str())
            .map(String::from)
    };
    match (find("quicklaunch.exe"), find("quicklaunch.exe.sha256"), find("quicklaunch.exe.sig")) {
        (Some(u), Some(s), Some(g)) => Some(Some(UpdateInfo { version: clean, url: u, sha_url: s, sig_url: g })),
        _ => Some(None),
    }
}

#[tauri::command]
fn version() -> String {
    VERSION.to_string()
}

#[tauri::command(async)]
fn check_update(app: AppHandle, force: bool) -> Result<Option<UpdateInfo>, String> {
    let sh = app.state::<Arc<Shared>>();
    if !force {
        if let Some(t) = *mlock(&sh.last_check) {
            if t.elapsed() < Duration::from_secs(86400) {
                return Ok(mlock(&sh.update).clone());
            }
        }
    }
    // Netzwerkfehler nicht als "aktuell" melden
    let found = fetch_update().ok_or("Keine Verbindung zu GitHub")?;
    *mlock(&sh.last_check) = Some(Instant::now());
    *mlock(&sh.update) = found.clone();
    Ok(found)
}

fn download(url: &str, max: u64) -> Result<Vec<u8>, String> {
    http_get(url, &[], Duration::from_secs(120), max).map_err(|e| e.to_string())
}

#[tauri::command(async)]
fn install_update(app: AppHandle) -> Result<(), String> {
    let sh = app.state::<Arc<Shared>>();
    let info = mlock(&sh.update).clone().ok_or("Kein Update bekannt")?;
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let bytes = download(&info.url, 150_000_000)?;
    let sha_txt = String::from_utf8_lossy(&download(&info.sha_url, 4096)?).to_string();
    let want: String = sha_txt.trim().chars().take(64).collect::<String>().to_lowercase();
    let got: String = Sha256::digest(&bytes).iter().map(|b| format!("{:02x}", b)).collect();
    if want != got {
        return Err("Pruefsumme stimmt nicht".into());
    }
    let sig_txt = String::from_utf8_lossy(&download(&info.sig_url, 4096)?).to_string();
    if !verify_sig(UPDATE_KEY, &bytes, &sig_txt) {
        return Err("Signatur ungueltig".into());
    }
    if bytes.len() < 1_000_000 || &bytes[..2] != b"MZ" {
        return Err("Keine gueltige Programmdatei".into());
    }
    let new = exe.with_file_name("quicklaunch.new");
    let old = exe.with_file_name("quicklaunch.old.exe");
    fs::write(&new, &bytes).map_err(|e| e.to_string())?;
    let _ = fs::remove_file(&old);
    // Eine laufende exe kann man umbenennen, aber nicht ueberschreiben
    fs::rename(&exe, &old).map_err(|e| e.to_string())?;
    if let Err(e) = fs::rename(&new, &exe) {
        let _ = fs::rename(&old, &exe);
        return Err(e.to_string());
    }
    // Die neue Version wartet selbst, bis dieses Programm beendet ist (Einzelinstanz-Sperre)
    Command::new(&exe)
        .args(["--wait-pid", &std::process::id().to_string()])
        .spawn()
        .map_err(|e| e.to_string())?;
    app.exit(0);
    Ok(())
}

fn wait_for_pid(pid: u32) {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE};
    unsafe {
        if let Ok(h) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) {
            WaitForSingleObject(h, 15_000);
            let _ = CloseHandle(h);
        }
    }
}

// ---------- Original-Icons (wie im Windows-Startmenue) ----------

fn b64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut o = String::with_capacity(data.len() * 4 / 3 + 4);
    for c in data.chunks(3) {
        let n = ((c[0] as u32) << 16) | ((*c.get(1).unwrap_or(&0) as u32) << 8) | (*c.get(2).unwrap_or(&0) as u32);
        o.push(T[((n >> 18) & 63) as usize] as char);
        o.push(T[((n >> 12) & 63) as usize] as char);
        o.push(if c.len() > 1 { T[((n >> 6) & 63) as usize] as char } else { '=' });
        o.push(if c.len() > 2 { T[(n & 63) as usize] as char } else { '=' });
    }
    o
}

fn fnv(s: &str) -> u64 {
    let mut h = 0xcbf29ce484222325u64;
    for b in s.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

// Holt das Icon direkt von der Windows-Shell: funktioniert fuer klassische Programme,
// Store-Apps ("shell:AppsFolder\...") sowie fuer Dateien und Ordner.
fn shell_icon_png(parsing_name: &str) -> Option<Vec<u8>> {
    use windows::core::HSTRING;
    use windows::Win32::Foundation::SIZE;
    use windows::Win32::Graphics::Gdi::{
        DeleteObject, GetDC, GetDIBits, GetObjectW, ReleaseDC, BITMAP, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, HGDIOBJ,
    };
    use windows::Win32::System::Com::{CoInitializeEx, IBindCtx, COINIT_APARTMENTTHREADED};
    use windows::Win32::UI::Shell::{IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF_BIGGERSIZEOK, SIIGBF_ICONONLY};
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let name = HSTRING::from(parsing_name);
        let factory: IShellItemImageFactory = SHCreateItemFromParsingName(&name, None::<&IBindCtx>).ok()?;
        let hbm = factory
            .GetImage(SIZE { cx: 64, cy: 64 }, SIIGBF_ICONONLY | SIIGBF_BIGGERSIZEOK)
            .ok()?;
        let mut bm = BITMAP::default();
        if GetObjectW(HGDIOBJ(hbm.0), size_of::<BITMAP>() as i32, Some(&mut bm as *mut BITMAP as *mut c_void)) == 0 {
            let _ = DeleteObject(HGDIOBJ(hbm.0));
            return None;
        }
        let (w, h) = (bm.bmWidth, bm.bmHeight);
        let mut bi = BITMAPINFO::default();
        bi.bmiHeader = BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: 0,
            ..Default::default()
        };
        let mut buf = vec![0u8; (w * h * 4) as usize];
        let hdc = GetDC(None);
        let lines = GetDIBits(hdc, hbm, 0, h as u32, Some(buf.as_mut_ptr() as *mut c_void), &mut bi, DIB_RGB_COLORS);
        ReleaseDC(None, hdc);
        let _ = DeleteObject(HGDIOBJ(hbm.0));
        if lines == 0 {
            return None;
        }
        for p in buf.chunks_exact_mut(4) {
            p.swap(0, 2); // BGRA -> RGBA
        }
        if buf.chunks_exact(4).all(|p| p[3] == 0) {
            for p in buf.chunks_exact_mut(4) {
                p[3] = 255; // Bild ohne Alpha-Kanal
            }
        }
        let mut out = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut out, w as u32, h as u32);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut wr = enc.write_header().ok()?;
            wr.write_image_data(&buf).ok()?;
        }
        Some(out)
    }
}

#[tauri::command(async)]
fn icon(app: AppHandle, key: String, persist: bool) -> Option<String> {
    let sh = app.state::<Arc<Shared>>();
    if let Some(v) = mlock(&sh.icons).get(&key) {
        return Some(v.clone());
    }
    let file = sh.dir.join("icons").join(format!("{:016x}.png", fnv(&key)));
    let cached = if persist { fs::read(&file).ok() } else { None };
    let png = match cached {
        Some(p) => p,
        None => {
            let p = shell_icon_png(&key)?;
            if persist {
                write_atomic(&file, &p);
            }
            p
        }
    };
    let url = format!("data:image/png;base64,{}", b64(&png));
    let mut m = mlock(&sh.icons);
    if m.len() > 400 {
        m.clear();
    }
    m.insert(key, url.clone());
    Some(url)
}

// ---------- Tastenkuerzel, Tray und Einstellungen ----------

// "Ctrl+Alt+Space" -> Shortcut; mindestens eine Zusatztaste ist Pflicht
fn parse_shortcut(s: &str) -> Option<Shortcut> {
    let mut parts = Vec::new();
    let mut has_mod = false;
    for p in s.split('+').map(|p| p.trim().to_lowercase()) {
        let norm = match p.as_str() {
            "ctrl" | "strg" | "control" => {
                has_mod = true;
                "control".to_string()
            }
            "alt" => {
                has_mod = true;
                "alt".to_string()
            }
            "shift" | "umschalt" => {
                has_mod = true;
                "shift".to_string()
            }
            "win" | "super" | "meta" => {
                has_mod = true;
                "super".to_string()
            }
            "space" | "leertaste" => "space".to_string(),
            k if k.len() == 1 && k.chars().all(|c| c.is_ascii_alphanumeric()) => k.to_uppercase(),
            _ => return None,
        };
        parts.push(norm);
    }
    if !has_mod {
        return None;
    }
    parts.join("+").parse::<Shortcut>().ok()
}

fn pretty_shortcut(s: &str) -> String {
    s.split('+')
        .map(|p| match p.trim().to_lowercase().as_str() {
            "ctrl" | "control" => "Strg".to_string(),
            "shift" => "Umschalt".to_string(),
            "space" => "Leertaste".to_string(),
            "alt" => "Alt".to_string(),
            "win" | "super" => "Win".to_string(),
            o => o.to_uppercase(),
        })
        .collect::<Vec<_>>()
        .join("+")
}

fn refresh_tray(app: &AppHandle) {
    let sh = app.state::<Arc<Shared>>();
    let active = mlock(&sh.active_shortcut).clone();
    let label = if active.is_empty() { "kein Tastenkürzel".to_string() } else { pretty_shortcut(&active) };
    if let Some(t) = app.try_state::<TrayItems>() {
        let _ = t.open.set_text(format!("Öffnen ({})", label));
        let _ = t.auto.set_checked(app.autolaunch().is_enabled().unwrap_or(false));
    }
    if let Some(tray) = app.tray_by_id("main") {
        let _ = tray.set_tooltip(Some(format!("QuickLaunch ({})", label)));
    }
}

fn apply_shortcut(app: &AppHandle, want: &str) {
    let gs = app.global_shortcut();
    let _ = gs.unregister_all();
    let mut active = String::new();
    for cand in std::iter::once(want).chain(SHORTCUT_FALLBACKS) {
        if let Some(sc) = parse_shortcut(cand) {
            if gs.register(sc).is_ok() {
                active = cand.to_string();
                break;
            }
        }
    }
    *mlock(&app.state::<Arc<Shared>>().active_shortcut) = active;
    refresh_tray(app);
}

#[derive(Serialize)]
struct SettingsView {
    settings: Settings,
    autostart: bool,
    active: String,
    version: String,
}

#[tauri::command]
fn get_settings(app: AppHandle) -> SettingsView {
    let sh = app.state::<Arc<Shared>>();
    let settings = mlock(&sh.settings).clone();
    let active = mlock(&sh.active_shortcut).clone();
    SettingsView {
        settings,
        autostart: app.autolaunch().is_enabled().unwrap_or(false),
        active,
        version: VERSION.to_string(),
    }
}

#[tauri::command(async)]
fn save_settings(app: AppHandle, settings: Settings, autostart: bool) -> SettingsView {
    let sh = app.state::<Arc<Shared>>().inner().clone();
    let mut settings = settings;
    settings.folders = settings.folders.iter().map(|f| f.trim().to_string()).filter(|f| !f.is_empty()).collect();
    let old = std::mem::replace(&mut *mlock(&sh.settings), settings.clone());
    write_json(&sh.dir.join("settings.json"), &settings);
    if old.shortcut != settings.shortcut || mlock(&sh.active_shortcut).as_str() != settings.shortcut {
        apply_shortcut(&app, &settings.shortcut);
    }
    if old.folders != settings.folders {
        restart_watcher(&sh);
        request_rescan(&sh);
    }
    let m = app.autolaunch();
    if m.is_enabled().unwrap_or(false) != autostart {
        let _ = if autostart { m.enable() } else { m.disable() };
    }
    refresh_tray(&app);
    get_settings(app)
}

#[tauri::command]
fn rescan(app: AppHandle) {
    let sh = app.state::<Arc<Shared>>();
    request_rescan(&sh);
}

// ---------- Automationen (als Datei im App-Ordner) ----------

#[derive(Clone, Serialize, Deserialize)]
struct Auto {
    n: String,
    s: Vec<String>,
}

#[tauri::command]
fn get_autos(app: AppHandle) -> Option<Vec<Auto>> {
    read_json(&app.state::<Arc<Shared>>().dir.join("autos.json"))
}

#[tauri::command]
fn set_autos(app: AppHandle, autos: Vec<Auto>) {
    write_json(&app.state::<Arc<Shared>>().dir.join("autos.json"), &autos);
}

// ---------- Fenster: vorbereiten -> anzeigen -> ausblenden ----------

fn position(w: &WebviewWindow) {
    let monitors = w.available_monitors().unwrap_or_default();
    let cursor = w.cursor_position().ok();
    let mon = cursor
        .and_then(|c| {
            monitors
                .iter()
                .find(|m| {
                    let p = m.position();
                    let s = m.size();
                    c.x >= p.x as f64
                        && c.x < p.x as f64 + s.width as f64
                        && c.y >= p.y as f64
                        && c.y < p.y as f64 + s.height as f64
                })
                .cloned()
        })
        .or_else(|| w.primary_monitor().ok().flatten());
    if let Some(m) = mon {
        let scale = m.scale_factor();
        let p = m.position();
        let s = m.size();
        let x = p.x as f64 + (s.width as f64 - WIN_WIDTH * scale) / 2.0;
        let y = p.y as f64 + s.height as f64 * 0.15;
        let _ = w.set_position(PhysicalPosition::new(x as i32, y as i32));
    }
}

fn show_now(app: &AppHandle) {
    let sh = app.state::<Arc<Shared>>();
    if !sh.pending.swap(false, Ordering::SeqCst) {
        return;
    }
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.set_focus();
        let _ = app.emit("open", ());
    }
}

fn request_hide(app: &AppHandle) {
    let sh = app.state::<Arc<Shared>>();
    let Some(w) = app.get_webview_window("main") else { return };
    if !w.is_visible().unwrap_or(false) || sh.closing.swap(true, Ordering::SeqCst) {
        return;
    }
    let _ = app.emit("close", ());
    let app2 = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        app2.state::<Arc<Shared>>().closing.store(false, Ordering::SeqCst);
        if let Some(w) = app2.get_webview_window("main") {
            if w.is_visible().unwrap_or(false) {
                let _ = w.hide();
            }
        }
    });
}

fn toggle(app: &AppHandle) {
    let sh = app.state::<Arc<Shared>>();
    let Some(w) = app.get_webview_window("main") else { return };
    if w.is_visible().unwrap_or(false) {
        request_hide(app);
        return;
    }
    if sh.pending.swap(true, Ordering::SeqCst) {
        return;
    }
    position(&w);
    let _ = app.emit("prepare", ());
    let app2 = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(400));
        show_now(&app2);
    });
}

#[tauri::command]
fn ready(app: AppHandle) {
    show_now(&app);
}

#[tauri::command]
fn hide_window(app: AppHandle) {
    app.state::<Arc<Shared>>().closing.store(false, Ordering::SeqCst);
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.hide();
    }
}

#[tauri::command]
fn quit(app: AppHandle) {
    app.exit(0);
}

fn main() {
    // Nach einem Update: warten, bis die alte Version beendet ist
    let args: Vec<String> = std::env::args().collect();
    if let Some(i) = args.iter().position(|a| a == "--wait-pid") {
        if let Some(pid) = args.get(i + 1).and_then(|p| p.parse().ok()) {
            wait_for_pid(pid);
        }
    }

    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| toggle(app)))
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(|app, _shortcut, event| {
                    if event.state() == ShortcutState::Pressed {
                        toggle(app);
                    }
                })
                .build(),
        )
        .plugin(tauri_plugin_autostart::init(MacosLauncher::LaunchAgent, None))
        .invoke_handler(tauri::generate_handler![
            search,
            icon,
            check_update,
            install_update,
            version,
            launch,
            launch_admin,
            reveal,
            open_url,
            suggest,
            calc,
            get_settings,
            save_settings,
            rescan,
            get_autos,
            set_autos,
            ready,
            hide_window,
            quit
        ])
        .on_window_event(|window, event| {
            if let WindowEvent::Focused(false) = event {
                request_hide(window.app_handle());
            }
        })
        .setup(|app| {
            let dir = app.path().app_data_dir()?;
            if let Ok(p) = std::env::current_exe() {
                let _ = fs::remove_file(p.with_file_name("quicklaunch.old.exe")); // Rest eines frueheren Updates
            }
            let mut idx = Index::default();
            load_cache(&dir, &mut idx);
            let settings: Settings = read_json(&dir.join("settings.json")).unwrap_or_default();
            let usage: Usage = read_json(&dir.join("usage.json")).unwrap_or_default();
            let sh = Arc::new(Shared {
                dir: dir.clone(),
                index: Mutex::new(idx),
                icons: Mutex::new(HashMap::new()),
                update: Mutex::new(None),
                last_check: Mutex::new(None),
                settings: Mutex::new(settings.clone()),
                usage: Mutex::new(usage),
                active_shortcut: Mutex::new(String::new()),
                rescan: Mutex::new(None),
                watcher: Mutex::new(None),
                pending: AtomicBool::new(false),
                closing: AtomicBool::new(false),
            });
            app.manage(sh.clone());
            spawn_background(sh.clone());
            restart_watcher(&sh);

            let open_i = MenuItem::with_id(app, "open", "Öffnen", true, None::<&str>)?;
            let auto_i = CheckMenuItem::with_id(app, "auto", "Mit Windows starten", true, false, None::<&str>)?;
            let rescan_i = MenuItem::with_id(app, "rescan", "Index neu aufbauen", true, None::<&str>)?;
            let quit_i = MenuItem::with_id(app, "quit", "Beenden", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&open_i, &auto_i, &rescan_i, &quit_i])?;
            app.manage(TrayItems { open: open_i, auto: auto_i });
            TrayIconBuilder::with_id("main")
                .icon(app.default_window_icon().unwrap().clone())
                .tooltip("QuickLaunch")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "open" => toggle(app),
                    "auto" => {
                        let m = app.autolaunch();
                        let _ = if m.is_enabled().unwrap_or(false) { m.disable() } else { m.enable() };
                        refresh_tray(app);
                    }
                    "rescan" => {
                        let sh = app.state::<Arc<Shared>>();
                        request_rescan(&sh);
                    }
                    "quit" => app.exit(0),
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        toggle(tray.app_handle());
                    }
                })
                .build(app)?;

            // Beim allerersten Start: Autostart aktivieren und das Fenster einmal zeigen
            let flag = dir.join("first-run");
            let first = !flag.exists();
            if first {
                write_atomic(&flag, b"1");
                let _ = app.autolaunch().enable();
            }
            apply_shortcut(app.handle(), &settings.shortcut);
            if first {
                let h = app.handle().clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(1500));
                    toggle(&h);
                });
            }
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("QuickLaunch konnte nicht starten");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert!(newer("0.3.0", "0.2.4"));
        assert!(newer("0.10.0", "0.9.9"));
        assert!(newer("1.0", "0.99.99"));
        assert!(!newer("0.2.4", "0.2.4"));
        assert!(!newer("0.2.3", "0.2.4"));
        assert!(!newer("0.2.4", "0.2.4.0"));
    }

    #[test]
    fn scoring() {
        assert_eq!(score("visual studio code", "vis", true), 4.0);
        assert_eq!(score("visual studio code", "studio", true), 3.5);
        assert_eq!(score("notepad", "pad", true), 3.0);
        assert_eq!(score("visual studio code", "vsc", true), 4.2);
        assert_eq!(score("visual studio code", "vsc", false), 3.2);
        assert_eq!(score("google chrome", "gchr", true), 1.0);
        assert_eq!(score("google chrome", "gchr", false), 0.0);
        assert_eq!(score("spotify", "xyz", true), 0.0);
        assert_eq!(score("my-project_plan.docx", "plan", false), 3.5);
    }

    #[test]
    fn calculator() {
        assert_eq!(calc_expr("1+2*3"), Some(7.0));
        assert_eq!(calc_expr("(1+2)*3"), Some(9.0));
        assert_eq!(calc_expr("2^3^2"), Some(512.0));
        assert_eq!(calc_expr("-2^2"), Some(-4.0));
        assert_eq!(calc_expr("1,5 + 2,5"), Some(4.0));
        assert_eq!(calc_expr("200*15%"), Some(30.0));
        assert_eq!(calc_expr("10 ÷ 4"), Some(2.5));
        assert_eq!(calc_expr("0.1+0.2"), Some(0.3));
        assert_eq!(calc_expr("=42"), Some(42.0));
        assert_eq!(calc_expr("rechne 3*3"), Some(9.0));
        assert_eq!(calc_expr("2024"), None);
        assert_eq!(calc_expr("1/0"), None);
        assert_eq!(calc_expr("1+"), None);
        assert_eq!(calc_expr("(1+2"), None);
        assert_eq!(calc_expr("chrome"), None);
    }

    #[test]
    fn shortcuts() {
        for s in ["Alt+Space", "Ctrl+Space", "Ctrl+Alt+Space", "Alt+Shift+Space", "Ctrl+Shift+Space", "Win+Alt+Space", "Ctrl+Alt+Q"] {
            assert!(parse_shortcut(s).is_some(), "{s}");
        }
        assert!(parse_shortcut("Space").is_none());
        assert!(parse_shortcut("Ctrl+Banana").is_none());
        assert_eq!(pretty_shortcut("Ctrl+Alt+Space"), "Strg+Alt+Leertaste");
    }

    #[test]
    fn helpers() {
        assert_eq!(urlencode("a b&ä"), "a%20b%26%C3%A4");
        assert_eq!(hex_decode("00ff10"), Some(vec![0, 255, 16]));
        assert_eq!(hex_decode("0"), None);
        assert_eq!(hex_decode("zz"), None);
        assert!(suggest_url("ddg", "x").starts_with("https://duckduckgo.com/"));
        assert!(suggest_url("unbekannt", "x").contains("google"));
    }

    #[test]
    fn signatures() {
        use ed25519_dalek::ed25519::signature::Signer;
        use ed25519_dalek::SigningKey;
        let key = SigningKey::from_bytes(&[7u8; 32]);
        let pk: String = key.verifying_key().as_bytes().iter().map(|b| format!("{:02x}", b)).collect();
        let data = b"MZ hello";
        let sig: String = key.sign(data).to_bytes().iter().map(|b| format!("{:02x}", b)).collect();
        assert!(verify_sig(&pk, data, &sig));
        assert!(!verify_sig(&pk, b"MZ other", &sig));
        assert!(!verify_sig(&pk, data, "00"));
        assert!(!verify_sig("abc", data, &sig));
    }

    #[test]
    fn skip_rules() {
        let roots = vec![PathBuf::from(r"C:\Users\x\AppData\Roaming\Notes")];
        assert!(!skipped(Path::new(r"C:\Users\x\AppData\Roaming\Notes\a.txt"), &roots));
        assert!(skipped(Path::new(r"C:\Users\x\AppData\Roaming\Notes\.git\x"), &roots));
        assert!(skipped(Path::new(r"C:\Users\x\Documents\node_modules\y"), &[]));
    }
}
