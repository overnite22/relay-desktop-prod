//! Outils réseau (dialogue « nettools ») et Wake-on-LAN : réveil d'une entrée,
//! attente du port avant l'ouverture (dialogue « wake »), réglages de l'entrée.
//! Logique dans `relay_desktop_core::{nettools, wake, tlscert}`.

use crate::{close_dialog, launch, rt, source, with, AppWindow, NetRow, NetTools, PingBar, Sel, State};
use relay_desktop_core::nettools::{self as net, Outcome, PingStats, PortState};
use relay_desktop_core::organize::{set, text};
use relay_desktop_core::wake::{self, Wake};
use relay_desktop_core::{probe, reach, route, tlscert, DataSource, Entry, Kind};
use serde_json::{Map, Value};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

const TOOLS: usize = 5;
const WOL: usize = 5;
const HEADS: [&[&str]; TOOLS] = [
    &["Type", "Adresse", "Nom inverse", ""],
    &["N°", "Adresse", "Résultat", "Temps"],
    &["Étape", "Adresse", "Nom", "Temps"],
    &["Port", "Service", "État", "Temps"],
    &["Champ", "Valeur"],
];
/// Lignes gardées par le ping.
const PING_ROWS: usize = 200;

#[derive(Default)]
struct Table {
    rows: Vec<NetRow>,
    summary: String,
    error: String,
}

/// Session en attente du démarrage de sa machine.
struct Job {
    entry: Entry,
    external: bool,
    replace_tab: Option<u64>,
    record_next: bool,
    stop: Arc<AtomicBool>,
    line: String,
    failed: bool,
}

#[derive(Default)]
struct Net {
    /// Test en cours : ses messages sont ignorés après un nouvel essai.
    run: u64,
    stop: Option<Arc<AtomicBool>>,
    tables: [Table; TOOLS + 1],
    stats: PingStats,
    entry: Option<Entry>,
    jobs: Vec<Job>,
    /// Entrée déjà réveillée : sa prochaine ouverture n'attend plus.
    ready: Option<String>,
}

thread_local! {
    static NET: RefCell<Net> = RefCell::new(Net::default());
}

fn state<R>(f: impl FnOnce(&mut Net) -> R) -> R {
    NET.with(|n| f(&mut n.borrow_mut()))
}

fn row(
    a: impl Into<SharedString>,
    b: impl Into<SharedString>,
    c: impl Into<SharedString>,
    d: impl Into<SharedString>,
    status: i32,
) -> NetRow {
    NetRow {
        a: a.into(),
        b: b.into(),
        c: c.into(),
        d: d.into(),
        status,
    }
}

fn millis(ms: u32) -> String {
    if ms == 0 {
        "< 1 ms".into()
    } else {
        format!("{ms} ms")
    }
}

pub fn install(ui: &AppWindow) {
    let g = ui.global::<NetTools>();
    g.set_ports(net::DEFAULT_PORTS.into());
    let w = ui.as_weak();
    g.on_act(move |id| {
        if let Some(ui) = w.upgrade() {
            act(&ui, &id);
        }
    });
}

fn act(ui: &AppWindow, id: &str) {
    let g = ui.global::<NetTools>();
    match id {
        "open" => open(ui, &g),
        "start" => start(ui, &g),
        "stop" => {
            stop(&g);
            state(|n| {
                // « Test de… » resterait affiché comme en cours.
                for t in n.tables.iter_mut().filter(|t| t.summary.ends_with('…')) {
                    t.summary = "Test arrêté.".into();
                }
            });
            show(&g);
        }
        "tool" => show(&g),
        "copy" => copy(ui, &g),
        "close" => {
            stop(&g);
            close_dialog(ui);
        }
        "wake" => wake_selection(ui),
        "wake-open" => {
            if let Some(e) = with(|s| current(s)) {
                wait_and_open(ui, &e, false);
            }
        }
        "open-now" => {
            let jobs = state(|n| std::mem::take(&mut n.jobs));
            close_dialog(ui);
            for job in jobs {
                job.stop.store(true, Ordering::Relaxed);
                open_job(ui, job);
            }
        }
        "cancel-wait" => {
            for job in state(|n| std::mem::take(&mut n.jobs)) {
                job.stop.store(true, Ordering::Relaxed);
            }
            close_dialog(ui);
        }
        _ => {}
    }
}

fn current(s: &State) -> Option<Entry> {
    match &s.current {
        Some(Sel::Entry(id)) => s.tree.entries.iter().find(|e| &e.id == id).cloned(),
        _ => None,
    }
}

