// Copyright (c) 2026 The perfr Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Command line shape: grouped subcommands, styled help, and the legacy flags.
//!
//! `perfr`, `perfr --serve`, `perfr --pid`, and `perfr --slice` keep the
//! behavior they had before subcommands. `perfr serve`, `capture`, and
//! `slice` are the same work with help text.

use clap::builder::styling::{AnsiColor, Effects, Styles};
use clap::{Arg, ArgAction, ArgMatches, Command};

use crate::diff::{DiffOpts, Format as DiffFormat};
use crate::preflight::SetupOpts;
use crate::share::{LoginOpts, ShareOpts};
use crate::skill::{SkillAction, SkillEnv};
use crate::update::UpdateOpts;

const AFTER_HELP: &str = "\
Examples:
  perfr
  perfr serve --host 127.0.0.1
  perfr capture --pid 1234 --duration-ms 5000 --out capture.pod
  perfr slice in.perfr.zip out.perfr.zip 0 1000000000
  perfr diff before.perfr.zip after.perfr.zip
  perfr symbols fetch ./my-program
  perfr share capture.perfr.zip
  perfr mcp
  perfr skill install
  perfr skill install --dry-run
  perfr doctor
  perfr setup
  perfr update
  perfr update --check

`perfr --serve`, `perfr --pid`, and `perfr --slice` still work.
perfr runs on Linux, macOS, and Windows. Sampling and the scheduler need
Linux, or an elevated Windows prompt. macOS records manual scopes and Frida hooks.";

const SUBCOMMANDS: &[&str] = &[
    "serve", "capture", "slice", "diff", "symbols", "share", "login", "logout", "mcp", "skill", "update", "doctor", "setup", "version",
];

#[derive(Clone, Debug)]
pub struct ServeOpts {
    pub host: Option<String>,
    pub port: Option<u16>,
    pub wire: Option<String>,
    pub no_preflight: bool,
    pub any_local_user: bool,
}

#[derive(Clone, Debug)]
pub struct CaptureOpts {
    pub pid: Option<i32>,
    pub duration_ms: u64,
    pub freq_hz: u64,
    pub out: Option<String>,
    pub out_arrow: Option<String>,
    pub gpu_helper: Option<String>,
    pub no_preflight: bool,
}

#[derive(Clone, Debug)]
pub struct SliceOpts {
    pub input: String,
    pub output: String,
    pub t0: u64,
    pub t1: u64,
}

#[derive(Debug)]
pub enum Front {
    Exit(i32),
    Legacy,
    Serve(ServeOpts),
    Capture(CaptureOpts),
    Slice(SliceOpts),
    Mcp,
}

/// The address every serving form binds when `--host` is not given: this
/// machine only. Nothing authenticates a caller of the API behind it, and
/// the service often runs as root, so being reachable from the network is
/// something to ask for (`--host 0.0.0.0`, or one interface's address) and
/// never what a bare `perfr --serve` or `./run.sh --sudo` does.
pub const DEFAULT_HOST: &str = "127.0.0.1";

/// The address to bind: `--host` when given, [`DEFAULT_HOST`] otherwise.
/// One function for `perfr serve` and for the flag form (`--serve`,
/// `--join`, `--connect`), which used to differ.
pub fn bind_host(explicit: Option<&str>) -> String {
    explicit.unwrap_or(DEFAULT_HOST).to_string()
}

/// What to say when a link between machines was asked for (`--join`,
/// `--connect`) on a service bound to loopback. Both flags dial out, which
/// works from there; but someone linking machines usually expects the others
/// to reach this one as well, to open its viewer or to dial it, and they
/// cannot. `None` when there is nothing to say.
pub fn loopback_link_notice(host: &str, links_requested: bool) -> Option<String> {
    let loopback = host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback());
    (links_requested && loopback).then(|| {
        format!(
            "this service listens on {host} only: it can dial other machines, but they cannot reach it. \
             Start it with --host 0.0.0.0 (or this machine's LAN address) to let them."
        )
    })
}

pub fn command() -> Command {
    Command::new("perfr")
        .version(version_text())
        .about("Profile a running process, from the terminal or from an agent")
        .long_about(
            "Profile a running process and open the live viewer, or let an agent drive \
             the same session over the Model Context Protocol.\n\n\
             With no command, perfr serves the viewer at http://127.0.0.1:44766/.",
        )
        .after_help(AFTER_HELP)
        .styles(styles())
        .subcommand_required(false)
        .arg_required_else_help(false)
        .disable_help_subcommand(true)
        .arg(no_preflight())
        .subcommand(serve_cmd())
        .subcommand(capture_cmd())
        .subcommand(slice_cmd())
        .subcommand(diff_cmd())
        .subcommand(crate::symbols::command())
        .subcommand(share_cmd())
        .subcommand(login_cmd())
        .subcommand(logout_cmd())
        .subcommand(mcp_cmd())
        .subcommand(skill_cmd())
        .subcommand(doctor_cmd())
        .subcommand(setup_cmd())
        .subcommand(update_cmd())
        .subcommand(version_cmd())
}

