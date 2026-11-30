//! The `fil` command line.


use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use serde_json::{Value, json};
use std::io::{ErrorKind, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use crate::store::{self, Changeset, Entry, Store, Tree};
use crate::{claims, export, import, mcp, pack, release, remote, review, secrets, web, why, workspace};

#[derive(Parser)]
#[command(name = "fil", version, about = "Version control built for LLM agents")]
pub(crate) struct Cli {
    /// Machine-readable JSON output (one line; empty fields omitted)
    #[arg(long, global = true)]
    json: bool,
    /// Print full 64-character ids instead of 12-character prefixes
    #[arg(long, global = true)]
    full_ids: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Working-copy changes and conflicts
    Status,
    /// What changed: uncommitted work by default, or between two revisions
    Diff {
        /// Default: the parent of `to` (so a bare `fil diff` shows what you haven't committed)
        from: Option<String>,
        /// Default: @ in a workspace, else main
        to: Option<String>,
        /// Only list changed paths
        #[arg(long)]
        names: bool,
        /// Don't cut long patches
        #[arg(long)]
        full: bool,
    },
    /// Finish the working copy as a changeset and start a new one
    Commit(CommitArgs),
    /// Rebase committed work onto the trunk and move the trunk to it (exit code 2 on conflict)
    Land(LandArgs),
    /// Commit (if anything changed) and land, in one step: the usual way to put work on the trunk
    Ship {
        #[command(flatten)]
        commit: CommitArgs,
        #[command(flatten)]
        land: LandArgs,
    },
    /// Revert an operation (default: this workspace's latest; undo twice to redo)
    Undo { op: Option<usize> },
    /// Claim paths you're about to work on, so other agents don't do the same work (exit code 4 if taken)
    Claim {
        #[arg(required = true)]
        paths: Vec<String>,
        /// How long the claim lasts: 90s, 30m, 2h, 1d
        #[arg(long, default_value = "30m")]
        ttl: String,
        /// What you're doing there, shown to other agents
        #[arg(long, default_value = "")]
        intent: String,
    },
    /// Release your claims (all of them without paths)
    Unclaim { paths: Vec<String> },
    /// Active claims of every agent
    Claims,
    /// Mark conflicted paths as resolved, keeping their current content
    Resolve {
        #[arg(required = true)]
        paths: Vec<String>,
    },
    /// Which changeset wrote a file (or one of its lines), and why: intent and transcript excerpt
    Why {
        path: String,
        line: Option<usize>,
        /// Revision to look from (default: @ in a workspace, else main)
        #[arg(long)]
        rev: Option<String>,
    },
    /// Which changeset wrote each line of a file, as ranges of lines
    Blame {
        path: String,
        /// Revision to look from (default: @ in a workspace, else main)
        #[arg(long)]
        rev: Option<String>,
    },
    /// First-parent history, newest first
    Log {
        #[arg(default_value = "main")]
        rev: String,
        /// How many changesets (0 = all)
        #[arg(short = 'n', default_value_t = 20)]
        limit: usize,
        /// Only the changesets that changed this file, or a file in this directory
        #[arg(long)]
        path: Option<String>,
    },
    /// A changeset and its diff against its first parent
    Show {
        /// Default: @ in a workspace (your working copy), else main
        rev: Option<String>,
        /// Only list changed paths
        #[arg(long)]
        names: bool,
        /// Don't cut long patches
        #[arg(long)]
        full: bool,
    },
    /// Print a file's raw content at a revision
    Cat { rev: String, path: String },
    /// List files at a revision
    Ls {
        #[arg(default_value = "main")]
        rev: String,
    },
    /// Operations recorded for this workspace (all workspaces outside one), oldest first
    Oplog {
        /// How many of the latest ops (0 = all)
        #[arg(short = 'n', default_value_t = 50)]
        limit: usize,
    },
    /// The transcript kept with a changeset (`commit --trace`)
    Trace {
        rev: String,
        /// Don't cut long transcripts
        #[arg(long)]
        full: bool,
    },
    /// What landed recently, riskiest first
    Review {
        /// 30m, 24h, 7d, all, or a unix timestamp
        #[arg(long, default_value = "24h")]
        since: String,
        #[arg(long, default_value = "main")]
        trunk: String,
    },
    /// Name a landed changeset as a release that never moves, with notes since the previous one
    Release {
        /// e.g. v1.2.0
        name: String,
        /// Default: the head of the trunk
        rev: Option<String>,
        /// Default: this workspace's trunk, else main
        #[arg(long)]
        trunk: Option<String>,
    },
    /// Releases, newest first
    Releases,
    /// Create or list workspaces (one directory per agent)
    #[command(subcommand)]
    Workspace(WsCmd),
    /// Bring more paths of a sparse workspace onto disk
    Expand {
        #[arg(required = true)]
        paths: Vec<String>,
    },
    /// Create an empty repository in the current directory
    Init,
    /// Import the history of HEAD from a git repository
    Import {
        git_dir: PathBuf,
        #[arg(long = "ref", default_value = "main")]
        ref_name: String,
    },
    /// Write a trunk's history into a git repository (a bare one is created if missing), e.g. to push it to GitHub
    Export {
        git_dir: PathBuf,
        #[arg(long, default_value = "main")]
        rev: String,
        /// Git branch to write
        #[arg(long, default_value = "main")]
        branch: String,
        /// Then git push the branch to this git remote or URL
        #[arg(long)]
        push: Option<String>,
    },
    /// Hubs to share with
    #[command(subcommand)]
    Remote(RemoteCmd),
    /// Send a trunk to a hub; if it moved there, the hub replays your changesets on top (exit 2 if they conflict)
    Push {
        #[arg(default_value = "origin")]
        remote: String,
        #[arg(long, default_value = "main")]
        trunk: String,
    },
    /// Get a trunk from a hub; unpushed local changesets are replayed on top (exit 2 if they conflict)
    Pull {
        #[arg(default_value = "origin")]
        remote: String,
        #[arg(long, default_value = "main")]
        trunk: String,
    },
    /// Copy a repository from a hub into a new directory
    Clone {
        url: String,
        dir: PathBuf,
        #[arg(long)]
        token: Option<String>,
        /// Only the history now: file contents are fetched from the hub when first read
        #[arg(long)]
        lazy: bool,
    },
    /// Read-only web UI: code, changesets, agents, activity, review
    Serve {
        #[arg(long, default_value = "127.0.0.1:7777")]
        addr: String,
    },
    /// Run as an MCP server on stdio (for Claude Code, Cursor, …); start it in the workspace
    Mcp {
        /// Directory to work in (default: the current one)
        #[arg(long)]
        dir: Option<PathBuf>,
        /// Return JSON results (structuredContent) for agents that call tools from code
        #[arg(long)]
        structured: bool,
    },
    /// Compress loose objects together into a pack (much smaller on disk)
    Repack {
        /// Also merge the existing packs into the new one
        #[arg(long)]
        all: bool,
    },
    /// List refs
    Refs,
}

#[derive(clap::Args)]
struct CommitArgs {
    #[arg(short, long)]
    message: String,
    /// Why (default: the intents of your claims on the changed paths)
    #[arg(long)]
    intent: Option<String>,
    /// A file to keep with the changeset, typically your session transcript (secrets are refused)
    #[arg(long)]
    trace: Option<PathBuf>,
    /// Extra provenance, e.g. --meta model=claude-opus-5-5 (repeatable)
    #[arg(long, value_name = "KEY=VALUE")]
    meta: Vec<String>,
}

#[derive(clap::Args)]
struct LandArgs {
    /// Also land these workspaces (on other trunks) in the same atomic step
    #[arg(long)]
    with: Vec<String>,
    /// Run this shell command on the merged tree first; the trunk moves only if it succeeds (exit code 3 otherwise)
    #[arg(long)]
    verify: Option<String>,
    #[arg(long, default_value = "10m")]
    verify_timeout: String,
    /// Land even on paths another agent has claimed
    #[arg(long)]
    force_claims: bool,
}

#[derive(Subcommand)]
enum RemoteCmd {
    /// Add a hub: fil remote add origin https://hub.example.com/<repo> --token …
    Add {
        name: String,
        url: String,
        /// Access token (or set FIL_TOKEN)
        #[arg(long)]
        token: Option<String>,
    },
    List,
}

#[derive(Subcommand)]
enum WsCmd {
    /// Create a workspace in an empty or new directory
    Add {
        name: String,
        /// Default: a folder named after the workspace
        dir: Option<PathBuf>,
        /// Starting revision (default: the trunk)
        #[arg(long)]
        rev: Option<String>,
        /// The ref this workspace lands on
        #[arg(long, default_value = "main")]
        trunk: String,
        /// Only put these path prefixes on disk (repeatable); the rest stays readable with `fil cat`
        #[arg(long)]
        sparse: Vec<String>,
    },
    List,
    /// Unregister a workspace, release its claims and delete its folder (ignored files included)
    Remove {
        name: String,
        /// Drop uncommitted or unlanded work
        #[arg(long)]
        force: bool,
    },
}

type Change<'a> = (&'a str, Option<&'a Entry>, Option<&'a Entry>);

