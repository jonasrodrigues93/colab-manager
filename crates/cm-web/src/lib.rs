pub mod api;
pub mod calibration;
pub mod history;
pub mod manager;
pub mod secrets;
pub mod settings;
pub mod templates;
pub mod ui_home;
pub mod ui_icons;

use std::path::PathBuf;
use std::sync::Arc;

use topcoat::Result;
use topcoat::asset::{AssetBundle, RouterBuilderAssetExt};
use topcoat::context::{Cx, context};
use topcoat::router::response::{IntoResponse, Response};
use topcoat::router::{
    Body, Router, RouterBuilderDiscoverExt, Slot, href, layout, module_router, page, query_params,
    route,
};
use topcoat::runtime::{RuntimeLayer, link_attrs, prefetch_mode};
use topcoat::view::{View, view};
use topcoat_asset::{Bundler, BundlerConfig};

use crate::manager::ManagerState;
use crate::ui_home::home_page;

const STYLES_CSS: &str = include_str!("styles.css");

/// Changes whenever the stylesheet does, so browsers drop their cached copy.
fn styles_version() -> &'static str {
    static VERSION: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    VERSION.get_or_init(|| {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        STYLES_CSS.hash(&mut h);
        format!("{:x}", h.finish() & 0xffff_ffff)
    })
}

/// Ensure the `assets/` bundle exists beside the executable, then load it.
pub fn ensure_asset_bundle() -> std::io::Result<AssetBundle> {
    let exe = std::env::current_exe()?;
    let exe_dir = exe.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "current executable has no parent directory",
        )
    })?;
    let assets_dir = exe_dir.join("assets");
    let manifest_path = assets_dir.join("manifest.toml");

    let needs_bundle = match (
        std::fs::metadata(&exe).and_then(|m| m.modified()),
        std::fs::metadata(&manifest_path).and_then(|m| m.modified()),
    ) {
        (Ok(exe_time), Ok(man_time)) => exe_time > man_time,
        _ => true,
    };

    if needs_bundle {
        let binary = std::fs::read(&exe)?;
        let config = BundlerConfig::new().cache_dir(assets_dir.join(".cache"));
        Bundler::new(&config)
            .bundle(&binary, &assets_dir)
            .map_err(|e| std::io::Error::other(format!("asset bundling failed: {e}")))?;
    }

    AssetBundle::load_dir(assets_dir)
}

/// Build the Topcoat router containing both the Web UI and `/api/v1/*` endpoints.
pub fn build_router(state: Arc<ManagerState>, assets: Option<AssetBundle>) -> Router {
    let mut builder = module_router!().with(state).discover();
    if let Some(bundle) = assets {
        builder = builder.assets(bundle);
    }
    builder.layer(RuntimeLayer::new()).build()
}

pub fn default_pid_file(data_dir: &std::path::Path) -> PathBuf {
    data_dir.join("colab-managerd.pid")
}