/// Top-level help. Clap 4 styles one subcommand heading, so the groups are
/// written here with the same [`Styles`] the subcommand pages use.
pub fn render_top_help(color: bool) -> String {
    let styles = if color { styles() } else { Styles::plain() };
    let header = styles.get_header();
    let literal = styles.get_literal();
    let mut out = String::new();
    out.push_str(
        "Profile a running process and open the live viewer, or let an agent drive \
         the same session over the Model Context Protocol.\n\n\
         With no command, perfr serves the viewer at http://127.0.0.1:44766/.\n\n",
    );
    out.push_str(&format!(
        "{header}Usage:{header:#} perfr [OPTIONS] [COMMAND]\n\n"
    ));
    let groups: &[(&str, &[(&str, &str)])] = &[
        (
            "Recording",
            &[
                ("serve", "Serve the live viewer"),
                ("capture", "Write a capture file for one process"),
                ("slice", "Cut a saved capture to a time window"),
                ("diff", "Say what changed between two captures, and how sure"),
                ("symbols", "Publish, serve or fetch debug symbols"),
            ],
        ),
        (
            "Website",
            &[
                ("share", "Put a capture on perfr.dev and print its link"),
                ("login", "Keep an API token of perfr.dev for share"),
                ("logout", "Forget that token"),
            ],
        ),
        (
            "Agents",
            &[
                ("mcp", "Run the Model Context Protocol server"),
                ("skill", "Install the perfr skills for coding agents"),
            ],
        ),
        (
            "Maintenance",
            &[
                ("doctor", "Print sampling and instrumentation checks"),
                (
                    "setup",
                    "Apply permission fixes for sampling and instrumentation",
                ),
                (
                    "update",
                    "Replace this install with the latest GitHub release",
                ),
                ("version", "Print the version, git hash, build date, and release tag"),
            ],
        ),
    ];
    for (index, (title, commands)) in groups.iter().enumerate() {
        if index > 0 {
            out.push('\n');
        }
        out.push_str(&format!("{header}{title}:{header:#}\n"));
        for (name, about) in *commands {
            out.push_str(&format!("  {literal}{name:<8}{literal:#}  {about}\n"));
        }
    }
    out.push_str(&format!("\n{header}Options:{header:#}\n"));
    out.push_str("      --no-preflight  Skip the permission check on startup\n");
    out.push_str("  -h, --help          Print help\n");
    out.push_str("  -V, --version       Print version\n\n");
    out.push_str(&format!("{header}Examples:{header:#}\n"));
    out.push_str(AFTER_HELP.strip_prefix("Examples:\n").unwrap_or(AFTER_HELP));
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

pub fn front(args: &[String]) -> Front {
    if args.is_empty() {
        return Front::Legacy;
    }
    let head = args[0].as_str();
    let help = args.iter().any(|arg| arg == "-h" || arg == "--help");
    let known = SUBCOMMANDS.contains(&head);
    if !known && help {
        print!("{}", render_top_help(stdout_is_color()));
        return Front::Exit(0);
    }
    if !known && (head == "-V" || head == "--version") {
        println!("{}", crate::build_info::version_line());
        return Front::Exit(0);
    }
    if !known {
        if !args.is_empty() && args.iter().all(|arg| arg == "--no-preflight") {
            return Front::Serve(ServeOpts {
                host: None,
                port: None,
                wire: None,
                no_preflight: true,
                any_local_user: false,
            });
        }
        return Front::Legacy;
    }
    clap_front(args)
}

fn clap_front(args: &[String]) -> Front {
    let matches = match command()
        .try_get_matches_from(std::iter::once("perfr".to_string()).chain(args.iter().cloned()))
    {
        Ok(matches) => matches,
        Err(error) => {
            let code = error.exit_code();
            error.print().ok();
            return Front::Exit(code);
        }
    };
    match matches.subcommand() {
        Some(("serve", sub)) => Front::Serve(serve_opts(sub)),
        Some(("capture", sub)) => Front::Capture(capture_opts(sub)),
        Some(("slice", sub)) => Front::Slice(slice_opts(sub)),
        Some(("symbols", sub)) => Front::Exit(crate::symbols::run(sub)),
        Some(("diff", sub)) => Front::Exit(match diff_opts(sub) {
            Ok(opts) => crate::diff::run(opts),
            Err(error) => {
                eprintln!("perfr diff: {error}");
                2
            }
        }),
        Some(("share", sub)) => Front::Exit(crate::share::run_share(share_opts(sub))),
        Some(("login", sub)) => Front::Exit(crate::share::run_login(login_opts(sub))),
        Some(("logout", sub)) => Front::Exit(crate::share::run_logout(login_opts(sub))),
        Some(("mcp", _)) => Front::Mcp,
        Some(("skill", sub)) => Front::Exit(run_skill(sub)),
        Some(("update", sub)) => Front::Exit(crate::update::run(update_opts(sub))),
        Some(("doctor", _)) => Front::Exit(crate::preflight::doctor()),
        Some(("setup", sub)) => Front::Exit(crate::preflight::setup(setup_opts(sub))),
        Some(("version", _)) => {
            println!("{}", crate::build_info::version_line());
            Front::Exit(0)
        }
        _ => Front::Legacy,
    }
}

fn serve_opts(matches: &ArgMatches) -> ServeOpts {
    ServeOpts {
        host: matches.get_one::<String>("host").cloned(),
        port: matches.get_one::<u16>("port").copied(),
        wire: matches.get_one::<String>("wire").cloned(),
        no_preflight: matches.get_flag("no-preflight"),
        any_local_user: matches.get_flag("any-local-user"),
    }
}

fn capture_opts(matches: &ArgMatches) -> CaptureOpts {
    CaptureOpts {
        pid: matches.get_one::<i32>("pid").copied(),
        duration_ms: matches
            .get_one::<u64>("duration-ms")
            .copied()
            .unwrap_or(500),
        freq_hz: matches.get_one::<u64>("freq-hz").copied().unwrap_or(1000),
        out: matches.get_one::<String>("out").cloned(),
        out_arrow: matches.get_one::<String>("out-arrow").cloned(),
        gpu_helper: matches.get_one::<String>("gpu-helper").cloned(),
        no_preflight: matches.get_flag("no-preflight"),
    }
}

/// Two files, or `--base` and `--new` with as many as each side has.
fn diff_opts(matches: &ArgMatches) -> Result<DiffOpts, String> {
    let list = |name: &str| -> Vec<String> { matches.get_many::<String>(name).map(|values| values.cloned().collect()).unwrap_or_default() };
    let (files, mut base, mut new) = (list("files"), list("base"), list("new"));
    match files.as_slice() {
        [] => {}
        [first, second] if base.is_empty() && new.is_empty() => {
            base.push(first.clone());
            new.push(second.clone());
        }
        [_, _] => return Err("give two files, or --base and --new, not both".to_string()),
        _ => return Err("give the base capture and the new one; several a side go after --base and --new".to_string()),
    }
    if base.is_empty() || new.is_empty() {
        return Err("give the base capture and the new one: perfr diff before.perfr.zip after.perfr.zip".to_string());
    }
    let format = match (matches.get_flag("json"), matches.get_flag("markdown")) {
        (true, true) => return Err("--json or --markdown, not both".to_string()),
        (true, false) => DiffFormat::Json,
        (false, true) => DiffFormat::Markdown,
        (false, false) => DiffFormat::Text,
    };
    Ok(DiffOpts {
        base,
        new,
        per: matches.get_one::<String>("per").cloned().unwrap_or_default(),
        confidence: matches.get_one::<f64>("confidence").copied().unwrap_or(0.95),
        threshold: matches.get_one::<f64>("threshold").copied().unwrap_or(5.0),
        min_share: matches.get_one::<f64>("min-share").copied().unwrap_or(0.5),
        top: matches.get_one::<usize>("top").copied().unwrap_or(15),
        format,
        fail_on_regression: matches.get_flag("fail-on-regression"),
    })
}

fn slice_opts(matches: &ArgMatches) -> SliceOpts {
    SliceOpts {
        input: matches
            .get_one::<String>("input")
            .cloned()
            .unwrap_or_default(),
        output: matches
            .get_one::<String>("output")
            .cloned()
            .unwrap_or_default(),
        t0: matches.get_one::<u64>("t0").copied().unwrap_or(0),
        t1: matches.get_one::<u64>("t1").copied().unwrap_or(u64::MAX),
    }
}

fn share_opts(matches: &ArgMatches) -> ShareOpts {
    let text = |name: &str| matches.get_one::<String>(name).cloned();
    ShareOpts {
        file: text("file"),
        name: text("name"),
        replace: matches.get_flag("replace"),
        unlisted: matches.get_flag("unlisted"),
        service: text("service"),
        site: text("site"),
        json: matches.get_flag("json"),
    }
}

fn login_opts(matches: &ArgMatches) -> LoginOpts {
    LoginOpts {
        site: matches.get_one::<String>("site").cloned(),
        status: matches.try_get_one::<bool>("status").ok().flatten().copied().unwrap_or(false),
    }
}

fn update_opts(matches: &ArgMatches) -> UpdateOpts {
    UpdateOpts {
        check: matches.get_flag("check"),
        tag: matches.get_one::<String>("tag").cloned(),
        yes: matches.get_flag("yes"),
    }
}

fn setup_opts(matches: &ArgMatches) -> SetupOpts {
    SetupOpts {
        check_only: matches.get_flag("check"),
        yes: matches.get_flag("yes"),
        persist: matches.get_flag("persist"),
        uprobes: matches.get_flag("uprobes"),
    }
}

fn run_skill(matches: &ArgMatches) -> i32 {
    let Some((name, sub)) = matches.subcommand() else {
        eprintln!("perfr skill: expected install, list, or uninstall");
        return 2;
    };
    let action = SkillAction {
        target: sub
            .get_one::<String>("target")
            .cloned()
            .unwrap_or_else(|| "all".into()),
        dry_run: sub.get_flag("dry-run"),
        force: sub.get_flag("force"),
        project: sub.get_flag("project"),
        mcp: !sub.get_flag("no-mcp"),
    };
    let env = SkillEnv::from_process();
    let result = match name {
        "install" => crate::skill::install(&env, &action),
        "uninstall" => crate::skill::uninstall(&env, &action),
        "list" => Ok(crate::skill::list(&env, &action)),
        other => Err(format!("unknown skill command {other}")),
    };
    match result {
        Ok(text) => {
            print!("{text}");
            0
        }
        Err(error) => {
            eprintln!("perfr skill: {error}");
            2
        }
    }
}

fn stdout_is_color() -> bool {
    if std::env::var_os("NO_COLOR").is_some() {
        return false;
    }
    #[cfg(unix)]
    {
        unsafe { libc::isatty(libc::STDOUT_FILENO) == 1 }
    }
    #[cfg(not(unix))]
    {
        false
    }
}

fn version_text() -> &'static str {
    static TEXT: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    TEXT.get_or_init(crate::build_info::long_version).as_str()
}

