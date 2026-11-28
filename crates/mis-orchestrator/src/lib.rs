//! Headless orchestrator: tracks workers, queues tasks, assigns them to idle
//! workers with a matching harness, and fans agent events out to clients.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, FromRequest, Path, Query as Params, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::StreamExt;
use mis_types::*;
use tokio::net::TcpListener;
use tokio::sync::{broadcast, mpsc, oneshot};

/// `0.1.0+abc1234`, with `-dirty` when built from uncommitted changes.
pub const VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), "+", env!("MIS_GIT_REV"));

pub mod access;
pub mod access_gate;
pub mod app_access;
pub mod app_grant;
pub mod app_tasks;
pub mod apps;
pub mod apps_http;
pub mod backups;
pub mod boards;
pub mod capture;
pub mod config;
pub mod doctor;
pub mod drafts;
pub mod email;
pub mod evidence;
pub mod feedback;
pub mod file_suggest;
pub mod filing;
pub mod images;
pub mod ledger;
pub mod note;
pub mod notes;
pub mod notes_view;
pub mod plan;
pub mod project_tasks;
pub mod projects;
pub mod push;
pub mod records;
pub mod records_db;
pub mod routine;
pub mod routine_tasks;
pub mod scope;
pub mod self_update;
pub mod service;
pub mod settings;
pub mod store;
pub mod summary;
pub mod tools;
pub mod transfer;

/// A stuck planner (auth prompt, network stall) fails the task instead of
/// leaving it in Planning forever.
const PLANNER_TIMEOUT: Duration = Duration::from_secs(90);
const SUMMARY_TIMEOUT: Duration = Duration::from_secs(60);
/// Failed suggestion calls in a row that end a pass: likely offline or logged out.
const SUGGEST_FAILURES: usize = 2;
/// How often the ledger is saved (only files that changed are written).
const SAVE_EVERY: Duration = Duration::from_secs(1);
/// How often tasks past `ledger::persist::KEEP_MS` are forgotten.
const FORGET_EVERY: Duration = Duration::from_secs(3600);
/// How long a worker may take to answer an `OrchMsg::Query`.
const QUERY_TIMEOUT: Duration = Duration::from_secs(10);
/// How often routine files are re-read and due ones started.
pub const ROUTINE_EVERY: Duration = Duration::from_secs(30);
/// Largest frame a worker may send: a compare's two images, base64, plus slack.
const WORKER_FRAME: usize = 2 * mis_types::evidence::MAX_FILE_BYTES.div_ceil(3) * 4 + (1 << 20);
/// Largest draft proposal: two screenshots, base64, plus room for the other fields.
const DRAFT_BODY: usize = 2 * MAX_DRAFT_IMAGE_BYTES.div_ceil(3) * 4 + (1 << 20);
/// Largest `/api/capture` body: its images plus room for the other fields.
const CAPTURE_BODY: usize = MAX_IMAGES * MAX_IMAGE_BYTES + (1 << 20);

use access::Identity;
use access_gate::{AccessGate, JWT_HEADER};
use ledger::{ConnId, Effect, Ledger, NotCancelled};
use mis_agent::Agent;
use scope::{Route, Scope};

/// A query's connection, and who waits for its answer.
type Waiting = (ConnId, oneshot::Sender<Answer>);

#[derive(Clone)]
pub struct App {
    ledger: Arc<Mutex<Ledger>>,
    conns: Arc<Mutex<HashMap<ConnId, mpsc::UnboundedSender<OrchMsg>>>>,
    next_conn: Arc<AtomicU64>,
    /// Queries awaiting a worker's `Answer`, by request id.
    queries: Arc<Mutex<HashMap<uuid::Uuid, Waiting>>>,
    query_timeout: Duration,
    events: broadcast::Sender<ServerMsg>,
    token: Option<String>,
    /// Tokens that may look (status, transcripts, MCP) but not act.
    read_tokens: Vec<String>,
    /// Access identities let in (any case); empty: any the Access app admits.
    access_subjects: Vec<String>,
    /// Tokens that may only `POST /api/capture`.
    capture_tokens: Vec<String>,
    /// Browser `Origin`s permitted to connect; requests without `Origin` are always let through.
    allowed_origins: Vec<String>,
    /// How long a disconnected worker may be gone before its tasks are failed.
    grace: Duration,
    /// Chooses a harness and rewrites the prompt for tasks submitted without one.
    /// None: such tasks run unplanned, on `plan::unplanned_harness`.
    planner: Option<Arc<dyn Agent>>,
    /// Bounds concurrent planner processes; tasks wait in Planning.
    planner_slots: Arc<tokio::sync::Semaphore>,
    /// Summarizes finished tasks. None: they keep the agent's own summary.
    summarizer: Option<Arc<dyn Agent>>,
    /// Bounds concurrent summarizer processes, apart from the planner's.
    summary_slots: Arc<tokio::sync::Semaphore>,
    /// Drafts worker purpose notes (the planner's model, free text). None: no suggestions.
    drafter: Option<Arc<dyn Agent>>,
    /// Suggests where inbox notes go ([`file_suggest`]). None: no suggestions.
    suggester: Option<Arc<dyn Agent>>,
    /// Notes the suggestion pass under way has still to ask about; empty between passes.
    suggesting: Arc<Mutex<std::collections::BTreeSet<String>>>,
    /// A worker silent (no Hello/Stats) this long is treated as disconnected.
    stale_after: Duration,
    /// How often to check for silent workers.
    tick_every: Duration,
    /// How often to ping each client socket, so proxies don't close it as idle.
    ping_every: Duration,
    /// Origin of the ledger's monotonic `now`.
    started: Instant,
    /// Cloudflare Access in front: remote requests need its JWT.
    access: Option<Arc<AccessGate>>,
    /// Web Push to subscribed browsers. None: notifications are off.
    push: Option<Arc<push::Push>>,
    /// Uploaded images. None: attachments are off.
    images: Option<Arc<images::Images>>,
    /// Files agents attach as evidence. None: they are refused.
    evidence: Option<Arc<evidence::Store>>,
    /// Where captures are kept. None: they are refused.
    captures: Option<Arc<capture::Inbox>>,
    /// Publishes captures to the notes repo. None: off.
    notes: Option<Arc<notes::Notes>>,
    /// Where the ledger and settings are saved. None: task history is lost on restart.
    ledger_dir: Option<std::path::PathBuf>,
    /// Open once serving, until shut down.
    store: Arc<Mutex<Option<store::Store>>>,
    /// Where this version's release builds are published, for workers to follow. None: nowhere.
    channel: Option<Channel>,
    /// Holds routine files (`*.md`). None: no routines.
    routines_dir: Option<std::path::PathBuf>,
    /// How often routine files are re-read and due ones started.
    routine_every: Duration,
    /// Clients watching live sessions (`ClientMsg::WatchSessions`); none: no diffing.
    watchers: Arc<AtomicUsize>,
    /// Published apps. None: publishing is off.
    apps: Option<Arc<apps::Apps>>,
    /// This machine's hostname: app tasks default to a worker reporting it. Empty: none does.
    host: String,
    /// Apps' boards of references. None: boards are off.
    boards: Option<Arc<boards::Boards>>,
    /// Held while a task's token creates its app or writes its routine, so a thread makes
    /// only one.
    creating: Arc<tokio::sync::Mutex<()>>,
    /// Held while a board is sent, so what's new on it goes to one task.
    sending: Arc<tokio::sync::Mutex<()>>,
    /// Held by each draft proposal and decision: a publish's merge-then-activate isn't
    /// overtaken by a replacement or a discard.
    drafting: Arc<tokio::sync::Mutex<()>>,
    /// Held by each owner's send or dismiss of waiting feedback, so none goes twice.
    deciding_feedback: Arc<tokio::sync::Mutex<()>>,
}

impl App {
    /// `token`, if set, must be presented as `Authorization: Bearer <token>`.
    pub fn new(token: Option<String>) -> Self {
        Self {
            ledger: Default::default(),
            conns: Default::default(),
            next_conn: Default::default(),
            queries: Default::default(),
            query_timeout: QUERY_TIMEOUT,
            events: broadcast::channel(256).0,
            token,
            read_tokens: Vec::new(),
            access_subjects: Vec::new(),
            capture_tokens: Vec::new(),
            allowed_origins: Vec::new(),
            grace: Duration::from_secs(60),
            planner: None,
            planner_slots: Arc::new(tokio::sync::Semaphore::new(2)),
            summarizer: None,
            summary_slots: Arc::new(tokio::sync::Semaphore::new(1)),
            drafter: None,
            suggester: None,
            suggesting: Default::default(),
            // Two missed beats plus slack for network jitter.
            stale_after: 2 * STATS_INTERVAL + Duration::from_secs(5),
            tick_every: Duration::from_secs(5),
            // Cloudflare closes sockets idle for ~100s.
            ping_every: Duration::from_secs(25),
            started: Instant::now(),
            access: None,
            push: None,
            images: None,
            evidence: None,
            captures: None,
            notes: None,
            ledger_dir: None,
            store: Default::default(),
            channel: None,
            routines_dir: None,
            routine_every: ROUTINE_EVERY,
            watchers: Default::default(),
            apps: None,
            host: String::new(),
            boards: None,
            creating: Default::default(),
            sending: Default::default(),
            drafting: Default::default(),
            deciding_feedback: Default::default(),
        }
    }

    /// Monotonic time for the ledger, which never reads the clock itself.
    fn now(&self) -> Duration {
        self.started.elapsed()
    }

    pub fn with_grace(mut self, grace: Duration) -> Self {
        self.grace = grace;
        self
    }

    /// Override heartbeat timing (tests use short values).
    pub fn with_liveness(mut self, stale_after: Duration, tick_every: Duration) -> Self {
        self.stale_after = stale_after;
        self.tick_every = tick_every;
        self
    }

    /// Override the client ping interval (tests use short values).
    pub fn with_ping_every(mut self, every: Duration) -> Self {
        self.ping_every = every;
        self
    }

    /// Override how long workers may take to answer queries (tests use short values).
    pub fn with_query_timeout(mut self, timeout: Duration) -> Self {
        self.query_timeout = timeout;
        self
    }

    /// Also accept these tokens, read-only. Only meaningful with a full token.
    pub fn with_read_tokens(mut self, tokens: Vec<String>) -> Self {
        self.read_tokens = tokens;
        self
    }

    /// Also accept these tokens for `POST /api/capture` only. Only meaningful with a full token.
    pub fn with_capture_tokens(mut self, tokens: Vec<String>) -> Self {
        self.capture_tokens = tokens;
        self
    }

    /// Allow browser pages from these origins (already normalised, see [`normalize_origins`]).
    pub fn with_allowed_origins(mut self, origins: Vec<String>) -> Self {
        self.allowed_origins = origins;
        self
    }

    /// Require a valid Cloudflare Access JWT on non-local requests.
    pub fn with_access(mut self, gate: AccessGate) -> Self {
        self.access = Some(Arc::new(gate));
        self
    }

    /// Only these Access identities (emails, service token client ids) get in;
    /// others are refused as if they had no JWT. Empty: any the Access app admits.
    pub fn with_access_subjects(mut self, subjects: Vec<String>) -> Self {
        self.access_subjects = subjects;
        self
    }

    /// Notify subscribed browsers when a task needs the user.
    pub fn with_push(mut self, push: push::Push) -> Self {
        self.push = Some(Arc::new(push));
        self
    }

    /// Accept image uploads and attach them to tasks.
    /// Tell workers this version's builds are published on `channel`, so they can switch to it.
    pub fn with_channel(mut self, channel: Option<Channel>) -> Self {
        self.channel = channel;
        self
    }

    pub fn with_images(mut self, images: images::Images) -> Self {
        self.images = Some(Arc::new(images));
        self
    }

    /// Accept, list and activate published apps.
    pub fn with_apps(mut self, apps: Arc<apps::Apps>) -> Self {
        self.apps = Some(apps);
        self
    }

    /// This machine is `host`, as its worker names it (see `app_tasks::machine`).
    pub fn with_host(mut self, host: String) -> Self {
        self.host = host;
        self
    }

    /// Keep apps' boards of references.
    pub fn with_boards(mut self, boards: boards::Boards) -> Self {
        self.boards = Some(Arc::new(boards));
        self
    }

    /// Keep and serve the files agents attach as evidence.
    pub fn with_evidence(mut self, store: evidence::Store) -> Self {
        self.evidence = Some(Arc::new(store));
        self
    }

    /// Keep captures in `inbox`.
    pub fn with_captures(mut self, inbox: capture::Inbox) -> Self {
        self.captures = Some(Arc::new(inbox));
        self
    }

    /// Publish captures to the notes repo with `notes`.
    pub fn with_notes(mut self, notes: notes::Notes) -> Self {
        self.notes = Some(Arc::new(notes));
        self
    }

    /// Save the ledger in `dir` and restore it from there when serving starts.
    pub fn with_ledger_dir(mut self, dir: std::path::PathBuf) -> Self {
        self.ledger_dir = Some(dir);
        self
    }

    /// Run the routines defined in `dir`, checking every `every`.
    pub fn with_routines(mut self, dir: std::path::PathBuf, every: Duration) -> Self {
        self.routines_dir = Some(dir);
        self.routine_every = every;
        self
    }

    pub fn with_planner(mut self, planner: Arc<dyn Agent>) -> Self {
        self.planner = Some(planner);
        self
    }

    pub fn with_summarizer(mut self, summarizer: Arc<dyn Agent>) -> Self {
        self.summarizer = Some(summarizer);
        self
    }

    pub fn with_drafter(mut self, drafter: Arc<dyn Agent>) -> Self {
        self.drafter = Some(drafter);
        self
    }

    /// Suggest where inbox notes go after each publisher run (with notes on).
    pub fn with_suggester(mut self, suggester: Arc<dyn Agent>) -> Self {
        self.suggester = Some(suggester);
        self
    }

    /// Saved settings (beside the ledger); the defaults without a state dir. Err: unreadable.
    fn settings(&self) -> Result<mis_types::Settings, String> {
        match &self.ledger_dir {
            Some(dir) => settings::load(dir).map_err(|e| format!("{}: {e}", settings::FILE)),
            None => Ok(Default::default()),
        }
    }