/// Longer patches are cut unless `--full`: an agent pays for every line it reads.
const PATCH_LINES: usize = 1000;
static FULL_IDS: AtomicBool = AtomicBool::new(false);

/// An id as printed: a 12-character prefix (still unique enough to type back, and fil
/// refuses ambiguous prefixes), or the whole hash with `--full-ids`.
fn sid(id: &str) -> &str {
    if FULL_IDS.load(Ordering::Relaxed) || id.len() < 12 { id } else { &id[..12] }
}

fn is_id(v: &str) -> bool {
    v.len() == 64 && v.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// JSON as printed: ids shortened, and null / empty fields dropped (absent means empty).
fn compact(v: Value) -> Value {
    match v {
        Value::Object(m) => Value::Object(
            m.into_iter()
                .filter_map(|(k, v)| {
                    // Content fields are printed as they are, whatever they look like.
                    let v = if matches!(k.as_str(), "path" | "patch" | "message" | "title" | "text") { v } else { compact(v) };
                    let empty = match &v {
                        Value::Null => true,
                        Value::String(s) => s.is_empty(),
                        Value::Array(a) => a.is_empty(),
                        Value::Object(o) => o.is_empty(),
                        _ => false,
                    };
                    (!empty).then_some((k, v))
                })
                .collect(),
        ),
        Value::Array(a) => Value::Array(a.into_iter().map(compact).collect()),
        Value::String(s) if is_id(&s) => Value::String(sid(&s).to_string()),
        v => v,
    }
}

/// Keeps the first `max` lines; returns how many were dropped.
fn cap_lines(text: String, max: usize) -> (String, usize) {
    let total = text.lines().count();
    if total <= max {
        return (text, 0);
    }
    let kept: String = text.split_inclusive('\n').take(max).collect();
    (kept, total - max)
}

/// Exit codes: 0 success, 1 error, 2 conflict, 3 verification failed, 4 claimed by another agent,
/// 5 secrets found.
pub fn main() {
    let args: Vec<String> = std::env::args().collect();
    if let Some(hint) = args.get(1).and_then(|a| git_habit(a)) {
        eprintln!("error: fil has no `{}`: {hint}", args[1]);
        std::process::exit(1);
    }
    let cli = Cli::try_parse().unwrap_or_else(|e| {
        let _ = e.print();
        // Exit code 2 means "conflict" in fil: a mistyped command is a plain error.
        std::process::exit(if e.use_stderr() { 1 } else { 0 })
    });
    let mut out = std::io::stdout().lock();
    match run(cli, &mut out).and_then(|code| Ok((code, out.flush()?))) {
        Ok((code, ())) => std::process::exit(code),
        // `fil log | head` closes the pipe early: that's success, not an error.
        Err(e) if e.downcast_ref::<std::io::Error>().is_some_and(|io| io.kind() == ErrorKind::BrokenPipe) => {}
        Err(e) => {
            // A bare OS error says what failed, not where: name the usual culprit.
            let bare = e.chain().count() == 1 && e.downcast_ref::<std::io::Error>().is_some_and(|io| io.kind() == ErrorKind::PermissionDenied);
            let hint = if bare { " (fil writes to the repository's .fil folder and your workspace: check their owner and permissions)" } else { "" };
            eprintln!("error: {e:#}{hint}");
            std::process::exit(exit_code(&e));
        }
    }
}

/// The revision `why` and `blame` look from (default: @ in a workspace, else main), and the working copy if any.
fn look_from(s: &Store, rev: Option<String>) -> Result<(String, Option<String>)> {
    let wc = if s.workspace.is_some() { Some(s.resolve("@")?) } else { None };
    let rev = rev.unwrap_or_else(|| if wc.is_some() { "@".into() } else { "main".into() });
    Ok((s.resolve(&rev)?, wc))
}

/// What to type instead of a git command that fil doesn't have.
fn git_habit(cmd: &str) -> Option<&'static str> {
    Some(match cmd {
        "add" | "stage" => "there is no staging, every command records your files. `fil status` shows them, `fil commit -m` saves them",
        "checkout" | "switch" | "branch" | "worktree" => "one workspace per task replaces branches: `fil workspace add <name>`, then work in that folder",
        "merge" | "rebase" | "sync" | "update" | "fetch" => "`fil land` rebases your work on the trunk and moves the trunk; with nothing to land it brings in the others' work",
        "reset" | "restore" | "revert" | "stash" => "`fil undo` reverts the last operation (again to redo), `fil oplog` lists them. To drop a file's changes: `fil cat @~1 <path> > <path>`",
        "annotate" => "`fil blame <path>` says which changeset wrote each line, `fil why <path> <line>` why",
        "rm" | "mv" => "delete or move the file with your usual tools: fil records it at the next command",
        _ => return None,
    })
}

