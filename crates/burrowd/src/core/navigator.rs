//! Running the navigators (docs/NAVIGATOR.md): one per side, each a hidden
//! thread per day in `<data dir>/.burrow-navigator`, and the state their
//! windows show. What they are told and how their answers are read is in
//! `crate::navigator`.

use super::*;
use crate::navigator::{self as nav, Doc, Undo};
use proto::navigator::{NavChat, NavRequest, NavigatorState};

/// A side's navigator while the daemon runs.
#[derive(Default)]
pub(super) struct NavSide {
    /// Loaded from the store on first use.
    pub doc: Option<Doc>,
    /// What its turn is doing now ("burrow_read_thread …").
    pub activity: Option<String>,
    pub error: Option<String>,
    /// What each turn under way (and each message queued behind it) was told
    /// of: threads with their `updated_at`. Kept as seen once it went well.
    pub told: VecDeque<HashMap<ThreadId, i64>>,
    /// An update that goes on after this turn, with what had changed by then.
    pub update: Option<i64>,
    /// Connections showing it.
    pub watchers: usize,
}

/// Tools a navigator may use without asking: reading, and Burrow's own.
fn allowed_tool(tool: &str) -> bool {
    tool.contains("burrow_")
        || matches!(
            tool,
            "Read" | "Grep" | "Glob" | "LS" | "ToolSearch" | "TodoWrite" | "WebSearch" | "WebFetch"
        )
}

impl Daemon {
    /// The side a connection's navigator is of: its window's, else hobby.
    pub(super) fn nav_key(window: Option<bool>) -> bool {
        window.unwrap_or(false)
    }

    /// The side filter of navigator `work`'s threads: `None` without work
    /// windows (everything is one side then).
    fn nav_side(&self, work: bool) -> Option<bool> {
        self.0.cfg.access.windows().then_some(work)
    }

    fn nav_doc(&self, work: bool) -> Doc {
        let mut navs = self.0.nav.lock().unwrap();
        let side = navs.entry(work).or_default();
        if side.doc.is_none() {
            let loaded = match self.0.store.lock().unwrap().navigator(work) {
                Ok(Some(s)) => Doc::parse(&s),
                Ok(None) => Doc::default(),
                Err(e) => {
                    tracing::warn!("navigator: load: {e:#}");
                    Doc::default()
                }
            };
            side.doc = Some(loaded);
        }
        side.doc.clone().unwrap_or_default()
    }

    /// Changes navigator `work`'s document, keeps it, and sends its state.
    fn nav_change<T>(&self, work: bool, f: impl FnOnce(&mut Doc) -> T) -> T {
        let mut doc = self.nav_doc(work);
        let out = f(&mut doc);
        match serde_json::to_string(&doc) {
            Ok(s) => {
                if let Err(e) = self.0.store.lock().unwrap().save_navigator(work, &s) {
                    tracing::warn!("navigator: save: {e:#}");
                }
            }
            Err(e) => tracing::warn!("navigator: encode: {e:#}"),
        }
        self.0.nav.lock().unwrap().entry(work).or_default().doc = Some(doc);
        self.emit_navigator(work);
        out
    }

    fn nav_set(&self, work: bool, f: impl FnOnce(&mut NavSide)) {
        f(self.0.nav.lock().unwrap().entry(work).or_default());
    }

    /// When navigator `work` last heard of each thread, the turns under way
    /// included.
    fn nav_seen(&self, work: bool, doc: &Doc) -> HashMap<ThreadId, i64> {
        let mut seen = doc.seen.clone();
        if let Some(s) = self.0.nav.lock().unwrap().get(&work) {
            seen.extend(s.told.iter().flatten().map(|(id, at)| (id.clone(), *at)));
        }
        seen
    }