/// Entrées visées par « Réveiller » : la sélection multiple, sinon l'entrée.
fn wakeable(s: &State) -> Vec<Entry> {
    let one = s.current.iter().cloned().collect();
    let selected: &Vec<Sel> = if s.marked.is_empty() { &one } else { &s.marked };
    s.tree
        .entries
        .iter()
        .filter(|e| selected.contains(&Sel::Entry(e.id.clone())) && Wake::from_settings(&e.settings).mac.is_some())
        .cloned()
        .collect()
}

pub fn update_flags(ui: &AppWindow, s: &State) {
    ui.global::<NetTools>().set_can_wake(!wakeable(s).is_empty());
}

fn open(ui: &AppWindow, g: &NetTools) {
    stop(g);
    let entry = with(|s| current(s));
    let target = entry.as_ref().and_then(net::entry_target);
    let wol = entry.as_ref().map(|e| Wake::from_settings(&e.settings)).unwrap_or_default();
    if let Some((host, port)) = target {
        let kind = entry.as_ref().map(|e| e.kind);
        g.set_host(host.into());
        g.set_tls_rdp(kind == Some(Kind::Rdp));
        g.set_tls_port(
            match kind {
                Some(Kind::Rdp | Kind::Web) => port,
                _ => 443,
            }
            .to_string()
            .into(),
        );
    }
    g.set_mac(wol.mac.map(|m| m.to_string()).unwrap_or_default().into());
    g.set_broadcast(wol.broadcast.map(|b| b.to_string()).unwrap_or_default().into());
    g.set_entry_name(entry.as_ref().map(|e| e.name.clone()).unwrap_or_default().into());
    state(|n| {
        n.entry = entry;
        n.tables = Default::default();
        n.stats = PingStats::default();
    });
    show(g);
    ui.set_dialog_error("".into());
    ui.set_dialog("nettools".into());
}

fn stop(g: &NetTools) {
    state(|n| {
        n.run += 1;
        if let Some(s) = n.stop.take() {
            s.store(true, Ordering::Relaxed);
        }
    });
    g.set_running(false);
}

/// Affiche les résultats de l'outil choisi (gardés d'un onglet à l'autre).
fn show(g: &NetTools) {
    let tool = (g.get_tool().max(0) as usize).min(WOL);
    state(|n| {
        let t = &n.tables[tool];
        g.set_summary(t.summary.as_str().into());
        g.set_error(t.error.as_str().into());
        g.set_rows(ModelRc::new(VecModel::from(t.rows.clone())));
        let head = HEADS.get(tool).copied().unwrap_or_default();
        g.set_head(ModelRc::new(VecModel::from(
            head.iter().map(|h| SharedString::from(*h)).collect::<Vec<_>>(),
        )));
        if tool == 1 {
            let top = n.stats.history.iter().flatten().max().copied().unwrap_or(0).max(10);
            let bars: Vec<PingBar> = n
                .stats
                .history
                .iter()
                .map(|v| PingBar {
                    level: v.map_or(0.0, |ms| ms as f32 / top as f32),
                    lost: v.is_none(),
                    label: v.map_or("perdu".into(), millis).into(),
                })
                .collect();
            g.set_scale(format!("{top} ms").into());
            g.set_bars(ModelRc::new(VecModel::from(bars)));
        }
    });
}

fn copy(ui: &AppWindow, g: &NetTools) {
    let tool = g.get_tool().max(0) as usize;
    let text = state(|n| {
        let Some(t) = n.tables.get(tool) else { return String::new() };
        let mut out = format!("{} — {}\r\n", g.get_host(), t.summary);
        for r in &t.rows {
            let line = [&r.a, &r.b, &r.c, &r.d].map(|c| c.as_str()).join("\t");
            out.push_str(line.trim_end());
            out.push_str("\r\n");
        }
        out
    });
    let ok = arboard::Clipboard::new().and_then(|mut c| c.set_text(text)).is_ok();
    ui.set_status(if ok { "Résultats copiés" } else { "Presse-papiers indisponible" }.into());
}

/// Envoi des résultats d'un test vers le fil de l'interface.
#[derive(Clone)]
struct Out {
    ui: slint::Weak<AppWindow>,
    run: u64,
    tool: usize,
}