/// Exit code of a failed command.
pub(crate) fn exit_code(e: &anyhow::Error) -> i32 {
    if e.downcast_ref::<claims::Blocked>().is_some() {
        4
    } else if e.downcast_ref::<remote::Diverged>().is_some() || e.downcast_ref::<workspace::Conflicted>().is_some() {
        2
    } else if e.downcast_ref::<secrets::SecretsFound>().is_some() {
        5
    } else {
        1
    }
}

pub(crate) fn run(cli: Cli, out: &mut impl Write) -> Result<i32> {
    FULL_IDS.store(cli.full_ids, Ordering::Relaxed);
    if let Cmd::Mcp { dir, structured } = &cli.cmd {
        if let Some(d) = dir {
            std::env::set_current_dir(d)?;
        }
        mcp::serve(*structured)?;
        return Ok(0);
    }
    let cwd = std::env::current_dir()?;
    if let Cmd::Clone { url, dir, token, lazy } = &cli.cmd {
        let (_, pulled) = remote::clone(url, dir, token.as_deref(), *lazy)?;
        let text: Vec<String> = pulled.iter().map(|p| format!("{}\t{}\t{} objects", p.trunk, p.to.as_deref().map_or("-", sid), p.objects)).collect();
        emit(out, cli.json, json!({"cloned": dir, "trunks": pulled}), &text.join("\n"))?;
        return Ok(0);
    }
    if let Cmd::Init = cli.cmd {
        Store::init(&cwd)?;
        emit(out, cli.json, json!({"initialized": cwd.join(".fil")}), "initialized .fil")?;
        return Ok(0);
    }
    let mut s = Store::open(&cwd)?;
    if let Some(ws) = &s.workspace {
        workspace::snapshot(&s, ws)?; // every command sees (and records) the files on disk
        s = Store::open(&cwd)?; // the snapshot may have widened a sparse view
    }
    let (committed, land_args) = match &cli.cmd {
        Cmd::Land(l) => (None, l),
        Cmd::Ship { commit, land } => {
            let ws = workspace::ctx(&s)?;
            let dirty = !workspace::status(&s, ws)?.changes.is_empty();
            // Nothing new on disk is fine: what was committed earlier still lands.
            (if dirty { Some(commit_with(&s, commit)?.0) } else { None }, land)
        }
        _ => return run_cmd(&s, cli.cmd, cli.json, out).map(|()| 0),
    };
    {
        let LandArgs { with, verify, verify_timeout, force_claims } = land_args;
        let timeout = std::time::Duration::from_secs(claims::parse_duration(verify_timeout)? as u64);
        let opts = workspace::LandOpts { verify: verify.clone(), timeout, force_claims: *force_claims };
        let l = workspace::land(&s, with, &opts)?;
        let conflict = l.workspaces.iter().any(|w| !w.conflicts.is_empty());
        let failed = l.workspaces.iter().any(|w| w.verify.as_ref().is_some_and(|v| !v.ok));
        let mut text = vec![];
        for w in &l.workspaces {
            text.push(match (&w.conflicts[..], w.landed.len(), &w.verify) {
                (_, _, Some(v)) if !v.ok => {
                    let why = if v.timed_out { format!("timed out after {}ms", v.ms) } else { format!("exit {}", v.exit.unwrap_or(-1)) };
                    format!("{}: verification failed ({why}), {} not moved\n{}", w.workspace, w.trunk, v.output)
                }
                ([], 0, _) => format!("{}: up to date with {}", w.workspace, w.trunk),
                ([], n, Some(v)) => format!("{}: landed {n} changeset(s) on {} (verified in {}ms)", w.workspace, w.trunk, v.ms),
                ([], n, None) => format!("{}: landed {n} changeset(s) on {}", w.workspace, w.trunk),
                (c, _, _) => format!("{}: conflicts in {} (fix the files or `fil resolve`, then commit and land again)", w.workspace, c.join(", ")),
            });
        }
        let mut v = json!(l);
        if let Some(id) = &committed {
            v["committed"] = id.as_str().into();
            text.insert(0, format!("committed {}", sid(id)));
        }
        emit(out, cli.json, v, &text.join("\n"))?;
        Ok(if conflict { 2 } else if failed { 3 } else { 0 })
    }
}