fn styles() -> Styles {
    Styles::styled()
        .header(AnsiColor::Yellow.on_default() | Effects::BOLD)
        .usage(AnsiColor::Yellow.on_default() | Effects::BOLD)
        .literal(AnsiColor::Green.on_default() | Effects::BOLD)
        .placeholder(AnsiColor::Cyan.on_default())
        .error(AnsiColor::Red.on_default() | Effects::BOLD)
        .valid(AnsiColor::Green.on_default() | Effects::BOLD)
        .invalid(AnsiColor::Yellow.on_default() | Effects::BOLD)
}

fn no_preflight() -> Arg {
    Arg::new("no-preflight")
        .long("no-preflight")
        .global(true)
        .action(ArgAction::SetTrue)
        .help("Skip the permission check on startup")
}

fn serve_cmd() -> Command {
    Command::new("serve")
        .about("Serve the live viewer")
        .after_help(
            "With no --host, this binds 127.0.0.1, as `perfr` with no arguments and\n\
             `perfr --serve` do. --host 0.0.0.0 opens it to the network, where nothing\n\
             authenticates who connects.\n\n\
             On this machine perfr answers the user who started it (through sudo too)\n\
             and root, and refuses every other account (Linux). --any-local-user lets\n\
             them all in.\n\n\
             Examples:\n  \
             perfr\n  \
             perfr serve --host 127.0.0.1 --port 44766",
        )
        .arg(
            Arg::new("host")
                .long("host")
                .value_name("ADDR")
                .help(format!("Bind address [default: {DEFAULT_HOST}]")),
        )
        .arg(
            Arg::new("port")
                .long("port")
                .value_name("PORT")
                .value_parser(clap::value_parser!(u16))
                .help("Listen port [default: 44766]"),
        )
        .arg(
            Arg::new("wire")
                .long("wire")
                .value_name("FORMAT")
                .help("WebSocket batches: raw, packed, or deflate"),
        )
        .arg(
            Arg::new("any-local-user")
                .long("any-local-user")
                .action(ArgAction::SetTrue)
                .help("Let every account on this machine use the API, not only the user who started perfr"),
        )
}