    /// What navigator `work`'s window shows.
    pub(super) fn navigator_state(&self, work: bool) -> NavigatorState {
        let doc = self.nav_doc(work);
        let side = self.nav_side(work);
        let now = now_ms();
        let today = nav::day_of(now);
        let (activity, error, updating) = {
            let navs = self.0.nav.lock().unwrap();
            let s = navs.get(&work);
            (
                s.and_then(|s| s.activity.clone()),
                s.and_then(|s| s.error.clone()),
                s.is_some_and(|s| s.update.is_some()),
            )
        };
        let seen = self.nav_seen(work, &doc);
        let st = self.0.st.lock().unwrap();
        let since = doc.since.unwrap_or(now - nav::BACKLOG_MS);
        let changed = nav::changed(&st.threads, &seen, since, side).len() as u32;
        let day = doc.today(&today);
        let thread = day.and_then(|d| st.threads.get(&d.thread));
        // Also between the turns of one update.
        let busy = thread.is_some_and(|t| t.state.is_busy() || !t.queued.is_empty() || updating);
        let (backend, model) = match thread {
            Some(t) if busy => (t.backend.clone(), t.model.clone().unwrap_or_default()),
            _ => {
                drop(st);
                let (b, m) = self.nav_agent(work);
                return NavigatorState {
                    work,
                    nodes: doc.nodes.clone(),
                    log: doc.log_view(),
                    chat: day.map(|d| d.chat.clone()).unwrap_or_default(),
                    busy: false,
                    activity: None,
                    error,
                    updated_at: doc.updated_at,
                    changed,
                    agent: agent_label(&b, &m),
                };
            }
        };
        NavigatorState {
            work,
            nodes: doc.nodes.clone(),
            log: doc.log_view(),
            chat: day.map(|d| d.chat.clone()).unwrap_or_default(),
            busy,
            activity: if busy { activity } else { None },
            error,
            updated_at: doc.updated_at,
            changed,
            agent: agent_label(&backend, &model),
        }
    }

    /// Sends navigator `work`'s state to the windows that show it.
    pub(super) fn emit_navigator(&self, work: bool) {
        let watched = self
            .0
            .nav
            .lock()
            .unwrap()
            .get(&work)
            .is_some_and(|s| s.watchers > 0);
        if watched {
            let state = self.navigator_state(work);
            self.emit(ServerEvent::Navigator { state });
        }
    }

    pub(super) fn nav_watch(&self, work: bool, on: bool) {
        self.nav_set(work, |s| {
            s.watchers = if on {
                s.watchers + 1
            } else {
                s.watchers.saturating_sub(1)
            }
        });
    }

    /// The navigator's agent or model setting changed: apply a model change
    /// to today's thread right away when it runs on the same agent, and
    /// refresh open navigator windows.
    pub(super) fn navigator_setting_changed(&self, work: bool) {
        let (backend, model) = self.nav_agent(work);
        if let Some(id) = self.nav_today_thread(work)
            && let Some(t) = self.thread(&id)
            && t.backend == backend
        {
            let want = (!model.is_empty()).then_some(model);
            if t.model != want {
                let _ = self.set_model(&id, want);
            }
        }
        self.emit_navigator(work);
    }

    /// The agent and model a new navigator session of `work` runs on: the
    /// settings, else Claude on [`proto::navigator::DEFAULT_MODEL`]; one
    /// that may run there and is installed.
    fn nav_agent(&self, work: bool) -> (String, String) {
        use proto::navigator as n;
        let (bk, mk) = if work {
            (n::WORK_BACKEND_SETTING, n::WORK_MODEL_SETTING)
        } else {
            (n::BACKEND_SETTING, n::MODEL_SETTING)
        };
        let access = &self.0.cfg.access;
        let mut backend = self.setting(bk);
        let ok = |b: &str| {
            backends::ALL.contains(&b)
                && self.offers(b)
                && (!access.windows() || access.may_run(b, work))
        };
        if !ok(&backend) {
            backend = if ok(backends::CLAUDE) {
                backends::CLAUDE.to_string()
            } else {
                self.default_backend_for(self.nav_side(work))
            };
        }
        let mut model = self.setting(mk);
        if model.is_empty() {
            model = if backend == backends::CLAUDE {
                n::DEFAULT_MODEL.to_string()
            } else {
                self.setting(backends::model_setting(&backend))
            };
        }
        (backend, model)
    }