/// `fil commit`: returns (committed, new @).
fn commit_with(s: &Store, a: &CommitArgs) -> Result<(String, String)> {
    let info = workspace::CommitInfo { message: &a.message, intent: a.intent.as_deref(), trace: a.trace.as_deref(), meta: &a.meta };
    workspace::commit(s, &info)
}

fn run_cmd(s: &Store, cmd: Cmd, as_json: bool, out: &mut impl Write) -> Result<()> {
    let cli = Cli { json: as_json, full_ids: false, cmd };
    match cli.cmd {
        Cmd::Land(_) | Cmd::Ship { .. } | Cmd::Mcp { .. } | Cmd::Clone { .. } => unreachable!(),
        Cmd::Remote(RemoteCmd::Add { name, url, token }) => {
            remote::add(s, &name, &url, token.as_deref())?;
            emit(out, cli.json, json!({"remote": name, "url": url}), &format!("remote {name} -> {url}"))
        }
        Cmd::Remote(RemoteCmd::List) => {
            let l = remote::list(s)?;
            let text: Vec<String> = l.iter().map(|(n, u)| format!("{n}\t{u}")).collect();
            emit(out, cli.json, json!(l), &text.join("\n"))
        }
        Cmd::Push { remote: r, trunk } => {
            let p = remote::push(s, &r, &trunk)?;
            let text = match () {
                _ if p.objects == 0 && p.from.as_deref() == Some(p.to.as_str()) => format!("{trunk}: up to date with {r}"),
                _ if p.rebased > 0 => format!("{trunk}: pushed {} objects, {} changeset(s) replayed on {r}'s newer work, now at {}", p.objects, p.rebased, sid(&p.to)),
                _ => format!("{trunk}: pushed {} objects, {r} now at {}", p.objects, sid(&p.to)),
            };
            emit(out, cli.json, json!(p), &text)
        }
        Cmd::Pull { remote: r, trunk } => {
            let p = remote::pull(s, &r, &trunk)?;
            let text = match (&p.from, &p.to) {
                (a, b) if a == b => format!("{trunk}: up to date (or ahead of {r}: push)"),
                (_, Some(to)) if p.rebased > 0 => format!("{trunk}: {} objects from {r}, {} local changeset(s) replayed on top, now at {}", p.objects, p.rebased, sid(to)),
                (_, Some(to)) => format!("{trunk}: {} objects from {r}, now at {}", p.objects, sid(to)),
                _ => String::new(),
            };
            emit(out, cli.json, json!(p), &text)
        }
        Cmd::Claim { paths, ttl, intent } => {
            let ws = workspace::ctx(s)?;
            let got = claims::claim(s, &ws.name, &paths, claims::parse_duration(&ttl)?, &intent)?;
            let text: Vec<String> = got.iter().map(|c| format!("claimed\t{}\tfor {}", c.path, span(c.until - workspace::now()))).collect();
            emit(out, cli.json, json!({"claimed": got}), &text.join("\n"))
        }
        Cmd::Unclaim { paths } => {
            let n = claims::release(s, &workspace::ctx(s)?.name, &paths)?;
            emit(out, cli.json, json!({"released": n}), &format!("released {n} claim(s)"))
        }
        Cmd::Claims => {
            let held = claims::active(s)?;
            let t = workspace::now();
            let text: Vec<String> = held.iter().map(|h| format!("{}\t{}\t{} left\t{}", h.workspace, h.claim.path, span(h.claim.until - t), h.claim.intent)).collect();
            emit(out, cli.json, json!(held), &text.join("\n"))
        }
        Cmd::Serve { addr } => web::serve(Store::open(s.root().parent().context("repository has no parent directory")?)?, &addr),
        Cmd::Expand { paths } => {
            let n = workspace::expand(s, &paths)?;
            emit(out, cli.json, json!({"materialized": n}), &format!("{n} files now on disk"))
        }
        Cmd::Release { name, rev, trunk } => {
            let trunk = trunk.unwrap_or_else(|| s.workspace.as_ref().map_or("main".into(), |w| w.trunk.clone()));
            let r = release::create(s, &name, rev.as_deref(), &trunk)?;
            let mut text = vec![format!("release\t{}\t{}\t{}", r.name, sid(&r.id), r.trunk)];
            text.push(match &r.since {
                Some(p) => format!("since\t{p}\t{} changeset(s)", r.notes.len()),
                None => format!("since\tthe beginning\t{}{} changeset(s)", r.notes.len(), if r.more { "+" } else { "" }),
            });
            text.push(match &r.verified {
                Some(cmd) => format!("verified\tby `{cmd}`"),
                None => "verified\tno (land --verify attests the changeset it lands)".into(),
            });
            for n in &r.notes {
                text.push(format!("{}\t{}\t{}", sid(&n.id), n.author, n.title));
                if let Some(i) = &n.intent {
                    text.push(format!("\twhy: {i}"));
                }
            }
            if r.more {
                text.push(format!("… older changesets not listed (`fil log {} -n 0`)", r.name));
            }
            emit(out, cli.json, json!(r), &text.join("\n"))
        }
        Cmd::Releases => {
            let l = release::list(s)?;
            let text: Vec<String> = l.iter().map(|r| format!("{}\t{}\t{}\t{}", r.name, sid(&r.id), iso(r.time), r.title)).collect();
            emit(out, cli.json, json!(l), &text.join("\n"))
        }
        Cmd::Review { since, trunk } => {
            let r = review::review(s, &trunk, review::parse_since(&since, workspace::now())?)?;
            let mut text = vec![];
            for c in &r.changesets {
                text.push(format!("{}\t{}\t{}\t+{} -{}\t{}", c.risk, sid(&c.id), c.author, c.added, c.removed, c.title));
                text.extend(c.reasons.iter().map(|why| format!("\t- {why}")));
            }
            emit(out, cli.json, json!(r), &text.join("\n"))
        }
        Cmd::Workspace(WsCmd::Add { name, dir, rev, trunk, sparse }) => {
            let dir = dir.unwrap_or_else(|| PathBuf::from(&name));
            let wc = workspace::add(s, &name, &dir, rev.as_deref(), &trunk, &sparse)?;
            emit(out, cli.json, json!({"workspace": name, "wc": wc}), &format!("workspace {name} at {}", dir.display()))
        }
        Cmd::Workspace(WsCmd::List) => {
            let l = workspace::list(s)?;
            let v = json!(l);
            let text: Vec<String> = l.iter().map(|w| format!("{}\t{}\t{}", w.name, w.trunk.as_deref().unwrap_or("?"), w.path)).collect();
            emit(out, cli.json, v, &text.join("\n"))
        }
        Cmd::Workspace(WsCmd::Remove { name, force }) => {
            let r = workspace::remove(s, &name, force)?;
            let folder = if r.deleted { "deleted" } else { "left alone" };
            let last = r.wc.as_deref().map_or("-", sid);
            let text = format!("removed workspace {name} (folder {} {folder}, last @ {last})", r.path);
            emit(out, cli.json, json!(r), &text)
        }
        Cmd::Status => {
            let v = json!(workspace::status(s, workspace::ctx(s)?)?);
            let mut text: Vec<String> = v["changes"].as_array().unwrap().iter().map(|c| format!("{}\t{}", c["status"].as_str().unwrap(), c["path"].as_str().unwrap())).collect();
            text.extend(v["conflicts"].as_array().unwrap().iter().map(|p| format!("C\t{}", p.as_str().unwrap())));
            text.extend(v["blocked"].as_array().unwrap().iter().map(|b| format!("X\t{}\tsecret: {} line {}", b["path"].as_str().unwrap(), b["rule"].as_str().unwrap(), b["line"])));
            let (trunk, ahead, behind) = (v["trunk"].as_str().unwrap(), v["ahead"].as_u64().unwrap(), v["behind"].as_u64().unwrap());
            if ahead > 0 {
                text.push(format!("ahead\t{ahead}\tcommitted, not on {trunk} yet: fil land"));
            }
            if behind > 0 {
                text.push(format!("behind\t{behind}\tnew on {trunk} since your base: fil land brings them in"));
            }
            emit(out, cli.json, v, &text.join("\n"))
        }
        Cmd::Why { path, line, rev } => {
            let (rev, wc) = look_from(s, rev)?;
            let w = why::why(s, &rev, &path, line, wc.as_deref())?;
            let mut text = vec![format!("changeset\t{}", sid(&w.id)), format!("author\t{}", w.author), format!("time\t{}", iso(w.time)), format!("title\t{}", w.title)];
            if !w.committed {
                text.push("note\tnot committed yet: only in this working copy".into());
            }
            if let Some(i) = &w.intent {
                text.push(format!("intent\t{i}"));
            }
            if let Some(l) = w.line {
                text.push(format!("line\t{l}"));
            }
            for (k, v) in w.provenance.iter().filter(|(k, _)| !matches!(k.as_str(), "intent" | "trace")) {
                text.push(format!("provenance\t{k}={}", if is_id(v) { sid(v) } else { v }));
            }
            if w.trace.is_some() {
                text.push(format!("trace\tfil trace {}", sid(&w.id)));
                if !w.excerpt.is_empty() {
                    text.push(String::new());
                    text.extend(w.excerpt.iter().cloned());
                }
            }
            emit(out, cli.json, json!(w), &text.join("\n"))
        }
        Cmd::Blame { path, rev } => {
            let (rev, wc) = look_from(s, rev)?;
            let b = why::blame(s, &rev, &path, wc.as_deref())?;
            let text: Vec<String> = b
                .ranges
                .iter()
                .map(|r| {
                    let lines = if r.start == r.end { r.start.to_string() } else { format!("{}-{}", r.start, r.end) };
                    let id = if r.committed { sid(&r.id) } else { "@" }; // not committed yet
                    format!("{lines}\t{id}\t{}\t{}", r.author, r.title)
                })
                .collect();
            emit(out, cli.json, json!(b), &text.join("\n"))
        }
        Cmd::Trace { rev, full } => {
            let id = s.resolve(&rev)?;
            let cs = s.changeset(&id)?;
            let t = cs.provenance.get("trace").with_context(|| format!("{} has no trace (commit --trace)", sid(&id)))?;
            let (text, cut) = cap_lines(String::from_utf8_lossy(&s.get(t)?).into_owned(), if full { usize::MAX } else { PATCH_LINES });
            if cli.json {
                return emit(out, true, json!({"id": id, "trace": t, "text": text, "lines_cut": cut}), "");
            }
            out.write_all(text.as_bytes())?;
            if cut > 0 {
                writeln!(out, "… trace cut: {cut} more lines (use --full)")?;
            }
            Ok(())
        }
        Cmd::Commit(a) => {
            let (done, wc) = commit_with(s, &a)?;
            emit(out, cli.json, json!({"committed": done, "wc": wc}), &format!("committed {}", sid(&done)))
        }
        Cmd::Resolve { paths } => {
            let remaining = workspace::resolve(s, &paths)?;
            emit(out, cli.json, json!({"remaining": remaining}), &format!("{} conflicts left", remaining.len()))
        }
        Cmd::Oplog { limit } => {
            let ws = s.workspace.as_ref().map(|w| w.name.clone());
            let ops: Vec<(usize, store::Op)> = s.ops()?.into_iter().enumerate().filter(|(_, o)| ws.as_ref().is_none_or(|w| *w == o.workspace)).collect();
            let skip = if limit == 0 { 0 } else { ops.len().saturating_sub(limit) };
            let ops = &ops[skip..];
            if cli.json {
                let v: Vec<Value> = ops.iter().map(|(i, o)| { let mut v = json!(o); v["id"] = (*i).into(); v }).collect();
                return emit(out, true, json!({"ops": v, "more": skip > 0}), "");
            }
            if skip > 0 {
                writeln!(out, "… {skip} earlier (use -n to see more; -n 0 for all)")?;
            }
            for (i, o) in ops {
                writeln!(out, "{i}\t{}\t{}\t{}\t{}", o.workspace, o.op, o.before.as_deref().map_or("-", sid), sid(&o.after))?;
            }
            Ok(())
        }
        Cmd::Undo { op } => {
            let u = json!(workspace::undo(s, op)?);
            let reverted: Vec<&str> = u["refs_reverted"].as_array().unwrap().iter().filter_map(|r| r.as_str()).collect();
            let refs = if reverted.is_empty() { String::new() } else { format!(", {} moved back", reverted.join(", ")) };
            let text = format!("undid op {} ({}): @ is now {}{refs} (fil undo again to redo)", u["undone"], u["op"].as_str().unwrap_or(""), sid(u["wc"].as_str().unwrap_or("")));
            emit(out, cli.json, u, &text)
        }
        Cmd::Init => unreachable!(),
        Cmd::Import { git_dir, ref_name } => {
            let st = import::import(&s, &git_dir, &ref_name)?;
            let text = format!("imported {} commits, {} blobs; {ref_name} -> {}", st.commits, st.blobs, sid(&st.tip));
            emit(out, cli.json, json!(st), &text)
        }
        Cmd::Export { git_dir, rev, branch, push } => {
            let e = export::export(s, &rev, &git_dir, &branch, push.as_deref())?;
            let pushed = e.pushed.as_deref().map_or(String::new(), |r| format!(", pushed to {r}"));
            let text = format!("exported {} commits ({} kept from git); {branch} -> {}{pushed}", e.commits, e.reused, &e.tip[..12]);
            emit(out, cli.json, json!(e), &text)
        }
        Cmd::Log { rev, limit, path } => {
            if rev == "main" && s.get_ref("main")?.is_none() {
                bail!("main has no changesets yet: commit and land from a workspace (fil workspace add <name>)");
            }
            let mut items = vec![];
            let more = if let Some(p) = &path {
                let ids = s.path_history(&s.resolve(&rev)?, p)?;
                let n = if limit == 0 { ids.len() } else { limit.min(ids.len()) };
                for id in &ids[..n] {
                    items.push((id.clone(), s.changeset(id)?));
                }
                ids.len() > n
            } else {
                let mut next = Some(s.resolve(&rev)?);
                while let Some(id) = next.clone() {
                    if limit != 0 && items.len() >= limit {
                        break;
                    }
                    let cs = s.changeset(&id)?;
                    next = cs.parents.first().cloned();
                    items.push((id, cs));
                }
                next.is_some()
            };
            if cli.json {
                // A list needs the title only; `fil show` has the whole message.
                let v: Vec<Value> = items
                    .iter()
                    .map(|(id, cs)| {
                        let mut v = meta(id, cs);
                        v.as_object_mut().unwrap().remove("message");
                        v["title"] = cs.message.lines().next().unwrap_or("").into();
                        v
                    })
                    .collect();
                return emit(out, true, json!({"changesets": v, "more": more}), "");
            }
            for (id, cs) in &items {
                writeln!(out, "{}\t{}\t{}", sid(id), cs.author, cs.message.lines().next().unwrap_or(""))?;
            }
            if more {
                writeln!(out, "… more (use -n to see further; -n 0 for all)")?;
            }
            Ok(())
        }
        Cmd::Show { rev, names, full } => {
            let id = s.resolve(&rev.unwrap_or_else(|| here(s).into()))?;
            let cs = s.changeset(&id)?;
            let old = match cs.parents.first() {
                Some(p) => s.tree(p)?,
                None => Tree::new(),
            };
            let changes: Vec<Change> = cs.changes.iter().map(|(p, n)| (p.as_str(), old.get(p), n.as_ref())).collect();
            let mut v = meta(&id, &cs);
            if !cli.json {
                // Header: one `key<TAB>value` per line, a blank line, the message, a blank line, the changes.
                writeln!(out, "changeset\t{}", sid(&id))?;
                if !cs.parents.is_empty() {
                    writeln!(out, "parents\t{}", cs.parents.iter().map(|p| sid(p)).collect::<Vec<_>>().join(" "))?;
                }
                writeln!(out, "author\t{}\ntime\t{}", cs.author, iso(cs.time))?;
                for (k, val) in &cs.provenance {
                    writeln!(out, "provenance\t{k}={}", if is_id(val) { sid(val) } else { val })?;
                }
                writeln!(out, "\n{}\n", cs.message.trim_end())?;
            }
            changes_out(&s, out, cli.json, &mut v, &changes, names, full)
        }
        Cmd::Diff { from, to, names, full } => {
            let to = s.resolve(&to.unwrap_or_else(|| here(s).into()))?;
            let from = match from {
                Some(f) => Some(s.resolve(&f)?),
                None => s.changeset(&to)?.parents.first().cloned(),
            };
            let (a, b) = (s.tree_of(from.as_deref())?, s.tree(&to)?);
            let mut v = json!({});
            changes_out(&s, out, cli.json, &mut v, &store::diff_trees(&a, &b), names, full)
        }
        Cmd::Cat { rev, path } => {
            let tree = s.tree(&s.resolve(&rev)?)?;
            let e = tree.get(&path).with_context(|| format!("no file {path:?} at {rev}"))?;
            let data = s.get(&e.blob)?;
            if cli.json {
                let text = String::from_utf8(data).map_err(|_| anyhow::anyhow!("{path} is binary: drop --json to get its raw bytes"))?;
                return emit(out, true, json!({"path": path, "kind": e.kind, "text": text}), "");
            }
            Ok(out.write_all(&data)?)
        }
        Cmd::Ls { rev } => {
            let tree = s.tree(&s.resolve(&rev)?)?;
            if cli.json {
                let v: Vec<Value> = tree.iter().map(|(p, e)| json!({"path": p, "kind": e.kind, "blob": e.blob})).collect();
                return emit(out, true, json!(v), "");
            }
            for (p, e) in &tree {
                writeln!(out, "{}\t{p}", e.kind.name())?;
            }
            Ok(())
        }
        Cmd::Repack { all } => {
            let r = pack::repack(s, all)?;
            let mb = |n: u64| format!("{:.1} MB", n as f64 / 1e6);
            let text = match r.objects {
                0 if r.loose == 0 => "nothing to pack".to_string(),
                0 => format!("removed {} loose files already in a pack", r.loose),
                n => format!("packed {n} objects: {} → {}", mb(r.before), mb(r.after)),
            };
            emit(out, cli.json, json!(r), &text)
        }
        Cmd::Refs => {
            let refs = s.refs()?;
            let text: Vec<String> = refs.iter().map(|(n, h)| format!("{n}\t{}", sid(h))).collect();
            emit(out, cli.json, json!(refs), &text.join("\n"))
        }
    }
}