impl Out {
    fn post(&self, f: impl FnOnce(&mut Net, usize) + Send + 'static) {
        let me = self.clone();
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = me.ui.upgrade() else { return };
            let g = ui.global::<NetTools>();
            if state(|n| n.run) != me.run {
                return;
            }
            // Dialogue remplacé par un autre : le test n'a plus de lecteur.
            if ui.get_dialog() != "nettools" {
                return stop(&g);
            }
            state(|n| f(n, me.tool));
            if g.get_tool() as usize == me.tool {
                show(&g);
            }
        });
    }
    fn row(&self, r: NetRow) {
        self.post(move |n, t| n.tables[t].rows.push(r));
    }
    fn summary(&self, s: String) {
        self.post(move |n, t| n.tables[t].summary = s);
    }
    fn end(&self, r: Result<String, String>) {
        let ui = self.ui.clone();
        let run = self.run;
        self.post(move |n, t| match r {
            Ok(s) if s.is_empty() => {}
            Ok(s) => n.tables[t].summary = s,
            Err(e) => {
                n.tables[t].summary.clear();
                n.tables[t].error = e;
            }
        });
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = ui.upgrade().filter(|_| state(|n| n.run) == run) {
                ui.global::<NetTools>().set_running(false);
            }
        });
    }
}

fn start(ui: &AppWindow, g: &NetTools) {
    stop(g);
    let tool = (g.get_tool().max(0) as usize).min(WOL);
    let flag = Arc::new(AtomicBool::new(false));
    let run = state(|n| {
        n.tables[tool] = Table::default();
        if tool == 1 {
            n.stats = PingStats::default();
        }
        n.stop = Some(flag.clone());
        n.run
    });
    let fail = |e: String| {
        state(|n| n.tables[tool].error = e);
        show(g);
    };
    let host = g.get_host().to_string();
    if tool == WOL {
        let Some(mac) = wake::parse_mac(&g.get_mac()) else {
            return fail("Adresse MAC invalide (AA:BB:CC:DD:EE:FF attendu).".into());
        };
        let typed = g.get_broadcast();
        let broadcast = wake::parse_broadcast(&typed);
        if broadcast.is_none() && !typed.trim().is_empty() {
            return fail("Adresse de diffusion invalide (IPv4 attendue).".into());
        }
        let out = Out {
            ui: ui.as_weak(),
            run,
            tool,
        };
        g.set_running(true);
        show(g);
        std::thread::spawn(move || {
            out.end(wake::wake(mac, broadcast, host.trim()).map(|n| format!("Paquet de réveil envoyé à {mac} ({n} envoi(s)).")));
        });
        return;
    }
    let host = match net::clean_host(&host) {
        Ok(h) => h,
        Err(e) => return fail(e),
    };
    let ports = match tool {
        3 => match net::parse_ports(&g.get_ports()) {
            Ok(p) => p,
            Err(e) => return fail(e),
        },
        4 => match g.get_tls_port().trim().parse::<u16>() {
            Ok(p) if p > 0 => vec![p],
            _ => return fail("Port invalide (1 à 65535).".into()),
        },
        _ => Vec::new(),
    };
    let rdp = g.get_tls_rdp();
    state(|n| n.tables[tool].summary = format!("Résolution de {host}…"));
    g.set_running(true);
    show(g);
    let out = Out {
        ui: ui.as_weak(),
        run,
        tool,
    };
    std::thread::spawn(move || {
        let r = net::resolve(&host).and_then(|addrs| {
            let ip = net::preferred(&addrs).ok_or("aucune adresse")?;
            match tool {
                0 => dns(&out, &addrs, &flag),
                1 => ping(&out, ip, &flag),
                2 => trace(&out, ip, &flag),
                3 => scan(&out, ip, &ports, &flag),
                _ => certificate(&out, &host, ip, ports[0], rdp),
            }
        });
        out.end(r);
    });
}

fn dns(out: &Out, addrs: &[std::net::IpAddr], stop: &AtomicBool) -> Result<String, String> {
    for ip in addrs {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let kind = if ip.is_ipv4() { "A" } else { "AAAA" };
        let name = net::reverse(*ip);
        let status = if name.is_some() { 0 } else { 3 };
        out.row(row(
            kind,
            ip.to_string(),
            name.unwrap_or_else(|| "aucun nom inverse".into()),
            "",
            status,
        ));
    }
    Ok(format!("{} adresse(s) trouvée(s) par ce poste.", addrs.len()))
}

