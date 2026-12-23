use crate::{webviews, AppState};
use curator_config::{Density, TabView};
use serde::{Deserialize, Serialize};
use std::sync::atomic::Ordering;
use tauri::{AppHandle, Manager, State, Webview, Window};

/// curator's starter config. Tracked, and `include_str!`'d so a missing/renamed template is a
/// build error rather than a runtime surprise.
const DEFAULT_CONFIG: &str = include_str!("../../src/default-config.toml");

/// A tab plus its runtime state: whether its content webview is warm, and whether it's the
/// active (visible) tab.
#[derive(Serialize)]
pub struct TabItem {
    #[serde(flatten)]
    view: TabView,
    loaded: bool,
    active: bool,
    /// Popped out into its own detached window (`pop_out_tab`). The chrome renders a ⤢ mark and
    /// maps a click on the row to "raise the popped-out window" (`raise_popped_window`) rather than
    /// selecting it. Invisible to the component until `chrome.js`'s DTO mapping forwards it.
    detached: bool,
}

/// The window id of the window owning the invoking webview. A command is invoked from a
/// window's chrome sidebar, whose parent window's label *is* the window id.
fn calling_window_id(webview: &Webview) -> String {
    webview.window().label().to_string()
}

/// True when the caller is a window's main webview — the chrome sidebar, but equally the shell-core
/// home surface and `detach.html`, each of which is its window's main webview too. It rejects only
/// content child webviews (`{window_id}:tab-<hash>`, never equal to the bare window label — the
/// same check `layout_webviews` relies on), which remote-origin dispatch already blocks: see
/// [`require_chrome`].
fn is_chrome_caller(webview: &Webview) -> bool {
    label_is_chrome(webview.label(), webview.window().label())
}

/// Pure predicate behind [`is_chrome_caller`]: the chrome sidebar is a window's main webview, so
/// its label equals the window label (== window id); content webviews are `{window_id}:tab-<hash>`
/// (`url_label` always prefixes `tab-`), so they never equal the bare window label.
fn label_is_chrome(label: &str, window_label: &str) -> bool {
    label == window_label
}

/// Reject a command call that didn't originate from the trusted chrome sidebar.
///
/// Defense-in-depth, NOT the primary defence against untrusted content webviews. Those load remote
/// (`External`) URLs, so Tauri's origin dispatch already rejects their invokes before any command
/// body runs — curator's `capabilities/default.json` grants no app-command permissions, so a
/// remote-origin invoke is denied by origin regardless of label (verified vs pinned tauri; see
/// shell-core's command-isolation security doc for the single-sourced model). The label check passes
/// every main-webview surface (chrome, home, detach) and rejects only child content webviews — the
/// callers origin dispatch already rejects while they are on a remote origin. A content webview
/// that reaches the app's own origin is local to origin dispatch; this check is what rejects it.
fn require_chrome(webview: &Webview) -> Result<(), String> {
    if is_chrome_caller(webview) {
        Ok(())
    } else {
        Err("forbidden: not a chrome caller".into())
    }
}

/// Resolve the invoking webview's window handle plus a closure-friendly window id.
fn calling_window(webview: &Webview) -> Result<(Window, String), String> {
    let wid = calling_window_id(webview);
    let window = webview
        .app_handle()
        .get_window(&wid)
        .ok_or("no such window")?;
    Ok((window, wid))
}

/// The invoking window's identity for the chrome banner: its title and optional accent colour,
/// plus the default sidebar width so the chrome's double-press reset doesn't hardcode `CHROME_W`.
#[derive(Serialize)]
pub struct WindowIdentity {
    title: String,
    colour: Option<String>,
    default_width: f64,
    /// Whole-app chrome density ("comfortable" | "compact"), from the global config. The chrome
    /// sets it as `data-density` on the root so its CSS variables switch sizing.
    density: Density,
    /// Whole-app `sidebar_drag`, from the global config → the chrome's `windowDrag` flag (makes the
    /// non-interactive sidebar chrome a window-move drag region). Default true.
    sidebar_drag: bool,
    /// Whole-app `auto_update`, from the global config. The chrome gates its launch-time update
    /// check on this (the manual Check-for-Updates menu path ignores it). Default true.
    auto_update: bool,
}

