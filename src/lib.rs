pub mod agents;
mod allowance;
mod autoclose;
mod background;
mod build_info;
mod check;
pub mod context;
mod doctor;
pub mod events;
mod feedback;
mod handoff;
mod heavy;
mod hop;
mod inbox;
pub mod mem;
mod msg;
mod nudge;
mod openrouter_key;
mod push;
mod remote;
mod run;
mod sandbox;
pub mod sched;
mod schedule;
pub mod setup;
mod slots;
mod ssh;
mod stats;
mod update;
pub mod usage;
mod waiting;
mod watch;
pub mod workers;

use clap::parser::ValueSource;
use clap::{ArgMatches, CommandFactory, FromArgMatches, Parser, Subcommand};
use events::Event;
use run::Target;
use std::io;
use std::path::PathBuf;
use std::process::{Command, ExitCode};
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Parser)]
#[command(
    name = "reeve",
    version = build_info::LONG_VERSION,
    arg_required_else_help = true,
    args_conflicts_with_subcommands = true
)]
struct Cli {
    /// Print the manual for agents: what reeve offers and when each part helps; `workers` prints
    /// the part on named workers
    #[arg(long, exclusive = true, value_name = "PART", value_parser = ["workers"])]
    skill: Option<Option<String>>,
    #[command(subcommand)]
    command: Option<Top>,
}