fn ping(out: &Out, ip: std::net::IpAddr, stop: &AtomicBool) -> Result<String, String> {
    let pinger = net::system_pinger(ip)?;
    out.summary(format!("Ping de {ip}…"));
    net::ping(&*pinger, ip, Duration::from_secs(1), stop, |e| {
        out.post(move |n, t| {
            let ok = e.outcome == Outcome::Reply;
            n.stats.push(ok.then_some(e.millis));
            let (result, status) = match e.outcome {
                Outcome::Reply => ("réponse".to_string(), 1),
                Outcome::Timeout => ("délai dépassé".into(), 2),
                Outcome::Hop => ("durée de vie (TTL) épuisée en route".into(), 2),
                Outcome::Failed(why) => (why, 2),
            };
            let table = &mut n.tables[t];
            table.summary = n.stats.summary();
            // La plus récente en tête : pas besoin de faire défiler.
            table.rows.insert(
                0,
                row(
                    n.stats.sent.to_string(),
                    e.from.unwrap_or(ip).to_string(),
                    result,
                    if ok { millis(e.millis) } else { String::new() },
                    status,
                ),
            );
            table.rows.truncate(PING_ROWS);
        })
    });
    Ok(String::new())
}

fn trace(out: &Out, ip: std::net::IpAddr, stop: &Arc<AtomicBool>) -> Result<String, String> {
    let pinger = net::system_pinger(ip)?;
    out.summary(format!("Chemin vers {ip} ({} étapes au plus)…", net::MAX_HOPS));
    let mut steps = 0;
    let reached = net::trace(&*pinger, ip, stop, |h| {
        steps = h.ttl;
        let times: Vec<String> = h.times.iter().map(|t| t.map_or("*".into(), |ms| ms.to_string())).collect();
        let silent = h.address.is_none();
        let note = if silent && h.note.is_empty() {
            "pas de réponse".to_string()
        } else {
            h.note.clone()
        };
        out.row(row(
            h.ttl.to_string(),
            h.address.map(|a| a.to_string()).unwrap_or_else(|| "*".into()),
            note,
            if silent {
                String::new()
            } else {
                format!("{} ms", times.join(" / "))
            },
            if h.note.is_empty() { 0 } else { 2 },
        ));
        // Le nom inverse peut prendre plusieurs secondes : cherché à part.
        if let Some(a) = h.address.filter(|_| h.note.is_empty()) {
            let (out, index) = (out.clone(), h.ttl as usize - 1);
            std::thread::spawn(move || {
                if let Some(name) = net::reverse(a) {
                    out.post(move |n, t| {
                        if let Some(r) = n.tables[t].rows.get_mut(index) {
                            r.c = name.into();
                        }
                    });
                }
            });
        }
    });
    if stop.load(Ordering::Relaxed) {
        return Ok(String::new());
    }
    Ok(if reached {
        format!("Destination {ip} atteinte en {steps} étape(s).")
    } else {
        format!("Destination {ip} non atteinte (dernière étape : {steps}).")
    })
}

fn scan(out: &Out, ip: std::net::IpAddr, ports: &[u16], stop: &AtomicBool) -> Result<String, String> {
    out.summary(format!("Test de {} port(s) sur {ip}…", ports.len()));
    let order: Vec<u16> = ports.to_vec();
    let mut open = 0;
    // Windows retries a refused port for 2 s before reporting it closed.
    net::scan_ports(ip, ports, Duration::from_secs(3), stop, |r| {
        let (label, status) = match r.state {
            PortState::Open => ("ouvert", 1),
            PortState::Closed => ("fermé (connexion refusée)", 2),
            PortState::Silent => ("pas de réponse (filtré ou hôte absent)", 3),
        };
        open += (r.state == PortState::Open) as usize;
        let line = row(
            r.port.to_string(),
            net::service(r.port),
            label,
            if status == 3 { String::new() } else { millis(r.millis) },
            status,
        );
        let order = order.clone();
        out.post(move |n, t| {
            // Ordre de la liste saisie, quel que soit l'ordre des réponses.
            let rank = |a: &str| order.iter().position(|p| p.to_string() == a);
            let rows = &mut n.tables[t].rows;
            rows.push(line);
            rows.sort_by_key(|r| rank(&r.a));
        });
    });
    if stop.load(Ordering::Relaxed) {
        return Ok("Test arrêté.".into());
    }
    Ok(format!("{open} port(s) ouvert(s) sur {} testé(s) ({ip}).", ports.len()))
}