    /// Carries out what a navigator window asks.
    pub(super) async fn navigator_request(
        &self,
        window: Option<bool>,
        req: NavRequest,
    ) -> ApiResult<()> {
        let work = Self::nav_key(window);
        match req {
            NavRequest::Undo { entry } => self.nav_undo(work, entry),
            NavRequest::Stop => {
                self.nav_set(work, |s| {
                    s.update = None;
                    // What is queued behind the running turn goes, too.
                    s.told.truncate(1);
                });
                let id = self.nav_today_thread(work);
                match id {
                    Some(id) => self.interrupt(&id),
                    None => Ok(()),
                }
            }
            NavRequest::Update => {
                self.nav_set(work, |s| s.update = Some(now_ms()));
                self.nav_send(work, None, None).await
            }
            NavRequest::Say { text } => {
                if text.trim().is_empty() {
                    return Err(ApiError::new(ErrorCode::BadRequest, "empty message"));
                }
                self.nav_send(work, Some(text), None).await
            }
            NavRequest::Place { thread } => self.nav_send(work, None, Some(thread)).await,
        }
    }

    /// Today's navigator thread of `work`, if it has one that still exists.
    fn nav_today_thread(&self, work: bool) -> Option<ThreadId> {
        let today = nav::day_of(now_ms());
        let id = self.nav_doc(work).today(&today)?.thread.clone();
        self.thread(&id).map(|_| id)
    }

    /// Sends navigator `work` what changed, with what the user says (`said`),
    /// or the thread to place (`place`, only that one); starts today's
    /// session first if there is none.
    async fn nav_send(
        &self,
        work: bool,
        said: Option<String>,
        place: Option<ThreadId>,
    ) -> ApiResult<()> {
        let doc = self.nav_doc(work);
        let now = now_ms();
        let today = nav::day_of(now);
        let side = self.nav_side(work);
        let since = doc.since.unwrap_or(now - nav::BACKLOG_MS);
        let seen = self.nav_seen(work, &doc);
        let mut changed: Vec<Thread> = {
            let st = self.0.st.lock().unwrap();
            match &place {
                Some(p) => st
                    .threads
                    .get(p)
                    .filter(|t| nav::visible(t, side))
                    .into_iter()
                    .cloned()
                    .collect(),
                None => nav::changed(&st.threads, &seen, since, side)
                    .into_iter()
                    .cloned()
                    .collect(),
            }
        };
        let rest = changed.len().saturating_sub(nav::DELTA_MAX);
        changed.truncate(nav::DELTA_MAX);
        let mut lines = Vec::new();
        for t in &changed {
            let ask = match self.read_view(t).await {
                Ok(view) => view
                    .iter()
                    .rev()
                    .find(|m| m.role == Role::User && m.kind == MessageKind::Text)
                    .map(|m| m.markdown.clone()),
                Err(_) => None,
            };
            let line = {
                let st = self.0.st.lock().unwrap();
                let topic_name = |id: &str| {
                    st.topics
                        .iter()
                        .find(|x| x.id == id)
                        .map(|x| x.name.clone())
                };
                nav::describe(
                    t,
                    &st.threads,
                    topic_name,
                    !seen.contains_key(&t.id),
                    ask.as_deref(),
                )
            };
            lines.push(line);
        }
        let (want_backend, want_model) = self.nav_agent(work);
        let mut text = String::new();
        let existing = self.nav_today_thread(work).filter(|id| {
            self.thread(id).is_some_and(|t| {
                // Switching agent starts a fresh session on the new one once
                // idle, with the primer carrying the graph and recent days.
                t.backend == want_backend || t.state.is_busy() || !t.queued.is_empty()
            })
        });
        // Also when Burrow was updated since and tells it something else.
        let rules = nav::rules();
        if existing.is_none() || doc.today(&today).is_some_and(|d| d.rules != rules) {
            text.push_str(&nav::primer(&doc, &today, now));
        }
        text.push_str(&nav::update_block(&lines, rest));
        let shown = match (&said, &place) {
            (Some(s), _) => {
                text.push('\n');
                text.push_str(s.trim());
                s.trim().to_string()
            }
            (None, Some(p)) => {
                let title = self
                    .thread(p)
                    .map(|t| nav::title_of(&t))
                    .unwrap_or_default();
                text.push_str(&format!(
                    "\nPlace the thread [{p}] \"{title}\" in the graph: read it, then put it on the node it works on (make one if needed)."
                ));
                format!("Place “{title}”")
            }
            (None, None) => {
                text.push_str("\nUpdate the graph with these changes.");
                if rest > 0 {
                    text.push_str(" The rest follows right after this turn: keep this reply to one line, the user reads the last one.");
                    format!("Update ({} threads, {rest} to go)", changed.len())
                } else {
                    "Update".to_string()
                }
            }
        };
        let told = changed
            .iter()
            .map(|t| (t.id.clone(), t.updated_at))
            .collect();
        self.nav_set(work, |s| {
            s.error = None;
            s.activity = Some("starting…".into());
            s.told.push_back(told);
        });
        let sent = match existing {
            Some(id) => {
                if let Some(t) = self.thread(&id)
                    && t.backend == want_backend
                {
                    let want = (!want_model.is_empty()).then_some(want_model.clone());
                    if t.model != want {
                        let _ = self.set_model(&id, want);
                    }
                }
                self.send_message(&id, &text, &[], false).await.map(|_| id)
            }
            None => {
                let dir = self.0.cfg.data_dir.join(proto::navigator::CWD_NAME);
                std::fs::create_dir_all(&dir).map_err(|e| {
                    ApiError::new(ErrorCode::Internal, format!("navigator folder: {e}"))
                })?;
                let opts = NewOptions {
                    permission_mode: (want_backend == backends::CLAUDE)
                        .then(|| "default".to_string()),
                    backend: Some(want_backend),
                    model: Some(want_model),
                    effort: None,
                    ultracode: false,
                    topic: None,
                    window: side,
                };
                let id = self
                    .new_session(&dir.to_string_lossy(), &text, &[], opts)
                    .await?;
                self.amend(&id, |t| {
                    t.title = Some(format!("Navigator {today}"));
                    t.title_source = TitleSource::User;
                });
                Ok(id)
            }
        };
        let id = match sent {
            Ok(id) => id,
            Err(e) => {
                self.nav_set(work, |s| {
                    s.error = Some(e.message.clone());
                    s.activity = None;
                    s.update = None;
                    s.told.pop_back();
                });
                self.emit_navigator(work);
                return Err(e);
            }
        };
        self.nav_change(work, |d| {
            match d.today_mut(&today) {
                Some(day) => {
                    day.thread = id.clone();
                    day.rules = rules;
                }
                None => d.days.push(nav::Day {
                    day: today.clone(),
                    thread: id.clone(),
                    rules,
                    ..nav::Day::default()
                }),
            }
            if let Some(day) = d.today_mut(&today) {
                day.chat.push(NavChat {
                    from: "user".into(),
                    text: shown,
                    at: now,
                });
            }
            d.updated_at = Some(now);
            d.since = Some(since);
        });
        Ok(())
    }

