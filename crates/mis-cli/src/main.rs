//! Text client for the orchestrator. Stands in for the Voice app.

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use futures_util::{SinkExt, StreamExt};
use mis_types::*;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};

mod scaffold;

#[derive(Parser)]
#[command(name = "mis", about = "Make It So CLI")]
struct Args {
    #[arg(long, env = "MIS_URL", default_value = "ws://127.0.0.1:7474")]
    url: String,
    #[arg(long, env = "MIS_TOKEN")]
    token: Option<String>,
    /// An app task's own token, used instead of --token: set by the worker beside MIS_TOKEN,
    /// as shells that source a profile exporting MIS_TOKEN would replace that one.
    #[arg(long, env = "MIS_APP_TOKEN", hide = true, hide_env_values = true)]
    app_token: Option<String>,
    /// Cloudflare Access service-token id; needs --cf-access-client-secret.
    #[arg(long, env = "CF_ACCESS_CLIENT_ID")]
    cf_access_client_id: Option<String>,
    #[arg(long, env = "CF_ACCESS_CLIENT_SECRET", hide_env_values = true)]
    cf_access_client_secret: Option<String>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// List workers and tasks.
    Status,
    /// Submit a task.
    Task {
        prompt: String,
        #[arg(long)]
        cwd: Option<String>,
        #[arg(long)]
        harness: Option<String>,
        /// Model for the harness, e.g. `sonnet`; implies the default harness if none given.
        #[arg(long)]
        model: Option<String>,
        /// Stream this task's events until it finishes.
        #[arg(long, short)]
        follow: bool,
        /// Wait quietly for the task to finish, then print the agent's summary. Exit 0 if it succeeded,
        /// 1 if it failed, 2 if there's no result (connection or usage error).
        #[arg(long, conflicts_with = "follow")]
        wait: bool,
        /// With --wait: print the finished task as JSON instead.
        #[arg(long, requires = "wait")]
        json: bool,
        /// Allow submitting from inside a running task (set by MIS_TASK).
        #[arg(long)]
        nested: bool,
    },
    /// Reply in a task's thread: resumes its agent session on the same worker.
    Reply {
        /// Task id or unambiguous prefix.
        id: String,
        text: String,
        /// Return once submitted instead of streaming the reply's events.
        #[arg(long)]
        no_follow: bool,
        /// Wait quietly for the task to finish, then print the agent's summary. Exit 0 if it succeeded,
        /// 1 if it failed, 2 if there's no result (connection or usage error).
        #[arg(long, conflicts_with = "no_follow")]
        wait: bool,
        /// With --wait: print the finished task as JSON instead.
        #[arg(long, requires = "wait")]
        json: bool,
    },
    /// Show one task's details and transcript.
    Show {
        /// Task id or unambiguous prefix (as `mis status` prints).
        id: String,
    },
    /// Cancel a task: a queued one is dropped, a running one's worker stops its agent.
    Cancel {
        /// Task id or unambiguous prefix (as `mis status` prints).
        id: String,
    },
    /// Stream all task events.
    Tail,
    /// Ask a local model about the fleet; it reads the orchestrator's MCP tools.
    /// `mis ask`, `mis ask "<question>"`, `mis ask <task-id> ["<question>"]`.
    Ask {
        #[arg(num_args = 0..=2, value_names = ["TASK_ID", "QUESTION"])]
        words: Vec<String>,
        /// Model `claude` answers with.
        #[arg(long, env = "MIS_ASK_MODEL", default_value = "haiku")]
        ask_model: String,
    },
    /// List routines (Markdown files in the orchestrator's routines dir) and their schedules.
    Routines {
        #[command(subcommand)]
        cmd: Option<RoutineCmd>,
    },
    /// Apps the orchestrator hosts: static bundles, each publish a numbered release.
    Apps {
        #[command(subcommand)]
        cmd: AppsCmd,
    },
    /// Print guide `name` (how an agent does something in MIS); none: list them.
    Guide { name: Option<String> },
    /// Run an orchestrator and a worker on this machine for quick testing.
    Dev {
        /// Let agents run tools without permission prompts.
        #[arg(long)]
        skip_permissions: bool,
    },
}

#[derive(Subcommand)]
enum RoutineCmd {
    /// Start a routine now, whatever its schedule.
    Run { name: String },
    /// Let a routine whose file says `act: true` act, not just say what it would do.
    Live { name: String },
    /// Back to listing what it would do, acting on nothing.
    DryRun { name: String },
    /// Write routine file `file` (named by its stem unless it says `name:`), paused; a
    /// routine-writing task may then only rewrite it.
    Write { file: std::path::PathBuf },
}

#[derive(Subcommand)]
enum AppsCmd {
    /// Apps, their releases and which one is live.
    List,
    /// Upload folder `dir` (with `app.json` at its top) as `slug`'s next release.
    /// Hidden files (`.DS_Store`, `.git`) are left out; symlinks are refused.
    Publish {
        slug: String,
        dir: std::path::PathBuf,
        /// Make it live at once.
        #[arg(long)]
        activate: bool,
    },
    /// Make release `n` live; an earlier n reverts.
    Activate { slug: String, n: u32 },
    /// Propose staged release `release` as the app's draft, replacing any, with the PR it was
    /// built from: the owner tries it, then publishes (merges the PR, makes it live) or discards it.
    Propose {
        slug: String,
        #[arg(long)]
        release: u32,
        /// `https://github.com/<owner>/<repo>/pull/<n>`.
        #[arg(long)]
        pr: String,
        /// Screenshots, PNG, JPEG or GIF up to 2 MiB: before the change (none for a new app), after.
        #[arg(long)]
        before: Option<std::path::PathBuf>,
        #[arg(long)]
        after: Option<std::path::PathBuf>,
        /// What changed and what to try.
        #[arg(long)]
        note: Option<String>,
        /// The commit the release was built from; the PR merges only at it. Default: this
        /// folder's `git rev-parse HEAD`.
        #[arg(long)]
        head: Option<String>,
    },
    /// Let `email` open the app (signed in through the home Access app), as `role`.
    Share {
        slug: String,
        email: String,
        #[arg(long, value_enum, default_value = "viewer")]
        role: Role,
    },
    /// Stop sharing the app with `email`.
    Unshare { slug: String, email: String },
    /// The app's snapshots of its records, newest first.
    Backups { slug: String },
    /// Snapshot the app's records now.
    Backup { slug: String },
    /// Write the SDK this CLI was built with (mis.js, mis-mock.js, mis.d.ts) and the apps' dev
    /// tooling (vite.ts, shots.mjs, check.mjs) into `dir` (the repo's `apps/_sdk`), each marked
    /// generated, with `VERSION`.
    Sdk {
        dir: std::path::PathBuf,
        /// Write nothing; fail unless `dir` is exactly what this CLI writes.
        #[arg(long)]
        check: bool,
    },
    /// Start app `slug` in `./apps/<slug>` from a template folder, filling `{{slug}}` and
    /// `{{title}}` in its text files; it uses the repo's `apps/_sdk/` (and says if that is stale).
    /// Never over an existing folder.
    New {
        slug: String,
        #[arg(long, default_value = "apps/_template")]
        template: std::path::PathBuf,
        /// Default: from the slug (`budget-tracker` -> `Budget tracker`).
        #[arg(long)]
        title: Option<String>,
    },
    /// Print the live app's records as JSON: a collection's page (`--q` is a query as JSON, e.g.
    /// '{"where":{"kind":{"eq":"birthday"}},"limit":10}'), or one record with its `id`.
    Records {
        slug: String,
        collection: String,
        id: Option<String>,
        /// `shared` (every member's) or `me` (one user's; needs `--user`).
        #[arg(long, default_value = "shared")]
        space: String,
        /// Whose `me` records: an email.
        #[arg(long)]
        user: Option<String>,
        #[arg(long)]
        q: Option<String>,
    },
    /// Replace the app's records with snapshot `name` (one taken first undoes it).
    Restore {
        slug: String,
        name: String,
        /// Also put back who it was shared with then.
        #[arg(long)]
        with_policy: bool,
    },
}

/// [`AppRole`], for clap.
#[derive(Clone, Copy, clap::ValueEnum)]
enum Role {
    Owner,
    Editor,
    Viewer,
}

