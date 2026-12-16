use serde::Deserialize;
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};
use wasm_bindgen::{prelude::*, JsCast};
use wasm_bindgen_futures::{spawn_local, JsFuture};
use web_sys::{Document, DomParser, Element, MessageEvent, Response, SupportedType, WebSocket};

#[derive(Clone, Deserialize, PartialEq)]
struct Item {
    pull_request: u64,
    position: Option<usize>,
    status: String,
}

#[derive(Clone, PartialEq)]
enum Snapshot {
    Available(Vec<Item>),
    Unavailable,
}

#[derive(Default)]
struct RefreshState {
    busy: Cell<bool>,
    last: RefCell<Option<Snapshot>>,
}

struct RefreshGuard(Rc<RefreshState>);
impl Drop for RefreshGuard {
    fn drop(&mut self) {
        self.0.busy.set(false);
    }
}

struct LiveSocket {
    socket: WebSocket,
    _message: Closure<dyn FnMut(MessageEvent)>,
}
impl Drop for LiveSocket {
    fn drop(&mut self) {
        self.socket.set_onmessage(None);
        let _ = self.socket.close();
    }
}

fn connect_live(
    live: &Rc<RefCell<Option<LiveSocket>>>,
    panel: Element,
    owner: String,
    repo: String,
    pr: Option<u64>,
    state: Rc<RefreshState>,
) -> Result<(), JsValue> {
    if live
        .borrow()
        .as_ref()
        .is_some_and(|s| s.socket.ready_state() <= WebSocket::OPEN)
    {
        return Ok(());
    }
    live.borrow_mut().take();
    let location = web_sys::window().ok_or("window unavailable")?.location();
    let scheme = if location.protocol()? == "https:" {
        "wss"
    } else {
        "ws"
    };
    let url = format!(
        "{scheme}://{}/uiququ/api/{owner}/{repo}/events",
        location.host()?
    );
    let socket = WebSocket::new(&url)?;
    let handler = Closure::<dyn FnMut(MessageEvent)>::new(move |event: MessageEvent| {
        if event.data().as_string().as_deref() == Some("changed") {
            request_refresh(
                panel.clone(),
                owner.clone(),
                repo.clone(),
                pr,
                state.clone(),
                false,
            );
        }
    });
    socket.set_onmessage(Some(handler.as_ref().unchecked_ref()));
    *live.borrow_mut() = Some(LiveSocket {
        socket,
        _message: handler,
    });
    Ok(())
}

fn node(document: &Document, tag: &str, text: &str) -> Result<Element, JsValue> {
    let element = document.create_element(tag)?;
    element.set_text_content(Some(text));
    Ok(element)
}

fn status_details(status: &str) -> (&'static str, &'static str) {
    match status {
        "building" => ("Preparing", "active"),
        "testing" => ("Testing", "active"),
        "passed" => ("Passed", "passed"),
        "failed" => ("Failed", "failed"),
        "queued" => ("Waiting", "waiting"),
        _ => ("Processing", "waiting"),
    }
}

async fn load_title(link: Element, url: String, number: u64) -> Result<(), JsValue> {
    let window = web_sys::window().ok_or("window unavailable")?;
    let response: Response = JsFuture::from(window.fetch_with_str(&url))
        .await?
        .dyn_into()?;
    if !response.ok() || response.redirected() {
        return Ok(());
    }
    let html = JsFuture::from(response.text()?)
        .await?
        .as_string()
        .ok_or("invalid page")?;
    let document = DomParser::new()?.parse_from_string(&html, SupportedType::TextHtml)?;
    if let Some(title) = document
        .query_selector("meta[property='og:title']")?
        .and_then(|meta| meta.get_attribute("content"))
        .filter(|title| !title.trim().is_empty())
    {
        link.set_text_content(Some(&format!("#{number} · {}", title.trim())));
    }
    Ok(())
}

