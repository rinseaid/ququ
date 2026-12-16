use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};
use uiququ_model::{QueueItem, TrainStatus};
use wasm_bindgen::{prelude::*, JsCast};
use wasm_bindgen_futures::{spawn_local, JsFuture};
use web_sys::{Document, DomParser, Element, MessageEvent, Response, SupportedType, WebSocket};

#[derive(Clone, PartialEq)]
enum Snapshot {
    Available(Vec<QueueItem>),
    Unavailable,
}

#[derive(Default)]
struct RefreshState {
    queue: Cell<RefreshQueue>,
    last: RefCell<Option<Snapshot>>,
}

#[derive(Clone)]
struct Repository {
    owner: String,
    name: String,
}
impl Repository {
    fn status_path(&self) -> String {
        format!("/uiququ/api/{}/{}", self.owner, self.name)
    }
    fn events_url(&self, protocol: &str, host: &str) -> String {
        let scheme = if protocol == "https:" { "wss" } else { "ws" };
        format!("{scheme}://{host}{}/events", self.status_path())
    }
    fn pull_path(&self, number: u64) -> String {
        format!("/{}/{}/pulls/{number}", self.owner, self.name)
    }
}

#[derive(Clone)]
struct PanelContext {
    panel: Element,
    repository: Repository,
    pull_request: Option<u64>,
    refresh: Rc<RefreshState>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RefreshReason {
    Automatic,
    Manual,
}

impl RefreshReason {
    fn coalesce(self, pending: Option<Self>) -> Self {
        pending
            .filter(|reason| *reason == Self::Manual)
            .unwrap_or(self)
    }
}

#[derive(Clone, Copy, Default)]
enum RefreshQueue {
    #[default]
    Idle,
    Running {
        pending: Option<RefreshReason>,
    },
}

impl RefreshState {
    fn needs_poll(&self, connected: bool) -> bool {
        !connected || matches!(*self.last.borrow(), Some(Snapshot::Unavailable))
    }

    fn request(&self, reason: RefreshReason) -> bool {
        match self.queue.get() {
            RefreshQueue::Idle => {
                self.queue.set(RefreshQueue::Running { pending: None });
                true
            }
            RefreshQueue::Running { pending } => {
                self.queue.set(RefreshQueue::Running {
                    pending: Some(reason.coalesce(pending)),
                });
                false
            }
        }
    }