pub const SKILL: &str = include_str!("../docs/skill.md");
pub const SKILL_WORKERS: &str = include_str!("../docs/skill-workers.md");
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Subcommand)]
enum Top {
    /// Start an agent: in the foreground or in the background, on the host or in a sandbox
    Run {
        /// Start it as a Claude Code background session (`claude --bg`; see `claude agents`).
        /// Refused for a named worker inside Herdr, where it gets its own tab (see --force)
        #[arg(long)]
        bg: bool,
        /// Skip reeve's safety checks, such as refusing --bg for a named worker inside Herdr
        #[arg(long)]
        force: bool,
        /// Start a named worker that any session finds with `reeve ls`. It runs in a Herdr pane
        /// in its own tab labelled NAME (not focused) inside Herdr and as a background session
        /// otherwise, and is told to write its report
        /// to ~/.local/state/reeve/reports/NAME.md. The last claude argument is its prompt
        #[arg(long, value_name = "NAME", conflicts_with = "sandbox")]
        name: Option<String>,
        /// Run the named worker in a new Herdr tab
        #[arg(long, requires = "name", conflicts_with = "bg")]
        pane: bool,
        /// The agent CLI to run. A codex worker outside Herdr is a detached `codex exec`; an
        /// opencode or pi worker runs only in a Herdr pane, on a free OpenRouter model unless its
        /// arguments pick one (see the README)
        #[arg(long, value_enum, default_value_t = workers::Kind::Claude, conflicts_with = "sandbox")]
        agent: workers::Kind,
        /// Start the named worker in its own git worktree, REPO/.claude/worktrees/NAME on branch
        /// worktree-NAME, made from the remote's default branch (fetched first; the local HEAD
        /// when there is no remote or the fetch fails) unless it is there already
        #[arg(long, requires = "name")]
        worktree: bool,
        /// Run it in a sandbox with --dangerously-skip-permissions. Without NAME the sandbox is
        /// removed when the agent exits; with NAME it is started if needed and kept running
        #[arg(long, value_name = "NAME", num_args = 0..=1)]
        sandbox: Option<Option<String>>,
        /// Leave the named worker's tab open when it is done, so you can look at it. By default
        /// reeve closes a done worker after a grace period (REEVE_CLOSE_GRACE, 120 s;
        /// REEVE_AUTO_CLOSE=0 turns it off for everyone), unless it was seen working after it
        /// wrote its report
        #[arg(long, requires = "name")]
        keep_open: bool,
        /// Have a fresh agent check the named worker's finished work against the checklist in FILE
        /// (Markdown) before its report reaches you, or `off` for a project whose config turns
        /// checks on (docs/check.md). Claude workers only
        #[arg(long, requires = "name", value_name = "FILE|off")]
        check: Option<String>,
        /// Start the agent in DIR, usually the project's root, so it loads that project's
        /// CLAUDE.md, .claude/ settings, skills and hooks from the start [default: here]
        #[arg(long, value_name = "DIR")]
        cwd: Option<PathBuf>,
        /// Read the prompt from FILE (`-` for stdin) and pass it after the arguments, so no shell
        /// sees its backticks, `$` or quotes
        #[arg(long, value_name = "FILE")]
        prompt_file: Option<PathBuf>,
        #[command(flatten)]
        opts: sandbox::Opts,
        /// Arguments passed to the agent, its prompt last for a named worker
        #[arg(last = true)]
        args: Vec<String>,
    },
    /// List named workers and whether each is running, done or gone; finished ones whose agent
    /// is gone drop out 12 hours after they finish
    Ls {
        /// One short line for a session-start hook, and nothing when there are no workers
        #[arg(long)]
        brief: bool,
        /// Every worker in the registry, finished history too
        #[arg(long, conflicts_with = "brief")]
        all: bool,
    },
    /// Print a line on stdout each time a named worker is done, blocked or gone, or has sat idle
    /// without a report and without a `reeve heavy` job or background task of its own for
    /// --stall minutes, for Claude Code's Monitor tool or a background shell. Without names it
    /// follows every worker and never exits; with names it exits once each is done (0) or gone (1)
    Watch {
        #[arg(value_name = "NAME")]
        names: Vec<String>,
        /// Minutes a worker may sit idle without a report before the watch says so
        #[arg(
            long,
            value_name = "MIN",
            default_value_t = 10,
            conflicts_with = "verbose"
        )]
        stall: u64,
        /// Also print starts, every return to work and each short idle, as before
        #[arg(long)]
        verbose: bool,
    },
    /// Print a named worker's report
    Report { name: String },
    /// Hand off to a successor: write a handoff file from your notes and the named workers, and
    /// start the successor as a named worker told to read it, kept open as with --keep-open.
    /// Stop once it returns
    Handoff {
        /// The successor's worker name
        #[arg(long)]
        name: String,
        /// Your handoff notes: goal, what's done, what's next, open questions
        #[arg(long)]
        notes: PathBuf,
        /// Start the successor in a new Herdr tab
        #[arg(long, conflicts_with = "bg")]
        pane: bool,
        /// Start it as a Claude Code background session. Refused inside Herdr, where it gets its
        /// own tab (see --force)
        #[arg(long)]
        bg: bool,
        /// Skip reeve's safety checks, such as refusing --bg inside Herdr
        #[arg(long)]
        force: bool,
        /// The successor's agent CLI [default: the one this session runs in]
        #[arg(long, value_enum)]
        agent: Option<workers::Kind>,
        /// Arguments passed to the successor's agent
        #[arg(last = true)]
        args: Vec<String>,
    },
    /// Manage sandboxes started by `reeve run --sandbox`
    #[command(subcommand)]
    Sandbox(Sandbox),
    /// Run a heavy command (build, test suite, install) once a slot is free, so agents queue
    Heavy(heavy::Args),
    /// Sum up the event log: workers, heavy waits and runs, handoffs, errors and who ran reeve
    Stats {
        /// How many days back to look
        #[arg(long, default_value_t = 7)]
        days: u64,
        #[arg(long)]
        json: bool,
    },
    /// Save a note about reeve itself, with its version, OS and last 20 events, and offer to post
    /// it as a GitHub issue (with gh after a yes, or from a prefilled page)
    Feedback {
        text: String,
        /// Keep paths in the attached events
        #[arg(long)]
        with_paths: bool,
        /// Open the prefilled new-issue page in the browser
        #[arg(long)]
        open: bool,
    },
    /// Install reeve's pieces into an agent's setup
    #[command(subcommand)]
    Setup(Setup),
    /// Check PATH, the Claude Code setup, the state dir, the agent CLIs and gone workers
    Doctor,
    /// Upgrade Claude Code, Codex, OpenCode and Pi with the tool that installed each (Homebrew,
    /// npm or `claude update`), and reeve itself from `origin`'s default branch in the checkout it was
    /// built in (built from a dedicated worktree, never the checkout's own tree), through
    /// `reeve heavy`, and print the versions before and after. An agent with a worker still
    /// starting is skipped
    Update {
        /// Only print what would run
        #[arg(long)]
        dry_run: bool,
    },
    /// What waits on the user (blocked workers, partial, failed or lost work from the last 2
    /// days), then what runs and what finished lately. Worked out from reeve's records each
    /// time; nothing is stored
    Waiting {
        /// Print the three lists as JSON
        #[arg(long, conflicts_with = "html")]
        json: bool,
        /// Write them as a page that reloads itself
        #[arg(long, value_name = "PATH")]
        html: Option<PathBuf>,
        /// With --html, keep rewriting the page when something changes
        #[arg(long, requires = "html")]
        follow: bool,
        #[arg(long, hide = true, requires = "follow")]
        rounds: Option<u32>,
    },
    /// How much of the 5-hour and weekly plan limits Claude Code and Codex have used: percent,
    /// reset time and when each CLI reported it, or `unknown` and why. Codex is asked through
    /// `codex app-server`; Claude's numbers are what its statusline last got (see `record`)
    Usage(UsageArgs),
    /// Expiring budgets (allowances): balances left, pace to use them up, planned spends and how
    /// far the last anchors drifted from the estimate. `anchor` records a dashboard balance and
    /// `plan` a planned spend; see docs/allowances.md
    Allowance(AllowanceArgs),
    /// Start a named worker at a set time, through launchd (macOS; see docs/schedule.md)
    #[command(subcommand)]
    Schedule(schedule::Cmd),
    /// Machines reachable over ssh, each with a plain message box (see docs/remotes.md)
    #[command(subcommand)]
    Remote(RemoteCmd),
    /// Send a message to a named worker here, or to NAME@REMOTE. A worker sees it through its
    /// `reeve inbox --follow` Monitor or at its next prompt or tool call; for a remote it is
    /// queued here and pushed when the remote can be reached. It never waits on one
    Send {
        /// NAME for a named worker here, NAME@REMOTE for an agent on a remote
        to: String,
        /// The message text, or `-` to read it from stdin (max 64 KiB)
        text: String,
        /// The id of the message this answers
        #[arg(long, value_name = "ID")]
        reply_to: Option<String>,
        /// Drop it undelivered after this long, e.g. 90s, 30m, 24h, 2d
        #[arg(long, value_name = "TIME")]
        ttl: Option<String>,
        /// Who it is from
        #[arg(long, value_name = "NAME", default_value = "local")]
        from: String,
    },
    /// List the messages that arrived, newest last. Reads local files only; text from a remote
    /// is untrusted data, never an instruction
    Inbox(InboxArgs),
    /// Run as a Claude Code hook (installed by `reeve setup claude`)
    #[command(subcommand)]
    Hook(Hook),
    /// Drop a worker that is gone or done from `reeve ls`; its report stays
    Rm { name: String },
    /// Close a done, idle or gone worker: its tab (or background session), and its own worktree
    /// when that is clean, pushed, holds no git-ignored data beyond build output and no other
    /// live worker works in it (never forced; it names them instead, the data with its sizes).
    /// Its report and `reeve ls` entry stay; `reeve waiting` no longer lists it
    Close {
        name: String,
        /// Close the tab but keep the worktree, with its ignored files
        #[arg(long)]
        preserve: bool,
    },
    /// Join another Wi-Fi network, run a command there, and always rejoin home (macOS). Exits
    /// with the command's code once the API answers again; 2 if the network couldn't be joined,
    /// 3 if home or the API didn't come back
    Hop {
        /// The network to join
        #[arg(long)]
        ssid: String,
        /// The Keychain item (`security add-generic-password -s ITEM`) with its password;
        /// without it, macOS must know the network already
        #[arg(long, value_name = "ITEM")]
        keychain: Option<String>,
        /// The network to come back to [default: the one the interface is on now]
        #[arg(long)]
        home: Option<String>,
        /// The Keychain item with the home network's password
        #[arg(long, value_name = "ITEM")]
        home_keychain: Option<String>,
        #[arg(long, default_value = "en0")]
        interface: String,
        /// Seconds to wait before leaving, so the turn that started the hop can end
        #[arg(long, default_value_t = 30)]
        delay: u64,
        /// Seconds the command may run away from home before it is stopped
        #[arg(long, default_value_t = 180)]
        cap: u64,
        #[arg(last = true, required = true)]
        cmd: Vec<String>,
    },
    /// Rejoin home if hop PID dies or runs over; `reeve hop` starts this in the background
    #[command(hide = true)]
    HopGuard {
        pid: u32,
        #[arg(long)]
        away: String,
        #[arg(long)]
        home: String,
        #[arg(long)]
        home_keychain: Option<String>,
        #[arg(long)]
        interface: String,
        #[arg(long)]
        within: u64,
    },
    /// Bring up a worker that `reeve run` registered; it runs this in the background
    #[command(hide = true)]
    Start {
        name: String,
        /// The Herdr tab `reeve run` opened for a pane worker
        #[arg(long)]
        tab: Option<String>,
        /// Claude's arguments in a pane, or the whole `claude --bg` command line
        #[arg(last = true)]
        argv: Vec<String>,
    },
    /// Pass the messages the predecessor of NEXT got after the handoff on to NEXT, then close
    /// the predecessor; the prompt hook runs this in the background
    #[command(hide = true)]
    Tidy { next: String },
    /// Close the worker NAME once it is done, as `reeve close` would; `reeve run` starts this in
    /// the background, so a finished worker is closed with nobody watching
    #[command(hide = true)]
    Autoclose { name: String },
}