async fn fetch_snapshot(owner: &str, repo: &str) -> Result<Vec<Item>, JsValue> {
    let window = web_sys::window().ok_or("window unavailable")?;
    let url = format!("/uiququ/api/{owner}/{repo}");
    let response: Response = JsFuture::from(window.fetch_with_str(&url))
        .await?
        .dyn_into()?;
    if !response.ok() {
        return Err(JsValue::from_str("status unavailable"));
    }
    let text = JsFuture::from(response.text()?)
        .await?
        .as_string()
        .ok_or("invalid response")?;
    serde_json::from_str(&text).map_err(|_| JsValue::from_str("invalid response"))
}

fn render_snapshot(
    document: &Document,
    body: &Element,
    owner: &str,
    repo: &str,
    pr: Option<u64>,
    snapshot: &Snapshot,
) -> Result<(), JsValue> {
    body.set_text_content(None);
    match snapshot {
        Snapshot::Unavailable => {
            body.append_child(
                &node(
                    document,
                    "p",
                    "Merge train status unavailable. Try refreshing.",
                )?
                .into(),
            )?;
        }
        Snapshot::Available(items) => {
            if items.is_empty() {
                body.append_child(&node(document, "p", "The merge train is empty.")?.into())?;
            }
            if let Some(current) = pr {
                if !items.is_empty() && !items.iter().any(|item| item.pull_request == current) {
                    body.append_child(
                        &node(document, "p", "This pull request is not in the train.")?.into(),
                    )?;
                }
            }
            for item in items {
                let row = document.create_element("div")?;
                let current = pr == Some(item.pull_request);
                row.set_class_name(if current {
                    "uiququ-row current"
                } else {
                    "uiququ-row"
                });
                let (label, indicator) = status_details(&item.status);
                let dot = document.create_element("span")?;
                dot.set_class_name(&format!("uiququ-dot {indicator}"));
                dot.set_attribute("aria-hidden", "true")?;
                row.append_child(&dot)?;
                let link = node(document, "a", &format!("#{}", item.pull_request))?;
                let url = format!("/{owner}/{repo}/pulls/{}", item.pull_request);
                link.set_attribute("href", &url)?;
                row.append_child(&link)?;
                let status = match item.position {
                    Some(n) => format!(" · Car {n} · {label}"),
                    None => format!(" · {label}"),
                };
                row.append_child(&document.create_text_node(&status))?;
                if current {
                    let marker = node(document, "span", "This pull request")?;
                    marker.set_class_name("uiququ-current-label");
                    row.append_child(&marker)?;
                }
                body.append_child(&row)?;
                let number = item.pull_request;
                spawn_local(async move {
                    let _ = load_title(link, url, number).await;
                });
            }
        }
    }
    Ok(())
}

async fn refresh(
    panel: Element,
    owner: String,
    repo: String,
    pr: Option<u64>,
    state: Rc<RefreshState>,
    force: bool,
) -> Result<(), JsValue> {
    let document = web_sys::window()
        .ok_or("window unavailable")?
        .document()
        .ok_or("document unavailable")?;
    let body = panel
        .query_selector(".uiququ-body")?
        .ok_or("panel unavailable")?;
    if state.last.borrow().is_none() {
        body.set_text_content(Some("Loading merge train…"));
    }
    let snapshot = match fetch_snapshot(&owner, &repo).await {
        Ok(items) => Snapshot::Available(items),
        Err(_) => Snapshot::Unavailable,
    };
    if !force && state.last.borrow().as_ref() == Some(&snapshot) {
        return Ok(());
    }
    render_snapshot(&document, &body, &owner, &repo, pr, &snapshot)?;
    *state.last.borrow_mut() = Some(snapshot);
    Ok(())
}

fn request_refresh(
    panel: Element,
    owner: String,
    repo: String,
    pr: Option<u64>,
    state: Rc<RefreshState>,
    force: bool,
) {
    if state.busy.replace(true) {
        return;
    }
    spawn_local(async move {
        let _guard = RefreshGuard(state.clone());
        let _ = refresh(panel, owner, repo, pr, state, force).await;
    });
}

#[cfg(test)]
mod tests {
    use super::{status_details, RefreshGuard, RefreshState};
    use std::rc::Rc;
    #[test]
    fn processing_states_are_animated_and_other_states_are_distinct() {
        assert_eq!(status_details("building"), ("Preparing", "active"));
        assert_eq!(status_details("testing"), ("Testing", "active"));
        assert_eq!(status_details("queued"), ("Waiting", "waiting"));
        assert_eq!(status_details("failed"), ("Failed", "failed"));
    }