    /// The locked ledger, told the wall-clock time for whatever happens next.
    fn ledger(&self) -> std::sync::MutexGuard<'_, Ledger> {
        let mut l = self.ledger.lock().unwrap();
        l.now_ms = unix_ms();
        l
    }

    /// Run a ledger transition under the lock, then perform its effects outside it.
    /// Tasks a restart would interrupt.
    pub fn running(&self) -> usize {
        self.ledger().running()
    }

    /// Show `update` to clients (the page's update chip).
    pub fn report_update(&self, update: Update) {
        self.transition(|l| match l.set_update(update) {
            Ok(effects) => ((), effects),
            Err(why) => {
                tracing::warn!("update status: {why}");
                ((), vec![])
            }
        })
    }

    fn transition<R>(&self, f: impl FnOnce(&mut Ledger) -> (R, Vec<Effect>)) -> R {
        let (r, effects) = f(&mut self.ledger());
        self.apply(effects);
        r
    }

    fn apply(&self, effects: Vec<Effect>) {
        // Save who runs what before telling the worker, so a crash can't hand
        // the task to another worker on restart.
        if effects.iter().any(|e| matches!(e, Effect::Assign { .. })) {
            self.save();
        }
        for e in effects {
            match e {
                Effect::Send { conn, msg } => {
                    if let Some(tx) = self.conns.lock().unwrap().get(&conn) {
                        let _ = tx.send(msg);
                    }
                }
                Effect::Assign {
                    conn,
                    task,
                    images,
                    token,
                } => {
                    let (images, files) = match (&self.images, images.is_empty()) {
                        (Some(store), false) => store.files(&images),
                        _ => (vec![], vec![]),
                    };
                    if let Some(tx) = self.conns.lock().unwrap().get(&conn) {
                        let _ = tx.send(OrchMsg::Assign {
                            task,
                            images,
                            files,
                            token,
                        });
                    }
                }
                Effect::Broadcast(msg) => {
                    // Every way a task ends says so to clients: its feedback hears it too.
                    let ended = match &msg {
                        ServerMsg::Event { task, event, .. } => match event {
                            AgentEvent::Finished { ok: true, .. } => {
                                Some((*task, TaskStatus::Done))
                            }
                            AgentEvent::Finished { ok: false, .. } => {
                                Some((*task, TaskStatus::Failed))
                            }
                            AgentEvent::Cancelled => Some((*task, TaskStatus::Cancelled)),
                            _ => None,
                        },
                        _ => None,
                    };
                    if let (Some((task, status)), true) = (ended, self.apps.is_some()) {
                        let app = self.clone();
                        tokio::spawn(async move { app.feedback_ended(task, status).await });
                    }
                    let _ = self.events.send(msg);
                }
                Effect::AdvanceReview { id, after } => {
                    let app = self.clone();
                    tokio::spawn(async move { app.advance_review(id, after).await });
                }
                Effect::ReviewDone { review } => {
                    let app = self.clone();
                    tokio::spawn(async move { app.review_done(review).await });
                }
                Effect::StartGrace { wid, generation } => {
                    let app = self.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(app.grace).await;
                        let effects = app.ledger().expire(wid, generation);
                        app.apply(effects);
                    });
                }
                Effect::Plan { task, prompt } => {
                    let app = self.clone();
                    tokio::spawn(async move { app.run_planner(task, prompt).await });
                }
                Effect::SuggestPurpose { worker, prompt } => {
                    if let Some(agent) = self.drafter.clone() {
                        let app = self.clone();
                        tokio::spawn(async move { app.run_drafter(agent, worker, prompt).await });
                    }
                }
                Effect::Summarize { task, prompt } => {
                    if let Some(agent) = self.summarizer.clone() {
                        let app = self.clone();
                        tokio::spawn(async move { app.run_summarizer(agent, task, prompt).await });
                    }
                }
                // Dropping the sender ends that socket's `worker_conn` loop.
                Effect::Close { conn } => {
                    self.conns.lock().unwrap().remove(&conn);
                }
                Effect::Notify {
                    task,
                    title,
                    body,
                    urgent,
                } => {
                    if let Some(push) = self.push.clone() {
                        let opens = push::Opens::Task(task);
                        tokio::spawn(async move { push.send(opens, &title, &body, urgent).await });
                    }
                }
                Effect::NotifySession {
                    worker,
                    harness,
                    id,
                    title,
                    body,
                    urgent,
                } => {
                    if let Some(push) = self.push.clone() {
                        tokio::spawn(async move {
                            let (harness, id) = (&harness, &id);
                            let opens = push::Opens::Session {
                                worker,
                                harness,
                                id,
                            };
                            push.send(opens, &title, &body, urgent).await
                        });
                    }
                }
            }
        }
        // Any transition may change the sessions view (a report, a worker leaving, a
        // message's task moving on): diffed only while someone watches.
        if self.watchers.load(Ordering::Relaxed) > 0 {
            if let Some(Effect::Broadcast(msg)) = self.ledger().sessions_changed() {
                let _ = self.events.send(msg);
            }
        }
    }

    /// Stream the planner's events into the ledger. Only reached when a planner
    /// is set, since `client_conn` fills in the default harness otherwise.
    async fn run_planner(&self, task: TaskId, prompt: String) {
        let planner = self.planner.clone().expect("planner");
        run_oneshot(
            "planner",
            planner.as_ref(),
            &self.planner_slots,
            task,
            &prompt,
            PLANNER_TIMEOUT,
            |ev| {
                let effects = self.ledger().planning_event(task, ev);
                self.apply(effects);
            },
        )
        .await;
    }

    /// Replace a Done task's summary with the summarizer's; on failure keep it.
    async fn run_summarizer(&self, agent: Arc<dyn Agent>, task: TaskId, prompt: String) {
        run_oneshot(
            "summarizer",
            agent.as_ref(),
            &self.summary_slots,
            task,
            &prompt,
            SUMMARY_TIMEOUT,
            |ev| match ev {
                AgentEvent::Finished {
                    ok: true,
                    summary: Some(reply),
                } => self.transition(|l| ((), l.summarized(task, &reply))),
                AgentEvent::Finished { summary, .. } => {
                    tracing::warn!(%task, "summarizer failed: {}", summary.unwrap_or_default())
                }
                _ => {}
            },
        )
        .await;
    }

    /// Broadcast the drafter's note for `worker`; it is never saved here.
    async fn run_drafter(&self, agent: Arc<dyn Agent>, worker: WorkerId, prompt: String) {
        // The worker id stands in for a task id: it only labels the run.
        run_oneshot(
            "drafter",
            agent.as_ref(),
            &self.summary_slots,
            worker,
            &prompt,
            SUMMARY_TIMEOUT,
            |ev| {
                let (draft, error) = match ev {
                    AgentEvent::Finished {
                        ok: true,
                        summary: Some(reply),
                    } => (note::clean(&reply), None),
                    AgentEvent::Finished { summary, .. } => {
                        (String::new(), Some(summary.unwrap_or("no draft".into())))
                    }
                    _ => return,
                };
                let msg = ServerMsg::PurposeDraft {
                    worker,
                    draft,
                    error,
                };
                let _ = self.events.send(msg);
            },
        )
        .await;
    }

    /// After each publisher run (the first is at start), suggest where each inbox note goes
    /// that needs it. The suggestions are kept here and saved after each change, so a
    /// failed save never brings on another call.
    async fn suggest_loop(self, notes: Arc<notes::Notes>, agent: Arc<dyn Agent>) {
        let file = notes.suggestions_file();
        let mut store = load_suggestions(&file);
        loop {
            notes.ran().await;
            self.suggest(&notes, agent.as_ref(), &file, &mut store)
                .await;
            // However it ended: nothing more is asked until the next run.
            self.suggesting.lock().unwrap().clear();
        }
    }

    /// One pass over [`file_suggest::pending`], listed in `suggesting` until each is asked
    /// about. A failed call (offline, logged out, timed out) stores nothing;
    /// [`SUGGEST_FAILURES`] in a row end the pass, the rest wait for the next run.
    async fn suggest(
        &self,
        notes: &notes::Notes,
        agent: &dyn Agent,
        file: &std::path::Path,
        store: &mut file_suggest::Store,
    ) {
        let Some(inbox) = notes.inbox() else {
            return;
        };
        let clone = notes.clone_dir().to_path_buf();
        let read = tokio::task::spawn_blocking(move || projects::list(&clone));
        let dests = file_suggest::dests(&notes.dests(), &read.await.expect("reads").0);
        let before = store.len();
        let todo = file_suggest::pending(store, &inbox, &dests);
        if store.len() != before {
            save_suggestions(file, store);
        }
        *self.suggesting.lock().unwrap() = todo.iter().map(|n| n.path.clone()).collect();
        let mut failed = 0;
        for note in todo {
            let mut reply = Err("no reply".to_string());
            run_oneshot(
                "suggester",
                agent,
                &self.summary_slots,
                uuid::Uuid::new_v4(),
                &file_suggest::prompt(&note.text, &dests),
                SUMMARY_TIMEOUT,
                |ev| {
                    if let AgentEvent::Finished { ok, summary } = ev {
                        let summary = summary.unwrap_or_default();
                        reply = if ok { Ok(summary) } else { Err(summary) };
                    }
                },
            )
            .await;
            match reply {
                Ok(reply) => {
                    failed = 0;
                    let r = file_suggest::parse(&reply, &dests);
                    let s = file_suggest::suggestion(note, r, &dests, unix_ms());
                    store.insert(note.path.clone(), s);
                    save_suggestions(file, store);
                }
                Err(why) => {
                    tracing::warn!(path = %note.path, "suggesting where a note goes: {why}");
                    failed += 1;
                    if failed == SUGGEST_FAILURES {
                        return;
                    }
                }
            }
            // Only once saved (or skipped): a reader sees it pending or suggested.
            self.suggesting.lock().unwrap().remove(&note.path);
        }
    }

    /// Uploads for a new task: Err says why they can't be attached.
    fn check_images(&self, ids: &[uuid::Uuid]) -> Result<(), String> {
        match &self.images {
            _ if ids.is_empty() => Ok(()),
            Some(store) => images::check(ids, |id| store.size(id)),
            None => Err("attachments are off".into()),
        }
    }

    /// Delete week-old images and month-old evidence now and every `SWEEP_EVERY`.
    fn spawn_image_sweep(&self) {
        let (images, evidence) = (self.images.clone(), self.evidence.clone());
        if images.is_none() && evidence.is_none() {
            return;
        }
        tokio::spawn(async move {
            let mut every = tokio::time::interval(images::SWEEP_EVERY);
            loop {
                every.tick().await;
                let now = std::time::SystemTime::now();
                let gone = images.as_ref().map_or(0, |s| s.sweep(now));
                if gone > 0 {
                    tracing::info!(gone, "swept old images");
                }
                let gone = evidence.as_ref().map_or(0, |s| s.sweep(now));
                if gone > 0 {
                    tracing::info!(gone, "swept old evidence files");
                }
            }
        });
    }

    /// Check and store a file the agent of `task` attached, then list it on the
    /// task; one refused becomes a note saying why. Decoding and writing run off
    /// the runtime; the caller awaits it, so the worker's later events wait too.
    async fn attach(&self, wid: WorkerId, conn: ConnId, task: TaskId, draft: EvidenceDraft) {
        let title = draft.title.clone();
        let Some(held) = self.ledger().attached(wid, conn, task).map(<[_]>::to_vec) else {
            return;
        };
        let store = self.evidence.clone();
        let stored = tokio::task::spawn_blocking(move || match store {
            None => Err("evidence files are off".to_string()),
            Some(store) => evidence::check(draft, &held).and_then(|checked| {
                let ids = (checked.files.iter())
                    .map(|(kind, bytes)| store.store(*kind, bytes))
                    .collect::<std::io::Result<Vec<_>>>()
                    .map_err(|e| {
                        tracing::warn!(%task, "storing evidence: {e}");
                        "couldn't store it".to_string()
                    })?;
                Ok(checked.evidence(uuid::Uuid::new_v4(), ids, unix_ms()))
            }),
        })
        .await
        .unwrap_or_else(|e| Err(format!("checking it failed: {e}")));
        if let Err(why) = &stored {
            tracing::warn!(%task, "evidence {title:?} refused: {why}");
        }
        let stored = stored.map_err(|why| (title, why));
        self.transition(|l| ((), l.add_evidence(wid, conn, task, stored)));
    }

    /// Bound and keep what `task` changed in its repo, then show its counts on
    /// the task. The caller awaits it, so the run's `Finished` lands after.
    async fn diffed(&self, wid: WorkerId, conn: ConnId, task: TaskId, diff: TaskDiff) {
        if self.ledger().attached(wid, conn, task).is_none() {
            return;
        }
        let diff = diff.bounded();
        if let Some(store) = self.evidence.clone() {
            // Served without the base: where the repo is and what was dirty stay here.
            let view = TaskDiff {
                base: Default::default(),
                ..diff.clone()
            };
            let stored = tokio::task::spawn_blocking(move || store.store_diff(task, &view)).await;
            if !matches!(stored, Ok(Ok(()))) {
                tracing::warn!(%task, "storing its diff failed: {stored:?}");
            }
        }
        self.transition(|l| ((), l.add_diff(wid, conn, task, &diff)));
    }

    /// Restore the saved ledger, if it has a dir. Unusable: serve without
    /// saving. Err: another orchestrator has it.
    fn open_store(&self) -> anyhow::Result<()> {
        let Some(dir) = &self.ledger_dir else {
            return Ok(());
        };
        match store::Store::open(dir, self.now(), unix_ms()) {
            Ok((store, ledger, effects)) => {
                tracing::info!(dir = %dir.display(), "task history kept");
                *self.ledger.lock().unwrap() = ledger;
                *self.store.lock().unwrap() = Some(store);
                self.apply(effects);
                self.forget_old_tasks();
            }
            Err(e) if e.is::<store::Locked>() => return Err(e),
            Err(e) => tracing::warn!("task history won't survive a restart: {e:#}"),
        }
        // Checked as a save is: a hand-edited " codex " runs codex, "gpt" nothing.
        let default = self
            .settings()
            .and_then(|s| settings::default_harness(s.default_harness));
        match default {
            Ok(h) => self.transition(|l| ((), l.set_default_harness(h))),
            Err(e) => tracing::warn!("{e}: no default harness"),
        }
        Ok(())
    }

    /// Snapshot the ledger under its lock, then write it. The store's lock is
    /// held throughout, so an older snapshot can't overwrite a newer one.
    /// Save the ledger now. False: it failed (true with nowhere to save it).
    fn save(&self) -> bool {
        let mut store = self.store.lock().unwrap();
        let Some(store) = store.as_mut() else {
            return true;
        };
        let snap = self.ledger.lock().unwrap().snapshot(store.written());
        store.save(snap)
    }

    fn forget_old_tasks(&self) {
        let gone = self.transition(|l| l.sweep());
        if let Some(store) = self.store.lock().unwrap().as_mut() {
            store.forget(&gone);
        }
    }

    /// Save every `SAVE_EVERY` and forget old tasks every `FORGET_EVERY`.
    async fn keep_saved(&self) {
        if self.store.lock().unwrap().is_none() {
            return std::future::pending().await;
        }
        let mut save = tokio::time::interval(SAVE_EVERY);
        let mut forget =
            tokio::time::interval_at(tokio::time::Instant::now() + FORGET_EVERY, FORGET_EVERY);
        loop {
            tokio::select! {
                _ = save.tick() => {
                    let app = self.clone();
                    let _ = tokio::task::spawn_blocking(move || app.save()).await;
                }
                _ = forget.tick() => self.forget_old_tasks(),
            }
        }
    }

    /// Save a last time and release the dir for the next orchestrator. The
    /// ledger stays locked while writing, so nothing changes unsaved meanwhile.
    fn close_store(&self) {
        let mut store = self.store.lock().unwrap();
        let Some(mut s) = store.take() else {
            return;
        };
        let ledger = self.ledger.lock().unwrap();
        s.save(ledger.snapshot(s.written()));
        tracing::info!("task history saved");
    }

    /// The routine files as they are now: none without a routines dir. Ends (and
    /// saves at once) live for routines whose file no longer says `act: true`.
    async fn routine_defs(&self) -> Vec<routine::Def> {
        let Some(dir) = self.routines_dir.clone() else {
            return vec![];
        };
        let defs = tokio::task::spawn_blocking(move || load_routines(&dir)).await;
        let defs = defs.unwrap_or_default();
        if self.transition(|l| l.forget_live(&defs)) {
            self.save_now().await;
        }
        defs
    }

    /// `save` off the async runtime.
    async fn save_now(&self) {
        let app = self.clone();
        let _ = tokio::task::spawn_blocking(move || app.save()).await;
    }

    /// Re-read the routine files and start due runs every `routine_every`. The
    /// first check waits one period, so workers can reconnect after a restart.
    fn spawn_routines(&self) {
        let Some(dir) = self.routines_dir.clone() else {
            return;
        };
        tracing::info!(dir = %dir.display(), "routines on");
        let app = self.clone();
        tokio::spawn(async move {
            let start = tokio::time::Instant::now() + app.routine_every;
            let mut every = tokio::time::interval_at(start, app.routine_every);
            loop {
                every.tick().await;
                let defs = app.routine_defs().await;
                app.transition(|l| ((), l.routine_tick(&defs, &chrono::Local)));
            }
        });
    }

    /// Periodically disconnect workers that stopped sending heartbeats.
    fn spawn_liveness(&self) {
        let app = self.clone();
        tokio::spawn(async move {
            let mut every = tokio::time::interval(app.tick_every);
            loop {
                every.tick().await;
                app.transition(|l| ((), l.tick(app.now(), app.stale_after)));
            }
        });
    }

    fn open_conn(&self, tx: mpsc::UnboundedSender<OrchMsg>) -> ConnId {
        let id = self.next_conn.fetch_add(1, Ordering::Relaxed) + 1;
        self.conns.lock().unwrap().insert(id, tx);
        id
    }

    fn close_conn(&self, wid: WorkerId, conn: ConnId) {
        self.conns.lock().unwrap().remove(&conn);
        // Its unanswered queries fail at once rather than time out.
        self.queries.lock().unwrap().retain(|_, (c, _)| *c != conn);
        self.transition(|l| ((), l.disconnect(wid, conn)));
    }

    /// Ask worker `wid` and wait for its answer. Err: the HTTP status and why.
    async fn ask(&self, wid: WorkerId, query: Query) -> Result<Answer, (StatusCode, &'static str)> {
        self.ask_within(wid, query, self.query_timeout).await
    }

    /// [`Self::ask`], waiting up to `wait`.
    async fn ask_within(
        &self,
        wid: WorkerId,
        query: Query,
        wait: Duration,
    ) -> Result<Answer, (StatusCode, &'static str)> {
        let conn = match self.ledger().worker_conn(wid) {
            None => return Err((StatusCode::NOT_FOUND, "unknown worker")),
            Some(None) => return Err((StatusCode::SERVICE_UNAVAILABLE, "worker offline")),
            Some(Some(conn)) => conn,
        };
        // Unique across restarts: a worker may deliver an old answer after reconnecting.
        let req = uuid::Uuid::new_v4();
        let (tx, rx) = oneshot::channel();
        self.queries.lock().unwrap().insert(req, (conn, tx));
        let _forget = Forget(&self.queries, req);
        let msg = OrchMsg::Query { req, query };
        let sent = (self.conns.lock().unwrap().get(&conn)).is_some_and(|c| c.send(msg).is_ok());
        if !sent {
            // Dropping the sender makes `rx` fail at once.
            self.queries.lock().unwrap().remove(&req);
        }
        match tokio::time::timeout(wait, rx).await {
            Ok(Ok(answer)) => Ok(answer),
            Ok(Err(_)) => Err((StatusCode::SERVICE_UNAVAILABLE, "worker disconnected")),
            Err(_) => Err((StatusCode::GATEWAY_TIMEOUT, "worker didn't answer in time")),
        }
    }

    /// Hand `answer` to whoever waits on `req`, if `conn` is the connection asked.
    fn answered(&self, conn: ConnId, req: uuid::Uuid, answer: Answer) {
        let mut queries = self.queries.lock().unwrap();
        if queries.get(&req).is_some_and(|(c, _)| *c == conn) {
            let (_, tx) = queries.remove(&req).expect("checked");
            let _ = tx.send(answer);
        }
    }

    async fn access_check(&self, headers: &HeaderMap, route: Route) -> Access {
        let Some(gate) = &self.access else {
            return Access::Off;
        };
        let Some(jwt) = headers.get(JWT_HEADER) else {
            return Access::Failed;
        };
        let jwt = jwt.to_str().unwrap_or_default();
        let main = gate.verify(jwt).await;
        // Only `/api/capture` takes the capture app's JWT. Its identity is capped at
        // capture scope, so the --access-subject list (who gets full) doesn't apply.
        let capture = match (&main, route) {
            (Err(_), Route::Capture) => gate.verify_capture(jwt).await,
            _ => None,
        };
        match (main, capture) {
            (Ok(id), _) if subject_listed(&self.access_subjects, &id.subject) => Access::Passed(id),
            (Ok(id), _) => {
                tracing::warn!(subject = %id.subject, "Cloudflare Access identity not in --access-subject");
                Access::Failed
            }
            (Err(_), Some(Ok(id))) => Access::Capture(id),
            (Err(e), capture) => {
                let capture = capture.and_then(Result::err);
                tracing::warn!(?capture, "rejected Cloudflare Access JWT: {e:?}");
                Access::Failed
            }
        }
    }

    /// Start app task `t` (see `POST /api/apps/tasks`), asked by `requester` (an email). Err: why not.
    async fn start_app_task(
        &self,
        t: mis_types::AppTask,
        requester: Option<String>,
    ) -> Result<TaskId, String> {
        let prompt = app_tasks::prompt(&t)?;
        self.check_images(&t.images)?;
        let bound = app_tasks::binding(&t, requester);
        if let (Some(apps), Some(slug)) = (self.apps.clone(), bound.slug.clone()) {
            let exists = tokio::task::spawn_blocking(move || apps.exists(&slug));
            let exists = exists.await.expect("listing releases doesn't panic");
            app_grant::startable(&bound, exists)?;
        }
        let pick = (t.harness, t.model, t.worker);
        self.submit_on_apps_machine(prompt, pick, t.images, Some(bound))
    }

    /// Queue an app or project task in Settings' apps repo, on the apps machine: `worker` if
    /// picked, else Settings', else this host's (`app_tasks::machine`). Err: why not.
    fn submit_on_apps_machine(
        &self,
        prompt: String,
        (harness, model, worker): (String, Option<String>, Option<WorkerId>),
        images: Vec<uuid::Uuid>,
        bound: Option<app_grant::Binding>,
    ) -> Result<TaskId, String> {
        let set = self.settings()?.apps;
        let model = model.filter(|m| !m.trim().is_empty());
        self.transition(|l| {
            let online = l.online_hosts(&harness);
            let online = online.iter().map(|(id, h)| (*id, h.as_str()));
            let worker = app_tasks::machine(worker, set.worker, &self.host, online);
            match l.submit_app_task(prompt, set.repo, harness, model, worker, images, bound) {
                Ok((task, effects)) => (Ok(task), effects),
                Err(why) => (Err(why), vec![]),
            }
        })
    }

    /// Update app `slug` with `t`, what's new on its board: into its draft's thread, else a
    /// change task, as feedback goes. Err: the status and why not (409: not now).
    async fn update_app(
        &self,
        slug: &str,
        mut t: mis_types::AppTask,
    ) -> Result<TaskId, (StatusCode, String)> {
        let bad = |why| (StatusCode::BAD_REQUEST, why);
        if t.request.trim().is_empty() {
            if t.images.is_empty() && t.references.is_empty() {
                return Err(bad(
                    "nothing new: add references or say what to change".into()
                ));
            }
            t.request = "Use the new references below.".into();
        }
        let Some(apps) = self.apps.clone() else {
            return Err((StatusCode::SERVICE_UNAVAILABLE, "apps are off".into()));
        };
        let s = slug.to_string();
        let draft = tokio::task::spawn_blocking(move || apps.draft(&s)).await;
        let draft_task = draft
            .expect("reading a draft doesn't panic")
            .map(|d| d.task);
        check_references(&t.references).map_err(bad)?;
        self.check_images(&t.images).map_err(bad)?;
        let reply = match references_text(&t.references) {
            r if r.is_empty() => t.request.clone(),
            r => format!("{}\n\n{r}", t.request.trim()),
        };
        let images = t.images.clone();
        (t.slug, t.change) = (Some(slug.into()), true);
        let sent = self.to_app(slug, draft_task, reply, images, t).await;
        sent.map_err(|(held, why)| match held {
            true => (StatusCode::CONFLICT, why),
            false => bad(why),
        })
    }

    /// Send work on app `slug` where its feedback goes ([`feedback::send`]): `reply`, with
    /// uploads `images`, into the thread of its current draft's task (`draft_task`), else
    /// `change` as a new task. Err: whether it only can't go now, and why.
    async fn to_app(
        &self,
        slug: &str,
        draft_task: Option<Option<TaskId>>,
        reply: String,
        images: Vec<uuid::Uuid>,
        change: mis_types::AppTask,
    ) -> Result<TaskId, (bool, String)> {
        let (open, tip) = {
            let l = self.ledger();
            let tip = draft_task.flatten().and_then(|t| l.thread_tip(t));
            (l.open_app_tasks(slug), tip)
        };
        match feedback::send(draft_task, open, tip) {
            feedback::Send::Hold(why) => Err((true, why)),
            feedback::Send::Reply(task) => {
                let planner = self.planner.is_some();
                self.transition(|l| match l.reply(task, reply, images, planner) {
                    Ok((id, effects)) => (Ok(id), effects),
                    Err(why) => (Err((false, why)), vec![]),
                })
            }
            feedback::Send::Change => {
                (self.start_app_task(change, None).await).map_err(|w| (false, w))
            }
        }
    }

    /// Where the owner's in-app feedback (`apps_http`) goes: each is sent to an agent.
    pub fn feedback_inbox(&self) -> mpsc::UnboundedSender<(String, HeldFeedback)> {
        let (tx, mut rx) = mpsc::unbounded_channel::<(String, HeldFeedback)>();
        let app = self.clone();
        tokio::spawn(async move {
            while let Some((slug, held)) = rx.recv().await {
                app.take_feedback(slug, held).await;
            }
        });
        tx
    }

    /// Send `held` (kept on its app, waiting) to an agent, the owner's or with the owner's
    /// go-ahead, and keep it as a record of its task; if it can't go now, it waits with why.
    /// Whether it went.
    async fn take_feedback(&self, slug: String, held: HeldFeedback) -> bool {
        let Some(apps) = self.apps.clone() else {
            return false;
        };
        let (a, s) = (apps.clone(), slug.clone());
        let now = tokio::task::spawn_blocking(move || a.draft(&s).map(|d| d.task)).await;
        let now = now.expect("reading a draft doesn't panic");
        // The draft it was about is still the app's: its thread's, or the same task-less one.
        let current = match (held.draft_task, now) {
            (Some(Some(t)), Some(Some(d))) => self.ledger().thread(t).contains(&d),
            (Some(None), Some(None)) => true,
            _ => false,
        };
        let text = feedback::request(&slug, &held);
        let st = self.settings().unwrap_or_default();
        let change = mis_types::AppTask {
            request: text.clone(),
            slug: Some(slug.clone()),
            change: true,
            harness: st.apps.harness,
            model: Some(st.apps.model),
            worker: None,
            images: vec![],
            references: vec![],
        };
        let draft_task = held.draft_task.filter(|_| current);
        let sent = self.to_app(&slug, draft_task, text, vec![], change).await;
        let sent = sent.map_err(|(_, why)| why);
        tracing::info!("apps/{slug}: feedback {}: {sent:?}", held.id);
        let ok = sent.is_ok();
        // Gone to a task: kept as a record, for its sender's menu.
        let task = sent.as_ref().ok().copied();
        let e = match sent {
            Ok(task) => feedback::Event::Sent(held.id, task),
            Err(why) => feedback::Event::Held(held.id, why),
        };
        let (a, s) = (apps.clone(), slug.clone());
        let _ = tokio::task::spawn_blocking(move || a.feedback_step(&s, &e)).await;
        // Its task may have ended before it was marked sent (failing at once): say so now.
        let ended = task.and_then(|t| Some((t, self.ledger().status_of(t)?)));
        if let Some((t, status)) = ended.filter(|(_, s)| s.finished()) {
            let e = feedback::Event::Ended(t, status);
            let _ = tokio::task::spawn_blocking(move || apps.feedback_step(&slug, &e)).await;
        }
        ok
    }

    /// Feedback whose task (if an app's) just ended says how, unless it has a draft to try.
    async fn feedback_ended(&self, task: TaskId, status: TaskStatus) {
        let (Some(apps), Some(slug)) = (self.apps.clone(), self.ledger().app_of(task)) else {
            return;
        };
        let e = feedback::Event::Ended(task, status);
        let _ = tokio::task::spawn_blocking(move || apps.feedback_step(&slug, &e)).await;
    }

    /// Who owns the app a request creates: an Access login's email, else no one but the MIS.
    async fn requester(&self, headers: &HeaderMap) -> Option<String> {
        match self.access_check(headers, Route::Other).await {
            Access::Passed(id) => app_access::email(&id.subject),
            _ => None,
        }
    }

    /// Who asks, as apps know members: an Access login, else (the full token, a direct local
    /// request) `local`, every app's owner, as on the apps listener.
    async fn app_subject(&self, headers: &HeaderMap) -> app_access::Subject {
        match self.access_check(headers, Route::Other).await {
            Access::Passed(id) => app_access::Subject::User(id.subject.to_ascii_lowercase()),
            _ => app_access::Subject::Local,
        }
    }

    /// Auth for a request to any route but `/api/capture`: None refuses it.
    async fn admit_scope(
        &self,
        headers: &HeaderMap,
        peer: SocketAddr,
        path: &str,
    ) -> Option<Scope> {
        self.admit_route(headers, peer, path, Route::Other).await
    }

    /// After `after`, look at approved review `id`'s PR on a worker, which merges it if it
    /// can (checked in code), and move the review on with what it found.
    async fn advance_review(&self, id: uuid::Uuid, after: Duration) {
        tokio::time::sleep(after).await;
        // Approved still, and no rejecting it while the worker may be merging.
        let r = {
            let mut l = self.ledger();
            match l.assessing(id) {
                true => l.review(id).cloned(),
                false => None,
            }
        };
        let Some(r) = r else { return };
        let worker = self.ledger().merge_worker(r.task);
        let found = match worker {
            None => Assessment::Waiting {
                why: "no worker is online to merge it".into(),
            },
            Some(wid) => {
                let (repo, number, head) = (r.pr.repo.clone(), r.pr.number, r.head.clone());
                let query = Query::AssessReview {
                    cwd: r.cwd.clone(),
                    repo,
                    number,
                    head,
                };
                match self.ask_within(wid, query, MERGE_WAIT).await {
                    Ok(Answer::Assessed { assessment }) => assessment,
                    Ok(_) => Assessment::Waiting {
                        why: "unexpected answer from the worker".into(),
                    },
                    Err((_, why)) => Assessment::Waiting { why: why.into() },
                }
            }
        };
        self.transition(|l| ((), l.review_assessed(id, found)));
    }

    /// Review `r` was merged or rejected: an app draft goes live or is discarded (feedback that
    /// led to it says so); a rejected PR is closed with a comment.
    async fn review_done(&self, r: Review) {
        let merged = r.state == ReviewState::Merged;
        if let (ReviewKind::AppDraft { slug, release }, Some(apps)) = (&r.kind, self.apps.clone()) {
            let (slug, n, id) = (slug.clone(), *release, r.id);
            let thread = r.task.map(|t| self.ledger().thread(t)).unwrap_or_default();
            let done = tokio::task::spawn_blocking(move || {
                if merged {
                    apps.activate(&slug, n, unix_ms())
                        .map_err(|e| format!("{e:?}"))?;
                }
                // Gone only once live (or rejected): a release that didn't go live keeps its
                // draft, and publishing again retries.
                apps.end_draft(&slug, id);
                let live = merged.then_some(n);
                apps.feedback_step(&slug, &feedback::Event::Decided(&thread, live));
                Ok::<(), String>(())
            });
            if let Ok(Err(e)) = done.await {
                let why = format!("merged, but making v{n} live failed: {e}");
                tracing::warn!("review {}: {why}", r.id);
                self.ledger().review_not_live(r.id, why);
            }
        }
        if !merged {
            let comment = "Rejected in Make It So.".to_string();
            let query = Query::ClosePr {
                repo: r.pr.repo.clone(),
                number: r.pr.number,
                comment,
            };
            let worker = self.ledger().merge_worker(r.task);
            let closed = match worker {
                Some(wid) => {
                    (self.ask_within(wid, query, MERGE_WAIT).await).map_err(|(_, w)| w.to_string())
                }
                None => Err("no worker is online".into()),
            };
            let status = match closed {
                Ok(Answer::Done { result: Ok(_) }) => "rejected; its PR is closed".to_string(),
                Ok(Answer::Done { result: Err(why) }) | Err(why) => {
                    format!("rejected; its PR couldn't be closed ({why}): close it on GitHub")
                }
                Ok(_) => "rejected; its PR couldn't be closed: close it on GitHub".into(),
            };
            self.ledger().review_status(r.id, status);
        }
    }

    /// Auth for a request to `route`: None refuses it. Logs who Cloudflare Access let through.
    async fn admit_route(
        &self,
        headers: &HeaderMap,
        peer: SocketAddr,
        path: &str,
        route: Route,
    ) -> Option<Scope> {
        let access = self.access_check(headers, route).await;
        let scope = self.authorized_on(headers, peer.ip(), &access, route);
        if let (Some(_), Access::Passed(id) | Access::Capture(id)) = (scope, &access) {
            tracing::info!(subject = %id.subject, "{path}: Cloudflare Access");
        }
        scope
    }

    /// Admitted with full access; else why not (401, or 403 read-only).
    async fn admit_full(
        &self,
        headers: &HeaderMap,
        peer: SocketAddr,
        path: &str,
    ) -> Result<(), (StatusCode, &'static str)> {
        match self.admit_scope(headers, peer, path).await {
            Some(Scope::Full) => Ok(()),
            Some(Scope::Read | Scope::Capture | Scope::AppTask(_)) => {
                Err((StatusCode::FORBIDDEN, "read-only token"))
            }
            None => Err((StatusCode::UNAUTHORIZED, "")),
        }
    }

    /// Admitted with any scope: enough for read-only routes (`/mcp`).
    async fn admit(&self, headers: &HeaderMap, peer: SocketAddr, path: &str) -> bool {
        self.admit_scope(headers, peer, path).await.is_some()
    }

    /// [`Self::authorized_on`] any route but `/api/capture`.
    fn authorized(&self, headers: &HeaderMap, peer: IpAddr, access: &Access) -> Option<Scope> {
        self.authorized_on(headers, peer, access, Route::Other)
    }

    /// The running app task whose token `bearer` is.
    fn app_token_task(&self, bearer: Option<&str>) -> Option<TaskId> {
        let bearer = bearer.filter(|b| b.starts_with(app_grant::TOKEN_PREFIX))?;
        self.ledger().app_token(bearer).map(|(task, _)| task)
    }

    /// `peer` is the TCP peer. None: refused.
    fn authorized_on(
        &self,
        headers: &HeaderMap,
        peer: IpAddr,
        access: &Access,
        route: Route,
    ) -> Option<Scope> {
        // The capture app's JWT opens only `/api/capture`.
        if matches!(access, Access::Capture(_)) && route != Route::Capture {
            return None;
        }
        let passed = matches!(access, Access::Passed(_));
        // Behind Access only direct local connections may skip it: loopback, or a
        // private-network peer presenting the full token (a LAN worker). cloudflared also
        // connects from loopback, but always adds Cloudflare's headers. (Any local
        // process can still connect directly, as without Access.)
        let peer = peer.to_canonical();
        let full = |t: &String| bearer_from(headers) == Some(t.as_str());
        let app_task = self.app_token_task(bearer_from(headers));
        let direct = peer.is_loopback()
            || (private_net(peer) && (self.token.as_ref().is_some_and(full) || app_task.is_some()));
        if matches!(access, Access::Failed) && (!direct || via_cloudflare(headers)) {
            return None;
        }
        let origin = match headers.get("origin").map(|v| v.to_str()) {
            None => None,
            Some(Ok(o)) => Some(o),
            Some(Err(_)) => return None,
        };
        let host = headers.get("host").and_then(|v| v.to_str().ok());
        let own_page = match (origin, host) {
            // Without a token, only loopback: a DNS-rebound name (evil.com -> 127.0.0.1)
            // would otherwise pass as same-origin.
            (Some(o), Some(h)) => {
                same_origin(o, h) && (passed || self.token.is_some() || loopback_host(h))
            }
            _ => false,
        };
        if !own_page && !origin_allowed(origin, &self.allowed_origins) {
            return None;
        }
        let bearer = bearer_from(headers).filter(|b| !b.is_empty());
        let listed = |tokens: &[String]| bearer.is_some_and(|b| tokens.iter().any(|t| t == b));
        let app_bearer = bearer.is_some_and(|b| b.starts_with(app_grant::TOKEN_PREFIX));
        let scope = match &self.token {
            // First: an app task token is held to its task's app even with no full token set,
            // and one that has ended opens nothing, not even with a login.
            _ if app_bearer => Scope::AppTask(app_task?),
            None => Scope::Full,
            // Before the Access login: that never upgrades a capture token.
            Some(_) if listed(&self.capture_tokens) => Scope::Capture,
            Some(t) if passed || bearer == Some(t.as_str()) => Scope::Full,
            Some(_) if listed(&self.read_tokens) => Scope::Read,
            Some(_) => return None,
        };
        // The capture app's JWT grants at most capturing, whatever token rides along.
        let scope = match (access, scope) {
            (Access::Capture(_), Scope::Full) => Scope::Capture,
            _ => scope,
        };
        scope::reaches(scope, route).then_some(scope)
    }
}