impl From<Role> for AppRole {
    fn from(r: Role) -> Self {
        match r {
            Role::Owner => AppRole::Owner,
            Role::Editor => AppRole::Editor,
            Role::Viewer => AppRole::Viewer,
        }
    }
}

async fn apps(args: &Args, cmd: &AppsCmd) -> Result<()> {
    let base = http_url(&args.url);
    let client = reqwest::Client::new();
    match cmd {
        AppsCmd::Sdk { dir, check: true } => {
            let v = scaffold::sdk_version();
            let problems = scaffold::check_sdk(dir)?;
            if !problems.is_empty() {
                bail!(
                    "{} is not the SDK of this mis (v{v}):\n  {}\nrun `mis apps sdk {}`, and remove what isn't generated",
                    dir.display(),
                    problems.join("\n  "),
                    dir.display()
                );
            }
            println!("{}: current (v{v})", dir.display());
        }
        AppsCmd::Sdk { dir, check: false } => {
            scaffold::write_sdk(dir)?;
            let names: Vec<_> = scaffold::sdk_files().iter().map(|(n, _)| *n).collect();
            println!(
                "{} (v{}): {}",
                dir.display(),
                scaffold::sdk_version(),
                names.join(", ")
            );
        }
        AppsCmd::New {
            slug,
            template,
            title,
        } => {
            let dest = std::path::Path::new("apps").join(slug);
            let title = title.clone().unwrap_or_else(|| scaffold::title_of(slug));
            scaffold::new_app(template, &dest, slug, &title)?;
            println!(
                "{}: \"{title}\" from {}",
                dest.display(),
                template.display()
            );
            let sdk = std::path::Path::new("apps/_sdk");
            if !scaffold::check_sdk(sdk).is_ok_and(|p| p.is_empty()) {
                println!("apps/_sdk is not this mis's SDK: run `mis apps sdk apps/_sdk` first");
            }
            println!("next: cd {} && npm install && npm run dev", dest.display());
        }
        AppsCmd::List => {
            let body = call(args, client.get(format!("{base}/api/apps"))).await?;
            let list: Vec<AppView> = serde_json::from_str(&body)?;
            let now = unix_ms();
            for a in &list {
                println!("{}", app_lines(a, now));
            }
            if list.is_empty() {
                println!("no apps");
            }
        }
        AppsCmd::Publish {
            slug,
            dir,
            activate,
        } => {
            let tar_gz = pack(dir)?;
            let url = format!("{base}/api/apps/{slug}/releases?activate={activate}");
            let body = call(args, client.post(url).body(tar_gz)).await?;
            let v: serde_json::Value = serde_json::from_str(&body)?;
            let n = v["release"].as_u64().context("no release in the reply")?;
            match activate {
                true => println!("{slug}: release {n} published, live"),
                false => println!(
                    "{slug}: release {n} published; `mis apps activate {slug} {n}` makes it live"
                ),
            }
        }
        AppsCmd::Activate { slug, n } => {
            let req = client
                .post(format!("{base}/api/apps/{slug}/activate"))
                .header("content-type", "application/json")
                .body(serde_json::json!({ "release": n }).to_string());
            call(args, req).await?;
            println!("{slug}: release {n} live");
        }
        AppsCmd::Propose {
            slug,
            release,
            pr,
            before,
            after,
            note,
            head,
        } => {
            use base64ct::{Base64, Encoding};
            let shot = |p: &Option<std::path::PathBuf>| -> Result<Option<String>> {
                let Some(p) = p else { return Ok(None) };
                let bytes = std::fs::read(p).with_context(|| format!("reading {}", p.display()))?;
                Ok(Some(Base64::encode_string(&bytes)))
            };
            let head = (head.clone().or_else(git_head)).context(
                "no commit to merge at: run it in the app's git worktree, or pass --head",
            )?;
            let body = ProposeDraft {
                release: *release,
                pr: pr.clone(),
                head,
                note: note.clone(),
                before: shot(before)?,
                after: shot(after)?,
                task: std::env::var(TASK_ENV).ok().and_then(|t| t.parse().ok()),
            };
            let req = client
                .post(format!("{base}/api/apps/{slug}/draft"))
                .header("content-type", "application/json")
                .body(serde_json::to_string(&body)?);
            call(args, req).await?;
            println!("{slug}: v{release} is its draft; the owner tries it, then publishes or discards it");
        }
        AppsCmd::Share { slug, email, role } => {
            set_member(args, &client, &base, slug, email, Some((*role).into())).await?;
            println!(
                "{slug}: shared with {email} as {}",
                AppRole::from(*role).as_str()
            );
        }
        AppsCmd::Unshare { slug, email } => {
            set_member(args, &client, &base, slug, email, None).await?;
            println!("{slug}: no longer shared with {email}");
        }
        AppsCmd::Records {
            slug,
            collection,
            id,
            space,
            user,
            q,
        } => {
            let mut url = reqwest::Url::parse(&base)?;
            url.path_segments_mut()
                .map_err(|()| anyhow::anyhow!("bad base url"))?
                .extend(["api", "apps", slug, "records", space, collection])
                .extend(id);
            let params = user
                .iter()
                .map(|u| ("user", u))
                .chain(q.iter().map(|q| ("q", q)));
            url.query_pairs_mut().extend_pairs(params);
            let req = client.get(url);
            println!("{}", call(args, req).await?);
        }
        AppsCmd::Backups { slug } => {
            let url = format!("{base}/api/apps/{slug}/backups");
            let list: Vec<AppBackup> = serde_json::from_str(&call(args, client.get(url)).await?)?;
            let now = unix_ms();
            for b in list.iter().rev() {
                println!("{}", backup_line(b, now));
            }
            if list.is_empty() {
                println!("{slug}: no backups");
            }
        }
        AppsCmd::Backup { slug } => {
            let url = format!("{base}/api/apps/{slug}/backups");
            let b: AppBackup = serde_json::from_str(&call(args, client.post(url)).await?)?;
            println!("{slug}: backed up as {}", b.name);
        }
        AppsCmd::Restore {
            slug,
            name,
            with_policy,
        } => {
            let body = RestoreBackup {
                backup: name.clone(),
                with_policy: *with_policy,
            };
            let req = client
                .post(format!("{base}/api/apps/{slug}/restore"))
                .header("content-type", "application/json")
                .body(serde_json::to_string(&body)?);
            let r: Restored = serde_json::from_str(&call(args, req).await?)?;
            println!("{slug}: restored {name}");
            if let Some(pre) = r.pre_restore {
                println!("undo: mis apps restore {slug} {}", pre.name);
            }
        }
    }
    Ok(())
}

/// This folder's checked-out commit, if it is in a git repo.
fn git_head() -> Option<String> {
    let out = std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    let sha = String::from_utf8(out.stdout).ok()?.trim().to_string();
    (out.status.success() && !sha.is_empty()).then_some(sha)
}

async fn set_member(
    args: &Args,
    client: &reqwest::Client,
    base: &str,
    slug: &str,
    email: &str,
    role: Option<AppRole>,
) -> Result<()> {
    let body = SetMember {
        email: email.into(),
        role,
    };
    let req = client
        .post(format!("{base}/api/apps/{slug}/members"))
        .header("content-type", "application/json")
        .body(serde_json::to_string(&body)?);
    call(args, req).await?;
    Ok(())
}

/// `dir`'s files, hidden ones left out, as a `.tar.gz` in path order.
fn pack(dir: &std::path::Path) -> Result<Vec<u8>> {
    fn walk(
        dir: &std::path::Path,
        rel: &str,
        out: &mut Vec<(String, std::path::PathBuf)>,
    ) -> Result<()> {
        for e in std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
            let e = e?;
            let name = e
                .file_name()
                .into_string()
                .map_err(|n| anyhow::anyhow!("{n:?}: not UTF-8"))?;
            if name.starts_with('.') {
                continue;
            }
            let path = format!("{rel}{name}");
            let kind = e.file_type()?;
            if kind.is_symlink() {
                bail!("{path} is a symlink: bundles hold only files");
            } else if kind.is_dir() {
                walk(&e.path(), &format!("{path}/"), out)?;
            } else if kind.is_file() {
                out.push((path, e.path()));
            } else {
                bail!("{path} is not a regular file");
            }
        }
        Ok(())
    }
    let mut files = vec![];
    walk(dir, "", &mut files)?;
    files.sort();
    let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    let mut tar = tar::Builder::new(gz);
    for (path, src) in files {
        let bytes = std::fs::read(&src).with_context(|| format!("reading {}", src.display()))?;
        let mut h = tar::Header::new_gnu();
        h.set_size(bytes.len() as u64);
        h.set_mode(0o644);
        tar.append_data(&mut h, &path, bytes.as_slice())?;
    }
    Ok(tar.into_inner()?.finish()?)
}