#[layout]
async fn root_layout(cx: &Cx, slot: Slot<'_>) -> Result<impl View> {
    let mgr = context::<Arc<ManagerState>>(cx);
    let snap = mgr.snapshot().ok();
    let wd_ok = snap.as_ref().is_none_or(|s| s.watchdog.connected);
    let hb_text = match snap {
        Some(ref s) if !s.watchdog.connected => "Watchdog alert".to_owned(),
        Some(ref s) if s.auth_authenticated => {
            if let Some(ref email) = s.auth_email {
                format!("Connected · {email}")
            } else {
                "Connected".to_owned()
            }
        }
        _ => "Daemon ready".to_owned(),
    };

    let missing_secrets_count = snap.as_ref().map(|s| s.missing_secrets.len()).unwrap_or(0);

    let is_home = href!(page).is_current(cx);
    let is_templates = href!(templates::page).is_current(cx);
    let is_secrets = href!(secrets::page).is_current(cx);
    let is_history = href!(history::page).is_current(cx);
    let is_settings = href!(settings::page).is_current(cx);
    let mode = prefetch_mode(cx);
    let home_attrs = link_attrs(cx, href!(page), mode);
    let templates_attrs = link_attrs(cx, href!(templates::page), mode);
    let secrets_attrs = link_attrs(cx, href!(secrets::page), mode);
    let history_attrs = link_attrs(cx, href!(history::page), mode);
    let settings_attrs = link_attrs(cx, href!(settings::page), mode);

    // Sidebar wallet (design v2): balance, burn rate and limit usage at a glance.
    let (w_bal, w_runway, w_burn, w_burn_idle, w_day_t, w_day_pct, w_mo_t, w_mo_pct, w_email) =
        match snap.as_ref() {
            Some(s) => {
                let bal = s.balance_cu;
                let bal_t = bal
                    .map(|b| format!("{b:.1}"))
                    .unwrap_or_else(|| "—".to_owned());
                let cycle = {
                    use chrono::Datelike;
                    let start = u32::from(s.limits.month_start_day.clamp(1, 28));
                    let d = s.now.day();
                    if d >= start {
                        d - start + 1
                    } else {
                        let first = s.now.date_naive().with_day(1).unwrap_or(s.now.date_naive());
                        let prev_last = (first - chrono::Duration::days(1)).day();
                        prev_last + d + 1 - start
                    }
                };
                let runway = match bal {
                    Some(b) if s.live_rate_cu_h > 0.0 => {
                        let h = b / s.live_rate_cu_h;
                        if h >= 48.0 {
                            format!(
                                "Lasts ~{:.0} days at this pace · cycle day {cycle}",
                                h / 24.0
                            )
                        } else {
                            format!("Lasts ~{h:.0} h at this pace · cycle day {cycle}")
                        }
                    }
                    _ => format!("Nothing running · cycle day {cycle}"),
                };
                let running_n = s.pods.iter().filter(|p| p.active_session.is_some()).count();
                let (burn, burn_idle) = if s.live_rate_cu_h > 0.0 {
                    (
                        format!(
                            "{:.1} cr/h now · {}",
                            s.live_rate_cu_h,
                            if running_n == 1 {
                                "1 pod".to_owned()
                            } else {
                                format!("{running_n} pods")
                            }
                        ),
                        false,
                    )
                } else {
                    ("No pod is spending".to_owned(), true)
                };
                let day_pct = ((s.today_spent_cu / s.limits.daily_limit_cu.max(1.0)) * 100.0)
                    .clamp(0.0, 100.0);
                let (mo_t, mo_pct) = match s.monthly_limit_cu {
                    Some(m) if m > 0.0 => (
                        format!("{:.1} / {m:.0}", s.month_spent_cu),
                        ((s.month_spent_cu / m) * 100.0).clamp(0.0, 100.0),
                    ),
                    _ => (format!("{:.1} / off", s.month_spent_cu), 0.0),
                };
                (
                    bal_t,
                    runway,
                    burn,
                    burn_idle,
                    format!("{:.1} / {:.0}", s.today_spent_cu, s.limits.daily_limit_cu),
                    day_pct,
                    mo_t,
                    mo_pct,
                    s.auth_email.clone().unwrap_or_else(|| {
                        if s.auth_authenticated {
                            "Google Colab".to_owned()
                        } else {
                            "Not signed in".to_owned()
                        }
                    }),
                )
            }
            None => (
                "—".to_owned(),
                "Daemon ready".to_owned(),
                "No pod is spending".to_owned(),
                true,
                "—".to_owned(),
                0.0,
                "—".to_owned(),
                0.0,
                "Not signed in".to_owned(),
            ),
        };
    let w_day_style = format!("width:{w_day_pct:.1}%");
    let w_mo_style = format!("width:{w_mo_pct:.1}%");

    Ok(view! {
        <!DOCTYPE html>
        <html lang="en">
            <head>
                <meta charset="utf-8">
                <meta name="viewport" content="width=device-width, initial-scale=1">
                <title>"colab-manager"</title>
                <script>"try{var t=localStorage.getItem('cm-theme')||'system';var d=window.matchMedia('(prefers-color-scheme: dark)').matches;var dark=t==='dark'?true:(t==='system'?d:false);document.documentElement.dataset.themeMode=t;document.documentElement.dataset.theme=dark?'dark':'light';}catch(e){document.documentElement.dataset.theme='light';}"</script>
                <link rel="preconnect" href="https://fonts.googleapis.com">
                <link rel="preconnect" href="https://fonts.gstatic.com" crossorigin="">
                <link
                    href="https://fonts.googleapis.com/css2?family=Instrument+Sans:wght@400;500;600;700&family=JetBrains+Mono:wght@500;600&display=swap"
                    rel="stylesheet"
                >
                <link rel="stylesheet" href=(format!("/app.css?v={}", styles_version()))>
                <script defer="" src=(format!("/app.js?v={}", js_version()))></script>
                topcoat::runtime::script()
            </head>
            <body>
                <aside class="side">
                    <a class="brand" href=(href!(page))>
                        <span class="mark" aria-hidden="true"></span>
                        "colab-manager"
                    </a>
                    <div class="wallet">
                        <span class="wl">"Available credits"</span>
                        <div class="wb">(w_bal) <small>"credits"</small></div>
                        <p class="w-runway">(w_runway)</p>
                        <span class=(if w_burn_idle { "w-burn idle" } else { "w-burn" })>
                            <i aria-hidden="true"></i>
                            (w_burn)
                        </span>
                        <div class="w-rows">
                            <div>
                                <div class="w-row"><span>"Today's limit"</span><b>(w_day_t)</b></div>
                                <div class="w-bar"><i style=(w_day_style)></i></div>
                            </div>
                            <div>
                                <div class="w-row"><span>"This month"</span><b>(w_mo_t)</b></div>
                                <div class="w-bar alt"><i style=(w_mo_style)></i></div>
                            </div>
                        </div>
                    </div>
                    <nav class="nav" aria-label="Main">
                        <a
                            (home_attrs)
                            aria-current=(if is_home { "page" } else { "false" })
                        >
                            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="4" y="4" width="7" height="7" rx="2"></rect><rect x="13" y="4" width="7" height="7" rx="2"></rect><rect x="4" y="13" width="7" height="7" rx="2"></rect><rect x="13" y="13" width="7" height="7" rx="2"></rect></svg>
                            "Dashboard"
                        </a>
                        <a
                            (templates_attrs)
                            aria-current=(if is_templates { "page" } else { "false" })
                        >
                            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M12 4l9 5-9 5-9-5z"></path><path d="M3 13l9 5 9-5"></path></svg>
                            "Templates"
                        </a>
                        <a
                            (secrets_attrs)
                            aria-current=(if is_secrets { "page" } else { "false" })
                        >
                            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><circle cx="8" cy="15" r="3.5"></circle><path d="M10.5 12.5L19 4M16 7l2.5 2.5M14 9l2 2"></path></svg>
                            "Secrets"
                            if missing_secrets_count > 0 {
                                <span class="nav-badge">(missing_secrets_count)</span>
                            }
                        </a>
                        <a
                            (history_attrs)
                            aria-current=(if is_history { "page" } else { "false" })
                        >
                            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="8.5"></circle><path d="M12 7.5V12l3 2"></path></svg>
                            "History"
                        </a>
                        <a
                            (settings_attrs)
                            aria-current=(if is_settings { "page" } else { "false" })
                        >
                            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M4 7h16M4 12h16M4 17h16"></path><circle cx="9" cy="7" r="2.2" fill="var(--side)"></circle><circle cx="15" cy="12" r="2.2" fill="var(--side)"></circle><circle cx="8" cy="17" r="2.2" fill="var(--side)"></circle></svg>
                            "Settings"
                        </a>
                    </nav>
                    <div class="side-foot">
                        <span class="hb">
                            <i class=(if wd_ok { "" } else { "warn" }) id="hb-dot" aria-hidden="true"></i>
                            (hb_text)
                        </span>
                        <span>"Pods turn themselves off if this computer goes quiet for 5 minutes."</span>
                        <span class="acct">
                            <span class="avatar" aria-hidden="true">"U"</span>
                            <b>(w_email)</b>
                            <button class="theme-toggle" id="theme-toggle" type="button" aria-pressed="false" title="Dark mode" aria-label="Dark mode"></button>
                        </span>
                    </div>
                </aside>

                <main>
                    (slot)
                </main>
            </body>
        </html>
    })
}