fn certificate(out: &Out, host: &str, ip: std::net::IpAddr, port: u16, rdp: bool) -> Result<String, String> {
    let p = tlscert::fetch(host, ip, port, rdp, Duration::from_secs(8))?;
    let c = p.certificate;
    let (validity, status) = c.validity(time::OffsetDateTime::now_utc());
    let date = |d: time::OffsetDateTime| {
        format!(
            "{:02}/{:02}/{} {:02}:{:02} UTC",
            d.day(),
            u8::from(d.month()),
            d.year(),
            d.hour(),
            d.minute()
        )
    };
    for (label, value, status) in [
        ("Sujet", c.subject, 0),
        ("Émetteur", c.issuer, 0),
        ("Validité", validity.clone(), status),
        ("Début", date(c.not_before), 0),
        ("Fin", date(c.not_after), 0),
        (
            "Noms couverts",
            if c.names.is_empty() { "aucun".into() } else { c.names.join(", ") },
            0,
        ),
        ("SHA-256", c.sha256, 0),
        ("SHA-1", c.sha1, 0),
        ("Numéro de série", c.serial, 0),
        ("Chaîne", format!("{} certificat(s) envoyé(s)", p.chain), 0),
        ("Protocole", p.protocol, 0),
    ] {
        out.row(row(label, value, "", "", status));
    }
    let signed = if c.self_signed { ", auto-signé" } else { "" };
    Ok(format!(
        "Certificat {validity}{signed}. La confiance accordée par ce poste n'est pas vérifiée."
    ))
}

// ---------- Wake-on-LAN ----------

fn wake_selection(ui: &AppWindow) {
    let list = with(|s| wakeable(s));
    if list.is_empty() {
        ui.set_status("Réveil : indiquez l'adresse MAC dans l'entrée (section « Réseau »).".into());
        return;
    }
    let Some(src) = source() else { return };
    ui.set_status("Envoi du paquet de réveil…".into());
    let weak = ui.as_weak();
    std::thread::spawn(move || {
        let results: Vec<(String, Result<(), String>)> = list.iter().map(|e| (e.name.clone(), send(&*src, e))).collect();
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else { return };
            let failed = results.iter().find_map(|(n, r)| r.as_ref().err().map(|e| format!("{n} : {e}")));
            ui.set_status(
                failed
                    .unwrap_or_else(|| match results.as_slice() {
                        [(name, _)] => format!("Paquet de réveil envoyé à {name}"),
                        l => format!("Paquet de réveil envoyé à {} machines", l.len()),
                    })
                    .into(),
            );
        });
    });
}

fn send(src: &dyn DataSource, e: &Entry) -> Result<(), String> {
    let host = net::entry_target(e).map(|t| t.0).unwrap_or_default();
    reach::wake(src, e, &host)
}

/// Avant l'ouverture : vrai si la session attend le réveil de sa machine
/// (elle s'ouvrira d'elle-même).
pub fn wake_first(ui: &AppWindow, e: &Entry, external: bool) -> bool {
    if state(|n| n.ready.take()).as_deref() == Some(&e.id) {
        return false;
    }
    let w = Wake::from_settings(&e.settings);
    w.before_open && w.mac.is_some() && wait_and_open(ui, e, external)
}

fn wait_and_open(ui: &AppWindow, e: &Entry, external: bool) -> bool {
    let Some((host, port)) = net::entry_target(e).filter(|_| e.kind != Kind::Pve) else {
        return false;
    };
    let Some(src) = source() else { return false };
    if state(|n| n.jobs.iter().any(|j| j.entry.id == e.id && !j.failed)) {
        show_waiting(ui, true);
        return true;
    }
    let flag = Arc::new(AtomicBool::new(false));
    // Onglet à remplacer et enregistrement demandés : rendus à l'ouverture.
    let (replace_tab, record_next) = with(|s| (s.replace_tab.take(), std::mem::take(&mut s.record_next)));
    state(|n| {
        n.jobs.retain(|j| j.entry.id != e.id);
        n.jobs.push(Job {
            entry: e.clone(),
            external,
            replace_tab,
            record_next,
            stop: flag.clone(),
            line: format!("{} : vérification du port {port}…", e.name),
            failed: false,
        });
    });
    ui.set_status(format!("Vérification de {}…", e.name).into());
    let (weak, entry) = (ui.as_weak(), e.clone());
    std::thread::spawn(move || {
        let ready = || match src.router(&entry) {
            // Le serveur ne teste que les ports de session : page ouverte puis refermée.
            Some(r) if entry.kind == Kind::Web => rt().block_on(r.connect(&host, port)).is_ok(),
            None if entry.kind == Kind::Web => probe::tcp(&host, port, Duration::from_secs(2)).ok,
            _ => reach::check(&*src, &entry, Duration::from_secs(2)).ok,
        };
        let r = if ready() {
            Ok(())
        } else {
            wake::wait_port(
                &host,
                port,
                wake::BOOT_LIMIT,
                &flag,
                ready,
                || reach::wake(&*src, &entry, &host),
                |t| {
                    let (weak, id) = (weak.clone(), entry.id.clone());
                    let line = format!("{} : réveil envoyé, attente du port {port} ({} s)", entry.name, t.as_secs());
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak.upgrade() {
                            progress(&ui, &id, line);
                        }
                    });
                },
            )
            .map(|_| ())
        };
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                finish(&ui, &entry.id, &flag, r);
            }
        });
    });
    true
}