/// `demo · Demo · v2 live · v3 ready · <url>`, then a line per release, newest first.
fn app_lines(a: &AppView, now: u64) -> String {
    let mut head = vec![a.slug.clone(), a.title.clone()];
    head.push(a.active.map_or("not live".into(), |n| format!("v{n} live")));
    if let Some(r) = a.releases.last().filter(|r| Some(r.n) > a.active) {
        head.push(format!("v{} ready", r.n));
    }
    head.extend(a.url.clone());
    let mut out = head.join(" · ");
    let members: Vec<String> = (a.members.iter())
        .map(|m| format!("{} ({})", m.email, m.role.as_str()))
        .collect();
    out.push_str(&match members.is_empty() {
        true => "\n    shared with no one".into(),
        false => format!("\n    shared with {}", members.join(", ")),
    });
    if let Some(d) = &a.draft {
        out.push_str(&format!("\n    draft v{} · {}", d.release, d.pr));
    }
    for r in a.releases.iter().rev() {
        let live = if Some(r.n) == a.active {
            " · live"
        } else {
            ""
        };
        let ago = fmt_elapsed(now.saturating_sub(r.at));
        let sha = &r.sha256[..r.sha256.len().min(12)];
        out.push_str(&format!(
            "\n    v{} · {ago} ago · {} · {sha}{live}",
            r.n,
            size_text(r.size)
        ));
    }
    out
}

/// `manual-20261108T031500.000Z · manual · 5m ago · 12.0 KiB`.
fn backup_line(b: &AppBackup, now: u64) -> String {
    let ago = fmt_elapsed(now.saturating_sub(b.at));
    format!(
        "{} · {} · {ago} ago · {}",
        b.name,
        b.kind.as_str(),
        size_text(b.size)
    )
}

/// `512 B`, `1.5 KiB`, `2.0 MiB`.
fn size_text(b: u64) -> String {
    match b {
        0..1024 => format!("{b} B"),
        1024..1048576 => format!("{:.1} KiB", b as f64 / 1024.0),
        _ => format!("{:.1} MiB", b as f64 / 1048576.0),
    }
}

/// `mis guide <name>` prints it; `mis guide` lists each with what it is for.
fn guide(name: Option<&str>) -> Result<()> {
    match name {
        Some(n) => match mis_types::guides::guide(n) {
            Some(text) => print!("{text}"),
            None => bail!("no guide {n:?}; `mis guide` lists them"),
        },
        None => {
            for (n, text) in mis_types::guides::GUIDES {
                let what = mis_types::guides::front(text, "description").unwrap_or("");
                println!("{n}: {what}");
            }
        }
    }
    Ok(())
}

/// `mis routines` (GET /api/routines), `run`, `live` or `dry-run <name>`, or `write <file>`.
async fn routines(args: &Args, cmd: Option<&RoutineCmd>) -> Result<()> {
    let base = http_url(&args.url);
    let client = reqwest::Client::new();
    let req = match cmd {
        None => client.get(format!("{base}/api/routines")),
        Some(RoutineCmd::Run { name }) => client.post(format!("{base}/api/routines/{name}/run")),
        // Shows the routine, and approves that version (its pin): an edit since is refused.
        Some(RoutineCmd::Live { name }) => {
            let list = call(args, client.get(format!("{base}/api/routines"))).await?;
            let list: Vec<RoutineView> = serde_json::from_str(&list)?;
            let r = (list.iter().find(|r| &r.name == name))
                .with_context(|| format!("no routine {name}"))?;
            println!("{}", routine_line(r, unix_ms()));
            if let Some(p) = &r.prompt {
                println!("{p}\n");
            }
            client
                .post(format!("{base}/api/routines/{name}/live"))
                .header("content-type", "application/json")
                .body(serde_json::json!({ "pin": r.pin }).to_string())
        }
        Some(RoutineCmd::DryRun { name }) => {
            client.post(format!("{base}/api/routines/{name}/dry-run"))
        }
        Some(RoutineCmd::Write { file }) => {
            let text = std::fs::read_to_string(file).with_context(|| file.display().to_string())?;
            let stem = file
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or_default();
            let body = RoutineFile {
                name: stem.into(),
                text,
            };
            (client.post(format!("{base}/api/routines")))
                .header("content-type", "application/json")
                .body(serde_json::to_string(&body)?)
        }
    };
    let body = call(args, req).await?;
    match cmd {
        None => {
            let list: Vec<RoutineView> = serde_json::from_str(&body)?;
            let now = unix_ms();
            for r in &list {
                println!("{}", routine_line(r, now));
            }
            if list.is_empty() {
                println!("no routines");
            }
        }
        Some(RoutineCmd::Run { name }) => {
            let v: serde_json::Value = serde_json::from_str(&body)?;
            println!("{name}: started task {}", v["task"].as_str().unwrap_or("?"));
        }
        Some(RoutineCmd::Live { name }) => println!("{name}: live, its next runs act"),
        Some(RoutineCmd::DryRun { name }) => println!("{name}: dry run, acting on nothing"),
        Some(RoutineCmd::Write { file }) => {
            println!("{}: written, paused until the owner looks", file.display())
        }
    }
    Ok(())
}

/// Send `req` with the token and Access headers; its body, or Err with the status.
async fn call(args: &Args, mut req: reqwest::RequestBuilder) -> Result<String> {
    let access = access_headers(
        args.cf_access_client_id.as_deref(),
        args.cf_access_client_secret.as_deref(),
    );
    for (k, v) in access.map_err(anyhow::Error::msg)? {
        req = req.header(k, v);
    }
    if let Some(t) = &args.token {
        req = req.bearer_auth(t);
    }
    let resp = (req.send().await).with_context(|| format!("connecting to {}", args.url))?;
    let status = resp.status();
    let body = resp.text().await?;
    if !status.is_success() {
        bail!("{status}: {body}");
    }
    Ok(body)
}

/// `pr-grooming · every 6h · next in 2h05m · last 3m12s ago: done (ab12cd34)`, then
/// its error on a line of its own.
fn routine_line(r: &RoutineView, now: u64) -> String {
    let mut parts = vec![r.name.clone()];
    parts.extend(r.trigger.clone());
    match r.mode {
        Some(RoutineMode::DryRun) => parts.push("dry run".into()),
        Some(RoutineMode::Live) => parts.push("LIVE".into()),
        Some(RoutineMode::Report) | None => {}
    }
    if r.changed {
        parts.push("changed since it went live".into());
    }
    if let Some(m) = &r.merge {
        parts.push(format!("merges {}", m.repos.join(", ")));
    }
    if r.paused {
        parts.push("paused".into());
    }
    match r.next_at {
        Some(at) if at <= now => parts.push("due".into()),
        Some(at) => parts.push(format!("next in {}", fmt_elapsed(at - now))),
        None => {}
    }
    if let Some(at) = r.last_at {
        let status = r
            .last_status
            .map_or("forgotten".into(), |s| format!("{s:?}").to_lowercase());
        let task = (r.last_task.map(|t| format!(" ({})", &t.to_string()[..8]))).unwrap_or_default();
        let ago = fmt_elapsed(now.saturating_sub(at));
        parts.push(format!("last {ago} ago: {status}{task}"));
    }
    let mut line = parts.join(" · ");
    if let Some(e) = &r.error {
        line.push_str(&format!("\n    error: {e}"));
    }
    line
}