    #[test]
    fn refresh_guard_releases_the_in_flight_slot() {
        let state = Rc::new(RefreshState::default());
        state.busy.set(true);
        {
            let _guard = RefreshGuard(state.clone());
            assert!(state.busy.get());
        }
        assert!(!state.busy.get());
    }
}

#[wasm_bindgen(start)]
pub fn start() -> Result<(), JsValue> {
    let document = web_sys::window()
        .ok_or("window unavailable")?
        .document()
        .ok_or("document unavailable")?;
    let Some(panel) = document.get_element_by_id("uiququ-panel") else {
        return Ok(());
    };
    let owner = panel.get_attribute("data-owner").ok_or("missing owner")?;
    let repo = panel
        .get_attribute("data-repo")
        .ok_or("missing repository")?;
    let pr = panel.get_attribute("data-pr").and_then(|v| v.parse().ok());
    if pr.is_some() {
        if let Some(target) =
            document.query_selector(".timeline-item.comment.merge.box > .content")?
        {
            target.append_child(&panel)?;
        } else if let Some(target) = document.query_selector(".issue-content-left .ui.timeline")? {
            target.append_child(&panel)?;
        }
    } else if let Some(target) = document.query_selector(".list-header")? {
        if let Some(parent) = target.parent_node() {
            parent.insert_before(&panel, Some(&target))?;
        }
    }
    let button = panel
        .query_selector("button")?
        .ok_or("missing refresh button")?;
    let state = Rc::new(RefreshState::default());
    let live: Rc<RefCell<Option<LiveSocket>>> = Rc::new(RefCell::new(None));
    let p = panel.clone();
    let o = owner.clone();
    let r = repo.clone();
    let s = state.clone();
    let handler = Closure::<dyn FnMut()>::new(move || {
        request_refresh(p.clone(), o.clone(), r.clone(), pr, s.clone(), true);
    });
    button.add_event_listener_with_callback("click", handler.as_ref().unchecked_ref())?;
    handler.forget();
    let p = panel.clone();
    let o = owner.clone();
    let r = repo.clone();
    let s = state.clone();
    let timer_document = document.clone();
    let timer_live = live.clone();
    let timer = Closure::<dyn FnMut()>::new(move || {
        if !timer_document.hidden() {
            let connected = timer_live
                .borrow()
                .as_ref()
                .is_some_and(|s| s.socket.ready_state() == WebSocket::OPEN);
            if !connected {
                let _ = connect_live(&timer_live, p.clone(), o.clone(), r.clone(), pr, s.clone());
                request_refresh(p.clone(), o.clone(), r.clone(), pr, s.clone(), false);
            }
        }
    });
    web_sys::window()
        .ok_or("window unavailable")?
        .set_interval_with_callback_and_timeout_and_arguments_0(
            timer.as_ref().unchecked_ref(),
            30_000,
        )?;
    timer.forget();
    let p = panel.clone();
    let o = owner.clone();
    let r = repo.clone();
    let s = state.clone();
    let visible_document = document.clone();
    let visible_live = live.clone();
    let visibility = Closure::<dyn FnMut()>::new(move || {
        if !visible_document.hidden() {
            let _ = connect_live(
                &visible_live,
                p.clone(),
                o.clone(),
                r.clone(),
                pr,
                s.clone(),
            );
            request_refresh(p.clone(), o.clone(), r.clone(), pr, s.clone(), false);
        } else {
            visible_live.borrow_mut().take();
        }
    });
    document.add_event_listener_with_callback(
        "visibilitychange",
        visibility.as_ref().unchecked_ref(),
    )?;
    visibility.forget();
    if !document.hidden() {
        let _ = connect_live(
            &live,
            panel.clone(),
            owner.clone(),
            repo.clone(),
            pr,
            state.clone(),
        );
        request_refresh(panel, owner, repo, pr, state, false);
    }
    Ok(())
}
