//! Project Signal desktop: the main window shows the live Project Signal web
//! app (the `shell-main` webview), and WhatsApp is a child webview laid over
//! the page's content area only while Project Signal's `/whatsapp` page is
//! open. The page reports that area's rectangle (CSS pixels, relative to the
//! window) and Rust places the WhatsApp view on it; leaving the page hides the
//! view, which stays signed in and keeps delivering notifications.
//!
//! Only Project Signal's own origins may call these commands (capability
//! `projectsignal-remote` plus the origin check below).

use crate::accounts::{self, Account};
use std::sync::Mutex;
use tauri::{AppHandle, Manager, Webview};

/// What the main window loads. `PROJECT_SIGNAL_URL` overrides it (testing).
pub const DEFAULT_URL: &str = "https://app.projectsignal.live/";
/// Hosts allowed to drive the WhatsApp pane (production and the demo server).
const HOSTS: [&str; 2] = ["app.projectsignal.live", "ps.vps.projectsignal.tech"];
/// The page event the frontend listens to.
const EVENT: &str = "projectsignal-desktop";

pub fn url() -> tauri::Url {
    std::env::var("PROJECT_SIGNAL_URL")
        .ok()
        .and_then(|u| u.parse().ok())
        .filter(is_ours)
        .unwrap_or_else(|| DEFAULT_URL.parse().expect("valid default URL"))
}

/// Project Signal's own pages: https on one of its hosts.
pub fn is_ours(u: &tauri::Url) -> bool {
    u.scheme() == "https" && u.host_str().is_some_and(|h| HOSTS.contains(&h))
}

/// Set before the page's own scripts: the frontend's desktop detection.
pub fn init_script() -> String {
    format!(
        "window.__PROJECT_SIGNAL_DESKTOP__={{version:{:?}}};",
        env!("CARGO_PKG_VERSION")
    )
}

#[derive(Default)]
pub struct Pane(Mutex<PaneState>);

#[derive(Default, Clone, Copy)]
struct PaneState {
    shown: bool,
    /// x, y, width, height in physical pixels of the window's client area: the
    /// page sends its CSS rectangle times `devicePixelRatio`, which already
    /// includes both the screen's scale and the page's zoom.
    rect: Option<(f64, f64, f64, f64)>,
}

fn pane(app: &AppHandle) -> PaneState {
    *crate::lock::guard(&app.state::<Pane>().0)
}

fn update(app: &AppHandle, f: impl FnOnce(&mut PaneState)) {
    f(&mut crate::lock::guard(&app.state::<Pane>().0));
}

/// Whether the WhatsApp view may be on screen (Project Signal's page is open).
pub fn shown(app: &AppHandle) -> bool {
    pane(app).shown
}

/// The WhatsApp view's bounds in physical pixels, as the page reported them.
pub fn bounds(app: &AppHandle) -> Option<(i32, i32, u32, u32)> {
    let (x, y, w, h) = pane(app).rect?;
    Some((
        x.round() as i32,
        y.round() as i32,
        (w.round() as u32).max(1),
        (h.round() as u32).max(1),
    ))
}

fn caller_ok(v: &Webview) -> Result<(), String> {
    if v.label().starts_with("shell-") && v.url().is_ok_and(|u| is_ours(&u)) {
        Ok(())
    } else {
        Err("forbidden".into())
    }
}

fn valid(x: f64, y: f64, width: f64, height: f64) -> Result<(f64, f64, f64, f64), String> {
    let ok = [x, y, width, height].iter().all(|n| n.is_finite())
        && x >= 0.
        && y >= 0.
        && width > 0.
        && height > 0.;
    ok.then_some((x, y, width, height))
        .ok_or_else(|| "invalid rectangle".into())
}

/// The account the pane shows: the chosen startup account, else the first.
fn account(app: &AppHandle) -> Option<Account> {
    let f = accounts::load(app);
    accounts::startup_account(&f)
        .or_else(|| f.accounts.iter().min_by_key(|a| a.order))
        .cloned()
}

/// Show WhatsApp over the given area, building its view the first time.
#[tauri::command]
pub async fn ps_whatsapp_show(
    webview: Webview,
    app: AppHandle,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
) -> Result<(), String> {
    caller_ok(&webview)?;
    let rect = valid(x, y, width, height)?;
    update(&app, |p| {
        p.shown = true;
        p.rect = Some(rect);
    });
    let Some(account) = account(&app) else {
        return Err("no WhatsApp account".into());
    };
    let label = accounts::window_label(&account.id);
    if app.get_webview(&label).is_some() {
        crate::sessions::activate(&app, &label);
    } else {
        crate::window::open_account_window(&app, &account, false).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// The page's WhatsApp area moved or changed size.
#[tauri::command]
pub fn ps_whatsapp_bounds(
    webview: Webview,
    app: AppHandle,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
) -> Result<(), String> {
    caller_ok(&webview)?;
    let rect = valid(x, y, width, height)?;
    update(&app, |p| p.rect = Some(rect));
    crate::sessions::schedule_layout(&app, "main");
    Ok(())
}

/// The page left: hide WhatsApp (it stays signed in).
#[tauri::command]
pub fn ps_whatsapp_hide(webview: Webview, app: AppHandle) -> Result<(), String> {
    caller_ok(&webview)?;
    update(&app, |p| p.shown = false);
    crate::sessions::schedule_layout(&app, "main");
    Ok(())
}

#[derive(serde::Serialize)]
pub struct PaneStatus {
    unread: u32,
    shown: bool,
}

/// For the sidebar badge on page load; later changes arrive as events.
#[tauri::command]
pub fn ps_whatsapp_state(webview: Webview, app: AppHandle) -> Result<PaneStatus, String> {
    caller_ok(&webview)?;
    let unread = {
        let map = app.state::<accounts::UnreadMap>();
        let map = crate::lock::guard(&map);
        accounts::aggregate_unread(&map)
    };
    Ok(PaneStatus {
        unread,
        shown: shown(&app),
    })
}

fn emit(app: &AppHandle, detail: serde_json::Value) {
    let Some(shell) = app.get_webview("shell-main") else {
        return;
    };
    if !shell.url().is_ok_and(|u| is_ours(&u)) {
        return;
    }
    let _ = shell.eval(format!(
        "window.dispatchEvent(new CustomEvent({EVENT:?},{{detail:{detail}}}))"
    ));
}

/// The unread total changed: the sidebar's WhatsApp badge.
pub fn push_unread(app: &AppHandle, total: u32) {
    emit(app, serde_json::json!({ "type": "unread", "count": total }));
}

/// WhatsApp was brought forward from outside the page (a notification, the
/// tray): ask Project Signal to open its WhatsApp page, which then reports
/// the area to show it in.
pub fn request_open(app: &AppHandle) {
    if !shown(app) {
        update(app, |p| p.shown = true);
        emit(app, serde_json::json!({ "type": "open-whatsapp" }));
    }
}