#[topcoat::router::query_params(error = bad_request)]
pub struct HomeQuery {
    pub deploy: Option<String>,
    pub start: Option<String>,
    /// Template to preselect in the deploy dialog.
    pub pick: Option<String>,
    /// Pod ID whose detail drawer to expand initially.
    pub pod: Option<String>,
}

#[page]
pub async fn page(cx: &Cx) -> Result<impl View> {
    let query = query_params::<HomeQuery>(cx).ok();
    let deploy_open = query
        .as_ref()
        .and_then(|q| {
            q.deploy
                .as_deref()
                .or(q.start.as_deref())
                .map(|v| v == "1" || v == "true")
        })
        .unwrap_or(false);
    let pick = query
        .as_ref()
        .and_then(|q| q.pick.clone())
        .unwrap_or_default();
    let open_pod = query.and_then(|q| q.pod.clone()).unwrap_or_default();
    let host = pod_link_host(
        topcoat::router::request::headers(cx)
            .get("host")
            .and_then(|v| v.to_str().ok()),
    );
    Ok(view! {
        home_page(
            initial_deploy_open: deploy_open,
            initial_pick: pick,
            initial_open_pod: open_pod,
            pod_host: host,
        )
    })
}

/// Host for links to pod ports: the one the browser used to reach this page
/// (so it also works when the manager runs on another machine, e.g. a NAS),
/// without its port. `localhost` becomes `127.0.0.1` because bridges listen
/// on IPv4 and browsers may resolve `localhost` to `::1`.
pub fn pod_link_host(host_header: Option<&str>) -> String {
    let raw = host_header.map(str::trim).unwrap_or_default();
    let host = if let Some(rest) = raw.strip_prefix('[') {
        // IPv6 literal: "[addr]:port"
        rest.split(']')
            .next()
            .map(|a| format!("[{a}]"))
            .unwrap_or_default()
    } else {
        match raw.rsplit_once(':') {
            Some((h, port)) if port.chars().all(|c| c.is_ascii_digit()) => h.to_owned(),
            _ => raw.to_owned(),
        }
    };
    match host.as_str() {
        "" | "localhost" | "[::1]" => "127.0.0.1".to_owned(),
        _ => host,
    }
}