fn capture_cmd() -> Command {
    Command::new("capture")
        .about("Write a capture file for one process")
        .after_help(
            "On macOS and Windows the output path ends in .perfr.zip.\n\
             --freq-hz is fixed at 1000 on Windows and is unused on macOS.\n\n\
             Examples:\n  \
             perfr capture --pid 1234 --duration-ms 5000 --out capture.pod",
        )
        .arg(
            Arg::new("pid")
                .long("pid")
                .value_name("PID")
                .value_parser(clap::value_parser!(i32))
                .help("Thread or process to sample"),
        )
        .arg(
            Arg::new("duration-ms")
                .long("duration-ms")
                .value_name("MS")
                .value_parser(clap::value_parser!(u64))
                .default_value("500")
                .help("How long to record"),
        )
        .arg(
            Arg::new("freq-hz")
                .long("freq-hz")
                .value_name("HZ")
                .value_parser(clap::value_parser!(u64))
                .default_value("1000")
                .help("Sample rate"),
        )
        .arg(
            Arg::new("out")
                .long("out")
                .value_name("PATH")
                .help("Capture file to write"),
        )
        .arg(
            Arg::new("out-arrow")
                .long("out-arrow")
                .value_name("DIR")
                .help("Also write an Arrow dataset"),
        )
        .arg(
            Arg::new("gpu-helper")
                .long("gpu-helper")
                .value_name("PATH")
                .help("Helper that streams GPU telemetry"),
        )
}

fn slice_cmd() -> Command {
    Command::new("slice")
        .about("Cut a saved capture to a time window")
        .after_help("Example:\n  perfr slice in.perfr.zip out.perfr.zip 0 1000000000")
        .arg(
            Arg::new("input")
                .value_name("IN")
                .required(true)
                .help("Source .perfr.zip"),
        )
        .arg(
            Arg::new("output")
                .value_name("OUT")
                .required(true)
                .help("Destination .perfr.zip"),
        )
        .arg(
            Arg::new("t0")
                .value_name("T0_NS")
                .required(true)
                .value_parser(clap::value_parser!(u64))
                .help("Window start, nanoseconds"),
        )
        .arg(
            Arg::new("t1")
                .value_name("T1_NS")
                .required(true)
                .value_parser(clap::value_parser!(u64))
                .help("Window end, nanoseconds"),
        )
}