fn progress(ui: &AppWindow, id: &str, line: String) {
    let found = state(|n| n.jobs.iter_mut().find(|j| j.entry.id == id).map(|j| j.line = line.clone()));
    if found.is_some() {
        ui.set_status(line.into());
        show_waiting(ui, ui.get_dialog().is_empty());
    }
}

/// Met à jour le dialogue d'attente, et l'affiche si `open`.
fn show_waiting(ui: &AppWindow, open: bool) {
    let lines: Vec<SharedString> = state(|n| n.jobs.iter().map(|j| j.line.as_str().into()).collect());
    ui.global::<NetTools>().set_waiting(ModelRc::new(VecModel::from(lines)));
    if open {
        ui.set_dialog_error("".into());
        ui.set_dialog("wake".into());
    }
}

fn finish(ui: &AppWindow, id: &str, flag: &Arc<AtomicBool>, r: Result<(), String>) {
    // Attente annulée, ou relancée depuis : ce fil n'a plus la main.
    let Some(at) = state(|n| n.jobs.iter().position(|j| j.entry.id == id && Arc::ptr_eq(&j.stop, flag))) else {
        return;
    };
    let waiting = ui.get_dialog() == "wake";
    if let Err(e) = r {
        let line = state(|n| {
            let job = &mut n.jobs[at];
            job.failed = true;
            job.line = format!("{} : {e}", job.entry.name);
            job.line.clone()
        });
        if !waiting {
            state(|n| n.jobs.remove(at));
        }
        ui.set_status(line.into());
        return show_waiting(ui, false);
    }
    let job = state(|n| n.jobs.remove(at));
    show_waiting(ui, false);
    if waiting && state(|n| n.jobs.is_empty()) {
        close_dialog(ui);
    }
    open_job(ui, job);
}

fn open_job(ui: &AppWindow, job: Job) {
    if source().is_none() || !with(|s| s.tree.entries.iter().any(|e| e.id == job.entry.id)) {
        ui.set_status(format!("{} : entrée absente de la source ouverte", job.entry.name).into());
        return;
    }
    with(|s| {
        s.replace_tab = job.replace_tab;
        s.record_next = job.record_next;
    });
    state(|n| n.ready = Some(job.entry.id.clone()));
    launch(ui, &job.entry.id, job.external);
}

/// Section « Réseau » de l'éditeur d'entrée.
pub fn load_entry(ui: &AppWindow, settings: &Map<String, Value>) {
    let g = ui.global::<NetTools>();
    g.set_e_mac(text(settings, "mac").into());
    g.set_e_broadcast(text(settings, "wolBroadcast").into());
    g.set_e_before_open(Wake::from_settings(settings).before_open);
    g.set_e_route(route::Mode::from_key(text(settings, route::SETTING)).map_or(0, |m| crate::connopts::route_index(m) + 1));
}

/// Valeurs brutes : vérifiées avec le reste de l'entrée (`organize::normalize`).
pub fn store_entry(ui: &AppWindow, settings: &mut Map<String, Value>) {
    let g = ui.global::<NetTools>();
    let mac = g.get_e_mac().trim().to_string();
    set(settings, "wakeBeforeOpen", Value::Bool(g.get_e_before_open() && !mac.is_empty()));
    set(settings, "mac", mac.into());
    set(settings, "wolBroadcast", g.get_e_broadcast().trim().into());
    let mode = crate::connopts::ROUTES.get((g.get_e_route() - 1).max(-1) as usize);
    set(settings, route::SETTING, mode.map_or("", |m| m.key()).into());
}