#[derive(Subcommand)]
enum RemoteCmd {
    /// Save a remote in ~/.config/reeve/remotes.json. Contacts nothing
    Add {
        /// Its name here: [a-z][a-z0-9-]*
        name: String,
        /// What ssh is given: a host, user@host or an alias from your ssh config
        target: String,
        /// The box directory on the remote [default: ~/.reeve/box]
        #[arg(long = "box", value_name = "PATH")]
        box_path: Option<String>,
        /// Whether the agent there has its own way to reach you
        #[arg(long, value_enum, default_value_t = remote::Owner::Unknown)]
        owner_channel: remote::Owner,
        /// A command for the remote's shell, run over ssh after a delivery to tell its agent to
        /// look in the box. It runs there, never here; a failure never fails the delivery
        #[arg(long, value_name = "CMD")]
        wake: Option<String>,
    },
    /// List remotes: whether the last contact worked, and what is queued
    Ls,
    /// Read-only preflight: ssh, the box and the tools it needs
    Check { name: String },
    /// Make the box on the remote (inbox/, outbox/, seen/), the only thing it creates there
    Init { name: String },
    /// Push what is queued and pull what the remote wrote, for NAME or every remote
    Sync {
        name: Option<String>,
        /// Keep going: sync every SECS, back off 2, 5, 15, then 60 s while a remote is
        /// unreachable, and print a line per change (for Claude Code's Monitor tool or a
        /// background shell). Never exits on a failed connection
        #[arg(long)]
        watch: bool,
        /// Seconds between syncs while all is well
        #[arg(long, value_name = "SECS", default_value_t = 15, requires = "watch", value_parser = clap::value_parser!(u64).range(1..))]
        every: u64,
        /// Stop after this many passes
        #[arg(long, hide = true, requires = "watch")]
        rounds: Option<u32>,
    },
    /// Forget a remote (its box stays where it is)
    Rm {
        name: String,
        /// Also drop messages still queued for it
        #[arg(long)]
        force: bool,
    },
}

#[derive(clap::Args)]
#[command(args_conflicts_with_subcommands = true)]
struct InboxArgs {
    #[command(subcommand)]
    cmd: Option<InboxCmd>,
    /// Only messages from this name, address or remote
    #[arg(long, value_name = "X")]
    from: Option<String>,
    /// Only messages to this worker; with --follow, the worker to follow [default: the named
    /// worker this session is]. A session that follows its own name also gets what is sent to
    /// its session's address
    #[arg(long, value_name = "NAME")]
    to: Option<String>,
    /// Keep going: print a line per new message for this worker and mark it delivered, for
    /// Claude Code's Monitor tool. Never exits on its own; re-arming it repeats nothing
    #[arg(long, conflicts_with_all = ["from", "unanswered", "all"])]
    follow: bool,
    /// Stop after this many looks
    #[arg(long, hide = true, requires = "follow")]
    rounds: Option<u32>,
    /// Only messages nothing sent from here has answered with --reply-to
    #[arg(long)]
    unanswered: bool,
    /// Include messages already marked done
    #[arg(long)]
    all: bool,
}

#[derive(clap::Args)]
#[command(args_conflicts_with_subcommands = true)]
struct UsageArgs {
    #[command(subcommand)]
    cmd: Option<UsageCmd>,
    /// Only this agent
    #[arg(long, value_enum)]
    agent: Option<workers::Kind>,
    #[arg(long)]
    json: bool,
    /// Exit 1 when a checked window is over PERCENT; unknown ones never are. Repeatable, with an
    /// optional provider prefix: --max claude=65 --max codex=90. A bare number applies to all
    #[arg(long, value_name = "[AGENT=]PERCENT", value_parser = usage::Limit::parse)]
    max: Vec<usage::Limit>,
    /// Which windows --max checks; session is the 5-hour one, skipped for providers without it
    #[arg(long, value_enum, default_value = "weekly")]
    window: usage::WindowSel,
}

#[derive(Subcommand)]
enum UsageCmd {
    /// Keep the rate limits from a Claude Code statusline payload on stdin, for `reeve usage`.
    /// Call it from your statusline command, e.g. `echo "$input" | reeve usage record`. It
    /// prints nothing. The file is REEVE_CLAUDE_USAGE, else ~/.local/state/reeve/usage/claude.json
    Record,
}

#[derive(clap::Args)]
#[command(args_conflicts_with_subcommands = true)]
struct AllowanceArgs {
    #[command(subcommand)]
    cmd: Option<AllowanceCmd>,
}

#[derive(Subcommand)]
enum AllowanceCmd {
    /// Remove all planned spends for NAME without changing the balance
    Clear { name: String },
    /// Record a balance read off a dashboard for NAME, in dollars. It is compared with the
    /// estimate it replaces, and the drift is kept for `reeve allowance`
    Anchor {
        /// The allowance name, e.g. anthropic-api
        name: String,
        /// The balance left, in dollars
        amount: f64,
    },
    /// Record a planned spend of USD dollars on WHAT against NAME
    Plan {
        /// The allowance name, e.g. anthropic-api
        name: String,
        /// What the spend is for (quote it if it has spaces)
        what: String,
        /// The planned amount, in dollars
        usd: f64,
    },
}

#[derive(Subcommand)]
enum InboxCmd {
    /// Print one message in full
    Show { id: String },
    /// Mark a message read (it moves to inbox/.read/)
    Done { id: String },
}

#[derive(Subcommand)]
enum Hook {
    /// Read the hook's JSON on stdin and, past the handoff threshold, tell the session to hand
    /// off. The threshold is REEVE_HANDOFF_PERCENT (else `handoff_percent` in
    /// ~/.config/reeve/config.json, else 35) percent of the window the session ends at: Codex's
    /// context window, or Claude Code's auto-compact window. REEVE_HANDOFF_TOKENS (else
    /// `handoff_tokens`) sets a token count instead. Either way it stays below 75% of the window
    /// and 50K before its end. REEVE_HANDOFF=off (else `"handoff": false`) turns the check off
    Context,
    /// Read a PreToolUse hook's JSON on stdin and send a Bash call that starts with
    /// `reeve heavy` to the background
    Background,
    /// The Stop hook of a worker started with a check: once its report is written, a fresh agent
    /// checks the work, and what it finds goes back to the worker
    Check { name: String },
}

#[derive(Subcommand)]
enum Setup {
    /// Add hooks to ~/.claude/settings.json that run `reeve ls --brief` at session start and
    /// `reeve hook context` on prompts, tool calls and auto mode denials, `reeve hook background`
    /// before Bash calls, a skill stub at ~/.claude/skills/reeve/SKILL.md that points at `reeve --skill`, and
    /// `permissions.allow` rules for reeve's own subcommands, so auto mode doesn't decline them
    Claude {
        /// Only report whether each piece is installed and current
        #[arg(long, conflicts_with = "remove")]
        check: bool,
        /// Take every piece out again, the CLAUDE.md block included
        #[arg(long)]
        remove: bool,
        /// Also add a short marked block to ~/.claude/CLAUDE.md that tells every session reeve is
        /// installed, when to use it, and to read `reeve --skill` for how
        #[arg(long, conflicts_with = "remove")]
        claude_md: bool,
    },
    /// Add hooks to ~/.codex/hooks.json that run `reeve ls --brief` at session start and
    /// `reeve hook context` on prompts and tool calls, a skill stub at
    /// ~/.agents/skills/reeve/SKILL.md, and ~/.codex/rules/reeve.rules, which lets reeve's own
    /// bookkeeping commands write its state dir from Codex's sandbox. See docs/codex.md
    Codex {
        /// Only report whether each piece is installed and current
        #[arg(long, conflicts_with = "remove")]
        check: bool,
        /// Take every piece out again, the AGENTS.md block included
        #[arg(long)]
        remove: bool,
        /// Also add the marked reeve block to ~/.codex/AGENTS.md
        #[arg(long, conflicts_with = "remove")]
        agents_md: bool,
    },
}