/// Drops a query's waiter however `ask` ends, also when the HTTP client goes away mid-wait.
struct Forget<'a>(&'a Mutex<HashMap<uuid::Uuid, Waiting>>, uuid::Uuid);

impl Drop for Forget<'_> {
    fn drop(&mut self) {
        self.0.lock().unwrap().remove(&self.1);
    }
}

/// Run a one-shot `agent` call (planner, summarizer) once a slot is free,
/// feeding its events to `on_event`. Past `timeout` the process is killed and a
/// failed `Finished` is fed instead.
async fn run_oneshot(
    what: &str,
    agent: &dyn Agent,
    slots: &tokio::sync::Semaphore,
    task: TaskId,
    prompt: &str,
    timeout: Duration,
    mut on_event: impl FnMut(AgentEvent),
) {
    let _slot = slots.acquire().await.expect("semaphore open");
    let (tx, mut rx) = mpsc::channel(64);
    let run = tokio::time::timeout(
        timeout,
        mis_agent::run_guarded(agent, task, prompt, Default::default(), tx),
    );
    let feed = async {
        while let Some(ev) = rx.recv().await {
            // A one-shot's answer counts once whole.
            if !matches!(ev, AgentEvent::TextDelta { .. }) {
                on_event(ev);
            }
        }
    };
    let (timed_out, _) = tokio::join!(run, feed);
    if timed_out.is_err() {
        // Dropping `run` killed the process (kill_on_drop) without a Finished.
        on_event(AgentEvent::Finished {
            ok: false,
            summary: Some(format!("{what} timed out after {timeout:?}")),
        });
    }
}

/// Cloudflare Access outcome for one request.
enum Access {
    /// Not configured.
    Off,
    Passed(Identity),
    /// A valid JWT from the capture-only Access app; only `/api/capture` checks for one.
    Capture(Identity),
    /// No valid Access JWT.
    Failed,
}

/// Whether `subject` may pass: listed (case-insensitively), or no list.
fn subject_listed(listed: &[String], subject: &str) -> bool {
    listed.is_empty() || listed.iter().any(|l| l.eq_ignore_ascii_case(subject))
}

/// RFC 1918 / link-local IPv4, or unique-local / link-local IPv6: the same LAN.
fn private_net(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => v6.is_unique_local() || v6.is_unicast_link_local(),
    }
}

/// Request came through Cloudflare's edge (e.g. via cloudflared).
pub(crate) fn via_cloudflare(headers: &HeaderMap) -> bool {
    [JWT_HEADER, "cf-ray", "cf-connecting-ip"]
        .iter()
        .any(|h| headers.contains_key(*h))
}

/// Token from `Authorization: Bearer <t>`, or `Sec-WebSocket-Protocol: bearer, <t>`
/// since browsers cannot set headers on a WebSocket.
fn bearer_from(headers: &HeaderMap) -> Option<&str> {
    let header = |name| headers.get(name).and_then(|v| v.to_str().ok());
    if let Some(t) = header("authorization").and_then(|v| v.strip_prefix("Bearer ")) {
        return Some(t);
    }
    let mut protos = header("sec-websocket-protocol")?.split(',').map(str::trim);
    (protos.next()? == "bearer")
        .then(|| protos.next())
        .flatten()
}

/// `Origin` names the server itself, i.e. the request comes from the page at `/`:
/// `https://x:443` matches `Host: x:443`.
pub(crate) fn same_origin(origin: &str, host: &str) -> bool {
    origin
        .strip_prefix("https://")
        .or_else(|| origin.strip_prefix("http://"))
        .is_some_and(|authority| authority.eq_ignore_ascii_case(host))
}

/// `localhost:7474`, `127.0.0.1`, `[::1]:7474`.
pub(crate) fn loopback_host(host: &str) -> bool {
    let Ok(a) = host.parse::<axum::http::uri::Authority>() else {
        return false;
    };
    let name = a.host().trim_start_matches('[').trim_end_matches(']');
    name.eq_ignore_ascii_case("localhost")
        || name
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Native clients send no `Origin`; a browser's must exactly match an allowlist entry.
/// Rejecting other origins stops arbitrary web pages from driving a local orchestrator.
fn origin_allowed(origin: Option<&str>, allowed: &[String]) -> bool {
    origin.is_none_or(|o| allowed.iter().any(|a| a == o))
}

/// Trim, lowercase, drop a trailing `/`, skip blanks: ` HTTPS://X.com/ ` -> `https://x.com`,
/// which is the form browsers send in `Origin`.
pub fn normalize_origins(raw: impl IntoIterator<Item = String>) -> Vec<String> {
    raw.into_iter()
        .map(|o| o.trim().trim_end_matches('/').to_ascii_lowercase())
        .filter(|o| !o.is_empty())
        .collect()
}

/// Needs `ConnectInfo<SocketAddr>`; see [`serve`].
pub fn router(app: App) -> Router {
    Router::new()
        .route("/", get(page))
        .route("/manifest.webmanifest", get(manifest))
        .route("/icon.svg", get(icon))
        .route("/apple-touch-icon.png", get(touch_icon))
        .route("/sw.js", get(service_worker))
        .route("/api/info", get(info))
        .route("/ws/worker", get(ws_worker))
        .route("/ws/client", get(ws_client))
        .route("/mcp", post(mcp))
        .route("/api/upload", post(upload))
        .route(
            "/api/capture",
            post(capture).layer(axum::extract::DefaultBodyLimit::max(CAPTURE_BODY)),
        )
        .route("/api/notes/sync", get(notes_sync).post(notes_fetch))
        .route("/api/notes/tree", get(notes_tree))
        .route("/api/notes/file", get(notes_file))
        .route("/api/notes/move", post(notes_move))
        .route("/api/notes/suggestions", get(notes_suggestions))
        .route("/api/projects", get(projects_list))
        .route("/api/projects/tasks", post(new_project_task))
        .route("/api/images/{id}", get(image))
        .route("/api/evidence/{id}", get(evidence_file))
        .route("/api/update", get(update_status).post(set_update))
        .route("/api/update/builds", post(report_builds))
        .route("/api/update/choose", post(choose_build))
        .route("/api/tasks/{id}/cancel", post(cancel))
        .route("/api/tasks/{id}/diff", get(task_diff))
        .route("/api/routines", get(routines).post(new_routine))
        .route("/api/routines/tasks", post(new_routine_task))
        .route("/api/routines/{name}/{action}", post(routine_action))
        .route("/api/apps", get(list_apps))
        .route("/api/apps/tasks", post(new_app_task))
        .route("/api/apps/{slug}/releases", post(publish_app))
        .route("/api/apps/{slug}/activate", post(activate_app))
        .route("/api/apps/{slug}/members", post(set_app_member))
        .route(
            "/api/apps/{slug}/backups",
            get(app_backups).post(back_up_app),
        )
        .route("/api/apps/{slug}/restore", post(restore_app))
        .route(
            "/api/apps/{slug}/records/{space}/{collection}",
            get(app_records),
        )
        .route(
            "/api/apps/{slug}/records/{space}/{collection}/{id}",
            get(app_record),
        )
        .route(
            "/api/apps/{slug}/draft",
            post(propose_draft).layer(axum::extract::DefaultBodyLimit::max(DRAFT_BODY)),
        )
        .route(
            "/api/apps/{slug}/draft/{which}",
            get(draft_shot).post(decide_draft),
        )
        .route("/api/apps/{slug}/feedback/new", post(new_feedback))
        .route("/api/boards/{kind}/{id}", get(get_board))
        .route("/api/boards/{kind}/{id}/items", post(add_board_item))
        .route(
            "/api/boards/{kind}/{id}/items/{item}",
            get(board_file).delete(remove_board_item),
        )
        .route("/api/boards/{kind}/{id}/send", post(send_board))
        .route(
            "/api/apps/{slug}/feedback/{id}/{action}",
            post(decide_feedback),
        )
        .route("/api/settings", get(get_settings).post(set_settings))
        .route("/api/sessions", get(live_sessions))
        .route("/api/workers/{id}/sessions", get(sessions))
        .route(
            "/api/workers/{id}/sessions/{harness}/{session}",
            get(session),
        )
        .route(
            "/api/workers/{id}/sessions/{harness}/{session}/messages",
            post(message),
        )
        .with_state(app)
}

/// Wall-clock seconds, for display (`stats_at`) and push JWT expiry.
fn unix_secs() -> u64 {
    unix_ms() / 1000
}

/// Wall-clock millis, for display (task timing) and record times.
pub(crate) fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

pub async fn serve(listener: TcpListener, app: App) -> anyhow::Result<()> {
    serve_until(listener, app, std::future::pending()).await
}

/// Serve until `shutdown` resolves, then save the ledger a last time.
pub async fn serve_until(
    listener: TcpListener,
    app: App,
    shutdown: impl std::future::Future<Output = ()>,
) -> anyhow::Result<()> {
    app.open_store()?;
    app.spawn_liveness();
    app.spawn_routines();
    app.spawn_image_sweep();
    if let Some(notes) = app.notes.clone() {
        tokio::spawn(notes.clone().publish_loop());
        if let Some(agent) = app.suggester.clone() {
            tokio::spawn(app.clone().suggest_loop(notes, agent));
        }
    }
    let svc = router(app.clone()).into_make_service_with_connect_info::<SocketAddr>();
    tokio::select! {
        served = axum::serve(listener, svc) => served?,
        _ = app.keep_saved() => {}
        _ = shutdown => {}
    }
    app.close_store();
    Ok(())
}

/// The apps listener; see [`apps_http`].
pub async fn serve_apps(
    listener: TcpListener,
    apps: Arc<apps::Apps>,
    auth: apps_http::Auth,
) -> anyhow::Result<()> {
    let svc =
        apps_http::router(apps, Arc::new(auth)).into_make_service_with_connect_info::<SocketAddr>();
    Ok(axum::serve(listener, svc).await?)
}

/// `--self-test`: this build can read the task history in `dir` (without taking its lock: the
/// running orchestrator holds it) and bind a port. Run on a new build before switching to it.
pub fn self_test(dir: Option<&std::path::Path>) -> anyhow::Result<()> {
    if let Some(dir) = dir {
        let path = dir.join(store::LEDGER_FILE);
        match std::fs::read_to_string(&path) {
            Ok(json) => {
                readable(&json).map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(anyhow::Error::from(e).context(path.display().to_string())),
        }
    }
    std::net::TcpListener::bind("127.0.0.1:0")?;
    Ok(())
}

/// `ledger.json` text as this build restores it (transcripts aside): Err on another format
/// version, or a file it can't read.
pub fn readable(json: &str) -> Result<Ledger, String> {
    Ledger::restore(json, |_| None, Duration::ZERO, 0).map(|r| r.ledger)
}

/// The phone page. Not framable: it acts with the token stored for this origin. It frames
/// only the apps origin (draft previews; apps allow this page as their ancestor).
/// `no-cache` makes browsers revalidate, so a rebuilt orchestrator's page shows on reload.
async fn page(State(app): State<App>) -> impl IntoResponse {
    let apps = app
        .apps
        .as_ref()
        .and_then(|a| a.base_url())
        .and_then(apps_http::origin);
    let csp = format!(
        "frame-ancestors 'none'; frame-src {}",
        apps.as_deref().unwrap_or("'none'")
    );
    let csp = HeaderValue::from_str(&csp).expect("origin() leaves only plain characters");
    (
        [
            (header::CONTENT_SECURITY_POLICY, csp),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-cache")),
        ],
        Html(include_str!("../static/index.html")),
    )
}

// Home-screen install: manifest and icons, baked in like the page.
async fn manifest() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "application/manifest+json")],
        include_str!("../static/manifest.webmanifest"),
    )
}
async fn icon() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "image/svg+xml")],
        include_str!("../static/icon.svg"),
    )
}
async fn touch_icon() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "image/png")],
        include_bytes!("../static/apple-touch-icon.png").as_slice(),
    )
}