    /// Which side's navigator `id` is, if it is one.
    fn nav_of(&self, id: &str) -> Option<bool> {
        let t = self.thread(id)?;
        if !t.is_navigator() {
            return None;
        }
        let navs = self.0.nav.lock().unwrap();
        navs.iter()
            .find(|(_, s)| {
                s.doc
                    .as_ref()
                    .is_some_and(|d| d.days.iter().any(|day| day.thread == id))
            })
            .map(|(w, _)| *w)
            .or(Some(if self.0.cfg.access.windows() {
                t.work
            } else {
                false
            }))
    }

    /// A navigator's tool call started: its window says so.
    pub(super) fn navigator_activity(&self, id: &str, summary: &str) {
        if let Some(work) = self.nav_of(id) {
            let text = nav::excerpt(summary, 80);
            self.nav_set(work, |s| s.activity = Some(text));
            self.emit_navigator(work);
        }
    }

    /// A navigator asks permission for a tool: reading and Burrow's own
    /// tools are allowed, the rest refused (it organizes, it never acts).
    pub(super) fn navigator_permission(&self, id: &str, req: &PermissionRequest) -> bool {
        if self.nav_of(id).is_none() {
            return false;
        }
        let allow = allowed_tool(&req.tool) && !req.is_question;
        let message = (!allow).then(|| {
            if req.is_question {
                "Ask the user in your reply instead.".to_string()
            } else {
                "The navigator only reads and organizes: this tool isn't allowed.".to_string()
            }
        });
        if let Err(e) = self.answer_permission(id, &req.id, allow, None, message) {
            tracing::warn!(thread = %id, "navigator permission: {}", e.message);
        }
        true
    }