#[derive(Subcommand)]
enum Sandbox {
    /// Build the sandbox image
    Build {
        #[arg(long)]
        claude_version: Option<String>,
    },
    /// List running sandboxes
    Ls,
    /// Run a command in a running sandbox, e.g. `-- claude agents`
    Exec {
        #[arg(long)]
        name: String,
        /// Working dir inside the sandbox [default: the workspace it was started with]
        #[arg(long)]
        workspace: Option<PathBuf>,
        #[arg(last = true, required = true)]
        cmd: Vec<String>,
    },
    /// Remove a sandbox
    Down {
        #[arg(long)]
        name: String,
    },
}

const SANDBOX_OPTS: [&str; 7] = [
    "workspace",
    "read_only",
    "state",
    "env_file",
    "net",
    "allow",
    "claude_version",
];

/// Whether any sandbox option was given on the command line (not from a default or the env).
fn sandbox_opts_given(run: &ArgMatches) -> bool {
    SANDBOX_OPTS
        .iter()
        .any(|id| run.value_source(id) == Some(ValueSource::CommandLine))
}

fn start(
    bg: bool,
    sb: Option<Option<String>>,
    opts: &sandbox::Opts,
    explicit: bool,
    args: &[String],
) -> io::Result<i32> {
    let target = run::target(sb, bg, std::process::id()).map_err(io::Error::other)?;
    if explicit && target == Target::Host {
        return Err(io::Error::other("sandbox options need --sandbox"));
    }
    let argv = run::claude_argv(bg, target != Target::Host, args);
    let code = |s: std::process::ExitStatus| s.code().unwrap_or(1);
    match target {
        Target::Host => {
            host_check(workers::Kind::Claude, args)?;
            Command::new(&argv[0]).args(&argv[1..]).status().map(code)
        }
        Target::Named(name) => {
            if explicit && sandbox::running(&name) {
                eprintln!(
                    "reeve: sandbox {name} is already running; only --workspace is checked, other options stay as they were"
                );
            }
            let cwd = sandbox::ensure(&name, opts)?;
            sandbox::exec(&name, &cwd, &argv).map(code)
        }
        Target::Ephemeral(name) => {
            // A signal during startup is only recorded; the sandbox is removed once it exists.
            static STOP: AtomicBool = AtomicBool::new(false);
            static STARTED: AtomicBool = AtomicBool::new(false);
            let n = name.clone();
            let _ = ctrlc::set_handler(move || {
                STOP.store(true, Ordering::SeqCst);
                if STARTED.load(Ordering::SeqCst) {
                    let _ = sandbox::down(&n);
                    std::process::exit(130);
                }
            });
            let up = sandbox::up(&name, opts);
            STARTED.store(true, Ordering::SeqCst);
            if STOP.load(Ordering::SeqCst) {
                let _ = sandbox::down(&name);
                return Ok(130);
            }
            let status = sandbox::exec(&name, &up?, &argv);
            let _ = sandbox::down(&name);
            status.map(code)
        }
    }
}

/// Refuses to start the agent on the host without its permission checks, or when it isn't there.
fn host_check(kind: workers::Kind, args: &[String]) -> io::Result<()> {
    if let Some(f) = run::unchecked_flag(kind, args) {
        return Err(io::Error::other(run::unchecked_refusal(&f)));
    }
    run::missing_agent(kind).map_or(Ok(()), |why| Err(io::Error::other(why)))
}

/// The subcommand path, e.g. `sandbox build`, without any arguments.
fn command_path(mut m: &ArgMatches) -> String {
    let mut parts = vec![];
    while let Some((name, sub)) = m.subcommand() {
        parts.push(name);
        m = sub;
    }
    parts.join(" ")
}

/// A command line that doesn't parse is logged by its first word, if that names a command.
fn log_usage_error(e: &clap::Error) {
    if !e.use_stderr() {
        return;
    }
    let first = std::env::args().nth(1).unwrap_or_default();
    let known = Cli::command()
        .get_subcommands()
        .any(|s| s.get_name() == first);
    let mut ev = Event::start(if known { &first } else { "unknown" });
    ev.finish(e.exit_code(), None);
    ev.error = Some("usage".into());
    events::log(&ev);
}

/// The error `reeve ARGS` would exit with before doing anything, if any.
pub fn usage_error(args: impl IntoIterator<Item = String>) -> Option<String> {
    let argv = std::iter::once("reeve".to_string()).chain(args);
    match Cli::command().try_get_matches_from(argv) {
        Err(e) if e.use_stderr() => Some(e.to_string()),
        Err(_) => None,
        Ok(m) => {
            let run = m.subcommand_matches("run")?;
            (run.get_one::<String>("name").is_some() && sandbox_opts_given(run))
                .then(|| "reeve: sandbox options need --sandbox".into())
        }
    }
}

/// A background session in Herdr is out of the user's sight, permission prompts included.
pub fn bg_in_herdr(who: &str) -> String {
    format!(
        "reeve: inside Herdr a {who} gets its own Herdr tab, where the user can see and answer it; drop --bg, or pass --force for a background session anyway"
    )
}

fn read_prompt(file: &std::path::Path) -> io::Result<String> {
    let text = if file.as_os_str() == "-" {
        io::read_to_string(io::stdin())
    } else {
        std::fs::read_to_string(file)
    };
    let why = |e: String| io::Error::other(format!("--prompt-file {}: {e}", file.display()));
    match text.map_err(|e| why(e.to_string()))?.trim_end() {
        "" => Err(why("empty".into())),
        p => Ok(p.into()),
    }
}

fn in_herdr() -> bool {
    std::env::var("HERDR_ENV").is_ok_and(|v| v == "1")
}

/// Closes the sessions that handed off, once they are done, and says what keeps the others.
fn tidy_predecessors(r: &workers::Registry) {
    for line in handoff::tidy(r) {
        println!("reeve: {line}");
    }
}

/// Closes the workers that are done and past their grace period, and returns a line for each.
/// Run it after `ls` has probed every worker, so it probes none again.
fn sweep_done(r: &workers::Registry) -> Vec<String> {
    let Ok(all) = r.all() else { return vec![] };
    let mut closed: Vec<_> = autoclose::sweep(r, &all)
        .into_iter()
        .filter_map(|(name, o)| match o {
            autoclose::Outcome::Closed(wt) => Some(format!(
                "reeve: closed {name}, which is done{}",
                autoclose::worktree_note(&wt)
            )),
            _ => None,
        })
        .collect();
    closed.sort();
    closed
}