/// Spawns the sibling `mis-orchestrator` and `mis-worker` binaries, binding the
/// orchestrator to the host in `url` and passing `token` to both. Both are
/// killed when either exits or this process gets Ctrl-C / SIGTERM.
async fn dev(url: &str, token: Option<&str>, skip_permissions: bool) -> Result<()> {
    // Register signal handlers before spawning so a signal during startup
    // still drops (kills) the children.
    let ctrl_c = tokio::signal::ctrl_c();
    let term = terminate();
    let exe = std::env::current_exe()?;
    let bin = |name: &str| exe.with_file_name(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    let bind = bind_addr(url).await?;
    // Children read MIS_TOKEN; override the inherited value with --token's.
    let with_token = |mut c: tokio::process::Command| match token {
        Some(t) => {
            c.env("MIS_TOKEN", t);
            c
        }
        None => {
            c.env_remove("MIS_TOKEN");
            c
        }
    };
    let orch_bin = bin("mis-orchestrator");
    let mut orch = with_token(tokio::process::Command::new(&orch_bin))
        .args(["--bind", &bind])
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("starting {} (run `cargo build` first)", orch_bin.display()))?;
    let worker_bin = bin("mis-worker");
    let mut worker = with_token(tokio::process::Command::new(&worker_bin));
    // --root keeps tasks here rather than in a saved worker.toml's roots.
    worker
        .args(["--url", url, "--root"])
        .arg(std::env::current_dir()?)
        .kill_on_drop(true);
    if skip_permissions {
        worker.arg("--skip-permissions");
    }
    let mut worker = worker
        .spawn()
        .with_context(|| format!("starting {}", worker_bin.display()))?;
    tokio::select! {
        s = orch.wait() => bail!("mis-orchestrator exited: {}", s?),
        s = worker.wait() => bail!("mis-worker exited: {}", s?),
        _ = ctrl_c => Ok(()),
        _ = term => Ok(()),
    }
}

/// `ws://localhost:7474` -> `127.0.0.1:7474`: the orchestrator's --bind needs a
/// numeric socket address.
async fn bind_addr(url: &str) -> Result<String> {
    let host = url
        .strip_prefix("ws://")
        .with_context(|| format!("dev needs a ws:// url, got {url}"))?
        .trim_end_matches('/');
    let addrs: Vec<_> = tokio::net::lookup_host(host)
        .await
        .with_context(|| format!("resolving {host}"))?
        .collect();
    // Prefer IPv4 so `localhost` binds where clients using 127.0.0.1 expect it.
    let addr = addrs
        .iter()
        .find(|a| a.is_ipv4())
        .or(addrs.first())
        .with_context(|| format!("no address for {host}"))?;
    Ok(addr.to_string())
}

#[cfg(unix)]
async fn terminate() {
    use tokio::signal::unix::{signal, SignalKind};
    let _ = signal(SignalKind::terminate()).unwrap().recv().await;
}

#[cfg(not(unix))]
async fn terminate() {
    std::future::pending().await
}

const FLEET_QUESTION: &str = "Give a one-paragraph status of the fleet: what's running, \
     what finished, anything needing attention.";

const ASK_SYSTEM: &str = "You answer questions about a Make It So fleet: worker machines \
     running coding-agent tasks. Look things up with the mis tools; never guess. Be terse: \
     plain sentences, no headings, no tables. Name tasks by their first 8 id characters.";

/// The question to send: `[task-id] [question]`, a lone hex word of 8+ chars
/// (as `mis status` prints ids) being an id.
fn ask_question(words: &[String]) -> Result<String> {
    let is_id = |w: &str| w.len() >= 8 && w.chars().all(|c| c.is_ascii_hexdigit() || c == '-');
    Ok(match words {
        [] => FLEET_QUESTION.into(),
        [id] if is_id(id) => format!(
            "About task {id}: what was it asked, what did it do, and how did it end? One paragraph."
        ),
        [q] => q.clone(),
        [id, q] if is_id(id) => format!("About task {id}: {q}"),
        _ => bail!("usage: mis ask [TASK_ID] [QUESTION]"),
    })
}

/// `ws://h:1/` -> `http://h:1/mcp`, `wss://h` -> `https://h/mcp`.
fn mcp_url(ws: &str) -> Result<String> {
    let rest = ws
        .strip_prefix("ws")
        .with_context(|| format!("need a ws:// or wss:// url, got {ws}"))?;
    Ok(format!("http{}/mcp", rest.trim_end_matches('/')))
}

/// `claude` argv and env for `mis ask`. Header values ride in env vars
/// (`${MIS_ASK_H0}`) so secrets stay out of `ps`.
fn ask_command(
    url: &str,
    model: &str,
    question: &str,
    headers: &[(&str, String)],
) -> (Vec<String>, Vec<(String, String)>) {
    let env: Vec<(String, String)> = headers
        .iter()
        .enumerate()
        .map(|(i, (_, v))| (format!("MIS_ASK_H{i}"), v.clone()))
        .collect();
    let refs: Vec<(&str, String)> = headers
        .iter()
        .zip(&env)
        .map(|((k, _), (var, _))| (*k, format!("${{{var}}}")))
        .collect();
    let mut argv: Vec<String> = [
        "-p",
        "--output-format",
        "stream-json",
        "--verbose",
        &format!("--model={model}"),
        "--system-prompt",
        ASK_SYSTEM,
        // No user hooks, CLAUDE.md or built-in tools: only our MCP server.
        "--setting-sources",
        "",
        "--tools",
        "",
        "--max-turns",
        "6",
    ]
    .map(String::from)
    .to_vec();
    argv.extend(mis_agent::claude::mcp_args(url, &refs));
    argv.extend(["--".into(), question.into()]);
    (argv, env)
}

/// Run `claude` per `ask_command`, printing its text as it arrives.
async fn ask(args: &Args, words: &[String], model: &str) -> Result<()> {
    use tokio::io::AsyncBufReadExt;
    let mut headers: Vec<(&str, String)> = access_headers(
        args.cf_access_client_id.as_deref(),
        args.cf_access_client_secret.as_deref(),
    )
    .map_err(anyhow::Error::msg)?;
    if let Some(t) = &args.token {
        headers.push(("authorization", format!("Bearer {t}")));
    }
    // Same auth as /mcp: a bad token fails here, not as a vague model answer.
    connect(args).await?;
    let question = ask_question(words)?;
    let (argv, env) = ask_command(&mcp_url(&args.url)?, model, &question, &headers);
    let mut child = tokio::process::Command::new("claude")
        .args(argv)
        .envs(env)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("spawning claude")?;
    let mut lines = tokio::io::BufReader::new(child.stdout.take().unwrap()).lines();
    while let Some(line) = lines.next_line().await? {
        for e in mis_agent::claude::parse_line(&line) {
            match e {
                AgentEvent::Text { text } => println!("{}", text.trim()),
                AgentEvent::Finished { ok: false, summary } => {
                    let why = summary.unwrap_or_else(|| "no answer within 6 turns".into());
                    bail!("claude failed: {why}")
                }
                _ => {}
            }
        }
    }
    let status = child.wait().await?;
    if !status.success() {
        bail!("claude exited: {status}");
    }
    Ok(())
}

/// An agent submitting to the fleet that is running it deadlocks on a single
/// worker, so refuse unless `--nested`. The message deliberately omits the flag:
/// agents do what error messages say.
fn check_nested(cmd: &Cmd, task_env: Option<&str>) -> Result<()> {
    match (cmd, task_env) {
        (Cmd::Task { nested: false, .. } | Cmd::Reply { .. }, Some(parent))
            if !parent.is_empty() =>
        {
            bail!(
            "refusing to submit from inside task {parent}: with one worker it can never start while this task runs. Do the work here."
        )
        }
        _ => Ok(()),
    }
}

type Ws = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

async fn connect(args: &Args) -> Result<Ws> {
    let mut req = format!("{}/ws/client", args.url).into_client_request()?;
    if let Some(t) = &args.token {
        req.headers_mut()
            .insert("authorization", format!("Bearer {t}").parse()?);
    }
    let access = access_headers(
        args.cf_access_client_id.as_deref(),
        args.cf_access_client_secret.as_deref(),
    )
    .map_err(anyhow::Error::msg)?;
    for (k, v) in access {
        req.headers_mut().insert(k, v.parse()?);
    }
    let (ws, _) = connect_async(req)
        .await
        .with_context(|| format!("connecting to {}", args.url))?;
    Ok(ws)
}