fn diff_cmd() -> Command {
    Command::new("diff")
        .about("Say what changed between two captures, and how sure")
        .long_about(
            "Compare saved captures (.perfr.zip): every sampled function, every scope,\n\
             hooked function and frame series, and the call tree, each with its value on\n\
             both sides, the interval of the difference and a verdict.\n\n\
             A verdict is a difference beyond chance and beyond --threshold. Chance is\n\
             measured inside each capture, by cutting it into batches in time; with three\n\
             or more captures a side it is measured between captures, which is what tells\n\
             a slower build from a slower run.",
        )
        .after_help(
            "Examples:\n  \
             perfr diff before.perfr.zip after.perfr.zip\n  \
             perfr diff before.perfr.zip after.perfr.zip --per frame\n  \
             perfr diff --base main-1.perfr.zip main-2.perfr.zip main-3.perfr.zip \\\n             \
             --new pr-1.perfr.zip pr-2.perfr.zip pr-3.perfr.zip --fail-on-regression\n  \
             perfr diff before.perfr.zip after.perfr.zip --markdown > comment.md\n\n\
             Exit status: 0, or 1 when --fail-on-regression found something slower;\n\
             2 when the comparison could not be made.",
        )
        .arg(Arg::new("files").value_name("BASE NEW").num_args(0..=2).help("The capture to compare against, then the one to judge"))
        .arg(Arg::new("base").long("base").value_name("FILE").num_args(1..).help("Captures of the base side, when there are several"))
        .arg(Arg::new("new").long("new").value_name("FILE").num_args(1..).help("Captures of the new side"))
        .arg(
            Arg::new("per")
                .long("per")
                .value_name("UNIT")
                .help("What time is counted against: second (the default), capture, sample (shares of all samples), or the name of a scope or frame series"),
        )
        .arg(
            Arg::new("confidence")
                .long("confidence")
                .value_name("FRACTION")
                .value_parser(clap::value_parser!(f64))
                .help("Confidence of the intervals; one minus it is the rate of false findings [default: 0.95]"),
        )
        .arg(
            Arg::new("threshold")
                .long("threshold")
                .value_name("PERCENT")
                .value_parser(clap::value_parser!(f64))
                .help("The change a verdict needs [default: 5]"),
        )
        .arg(
            Arg::new("min-share")
                .long("min-share")
                .value_name("PERCENT")
                .value_parser(clap::value_parser!(f64))
                .help("The share of a capture a row needs to be tested [default: 0.5]"),
        )
        .arg(
            Arg::new("top")
                .long("top")
                .value_name("N")
                .value_parser(clap::value_parser!(usize))
                .help("Rows a table shows [default: 15]"),
        )
        .arg(Arg::new("json").long("json").action(ArgAction::SetTrue).help("Print the whole comparison as JSON"))
        .arg(Arg::new("markdown").long("markdown").action(ArgAction::SetTrue).help("Print Markdown, for a pull request"))
        .arg(
            Arg::new("fail-on-regression")
                .long("fail-on-regression")
                .action(ArgAction::SetTrue)
                .help("Exit with status 1 when something got slower"),
        )
}

fn site_arg() -> Arg {
    Arg::new("site")
        .long("site")
        .value_name("URL")
        .help(format!("The website [default: {}, or $PERFR_SHARE_BASE]", crate::share::DEFAULT_SITE))
}

fn share_cmd() -> Command {
    Command::new("share")
        .about("Put a capture on perfr.dev and print its link")
        .after_help(
            "FILE is a .perfr.zip (Save in the viewer, or `perfr capture`) or a\n\
             .perfr.stream. With no FILE, the capture the service on this machine\n\
             holds is shared, as the viewer's Share button does.\n\n\
             The link is https://perfr.dev/<your handle>/<name>, and anyone who has\n\
             it opens the capture in a browser. The name is the file's unless --name\n\
             says another; `/` in it makes folders. The capture is listed in your\n\
             public folder unless --unlisted.\n\n\
             perfr.dev knows you by an API token: make one on\n\
             https://perfr.dev/account and run `perfr login` once, or set\n\
             PERFR_TOKEN. The upload is done by curl.\n\n\
             Examples:\n  \
             perfr share capture.perfr.zip\n  \
             perfr share capture.perfr.zip --name runs/frame-spike\n  \
             perfr share\n  \
             perfr share --service http://127.0.0.1:44799 --unlisted",
        )
        .arg(Arg::new("file").value_name("FILE").help("The capture to share [default: the running service's]"))
        .arg(Arg::new("name").long("name").value_name("NAME").help("What the capture is called on the website"))
        .arg(
            Arg::new("replace")
                .long("replace")
                .action(ArgAction::SetTrue)
                .help("Take the place of the capture you already have under that name"),
        )
        .arg(
            Arg::new("unlisted")
                .long("unlisted")
                .action(ArgAction::SetTrue)
                .help("Leave it out of your public folder; the link still opens it"),
        )
        .arg(
            Arg::new("service")
                .long("service")
                .value_name("URL")
                .conflicts_with("file")
                .help("The service whose capture is shared [default: http://127.0.0.1:44766]"),
        )
        .arg(site_arg())
        .arg(
            Arg::new("json")
                .long("json")
                .action(ArgAction::SetTrue)
                .help("Print the website's answer (id, url, path, handle, listed) and not only the link"),
        )
}

fn login_cmd() -> Command {
    Command::new("login")
        .about("Keep an API token of perfr.dev for share")
        .after_help(
            "Make a token on https://perfr.dev/account, then paste it when asked, or\n\
             pipe it in. perfr asks the website whose it is and keeps it in a file\n\
             only you can read (credentials.json in ~/.config/perfr, or in\n\
             %APPDATA%\\perfr). PERFR_TOKEN, when set, is used before that file.\n\n\
             --status reads no token: it asks the website who the kept one is, and\n\
             exits 1 when there is none or it is not accepted.\n\n\
             Examples:\n  \
             perfr login\n  \
             perfr login < token.txt\n  \
             perfr login --status",
        )
        .arg(site_arg())
        .arg(
            Arg::new("status")
                .long("status")
                .action(ArgAction::SetTrue)
                .help("Print who is signed in, and change nothing"),
        )
}