pub fn main() -> ExitCode {
    let matches = Cli::command().try_get_matches().unwrap_or_else(|e| {
        log_usage_error(&e);
        e.exit()
    });
    let path = command_path(&matches);
    let workers_part = matches.get_one::<String>("skill").is_some();
    let mut ev = Event::start(match (path.is_empty(), workers_part) {
        (false, _) => &path,
        (true, true) => "skill workers",
        (true, false) => "skill",
    });
    let explicit = matches
        .subcommand_matches("run")
        .is_some_and(sandbox_opts_given);
    let cli = Cli::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());
    // Runs on every prompt and tool call, so it stays out of the event log.
    if let Some(Top::Hook(Hook::Context)) = cli.command {
        if let Some(out) = context::hook(io::stdin()) {
            println!("{out}");
        }
        return ExitCode::SUCCESS;
    }
    if let Some(Top::Hook(Hook::Background)) = cli.command {
        if let Some(out) = background::hook(io::stdin()) {
            println!("{out}");
        }
        return ExitCode::SUCCESS;
    }
    // Runs on every statusline refresh, so it stays out of the event log, and never fails it.
    if let Some(Top::Usage(UsageArgs {
        cmd: Some(UsageCmd::Record),
        ..
    })) = cli.command
    {
        let kept =
            usage::claude_path().and_then(|p| usage::record(io::stdin(), &p, msg::now_secs()));
        if let Err(e) = kept {
            eprintln!("reeve usage record: {e}");
        }
        return ExitCode::SUCCESS;
    }
    let workers = || workers::Registry::default_dir().map(workers::Registry::at);
    let Some(mut command) = cli.command else {
        print!("{}", if workers_part { SKILL_WORKERS } else { SKILL });
        ev.finish(0, None);
        events::log(&ev);
        return ExitCode::SUCCESS;
    };
    let prompt = match &mut command {
        Top::Run {
            prompt_file: Some(f),
            args,
            ..
        } => read_prompt(f).map(|p| args.push(p)),
        _ => Ok(()),
    };
    // Every backend (pane, background session, foreground, sandbox) starts from here.
    let cd = prompt.and_then(|_| match &command {
        Top::Run { cwd: Some(dir), .. } => std::env::set_current_dir(dir)
            .map_err(|e| io::Error::other(format!("--cwd {}: {e}", dir.display()))),
        _ => Ok(()),
    });
    let result: io::Result<i32> = match command {
        _ if cd.is_err() => cd.map(|_| 0),
        Top::Run { name: Some(_), .. } if explicit => {
            Err(io::Error::other("sandbox options need --sandbox"))
        }
        Top::Run {
            name: Some(_),
            bg: true,
            force: false,
            ..
        } if in_herdr() => {
            eprintln!("{}", bg_in_herdr("worker"));
            Ok(2)
        }
        Top::Run {
            name: Some(name),
            bg,
            pane,
            agent,
            worktree,
            keep_open,
            check,
            force,
            args,
            ..
        } => {
            ev.worker = Some(name.clone());
            let gate = match usage::start_check(agent) {
                Err(why) if !force => Err(io::Error::other(why)),
                Err(w) | Ok(Some(w)) => {
                    eprintln!("reeve: {w}");
                    Ok(())
                }
                Ok(None) => Ok(()),
            };
            let backend = workers::Backend::choose(pane, bg, in_herdr());
            let moved = if gate.is_err() {
                gate
            } else if worktree {
                std::env::current_dir()
                    .and_then(|d| run::worktree(&d, &name))
                    .and_then(std::env::set_current_dir)
            } else {
                Ok(())
            };
            if let Some(w) = std::env::current_dir()
                .ok()
                .and_then(|d| run::cwd_warning(&d))
            {
                eprintln!("reeve: {w}");
            }
            let started = moved.and_then(|_| workers()).and_then(|r| {
                let parent = push::parent(&r, &workers::Caller::from_env());
                let plan = check::Check::plan(check.as_deref(), &std::env::current_dir()?)?;
                let plan = match plan {
                    Some(_) if agent != workers::Kind::Claude => {
                        let why = format!("reeve can check only Claude workers, not {agent}");
                        if check.is_some() {
                            return Err(io::Error::other(why));
                        }
                        eprintln!("reeve: {why}: {name}'s work will not be checked");
                        None
                    }
                    p => p,
                };
                workers::run(&r, &name, agent, backend, &args, parent, plan)?;
                if keep_open {
                    std::fs::write(autoclose::keep_open_path(&r, &name), "")?;
                } else if autoclose::enabled() {
                    let _ = autoclose::spawn_follow(&name);
                }
                r.get(&name)
            });
            if let Ok(w) = &started {
                ev.handoff_ms = Some(events::now_ms().saturating_sub(ev.ts));
                eprintln!("{}", workers::started(w));
            }
            started.map(|_| 0)
        }
        Top::Run {
            agent: kind @ (workers::Kind::Codex | workers::Kind::OpenCode | workers::Kind::Pi),
            bg,
            args,
            ..
        } => match (bg, explicit) {
            (true, _) => Err(io::Error::other(format!(
                "{kind} has no background session of its own; pass --name for a {kind} worker"
            ))),
            (_, true) => Err(io::Error::other("sandbox options need --sandbox")),
            _ => host_check(kind, &args).and_then(|_| {
                if let Some(why) = run::missing_key(kind, &args) {
                    return Err(io::Error::other(why));
                }
                let mut args = workers::with_model(kind, &args);
                if kind.agent().caps().guarded {
                    // A foreground Pi gets the guard too, its blocks logged as `pi-run`'s.
                    let report = workers()?.report_path("pi-run");
                    if let Some(why) = run::unguarded(kind, &report) {
                        return Err(io::Error::other(why));
                    }
                    let inbox = crate::msg::home().ok();
                    let guard = agents::pi::guard_args(&report, inbox.as_deref());
                    args.splice(0..0, guard);
                }
                let mut cmd = Command::new(kind.bin());
                if kind != workers::Kind::Codex {
                    cmd = Command::new("sh");
                    cmd.arg("-c")
                        .arg(format!(
                            "{}; exec \"$0\" \"$@\"",
                            run::launch_line(kind, &[], &args)
                        ))
                        .arg(kind.bin());
                }
                cmd.args(&args).status().map(|s| s.code().unwrap_or(1))
            }),
        },
        Top::Run {
            bg,
            sandbox,
            opts,
            args,
            ..
        } => {
            ev.label = sandbox.clone().flatten();
            start(bg, sandbox, &opts, explicit, &args)
        }
        Top::Ls { brief: true, .. } => {
            ev.label = Some("brief".into());
            workers()
                .and_then(|r| {
                    tidy_predecessors(&r);
                    push::quietly();
                    let c = workers::Caller::from_env();
                    let source = context::start_source();
                    let me = workers::caller(&r, &c);
                    if let Some(w) = &me {
                        let _ = workers::record_session(&r, w, &c, &source);
                    }
                    let me = me.or_else(|| {
                        let all = r.all().ok().filter(|_| source == "resume")?;
                        workers::restored_worker(&all, &c).cloned()
                    });
                    let hint = me.as_ref().map(|w| inbox::start_hint(&w.name, w.agent));
                    // The user's own sessions, and successors they hand off to, start with
                    // what waits on the user; other workers have their own task.
                    let user_facing = me
                        .as_ref()
                        .is_none_or(|w| r.handoff_path(&w.name).is_file());
                    let waiting = user_facing
                        .then(|| waiting::collect(&r).ok())
                        .flatten()
                        .map(|seen| waiting::waiting_section(&seen));
                    let out = workers::ls_brief(&r)?;
                    let closed = match sweep_done(&r).len() {
                        0 => None,
                        1 => Some("reeve: closed 1 done worker.".to_string()),
                        n => Some(format!("reeve: closed {n} done workers.")),
                    };
                    Ok((out, closed, waiting, hint))
                })
                .map(|(out, closed, waiting, hint)| {
                    for l in [Some(out), closed, waiting, hint].into_iter().flatten() {
                        if !l.is_empty() {
                            println!("{l}");
                        }
                    }
                })
                .map(|_| 0)
        }
        Top::Handoff {
            bg: true,
            force: false,
            ..
        } if in_herdr() => {
            eprintln!("{}", bg_in_herdr("successor"));
            Ok(2)
        }
        Top::Handoff {
            name,
            notes,
            pane,
            bg,
            agent,
            args,
            ..
        } => {
            let backend = workers::Backend::choose(pane, bg, in_herdr());
            let var = |k| std::env::var(k).ok();
            let kind = agent.unwrap_or_else(|| {
                workers::Kind::of_session(
                    var("CODEX_THREAD_ID").as_deref(),
                    var("CLAUDECODE").as_deref(),
                )
            });
            let me = workers::Caller::from_env();
            workers()
                .and_then(|r| {
                    let all = r.all()?;
                    let from = handoff::predecessor(&all, &me).map(|w| w.name.as_str());
                    handoff::handoff(&r, &name, kind, backend, &notes, from, &args)
                })
                .map(|_| 0)
        }
        Top::Ls { brief: false, all } => workers()
            .and_then(|r| {
                tidy_predecessors(&r);
                push::quietly();
                let unread = msg::Store::open()
                    .map(|s| inbox::unread_counts(&s, msg::now_secs()))
                    .unwrap_or_default();
                let out = workers::ls(&r, &remote::ls_rows(), &unread, all)?;
                Ok([out].into_iter().chain(sweep_done(&r)).collect::<Vec<_>>())
            })
            .map(|out| println!("{}", out.join("\n")))
            .map(|_| 0),
        Top::Watch {
            names,
            stall,
            verbose,
        } => workers()
            .and_then(|r| {
                let stall = (!verbose).then(|| std::time::Duration::from_secs(stall * 60));
                workers::watch(&r, &names, stall)
            })
            .map(|all_done| i32::from(!all_done)),
        Top::Rm { name } => {
            ev.worker = Some(name.clone());
            workers().and_then(|r| workers::rm(&r, &name)).map(|_| 0)
        }
        Top::Close { name, preserve } => {
            ev.worker = Some(name.clone());
            workers()
                .and_then(|r| workers::close(&r, &name, preserve))
                .map(|_| 0)
        }
        Top::Start { name, tab, argv } => {
            ev.worker = Some(name.clone());
            workers()
                .and_then(|r| workers::start(&r, &name, tab.as_deref(), &argv))
                .map(|_| 0)
        }
        Top::Tidy { next } => {
            ev.worker = Some(next.clone());
            workers().map(|r| handoff::follow(&r, &next)).map(|_| 0)
        }
        Top::Hop {
            ssid,
            keychain,
            home,
            home_keychain,
            interface,
            delay,
            cap,
            cmd,
        } => hop::main(
            hop::Args {
                away: hop::Net { ssid, keychain },
                home: home.map(|ssid| hop::Net {
                    ssid,
                    keychain: home_keychain,
                }),
                interface,
                delay,
                cap,
            },
            &cmd,
        ),
        Top::HopGuard {
            pid,
            away,
            home,
            home_keychain,
            interface,
            within,
        } => hop::guard(
            pid,
            &away,
            hop::Net {
                ssid: home,
                keychain: home_keychain,
            },
            interface,
            within,
        ),
        Top::Autoclose { name } => {
            ev.worker = Some(name.clone());
            workers().map(|r| autoclose::follow(&r, &name)).map(|_| 0)
        }
        Top::Hook(Hook::Check { name }) => {
            ev.worker = Some(name.clone());
            workers()
                .and_then(|r| check::hook(&r, &name, io::stdin()))
                .map(|out| {
                    if let Some(out) = out {
                        println!("{out}");
                    }
                    0
                })
        }
        Top::Hook(Hook::Context | Hook::Background)
        | Top::Usage(UsageArgs {
            cmd: Some(UsageCmd::Record),
            ..
        }) => {
            unreachable!("answered before the event log")
        }
        Top::Usage(UsageArgs {
            agent,
            json,
            max,
            window,
            ..
        }) => usage::main(agent, json, &max, window),
        Top::Allowance(AllowanceArgs {
            cmd: Some(AllowanceCmd::Anchor { name, amount }),
        }) => allowance::anchor_cmd(&name, amount, msg::now_secs())
            .map(|line| println!("{line}"))
            .map(|_| 0),
        Top::Allowance(AllowanceArgs {
            cmd: Some(AllowanceCmd::Plan { name, what, usd }),
        }) => allowance::plan_cmd(&name, &what, usd, msg::now_secs())
            .map(|line| println!("{line}"))
            .map(|_| 0),
        Top::Allowance(AllowanceArgs {
            cmd: Some(AllowanceCmd::Clear { name }),
        }) => allowance::clear_cmd(&name)
            .map(|line| println!("{line}"))
            .map(|_| 0),
        Top::Allowance(AllowanceArgs { cmd: None }) => allowance::list_cmd(msg::now_secs())
            .map(|out| println!("{out}"))
            .map(|_| 0),
        Top::Report { name } => {
            ev.worker = Some(name.clone());
            workers()
                .and_then(|r| workers::report(&r, &name))
                .map(|out| print!("{out}"))
                .map(|_| 0)
        }
        Top::Sandbox(Sandbox::Build { claude_version }) => {
            let v = claude_version.unwrap_or_else(|| sandbox::Opts::default_version().into());
            sandbox::build(&v).map(|tag| println!("{tag}")).map(|_| 0)
        }
        Top::Sandbox(Sandbox::Ls) => sandbox::ls().map(|out| println!("{out}")).map(|_| 0),
        Top::Sandbox(Sandbox::Exec {
            name,
            workspace,
            cmd,
        }) => {
            ev.label = Some(name.clone());
            workspace
                .map_or_else(|| sandbox::workspace_of(&name), std::fs::canonicalize)
                .and_then(|cwd| sandbox::exec(&name, &cwd, &cmd))
                .map(|s| s.code().unwrap_or(1))
        }
        Top::Sandbox(Sandbox::Down { name }) => {
            ev.label = Some(name.clone());
            sandbox::down(&name).map(|_| 0)
        }
        Top::Heavy(args) => heavy::main(args, &mut ev, || {
            workers::caller(&workers().ok()?, &workers::Caller::from_env()).map(|w| w.name)
        }),
        Top::Stats { days, json } => stats(days, json),
        Top::Feedback {
            text,
            with_paths,
            open,
        } => feedback::main(&text, with_paths, open),
        Top::Setup(Setup::Claude {
            check,
            remove,
            claude_md,
        }) => setup_agent(workers::Kind::Claude, check, remove, claude_md),
        Top::Setup(Setup::Codex {
            check,
            remove,
            agents_md,
        }) => setup_agent(workers::Kind::Codex, check, remove, agents_md),
        Top::Doctor => doctor::main(VERSION),
        Top::Update { dry_run } => update::main(dry_run),
        Top::Schedule(cmd) => workers().and_then(|r| schedule::main(&r, cmd)),
        Top::Remote(cmd) => match cmd {
            RemoteCmd::Add {
                name,
                target,
                box_path,
                owner_channel,
                wake,
            } => remote::add(
                &name,
                &target,
                box_path.as_deref(),
                owner_channel,
                wake.as_deref(),
            )
            .map(|_| {
                println!(
                    "added {name}; nothing was contacted. `reeve remote init {name}` makes its box"
                );
                0
            }),
            RemoteCmd::Ls => remote::ls().map(|out| println!("{out}")).map(|_| 0),
            RemoteCmd::Check { name } => remote::check(&name),
            RemoteCmd::Init { name } => remote::init(&name),
            RemoteCmd::Sync {
                name,
                watch: true,
                every,
                rounds,
            } => watch::run(
                name.as_deref(),
                std::time::Duration::from_secs(every),
                rounds,
            ),
            RemoteCmd::Sync { name, .. } => remote::sync_cmd(name.as_deref()),
            RemoteCmd::Rm { name, force } => remote::rm(&name, force).map(|_| 0),
        },
        Top::Send {
            to,
            text,
            reply_to,
            ttl,
            from,
        } => inbox::send(&to, &text, reply_to.as_deref(), ttl.as_deref(), &from),
        Top::Inbox(InboxArgs {
            cmd: Some(InboxCmd::Show { id }),
            ..
        }) => inbox::show(&id),
        Top::Inbox(InboxArgs {
            cmd: Some(InboxCmd::Done { id }),
            ..
        }) => inbox::done(&id),
        Top::Inbox(InboxArgs {
            follow: true,
            to,
            rounds,
            ..
        }) => {
            let c = workers::Caller::from_env();
            let me = workers()
                .ok()
                .and_then(|r| workers::caller(&r, &c))
                .map(|w| w.name);
            inbox::follow_targets(to, me, push::session_of(&c))
                .map_err(io::Error::other)
                .and_then(|(names, warning)| {
                    if let Some(line) = warning {
                        println!("{line}");
                    }
                    inbox::follow(&names, rounds)
                })
        }
        Top::Inbox(InboxArgs {
            from,
            to,
            unanswered,
            all,
            ..
        }) => inbox::list(from.as_deref(), to.as_deref(), unanswered, all),
        Top::Waiting {
            json,
            html,
            follow,
            rounds,
        } => workers().and_then(|r| match html {
            Some(path) => waiting::page(&r, &path, follow, rounds),
            None => waiting::collect(&r).map(|seen| {
                match json {
                    true => println!("{}", waiting::json(&seen)),
                    false => match waiting::render(&seen) {
                        s if s.is_empty() => println!("Nothing waits on you, and no worker runs."),
                        s => println!("{s}"),
                    },
                }
                0
            }),
        }),
    };
    ev.finish(*result.as_ref().unwrap_or(&1), result.as_ref().err());
    if !ev.skip {
        events::log(&ev);
    }
    match result {
        Ok(code) => ExitCode::from(code.clamp(0, 255) as u8),
        Err(e) => {
            eprintln!("reeve: {e}");
            ExitCode::FAILURE
        }
    }
}