/// Return the calling window's title + accent colour so the chrome can paint a per-window
/// identity banner. Colour is `None` when the window config omits it (chrome stays neutral).
/// Carries the global density too — the default width follows it (compact is narrower).
#[tauri::command]
pub fn window_identity(webview: Webview, state: State<AppState>) -> WindowIdentity {
    let wid = calling_window_id(&webview);
    let density = *state.density.lock().unwrap();
    let sidebar_drag = state.sidebar_drag.load(Ordering::Relaxed);
    let auto_update = state.auto_update.load(Ordering::Relaxed);
    let default_width = match density {
        Density::Compact => webviews::COMPACT_CHROME_W,
        Density::Comfortable => webviews::CHROME_W,
    };
    if !is_chrome_caller(&webview) {
        return WindowIdentity {
            title: String::new(),
            colour: None,
            default_width,
            density,
            sidebar_drag,
            auto_update,
        };
    }
    let windows = state.windows.lock().unwrap();
    match windows.get(&wid) {
        Some(rt) => WindowIdentity {
            title: rt.cfg.title.clone(),
            colour: rt.cfg.colour.clone(),
            default_width,
            density,
            sidebar_drag,
            auto_update,
        },
        None => WindowIdentity {
            title: String::new(),
            colour: None,
            default_width,
            density,
            sidebar_drag,
            auto_update,
        },
    }
}

#[tauri::command]
pub fn get_tabs(webview: Webview, state: State<AppState>) -> Vec<TabItem> {
    if !is_chrome_caller(&webview) {
        return Vec::new();
    }
    let wid = calling_window_id(&webview);
    let windows = state.windows.lock().unwrap();
    let Some(rt) = windows.get(&wid) else {
        return Vec::new();
    };
    let active = rt.tabs.active().map(str::to_string);
    rt.views()
        .into_iter()
        .map(|view| {
            let loaded = rt.tabs.is_created(&view.label);
            let active = active.as_deref() == Some(view.label.as_str());
            let detached = rt.tabs.is_detached(&view.label);
            TabItem {
                view,
                loaded,
                active,
                detached,
            }
        })
        .collect()
}

#[tauri::command]
pub fn select_tab(label: String, webview: Webview, state: State<AppState>) -> Result<(), String> {
    require_chrome(&webview)?;
    let (window, wid) = calling_window(&webview)?;
    let mut windows = state.windows.lock().unwrap();
    let rt = windows.get_mut(&wid).ok_or("no such window")?;
    let views = rt.views();
    let target = views
        .iter()
        .find(|v| v.label == label)
        .ok_or("unknown tab")?
        .clone();

    if !rt.tabs.is_created(&label) {
        // Pass the current hole rect (read under this held lock); create_content_webview must
        // not re-lock `windows` itself — that would self-deadlock the non-reentrant mutex.
        let hole = rt.hole;
        webviews::create_content_webview(&window, &target, hole, rt.cfg.colour.as_deref())
            .map_err(|e| e.to_string())?;
        rt.tabs.mark_created(&label);
    }
    rt.tabs.set_active(&label);

    // Raise the selected tab; load_on_open tabs stay live behind it, others are hidden.
    let res = webviews::apply_active(&window, Some(&label), &views).map_err(|e| e.to_string());

    // Looking at the tab is what clears its notification-derived dot, and nothing else does —
    // `mark_read` re-locks `windows`, so drop the guard first (the mutex is not reentrant).
    drop(windows);
    crate::awareness::mark_read(window.app_handle(), &wid, &label);
    res
}