/// The revision a command means when none is given: your working copy, or the main trunk.
fn here(s: &Store) -> &'static str {
    if s.workspace.is_some() { "@" } else { "main" }
}

/// Unix seconds as `2026-11-29T21:08:04Z` (UTC), for text output.
pub(crate) fn iso(t: i64) -> String {
    let (days, secs) = (t.div_euclid(86400), t.rem_euclid(86400));
    // Howard Hinnant's civil_from_days.
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (d, m) = (doy - (153 * mp + 2) / 5 + 1, if mp < 10 { mp + 3 } else { mp - 9 });
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", secs / 3600, secs / 60 % 60, secs % 60)
}

/// A duration in seconds as `45s`, `30m`, `2h5m`, `3d`.
pub(crate) fn span(secs: i64) -> String {
    match secs.max(0) {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m", s / 60),
        s if s < 86400 && s % 3600 < 60 => format!("{}h", s / 3600),
        s if s < 86400 => format!("{}h{}m", s / 3600, s % 3600 / 60),
        s => format!("{}d", s / 86400),
    }
}

fn emit(out: &mut impl Write, as_json: bool, v: Value, text: &str) -> Result<()> {
    if as_json {
        writeln!(out, "{}", compact(v))?;
    } else if !text.is_empty() {
        writeln!(out, "{text}")?;
    }
    Ok(())
}