/// Whether the browser reached the daemon through a loopback address.
/// Google's installed-app OAuth client only redirects to loopback, so any
/// other host (a NAS on the LAN) needs the copy-paste code flow.
pub fn is_loopback_host(host_header: Option<&str>) -> bool {
    let host = pod_link_host(host_header);
    host.starts_with("127.") || host == "[::1]"
}

#[cfg(test)]
mod pod_link_host_tests {
    use super::{is_loopback_host, pod_link_host};

    #[test]
    fn detects_loopback_hosts() {
        assert!(is_loopback_host(Some("127.0.0.1:3840")));
        assert!(is_loopback_host(Some("localhost:3840")));
        assert!(is_loopback_host(Some("[::1]:3840")));
        assert!(is_loopback_host(None));
        assert!(!is_loopback_host(Some("nas.lan:3840")));
        assert!(!is_loopback_host(Some("192.168.1.20:3840")));
    }

    #[test]
    fn derives_link_host_from_request_host() {
        assert_eq!(pod_link_host(Some("127.0.0.1:3840")), "127.0.0.1");
        assert_eq!(pod_link_host(Some("localhost:3840")), "127.0.0.1");
        assert_eq!(pod_link_host(Some("[::1]:3840")), "127.0.0.1");
        assert_eq!(pod_link_host(Some("nas.lan:3840")), "nas.lan");
        assert_eq!(pod_link_host(Some("192.168.1.20")), "192.168.1.20");
        assert_eq!(pod_link_host(Some("[fd00::5]:3840")), "[fd00::5]");
        assert_eq!(pod_link_host(None), "127.0.0.1");
    }
}