/// A content-hole rect reported by the chrome (logical px, top-left), deserialized from the
/// `set_hole_rect` command's `{ rect: {x, y, width, height} }` argument.
#[derive(Deserialize)]
pub struct RectArg {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// Position the calling window's content webviews from the chrome's reported `#content-hole` rect.
/// The chrome (chrome-core) owns the sidebar width and its clamp; the flex hole follows from CSS
/// and the chrome reports the measured rect here on mount, on a resize-drag, and on window resize
/// (via a ResizeObserver). Rust stores it on the runtime — so lazily-created tabs land in the
/// current hole — and repositions the existing content webviews. This is warden's `set_hole_rect`
/// model: there is no Rust-side sidebar-width computation or clamp to keep in sync with the JS.
#[tauri::command]
pub fn set_hole_rect(
    rect: RectArg,
    webview: Webview,
    state: State<AppState>,
) -> Result<(), String> {
    require_chrome(&webview)?;
    if ![rect.x, rect.y, rect.width, rect.height]
        .iter()
        .all(|v| v.is_finite())
    {
        return Err("non-finite hole rect".into());
    }
    let (window, wid) = calling_window(&webview)?;
    let hole = webviews::HoleRect {
        x: rect.x,
        y: rect.y,
        width: rect.width,
        height: rect.height,
    };
    // A detached (popped-out) window reports its own hole via this same command (shell-core's
    // `detach.html`, whose primary webview label == the detached window label, so `require_chrome`
    // passes). It's NOT in `AppState.windows`, so its recreated content webview is just positioned
    // under the banner.
    if shell_core::detach::is_detached_label(&wid) {
        webviews::layout_webviews(&window, hole);
        return Ok(());
    }
    // Store under the lock, then reposition after releasing it (webview ops marshal to the main
    // thread; `set_hole_rect` is a sync command so they run inline, but keeping them off the lock
    // matches the window-mutex discipline in the rest of this file).
    {
        let mut windows = state.windows.lock().unwrap();
        windows.get_mut(&wid).ok_or("no such window")?.hole = hole;
    }
    webviews::layout_webviews(&window, hole);
    Ok(())
}

/// The header's downloads button: opens the calling window's downloads popup under the button's
/// `rect`, or closes it.
#[tauri::command]
pub fn downloads_toggle(rect: RectArg, webview: Webview) -> Result<(), String> {
    require_chrome(&webview)?;
    let anchor = webviews::HoleRect {
        x: rect.x,
        y: rect.y,
        width: rect.width,
        height: rect.height,
    };
    shell_core::downloads::popup::toggle(&webview.window(), anchor);
    Ok(())
}

/// What the downloads button shows, for the chrome's first paint (later states arrive as
/// `downloads-state` events).
#[tauri::command]
pub fn downloads_state(webview: Webview) -> Result<shell_core::downloads::DownloadsState, String> {
    require_chrome(&webview)?;
    Ok(shell_core::downloads::state())
}

/// Reload every already-created content webview in `wid`'s window back to its canonical URL. A tab
/// that fails doesn't stop the rest; the failures come back together.
fn reset_window_tabs(app: &AppHandle, wid: &str) -> Result<(), String> {
    let state = app.state::<AppState>();
    let window = app.get_window(wid).ok_or("no such window")?;
    let windows = state.windows.lock().unwrap();
    let rt = windows.get(wid).ok_or("no such window")?;
    let failures: Vec<String> = rt
        .views()
        .iter()
        .filter(|v| rt.tabs.is_created(&v.label))
        .filter_map(|v| {
            webviews::reload_canonical(&window, &v.label, &v.url)
                .err()
                .map(|e| format!("{}: {e}", v.label))
        })
        .collect();
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join("; "))
    }
}

/// The window a whole-window Tab-menu command acts on, given the focused window's label: a
/// popped-out window's origin (`origin_of`, `None` when its origin left the config), none for the
/// home surface, else the focused window itself.
pub(crate) fn tab_menu_target(
    focused: &str,
    origin_of: impl Fn(&str) -> Option<String>,
) -> Option<String> {
    if focused == shell_core::home::HOME_LABEL {
        None
    } else if shell_core::detach::detach_token(focused).is_some() {
        origin_of(focused)
    } else {
        Some(focused.to_string())
    }
}