fn logout_cmd() -> Command {
    Command::new("logout")
        .about("Forget that token")
        .after_help("Removes the token from this machine. Revoke it on https://perfr.dev/account to end it.")
        .arg(site_arg())
}

fn mcp_cmd() -> Command {
    Command::new("mcp")
        .about("Run the Model Context Protocol server")
        .after_help(
            "The service has to be running already (`perfr`). JSON-RPC uses stdin.\n\
             --http stays on loopback: the profiling API has no authentication.\n\
             The story tools read and write files only under --story-dir. With\n\
             --http they take no path unless --story-dir is given.\n\
             Warnings from the permission check go to stderr, never stdout.\n\n\
             Examples:\n  \
             perfr mcp\n  \
             perfr mcp --http 127.0.0.1:44767 --url http://127.0.0.1:44766",
        )
        .arg(
            Arg::new("url")
                .long("url")
                .value_name("URL")
                .help("perfr to drive [default: http://127.0.0.1:44766]"),
        )
        .arg(
            Arg::new("http")
                .long("http")
                .value_name("ADDR")
                .num_args(0..=1)
                .default_missing_value("127.0.0.1:44767")
                .help("Serve streamable HTTP on a loopback address"),
        )
        .arg(
            Arg::new("allow-remote")
                .long("allow-remote")
                .action(ArgAction::SetTrue)
                .help("Allow a non-loopback --url"),
        )
        .arg(
            Arg::new("story-dir")
                .long("story-dir")
                .value_name("DIR")
                .help("Directory the story tools read and write files in [default: the working directory; none with --http]"),
        )
}

fn skill_cmd() -> Command {
    Command::new("skill")
        .about("Install the perfr skills for coding agents")
        .subcommand_required(true)
        .arg_required_else_help(true)
        .subcommand(skill_verb(
            "install",
            "Install the skills and register the MCP server",
        ))
        .subcommand(skill_verb("list", "Show skill paths and what is installed"))
        .subcommand(skill_verb(
            "uninstall",
            "Remove the skills and the MCP entry",
        ))
}

fn skill_verb(name: &'static str, about: &'static str) -> Command {
    Command::new(name)
        .about(about)
        .after_help(
            "Targets: claude, codex, grok, opencode, or all.\n\
             --target all skips agents that are not installed.\n\n\
             Examples:\n  \
             perfr skill install --dry-run\n  \
             perfr skill install --target claude --project",
        )
        .arg(
            Arg::new("target")
                .long("target")
                .value_name("NAME")
                .default_value("all")
                .help("Agent to update: claude, codex, grok, opencode, or all"),
        )
        .arg(
            Arg::new("project")
                .long("project")
                .action(ArgAction::SetTrue)
                .help("Write repo-local skill directories instead of the user directory"),
        )
        .arg(
            Arg::new("dry-run")
                .long("dry-run")
                .action(ArgAction::SetTrue)
                .help("Print the paths and do not write"),
        )
        .arg(
            Arg::new("force")
                .long("force")
                .action(ArgAction::SetTrue)
                .help("Replace a skill or MCP entry that differs"),
        )
        .arg(
            Arg::new("no-mcp")
                .long("no-mcp")
                .action(ArgAction::SetTrue)
                .help("Do not register the MCP server"),
        )
}

fn doctor_cmd() -> Command {
    Command::new("doctor")
        .about("Print sampling and instrumentation checks")
        .after_help("Example:\n  perfr doctor\n  perfr setup --check")
}

fn setup_cmd() -> Command {
    Command::new("setup")
        .about("Apply permission fixes for sampling and instrumentation")
        .after_help(
            "Asks before each change when stdin is a terminal.\n\
             --yes applies the runtime sysctls and, where the scheduler needs it,\n\
             a cap_perfmon setcap. --persist also writes\n\
             /etc/sysctl.d/99-perfr-perf.conf.\n\
             --uprobes adds CAP_SYS_ADMIN for the kernel hook engine. It is root\n\
             in all but name and is never granted without that flag.\n\n\
             Examples:\n  \
             perfr setup\n  \
             perfr setup --check\n  \
             perfr setup --yes --persist\n  \
             perfr setup --uprobes",
        )
        .arg(
            Arg::new("check")
                .long("check")
                .action(ArgAction::SetTrue)
                .help("Print the checks and do not change anything"),
        )
        .arg(
            Arg::new("yes")
                .long("yes")
                .action(ArgAction::SetTrue)
                .help("Apply fixes without prompting"),
        )
        .arg(
            Arg::new("persist")
                .long("persist")
                .action(ArgAction::SetTrue)
                .help("Write sysctls to /etc/sysctl.d/99-perfr-perf.conf"),
        )
        .arg(
            Arg::new("uprobes")
                .long("uprobes")
                .action(ArgAction::SetTrue)
                .help("Also grant CAP_SYS_ADMIN, which kernel uprobes need"),
        )
}