pub(crate) fn meta(id: &str, cs: &Changeset) -> Value {
    json!({"id": id, "parents": cs.parents, "author": cs.author, "time": cs.time,
           "message": cs.message, "provenance": cs.provenance})
}

/// Prints changes as `S\tpath` lines or a unified patch (cut after `PATCH_LINES` lines
/// unless `full`); in JSON adds `changes` (and `patch`, `patch_lines_cut`) to `v`.
fn changes_out(s: &Store, out: &mut impl Write, as_json: bool, v: &mut Value, changes: &[Change], names: bool, full: bool) -> Result<()> {
    let patch = |cap: bool| -> Result<(String, usize)> {
        let p = changes.iter().map(|c| file_patch(s, c)).collect::<Result<String>>()?;
        Ok(if cap { cap_lines(p, PATCH_LINES) } else { (p, 0) })
    };
    if as_json {
        v["changes"] = changes
            .iter()
            .map(|(p, o, n)| json!({"path": p, "status": store::status(*o, *n).to_string(), "old": o, "new": n}))
            .collect();
        if !names {
            let (p, cut) = patch(!full)?;
            v["patch"] = p.into();
            v["patch_lines_cut"] = cut.into();
        }
        let mut v = v.take();
        if v["patch_lines_cut"] == 0 {
            v.as_object_mut().unwrap().remove("patch_lines_cut");
        }
        return emit(out, true, v, "");
    }
    if names {
        for c in changes {
            writeln!(out, "{}\t{}", store::status(c.1, c.2), c.0)?;
        }
        return Ok(());
    }
    let (p, cut) = patch(!full)?;
    out.write_all(p.as_bytes())?;
    if cut > 0 {
        writeln!(out, "… patch cut: {cut} more lines (use --full, or --names then `fil cat`)")?;
    }
    Ok(())
}