    /// A navigator's turn ended: its changes are applied and its reply
    /// goes in the chat, then the update goes on if there is more. When it
    /// went wrong or was stopped, what it was told of counts as unseen again.
    pub(super) async fn navigator_after_turn(&self, id: &str, failed: bool, stopped: bool) {
        let Some(work) = self.nav_of(id) else {
            return;
        };
        self.nav_set(work, |s| s.activity = None);
        let well = self.navigator_turn_done(work, id, failed).await && !stopped;
        let told = {
            let mut navs = self.0.nav.lock().unwrap();
            let s = navs.entry(work).or_default();
            if !well {
                s.update = None;
            }
            s.told.pop_front().unwrap_or_default()
        };
        if well {
            self.nav_change(work, |d| d.seen.extend(told));
            self.nav_go_on(work, id).await;
        } else {
            self.emit_navigator(work);
        }
    }

    /// Sends the next part of an update under way, unless the user's own
    /// message is waiting to go out (the update goes on after that one).
    async fn nav_go_on(&self, work: bool, id: &str) {
        let Some(until) = self.0.nav.lock().unwrap().entry(work).or_default().update else {
            return;
        };
        if self.thread(id).is_some_and(|t| !t.queued.is_empty()) {
            return;
        }
        let doc = self.nav_doc(work);
        let seen = self.nav_seen(work, &doc);
        // What changed while it ran waits for the next update.
        let more = {
            let st = self.0.st.lock().unwrap();
            let since = doc.since.unwrap_or(until);
            nav::changed(&st.threads, &seen, since, self.nav_side(work))
                .iter()
                .any(|t| t.updated_at <= until)
        };
        if !more {
            self.nav_set(work, |s| s.update = None);
            self.emit_navigator(work);
        } else if let Err(e) = self.nav_send_next(work).await {
            tracing::warn!("navigator: going on with the update: {}", e.message);
        }
    }