/// `POST /api/tasks/<task>/cancel`; the status the task is left in.
async fn cancel(args: &Args, task: TaskId) -> Result<TaskStatus> {
    let url = format!("{}/api/tasks/{task}/cancel", http_url(&args.url));
    let mut req = reqwest::Client::new().post(&url);
    if let Some(t) = &args.token {
        req = req.bearer_auth(t);
    }
    let access = access_headers(
        args.cf_access_client_id.as_deref(),
        args.cf_access_client_secret.as_deref(),
    )
    .map_err(anyhow::Error::msg)?;
    for (k, v) in access {
        req = req.header(k, v);
    }
    let res = req.send().await.with_context(|| format!("POST {url}"))?;
    let (code, body) = (res.status(), res.text().await?);
    if !code.is_success() {
        bail!("{code}: {body}");
    }
    let body: serde_json::Value = serde_json::from_str(&body)?;
    Ok(serde_json::from_value(body["status"].clone())?)
}

async fn send(ws: &mut Ws, m: &ClientMsg) -> Result<()> {
    ws.send(Message::Text(serde_json::to_string(m)?.into()))
        .await?;
    Ok(())
}

async fn recv(ws: &mut Ws) -> Result<ServerMsg> {
    loop {
        match ws.next().await {
            // Skip messages this build doesn't know (e.g. a newer orchestrator's), as the tray does.
            Some(Ok(Message::Text(t))) => match serde_json::from_str(&t) {
                Err(e) if e.to_string().starts_with("unknown variant") => continue,
                msg => return Ok(msg?),
            },
            Some(Ok(_)) => continue,
            Some(Err(e)) => return Err(e.into()),
            None => bail!("connection closed"),
        }
    }
}

fn print_event(task: TaskId, event: &AgentEvent) {
    let short = &task.to_string()[..8];
    match event {
        AgentEvent::Planned {
            harness,
            prompt,
            model,
            worker,
        } => {
            let model = model.as_ref().map(|m| format!("/{m}")).unwrap_or_default();
            let on = worker.map(|w| format!(" on {}", &w.to_string()[..8]));
            println!(
                "[{short}] plan: {harness}{model}{}: {prompt}",
                on.unwrap_or_default()
            )
        }
        AgentEvent::Started { .. } => println!("[{short}] started"),
        AgentEvent::Text { text } => println!("[{short}] {text}"),
        // Live pieces of the next `Text`, which prints it whole.
        AgentEvent::TextDelta { .. } => {}
        AgentEvent::ToolUse { name, input } => println!("[{short}] > {name} {input}"),
        AgentEvent::ToolResult { content } => {
            let first = content.lines().next().unwrap_or("");
            println!("[{short}] < {first}");
        }
        AgentEvent::Status { text } => println!("[{short}] status: {text}"),
        AgentEvent::Evidence(l) => println!("[{short}] evidence: {}", l.line()),
        AgentEvent::Limited { .. } => println!("[{short}] usage limit hit"),
        // Kept or dropped by the worker, never forwarded.
        AgentEvent::Limits { .. }
        | AgentEvent::ToolUseMeta { .. }
        | AgentEvent::ToolResultMeta { .. }
        | AgentEvent::UsageDetail { .. } => {}
        // Stored on the task by the orchestrator, never forwarded.
        AgentEvent::Artifact(_)
        | AgentEvent::Result(_)
        | AgentEvent::Diff(_)
        | AgentEvent::Plan { .. } => {}
        // Running totals; `mis status` shows the latest.
        AgentEvent::Usage { .. } => {}
        AgentEvent::Finished { ok, summary } => {
            println!(
                "[{short}] {} {}",
                if *ok { "done" } else { "FAILED" },
                summary.as_deref().unwrap_or("")
            )
        }
        AgentEvent::Cancelled => println!("[{short}] cancelled"),
        AgentEvent::Delivered { held: false, .. } => println!("[{short}] delivered"),
        AgentEvent::Delivered { held: true, .. } => {
            println!("[{short}] delivered; waiting for approval in the terminal")
        }
    }
}

/// `disk 38% cpu 64% mem 82%`, or `stats: -` before the first report.
fn stats_text(s: Option<&WorkerStats>) -> String {
    s.map_or("stats: -".into(), |s| {
        format!(
            "disk {}% cpu {}% mem {}%",
            s.disk_used_pct, s.cpu_pct, s.mem_pct
        )
    })
}

/// `claude/sonnet @ host`: model and host only when known; `-` before a harness is picked.
fn placement(t: &TaskSummary, workers: &[WorkerSummary]) -> String {
    let mut s = if t.harness.is_empty() {
        "-".to_string()
    } else {
        t.harness.clone()
    };
    if let Some(m) = &t.model {
        s += &format!("/{m}");
    }
    if let Some(wid) = t.worker {
        let host = workers.iter().find(|w| w.id == wid).map_or_else(
            || wid.to_string()[..8].to_string(),
            |w| w.info.hostname.clone(),
        );
        s += &format!(" @ {host}");
    }
    s
}

/// `850`, `12.3k`, `1.2M`.
fn tokens(n: u64) -> String {
    match n {
        0..1000 => n.to_string(),
        1000..1_000_000 => format!("{:.1}k", n as f64 / 1e3),
        _ => format!("{:.1}M", n as f64 / 1e6),
    }
}

/// `claude/sonnet @ host · 1m04s · 12.3k/1.1k · > Bash ls`; tokens only once
/// reported. A running task's time runs to `now_ms`.
fn task_line(t: &TaskSummary, workers: &[WorkerSummary], now_ms: u64) -> String {
    let mut parts = vec![placement(t, workers)];
    if let Some(start) = t.started_at {
        parts.push(fmt_elapsed(
            t.finished_at.unwrap_or(now_ms).saturating_sub(start),
        ));
    }
    if let (Some(i), Some(o)) = (t.tokens_in, t.tokens_out) {
        parts.push(format!("{}/{}", tokens(i), tokens(o)));
    }
    parts.push(t.activity.clone());
    parts.join(" · ")
}

/// The id from the reply to a Submit. Broadcasts may interleave once
/// subscribed; skip them until Submitted.
async fn submitted(ws: &mut Ws) -> Result<TaskId> {
    loop {
        match recv(ws).await? {
            ServerMsg::Submitted { task } => return Ok(task),
            ServerMsg::Error { message } => bail!(message),
            ServerMsg::Event { .. } | ServerMsg::Status { .. } => continue,
            other => bail!("unexpected reply: {other:?}"),
        }
    }
}

/// Print `task`'s events until it finishes; exit 1 if it failed.
async fn follow_task(ws: &mut Ws, task: TaskId) -> Result<()> {
    loop {
        match recv(ws).await? {
            ServerMsg::Event { task: t, event, .. } if t == task => {
                print_event(t, &event);
                match event {
                    AgentEvent::Finished { ok: true, .. } => return Ok(()),
                    AgentEvent::Finished { .. } | AgentEvent::Cancelled => std::process::exit(1),
                    _ => {}
                }
            }
            ServerMsg::Error { message } => eprintln!("warning: {message}"),
            _ => {}
        }
    }
}

/// Where a `--wait` stands after one message from the orchestrator.
#[derive(Debug, PartialEq)]
enum Wait {
    Pending,
    /// Ask for a Status: the task just finished, or its Finished may have been dropped.
    Check,
    Over(Box<TaskSummary>),
}

fn wait_step(task: TaskId, msg: ServerMsg) -> Wait {
    match msg {
        ServerMsg::Event {
            task: t,
            event: AgentEvent::Finished { .. } | AgentEvent::Cancelled,
            ..
        } if t == task => Wait::Check,
        // e.g. "dropped N events" when this subscriber lagged.
        ServerMsg::Error { .. } => Wait::Check,
        ServerMsg::Status { tasks, .. } => tasks
            .into_iter()
            .find(|t| t.id == task && t.status.finished())
            .map_or(Wait::Pending, |t| Wait::Over(Box::new(t))),
        _ => Wait::Pending,
    }
}