/// Shows pushed notifications and opens their task. Revalidated like the page,
/// so a rebuilt orchestrator's worker takes over.
async fn service_worker() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "text/javascript"),
            (header::CACHE_CONTROL, "no-cache"),
            (
                header::HeaderName::from_static("service-worker-allowed"),
                "/",
            ),
        ],
        include_str!("../static/sw.js"),
    )
}

/// Lets the page decide whether to ask for a token (not when Access already let
/// it in) and whether to offer composers, and shows what is running. `scope`: what
/// this request's bearer token, if any, would get (null: refused). `vapid`: the
/// key to subscribe to push with (null: notifications off).
async fn info(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Json<serde_json::Value> {
    let access = app.access_check(&headers, Route::Other).await;
    let scope = app.authorized(&headers, peer.ip(), &access);
    let access = matches!(access, Access::Passed(_));
    Json(serde_json::json!({
        "auth": app.token.is_some() && !access,
        "access": access,
        "scope": scope,
        "vapid": app.push.as_ref().map(|p| p.public_key()),
        "version": VERSION,
    }))
}

/// Read-only fleet tools over MCP (streamable HTTP, JSON replies only), behind
/// the same token, origin and Cloudflare Access checks as the WebSockets.
async fn mcp(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !app.admit(&headers, peer, "/mcp").await {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let Ok(req) = serde_json::from_slice::<serde_json::Value>(&body) else {
        return (StatusCode::BAD_REQUEST, Json(mcp::parse_error())).into_response();
    };
    let reply = mcp::handle(&req, "mis", &tools::list(), |name, args| {
        tools::call(&app.ledger(), name, args).map(|v| v.to_string())
    });
    match reply {
        Some(r) => Json(r).into_response(),
        None => StatusCode::ACCEPTED.into_response(),
    }
}

/// Each `*.md` in `dir` by file name, parsed; a missing dir holds none.
fn load_routines(dir: &std::path::Path) -> Vec<routine::Def> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return vec![],
        Err(e) => {
            let file = dir.display().to_string();
            return vec![Err(routine::BadFile {
                file,
                error: e.to_string(),
            })];
        }
    };
    let mut files: Vec<_> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let read = || std::fs::read_to_string(e.path()).map_err(|e| e.to_string());
            (name.ends_with(".md") && !name.starts_with('.')).then(|| (name, read()))
        })
        .collect();
    files.sort_by(|a, b| a.0.cmp(&b.0));
    routine::parse_all(files)
}

/// Who is at `/api/routines`.
enum RoutinesAuth {
    Full,
    Read,
    /// A running routine-writing task's token.
    Writer(TaskId),
}

/// Auth for `/api/routines`; None refuses (401), as for an app task's or ended task's token.
async fn admit_routines(app: &App, headers: &HeaderMap, peer: SocketAddr) -> Option<RoutinesAuth> {
    let route = Route::RoutineWrite;
    match app
        .admit_route(headers, peer, "/api/routines", route)
        .await?
    {
        Scope::Full => Some(RoutinesAuth::Full),
        Scope::Read => Some(RoutinesAuth::Read),
        Scope::AppTask(t) => (app.ledger().app_binding(t))
            .filter(|b| b.routine)
            .map(|_| RoutinesAuth::Writer(t)),
        Scope::Capture => None,
    }
}

/// Routines with their schedules and last runs. Read-only, like task status. A
/// routine-writing task's token sees only names, and the routine it wrote in full.
async fn routines(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    let Some(auth) = admit_routines(&app, &headers, peer).await else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let defs = app.routine_defs().await;
    let l = app.ledger();
    let views = l.routine_views(&defs, &chrono::Local);
    Json(match auth {
        RoutinesAuth::Writer(t) => {
            let own = l.app_binding(t).and_then(|b| b.wrote);
            routine::writer_views(views, own.as_deref())
        }
        RoutinesAuth::Full | RoutinesAuth::Read => views,
    })
    .into_response()
}

/// `POST /api/routines`: a whole file, or the fields of a new one.
#[derive(serde::Deserialize)]
#[serde(untagged)]
enum NewRoutineBody {
    File(mis_types::RoutineFile),
    Fields(mis_types::NewRoutine),
}

