use topcoat::Result;
use topcoat::context::Cx;
use topcoat::view::{View, component, view};

#[component]
pub async fn template_icon(cx: &Cx, icon: String, tint: String) -> Result<impl View> {
    let cls = format!("ic {tint}");
    Ok(view! {
        <span class=(cls) aria-hidden="true">
            match icon.as_str() {
                "image" => {
                    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round">
                        <rect x="3.5" y="4.5" width="17" height="15" rx="3.5"></rect>
                        <circle cx="9" cy="10" r="1.6"></circle>
                        <path d="M20 16l-4.5-4.5L7 19.5"></path>
                    </svg>
                }
                "chat" => {
                    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round">
                        <path d="M5 18.5V7.5a3 3 0 0 1 3-3h8a3 3 0 0 1 3 3v6a3 3 0 0 1-3 3H9z"></path>
                        <path d="M9 10h6M9 13h3.5"></path>
                    </svg>
                }
                _ => {
                    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round">
                        <rect x="3.5" y="4.5" width="17" height="15" rx="3.5"></rect>
                        <path d="M8 10l2.5 2L8 14M13 14.5h3"></path>
                    </svg>
                }
            }
        </span>
    })
}

#[component]
pub async fn template_icon_sm(cx: &Cx, icon: String, tint: String) -> Result<impl View> {
    let cls = format!("ic sm {tint}");
    Ok(view! {
        <span class=(cls) aria-hidden="true">
            match icon.as_str() {
                "image" => {
                    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round">
                        <rect x="3.5" y="4.5" width="17" height="15" rx="3.5"></rect>
                        <circle cx="9" cy="10" r="1.6"></circle>
                        <path d="M20 16l-4.5-4.5L7 19.5"></path>
                    </svg>
                }
                "chat" => {
                    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round">
                        <path d="M5 18.5V7.5a3 3 0 0 1 3-3h8a3 3 0 0 1 3 3v6a3 3 0 0 1-3 3H9z"></path>
                        <path d="M9 10h6M9 13h3.5"></path>
                    </svg>
                }
                _ => {
                    <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round">
                        <rect x="3.5" y="4.5" width="17" height="15" rx="3.5"></rect>
                        <path d="M8 10l2.5 2L8 14M13 14.5h3"></path>
                    </svg>
                }
            }
        </span>
    })
}

#[component]
pub async fn chevron(cx: &Cx) -> Result<impl View> {
    Ok(view! {
        <svg class="chev" width="13" height="8" viewBox="0 0 14 9" aria-hidden="true">
            <path d="M1 1l6 6 6-6" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round"></path>
        </svg>
    })
}

#[component]
pub async fn key_icon_sm(cx: &Cx, missing: bool) -> Result<impl View> {
    let style = if missing {
        "background:var(--red-bg);color:var(--red)"
    } else {
        "background:var(--soft);color:var(--ink-2)"
    };
    Ok(view! {
        <span class="ic sm" style=(style) aria-hidden="true">
            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round">
                <circle cx="8" cy="15" r="3.5"></circle>
                <path d="M10.5 12.5L19 4M16 7l2.5 2.5M14 9l2 2"></path>
            </svg>
        </span>
    })
}

#[component]
pub async fn trash_icon(cx: &Cx) -> Result<impl View> {
    Ok(view! {
        <div class="danger-ic" aria-hidden="true">
            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round">
                <path d="M4.5 7h15M9.5 7V5h5v2M7 7l1 12.5h8L17 7M10.5 11v5M13.5 11v5"></path>
            </svg>
        </div>
    })
}

#[component]
pub async fn play_icon(cx: &Cx) -> Result<impl View> {
    Ok(view! {
        <svg width="11" height="12" viewBox="0 0 11 12" aria-hidden="true">
            <path d="M1.5 1.2v9.6L9.8 6z" fill="currentColor"></path>
        </svg>
    })
}