    fn complete(&self) -> Option<RefreshReason> {
        match self.queue.replace(RefreshQueue::Idle) {
            RefreshQueue::Running {
                pending: Some(reason),
            } => {
                self.queue.set(RefreshQueue::Running { pending: None });
                Some(reason)
            }
            _ => None,
        }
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

fn connect_live(live: &RefCell<Option<LiveSocket>>, context: PanelContext) -> Result<(), JsValue> {
    if live
        .borrow()
        .as_ref()
        .is_some_and(|s| s.socket.ready_state() <= WebSocket::OPEN)
    {
        return Ok(());
    }
    live.borrow_mut().take();
    let location = web_sys::window().ok_or("window unavailable")?.location();
    let url = context
        .repository
        .events_url(&location.protocol()?, &location.host()?);
    let socket = WebSocket::new(&url)?;
    let handler = Closure::<dyn FnMut(MessageEvent)>::new(move |event: MessageEvent| {
        if event.data().as_string().as_deref() == Some("changed") {
            request_refresh(context.clone(), RefreshReason::Automatic);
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

fn status_details(status: TrainStatus) -> (&'static str, &'static str) {
    match status {
        TrainStatus::Building => ("Preparing", "active"),
        TrainStatus::Testing => ("Testing", "active"),
        TrainStatus::Passed => ("Passed", "passed"),
        TrainStatus::Failed => ("Failed", "failed"),
        TrainStatus::Queued => ("Waiting", "waiting"),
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

async fn fetch_snapshot(repository: &Repository) -> Result<Vec<QueueItem>, JsValue> {
    let window = web_sys::window().ok_or("window unavailable")?;
    let url = repository.status_path();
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

struct Renderer<'a> {
    document: Document,
    body: Element,
    repository: &'a Repository,
    pull_request: Option<u64>,
}

impl Renderer<'_> {
    fn row(&self, item: &QueueItem) -> Result<(), JsValue> {
        let row = self.document.create_element("div")?;
        let current = self.pull_request == Some(item.pull_request);
        row.set_class_name(if current {
            "uiququ-row current"
        } else {
            "uiququ-row"
        });
        let (label, indicator) = status_details(item.status);
        self.append_indicator(&row, indicator)?;
        self.append_pull_link(&row, item.pull_request)?;
        let status = match item.position {
            Some(n) => format!(" · Car {n} · {label}"),
            None => format!(" · {label}"),
        };
        row.append_child(&self.document.create_text_node(&status))?;
        if current {
            let marker = node(&self.document, "span", "This pull request")?;
            marker.set_class_name("uiququ-current-label");
            row.append_child(&marker)?;
        }
        self.body.append_child(&row)?;
        Ok(())
    }

    fn append_indicator(&self, row: &Element, indicator: &str) -> Result<(), JsValue> {
        let dot = self.document.create_element("span")?;
        dot.set_class_name(&format!("uiququ-dot {indicator}"));
        dot.set_attribute("aria-hidden", "true")?;
        row.append_child(&dot)?;
        Ok(())
    }

    fn append_pull_link(&self, row: &Element, number: u64) -> Result<(), JsValue> {
        let link = node(&self.document, "a", &format!("#{number}"))?;
        let url = self.repository.pull_path(number);
        link.set_attribute("href", &url)?;
        row.append_child(&link)?;
        spawn_local(async move {
            let _ = load_title(link, url, number).await;
        });
        Ok(())
    }

    fn items(&self, items: &[QueueItem]) -> Result<(), JsValue> {
        if items.is_empty() {
            self.body
                .append_child(&node(&self.document, "p", "The merge train is empty.")?.into())?;
        }
        if let Some(current) = self.pull_request {
            if !items.is_empty() && !items.iter().any(|item| item.pull_request == current) {
                self.body.append_child(
                    &node(
                        &self.document,
                        "p",
                        "This pull request is not in the train.",
                    )?
                    .into(),
                )?;
            }
        }
        for item in items {
            self.row(item)?;
        }
        Ok(())
    }

    fn render(&self, snapshot: &Snapshot) -> Result<(), JsValue> {
        self.body.set_text_content(None);
        match snapshot {
            Snapshot::Unavailable => {
                self.body.append_child(
                    &node(
                        &self.document,
                        "p",
                        "Merge train status unavailable. Try refreshing.",
                    )?
                    .into(),
                )?;
            }
            Snapshot::Available(items) => self.items(items)?,
        }
        Ok(())
    }
}

async fn refresh(context: &PanelContext, reason: RefreshReason) -> Result<(), JsValue> {
    let document = web_sys::window()
        .ok_or("window unavailable")?
        .document()
        .ok_or("document unavailable")?;
    let body = context
        .panel
        .query_selector(".uiququ-body")?
        .ok_or("panel unavailable")?;
    if context.refresh.last.borrow().is_none() {
        body.set_text_content(Some("Loading merge train…"));
    }
    let snapshot = match fetch_snapshot(&context.repository).await {
        Ok(items) => Snapshot::Available(items),
        Err(_) => Snapshot::Unavailable,
    };
    if reason == RefreshReason::Automatic
        && context.refresh.last.borrow().as_ref() == Some(&snapshot)
    {
        return Ok(());
    }
    Renderer {
        document,
        body,
        repository: &context.repository,
        pull_request: context.pull_request,
    }
    .render(&snapshot)?;
    *context.refresh.last.borrow_mut() = Some(snapshot);
    Ok(())
}

fn request_refresh(context: PanelContext, reason: RefreshReason) {
    if context.refresh.request(reason) {
        spawn_local(async move {
            let mut reason = reason;
            loop {
                let _ = refresh(&context, reason).await;
                let Some(next) = context.refresh.complete() else {
                    break;
                };
                reason = next;
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::{
        status_details,
        RefreshReason::{Automatic, Manual},
        RefreshState, Repository, TrainStatus,
    };
    #[test]
    fn processing_states_are_animated_and_other_states_are_distinct() {
        assert_eq!(
            status_details(TrainStatus::Building),
            ("Preparing", "active")
        );
        assert_eq!(status_details(TrainStatus::Testing), ("Testing", "active"));
        assert_eq!(status_details(TrainStatus::Queued), ("Waiting", "waiting"));
        assert_eq!(status_details(TrainStatus::Failed), ("Failed", "failed"));
    }

    #[test]
    fn refreshes_arriving_during_a_fetch_coalesce_without_losing_manual_refresh() {
        let state = RefreshState::default();
        assert!(state.request(Automatic));
        assert!(!state.request(Automatic));
        assert!(!state.request(Manual));
        assert!(!state.request(Automatic));
        assert_eq!(state.complete(), Some(Manual));
        assert!(!state.request(Automatic));
        assert_eq!(state.complete(), Some(Automatic));
        assert_eq!(state.complete(), None);
        assert!(state.request(Automatic));
    }

    #[test]
    fn open_socket_does_not_suppress_recovery_after_a_failed_fetch() {
        let state = RefreshState::default();
        state.last.replace(Some(super::Snapshot::Unavailable));
        assert!(state.needs_poll(true));
        state.last.replace(Some(super::Snapshot::Available(vec![])));
        assert!(!state.needs_poll(true));
        assert!(state.needs_poll(false));
    }

    #[test]
    fn repository_paths_keep_owner_repo_and_pull_request_together() {
        let repository = Repository {
            owner: "owner".into(),
            name: "project".into(),
        };
        assert_eq!(repository.status_path(), "/uiququ/api/owner/project");
        assert_eq!(
            repository.events_url("https:", "forge.example"),
            "wss://forge.example/uiququ/api/owner/project/events"
        );
        assert_eq!(
            repository.events_url("http:", "localhost:3000"),
            "ws://localhost:3000/uiququ/api/owner/project/events"
        );
        assert_eq!(repository.pull_path(42), "/owner/project/pulls/42");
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
    place_panel(&document, &panel, pr.is_some())?;
    let button = panel
        .query_selector("button")?
        .ok_or("missing refresh button")?;
    let context = PanelContext {
        panel,
        repository: Repository { owner, name: repo },
        pull_request: pr,
        refresh: Rc::new(RefreshState::default()),
    };
    bind_refresh_button(button, context.clone())?;
    let updates = Rc::new(LiveUpdates {
        document,
        connection: RefCell::new(None),
        context,
    });
    updates.install_polling()?;
    updates.watch_visibility()?;
    updates.refresh_if_visible();
    Ok(())
}

fn place_panel(document: &Document, panel: &Element, pull_request: bool) -> Result<(), JsValue> {
    if pull_request {
        if let Some(target) =
            document.query_selector(".timeline-item.comment.merge.box > .content")?
        {
            target.append_child(panel)?;
        } else if let Some(target) = document.query_selector(".issue-content-left .ui.timeline")? {
            target.append_child(panel)?;
        }
    } else if let Some(target) = document.query_selector(".list-header")? {
        if let Some(parent) = target.parent_node() {
            parent.insert_before(panel, Some(&target))?;
        }
    }
    Ok(())
}

fn bind_refresh_button(button: Element, context: PanelContext) -> Result<(), JsValue> {
    let handler = Closure::<dyn FnMut()>::new(move || {
        request_refresh(context.clone(), RefreshReason::Manual);
    });
    button.add_event_listener_with_callback("click", handler.as_ref().unchecked_ref())?;
    handler.forget();
    Ok(())
}

struct LiveUpdates {
    document: Document,
    connection: RefCell<Option<LiveSocket>>,
    context: PanelContext,
}

impl LiveUpdates {
    fn refresh_if_visible(&self) {
        if self.document.hidden() {
            self.connection.borrow_mut().take();
        } else {
            self.reconnect_and_refresh();
        }
    }

    fn reconnect_and_refresh(&self) {
        let _ = connect_live(&self.connection, self.context.clone());
        request_refresh(self.context.clone(), RefreshReason::Automatic);
    }

    fn install_polling(self: &Rc<Self>) -> Result<(), JsValue> {
        let updates = self.clone();
        let timer = Closure::<dyn FnMut()>::new(move || {
            let connected = updates
                .connection
                .borrow()
                .as_ref()
                .is_some_and(|s| s.socket.ready_state() == WebSocket::OPEN);
            if !updates.document.hidden() && updates.context.refresh.needs_poll(connected) {
                updates.reconnect_and_refresh();
            }
        });
        web_sys::window()
            .ok_or("window unavailable")?
            .set_interval_with_callback_and_timeout_and_arguments_0(
                timer.as_ref().unchecked_ref(),
                30_000,
            )?;
        timer.forget();
        Ok(())
    }

    fn watch_visibility(self: &Rc<Self>) -> Result<(), JsValue> {
        let updates = self.clone();
        let visibility = Closure::<dyn FnMut()>::new(move || updates.refresh_if_visible());
        self.document.add_event_listener_with_callback(
            "visibilitychange",
            visibility.as_ref().unchecked_ref(),
        )?;
        visibility.forget();
        Ok(())
    }
}