/// Write a routine file: a whole one ([`mis_types::RoutineFile`], which must say `paused:
/// true`), or one from a [`mis_types::NewRoutine`]: 201, 400 with why it doesn't parse, 409 if
/// its name is taken. A routine-writing task's token writes one new routine, then replaces
/// only that one's file, pausing it and ending any approval (403 otherwise). Read-only
/// tokens get 403.
async fn new_routine(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let writer = match admit_routines(&app, &headers, peer).await {
        Some(RoutinesAuth::Full) => None,
        Some(RoutinesAuth::Writer(t)) => Some(t),
        Some(RoutinesAuth::Read) => {
            return (StatusCode::FORBIDDEN, "read-only token").into_response()
        }
        None => return StatusCode::UNAUTHORIZED.into_response(),
    };
    let Some(dir) = app.routines_dir.clone() else {
        return (StatusCode::NOT_FOUND, "routines are off").into_response();
    };
    let written = match serde_json::from_slice::<NewRoutineBody>(&body) {
        Ok(NewRoutineBody::File(f)) => {
            routine::written(&f.name, &f.text).map(|(file, _)| (file, f.text))
        }
        Ok(NewRoutineBody::Fields(new)) => routine::new_file(&new),
        Err(e) => return (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    };
    let (file, text) = match written {
        Ok(f) => f,
        Err(why) => return (StatusCode::BAD_REQUEST, why).into_response(),
    };
    let name = routine::stem(&file).to_string();
    // A task's writes wait their turn, each re-reading the binding the one before may have set.
    let _writing = match writer {
        Some(_) => Some(app.creating.clone().lock_owned().await),
        None => None,
    };
    let defs = app.routine_defs().await;
    let mut named = defs.iter().flatten().filter(|r| r.name == name);
    // Replaced only in its own file: a deleted one, or another file taking the name, is new.
    let (taken, in_file) = match named.next() {
        Some(r) => (true, r.file == file),
        None => (false, false),
    };
    // Claimed in one hold of the ledger: what the token may write, and the name it now holds.
    let claim = writer.map(|t| {
        let mut l = app.ledger();
        let b = l
            .app_binding(t)
            .ok_or((StatusCode::UNAUTHORIZED, String::new()))?;
        let own = app_grant::write_routine(&b, &name).map_err(|w| (StatusCode::FORBIDDEN, w))?;
        let claimed = b.wrote.is_none() && !taken;
        if claimed {
            l.rebind(&app_grant::wrote(b.clone(), &name));
        }
        Ok::<_, (StatusCode, String)>((b, own && in_file, claimed))
    });
    let (before, replace, claimed) = match claim.transpose() {
        Ok(Some(c)) => (Some(c.0), c.1, c.2),
        Ok(None) => (None, false, false),
        Err(refused) => return refused.into_response(),
    };
    if replace {
        // Paused and out of live before it changes: the owner looks at the new version first.
        app.transition(|l| ((), l.revise_routine(&name)));
    } else if taken {
        return (StatusCode::CONFLICT, "a routine has that name").into_response();
    } else {
        // Before the file exists, so the scheduler never pairs it with an old routine's state.
        app.ledger().reset_routine(&name);
    }
    // Saved before the file is written: a crash between the two leaves the token held to it.
    let saver = app.clone();
    if !tokio::task::spawn_blocking(move || saver.save())
        .await
        .unwrap_or(false)
    {
        if let (Some(b), true) = (&before, claimed) {
            app.ledger().rebind(b);
        }
        let why = "couldn't save the task history; nothing was written";
        return (StatusCode::INTERNAL_SERVER_ERROR, why).into_response();
    }
    let write = move || {
        use std::io::Write;
        std::fs::create_dir_all(&dir)?;
        let path = dir.join(file);
        if replace {
            // Whole or not at all: the scheduler re-reads the folder at any time.
            return push::write_private(&path, text.as_bytes());
        }
        let mut f = (std::fs::File::options().write(true).create_new(true)).open(&path)?;
        // A part-written file would outlive the claim released below: gone, or whole.
        f.write_all(text.as_bytes()).inspect_err(|_| {
            let _ = std::fs::remove_file(&path);
        })
    };
    let wrote = tokio::task::spawn_blocking(write).await;
    if !matches!(wrote, Ok(Ok(()))) {
        // Nothing written: the name it claimed is free again.
        if let (Some(b), true) = (before, claimed) {
            app.ledger().rebind(&b);
            app.save_now().await;
        }
    }
    match wrote {
        Ok(Ok(())) => StatusCode::CREATED.into_response(),
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            (StatusCode::CONFLICT, "a routine file has that name").into_response()
        }
        Ok(Err(e)) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

/// Start a task whose agent writes the routine the owner describes ([`mis_types::RoutineTask`]),
/// on the apps machine with Settings' apps harness and model, its token writing only that
/// routine: 201 `{"task": id}`, 400 with why not. Full scope only.
async fn new_routine_task(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if let Err(refused) = app.admit_full(&headers, peer, "/api/routines/tasks").await {
        return refused.into_response();
    }
    if app.routines_dir.is_none() {
        return (StatusCode::NOT_FOUND, "routines are off").into_response();
    }
    let t: mis_types::RoutineTask = match serde_json::from_slice(&body) {
        Ok(t) => t,
        Err(e) => return (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    };
    let cards = app.ledger().cards();
    let started = routine_tasks::prompt(&t.request, &cards).and_then(|prompt| {
        let set = app.settings()?.apps;
        let pick = (set.harness, Some(set.model), None);
        let bound = Some(app_grant::routine_writer());
        app.submit_on_apps_machine(prompt, pick, vec![], bound)
    });
    match started {
        Ok(task) => (
            StatusCode::CREATED,
            Json(serde_json::json!({ "task": task })),
        )
            .into_response(),
        Err(why) => (StatusCode::BAD_REQUEST, why).into_response(),
    }
}

/// `run` (replies `{"task": id}`), `pause`, `resume`, `live`, `approve` (live and
/// resumed) or `dry-run` routine `name`. Acting, like submitting a task: read-only
/// tokens get 403. `live` and `approve` carry `{"pin": ..}`, the `RoutineView::pin`
/// the user reviewed: 409 if the file has changed since, so nothing goes live unseen.
async fn routine_action(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path((name, action)): Path<(String, String)>,
    body: axum::body::Bytes,
) -> Response {
    if let Err(refused) = app.admit_full(&headers, peer, "/api/routines").await {
        return refused.into_response();
    }
    // A valid routine first: a bad file named like it mustn't shadow it.
    let defs = app.routine_defs().await;
    let valid = defs.iter().flatten().find(|r| r.name == name).cloned();
    let bad = || defs.iter().filter_map(|d| d.as_ref().err());
    let r = match (valid, bad().find(|b| routine::stem(&b.file) == name)) {
        (Some(r), _) => r,
        (None, Some(bad)) => return (StatusCode::BAD_REQUEST, bad.error.clone()).into_response(),
        (None, None) => return (StatusCode::NOT_FOUND, "unknown routine").into_response(),
    };
    match action.as_str() {
        "run" => app.transition(|l| {
            if l.routine_runs(&name).busy {
                let why = "its last run hasn't finished";
                return ((StatusCode::CONFLICT, why).into_response(), vec![]);
            }
            match l.start_routine(&r) {
                Ok((task, effects)) => (
                    Json(serde_json::json!({ "task": task })).into_response(),
                    effects,
                ),
                Err(why) => (
                    (StatusCode::SERVICE_UNAVAILABLE, why).into_response(),
                    vec![],
                ),
            }
        }),
        "pause" | "resume" => {
            app.ledger().pause_routine(&name, action == "pause");
            StatusCode::NO_CONTENT.into_response()
        }
        "live" | "approve" | "dry-run" => {
            let seen = serde_json::from_slice::<serde_json::Value>(&body).ok();
            let seen = seen.as_ref().and_then(|v| v["pin"].as_str());
            match seen {
                // Not acting: `set_live` says why.
                _ if action == "dry-run" || !r.act => {}
                None => {
                    let why = "send {\"pin\": ..} from GET /api/routines: the version you reviewed";
                    return (StatusCode::BAD_REQUEST, why).into_response();
                }
                Some(p) if p != r.pin() => {
                    let why = "its file changed since you read it: review it and approve again";
                    return (StatusCode::CONFLICT, why).into_response();
                }
                Some(_) => {}
            }
            let set = |l: &mut Ledger| match action.as_str() {
                "approve" => l.approve_routine(&r),
                _ => l.set_live(&r, action == "live"),
            };
            if let Err(why) = app.transition(|l| match set(l) {
                Ok(effects) => (Ok(()), effects),
                Err(why) => (Err(why), vec![]),
            }) {
                return (StatusCode::BAD_REQUEST, why).into_response();
            }
            // Saved now: a crash mustn't bring back a live it was switched out of.
            app.save_now().await;
            StatusCode::NO_CONTENT.into_response()
        }
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

#[derive(serde::Deserialize)]
struct UploadParams {
    /// The file's name: a document's kind is its extension.
    name: Option<String>,
}

/// Store one image or document (raw body; see [`images::validate`]) for a later `Submit`;
/// replies `{"id": ..}`. Acting, so read-only tokens get 403.
async fn upload(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Params(params): Params<UploadParams>,
    body: axum::body::Body,
) -> Response {
    if let Err(refused) = app.admit_full(&headers, peer, "/api/upload").await {
        return refused.into_response();
    }
    let Some(store) = &app.images else {
        let off = "attachments are off";
        return (StatusCode::SERVICE_UNAVAILABLE, off).into_response();
    };
    let Ok(bytes) = axum::body::to_bytes(body, MAX_IMAGE_BYTES).await else {
        let why = format!("uploads are limited to {} MB", MAX_IMAGE_BYTES >> 20);
        return (StatusCode::PAYLOAD_TOO_LARGE, why).into_response();
    };
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok());
    let name = params.name.as_deref();
    let kind = match images::validate(content_type, name, &bytes) {
        Ok(kind) => kind,
        Err(why) => return (StatusCode::UNSUPPORTED_MEDIA_TYPE, why).into_response(),
    };
    match store.store(kind, &bytes, name) {
        Ok(id) => Json(serde_json::json!({ "id": id })).into_response(),
        Err(e) => {
            tracing::warn!("storing image: {e}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Keep a link, text and/or images shared from a phone (multipart `url`, `text`, `via`,
/// up to 4 `image` files; or those text fields url-encoded; or a raw `message/rfc822`
/// email) in the inbox before replying `{"id", "file"}`: 201, or 200 for a resend of one
/// already kept. Capture tokens and full access only.
async fn capture(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    req: axum::extract::Request,
) -> Response {
    let path = "/api/capture";
    match app
        .admit_route(req.headers(), peer, path, Route::Capture)
        .await
    {
        Some(Scope::Full | Scope::Capture) => {}
        Some(Scope::Read | Scope::AppTask(_)) | None => {
            return StatusCode::UNAUTHORIZED.into_response()
        }
    }
    let Some(inbox) = app.captures.clone() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "captures are off").into_response();
    };
    // Parsed only once admitted, so strangers learn nothing about the form.
    // iOS Shortcuts sends multipart only when a file is attached; else url-encoded.
    // The email Worker sends the raw message.
    let content_type = (req.headers().get(header::CONTENT_TYPE))
        .and_then(|v| v.to_str().ok())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let c = if content_type.starts_with("application/x-www-form-urlencoded") {
        match axum::Form::<TextCapture>::from_request(req, &()).await {
            Ok(axum::Form(f)) => text_capture(f),
            // Unknown or repeated fields: 400 like the multipart path, not axum's 422.
            Err(e) => match e.status() {
                StatusCode::UNPROCESSABLE_ENTITY => Err((StatusCode::BAD_REQUEST, e.body_text())),
                status => Err((status, e.body_text())),
            },
        }
    } else if content_type.starts_with("message/rfc822") {
        match axum::body::Bytes::from_request(req, &()).await {
            Ok(raw) => email::capture(&raw).map_err(refused_capture),
            Err(e) => return e.into_response(),
        }
    } else {
        match axum::extract::Multipart::from_request(req, &()).await {
            Ok(form) => capture_form(form).await,
            Err(e) => return e.into_response(),
        }
    };
    let c = match c {
        Ok(c) => c,
        Err(refused) => return refused.into_response(),
    };
    // What arrived, for the operator's log: `note` is the first 80 chars of the typed text.
    let note: String = c.text.as_deref().unwrap_or("").chars().take(80).collect();
    let (url, shared, images, skipped) =
        (c.url.clone(), c.shared.is_some(), c.images.len(), c.skipped);
    match tokio::task::spawn_blocking(move || inbox.store(&c)).await {
        Ok(Ok(saved)) => {
            let url = url.as_deref().unwrap_or("");
            tracing::info!(file = %saved.file, new = saved.new, url, shared, images, skipped, ?note, "captured");
            if let (true, Some(notes)) = (saved.new, &app.notes) {
                notes.captured();
            }
            let status = match saved.new {
                true => StatusCode::CREATED,
                false => StatusCode::OK,
            };
            let body = serde_json::json!({ "id": saved.id, "file": saved.file });
            (status, Json(body)).into_response()
        }
        r => {
            tracing::warn!("storing capture: {r:?}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// How publishing captures to the notes repo stands. Read-only, like task status.
async fn notes_sync(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    if !app.admit(&headers, peer, "/api/notes/sync").await {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let sync = app.notes.as_ref().map_or(NotesSync::OFF, |n| n.status());
    Json(sync).into_response()
}

/// `<state>/captures/suggestions.json`; empty if absent or unreadable (suggestions are
/// remade as needed).
fn load_suggestions(file: &std::path::Path) -> file_suggest::Store {
    match std::fs::read(file) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Default::default(),
        r => (r.map_err(|e| e.to_string()))
            .and_then(|b| serde_json::from_slice(&b).map_err(|e| e.to_string()))
            .unwrap_or_else(|e| {
                tracing::warn!("{}: {e}", file.display());
                Default::default()
            }),
    }
}

/// Write `store` to `file` whole, or not at all.
fn save_suggestions(file: &std::path::Path, store: &file_suggest::Store) {
    let json = serde_json::to_vec_pretty(store).expect("serializes");
    let saved = (file.parent().map_or(Ok(()), std::fs::create_dir_all))
        .and_then(|()| push::write_private(file, &json));
    if let Err(e) = saved {
        tracing::warn!("{}: {e}", file.display());
    }
}

/// Where each inbox note might be filed, as last suggested: `{}` with notes or suggestions
/// off. Auth as for the tree: summaries quote notes.
async fn notes_suggestions(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    if let Err(refused) = app
        .admit_full(&headers, peer, "/api/notes/suggestions")
        .await
    {
        return refused.into_response();
    }
    let Some(file) = app.notes.as_ref().map(|n| n.suggestions_file()) else {
        return Json(mis_types::NoteSuggestions::default()).into_response();
    };
    // Pending first: a note leaves it only once saved, so it is in one or the other.
    let pending = app.suggesting.lock().unwrap().iter().cloned().collect();
    let read = tokio::task::spawn_blocking(move || load_suggestions(&file));
    let notes = read.await.expect("reads");
    Json(mis_types::NoteSuggestions { pending, notes }).into_response()
}

/// Fetch and rebase the notes clone now, so a PR just merged shows: 200 with the status once a
/// run that started after the ask finishes, or after [`notes::FETCH_WAIT`]. Asks coalesce; runs
/// stay serialized with publishing. Full scope only.
async fn notes_fetch(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    if let Err(refused) = app.admit_full(&headers, peer, "/api/notes/sync").await {
        return refused.into_response();
    }
    let sync = match app.notes.clone() {
        Some(n) => n.fetch_now(notes::FETCH_WAIT).await,
        None => NotesSync::OFF,
    };
    Json(sync).into_response()
}

/// The notes clone's shown folders, for the Notes view. Full scope only: notes are the
/// user's own writing, more than a read token should see.
async fn notes_tree(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    if let Err(refused) = app.admit_full(&headers, peer, "/api/notes/tree").await {
        return refused.into_response();
    }
    let Some(notes) = app.notes.clone() else {
        let off = NotesTree {
            state: SyncState::Off,
            entries: vec![],
            dests: vec![],
        };
        return Json(off).into_response();
    };
    let (state, dests) = (notes.status().state, notes.dests());
    let walk = tokio::task::spawn_blocking(move || notes_view::tree(notes.clone_dir()));
    let entries = walk.await.expect("walks");
    Json(NotesTree {
        state,
        entries,
        dests,
    })
    .into_response()
}

/// The notes clone's project records, for the Projects view. Auth as for the Notes view.
async fn projects_list(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    if let Err(refused) = app.admit_full(&headers, peer, "/api/projects").await {
        return refused.into_response();
    }
    let Some(notes) = app.notes.clone() else {
        let off = Projects {
            state: SyncState::Off,
            projects: vec![],
            errors: vec![],
        };
        return Json(off).into_response();
    };
    let state = notes.status().state;
    let read = tokio::task::spawn_blocking(move || projects::list(notes.clone_dir()));
    let (projects, errors) = read.await.expect("reads");
    Json(Projects {
        state,
        projects,
        errors,
    })
    .into_response()
}

#[derive(serde::Deserialize)]
struct NotePath {
    #[serde(default)]
    path: String,
}

/// One file of the notes clone: Markdown as text, an image as its format; 415 for anything
/// else. Auth as for the tree.
async fn notes_file(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Params(q): Params<NotePath>,
) -> Response {
    if let Err(refused) = app.admit_full(&headers, peer, "/api/notes/file").await {
        return refused.into_response();
    }
    let Some(notes) = app.notes.clone() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let read = tokio::task::spawn_blocking(move || notes_view::read(notes.clone_dir(), &q.path));
    match read.await.expect("reads") {
        Ok((ty, bytes)) => (
            [
                (header::CONTENT_TYPE, ty),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
                (header::CONTENT_SECURITY_POLICY, "default-src 'none'"),
            ],
            bytes,
        )
            .into_response(),
        Err(notes_view::Refused::NotFound) => StatusCode::NOT_FOUND.into_response(),
        Err(notes_view::Refused::Unsupported) => StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response(),
    }
}

/// File an inbox note in another folder: a commit the publisher makes and pushes. 200 with
/// its new path; 409 if the note or folder is gone or changed, or it can't safely be moved;
/// 503 offline or in conflict. Auth as for the tree.
async fn notes_move(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(refused) = app.admit_full(&headers, peer, "/api/notes/move").await {
        return refused.into_response();
    }
    let Some(notes) = app.notes.clone() else {
        return (StatusCode::NOT_FOUND, "notes are off").into_response();
    };
    let m = match serde_json::from_slice::<mis_types::NoteMove>(&body) {
        Ok(m) => m,
        Err(e) => return (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    };
    if let Err(why) = filing::check(&m) {
        return (StatusCode::BAD_REQUEST, why).into_response();
    }
    match notes.file(m).await {
        Ok(Ok(moved)) => Json(moved).into_response(),
        Ok(Err(notes::Refused::Invalid(why))) => (StatusCode::BAD_REQUEST, why).into_response(),
        Ok(Err(notes::Refused::Stale(why))) => (StatusCode::CONFLICT, why).into_response(),
        Ok(Err(notes::Refused::Failed(why))) => {
            (StatusCode::SERVICE_UNAVAILABLE, why).into_response()
        }
        Err(_) => (StatusCode::SERVICE_UNAVAILABLE, "publisher stopped").into_response(),
    }
}

/// A capture form's fields, checked; else why not.
async fn capture_form(
    mut form: axum::extract::Multipart,
) -> Result<capture::Capture, (StatusCode, String)> {
    let refuse = |e: axum::extract::multipart::MultipartError| (e.status(), e.body_text());
    let bad = |why: String| (StatusCode::BAD_REQUEST, why);
    let (mut url, mut text, mut shared, mut via) = (None, None, None, None);
    let mut images = Vec::new();
    while let Some(field) = form.next_field().await.map_err(refuse)? {
        let name = field.name().unwrap_or_default().to_string();
        let slot = match name.as_str() {
            "url" => &mut url,
            "text" => &mut text,
            "shared" => &mut shared,
            "via" => &mut via,
            "image" => {
                images.push(field.bytes().await.map_err(refuse)?.into());
                continue;
            }
            _ => {
                return Err(bad(format!(
                    "unknown field {name:?}: send url, text, shared, image, via"
                )))
            }
        };
        if slot.is_some() {
            return Err(bad(format!("{name} sent twice")));
        }
        *slot = Some(field.text().await.map_err(refuse)?);
    }
    capture::Capture::new(url, text, shared, images, via).map_err(refused_capture)
}

/// A url-encoded capture: the same fields, no files. Duplicates and unknown fields
/// are refused by serde.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct TextCapture {
    url: Option<String>,
    text: Option<String>,
    shared: Option<String>,
    via: Option<String>,
    /// Tolerated empty, in case a client sends an empty file field as `image=`.
    image: Option<String>,
}

fn text_capture(f: TextCapture) -> Result<capture::Capture, (StatusCode, String)> {
    if f.image.is_some_and(|i| !i.is_empty()) {
        let why = "images need multipart/form-data".to_string();
        return Err((StatusCode::BAD_REQUEST, why));
    }
    capture::Capture::new(f.url, f.text, f.shared, Vec::new(), f.via).map_err(refused_capture)
}

fn refused_capture(r: capture::Refused) -> (StatusCode, String) {
    match r {
        capture::Refused::Invalid(why) => (StatusCode::BAD_REQUEST, why),
        capture::Refused::TooLarge(why) => (StatusCode::PAYLOAD_TOO_LARGE, why),
    }
}

/// For `scripts/mis-up --watch`: the update shown to clients, the core's builds, and how many
/// tasks a restart would interrupt (it restarts at 0).
async fn update_status(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    if !app.admit(&headers, peer, "/api/update").await {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let l = app.ledger();
    let (update, running, core) = (l.update(), l.running(), l.core_update());
    Json(serde_json::json!({ "update": update, "running": running, "core_update": core }))
        .into_response()
}

/// The supervisor reports an [`Update`]; clients see it live in Status.
async fn set_update(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(refused) = app.admit_full(&headers, peer, "/api/update").await {
        return refused.into_response();
    }
    let update = match serde_json::from_slice::<Update>(&body) {
        Ok(u) => u,
        Err(e) => return (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    };
    let set = app.transition(|l| match l.set_update(update) {
        Ok(effects) => (Ok(()), effects),
        Err(why) => (Err(why), vec![]),
    });
    match set {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(why) => (StatusCode::BAD_REQUEST, why).into_response(),
    }
}

/// `mis-up --watch` reports the core's [`Builds`] every few seconds; the reply names the build to
/// start now, if any: `{"start": sha | null}`.
async fn report_builds(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(refused) = app.admit_full(&headers, peer, "/api/update/builds").await {
        return refused.into_response();
    }
    let builds = match serde_json::from_slice::<Builds>(&body) {
        Ok(b) => b,
        Err(e) => return (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    };
    let reported = app.transition(|l| match l.report_builds(builds) {
        Ok((start, effects)) => (Ok(start), effects),
        Err(why) => (Err(why), vec![]),
    });
    match reported {
        Ok(start) => Json(serde_json::json!({ "start": start })).into_response(),
        Err(why) => (StatusCode::BAD_REQUEST, why).into_response(),
    }
}

/// The owner chooses a build: `{"sha"}` of the ready one (Update), the previous one (Roll
/// back) or the running one (keep it). The watcher starts it once no task runs.
async fn choose_build(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(refused) = app.admit_full(&headers, peer, "/api/update/choose").await {
        return refused.into_response();
    }
    #[derive(serde::Deserialize)]
    struct Choice {
        sha: String,
    }
    let choice = match serde_json::from_slice::<Choice>(&body) {
        Ok(c) => c,
        Err(e) => return (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    };
    let chosen = app.transition(|l| match l.choose_build(&choice.sha) {
        Ok(effects) => (Ok(()), effects),
        Err(why) => (Err(why), vec![]),
    });
    match chosen {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(why) => (StatusCode::CONFLICT, why).into_response(),
    }
}

/// Published apps and their releases. Read-only, like task status.
async fn list_apps(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    if !app.admit(&headers, peer, "/api/apps").await {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let mut list = app.apps.as_ref().map(|a| a.list()).unwrap_or_default();
    let who = app.app_subject(&headers).await;
    for a in &mut list {
        let policy = app_access::Policy {
            members: a
                .members
                .iter()
                .map(|m| (m.email.clone(), m.role))
                .collect(),
            ..Default::default()
        };
        a.role = app_access::role_of(&policy, &who);
    }
    {
        let l = app.ledger();
        for a in &mut list {
            a.review = a.draft.as_ref().and_then(|d| l.review(d.id)).cloned();
        }
    }
    Json(list).into_response()
}

/// Auth for a staging route (publish a release, propose a draft): None for the full token,
/// the task for an app task's token. Err: the refusal.
async fn admit_staging(
    app: &App,
    headers: &HeaderMap,
    peer: SocketAddr,
) -> Result<Option<TaskId>, (StatusCode, &'static str)> {
    match (app.admit_route(headers, peer, "/api/apps", Route::AppPublish)).await {
        Some(Scope::Full) => Ok(None),
        Some(Scope::AppTask(task)) => Ok(Some(task)),
        Some(Scope::Read | Scope::Capture) => Err((StatusCode::FORBIDDEN, "read-only token")),
        None => Err((StatusCode::UNAUTHORIZED, "")),
    }
}

/// Make a staged release `slug`'s draft ([`mis_types::ProposeDraft`]), replacing any: 201 with
/// the `AppDraft`. Full scope, or the token of the app task working on `slug`.
async fn propose_draft(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(slug): Path<String>,
    body: Bytes,
) -> Response {
    let task = match admit_staging(&app, &headers, peer).await {
        Ok(t) => t,
        Err(refused) => return refused.into_response(),
    };
    let Some(apps) = app.apps.clone() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "apps are off: no state dir",
        )
            .into_response();
    };
    let p = match serde_json::from_slice::<mis_types::ProposeDraft>(&body) {
        Ok(p) => p,
        Err(e) => return (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    };
    if !apps::valid_slug(&slug) {
        return (StatusCode::NOT_FOUND, "no such app").into_response();
    }
    if let Some(t) = task {
        let Some(b) = app.ledger().app_binding(t) else {
            return StatusCode::UNAUTHORIZED.into_response();
        };
        if let Err(why) = app_grant::propose(&b, &slug) {
            return (StatusCode::FORBIDDEN, why).into_response();
        }
    }
    // An app task proposes for its own thread; the full token names one, if any.
    let task = task.or(p.task);
    let at = unix_ms();
    // Not while a publish of the draft it replaces is under way.
    let _deciding = app.drafting.lock().await;
    let s = slug.clone();
    let made = tokio::task::spawn_blocking(move || apps.propose(&s, &p, task, at));
    match made.await.expect("proposing doesn't panic") {
        Ok(d) => {
            // Its review: what Publish approves (made then, if settings can't be read now).
            let review = app
                .settings()
                .ok()
                .and_then(|s| drafts::review(&slug, &d, s.apps.repo));
            if let Some(r) = review {
                app.ledger().open_review(r);
            }
            // Feedback its thread took on now has a draft to try.
            let thread = d.task.map(|t| app.ledger().thread(t)).unwrap_or_default();
            let (apps, s, n) = (app.apps.clone(), slug.clone(), d.release);
            if let (Some(apps), false) = (apps, thread.is_empty()) {
                let e = move || apps.feedback_step(&s, &feedback::Event::Drafted(&thread, n));
                let _ = tokio::task::spawn_blocking(e).await;
            }
            (StatusCode::CREATED, Json(d)).into_response()
        }
        Err(apps::DraftError::NoSuchApp) => (StatusCode::NOT_FOUND, "no such app").into_response(),
        Err(apps::DraftError::Invalid(why)) => (StatusCode::BAD_REQUEST, why).into_response(),
        Err(apps::DraftError::Io(e)) => {
            tracing::warn!("proposing a draft: {e}");
            (StatusCode::INTERNAL_SERVER_ERROR, e).into_response()
        }
    }
}

#[derive(serde::Deserialize)]
struct ShotParams {
    /// The draft it is of: a newer one's shots aren't served under an older one.
    id: Option<uuid::Uuid>,
}

/// The draft's `before` or `after` screenshot, as stored, never run as a page. Read-only,
/// like the apps list.
async fn draft_shot(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path((slug, which)): Path<(String, String)>,
    Params(params): Params<ShotParams>,
) -> Response {
    if !app.admit(&headers, peer, "/api/apps").await {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let after = match which.as_str() {
        "before" => false,
        "after" => true,
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    let (Some(apps), true) = (app.apps.clone(), apps::valid_slug(&slug)) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let shot = tokio::task::spawn_blocking(move || {
        let current = apps.draft(&slug).map(|d| d.id);
        (params.id.is_none_or(|id| current == Some(id)))
            .then(|| apps.draft_shot(&slug, after))
            .flatten()
    });
    let shot = shot.await.expect("reading a screenshot doesn't panic");
    match shot.and_then(|b| Some((ImageKind::sniff(&b)?, b))) {
        Some((kind, bytes)) => (
            [
                (header::CONTENT_TYPE, kind.mime()),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
                (header::CONTENT_SECURITY_POLICY, "default-src 'none'"),
            ],
            bytes,
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// The app's owner, admitted with full scope; else the refusal.
async fn admit_owner(
    app: &App,
    headers: &HeaderMap,
    peer: SocketAddr,
    slug: &str,
) -> Result<Arc<apps::Apps>, (StatusCode, &'static str)> {
    app.admit_full(headers, peer, "/api/apps").await?;
    let apps = app.apps.clone().filter(|_| apps::valid_slug(slug));
    let apps = apps.ok_or((StatusCode::NOT_FOUND, "no such app"))?;
    let (a, s) = (apps.clone(), slug.to_string());
    let policy = tokio::task::spawn_blocking(move || a.policy(&s)).await;
    let policy = policy.expect("reading a policy doesn't panic");
    match app_access::role_of(&policy, &app.app_subject(headers).await) {
        Some(AppRole::Owner) => Ok(apps),
        _ => Err((StatusCode::FORBIDDEN, "only the app's owner can")),
    }
}

/// An [`AppFeedback`] from the owner on this page, beside the app's draft preview: it goes as
/// in-app feedback does ([`App::take_feedback`]), into the draft's thread, else a change task.
/// 202 once sent; 409 if it can't go now (kept on the app, with why). Owner only.
async fn new_feedback(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(slug): Path<String>,
    body: Bytes,
) -> Response {
    let apps = match admit_owner(&app, &headers, peer, &slug).await {
        Ok(a) => a,
        Err(refused) => return refused.into_response(),
    };
    let f: AppFeedback = match serde_json::from_slice(&body) {
        Ok(f) => f,
        Err(e) => return (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    };
    if let Err(why) = feedback::check(&f) {
        return (StatusCode::BAD_REQUEST, why).into_response();
    }
    let by = app.app_subject(&headers).await.name().to_string();
    let s = slug.clone();
    let seen = tokio::task::spawn_blocking(move || (apps.draft(&s), apps.active_n(&s))).await;
    let (draft, live) = seen.expect("reading an app doesn't panic");
    let held = HeldFeedback {
        id: uuid::Uuid::new_v4(),
        at: unix_ms(),
        by,
        release: draft.as_ref().map(|d| d.release).or(live),
        draft: draft.is_some(),
        draft_task: draft.map(|d| d.task),
        feedback: f,
        waiting: Some("on its way to an agent".into()),
        edited: None,
        task: None,
        drafted: None,
        end: None,
    };
    let (apps, s, h) = (app.apps.clone(), slug.clone(), held.clone());
    let kept = tokio::task::spawn_blocking(move || apps.map(|a| a.keep_feedback(&s, &h)));
    if let Ok(Some(Err(e))) = kept.await {
        return (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")).into_response();
    }
    if !app.take_feedback(slug, held).await {
        return (
            StatusCode::CONFLICT,
            "it couldn't go now; see why on the app",
        )
            .into_response();
    }
    StatusCode::ACCEPTED.into_response()
}

/// Send waiting feedback `id` to an agent now (`send`; 409 if it still can't go, kept with
/// why), as `{"note": …}` if given (the owner's edit of it), or dismiss it, `{"note": …}` then
/// telling its sender why. Owner only.
async fn decide_feedback(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path((slug, id, action)): Path<(String, uuid::Uuid, String)>,
    body: Bytes,
) -> Response {
    let send = match action.as_str() {
        "send" => true,
        "dismiss" => false,
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    let apps = match admit_owner(&app, &headers, peer, &slug).await {
        Ok(a) => a,
        Err(refused) => return refused.into_response(),
    };
    #[derive(serde::Deserialize, Default)]
    struct Decision {
        note: Option<String>,
    }
    let note = match body.is_empty() {
        true => None,
        false => match serde_json::from_slice::<Decision>(&body) {
            Ok(d) => d.note,
            Err(e) => return (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
        },
    };
    let checked = match (send, &note) {
        (true, Some(n)) => feedback::check_note(n, mis_types::MAX_FEEDBACK_CHARS),
        (false, Some(n)) if n.chars().count() > feedback::MAX_REPLY_CHARS => Err(format!(
            "the note is over {} characters",
            feedback::MAX_REPLY_CHARS
        )),
        _ => Ok(()),
    };
    if let Err(why) = checked {
        return (StatusCode::BAD_REQUEST, why).into_response();
    }
    let s = slug.clone();
    // Only feedback still waiting, one decision at a time: a second Send finds it gone.
    let _deciding = app.deciding_feedback.lock().await;
    let decided = tokio::task::spawn_blocking(move || match (send, note) {
        (true, Some(n)) => (apps.feedback_step(&s, &feedback::Event::Edited(id, n))).pop(),
        (true, None) => apps.waiting_one(&s, id),
        (false, note) => (apps.feedback_step(&s, &feedback::Event::Dismissed(id, note))).pop(),
    });
    let Some(held) = decided.await.expect("deciding feedback doesn't panic") else {
        return (StatusCode::NOT_FOUND, "no such feedback waiting").into_response();
    };
    // Sent, it stays as a record of its task; if it can't go, it waits, with why.
    if send && !app.take_feedback(slug, held).await {
        return (StatusCode::CONFLICT, "it couldn't go now; see why on it").into_response();
    }
    StatusCode::NO_CONTENT.into_response()
}

/// How long publishing a draft waits for its worker's `gh` to check and merge the PR.
const MERGE_WAIT: Duration = Duration::from_secs(150);

/// `{"id": draft}`: publish `slug`'s draft, approving its review (202: its PR merges when it can,
/// then the release goes live), or reject it (its PR is closed, the draft goes). Full scope,
/// and the app's owner only. One decision or proposal at a time.
async fn decide_draft(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path((slug, action)): Path<(String, String)>,
    body: Bytes,
) -> Response {
    let publish = match action.as_str() {
        "publish" => true,
        "discard" => false,
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    let apps = match admit_owner(&app, &headers, peer, &slug).await {
        Ok(a) => a,
        Err(refused) => return refused.into_response(),
    };
    #[derive(serde::Deserialize)]
    struct Decide {
        id: uuid::Uuid,
    }
    let id = match serde_json::from_slice::<Decide>(&body) {
        Ok(d) => d.id,
        Err(e) => return (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    };
    let _deciding = app.drafting.lock().await;
    let (a, s) = (apps.clone(), slug.clone());
    let draft = tokio::task::spawn_blocking(move || a.draft(&s)).await;
    let draft = draft.expect("reading a draft doesn't panic");
    let Some(draft) = draft.filter(|d| d.id == id) else {
        return (StatusCode::CONFLICT, "that draft was replaced or decided").into_response();
    };
    // Publish approves its review: merge when it can, then live (see `review_done`).
    let cwd = match app.settings() {
        Ok(s) => s.apps.repo,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
    };
    let decided = app.transition(|l| {
        if l.review(id).is_none() {
            if let Some(r) = drafts::review(&slug, &draft, cwd) {
                l.open_review(r);
            }
        }
        match publish {
            true => l.approve_review(id),
            false => l.reject_review(id),
        }
        .map_or_else(|why| (Err(why), vec![]), |effects| (Ok(()), effects))
    });
    match decided {
        Ok(()) if publish => StatusCode::ACCEPTED.into_response(),
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(why) => (StatusCode::CONFLICT, why).into_response(),
    }
}

/// Start a task that builds or changes an app ([`mis_types::AppTask`]), in the settings' apps
/// repo: 201 `{"task": id}`, 400 with why not. Full scope only.
async fn new_app_task(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if let Err(refused) = app.admit_full(&headers, peer, "/api/apps").await {
        return refused.into_response();
    }
    let t: mis_types::AppTask = match serde_json::from_slice(&body) {
        Ok(t) => t,
        Err(e) => return (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    };
    let requester = app.requester(&headers).await;
    match app.start_app_task(t, requester).await {
        Ok(task) => (
            StatusCode::CREATED,
            Json(serde_json::json!({ "task": task })),
        )
            .into_response(),
        Err(why) => (StatusCode::BAD_REQUEST, why).into_response(),
    }
}

/// The board `/api/boards/{kind}/{id}` names, if boards are on. Reading takes any scope;
/// changing one takes full scope, and an app's its owner.
async fn admit_board(
    app: &App,
    headers: &HeaderMap,
    peer: SocketAddr,
    (kind, id): (&str, &str),
    change: bool,
) -> Result<(Arc<boards::Boards>, boards::Owner), (StatusCode, &'static str)> {
    let owner = boards::Owner::parse(kind, id).ok_or((StatusCode::NOT_FOUND, "no such board"))?;
    match (&owner, change) {
        (_, false) if app.admit(headers, peer, "/api/boards").await => {}
        (_, false) => return Err((StatusCode::UNAUTHORIZED, "")),
        (boards::Owner::NewApp, true) => app.admit_full(headers, peer, "/api/boards").await?,
        (boards::Owner::App(slug), true) => {
            // Only an app that exists: else its folder would keep the board its Create sends.
            let (apps, s) = (admit_owner(app, headers, peer, slug).await?, slug.clone());
            let exists = tokio::task::spawn_blocking(move || apps.exists(&s)).await;
            if !exists.expect("listing releases doesn't panic") {
                return Err((StatusCode::NOT_FOUND, "no such app"));
            }
        }
    }
    let boards = app.boards.clone();
    let boards = boards.ok_or((StatusCode::SERVICE_UNAVAILABLE, "boards need a state dir"))?;
    Ok((boards, owner))
}

/// A board ([`Board`]), oldest item first; empty if nothing was added.
async fn get_board(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path((kind, id)): Path<(String, String)>,
) -> Response {
    match admit_board(&app, &headers, peer, (&kind, &id), false).await {
        Ok((boards, owner)) => {
            let board = tokio::task::spawn_blocking(move || boards.get(&owner)).await;
            Json(board.expect("reading a board doesn't panic")).into_response()
        }
        Err(refused) => refused.into_response(),
    }
}

/// Add a [`NewBoardItem`]: an upload is kept with the board (it no longer expires). 201 with
/// the [`BoardItem`], or 400 with why not.
async fn add_board_item(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path((kind, id)): Path<(String, String)>,
    body: Bytes,
) -> Response {
    let (boards, owner) = match admit_board(&app, &headers, peer, (&kind, &id), true).await {
        Ok(b) => b,
        Err(refused) => return refused.into_response(),
    };
    let new: NewBoardItem = match serde_json::from_slice(&body) {
        Ok(n) => n,
        Err(e) => return (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    };
    let uploads = app.images.clone();
    let added = tokio::task::spawn_blocking(move || {
        let (what, bytes) = match new {
            NewBoardItem::Ref(r) => (BoardRef::Ref(r), None),
            NewBoardItem::Upload { upload } => {
                let store = uploads.ok_or("attachments are off")?;
                let (kind, bytes) = store.read(upload).ok_or("no such upload")?;
                let name = store.name(upload, kind);
                let what = BoardRef::File {
                    name,
                    bytes: bytes.len() as u64,
                };
                (what, Some(bytes))
            }
        };
        boards.add(&owner, what, bytes.as_deref(), unix_ms())
    });
    match added.await.expect("adding to a board doesn't panic") {
        Ok(item) => (StatusCode::CREATED, Json(item)).into_response(),
        Err(why) => (StatusCode::BAD_REQUEST, why).into_response(),
    }
}

/// A board file item's bytes, served as uploads are ([`image`]).
async fn board_file(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path((kind, id, item)): Path<(String, String, uuid::Uuid)>,
) -> Response {
    let (boards, owner) = match admit_board(&app, &headers, peer, (&kind, &id), false).await {
        Ok(b) => b,
        Err(refused) => return refused.into_response(),
    };
    let file = tokio::task::spawn_blocking(move || boards.file(&owner, item)).await;
    match file.expect("reading a board doesn't panic") {
        Some((kind, name, bytes)) => served(kind, &name, bytes),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// Drop an item and its file: 204, or 404.
async fn remove_board_item(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path((kind, id, item)): Path<(String, String, uuid::Uuid)>,
) -> Response {
    let (boards, owner) = match admit_board(&app, &headers, peer, (&kind, &id), true).await {
        Ok(b) => b,
        Err(refused) => return refused.into_response(),
    };
    let gone = tokio::task::spawn_blocking(move || boards.remove(&owner, item)).await;
    match gone.expect("changing a board doesn't panic") {
        true => StatusCode::NO_CONTENT.into_response(),
        false => StatusCode::NOT_FOUND.into_response(),
    }
}

/// Send what's new on a board, with an [`AppTask`] (its request may be blank if there is some):
/// the new app's board creates the app (its board from then on); an app's goes as feedback
/// does ([`feedback::send`]), into its draft's thread, else a change task. 201 `{"task"}`,
/// its items marked sent; 409 if it can't go now (nothing marked); 400 with why not.
async fn send_board(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path((kind, id)): Path<(String, String)>,
    body: Bytes,
) -> Response {
    let (boards, owner) = match admit_board(&app, &headers, peer, (&kind, &id), true).await {
        Ok(b) => b,
        Err(refused) => return refused.into_response(),
    };
    let mut t: AppTask = match serde_json::from_slice(&body) {
        Ok(t) => t,
        Err(e) => return (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    };
    let uploads = app.images.clone();
    let _sending = app.sending.lock().await;
    // Its new files go as uploads, like any task's; one that can't be read stops it all.
    let (b, o) = (boards.clone(), owner.clone());
    let copied = tokio::task::spawn_blocking(move || {
        let (ids, files, refs) = boards::unsent(&b.get(&o));
        let uploaded = (files.iter())
            .map(|(id, name)| match (b.file(&o, *id), &uploads) {
                (Some((kind, name, bytes)), Some(up)) => up.store(kind, &bytes, Some(&name)),
                (None, _) => Err(std::io::Error::other(format!("{name} is gone"))),
                (_, None) => Err(std::io::Error::other("attachments are off")),
            })
            .collect::<std::io::Result<Vec<_>>>();
        uploaded.map(|up| (ids, up, refs))
    });
    let (sent, uploaded, refs) = match copied.await.expect("reading a board doesn't panic") {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("sending a board: {e}");
            let why = format!("couldn't send its files: {e}");
            return (StatusCode::INTERNAL_SERVER_ERROR, why).into_response();
        }
    };
    t.images.extend(uploaded);
    t.references.extend(refs);
    let started = match &owner {
        boards::Owner::NewApp => {
            t.change = false;
            let refs = !t.images.is_empty() || !t.references.is_empty();
            if t.request.trim().is_empty() && refs {
                t.request = "Make the app these references describe.".into();
            }
            let requester = app.requester(&headers).await;
            app.start_app_task(t, requester)
                .await
                .map_err(|w| (StatusCode::BAD_REQUEST, w))
        }
        boards::Owner::App(slug) => app.update_app(slug, t).await,
    };
    let task = match started {
        Ok(task) => task,
        Err((status, why)) => return (status, why).into_response(),
    };
    let thread = (owner == boards::Owner::NewApp).then_some(task);
    let marked = tokio::task::spawn_blocking(move || boards.sent(&owner, &sent, thread)).await;
    if let Ok(Err(e)) = marked {
        tracing::warn!("marking a board sent: {e}");
    }
    (
        StatusCode::CREATED,
        Json(serde_json::json!({ "task": task })),
    )
        .into_response()
}

/// Start a task that starts a project ([`mis_types::ProjectTask`]) in the settings' apps repo
/// (the mis-notes checkout): 201 `{"task": id}`, 400 with why not (a slug the notes clone
/// already has, too). Full scope only.
async fn new_project_task(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if let Err(refused) = app.admit_full(&headers, peer, "/api/projects/tasks").await {
        return refused.into_response();
    }
    let t: mis_types::ProjectTask = match serde_json::from_slice(&body) {
        Ok(t) => t,
        Err(e) => return (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    };
    let prompt = match project_tasks::prompt(&t) {
        Ok(p) => p,
        Err(why) => return (StatusCode::BAD_REQUEST, why).into_response(),
    };
    // The clone may lag the remote; the agent checks again after a fetch.
    if let Some(notes) = app.notes.clone() {
        let slug = t.slug.trim().to_string();
        let read = tokio::task::spawn_blocking(move || {
            let (list, _) = projects::list(notes.clone_dir());
            let folders = projects::folders(notes.clone_dir());
            projects::taken(&list, &folders, &slug).map(|at| format!("`{slug}` is taken: {at}"))
        });
        if let Some(why) = read.await.expect("reads") {
            return (StatusCode::BAD_REQUEST, why).into_response();
        }
    }
    // On the apps machine, as app tasks: it has the mis-notes checkout. No binding: no app token.
    let pick = (t.harness, t.model, t.worker);
    match app.submit_on_apps_machine(prompt, pick, vec![], None) {
        Ok(task) => (
            StatusCode::CREATED,
            Json(serde_json::json!({ "task": task })),
        )
            .into_response(),
        Err(why) => (StatusCode::BAD_REQUEST, why).into_response(),
    }
}

#[derive(serde::Deserialize)]
struct PublishParams {
    #[serde(default)]
    activate: bool,
}

/// The orchestrator's [`mis_types::Settings`]; defaults where none are saved. Full scope only.
async fn get_settings(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    if let Err(refused) = app.admit_full(&headers, peer, "/api/settings").await {
        return refused.into_response();
    }
    match app.settings() {
        Ok(s) => Json(s).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
    }
}

/// Replace all the settings with the body's (a key left out takes its default): 204, or 400
/// with why not. Full scope only; 404 without a state dir to keep them in.
async fn set_settings(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if let Err(refused) = app.admit_full(&headers, peer, "/api/settings").await {
        return refused.into_response();
    }
    let Some(dir) = app.ledger_dir.clone() else {
        return (StatusCode::NOT_FOUND, "settings need a state dir").into_response();
    };
    let new = serde_json::from_slice(&body).map_err(|e| e.to_string());
    let new = match new.and_then(settings::clean) {
        Ok(s) => s,
        Err(why) => return (StatusCode::BAD_REQUEST, why).into_response(),
    };
    // One save at a time, so the ledger ends on the default the file does.
    static SAVING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _one = SAVING.lock().await;
    let default = new.default_harness.clone();
    match tokio::task::spawn_blocking(move || settings::save(&dir, &new)).await {
        Ok(Ok(())) => {
            app.transition(|l| ((), l.set_default_harness(default)));
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(Err(e)) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

/// A `.tar.gz` bundle (raw body) as `slug`'s next release; `?activate=true` makes it live.
/// Replies 201 `{"release": n}`. Full scope, or a running app task's token within its
/// binding ([`app_grant::publish`]): 403 outside it, 409 creating an app that exists.
async fn publish_app(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(slug): Path<String>,
    Params(params): Params<PublishParams>,
    body: axum::body::Body,
) -> Response {
    let task = match admit_staging(&app, &headers, peer).await {
        Ok(t) => t,
        Err(refused) => return refused.into_response(),
    };
    let Some(apps) = app.apps.clone() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "apps are off: no state dir",
        )
            .into_response();
    };
    if !apps::valid_slug(&slug) {
        let why = "app names are a-z, 0-9 and -, up to 32, starting with a letter or digit";
        return (StatusCode::BAD_REQUEST, why).into_response();
    }
    let Ok(bytes) = axum::body::to_bytes(body, apps::MAX_ARCHIVE).await else {
        let why = format!("bundles are limited to {} MiB", apps::MAX_BYTES >> 20);
        return (StatusCode::PAYLOAD_TOO_LARGE, why).into_response();
    };
    // An app task creates at most one app: creates wait their turn, and each re-reads the
    // binding the one before may have bound.
    let _creating = match task {
        Some(_) => Some(app.creating.clone().lock_owned().await),
        None => None,
    };
    let bound = match task.map(|t| app.ledger().app_binding(t)) {
        None => None,
        Some(None) => return StatusCode::UNAUTHORIZED.into_response(),
        Some(b) => b,
    };
    let target = match &bound {
        None => apps::Target::Any,
        Some(b) => match app_grant::publish(b, &slug, params.activate) {
            Ok(target) => target,
            Err(why) => return (StatusCode::FORBIDDEN, why).into_response(),
        },
    };
    // A create reserves its slug, saved before the app is written: after a crash between the
    // two, the thread can go on only with that app (its `created_by` lets it), never make another.
    let creating = bound.filter(|_| matches!(target, apps::Target::New { .. }));
    if let Some(b) = creating.as_ref().filter(|b| b.slug.is_none()) {
        // Not a name in use (a full-token publish racing in is undone below).
        let (a, s, thread) = (apps.clone(), slug.clone(), b.thread);
        let taken = tokio::task::spawn_blocking(move || a.exists(&s) && !a.created_by(&s, thread));
        if taken.await.expect("listing releases doesn't panic") {
            let why =
                format!("{slug} exists: this task makes a new app, which needs a name of its own");
            return (StatusCode::CONFLICT, why).into_response();
        }
        app.ledger().rebind(&app_grant::reserve(b.clone(), &slug));
        if !app.save() {
            app.ledger().rebind(b);
            let why = "couldn't save the task history; nothing was published";
            return (StatusCode::INTERNAL_SERVER_ERROR, why).into_response();
        }
    }
    let at = unix_ms();
    let (to, activate) = (slug.clone(), params.activate);
    let published = tokio::task::spawn_blocking(move || {
        let bundle = apps::unpack(&bytes).map_err(|why| (StatusCode::BAD_REQUEST, why))?;
        let n = apps.publish_to(&to, &bundle, at, activate, target);
        n.map_err(|e| match e {
            apps::PublishError::NoSuchApp => (StatusCode::NOT_FOUND, "no such app".into()),
            apps::PublishError::Exists => (
                StatusCode::CONFLICT,
                format!("{to} exists: this task makes a new app, which needs a name of its own"),
            ),
            apps::PublishError::Io(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")),
        })
    });
    let published = published.await.expect("publish doesn't panic");
    if let Some(b) = creating {
        // Created: bound to it. Not: the reservation is undone, as nothing was written.
        let b = match &published {
            Ok(_) => app_grant::created(b, &slug),
            Err(_) => b,
        };
        app.ledger().rebind(&b);
        app.save();
        // The board its Create sent becomes the new app's.
        if let (Some(boards), Ok(_)) = (&app.boards, &published) {
            boards.adopt(b.thread, &slug);
        }
    }
    match published {
        Ok(n) => (
            StatusCode::CREATED,
            Json(serde_json::json!({ "release": n })),
        )
            .into_response(),
        Err((status, why)) => {
            if status.is_server_error() {
                tracing::warn!("publishing an app: {why}");
            }
            (status, why).into_response()
        }
    }
}

/// `{"release": n}` becomes `slug`'s live release; an earlier n reverts. Full scope only.
async fn activate_app(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(slug): Path<String>,
    body: Bytes,
) -> Response {
    if let Err(refused) = app.admit_full(&headers, peer, "/api/apps").await {
        return refused.into_response();
    }
    let Some(apps) = &app.apps else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "apps are off: no state dir",
        )
            .into_response();
    };
    #[derive(serde::Deserialize)]
    struct Activate {
        release: u32,
    }
    let n = match serde_json::from_slice::<Activate>(&body) {
        Ok(a) => a.release,
        Err(e) => return (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    };
    if !apps::valid_slug(&slug) {
        return (StatusCode::NOT_FOUND, "no such release").into_response();
    }
    let apps = apps.clone();
    let at = unix_ms();
    let activated = tokio::task::spawn_blocking(move || apps.activate(&slug, n, at));
    match activated.await.expect("activating doesn't panic") {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(apps::ActivateError::NoSuchRelease) => {
            (StatusCode::NOT_FOUND, "no such release").into_response()
        }
        Err(apps::ActivateError::Io(e)) => {
            tracing::warn!("activating an app: {e}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Share an app with an email as a role, or (`role: null`) stop sharing it; its members after.
async fn set_app_member(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(slug): Path<String>,
    body: Bytes,
) -> Response {
    if let Err(refused) = app.admit_full(&headers, peer, "/api/apps").await {
        return refused.into_response();
    }
    let Some(apps) = &app.apps else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "apps are off: no state dir",
        )
            .into_response();
    };
    let change = match serde_json::from_slice::<mis_types::SetMember>(&body) {
        Ok(c) => c,
        Err(e) => return (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    };
    if !apps::valid_slug(&slug) {
        return (StatusCode::NOT_FOUND, "no such app").into_response();
    }
    let apps = apps.clone();
    let set =
        tokio::task::spawn_blocking(move || apps.set_member(&slug, &change.email, change.role));
    match set.await.expect("sharing doesn't panic") {
        Ok(members) => Json(members).into_response(),
        Err(apps::MemberError::NoSuchApp) => (StatusCode::NOT_FOUND, "no such app").into_response(),
        Err(apps::MemberError::Invalid(why)) => (StatusCode::BAD_REQUEST, why).into_response(),
        Err(apps::MemberError::Io(e)) => {
            tracing::warn!("sharing an app: {e}");
            (StatusCode::INTERNAL_SERVER_ERROR, e).into_response()
        }
    }
}

/// `slug`'s snapshots, oldest first (`Vec<AppBackup>`). Read-only, like the apps list.
async fn app_backups(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(slug): Path<String>,
) -> Response {
    if !app.admit(&headers, peer, "/api/apps").await {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let Some(apps) = app.apps.clone() else {
        let off = "apps are off: no state dir";
        return (StatusCode::SERVICE_UNAVAILABLE, off).into_response();
    };
    if !apps::valid_slug(&slug) {
        return (StatusCode::NOT_FOUND, "no such app").into_response();
    }
    let list = tokio::task::spawn_blocking(move || apps.backups(&slug));
    match list.await.expect("listing backups doesn't panic") {
        Some(list) => Json(list).into_response(),
        None => (StatusCode::NOT_FOUND, "no such app").into_response(),
    }
}

#[derive(serde::Deserialize)]
struct RecordsParams {
    /// A [`RecordQuery`] as JSON (list only).
    q: Option<String>,
    /// Whose `me` records to read: an email. Required for the `me` space, ignored for `shared`.
    user: Option<String>,
}

/// The records store and the owner key for `space` (the user for `me`), or the refusal.
fn records_scope(
    app: &App,
    slug: &str,
    space: Space,
    user: Option<&str>,
) -> Result<(Arc<apps::Apps>, String), (StatusCode, &'static str)> {
    let Some(apps) = app.apps.clone() else {
        let off = "apps are off: no state dir";
        return Err((StatusCode::SERVICE_UNAVAILABLE, off));
    };
    if !apps::valid_slug(slug) || apps.live(slug).is_none() {
        return Err((StatusCode::NOT_FOUND, "no such app"));
    }
    // Subjects are trimmed and lowercased where they sign in (`app_access`); match that.
    let user = user.map(|u| u.trim().to_ascii_lowercase());
    let owner = match (space, user.as_deref().filter(|u| !u.is_empty())) {
        (Space::Me, None) => {
            return Err((StatusCode::BAD_REQUEST, "the me space needs ?user=<email>"))
        }
        (space, user) => records::owner(space, user.unwrap_or("")).to_string(),
    };
    Ok((apps, owner))
}

/// `GET /api/apps/{slug}/records/{space}/{collection}?q=&user=`: a [`Page`] of the live
/// app's records. Full scope only; reads, never writes.
async fn app_records(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path((slug, space, collection)): Path<(String, Space, String)>,
    Params(p): Params<RecordsParams>,
) -> Response {
    if let Err(refused) = app.admit_full(&headers, peer, "/api/apps").await {
        return refused.into_response();
    }
    let (apps, owner) = match records_scope(&app, &slug, space, p.user.as_deref()) {
        Ok(x) => x,
        Err(r) => return r.into_response(),
    };
    let q: RecordQuery = match p.q.as_deref().map(serde_json::from_str).transpose() {
        Ok(q) => q.unwrap_or_default(),
        Err(e) => return (StatusCode::BAD_REQUEST, format!("q: {e}")).into_response(),
    };
    let c = match records::compile(space, &owner, &collection, &q) {
        Ok(c) => c,
        Err(why) => return (StatusCode::BAD_REQUEST, why).into_response(),
    };
    let read = tokio::task::spawn_blocking(move || apps.records().list(&slug, &q, &c));
    match read.await.expect("reading records doesn't panic") {
        Ok(page) => Json(page).into_response(),
        Err(e) => {
            tracing::error!("records list: {e:#}");
            (StatusCode::INTERNAL_SERVER_ERROR, "records unavailable").into_response()
        }
    }
}

/// `GET /api/apps/{slug}/records/{space}/{collection}/{id}?user=`: an [`Envelope`], 404 if
/// there is none. Full scope only.
async fn app_record(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path((slug, space, collection, id)): Path<(String, Space, String, String)>,
    Params(p): Params<RecordsParams>,
) -> Response {
    if let Err(refused) = app.admit_full(&headers, peer, "/api/apps").await {
        return refused.into_response();
    }
    let (apps, owner) = match records_scope(&app, &slug, space, p.user.as_deref()) {
        Ok(x) => x,
        Err(r) => return r.into_response(),
    };
    if !records::valid_collection(&collection) || !records::valid_id(&id) {
        return (StatusCode::BAD_REQUEST, "bad collection or id").into_response();
    }
    let read = tokio::task::spawn_blocking(move || {
        apps.records().get(&slug, space, &owner, &collection, &id)
    });
    match read.await.expect("reading records doesn't panic") {
        Ok(Some(e)) => Json(e).into_response(),
        Ok(None) => (StatusCode::NOT_FOUND, "no such record").into_response(),
        Err(e) => {
            tracing::error!("records get: {e:#}");
            (StatusCode::INTERNAL_SERVER_ERROR, "records unavailable").into_response()
        }
    }
}

/// Snapshot `slug`'s records now: 201 with the `AppBackup`. Full scope only.
async fn back_up_app(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(slug): Path<String>,
) -> Response {
    if let Err(refused) = app.admit_full(&headers, peer, "/api/apps").await {
        return refused.into_response();
    }
    let Some(apps) = app.apps.clone() else {
        let off = "apps are off: no state dir";
        return (StatusCode::SERVICE_UNAVAILABLE, off).into_response();
    };
    if !apps::valid_slug(&slug) {
        return (StatusCode::NOT_FOUND, "no such app").into_response();
    }
    let at = unix_ms();
    let made = tokio::task::spawn_blocking(move || apps.backup(&slug, at));
    match made.await.expect("backing up doesn't panic") {
        Ok(Some(b)) => (StatusCode::CREATED, Json(b)).into_response(),
        Ok(None) => (StatusCode::CONFLICT, "nothing to back up: no records yet").into_response(),
        Err(e) => backup_refused(e),
    }
}

/// `RestoreBackup` into `slug`; replies `Restored` (the pre-restore snapshot). Full scope only.
async fn restore_app(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(slug): Path<String>,
    body: Bytes,
) -> Response {
    if let Err(refused) = app.admit_full(&headers, peer, "/api/apps").await {
        return refused.into_response();
    }
    let Some(apps) = app.apps.clone() else {
        let off = "apps are off: no state dir";
        return (StatusCode::SERVICE_UNAVAILABLE, off).into_response();
    };
    let req = match serde_json::from_slice::<mis_types::RestoreBackup>(&body) {
        Ok(r) => r,
        Err(e) => return (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    };
    if !apps::valid_slug(&slug) {
        return (StatusCode::NOT_FOUND, "no such app").into_response();
    }
    let at = unix_ms();
    let restored =
        tokio::task::spawn_blocking(move || apps.restore(&slug, &req.backup, req.with_policy, at));
    match restored.await.expect("restoring doesn't panic") {
        Ok(r) => Json(r).into_response(),
        Err(e) => backup_refused(e),
    }
}

fn backup_refused(e: backups::BackupError) -> Response {
    use backups::BackupError::*;
    match e {
        NoSuchApp => (StatusCode::NOT_FOUND, "no such app").into_response(),
        NoSuchBackup => (StatusCode::NOT_FOUND, "no such backup").into_response(),
        BadName => (StatusCode::BAD_REQUEST, "not a backup name").into_response(),
        NotABackup => (StatusCode::BAD_REQUEST, "not an intact records backup").into_response(),
        Io(e) => {
            tracing::warn!("app backup: {e}");
            (StatusCode::INTERNAL_SERVER_ERROR, e).into_response()
        }
    }
}

/// An upload, for thumbnails, named in `Content-Disposition`. Never run as a page: text is
/// served as plain text and nothing loads. `id` parses as a Uuid, so it can't name a path.
async fn image(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<uuid::Uuid>,
) -> Response {
    if !app.admit(&headers, peer, "/api/images").await {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let Some(store) = app.images.as_ref() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match store.read(id) {
        Some((kind, bytes)) => served(kind, &store.name(id, kind), bytes),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// An upload's `bytes`, typed, named, and never run as a page.
fn served(kind: UploadKind, name: &str, bytes: Vec<u8>) -> Response {
    (
        [
            (header::CONTENT_TYPE, kind.mime().to_string()),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff".into()),
            (header::CONTENT_SECURITY_POLICY, "default-src 'none'".into()),
            (header::CONTENT_DISPOSITION, disposition(name)),
        ],
        bytes,
    )
        .into_response()
}

/// `inline` with `name` as RFC 5987 `filename*`. A kept name holds no `/` (`images::clean_name`).
fn disposition(name: &str) -> String {
    format!("inline; filename*=UTF-8''{}", apps_http::url_path(name))
}

/// An evidence file, as stored: its sniffed type, never sniffed again by the
/// browser, and never run as a page (no scripts, styles or frames load).
async fn evidence_file(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<uuid::Uuid>,
) -> Response {
    if !app.admit(&headers, peer, "/api/evidence").await {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    match app.evidence.as_ref().and_then(|s| s.read(id)) {
        Some((kind, bytes)) => (
            [
                (header::CONTENT_TYPE, kind.content_type()),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
                (header::CONTENT_SECURITY_POLICY, "default-src 'none'"),
                (header::CONTENT_DISPOSITION, "inline"),
            ],
            bytes,
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// What a task changed in its repo (`TaskDiff`, base left out), as JSON; 404
/// until its worker sends one. Auth as for evidence.
async fn task_diff(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(task): Path<TaskId>,
) -> Response {
    if !app.admit(&headers, peer, "/api/tasks/diff").await {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    match app.evidence.as_ref().and_then(|s| s.read_diff(task)) {
        Some(json) => (
            [
                (header::CONTENT_TYPE, "application/json"),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
                (header::CONTENT_SECURITY_POLICY, "default-src 'none'"),
            ],
            json,
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

#[derive(serde::Deserialize)]
struct ListParams {
    /// Also list `claude -p` / `codex exec` runs.
    #[serde(default)]
    headless: bool,
}

/// Every worker's live sessions (`SessionRow`s) in Home's order, offline workers' as last
/// reported. Session data needs full access: read-only tokens get 403.
async fn live_sessions(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    if let Err(refused) = app.admit_full(&headers, peer, "/api/sessions").await {
        return refused.into_response();
    }
    Json(app.ledger().sessions()).into_response()
}

/// Worker `id`'s Claude and Codex sessions, newest first: read from its disk
/// now, never kept here. Full access only, like transcripts.
async fn sessions(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(id): Path<WorkerId>,
    Params(p): Params<ListParams>,
) -> Response {
    if let Err(refused) = app
        .admit_full(&headers, peer, "/api/workers/sessions")
        .await
    {
        return refused.into_response();
    }
    let query = Query::ListSessions {
        headless: p.headless,
    };
    match app.ask(id, query).await {
        Ok(Answer::Sessions { sessions }) => Json(sessions).into_response(),
        Ok(_) => StatusCode::BAD_GATEWAY.into_response(),
        Err(why) => why.into_response(),
    }
}

#[derive(serde::Deserialize)]
struct ReadParams {
    limit: Option<usize>,
}

/// Turns sent when `?limit=` is absent.
const TURNS: usize = 30;

/// The last turns of one session on worker `wid`, read from its disk now. `session`
/// must be a UUID (400 otherwise), so it can't name a path. Full access only.
async fn session(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path((wid, harness, id)): Path<(WorkerId, String, uuid::Uuid)>,
    Params(p): Params<ReadParams>,
) -> Response {
    if let Err(refused) = app
        .admit_full(&headers, peer, "/api/workers/sessions")
        .await
    {
        return refused.into_response();
    }
    let limit = p.limit.unwrap_or(TURNS).clamp(1, MAX_TURNS);
    match app
        .ask(wid, Query::ReadSession { harness, id, limit })
        .await
    {
        Ok(t @ Answer::Transcript { .. }) => Json(t).into_response(),
        Ok(Answer::NotFound) => (StatusCode::NOT_FOUND, "unknown session").into_response(),
        Ok(_) => StatusCode::BAD_GATEWAY.into_response(),
        Err(why) => why.into_response(),
    }
}

#[derive(serde::Deserialize)]
struct SessionMessage {
    text: String,
    #[serde(default = "deliver")]
    mode: SendMode,
    /// The session's title, as listed, for the task's heading.
    #[serde(default)]
    title: Option<String>,
}

fn deliver() -> SendMode {
    SendMode::Deliver
}

/// Message one of worker `wid`'s sessions: a task, pinned there, that continues it.
/// Acting, like submitting a task: read-only tokens get 403. Replies `{"task": id}`.
async fn message(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path((wid, harness, session)): Path<(WorkerId, String, uuid::Uuid)>,
    body: Bytes,
) -> Response {
    if let Err(refused) = app
        .admit_full(&headers, peer, "/api/workers/sessions")
        .await
    {
        return refused.into_response();
    }
    let m = match serde_json::from_slice::<SessionMessage>(&body) {
        Ok(m) if m.mode == SendMode::Fork => {
            let why = "messages go into the session itself, not a copy";
            return (StatusCode::BAD_REQUEST, why).into_response();
        }
        Ok(m) if !m.text.trim().is_empty() => m,
        Ok(_) => return (StatusCode::BAD_REQUEST, "empty message").into_response(),
        Err(e) => return (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    };
    let to = SendTo {
        session,
        title: m.title.map(|t| first_line(&t, 120)),
        mode: m.mode,
    };
    let sent = app.transition(|l| match l.worker_conn(wid) {
        None => (
            Err((StatusCode::NOT_FOUND, "unknown worker".into())),
            vec![],
        ),
        Some(None) => (
            Err((StatusCode::SERVICE_UNAVAILABLE, "worker offline".into())),
            vec![],
        ),
        Some(Some(_)) => match l.send_to_session(wid, harness, m.text, to, vec![]) {
            Ok((id, effects)) => (Ok(id), effects),
            Err(why) => (Err((StatusCode::BAD_REQUEST, why)), vec![]),
        },
    });
    match sent {
        Ok(task) => Json(serde_json::json!({ "task": task })).into_response(),
        Err::<_, (StatusCode, String)>(why) => why.into_response(),
    }
}

/// Cancel a task. Acting, like submitting one: read-only tokens get 403. Replies
/// `{"task": id, "status": s}`: `cancelled`, or `running` while its worker stops it.
/// 404 for an unknown task; 409 when it already ended or its worker is offline.
async fn cancel(
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Path(task): Path<TaskId>,
) -> Response {
    if let Err(refused) = app.admit_full(&headers, peer, "/api/tasks/cancel").await {
        return refused.into_response();
    }
    let done = app.transition(|l| match l.cancel(task) {
        Ok((status, effects)) => (Ok(status), effects),
        Err(why) => (Err(why), vec![]),
    });
    match done {
        Ok(status) => Json(serde_json::json!({ "task": task, "status": status })).into_response(),
        Err(NotCancelled::Unknown) => (StatusCode::NOT_FOUND, "unknown task").into_response(),
        Err(NotCancelled::Finished(s)) => {
            let s = format!("{s:?}").to_lowercase();
            (StatusCode::CONFLICT, format!("already {s}")).into_response()
        }
        Err(NotCancelled::Offline) => {
            let why = "its worker is offline; cancel once it reconnects";
            (StatusCode::CONFLICT, why).into_response()
        }
    }
}

async fn ws_worker(
    ws: WebSocketUpgrade,
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if app.admit_scope(&headers, peer, "/ws/worker").await != Some(Scope::Full) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    ws.max_frame_size(WORKER_FRAME)
        .on_upgrade(move |sock| worker_conn(sock, app))
        .into_response()
}

async fn ws_client(
    ws: WebSocketUpgrade,
    State(app): State<App>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let Some(scope) = app.admit_scope(&headers, peer, "/ws/client").await else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    // Browsers abort unless the server echoes a protocol they offered.
    ws.protocols(["bearer"])
        .on_upgrade(move |sock| client_conn(sock, app, scope))
        .into_response()
}

async fn recv_json<T: serde::de::DeserializeOwned>(sock: &mut WebSocket) -> Option<T> {
    while let Some(Ok(msg)) = sock.next().await {
        if let Message::Text(t) = msg {
            match serde_json::from_str(&t) {
                Ok(v) => return Some(v),
                Err(e) => tracing::warn!("bad message: {e}"),
            }
        }
    }
    None
}

async fn send_json<T: serde::Serialize>(sock: &mut WebSocket, v: &T) -> bool {
    sock.send(Message::Text(serde_json::to_string(v).unwrap().into()))
        .await
        .is_ok()
}

async fn worker_conn(mut sock: WebSocket, app: App) {
    let Some(WorkerMsg::Hello {
        id: wid,
        info,
        running,
    }) = recv_json::<WorkerMsg>(&mut sock).await
    else {
        return;
    };
    let (tx, mut rx) = mpsc::unbounded_channel();
    let conn = app.open_conn(tx);
    let unknown = app.transition(|l| l.connect(wid, info, &running, conn, app.now()));
    tracing::info!(%wid, conn, ?running, "worker joined");
    if !unknown.is_empty() {
        tracing::warn!(%wid, ?unknown, "worker reports tasks unknown to this orchestrator");
    }
    let welcome = OrchMsg::Welcome {
        id: wid,
        version: Some(VERSION.into()),
        channel: app.channel,
    };
    if send_json(&mut sock, &welcome).await {
        loop {
            tokio::select! {
                out = rx.recv() => match out {
                    Some(out) => if !send_json(&mut sock, &out).await { break; },
                    None => break, // closed by `Effect::Close`
                },
                incoming = recv_json::<WorkerMsg>(&mut sock) => match incoming {
                    Some(WorkerMsg::Event { task, event: AgentEvent::Artifact(draft) }) => {
                        app.attach(wid, conn, task, draft).await;
                    }
                    Some(WorkerMsg::Event { task, event: AgentEvent::Diff(diff) }) => {
                        app.diffed(wid, conn, task, diff).await;
                    }
                    Some(WorkerMsg::Event { task, event }) => {
                        app.transition(|l| ((), l.event(wid, conn, task, event)));
                    }
                    Some(WorkerMsg::Stats(stats)) => {
                        let now = app.now();
                        app.transition(|l| ((), l.worker_stats(wid, conn, stats, now, unix_secs())));
                    }
                    Some(WorkerMsg::PrStatus { task, url, status }) => {
                        app.transition(|l| ((), l.pr_status(wid, conn, task, &url, status)));
                    }
                    Some(WorkerMsg::PrUnavailable { task, why }) => {
                        app.transition(|l| ((), l.pr_unavailable(wid, conn, task, &why)));
                    }
                    Some(WorkerMsg::Purpose { purpose }) => {
                        app.transition(|l| ((), l.worker_purpose(wid, conn, purpose)));
                    }
                    Some(WorkerMsg::PurposeFailed { why }) => {
                        app.transition(|l| ((), l.purpose_failed(wid, conn, &why)));
                    }
                    Some(WorkerMsg::Update { update }) => {
                        app.transition(|l| ((), l.worker_update(wid, conn, update)));
                    }
                    Some(WorkerMsg::ApprovalRequest { task, approval }) => {
                        app.transition(|l| ((), l.approval_request(wid, conn, task, approval)));
                    }
                    Some(WorkerMsg::ApprovalClosed { task, id }) => {
                        app.transition(|l| ((), l.approval_closed(wid, conn, task, id)));
                    }
                    Some(WorkerMsg::Permissions { permissions }) => {
                        app.transition(|l| ((), l.worker_permissions(wid, conn, permissions)));
                    }
                    Some(WorkerMsg::Answer { req, answer }) => app.answered(conn, req, answer),
                    Some(WorkerMsg::LiveSessions { sessions }) => {
                        app.transition(|l| ((), l.live_sessions(wid, conn, sessions)));
                    }
                    Some(WorkerMsg::Hello { .. }) => {}
                    None => break,
                }
            }
        }
    }
    tracing::info!(%wid, conn, "worker left");
    app.close_conn(wid, conn);
}

/// Next broadcast event; a lagged subscriber gets an Error instead of silently stalling.
async fn next_event(sub: Option<&mut broadcast::Receiver<ServerMsg>>) -> ServerMsg {
    let Some(r) = sub else {
        return std::future::pending().await;
    };
    loop {
        match r.recv().await {
            Ok(ev) => return ev,
            Err(broadcast::error::RecvError::Lagged(n)) => {
                return ServerMsg::Error {
                    message: format!("dropped {n} events; re-run status"),
                }
            }
            Err(broadcast::error::RecvError::Closed) => std::future::pending().await,
        }
    }
}

async fn client_conn(mut sock: WebSocket, app: App, scope: Scope) {
    let mut sub: Option<broadcast::Receiver<ServerMsg>> = None;
    // Sent `WatchSessions`: gets `ServerMsg::Sessions`, which others never see.
    let mut watching = false;
    let start = tokio::time::Instant::now() + app.ping_every;
    let mut ping = tokio::time::interval_at(start, app.ping_every);
    loop {
        // Drain queued events before handling a request, so a `Show` snapshot is not
        // followed by stale copies of events it already contains.
        tokio::select! {
            biased;
            ev = next_event(sub.as_mut()) => {
                if matches!(ev, ServerMsg::Sessions { .. }) && !watching { continue; }
                if !send_json(&mut sock, &ev).await { break; }
            }
            _ = ping.tick() => {
                if sock.send(Message::Ping(Bytes::new())).await.is_err() { break; }
            }
            incoming = recv_json::<ClientMsg>(&mut sock) => match incoming {
                Some(msg) if !scope::allowed(scope, &msg) => {
                    let refused = ServerMsg::Error { message: "read-only token".into() };
                    send_json(&mut sock, &refused).await;
                }
                Some(ClientMsg::Status) => {
                    let status = app.ledger().status();
                    send_json(&mut sock, &status).await;
                }
                Some(ClientMsg::Submit { prompt, cwd, harness, model, reply_to, images, worker }) => {
                    let planner = app.planner.is_some();
                    let model = model.filter(|m| !m.trim().is_empty());
                    // A chosen model skips the planner, which could pick a harness that
                    // doesn't know it: `submit_to` runs one that lists it.
                    let unplanned = !planner || model.is_some();
                    let task = app.check_images(&images).and_then(|()| {
                        app.transition(|l| {
                            let r = match (reply_to, worker) {
                                (Some(parent), _) => l.reply(parent, prompt, images, planner),
                                (None, w) => l.submit_to(prompt, cwd, harness, model, images, w, unplanned),
                            };
                            match r {
                                Ok((task, effects)) => (Ok(task), effects),
                                Err(why) => (Err(why), vec![]),
                            }
                        })
                    });
                    let reply = match task {
                        Ok(task) => ServerMsg::Submitted { task },
                        Err(message) => ServerMsg::Error { message },
                    };
                    send_json(&mut sock, &reply).await;
                }
                Some(ClientMsg::Subscribe) => sub = Some(app.events.subscribe()),
                Some(ClientMsg::WatchSessions) => {
                    if !watching {
                        watching = true;
                        app.watchers.fetch_add(1, Ordering::Relaxed);
                    }
                    // Subscribed first, so no change after this snapshot is missed.
                    sub.get_or_insert_with(|| app.events.subscribe());
                    // Not counted as pushed: a change still in flight reaches everyone.
                    let sessions = app.ledger().sessions();
                    send_json(&mut sock, &ServerMsg::Sessions { sessions }).await;
                }
                Some(ClientMsg::Seen { task }) => app.transition(|l| ((), l.seen(task))),
                Some(ClientMsg::Show { task: id }) => {
                    let reply = {
                        let ledger = app.ledger();
                        match ledger.show(id) {
                            Some((task, events, truncated)) => ServerMsg::TaskDetail {
                                task,
                                events: events.to_vec(),
                                truncated,
                                partial: ledger.partial(id),
                            },
                            None => ServerMsg::Error { message: format!("unknown task {id}") },
                        }
                    };
                    send_json(&mut sock, &reply).await;
                }
                Some(ClientMsg::PushSubscribe { endpoint, p256dh, auth }) => {
                    let sub = push::Subscription { endpoint, p256dh, auth };
                    let refused = match &app.push {
                        Some(p) => p.subscribe(sub).err(),
                        None => Some("push notifications are off".into()),
                    };
                    if let Some(message) = refused {
                        send_json(&mut sock, &ServerMsg::Error { message }).await;
                    }
                }
                Some(ClientMsg::PushUnsubscribe { endpoint }) => {
                    if let Some(p) = &app.push {
                        p.unsubscribe(&endpoint);
                    }
                }
                Some(ClientMsg::SetPurpose { worker, purpose }) => {
                    let refused = app.transition(|l| match l.set_purpose(worker, &purpose) {
                        Ok(effects) => (None, effects),
                        Err(why) => (Some(why), vec![]),
                    });
                    if let Some(message) = refused {
                        send_json(&mut sock, &ServerMsg::Error { message }).await;
                    }
                }
                Some(ClientMsg::Approve { task, id, decision }) => {
                    let refused = app.transition(|l| match l.approve(task, id, decision) {
                        Ok(effects) => (None, effects),
                        Err(why) => (Some(why), vec![]),
                    });
                    if let Some(message) = refused {
                        send_json(&mut sock, &ServerMsg::Error { message }).await;
                    }
                }
                Some(ClientMsg::SuggestPurpose { worker }) => {
                    let refused = match app.drafter {
                        None => Some("suggestions need the planner (claude on the orchestrator)".into()),
                        Some(_) => app.transition(|l| match l.suggest_purpose(worker) {
                            Ok(effects) => (None, effects),
                            Err(why) => (Some(why.to_string()), vec![]),
                        }),
                    };
                    if let Some(message) = refused {
                        send_json(&mut sock, &ServerMsg::Error { message }).await;
                    }
                }
                Some(ClientMsg::SessionBell { worker, harness, id, on }) => {
                    let key = ledger::SessionKey { worker, harness, id };
                    let refused = app.transition(|l| match l.session_bell(key, on) {
                        Ok(effects) => (None, effects),
                        Err(why) => (Some(why), vec![]),
                    });
                    if let Some(message) = refused {
                        send_json(&mut sock, &ServerMsg::Error { message }).await;
                    }
                }
                Some(ClientMsg::RefreshEvidence { task }) => {
                    let refused = app.transition(|l| match l.refresh_evidence(task) {
                        Ok(effects) => (None, effects),
                        Err(why) => (Some(why), vec![]),
                    });
                    if let Some(message) = refused {
                        send_json(&mut sock, &ServerMsg::Error { message }).await;
                    }
                }
                None => break,
            },
        }
    }
    if watching {
        app.watchers.fetch_sub(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(xs: &[&str]) -> Vec<String> {
        xs.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn no_origin_is_allowed() {
        assert!(origin_allowed(None, &[]));
        assert!(origin_allowed(None, &list(&["https://x.com"])));
    }

    #[test]
    fn origin_must_match_exactly() {
        let allowed = list(&["https://x.com", "http://localhost:3000"]);
        assert!(origin_allowed(Some("https://x.com"), &allowed));
        assert!(origin_allowed(Some("http://localhost:3000"), &allowed));
        for o in [
            "https://evil.example",
            "http://x.com",
            "https://X.com",
            "https://x.com/",
            "https://x.com:8443",
            "https://x.com.evil.example",
            "http://localhost:3001",
            "null",
        ] {
            assert!(!origin_allowed(Some(o), &allowed), "{o}");
        }
        assert!(!origin_allowed(Some("https://x.com"), &[]));
    }

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        pairs
            .iter()
            .map(|(k, v)| (axum::http::HeaderName::from_static(k), v.parse().unwrap()))
            .collect()
    }

    #[test]
    fn bearer_from_either_header() {
        let b = |pairs: &[(&'static str, &str)]| bearer_from(&headers(pairs)).map(str::to_owned);
        assert_eq!(b(&[("authorization", "Bearer s")]).as_deref(), Some("s"));
        assert_eq!(
            b(&[("sec-websocket-protocol", "bearer, s")]).as_deref(),
            Some("s")
        );
        assert_eq!(
            b(&[("sec-websocket-protocol", "bearer,s")]).as_deref(),
            Some("s")
        );
        assert_eq!(b(&[("authorization", "Basic s")]), None);
        assert_eq!(b(&[("sec-websocket-protocol", "bearer")]), None);
        assert_eq!(b(&[("sec-websocket-protocol", "chat, s")]), None);
        assert_eq!(b(&[("sec-websocket-protocol", "s, bearer")]), None);
        assert_eq!(b(&[]), None);
    }

    #[test]
    fn same_origin_matches_host() {
        assert!(same_origin("https://x:443", "x:443"));
        assert!(same_origin("http://127.0.0.1:7474", "127.0.0.1:7474"));
        assert!(same_origin("https://X.com", "x.com"));
        assert!(!same_origin("https://x:443", "y:443"));
        assert!(!same_origin("https://x:443", "x:444"));
        assert!(!same_origin("https://x.evil", "x"));
        assert!(!same_origin("null", "null"));
        assert!(!same_origin("x:443", "x:443"));
    }

    #[test]
    fn loopback_hosts() {
        for h in [
            "localhost:7474",
            "127.0.0.1:7474",
            "127.0.0.1",
            "[::1]:7474",
            "LOCALHOST",
        ] {
            assert!(loopback_host(h), "{h}");
        }
        for h in [
            "evil.com:7474",
            "192.168.1.2:7474",
            "localhost.evil.com",
            "",
        ] {
            assert!(!loopback_host(h), "{h}");
        }
    }

    #[test]
    fn authorized_combines_origin_and_token() {
        let lo: IpAddr = "127.0.0.1".parse().unwrap();
        let ok = |app: &App, pairs: &[(&'static str, &str)]| {
            app.authorized(&headers(pairs), lo, &Access::Off).is_some()
        };
        let open = App::new(None);
        // Same-origin page needs no allowlist entry.
        let local = [
            ("origin", "http://127.0.0.1:7474"),
            ("host", "127.0.0.1:7474"),
        ];
        assert!(ok(&open, &local));
        // No token: a rebound non-loopback name is not trusted as same-origin.
        let rebound = [
            ("origin", "http://evil.com:7474"),
            ("host", "evil.com:7474"),
        ];
        assert!(!ok(&open, &rebound));
        // Missing Host falls through to the (empty) allowlist.
        assert!(!ok(&open, &local[..1]));
        let t = App::new(Some("s".into()));
        let (o, h) = (("origin", "https://m.example"), ("host", "m.example"));
        assert!(ok(&t, &[o, h, ("sec-websocket-protocol", "bearer, s")]));
        assert!(!ok(&t, &[o, h, ("sec-websocket-protocol", "bearer, x")]));
        assert!(!ok(&t, &[o, h]));
        // Right token from a foreign page is still rejected.
        let foreign = ("origin", "https://evil.example");
        assert!(!ok(
            &t,
            &[foreign, h, ("sec-websocket-protocol", "bearer, s")]
        ));
    }

    #[test]
    fn authorized_behind_access() {
        let lo: IpAddr = "127.0.0.1".parse().unwrap();
        let mapped_lo: IpAddr = "::ffff:127.0.0.1".parse().unwrap();
        let remote: IpAddr = "192.0.2.1".parse().unwrap();
        let t = App::new(Some("s".into()));
        let bearer = ("authorization", "Bearer s");
        let pass = || {
            Access::Passed(Identity {
                subject: "me".into(),
            })
        };
        let ok = |pairs: &[(&'static str, &str)], peer, passed: bool| {
            let access = if passed { pass() } else { Access::Failed };
            t.authorized(&headers(pairs), peer, &access).is_some()
        };
        // Valid JWT: no token needed, from anywhere.
        assert!(ok(&[], remote, true));
        assert!(ok(&[(JWT_HEADER, "j")], lo, true));
        // No valid JWT: only a direct local connection, and it still needs the token.
        assert!(ok(&[bearer], lo, false));
        assert!(ok(&[bearer], mapped_lo, false));
        assert!(!ok(&[], lo, false));
        assert!(!ok(&[bearer], remote, false));
        // A LAN peer is direct too: token required, Cloudflare headers not allowed.
        for lan in [
            "192.168.4.20",
            "10.0.0.5",
            "172.16.1.1",
            "fd00::1",
            "fe80::1",
        ] {
            let lan: IpAddr = lan.parse().unwrap();
            assert!(ok(&[bearer], lan, false), "{lan}");
            assert!(!ok(&[], lan, false), "{lan}");
            assert!(!ok(&[bearer, ("cf-ray", "x")], lan, false), "{lan}");
        }
        // Through cloudflared (loopback peer, Cloudflare headers): never falls back.
        assert!(!ok(&[bearer, (JWT_HEADER, "bad")], lo, false));
        assert!(!ok(&[bearer, ("cf-ray", "x")], lo, false));
        assert!(!ok(&[bearer, ("cf-connecting-ip", "192.0.2.1")], lo, false));
        // A valid JWT does not bypass the origin check; its own page passes.
        let foreign = [("origin", "https://evil.example"), ("host", "m.example")];
        assert!(!ok(&foreign, remote, true));
        let open = App::new(None);
        let page = [("origin", "https://m.example"), ("host", "m.example")];
        assert!(open.authorized(&headers(&page), remote, &pass()).is_some());
        assert!(open
            .authorized(&headers(&page), lo, &Access::Failed)
            .is_none());
        // A read token is not enough from the LAN.
        let ro = App::new(Some("s".into())).with_read_tokens(list(&["r"]));
        let lan: IpAddr = "192.168.4.20".parse().unwrap();
        let read = headers(&[("authorization", "Bearer r")]);
        assert!(ro.authorized(&read, lan, &Access::Failed).is_none());
        assert!(ro.authorized(&read, lo, &Access::Failed).is_some());
        // Without a token, LAN peers are not trusted.
        assert!(open
            .authorized(&headers(&[]), lan, &Access::Failed)
            .is_none());
    }

    #[test]
    fn capture_credentials_reach_only_the_capture_route() {
        let lo: IpAddr = "127.0.0.1".parse().unwrap();
        let remote: IpAddr = "192.0.2.1".parse().unwrap();
        let t = App::new(Some("s".into()))
            .with_read_tokens(list(&["r"]))
            .with_capture_tokens(list(&["c"]));
        let scope = |bearer: Option<&str>, peer, access: &Access, route| {
            let auth = bearer.map(|b| format!("Bearer {b}"));
            let pairs: Vec<_> = auth.iter().map(|a| ("authorization", a.as_str())).collect();
            t.authorized_on(&headers(&pairs), peer, access, route)
        };
        use Route::{Capture, Other};
        // Without Access: none / read / capture / full on each route.
        for (bearer, capture, other) in [
            (None, None, None),
            (Some("r"), None, Some(Scope::Read)),
            (Some("c"), Some(Scope::Capture), None),
            (Some("s"), Some(Scope::Full), Some(Scope::Full)),
        ] {
            assert_eq!(
                scope(bearer, lo, &Access::Off, Capture),
                capture,
                "{bearer:?}"
            );
            assert_eq!(scope(bearer, lo, &Access::Off, Other), other, "{bearer:?}");
        }
        let id = || Identity {
            subject: "phone".into(),
        };
        // The capture app's JWT: capture route only, at most capturing, plus a token.
        let cap = Access::Capture(id());
        assert_eq!(
            scope(Some("c"), remote, &cap, Capture),
            Some(Scope::Capture)
        );
        assert_eq!(
            scope(Some("s"), remote, &cap, Capture),
            Some(Scope::Capture)
        );
        assert_eq!(scope(Some("r"), remote, &cap, Capture), None);
        assert_eq!(scope(None, remote, &cap, Capture), None);
        for peer in [remote, lo] {
            for b in [None, Some("c"), Some("s"), Some("r")] {
                assert_eq!(scope(b, peer, &cap, Other), None, "{peer} {b:?}");
            }
        }
        // A main-app login is full, but never upgrades a capture token.
        let main = Access::Passed(id());
        assert_eq!(scope(None, remote, &main, Other), Some(Scope::Full));
        assert_eq!(scope(None, remote, &main, Capture), Some(Scope::Full));
        assert_eq!(scope(Some("c"), remote, &main, Other), None);
        assert_eq!(
            scope(Some("c"), remote, &main, Capture),
            Some(Scope::Capture)
        );
        // Its own hostname, no Origin (a Shortcut): admitted.
        let phone = headers(&[("host", "capture.m6o.app"), ("authorization", "Bearer c")]);
        let got = t.authorized_on(&phone, remote, &cap, Capture);
        assert_eq!(got, Some(Scope::Capture));
        // No valid JWT from afar: a capture token alone is not enough.
        assert_eq!(scope(Some("c"), remote, &Access::Failed, Capture), None);
    }

    #[test]
    fn read_tokens_get_read_scope() {
        let lo: IpAddr = "127.0.0.1".parse().unwrap();
        let t = App::new(Some("s".into())).with_read_tokens(list(&["r1", "r2"]));
        let scope = |bearer: &str, access: &Access| {
            let auth = format!("Bearer {bearer}");
            t.authorized(&headers(&[("authorization", &auth)]), lo, access)
        };
        assert_eq!(scope("s", &Access::Off), Some(Scope::Full));
        assert_eq!(scope("r1", &Access::Off), Some(Scope::Read));
        assert_eq!(scope("r2", &Access::Off), Some(Scope::Read));
        assert_eq!(scope("r3", &Access::Off), None);
        assert_eq!(scope("", &Access::Off), None);
        let blank = App::new(Some("s".into())).with_read_tokens(list(&[""]));
        let page = [("sec-websocket-protocol", "bearer,")];
        assert_eq!(blank.authorized(&headers(&page), lo, &Access::Off), None);
        // An Access login is full, whatever token rides along.
        let passed = Access::Passed(Identity {
            subject: "me".into(),
        });
        assert_eq!(scope("r1", &passed), Some(Scope::Full));
        // Via the page's subprotocol too.
        let page = [("sec-websocket-protocol", "bearer, r1")];
        assert_eq!(
            t.authorized(&headers(&page), lo, &Access::Off),
            Some(Scope::Read)
        );
    }

    #[test]
    fn subjects_listed_case_insensitively_or_all_when_unset() {
        assert!(subject_listed(&[], "anyone@example.com"));
        let listed = list(&["me@example.com"]);
        assert!(subject_listed(&listed, "Me@Example.com"));
        assert!(!subject_listed(&listed, "guest@example.com"));
        assert!(!subject_listed(&listed, ""));
    }

    #[test]
    fn normalizes_entries() {
        assert_eq!(
            normalize_origins(list(&[" HTTPS://X.com/ ", "", "  ", "http://a:1"])),
            list(&["https://x.com", "http://a:1"])
        );
    }
}