struct CssResponse(&'static str);

impl IntoResponse for CssResponse {
    fn into_response(self, _cx: &Cx) -> Result<Response> {
        Ok(Response::builder()
            .header("Content-Type", "text/css; charset=utf-8")
            .header("Cache-Control", "public, max-age=3600")
            .body(Body::from(self.0))?)
    }
}

#[route(GET "/app.css")]
pub async fn app_css(cx: &Cx) -> Result<CssResponse> {
    let _ = cx;
    Ok(CssResponse(STYLES_CSS))
}

struct JsResponse(&'static str);

impl IntoResponse for JsResponse {
    fn into_response(self, _cx: &Cx) -> Result<Response> {
        Ok(Response::builder()
            .header("Content-Type", "application/javascript; charset=utf-8")
            .header("Cache-Control", "public, max-age=3600")
            .body(Body::from(self.0))?)
    }
}

#[route(GET "/app.js")]
pub async fn app_js(cx: &Cx) -> Result<JsResponse> {
    let _ = cx;
    Ok(JsResponse(APP_JS))
}

/// Changes whenever the JS does, so browsers drop their cached copy
/// (the sidebar theme toggle stopped working once because of this).
fn js_version() -> &'static str {
    static VERSION: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    VERSION.get_or_init(|| {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        APP_JS.hash(&mut h);
        format!("{:x}", h.finish() & 0xffff_ffff)
    })
}

// Theme handling (light/dark/system) + copy buttons. The pre-paint
// resolution lives inline in the layout <head>; this keeps the
// sidebar toggle and the Settings appearance control in sync.
const APP_JS: &str = r#"(function(){
/* Consume one-shot query params (?deploy=1&pick=...&pod=...) so a refresh
   does not reopen the deploy modal / pod drawer. The server already used
   them to render the initial state; strip them from the address bar. */
function cleanUrl(u){
  try{
    var x=new URL(u,location.href);
    ['deploy','start','pick','pod'].forEach(function(k){x.searchParams.delete(k);});
    var s=x.searchParams.toString();
    return x.pathname+(s?('?'+s):'')+x.hash;
  }catch(e){return u;}
}
['pushState','replaceState'].forEach(function(m){
  var orig=history[m].bind(history);
  history[m]=function(st,t,u){return orig(st,t,typeof u==='string'?cleanUrl(u):u);};
});
if(/[?&](deploy|start|pick|pod)=/.test(location.search)){
  history.replaceState(null,'',cleanUrl(location.pathname+location.search+location.hash));
}
var MOON='<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M20 13.5A8.5 8.5 0 1 1 10.5 4a6.8 6.8 0 0 0 9.5 9.5z"/></svg>';
var SUN='<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"><circle cx="12" cy="12" r="4"/><path d="M12 2.5v2M12 19.5v2M2.5 12h2M19.5 12h2M5 5l1.4 1.4M17.6 17.6L19 19M19 5l-1.4 1.4M6.4 17.6L5 19"/></svg>';
function apply(mode,save){
  var dark=mode==='dark'||(mode==='system'&&window.matchMedia('(prefers-color-scheme: dark)').matches);
  document.documentElement.dataset.theme=dark?'dark':'light';
  document.documentElement.dataset.themeMode=mode;
  if(save){try{localStorage.setItem('cm-theme',mode);}catch(e){}}
  var t=document.getElementById('theme-toggle');
  if(t){t.innerHTML=dark?SUN:MOON;t.setAttribute('aria-pressed',dark?'true':'false');t.title=dark?'Light mode':'Dark mode';t.setAttribute('aria-label',dark?'Switch to light mode':'Switch to dark mode');}
  document.querySelectorAll('[data-theme-set]').forEach(function(b){b.setAttribute('aria-pressed',b.dataset.themeSet===mode?'true':'false');});
  var n=document.getElementById('theme-now');
  if(n){n.textContent=mode==='system'?('Currently '+(dark?'dark':'light')+', following your system.'):('Currently '+(dark?'dark':'light')+'.');}
}
apply(document.documentElement.dataset.themeMode||'system',false);
document.addEventListener('click',function(e){
  var t=e.target.closest('#theme-toggle');
  if(t){apply(document.documentElement.dataset.theme==='dark'?'light':'dark',true);return;}
  var s=e.target.closest('[data-theme-set]');
  if(s){apply(s.dataset.themeSet,true);return;}
  var b=e.target.closest('[data-copy]');
  if(b&&navigator.clipboard){navigator.clipboard.writeText(b.dataset.copy);}
});
window.matchMedia('(prefers-color-scheme: dark)').addEventListener('change',function(){
  if(document.documentElement.dataset.themeMode==='system'){apply('system',false);}
});
})();"#;