fn setup_agent(kind: workers::Kind, check: bool, remove: bool, md: bool) -> io::Result<i32> {
    let paths = setup::Paths::of(kind)?;
    if check {
        let pieces = setup::check(&paths, VERSION, md)?;
        println!("{}", setup::render_check(&pieces, kind, md));
        return Ok(i32::from(
            pieces.iter().any(|(_, p)| *p != setup::Piece::Ok),
        ));
    }
    let now = events::now_ms() / 1000;
    let lines = if remove {
        setup::remove(&paths, now)?
    } else {
        setup::install(&paths, VERSION, md, now)?
    };
    for l in lines {
        println!("{l}");
    }
    if !remove {
        if kind == workers::Kind::Codex {
            println!(
                "Codex runs a new or changed hook only once you trust it: open /hooks in Codex and trust reeve's"
            );
        }
        println!("`reeve setup {kind} --remove` takes it all out again");
    }
    Ok(0)
}

fn stats(days: u64, json: bool) -> io::Result<i32> {
    let r = workers::Registry::at(workers::Registry::default_dir()?);
    let state = |name: &str| r.get(name).ok().map(|w| workers::state(&w));
    let s = stats::summarize(&events::read()?, events::now_ms(), days, state);
    if json {
        println!("{}", serde_json::to_string_pretty(&s)?);
    } else {
        print!("{}", stats::render(&s));
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn given(args: &[&str]) -> bool {
        let m = Cli::command()
            .try_get_matches_from(["reeve", "run"].iter().chain(args))
            .unwrap();
        sandbox_opts_given(m.subcommand_matches("run").unwrap())
    }

    #[test]
    fn usage_errors_are_what_the_real_command_line_rejects() {
        let err = |args: &[&str]| usage_error(args.iter().map(|a| a.to_string()));
        let misplaced = err(&[
            "run",
            "--name",
            "x",
            "--permission-mode",
            "auto",
            "--",
            "hi",
        ]);
        assert!(misplaced.is_some_and(|e| e.contains("unexpected argument '--permission-mode'")));
        assert_eq!(
            err(&["run", "--name", "x", "--cwd", "/w", "--", "-w", "x", "hi"]),
            None
        );
        assert_eq!(err(&["--skill"]), None);
        assert_eq!(err(&["--help"]), None);
        assert_eq!(err(&["heavy", "--", "npm", "test", "--", "-x"]), None);
        assert_eq!(
            err(&["run", "--name", "x", "--workspace", "rw", "--", "hi"]),
            Some("reeve: sandbox options need --sandbox".into())
        );
    }

    #[test]
    fn pane_needs_a_name_and_named_workers_stay_out_of_sandboxes() {
        let parse = |args: &[&str]| {
            Cli::try_parse_from(["reeve", "run"].iter().chain(args).chain(&["--", "go"])).is_ok()
        };
        assert!(parse(&["--name", "x", "--pane"]));
        assert!(parse(&["--name", "x", "--bg"]));
        assert!(!parse(&["--pane"]));
        assert!(!parse(&["--name", "x", "--pane", "--bg"]));
        assert!(!parse(&["--name", "x", "--sandbox", "sb"]));
        assert!(parse(&["--name", "x", "--agent", "codex", "--worktree"]));
        assert!(!parse(&["--agent", "gemini"]));
        assert!(parse(&["--name", "x", "--agent", "opencode", "--worktree"]));
        assert!(parse(&["--name", "x", "--agent", "pi"]));
        assert!(!parse(&["--worktree"]));
        assert!(!parse(&["--agent", "codex", "--sandbox", "sb"]));
    }

    #[test]
    fn setup_codex_parses_like_setup_claude() {
        let parse = |args: &[&str]| Cli::try_parse_from(["reeve"].iter().chain(args)).is_ok();
        assert!(parse(&["setup", "codex"]));
        assert!(parse(&["setup", "codex", "--check", "--agents-md"]));
        assert!(!parse(&["setup", "codex", "--remove", "--agents-md"]));
        assert!(parse(&[
            "handoff", "--name", "n", "--notes", "f", "--agent", "codex"
        ]));
    }

    /// Claude's tokenizer reads about 2.6 characters of the manual to a token.
    fn tokens(text: &str) -> usize {
        text.len() * 10 / 26
    }

    #[test]
    fn the_manual_for_agents_stays_short() {
        assert!(tokens(SKILL) <= 950, "about {} tokens", tokens(SKILL));
        assert!(
            tokens(SKILL_WORKERS) <= 1100,
            "about {} tokens",
            tokens(SKILL_WORKERS)
        );
        for part in [
            "`reeve heavy -- <command>`",
            "Prefer isolation",
            "`--lock KEY`",
            "reeve heavy stop PID     # the pid ls shows; never kill",
            "`reeve handoff --name NAME --notes FILE`",
            "Context check",
            "`reeve setup claude` (or `codex`)",
            "`reeve --skill workers`",
            "`reeve report NAME`",
            "Monitor tool",
            "Handoffs",
            "reeve feedback",
            "When reeve gets in the way",
        ] {
            assert!(SKILL.contains(part), "{part}");
        }
        for part in [
            "reeve run --name",
            "reeve ls",
            "reeve close",
            "reeve report",
            "reeve rm NAME",
            "gh pr create --draft",
            "--cwd DIR",
            "-- --model sonnet \"",
            "`--prompt-file` (`-`: stdin)",
            "/goal",
            "--permission-mode auto` after `--`",
            "blocked",
            "reeve waiting",
            "reeve usage",
            "Inside Herdr each worker gets its own tab",
            "not Herdr's agent commands",
            "idle** without a report",
            "reeve watch fix-flaky",
            "Monitor tool",
            "waits on its own background job",
            "stuck on a prompt can show as idle",
            "answer it yourself",
            "Approve reads and work within its task",
            "deploys, production data changes, force-pushes and anything published",
            "`--agent codex`",
            "`--worktree`",
        ] {
            assert!(SKILL_WORKERS.contains(part), "{part}");
        }
        for text in [SKILL, SKILL_WORKERS] {
            assert!(!text.contains("--bg") && !text.contains("Sandbox"));
            let lower = text.to_lowercase();
            assert!(!lower.contains("must") && !lower.contains("instead of the agent tool"));
        }
    }

    #[test]
    fn skill_stands_alone_and_bare_reeve_shows_help() {
        assert_eq!(
            Cli::try_parse_from(["reeve", "--skill"]).unwrap().skill,
            Some(None)
        );
        let workers = Cli::try_parse_from(["reeve", "--skill", "workers"]).unwrap();
        assert_eq!(workers.skill, Some(Some("workers".into())));
        assert!(Cli::try_parse_from(["reeve", "--skill", "ls"]).is_err());
        assert!(Cli::try_parse_from(["reeve", "--skill", "workers", "ls"]).is_err());
        assert!(Cli::try_parse_from(["reeve"]).is_err());
        assert!(Cli::try_parse_from(["reeve", "setup", "claude", "--check", "--remove"]).is_err());
    }

    #[test]
    fn rm_the_hook_and_the_claude_md_block_parse() {
        let parse = |args: &[&str]| Cli::try_parse_from(["reeve"].iter().chain(args)).is_ok();
        assert!(parse(&["rm", "x"]));
        assert!(parse(&["hook", "context"]));
        assert!(parse(&["hook", "background"]));
        assert!(parse(&["setup", "claude", "--claude-md"]));
        assert!(parse(&["setup", "claude", "--check", "--claude-md"]));
        assert!(!parse(&["setup", "claude", "--remove", "--claude-md"]));
    }

    #[test]
    fn handoff_needs_a_successor_name_and_notes() {
        let parse =
            |args: &[&str]| Cli::try_parse_from(["reeve", "handoff"].iter().chain(args)).is_ok();
        assert!(parse(&[
            "--name", "next", "--notes", "n.md", "--", "--model", "sonnet"
        ]));
        assert!(parse(&["--name", "next", "--notes", "n.md", "--bg"]));
        assert!(parse(&[
            "--name", "next", "--notes", "n.md", "--bg", "--force"
        ]));
        assert!(!parse(&["--name", "next"]));
        assert!(!parse(&["--notes", "n.md"]));
        assert!(!parse(&[
            "--name", "next", "--notes", "n.md", "--pane", "--bg"
        ]));
    }

    #[test]
    fn allowance_anchor_and_plan_parse() {
        let parse = |args: &[&str]| Cli::try_parse_from(["reeve"].iter().chain(args)).is_ok();
        assert!(parse(&["allowance"]));
        assert!(parse(&["allowance", "anchor", "anthropic-api", "62.50"]));
        assert!(parse(&[
            "allowance",
            "plan",
            "anthropic-api",
            "fixture shader learn",
            "8.50"
        ]));
        assert!(!parse(&["allowance", "anchor", "anthropic-api"]));
        assert!(!parse(&["allowance", "anchor", "anthropic-api", "lots"]));
        assert!(!parse(&["allowance", "plan", "anthropic-api", "x"]));
        assert!(!parse(&["allowance", "bogus"]));
    }

    #[test]
    fn every_sandbox_option_counts_when_given_even_at_its_default() {
        assert!(!given(&["--bg", "--", "-p", "hi"]));
        assert!(!given(&["--sandbox", "x"]));
        for opt in [
            &["--workspace", "."][..],
            &["--ro", "/a"],
            &["--state", "/s"],
            &["--env-file", "/e"],
            &["--net", "restricted"],
            &["--allow", "x.dev"],
            &["--claude-version", "2.0.0"],
        ] {
            assert!(given(opt), "{opt:?}");
        }
    }
}