fn update_cmd() -> Command {
    Command::new("update")
        .about("Replace this install with the latest GitHub release")
        .after_help(
            "Downloads a perfr-v* release of perfr/perfr, checks its SHA-256, and\n\
             replaces this install. Linux and macOS write perfr.h to the sibling\n\
             include directory (~/.local/include). Windows writes it to\n\
             <install>\\include. Retired files from older installs are deleted.\n\
             A cargo, Homebrew, or pip install is not replaced; the package command\n\
             is printed instead. --yes is accepted and ignored.\n\n\
             --check prints current, latest, and status, and does not download the\n\
             archive. It exits 0 when this install is current or newer than the\n\
             release, and 1 when an update is available. Other failures exit 2.\n\n\
             Examples:\n  \
             perfr update\n  \
             perfr update --check\n  \
             perfr update --version perfr-v0.2.0",
        )
        .arg(
            Arg::new("check")
                .long("check")
                .action(ArgAction::SetTrue)
                .help("Print current, latest, and status; do not replace the install"),
        )
        .arg(
            Arg::new("tag")
                .long("version")
                .value_name("TAG")
                .help("Install this tag instead of the latest release"),
        )
        .arg(
            Arg::new("yes")
                .long("yes")
                .action(ArgAction::SetTrue)
                .hide(true)
                .help("Deprecated no-op; perfr update already replaces the install"),
        )
}