/// Refresh a single tab's current page in place (no-op if it hasn't been opened yet).
#[tauri::command]
pub fn reload_tab(label: String, webview: Webview) -> Result<(), String> {
    require_chrome(&webview)?;
    let (window, _) = calling_window(&webview)?;
    if let Some(wv) = webviews::own_webview(&window, &label) {
        wv.eval("location.reload()").map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Return a single tab's content webview to its config-defined start URL. Powers both the
/// sidebar home button and the click-active-tab-again gesture. No-op if the tab's webview
/// isn't created yet.
#[tauri::command]
pub fn home_tab(label: String, webview: Webview, state: State<AppState>) -> Result<(), String> {
    require_chrome(&webview)?;
    let (window, wid) = calling_window(&webview)?;
    let url = {
        let windows = state.windows.lock().unwrap();
        let rt = windows.get(&wid).ok_or("no such window")?;
        rt.views()
            .into_iter()
            .find(|v| v.label == label)
            .ok_or("unknown tab")?
            .url
    };
    if webviews::own_webview(&window, &label).is_none() {
        return Ok(());
    }
    webviews::reload_canonical(&window, &label, &url).map_err(|e| e.to_string())
}

/// Step the tab's content webview back through its in-page history. No-op if the webview
/// isn't created or there's nothing to go back to (WKWebView history isn't exposed here).
#[tauri::command]
pub fn nav_back(label: String, webview: Webview) -> Result<(), String> {
    require_chrome(&webview)?;
    let (window, _) = calling_window(&webview)?;
    if let Some(wv) = webviews::own_webview(&window, &label) {
        wv.eval("history.back()").map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Step the tab's content webview forward through its in-page history. No-op if the webview
/// isn't created or there's nothing to go forward to.
#[tauri::command]
pub fn nav_forward(label: String, webview: Webview) -> Result<(), String> {
    require_chrome(&webview)?;
    let (window, _) = calling_window(&webview)?;
    if let Some(wv) = webviews::own_webview(&window, &label) {
        wv.eval("history.forward()").map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// The label to promote to active after `unloaded` is closed, given the window's tabs in render
/// order and which of them are created (curator's loaded-tab signal — the same `is_created` that
/// drives the sidebar live dot). Delegates the index policy to shell-core so warden/curator/lector
/// agree: nearest created neighbour, background only if none. `created` is parallel to `views`.
pub(crate) fn fallback_active(
    views: &[TabView],
    unloaded: &str,
    created: &[bool],
) -> Option<String> {
    let idx = views.iter().position(|v| v.label == unloaded)?;
    shell_core::pick_live_neighbour(idx, created).map(|n| views[n].label.clone())
}

/// Take `label` off the window's live tabs with `remove` (`mark_unloaded` / `mark_detached`) and,
/// if it was the active tab, promote the nearest created neighbour ([`fallback_active`]). Returns
/// the views and new active tab to relayout with once the `windows` lock drops, or `None` when the
/// removed tab wasn't active and the layout is untouched.
fn promote_after_removal(
    rt: &mut crate::WindowRuntime,
    label: &str,
    remove: fn(&mut webviews::TabState, &str),
) -> Option<(Vec<TabView>, Option<String>)> {
    let was_active = rt.tabs.active() == Some(label);
    remove(&mut rt.tabs, label);
    if !was_active {
        return None;
    }
    let views = rt.views();
    let created: Vec<bool> = views.iter().map(|v| rt.tabs.is_created(&v.label)).collect();
    let new_active = fallback_active(&views, label, &created);
    if let Some(a) = &new_active {
        rt.tabs.set_active(a);
    }
    Some((views, new_active))
}

/// The label of the detached window hosting tab `label` popped out of `origin_wid`, if any.
fn detached_window_for(state: &AppState, origin_wid: &str, label: &str) -> Option<String> {
    state
        .detached
        .lock()
        .unwrap()
        .iter()
        .find(|(_, d)| d.origin_wid == origin_wid && d.tab_label == label)
        .map(|(l, _)| l.clone())
}

/// Destroy a tab's content webview, freeing its memory. The tab stays in the sidebar and
/// reloads lazily on next selection. No-op if it isn't loaded.
#[tauri::command]
pub fn unload_tab(label: String, webview: Webview, state: State<AppState>) -> Result<(), String> {
    require_chrome(&webview)?;
    let (window, wid) = calling_window(&webview)?;
    if let Some(wv) = webviews::own_webview(&window, &label) {
        shell_core::web::content::close_content_webview(&wv);
    }
    // Mark unloaded. If this was the active tab, promote the nearest created neighbour to active
    // (`fallback_active`, shell-core's `pick_live_neighbour` policy) and relayout after the lock
    // drops — without this the content area would strand a still-shown loaded webview behind a
    // sidebar that highlights nothing. If it wasn't active, the layout is untouched.
    let relayout = {
        let mut windows = state.windows.lock().unwrap();
        windows
            .get_mut(&wid)
            .and_then(|rt| promote_after_removal(rt, &label, webviews::TabState::mark_unloaded))
    };
    // Drop the gone webview's unread contribution: clear its sidebar pill and refresh the dock
    // badge. The closed webview can never send a clear, so without this its count is stranded.
    crate::awareness::forget_tab(webview.app_handle(), &wid, &label);
    if let Some((views, new_active)) = relayout {
        webviews::apply_active(&window, new_active.as_deref(), &views)
            .map_err(|e| e.to_string())?;
        // The promoted tab is now in view: clear its dot, or a click on it (the active row)
        // would navigate home and leave the dot behind.
        if let Some(a) = &new_active {
            crate::awareness::mark_read(webview.app_handle(), &wid, a);
        }
    }
    Ok(())
}

/// Pop the tab `label` out of the calling window into its own detached window. curator can't move a
/// webview, so the tab's content webview is *recreated* on the new window — login survives because
/// the WKWebsiteDataStore is keyed on `view.session`, independent of window/webview identity. The
/// origin's content webview is closed and the row stays as a popped-out placeholder (⤢) until the
/// detached window closes, at which point [`crate::redock`] recreates the tab back on the origin.
///
/// Lock discipline: the `windows` lock is held only to resolve the view + mark the tab detached
/// (phase 1); it is never held across the webview close, the detached-window build, or the wiring.
#[tauri::command]
pub fn pop_out_tab(label: String, webview: Webview, state: State<AppState>) -> Result<(), String> {
    require_chrome(&webview)?;
    let (origin_window, origin_wid) = calling_window(&webview)?;
    let app = webview.app_handle().clone();

    // Phase 1 — under the lock: resolve the TabView + accent + size + hole, mark the tab detached
    // (drops it from created/active), and if it was active pick the neighbour to promote.
    let (view, colour, width, height, origin_hole, relayout, origin_title) = {
        let mut windows = state.windows.lock().unwrap();
        let rt = windows.get_mut(&origin_wid).ok_or("no such window")?;
        // Defensive: the chrome already suppresses the pop-out control on a row it knows is
        // detached (`!t.detached` in chrome-core), but a stale double-click could still race the
        // DTO refresh. A second pop of the same label would try to build a second Tauri window
        // under the SAME label (the token is derived from the tab label) —
        // `WindowLabelAlreadyExists` — which would then trip the failure-path restore below and
        // stomp the first, still-live detached window's content webview. Reject up front instead,
        // before any mutation (`mark_detached`) or teardown.
        if rt.tabs.is_detached(&label) {
            return Err(format!("{label} is already popped out"));
        }
        let views = rt.views();
        let view = views
            .iter()
            .find(|v| v.label == label)
            .ok_or("unknown tab")?
            .clone();
        let colour = rt.cfg.colour.clone();
        let (width, height) = (rt.cfg.width as f64, rt.cfg.height as f64);
        let origin_hole = rt.hole;
        let relayout = promote_after_removal(rt, &label, webviews::TabState::mark_detached);
        let origin_title = rt.cfg.title.trim().to_string();
        (
            view,
            colour,
            width,
            height,
            origin_hole,
            relayout,
            origin_title,
        )
    };

    // Phase 2 — lock released: close the origin's content webview (its app-global label must be free
    // before the same tab is recreated on the detached window), drop its unread contribution, and
    // relayout the origin around the promoted neighbour if the popped tab was the active one.
    if let Some(wv) = webviews::own_webview(&origin_window, &label) {
        shell_core::web::content::close_content_webview(&wv);
    }
    crate::awareness::forget_tab(&app, &origin_wid, &label);
    if let Some((views, new_active)) = &relayout {
        let _ = webviews::apply_active(&origin_window, new_active.as_deref(), views);
        if let Some(a) = new_active {
            crate::awareness::mark_read(&app, &origin_wid, a);
        }
    }

    // Phase 3 — build the detached window; its birth closure recreates the tab's webview under the
    // banner (collision-free now the origin's copy is closed). detach.html reports the exact content
    // hole via set_hole_rect shortly after; birth_hole just places it sensibly for the first frame.
    let spec = shell_core::detach::DetachSpec {
        title: view.title.clone(),
        colour: colour.clone(),
        width,
        height,
        page: None,
    };
    let token = crate::detach_window_token(&label);
    let view_for_birth = view.clone();
    let colour_for_birth = colour.clone();
    let build = shell_core::detach::open_detached(&app, &token, &spec, "curator", |win, size| {
        // `size` is the BUILT window's real size, handed in by `open_detached` — not the origin
        // window's configured `width`/`height` that `spec` was built from. Geometry restores this
        // tab's remembered size during `build()`, so those are stale for any tab popped out
        // before, and a birth hole cut from them would sit visibly wrong until `detach.html`'s
        // `set_hole_rect` lands.
        let w = win.as_ref().window();
        webviews::create_content_webview(
            &w,
            &view_for_birth,
            shell_core::detach::birth_hole(size),
            colour_for_birth.as_deref(),
        )
    });

    let detached_label = match build {
        Ok(l) => l,
        Err(e) => {
            // Build/recreate failed: the tab has no webview anywhere (origin's is closed, and
            // open_detached tore its own window back down). Restore it on the origin so it isn't a
            // permanent placeholder, then report the failure.
            // It comes back as the active tab — what the user was looking at — and the layout is
            // re-applied, or the restored webview would cover whichever neighbour was promoted.
            let views = {
                let mut windows = state.windows.lock().unwrap();
                windows.get_mut(&origin_wid).map(|rt| {
                    rt.tabs.clear_detached(&label);
                    rt.tabs.mark_created(&label);
                    rt.tabs.set_active(&label);
                    rt.views()
                })
            };
            if webviews::create_content_webview(
                &origin_window,
                &view,
                origin_hole,
                colour.as_deref(),
            )
            .is_err()
            {
                state.unmark_failed_create(&origin_wid, &label);
            }
            if let Some(views) = views {
                let _ = webviews::apply_active(&origin_window, Some(&label), &views);
            }
            return Err(format!("couldn't pop out tab: {e}"));
        }
    };

    // Phase 4 — record the bookkeeping and wire the return-on-close.
    state.detached.lock().unwrap().insert(
        detached_label.clone(),
        crate::CuratorDetached {
            origin_wid: origin_wid.clone(),
            origin_title,
            tab_label: label.clone(),
        },
    );
    {
        let app2 = app.clone();
        let label2 = detached_label.clone();
        // wire_return resolves the (multi-webview) detached window by label via get_window itself —
        // a get_webview_window lookup here returns None for it and would silently skip the wiring.
        shell_core::detach::wire_return(&app, &detached_label, move || {
            crate::redock(&app2, &label2)
        });
        if let Some(win) = app.get_window(&detached_label) {
            shell_core::web::content::wire_close_pages(&win);
        }
    }
    crate::sync_detached(&app);
    Ok(())
}

/// Raise the detached window hosting tab `label` (popped out of the calling window). The chrome
/// calls this instead of `select_tab` when a *detached* row is clicked — there is no local webview
/// to select, so "select" means "bring its popped-out window forward". No-op if the tab isn't
/// actually popped out (a stale click) or its window is gone.
#[tauri::command]
pub fn raise_popped_window(label: String, webview: Webview, state: State<AppState>) {
    if !is_chrome_caller(&webview) {
        return;
    }
    let origin_wid = calling_window_id(&webview);
    let app = webview.app_handle();
    if let Some(l) = detached_window_for(&state, &origin_wid, &label) {
        if let Some(win) = app.get_window(&l) {
            shell_core::focus::bring_forward(&win);
        }
        // Raising the popped-out window is how its row is "looked at" — the same act that clears
        // a docked tab's notification dot in `select_tab`.
        crate::awareness::mark_read(app, &origin_wid, &label);
    }
}

/// Dock tab `label` back into its origin window — the ↩ pop-in overlay on a detached row. Closes
/// the tab's detached window, whose `Destroyed` handler runs `redock` (recreating the tab's webview
/// here); the same return path as closing the popped-out window by hand. No-op on a stale click.
#[tauri::command]
pub fn pop_in_tab(label: String, webview: Webview, state: State<AppState>) {
    if !is_chrome_caller(&webview) {
        return;
    }
    let origin_wid = calling_window_id(&webview);
    let app = webview.app_handle();
    if let Some(l) = detached_window_for(&state, &origin_wid, &label) {
        if let Some(win) = app.get_window(&l) {
            let _ = win.close();
        }
    }
}

/// Window id to drive from a menu command: the focused window (menu items act on whichever
/// window has key focus).
fn focused_window_id(app: &AppHandle) -> Option<String> {
    app.get_focused_window().map(|w| w.label().to_string())
}

/// The focused window's active content webview, if any. Resolves the focused window, reads its
/// active tab label (under the `windows` lock, dropped before the lookup), and looks up that tab's
/// webview — `None` if no window is focused, nothing is active, or the active tab isn't created yet.
/// Used both by the menu actions (`with_focused_active_webview`) and, as the resolver, by
/// shell-core's shared mouse side-button navigation.
pub(crate) fn focused_active_webview(app: &AppHandle) -> Option<Webview> {
    let wid = focused_window_id(app)?;
    // A popped-out window isn't in `windows`; its one content webview keeps the label it was
    // born with — the window's detach token (`detach_window_token`) — not the bookkeeping's
    // `tab_label`, which a rehome rewrites. So ⌘R, devtools and side-button navigation reach it.
    if let Some(token) = shell_core::detach::detach_token(&wid) {
        return app.get_webview(token);
    }
    let label = {
        let state = app.state::<AppState>();
        let windows = state.windows.lock().unwrap();
        windows
            .get(&wid)
            .and_then(|rt| rt.tabs.active().map(str::to_string))
    }?;
    webviews::own_webview(&app.get_window(&wid)?, &label)
}

/// Run `f` against the focused window's active content webview, if there is one.
pub(crate) fn with_focused_active_webview(app: &AppHandle, f: impl FnOnce(&Webview)) {
    if let Some(wv) = focused_active_webview(app) {
        f(&wv);
    }
}

/// Reload the focused window's active tab (Cmd+R / menu). No-op if nothing is active.
pub fn reload_active_tab(app: &AppHandle) {
    with_focused_active_webview(app, |wv| {
        let _ = wv.eval("location.reload()");
    });
}

/// Open the WebKit Web Inspector on the focused window's active tab (menu "Open Developer
/// Tools" / ⌥⌘I). No-op if nothing is active. Compiled in for both dev and release via the
/// `devtools` Cargo feature, so the inspector is available in deployed builds too.
///
/// The inspector opens attached, which would reframe the inspected tab across the whole window and
/// bury the sidebar under it. Nothing is corrected here on purpose: shell-core's
/// `web::inspector` frame watcher owns that, because WebKit's context menu and dock buttons attach without reaching this
/// function — and because detaching inline, straight after `open_devtools`, is a mid-transaction
/// detach, which hangs the app.
pub fn open_active_devtools(app: &AppHandle) {
    with_focused_active_webview(app, |wv| wv.open_devtools());
}

/// Reset the focused window's tabs (menu "Reset All Tabs"); from a popped-out window, its origin's
/// ([`tab_menu_target`]). No-op if no window with tabs is focused.
pub fn reset_all_tabs(app: &AppHandle) -> Result<(), String> {
    let Some(focused) = focused_window_id(app) else {
        return Ok(());
    };
    let origin_of = |l: &str| crate::resolve_origin(app, l).map(|(wid, _)| wid);
    let Some(wid) = tab_menu_target(&focused, origin_of) else {
        return Ok(());
    };
    reset_window_tabs(app, &wid)
}

/// Flips `tab_digit_keys` in the file (the Config menu's Cycle Tabs toggle), seeding the starter
/// config first when there is none. The watcher's reload then applies it.
pub fn toggle_tab_digit_keys(path: &std::path::Path) -> Result<(), String> {
    curator_config::write_default_config(path, DEFAULT_CONFIG).map_err(|e| e.to_string())?;
    curator_config::toggle_tab_digit_keys(path)
        .map(|_| ())
        .map_err(|e| format!("config: {e}"))
}

/// The home surface's "Create a starter config" button. This is where config-core is called (via
/// `curator_config`'s re-export — this crate never pins config-core directly, the same one-source
/// rule as its other re-exported house helpers) — shell-core owns the surface but never touches
/// config-core (the cores stay independent).
///
/// Routes through the exact same [`crate::reload_windows`] the config-file watcher uses: the
/// window set is empty here (this button only shows when no config existed at all), so it opens
/// every window the fresh config defines.
#[tauri::command]
pub fn shell_home_create_config(app: AppHandle) -> Result<(), String> {
    let path = curator_config::resolve_config_path();
    match curator_config::write_default_config(&path, DEFAULT_CONFIG) {
        // A config already existed — say so rather than report a success that didn't happen.
        Ok(false) => Err(format!(
            "{} already exists — left untouched",
            path.display()
        )),
        Ok(true) => match curator_config::load_config(&path) {
            Ok((cfg, warnings)) => {
                crate::log_config_warnings(&warnings);
                crate::reload_windows(&app, &cfg);
                Ok(())
            }
            Err(e) => Err(e.to_string()),
        },
        Err(e) => Err(e.to_string()),
    }
}

/// The home surface's "Edit Config" button (shown for a `Broken` config). Reuses the spine's own
/// Edit Config action rather than a second `open` spawn — same one-source-of-truth reason the menu
/// handler consumes `handle_spine_event` first.
#[tauri::command]
pub fn shell_home_edit_config() {
    let path = curator_config::resolve_config_path();
    shell_core::menu::handle_spine_event(shell_core::menu::ids::EDIT_CONFIG, &path);
}

/// The home surface's per-window button (shown for the `Windows` list state): open, or focus if
/// already open. Same path the menu spine's Window submenu uses for the same id.
#[tauri::command]
pub fn shell_home_open_window(id: String, app: AppHandle) {
    crate::open_or_focus_window(&app, &id);
}

/// The banner's context menu (chrome-core's `onBannerMenu`) at the chrome's `(x, y)`: Edit
/// Window… and Delete Window… for the calling window. Its items arrive as menu events.
#[tauri::command]
pub fn window_menu(x: f64, y: f64, webview: Webview) -> Result<(), String> {
    require_chrome(&webview)?;
    let app = webview.app_handle();
    app.state::<shell_core::windows::WindowSet>()
        .banner_menu(app, webview.window().label(), x, y)
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::{label_is_chrome, tab_menu_target, toggle_tab_digit_keys, TabItem, DEFAULT_CONFIG};
    use curator_config::{TabDigitKeys, TabView};

    #[test]
    fn a_tab_menu_command_from_a_popped_out_window_acts_on_its_origin() {
        let popped = shell_core::detach::detached_label("work:tab-1");
        let origin = |l: &str| (l == popped).then(|| "work".to_string());
        assert_eq!(tab_menu_target(&popped, origin), Some("work".into()));
        assert_eq!(tab_menu_target(&popped, |_| None), None);
        assert_eq!(tab_menu_target("work", |_| None), Some("work".into()));
        assert_eq!(tab_menu_target(shell_core::home::HOME_LABEL, origin), None);
    }

    #[test]
    fn toggling_the_digit_mode_seeds_a_missing_config_first() {
        let dir = std::env::temp_dir().join(format!("curator-digit-{}", std::process::id()));
        let path = dir.join("config.toml");
        let _ = std::fs::remove_dir_all(&dir);
        toggle_tab_digit_keys(&path).unwrap();
        let src = std::fs::read_to_string(&path).unwrap();
        // The starter's documentation survives; only the value changed.
        assert!(
            src.starts_with(DEFAULT_CONFIG.lines().next().unwrap()),
            "{src}"
        );
        let (cfg, _) = curator_config::parse_and_validate(&src).unwrap();
        assert_eq!(cfg.tab_digit_keys, TabDigitKeys::Cycle);
        toggle_tab_digit_keys(&path).unwrap();
        let (cfg, _) = curator_config::load_config(&path).unwrap();
        assert_eq!(cfg.tab_digit_keys, TabDigitKeys::Jump);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tab_item_serializes_the_detached_flag() {
        // The chrome renders the ⤢ popped-out mark off this field; if it stops being serialized the
        // sidebar silently can't distinguish a detached tab (the "invisible until forwarded" trap,
        // Rust side). Flattened TabView fields sit alongside it.
        let item = TabItem {
            view: TabView {
                label: "w0:tab-abc".into(),
                group: None,
                title: "Mail".into(),
                url: "https://mail.example/".into(),
                load_on_open: false,
                reload_every: None,
                unread: Default::default(),
                session: String::new(),
            },
            loaded: false,
            active: false,
            detached: true,
        };
        let json = serde_json::to_value(&item).unwrap();
        assert_eq!(json["detached"], serde_json::json!(true));
        assert_eq!(json["loaded"], serde_json::json!(false));
        assert_eq!(json["label"], serde_json::json!("w0:tab-abc")); // flattened view field
    }

    #[test]
    fn only_chrome_labels_are_callers() {
        let wid = "w0123456789abcdef";
        // The trusted sidebar is the window's main webview: its label equals the window label.
        assert!(label_is_chrome(wid, wid));
        // Content webviews (url_label always yields `{wid}:tab-<hash>`) must be rejected — this is
        // the gate keeping remote pages out of the command surface.
        assert!(!label_is_chrome(
            "w0123456789abcdef:tab-00112233445566ff",
            wid
        ));
        // A content webview from another window doesn't equal *this* window's label either.
        assert!(!label_is_chrome("wdead:tab-00112233445566ff", wid));
        assert!(!label_is_chrome("curator-error-view", "curator-error"));
        assert!(!label_is_chrome("", wid));
    }
}