pub(crate) fn file_patch(s: &Store, &(path, old, new): &Change) -> Result<String> {
    let read = |e: Option<&Entry>| -> Result<Vec<u8>> { Ok(e.map(|e| s.get(&e.blob)).transpose()?.unwrap_or_default()) };
    let (a, b) = (read(old)?, read(new)?);
    let an = old.map_or("/dev/null".to_string(), |_| format!("a/{path}"));
    let bn = new.map_or("/dev/null".to_string(), |_| format!("b/{path}"));
    let mut p = format!("diff {path}\n");
    if let (Some(o), Some(n)) = (old, new)
        && o.kind != n.kind
    {
        p += &format!("kind {} -> {}\n", o.kind.name(), n.kind.name());
    }
    if a == b {
        return Ok(p);
    }
    match (std::str::from_utf8(&a), std::str::from_utf8(&b)) {
        (Ok(x), Ok(y)) if !x.contains('\0') && !y.contains('\0') => {
            p += &similar::TextDiff::from_lines(x, y).unified_diff().context_radius(3).header(&an, &bn).to_string()
        }
        _ => p += &format!("Binary files {an} and {bn} differ\n"),
    }
    Ok(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_shortens_ids_and_drops_empty_fields() {
        let id = "ab".repeat(32);
        let v = compact(json!({"id": id, "parents": [id], "conflicts": [], "message": "", "previous": null,
                               "retries": 0, "path": id, "provenance": {}, "nested": {"x": [], "y": 1}}));
        assert_eq!(v, json!({"id": &id[..12], "parents": [&id[..12]], "retries": 0, "path": id, "nested": {"y": 1}}));
    }

    #[test]
    fn times_and_durations_read_like_a_human_wrote_them() {
        assert_eq!(iso(0), "1970-01-01T00:00:00Z");
        assert_eq!(iso(1795863111), "2026-11-28T10:51:51Z");
        assert_eq!(iso(951782400), "2000-02-29T00:00:00Z");
        assert_eq!([span(-3), span(45), span(1799), span(7200), span(7500), span(200000)], ["0s", "45s", "29m", "2h", "2h5m", "2d"]);
    }

    #[test]
    fn caps_long_text() {
        assert_eq!(cap_lines("a\nb\nc\n".into(), 2), ("a\nb\n".into(), 1));
        assert_eq!(cap_lines("a\nb\n".into(), 2), ("a\nb\n".into(), 0));
    }
}