/// Follow `task` quietly until it finishes; the task as it was then (a summarizer
/// may still replace its summary later).
async fn wait_task(ws: &mut Ws, task: TaskId) -> Result<TaskSummary> {
    loop {
        match wait_step(task, recv(ws).await?) {
            Wait::Pending => {}
            Wait::Check => send(ws, &ClientMsg::Status).await?,
            Wait::Over(t) => return Ok(*t),
        }
    }
}

/// `--wait`'s output: the summary (else the status), or the whole task as JSON.
fn print_final(t: &TaskSummary, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string(t)?);
    } else {
        let status = format!("{:?}", t.status).to_lowercase();
        println!("{}", t.summary.as_deref().unwrap_or(&status));
    }
    Ok(())
}

/// 0 ok; 1 a waited-for task failed, or an error; 2 an error under `--wait`, so
/// scripts can tell "the task failed" from "no result".
fn exit_code(waits: bool, result: &Result<Option<TaskSummary>>) -> u8 {
    match result {
        Ok(Some(t)) if t.status != TaskStatus::Done => 1,
        Ok(_) => 0,
        Err(_) if waits => 2,
        Err(_) => 1,
    }
}

/// Tasks in order with each one's replies right after it, nested: (depth, task).
/// A reply whose parent isn't listed shows at the top level.
fn threaded(tasks: &[TaskSummary]) -> Vec<(usize, &TaskSummary)> {
    fn add<'a>(
        out: &mut Vec<(usize, &'a TaskSummary)>,
        tasks: &'a [TaskSummary],
        t: &'a TaskSummary,
        depth: usize,
    ) {
        out.push((depth, t));
        for r in tasks.iter().filter(|r| r.parent == Some(t.id)) {
            add(out, tasks, r, depth + 1);
        }
    }
    let mut out = vec![];
    let listed = |id: TaskId| tasks.iter().any(|t| t.id == id);
    for t in tasks.iter().filter(|t| !t.parent.is_some_and(listed)) {
        add(&mut out, tasks, t, 0);
    }
    out
}

fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    let mut args = Args::parse();
    if args.app_token.is_some() {
        args.token = args.app_token.take();
    }
    let waits = matches!(
        args.cmd,
        Cmd::Task { wait: true, .. } | Cmd::Reply { wait: true, .. }
    );
    let result = run(args).await;
    if let Err(e) = &result {
        eprintln!("Error: {e:?}");
    }
    exit_code(waits, &result).into()
}