fn version_cmd() -> Command {
    Command::new("version").about("Print the version, git hash, build date, and release tag")
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::ColorChoice;

    fn render(args: &[&str]) -> String {
        let cmd = command().color(ColorChoice::Never);
        match cmd.try_get_matches_from(std::iter::once("perfr").chain(args.iter().copied())) {
            Err(error) => error.to_string(),
            Ok(_) => panic!("expected help or an error for {args:?}"),
        }
    }

    fn index(text: &str, needle: &str) -> usize {
        text.find(needle)
            .unwrap_or_else(|| panic!("missing {needle} in:\n{text}"))
    }

    #[test]
    fn top_help_is_grouped_and_does_not_lead_with_linux() {
        let help = render_top_help(false);
        let colored = render_top_help(true);
        assert!(colored.contains("\x1b["), "{colored}");
        assert!(!help.contains("\x1b["), "{help}");
        let first = help.lines().find(|line| !line.trim().is_empty()).unwrap();
        assert!(first.starts_with("Profile a running process"), "{first}");
        assert!(!first.to_lowercase().starts_with("linux"), "{first}");
        assert!(help.contains("Examples:"), "{help}");
        assert!(help.contains("perfr skill install --dry-run"), "{help}");
        assert!(help.contains("perfr update --check"), "{help}");
        assert!(help.contains("--version"), "{help}");
        assert!(!help.contains("multi-machine"), "{help}");
        assert!(!help.contains("annotation"), "{help}");
        assert!(!help.contains("capture sharing"), "{help}");
        for heading in ["Recording", "Website", "Agents", "Maintenance"] {
            assert!(help.contains(heading), "missing {heading}:\n{help}");
        }
        let order = [
            "serve", "capture", "slice", "diff", "share", "login", "logout", "mcp", "skill", "doctor", "setup", "update", "version",
        ];
        let mut at = 0;
        for name in order {
            let found = index(&help, name);
            assert!(found >= at, "{name} out of order in:\n{help}");
            at = found;
        }
    }

    #[test]
    fn subcommand_help_lists_the_flags() {
        let skill = render(&["skill", "install", "--help"]);
        assert!(skill.contains("--target"), "{skill}");
        assert!(skill.contains("--project"), "{skill}");
        assert!(skill.contains("--dry-run"), "{skill}");
        assert!(skill.contains("--force"), "{skill}");
        let update = render(&["update", "--help"]);
        assert!(update.contains("--check"), "{update}");
        assert!(update.contains("--version"), "{update}");
        assert!(update.contains("perfr update\n"), "{update}");
        assert!(update.contains("exits 0"), "{update}");
        assert!(update.contains("1 when an update is available"), "{update}");
        assert!(update.contains("--yes is accepted and ignored"), "{update}");
        assert!(
            !update.contains("Replace the install without prompting"),
            "{update}"
        );
        let parsed = command()
            .try_get_matches_from(["perfr", "update", "--yes", "--check"])
            .unwrap();
        let (_, sub) = parsed.subcommand().unwrap();
        let opts = update_opts(sub);
        assert!(opts.yes);
        assert!(opts.check);
        let mcp = render(&["mcp", "--help"]);
        assert!(mcp.contains("--url"), "{mcp}");
        assert!(mcp.contains("--http"), "{mcp}");
        assert!(mcp.contains("--allow-remote"), "{mcp}");
        assert!(mcp.contains("--story-dir"), "{mcp}");
        for spelling in [&["--story-dir", "stories"][..], &["--story-dir=stories"][..]] {
            let parsed = command()
                .try_get_matches_from([&["perfr", "mcp"][..], spelling].concat())
                .unwrap();
            let (_, sub) = parsed.subcommand().unwrap();
            assert_eq!(sub.get_one::<String>("story-dir").map(String::as_str), Some("stories"));
        }
        assert!(mcp.contains("stderr"), "{mcp}");
        let share = render(&["share", "--help"]);
        for flag in ["--name", "--replace", "--unlisted", "--service", "--site", "--json", "[FILE]", "perfr login", "PERFR_TOKEN"] {
            assert!(share.contains(flag), "missing {flag}:\n{share}");
        }
        // A token is never an argument: every process on the machine reads those.
        assert!(!share.contains("--token"), "{share}");
        let parsed = command()
            .try_get_matches_from(["perfr", "share", "a.perfr.zip", "--name", "runs/a", "--replace", "--unlisted", "--json"])
            .unwrap();
        let opts = share_opts(parsed.subcommand().unwrap().1);
        assert_eq!(opts.file.as_deref(), Some("a.perfr.zip"));
        assert_eq!(opts.name.as_deref(), Some("runs/a"));
        assert!(opts.replace && opts.unlisted && opts.json);
        let bare = command().try_get_matches_from(["perfr", "share"]).unwrap();
        let opts = share_opts(bare.subcommand().unwrap().1);
        assert!(opts.file.is_none() && opts.service.is_none() && !opts.replace && !opts.unlisted && !opts.json);
        assert!(command().try_get_matches_from(["perfr", "share", "a.perfr.zip", "--service", "http://127.0.0.1:1"]).is_err());
        let login = render(&["login", "--help"]);
        assert!(login.contains("https://perfr.dev/account") && login.contains("--site"), "{login}");
        let parsed = command().try_get_matches_from(["perfr", "logout", "--site", "http://127.0.0.1:8081"]).unwrap();
        let opts = login_opts(parsed.subcommand().unwrap().1);
        assert_eq!(opts.site.as_deref(), Some("http://127.0.0.1:8081"));
        assert!(!opts.status);
        let parsed = command().try_get_matches_from(["perfr", "login", "--status"]).unwrap();
        assert!(login_opts(parsed.subcommand().unwrap().1).status);
        let setup = render(&["setup", "--help"]);
        assert!(setup.contains("--check"), "{setup}");
        assert!(setup.contains("--persist"), "{setup}");
        assert!(setup.contains("--uprobes"), "{setup}");
        let flags = |args: &[&str]| {
            let parsed = command().try_get_matches_from(args).unwrap();
            let (_, sub) = parsed.subcommand().unwrap();
            let opts = setup_opts(sub);
            (opts.yes, opts.uprobes)
        };
        assert_eq!(flags(&["perfr", "setup", "--yes"]), (true, false));
        assert_eq!(flags(&["perfr", "setup", "--yes", "--uprobes"]), (true, true));
    }

    #[test]
    fn every_serving_form_binds_loopback_unless_a_host_is_given() {
        assert_eq!(bind_host(None), "127.0.0.1");
        assert_eq!(bind_host(Some("0.0.0.0")), "0.0.0.0");
        assert_eq!(bind_host(Some("192.168.1.20")), "192.168.1.20");
        // What `perfr serve --help` says is what happens.
        let help = render(&["serve", "--help"]);
        assert!(help.contains(&format!("[default: {}]", bind_host(None))), "{help}");
        assert!(!help.contains("0.0.0.0 when --host is omitted"), "{help}");
    }

    #[test]
    fn a_link_between_machines_on_a_loopback_bind_says_what_cannot_reach_it() {
        for host in ["127.0.0.1", "127.0.0.2", "::1"] {
            let notice = loopback_link_notice(host, true).unwrap_or_else(|| panic!("{host}: no notice"));
            assert!(notice.contains("--host"), "{notice}");
            assert!(notice.contains(host), "{notice}");
            assert!(!notice.contains('\n'), "one line: {notice}");
            // Nothing to say when no link was asked for.
            assert_eq!(loopback_link_notice(host, false), None);
        }
        for host in ["0.0.0.0", "192.168.1.20", "::"] {
            assert_eq!(loopback_link_notice(host, true), None, "{host}");
        }
    }

    #[test]
    fn legacy_flags_stay_out_of_the_subcommand_parser() {
        assert!(matches!(front(&[]), Front::Legacy));
        assert!(matches!(
            front(&["--pid".into(), "1".into()]),
            Front::Legacy
        ));
        match front(&[
            "serve".into(),
            "--port".into(),
            "9".into(),
            "--no-preflight".into(),
        ]) {
            Front::Serve(opts) => {
                assert_eq!(opts.port, Some(9));
                assert!(opts.no_preflight);
                assert!(opts.host.is_none());
            }
            other => panic!("expected serve, got {other:?}"),
        }
    }

    #[test]
    fn version_line_matches_the_viewer_stamp() {
        let line = crate::build_info::version_line();
        assert_eq!(
            line,
            perfr_build_info::format_version_line(
                perfr_build_info::package_version(),
                perfr_build_info::git_hash(),
                perfr_build_info::build_date(),
                perfr_build_info::release_tag(),
            )
        );
        assert!(line.starts_with("perfr "), "{line}");
        assert!(line.contains(perfr_build_info::git_hash()), "{line}");
        assert!(line.contains(perfr_build_info::build_date()), "{line}");
        if perfr_build_info::release_tag().is_empty() {
            assert!(line.contains(&format!("dev+{}", perfr_build_info::git_hash())), "{line}");
        } else {
            assert!(line.contains(perfr_build_info::package_version()), "{line}");
            assert!(line.contains(perfr_build_info::release_tag()), "{line}");
        }
    }
}