    /// Boxed: it starts a turn from the end of one, which the compiler can't
    /// type otherwise.
    fn nav_send_next(&self, work: bool) -> futures::future::BoxFuture<'_, ApiResult<()>> {
        Box::pin(self.nav_send(work, None, None))
    }

    /// Reads the reply of navigator `work`'s turn that ended in thread `id`
    /// and carries it out; whether that went well.
    async fn navigator_turn_done(&self, work: bool, id: &str, failed: bool) -> bool {
        let Some(t) = self.thread(id) else {
            return false;
        };
        if failed {
            let e = t.error.clone().unwrap_or_else(|| "The turn failed.".into());
            self.nav_set(work, |s| s.error = Some(e));
            return false;
        }
        let view = match self.read_view(&t).await {
            Ok(v) => v,
            Err(e) => {
                self.nav_set(work, |s| {
                    s.error = Some(format!("reading its reply: {e:#}"))
                });
                return false;
            }
        };
        let Some(turn) = view.iter().map(|m| m.turn).max() else {
            return false;
        };
        let reply = view
            .iter()
            .filter(|m| m.turn == turn && m.role == Role::Assistant && m.kind == MessageKind::Text)
            .map(|m| m.markdown.trim())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");
        let (text, changes) = nav::split_reply(&reply);
        let now = now_ms();
        let today = nav::day_of(now);
        let mut problem = None;
        let mut outside = Vec::new();
        if let Some(changes) = changes {
            match changes {
                Ok(c) => {
                    let side = self.nav_side(work);
                    let active: HashMap<ThreadId, i64> = {
                        let st = self.0.st.lock().unwrap();
                        st.threads
                            .values()
                            .filter(|t| nav::visible(t, side))
                            .map(|t| (t.id.clone(), t.updated_at))
                            .collect()
                    };
                    self.nav_change(work, |d| {
                        nav::apply_nodes(
                            &mut d.nodes,
                            &c.nodes,
                            &c.remove,
                            |t| active.get(t).copied(),
                            now,
                        );
                        if let Some(s) = c.day_summary.as_ref().filter(|s| !s.trim().is_empty())
                            && let Some(day) = d.today_mut(&today)
                        {
                            day.summary = s.trim().to_string();
                        }
                    });
                    outside.push(c);
                }
                Err(e) => problem = Some(format!("couldn't read its changes: {e}")),
            }
        }
        for c in outside {
            for f in &c.file {
                if let Err(e) = self.nav_file(work, &f.session, &f.topic) {
                    tracing::info!("navigator: file {}: {}", f.session, e.message);
                }
            }
            for r in &c.rename {
                if let Err(e) = self.nav_rename(work, &r.thread, &r.title) {
                    tracing::info!("navigator: rename {}: {}", r.thread, e.message);
                }
            }
        }
        self.nav_change(work, |d| {
            if let Some(day) = d.today_mut(&today)
                && !text.trim().is_empty()
            {
                day.chat.push(NavChat {
                    from: "navigator".into(),
                    text: text.clone(),
                    at: now,
                });
            }
        });
        let ok = problem.is_none();
        self.nav_set(work, |s| s.error = problem);
        ok
    }

    /// Files session `thread`'s tree under topic `name` (made if new), for
    /// navigator `work`.
    fn nav_file(&self, work: bool, thread: &str, name: &str) -> ApiResult<()> {
        let t = self
            .thread(thread)
            .filter(|t| nav::visible(t, self.nav_side(work)))
            .ok_or_else(|| ApiError::not_found("thread"))?;
        let root = self
            .thread(&t.tree_id)
            .ok_or_else(|| ApiError::not_found("thread"))?;
        let (backend, _) = self.nav_agent(work);
        let id = self.make_topic(name, Some(&backend), root.work)?;
        if root.topic.as_deref() == Some(id.as_str()) {
            return Ok(());
        }
        let topic = self
            .topics()
            .into_iter()
            .find(|x| x.id == id)
            .map(|x| x.name)
            .unwrap_or_else(|| name.to_string());
        self.file(&root.id, Some(id), true);
        self.nav_change(work, |d| {
            d.log(
                now_ms(),
                format!("Filed “{}” under {topic}", nav::title_of(&root)),
                Undo::Topic {
                    root: root.id.clone(),
                    topic: root.topic.clone(),
                },
            )
        });
        Ok(())
    }

    fn nav_rename(&self, work: bool, thread: &str, title: &str) -> ApiResult<()> {
        let title = title.trim();
        if title.is_empty() {
            return Err(ApiError::new(ErrorCode::BadRequest, "empty title"));
        }
        let t = self
            .thread(thread)
            .filter(|t| nav::visible(t, self.nav_side(work)))
            .ok_or_else(|| ApiError::not_found("thread"))?;
        if t.title.as_deref() == Some(title) {
            return Ok(());
        }
        let before = nav::title_of(&t);
        self.amend(thread, |x| {
            x.title = Some(title.to_string());
            x.title_source = TitleSource::Generated;
        });
        self.nav_change(work, |d| {
            d.log(
                now_ms(),
                format!("Renamed “{before}” to “{title}”"),
                Undo::Title {
                    thread: t.id.clone(),
                    title: t.title.clone(),
                    source: t.title_source.as_str().to_string(),
                },
            )
        });
        Ok(())
    }

    fn nav_undo(&self, work: bool, entry: i64) -> ApiResult<()> {
        let doc = self.nav_doc(work);
        let e = doc
            .log
            .iter()
            .find(|e| e.id == entry && !e.undone)
            .cloned()
            .ok_or_else(|| ApiError::not_found("log entry"))?;
        match &e.undo {
            Undo::Topic { root, topic } => {
                let topic = topic
                    .clone()
                    .filter(|id| self.topics().iter().any(|t| t.id == *id));
                self.file(root, topic, true);
            }
            Undo::Title {
                thread,
                title,
                source,
            } => {
                let source = TitleSource::parse(source);
                self.amend(thread, |t| {
                    t.title = title.clone();
                    t.title_source = source;
                })
                .ok_or_else(|| ApiError::not_found("thread"))?;
            }
        }
        self.nav_change(work, |d| {
            if let Some(x) = d.log.iter_mut().find(|x| x.id == entry) {
                x.undone = true;
            }
        });
        Ok(())
    }
}

fn agent_label(backend: &str, model: &str) -> String {
    if model.is_empty() {
        backends::label(backend).to_string()
    } else {
        format!("{} · {model}", backends::label(backend))
    }
}