/// Runs the command; the finished task when it waited for one.
async fn run(args: Args) -> Result<Option<TaskSummary>> {
    if let Cmd::Dev { skip_permissions } = args.cmd {
        dev(&args.url, args.token.as_deref(), skip_permissions).await?;
        return Ok(None);
    }
    if let Cmd::Guide { name } = &args.cmd {
        guide(name.as_deref())?;
        return Ok(None);
    }
    if let Cmd::Ask { words, ask_model } = &args.cmd {
        ask(&args, words, ask_model).await?;
        return Ok(None);
    }
    if let Cmd::Routines { cmd } = &args.cmd {
        routines(&args, cmd.as_ref()).await?;
        return Ok(None);
    }
    if let Cmd::Apps { cmd } = &args.cmd {
        apps(&args, cmd).await?;
        return Ok(None);
    }
    check_nested(&args.cmd, std::env::var(TASK_ENV).ok().as_deref())?;
    let mut ws = connect(&args).await?;
    match &args.cmd {
        Cmd::Status => {
            send(&mut ws, &ClientMsg::Status).await?;
            let ServerMsg::Status {
                workers,
                tasks,
                now_ms,
                ..
            } = recv(&mut ws).await?
            else {
                bail!("unexpected reply")
            };
            // Orchestrator's clock, like the task timestamps; older ones don't send it.
            let now = now_ms.unwrap_or_else(unix_ms);
            println!("{}", headline(&workers, &tasks, now));
            println!("workers ({}):", workers.len());
            for w in &workers {
                let current = tasks
                    .iter()
                    .find(|t| t.worker == Some(w.id) && t.status == TaskStatus::Running)
                    .map(|t| format!(" · {} {}", &t.id.to_string()[..8], t.activity))
                    .unwrap_or_default();
                println!(
                    "  {} {} {} {:?} roots={} {}{}{current}",
                    w.id,
                    w.info.hostname,
                    w.info.os,
                    w.info.harnesses,
                    w.info.roots.join(","),
                    stats_text(w.stats.as_ref()),
                    if !w.online {
                        " [offline]"
                    } else if w.busy {
                        " [busy]"
                    } else {
                        ""
                    }
                );
            }
            println!("tasks ({}):", tasks.len());
            for (depth, t) in threaded(&tasks) {
                let pad = "    ".repeat(depth);
                let mark = if depth > 0 { "↳ " } else { "" };
                println!(
                    "  {pad}{mark}{} {:<8} {}\n      {pad}{}{}",
                    &t.id.to_string()[..8],
                    format!("{:?}", t.status).to_lowercase(),
                    task_line(t, &workers, now),
                    first_line(&t.prompt, 100),
                    t.summary
                        .as_ref()
                        .map(|s| format!(" -> {}", first_line(s, 80)))
                        .unwrap_or_default()
                );
            }
        }
        Cmd::Show { id } => {
            send(&mut ws, &ClientMsg::Status).await?;
            let ServerMsg::Status { tasks, workers, .. } = recv(&mut ws).await? else {
                bail!("unexpected reply")
            };
            let task = resolve_task(&tasks, id).map_err(anyhow::Error::msg)?;
            send(&mut ws, &ClientMsg::Show { task }).await?;
            let (t, events, truncated) = match recv(&mut ws).await? {
                ServerMsg::TaskDetail {
                    task,
                    events,
                    truncated,
                    ..
                } => (task, events, truncated),
                ServerMsg::Error { message } => bail!(message),
                other => bail!("unexpected reply: {other:?}"),
            };
            let opt = |v: Option<String>| v.unwrap_or_else(|| "-".into());
            println!("id:      {}", t.id);
            println!("status:  {}", format!("{:?}", t.status).to_lowercase());
            println!("harness: {}", placement(&t, &workers));
            println!("worker:  {}", opt(t.worker.map(|w| w.to_string())));
            println!("session: {}", opt(t.session));
            println!("parent:  {}", opt(t.parent.map(|p| p.to_string())));
            let replies: Vec<String> = tasks
                .iter()
                .filter(|r| r.parent == Some(t.id))
                .map(|r| format!("{} {}", &r.id.to_string()[..8], first_line(&r.prompt, 60)))
                .collect();
            if !replies.is_empty() {
                println!("replies: {}", replies.join("\n         "));
            }
            println!("prompt:  {}", t.prompt);
            println!("summary: {}", opt(t.summary));
            println!();
            if truncated {
                println!("(earlier events dropped)");
            }
            for e in &events {
                print_event(t.id, e);
            }
        }
        Cmd::Task {
            prompt,
            cwd,
            harness,
            model,
            follow,
            wait,
            json,
            nested: _,
        } => {
            if *follow || *wait {
                send(&mut ws, &ClientMsg::Subscribe).await?;
            }
            send(
                &mut ws,
                &ClientMsg::Submit {
                    prompt: prompt.clone(),
                    cwd: cwd.clone(),
                    harness: harness.clone(),
                    model: model.clone(),
                    reply_to: None,
                    images: vec![],
                    worker: None,
                },
            )
            .await?;
            let task = submitted(&mut ws).await?;
            if *wait {
                eprintln!("submitted {task}");
                let t = wait_task(&mut ws, task).await?;
                print_final(&t, *json)?;
                return Ok(Some(t));
            }
            println!("submitted {task}");
            if *follow {
                follow_task(&mut ws, task).await?;
            }
        }
        Cmd::Reply {
            id,
            text,
            no_follow,
            wait,
            json,
        } => {
            send(&mut ws, &ClientMsg::Status).await?;
            let ServerMsg::Status { tasks, .. } = recv(&mut ws).await? else {
                bail!("unexpected reply")
            };
            let parent = resolve_task(&tasks, id).map_err(anyhow::Error::msg)?;
            if !no_follow {
                send(&mut ws, &ClientMsg::Subscribe).await?;
            }
            send(
                &mut ws,
                &ClientMsg::Submit {
                    prompt: text.clone(),
                    cwd: None,
                    harness: None,
                    model: None,
                    reply_to: Some(parent),
                    images: vec![],
                    worker: None,
                },
            )
            .await?;
            let task = submitted(&mut ws).await?;
            let line = format!("submitted {task} (reply to {})", &parent.to_string()[..8]);
            if *wait {
                eprintln!("{line}");
                let t = wait_task(&mut ws, task).await?;
                print_final(&t, *json)?;
                return Ok(Some(t));
            }
            println!("{line}");
            if !no_follow {
                follow_task(&mut ws, task).await?;
            }
        }
        Cmd::Cancel { id } => {
            send(&mut ws, &ClientMsg::Status).await?;
            let ServerMsg::Status { tasks, .. } = recv(&mut ws).await? else {
                bail!("unexpected reply")
            };
            let task = resolve_task(&tasks, id).map_err(anyhow::Error::msg)?;
            let short = &task.to_string()[..8];
            match cancel(&args, task).await? {
                TaskStatus::Cancelled => println!("cancelled {short}"),
                _ => println!("cancelling {short}: its worker is stopping it"),
            }
        }
        Cmd::Tail => {
            send(&mut ws, &ClientMsg::Subscribe).await?;
            loop {
                match recv(&mut ws).await? {
                    ServerMsg::Event { task, event, .. } => print_event(task, &event),
                    ServerMsg::Error { message } => eprintln!("warning: {message}"),
                    _ => {}
                }
            }
        }
        Cmd::Dev { .. }
        | Cmd::Ask { .. }
        | Cmd::Routines { .. }
        | Cmd::Apps { .. }
        | Cmd::Guide { .. } => {
            unreachable!()
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `recv` skips what a newer orchestrator sends by this error.
    #[test]
    fn unknown_server_messages_say_unknown_variant() {
        for msg in [
            r#"{"type":"from_the_future"}"#,
            r#"{"type":"event","task":"00000000-0000-0000-0000-000000000000","worker":null,"event":{"type":"nope"}}"#,
        ] {
            let e = serde_json::from_str::<ServerMsg>(msg).unwrap_err();
            assert!(e.to_string().starts_with("unknown variant"), "{e}");
        }
    }

    fn task(nested: bool) -> Cmd {
        Cmd::Task {
            prompt: "p".into(),
            cwd: None,
            harness: None,
            model: None,
            follow: false,
            wait: false,
            json: false,
            nested,
        }
    }

    fn summary(id: &str) -> TaskSummary {
        TaskSummary {
            id: id.parse().unwrap(),
            prompt: String::new(),
            status: TaskStatus::Done,
            worker: None,
            harness: "claude".into(),
            model: None,
            session: None,
            summary: None,
            started_at: None,
            finished_at: None,
            tokens_in: None,
            tokens_out: None,
            activity: String::new(),
            activity_at: None,
            parent: None,
            links: vec![],
            evidence: vec![],
            result: None,
            diff: None,
            plan: vec![],
            attention: Attention::None,
            blocked_until: None,
            approvals: vec![],
            images: vec![],
            send_to: None,
            routine: None,
            routine_mode: None,
        }
    }

    #[test]
    fn nested_submit_refused_unless_opted_in() {
        assert!(check_nested(&task(false), Some("abc")).is_err());
        assert!(check_nested(&task(true), Some("abc")).is_ok());
        assert!(check_nested(&task(false), None).is_ok());
        assert!(check_nested(&task(false), Some("")).is_ok());
        assert!(check_nested(&Cmd::Status, Some("abc")).is_ok());
        let reply = Cmd::Reply {
            id: "a".into(),
            text: "t".into(),
            no_follow: false,
            wait: false,
            json: false,
        };
        assert!(check_nested(&reply, Some("abc")).is_err());
    }

    #[test]
    fn wait_checks_on_finish_or_error_and_ends_on_a_final_status() {
        let id: TaskId = "00000000-0000-0000-0000-00000000000a".parse().unwrap();
        let other: TaskId = "00000000-0000-0000-0000-00000000000b".parse().unwrap();
        let finished = |task| ServerMsg::Event {
            task,
            worker: None,
            event: AgentEvent::Finished {
                ok: true,
                summary: None,
            },
        };
        let status = |s| {
            let mut t = summary(&id.to_string());
            t.status = s;
            ServerMsg::Status {
                workers: vec![],
                tasks: vec![summary(&other.to_string()), t],
                now_ms: None,
                update: Update::None,
                core_update: None,
                default_harness: None,
            }
        };
        assert_eq!(wait_step(id, finished(other)), Wait::Pending);
        assert_eq!(wait_step(id, finished(id)), Wait::Check);
        let lagged = ServerMsg::Error {
            message: "dropped 3 events; re-run status".into(),
        };
        assert_eq!(wait_step(id, lagged), Wait::Check);
        let text = ServerMsg::Event {
            task: id,
            worker: None,
            event: AgentEvent::Text { text: "hi".into() },
        };
        assert_eq!(wait_step(id, text), Wait::Pending);
        let cancelled = ServerMsg::Event {
            task: id,
            worker: None,
            event: AgentEvent::Cancelled,
        };
        assert_eq!(wait_step(id, cancelled), Wait::Check);
        assert_eq!(wait_step(id, status(TaskStatus::Running)), Wait::Pending);
        for s in [TaskStatus::Done, TaskStatus::Failed, TaskStatus::Cancelled] {
            let Wait::Over(t) = wait_step(id, status(s)) else {
                panic!("{s:?}")
            };
            assert_eq!((t.id, t.status), (id, s));
        }
    }

    #[test]
    fn exit_codes_tell_failed_from_no_result() {
        let done = Ok(Some(summary("00000000-0000-0000-0000-00000000000a")));
        let mut t = summary("00000000-0000-0000-0000-00000000000a");
        t.status = TaskStatus::Failed;
        let failed = Ok(Some(t));
        let err = || Err(anyhow::anyhow!("connecting"));
        assert_eq!(exit_code(true, &done), 0);
        assert_eq!(exit_code(true, &failed), 1);
        assert_eq!(exit_code(true, &err()), 2);
        assert_eq!(exit_code(false, &Ok(None)), 0);
        assert_eq!(exit_code(false, &err()), 1);
    }

    #[test]
    fn json_needs_wait_and_wait_excludes_follow() {
        let parse = |xs: &[&str]| Args::try_parse_from([&["mis"], xs].concat());
        assert!(parse(&["task", "p", "--wait", "--json"]).is_ok());
        assert!(parse(&["reply", "ab", "t", "--wait"]).is_ok());
        assert!(parse(&["task", "p", "--json"]).is_err());
        assert!(parse(&["task", "p", "--wait", "--follow"]).is_err());
        assert!(parse(&["reply", "ab", "t", "--wait", "--no-follow"]).is_err());
    }

    #[test]
    fn ask_question_reads_id_and_question() {
        let w = |xs: &[&str]| ask_question(&xs.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(w(&[]).unwrap(), FLEET_QUESTION);
        assert_eq!(w(&["why so slow?"]).unwrap(), "why so slow?");
        assert_eq!(
            w(&["facade"]).unwrap(),
            "facade",
            "short hex word is a question"
        );
        assert!(w(&["81df88c0"])
            .unwrap()
            .starts_with("About task 81df88c0: what was it"));
        assert_eq!(
            w(&["81df88c0", "why?"]).unwrap(),
            "About task 81df88c0: why?"
        );
        assert!(w(&["why slow", "x"]).is_err());
    }

    #[test]
    fn ask_command_points_claude_at_mcp_only() {
        assert_eq!(
            mcp_url("ws://127.0.0.1:7474/").unwrap(),
            "http://127.0.0.1:7474/mcp"
        );
        assert_eq!(mcp_url("wss://m.example").unwrap(), "https://m.example/mcp");
        assert!(mcp_url("http://x").is_err());
        let headers = [("authorization", "Bearer s3cret".to_string())];
        let (argv, env) = ask_command("http://h/mcp", "haiku", "-q", &headers);
        assert!(
            !argv.iter().any(|a| a.contains("s3cret")),
            "secret not in argv"
        );
        assert_eq!(
            env,
            [("MIS_ASK_H0".to_string(), "Bearer s3cret".to_string())]
        );
        let at = |flag: &str| &argv[argv.iter().position(|a| a == flag).unwrap() + 1];
        let config: serde_json::Value = serde_json::from_str(at("--mcp-config")).unwrap();
        let mis = &config["mcpServers"]["mis"];
        assert_eq!(mis["url"], "http://h/mcp");
        assert_eq!(mis["headers"]["authorization"], "${MIS_ASK_H0}");
        assert_eq!(at("--allowedTools"), "mcp__mis");
        assert_eq!(at("--tools"), "");
        assert_eq!(at("--max-turns"), "6");
        assert!(argv.contains(&"--model=haiku".to_string()));
        // Question last, after `--`, so a leading '-' isn't a flag.
        assert_eq!(argv[argv.len() - 2..], ["--", "-q"]);
    }

    #[test]
    fn replies_nest_under_their_parent() {
        let id = |n: u8| format!("{n:08x}-0000-0000-0000-000000000000");
        let mut tasks: Vec<_> = (1..=4).map(|n| summary(&id(n))).collect();
        tasks[2].parent = Some(tasks[0].id); // 3 replies to 1
        tasks[3].parent = Some(tasks[2].id); // 4 replies to 3
        let order: Vec<_> = threaded(&tasks)
            .iter()
            .map(|(d, t)| (*d, t.id.to_string()[..8].to_string()))
            .collect();
        assert_eq!(
            order,
            [(0, id(1)), (1, id(3)), (2, id(4)), (0, id(2))].map(|(d, s)| (d, s[..8].to_string()))
        );
        // Parent not listed: shown at the top.
        assert_eq!(
            threaded(&tasks[2..])
                .iter()
                .map(|(d, _)| *d)
                .collect::<Vec<_>>(),
            [0, 1]
        );
    }

    #[test]
    fn stats_text_formats_or_dashes() {
        assert_eq!(stats_text(None), "stats: -");
        let s = WorkerStats {
            disk_free_gb: 1.0,
            disk_used_pct: 38,
            cpu_pct: 64,
            mem_pct: 82,
            ..Default::default()
        };
        assert_eq!(stats_text(Some(&s)), "disk 38% cpu 64% mem 82%");
    }

    #[test]
    fn app_lines_show_live_ready_and_releases() {
        let r = |n, at, size| AppRelease {
            n,
            at,
            sha256: "ab".repeat(32),
            size,
        };
        let a = AppView {
            slug: "demo".into(),
            title: "Demo".into(),
            url: Some("http://127.0.0.1:7475/a/demo/".into()),
            active: Some(1),
            releases: vec![r(1, 0, 512), r(2, 60_000, 1536)],
            members: vec![
                AppMember {
                    email: "me@example.com".into(),
                    role: AppRole::Owner,
                },
                AppMember {
                    email: "k@example.com".into(),
                    role: AppRole::Viewer,
                },
            ],
            draft: None,
            role: None,
            feedback: vec![],
            review: None,
        };
        assert_eq!(
            app_lines(&a, 120_000),
            "demo · Demo · v1 live · v2 ready · http://127.0.0.1:7475/a/demo/\n    \
             shared with me@example.com (owner), k@example.com (viewer)\n    \
             v2 · 1m00s ago · 1.5 KiB · abababababab\n    \
             v1 · 2m00s ago · 512 B · abababababab · live"
        );
        let staged = AppView {
            active: None,
            url: None,
            members: vec![],
            ..a
        };
        assert!(app_lines(&staged, 0)
            .starts_with("demo · Demo · not live · v2 ready\n    shared with no one\n"));
        let drafted = AppView {
            draft: Some(AppDraft {
                id: Default::default(),
                release: 2,
                pr: "https://github.com/o/r/pull/7".into(),
                head: "ab".repeat(20),
                note: None,
                before: false,
                after: true,
                task: None,
                at: 0,
            }),
            ..staged
        };
        assert!(app_lines(&drafted, 0)
            .contains("shared with no one\n    draft v2 · https://github.com/o/r/pull/7\n"));
    }

    #[test]
    fn pack_leaves_out_hidden_files_and_refuses_symlinks() {
        let dir = std::env::temp_dir().join(format!("mis-pack-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("js")).unwrap();
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::write(dir.join("index.html"), "x").unwrap();
        std::fs::write(dir.join("js/app.js"), "y").unwrap();
        std::fs::write(dir.join(".DS_Store"), "z").unwrap();
        std::fs::write(dir.join(".git/HEAD"), "z").unwrap();
        let tar_gz = pack(&dir).unwrap();
        let mut ar = tar::Archive::new(flate2::read::GzDecoder::new(tar_gz.as_slice()));
        let paths: Vec<String> = (ar.entries().unwrap())
            .map(|e| e.unwrap().path().unwrap().display().to_string())
            .collect();
        assert_eq!(paths, ["index.html", "js/app.js"]);
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("/etc/passwd", dir.join("pw")).unwrap();
            assert!(pack(&dir).unwrap_err().to_string().contains("symlink"));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn routine_line_shows_schedule_last_run_and_error() {
        let task: TaskId = "ab12cd34-0000-0000-0000-000000000000".parse().unwrap();
        let mut r = RoutineView {
            name: "pr-grooming".into(),
            file: "pr-grooming.md".into(),
            trigger: Some("every 6h".into()),
            harness: None,
            model: None,
            worker: None,
            cwd: None,
            paused: false,
            mode: Some(RoutineMode::Report),
            merge: None,
            changed: false,
            pin: None,
            prompt: None,
            next_at: Some(3_600_000 + 65_000),
            last_at: Some(3_600_000 - 192_000),
            last_task: Some(task),
            last_status: Some(TaskStatus::Done),
            error: None,
        };
        assert_eq!(
            routine_line(&r, 3_600_000),
            "pr-grooming · every 6h · next in 1m05s · last 3m12s ago: done (ab12cd34)"
        );
        r.paused = true;
        r.next_at = None;
        r.error = Some("no worker named mac".into());
        assert_eq!(
            routine_line(&r, 3_600_000),
            "pr-grooming · every 6h · paused · last 3m12s ago: done (ab12cd34)\n    error: no worker named mac"
        );
        r.mode = Some(RoutineMode::Live);
        assert!(routine_line(&r, 0).starts_with("pr-grooming · every 6h · LIVE · paused"));
    }

    #[test]
    fn task_line_shows_time_tokens_activity() {
        let mut t = summary("aaaa0000-0000-0000-0000-000000000000");
        t.activity = "> Bash ls".into();
        assert_eq!(task_line(&t, &[], 0), "claude · > Bash ls");
        t.started_at = Some(1_000);
        t.tokens_in = Some(12_345);
        t.tokens_out = Some(1_100);
        // Running: up to now. Finished: up to finished_at.
        assert_eq!(
            task_line(&t, &[], 65_000),
            "claude · 1m04s · 12.3k/1.1k · > Bash ls"
        );
        t.finished_at = Some(43_000);
        assert_eq!(
            task_line(&t, &[], 9_999_999),
            "claude · 42s · 12.3k/1.1k · > Bash ls"
        );
        assert_eq!(
            (tokens(850), tokens(1_234_567)),
            ("850".into(), "1.2M".into())
        );
    }

    #[test]
    fn placement_shows_known_parts() {
        let mut t = summary("aaaa0000-0000-0000-0000-000000000000");
        assert_eq!(placement(&t, &[]), "claude");
        t.model = Some("sonnet".into());
        let wid: WorkerId = "bbbbbbbb-0000-0000-0000-000000000000".parse().unwrap();
        t.worker = Some(wid);
        assert_eq!(placement(&t, &[]), "claude/sonnet @ bbbbbbbb");
        let w = WorkerSummary {
            id: wid,
            info: WorkerInfo {
                hostname: "mini".into(),
                os: "macos".into(),
                arch: "aarch64".into(),
                harnesses: vec![],
                roots: vec![],
                models: Default::default(),
                ..Default::default()
            },
            busy: false,
            online: true,
            stats: None,
            stats_at: None,
            new_tools: vec![],
            update: Default::default(),
        };
        assert_eq!(placement(&t, &[w]), "claude/sonnet @ mini");
        t.harness.clear();
        t.model = None;
        t.worker = None;
        assert_eq!(placement(&t, &[]), "-");
    }
}
