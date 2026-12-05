//! # Youki
//! Container Runtime written in Rust, inspired by [railcar](https://github.com/oracle/railcar)
//! This crate provides a container runtime which can be used by a high-level container runtime to run containers.
mod commands;
mod observability;
mod rootpath;
mod selfexec;
mod workload;

use std::ffi::OsString;

use anyhow::Result;
use clap::{Arg, ArgAction, Args, Command, CommandFactory, Parser, Subcommand};
use libcontainer::syscall::syscall::create_syscall;
use liboci_cli::{CommonCmd, GlobalOpts, StandardCmd};

use crate::commands::info;

// Additional options that are not defined in OCI runtime-spec, but are used by Youki.
#[derive(Args, Debug)]
struct YoukiExtendOpts {
    /// Enable logging to systemd-journald
    #[arg(long)]
    pub systemd_log: bool,
    /// set the log level (default is 'error')
    #[arg(long)]
    pub log_level: Option<String>,
}

// High-level commandline option definition
// This takes global options as well as individual commands as specified in [OCI runtime-spec](https://github.com/opencontainers/runtime-spec/blob/master/runtime.md)
// Also check [runc commandline documentation](https://github.com/opencontainers/runc/blob/master/man/runc.8.md) for more explanation
#[derive(Parser, Debug)]
#[command(author = env!("CARGO_PKG_AUTHORS"))]
#[command(version, disable_version_flag = true)]
struct Opts {
    #[command(flatten)]
    global: GlobalOpts,

    #[command(flatten)]
    youki_extend: YoukiExtendOpts,

    #[command(subcommand)]
    subcmd: Option<YoukiSubCommand>,

    /// Display youki version and commit hash
    #[arg(short, long)]
    version: bool,
}

// Subcommands accepted by Youki, confirming with [OCI runtime-spec](https://github.com/opencontainers/runtime-spec/blob/master/runtime.md)
// Also for a short information, check [runc commandline documentation](https://github.com/opencontainers/runc/blob/master/man/runc.8.md)
#[derive(Subcommand, Debug)]
enum YoukiSubCommand {
    // Standard and common commands handled by the liboci_cli crate
    #[command(flatten)]
    Standard(Box<liboci_cli::StandardCmd>),
    #[command(flatten)]
    Common(Box<liboci_cli::CommonCmd>),

    // Youki specific extensions
    Info(info::Info),
    Completion(commands::completion::Completion),
}

/// This is the entry point in the container runtime. The binary is run by a high-level container runtime,
/// with various flags passed. This parses the flags, creates and manages appropriate resources.
fn main() -> Result<()> {
    // A malicious container can gain access to the host machine by modifying youki's host
    // binary and infect it with malicious code. This vulnerability was first discovered
    // in runc and was assigned as CVE-2019-5736, but it also affects youki.
    //
    // The fix is to re-execute youki from a view of the binary that cannot be written to.
    // Because the final step is re-execution, this needs to be done at the beginning of this
    // process. The container reaches the binary through a youki process inside it, so the
    // commands that start none skip it. runc draws the same line: it protects only `runc init`.
    //
    // Ref: https://github.com/opencontainers/runc/commit/0a8e4117e7f715d5fbeef398405813ce8e88558b
    // Ref: https://github.com/lxc/lxc/commit/6400238d08cdf1ca20d49bafb85f4e224348bf9d
    if starts_container_process(std::env::args_os()) {
        selfexec::ensure_protected()?;
    }

    let opts = Opts::parse();
    if opts.version {
        info::print_youki();
        return Ok(());
    }

    let mut app = Opts::command();
    let syscall = create_syscall();

    observability::init(&opts).map_err(|err| {
        eprintln!("failed to initialize observability: {}", err);
        err
    })?;

    tracing::debug!(
        "started by user {} with {:?}",
        syscall.get_euid(),
        std::env::args_os()
    );

    let log_to_file = opts.global.log.is_some();
    let root_path = rootpath::determine(opts.global.root, &*syscall)?;
    let systemd_cgroup = opts.global.systemd_cgroup;

    let cmd_result = match opts.subcmd {
        Some(YoukiSubCommand::Standard(cmd)) => match *cmd {
            StandardCmd::Create(create) => {
                commands::create::create(create, root_path, systemd_cgroup)
            }
            StandardCmd::Start(start) => commands::start::start(start, root_path),
            StandardCmd::Kill(kill) => commands::kill::kill(kill, root_path),
            StandardCmd::Delete(delete) => commands::delete::delete(delete, root_path),
            StandardCmd::State(state) => commands::state::state(state, root_path),
        },
        Some(YoukiSubCommand::Common(cmd)) => match *cmd {
            CommonCmd::Checkpointt(checkpoint) => {
                commands::checkpoint::checkpoint(checkpoint, root_path)
            }
            CommonCmd::Events(events) => commands::events::events(events, root_path),
            CommonCmd::Exec(exec) => match commands::exec::exec(exec, root_path) {
                Ok(exit_code) => std::process::exit(exit_code),
                Err(e) => {
                    report_error(&e, log_to_file);
                    std::process::exit(-1);
                }
            },
            CommonCmd::Features(features) => commands::features::features(features),
            CommonCmd::List(list) => commands::list::list(list, root_path),
            CommonCmd::Pause(pause) => commands::pause::pause(pause, root_path),
            CommonCmd::Ps(ps) => commands::ps::ps(ps, root_path),
            CommonCmd::Resume(resume) => commands::resume::resume(resume, root_path),
            CommonCmd::Run(run) => match commands::run::run(run, root_path, systemd_cgroup) {
                Ok(exit_code) => std::process::exit(exit_code),
                Err(e) => {
                    report_error(&e, log_to_file);
                    std::process::exit(-1);
                }
            },
            CommonCmd::Spec(spec) => commands::spec_json::spec(spec, &*syscall),
            CommonCmd::Update(update) => commands::update::update(update, root_path),
        },

        Some(YoukiSubCommand::Info(info)) => commands::info::info(info),
        Some(YoukiSubCommand::Completion(completion)) => {
            commands::completion::completion(completion, &mut app)
        }
        None => app
            .print_help()
            .map_err(|e| anyhow::anyhow!("failed to print help: {e}")),
    };

    if let Err(ref e) = cmd_result {
        tracing::error!("error in executing command: {:?}", e);
    }
    cmd_result
}

/// Subcommands that start no process inside a container.
const NO_CONTAINER_PROCESS: &[&str] = &[
    "checkpointt",
    "completion",
    "delete",
    "events",
    "features",
    "info",
    "kill",
    "list",
    "pause",
    "ps",
    "resume",
    "spec",
    "start",
    "state",
    "update",
];

/// Whether the command line may start a process inside a container. Such a
/// process runs youki's code until it executes the container's command.
///
/// This reads only the global options and the subcommand's name. Building the
/// options of every subcommand, as `Opts::parse` does, would make `create`,
/// `run` and `exec` pay for it twice, once before the re-exec. An unknown
/// subcommand and a command line that does not parse count as starting one.
fn starts_container_process(args: impl IntoIterator<Item = OsString>) -> bool {
    let command = YoukiExtendOpts::augment_args(GlobalOpts::augment_args(Command::new("youki")))
        .arg(
            Arg::new("version")
                .short('v')
                .long("version")
                .action(ArgAction::SetTrue),
        )
        .allow_external_subcommands(true);
    match command.try_get_matches_from(args) {
        Ok(matches) => matches
            .subcommand_name()
            .is_some_and(|name| !NO_CONTAINER_PROCESS.contains(&name)),
        Err(_) => true,
    }
}

/// Logs the error, and also prints it to stderr when the log goes to a file
/// (`--log`), as runc and crun do. Without `--log` the log is already stderr.
fn report_error(e: &anyhow::Error, log_to_file: bool) {
    tracing::error!("error in executing command: {:?}", e);
    if log_to_file {
        eprintln!("Error: {e:?}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn protects(args: &[&str]) -> bool {
        starts_container_process(args.iter().map(OsString::from))
    }

    #[test]
    fn protects_commands_that_start_a_container_process() {
        assert!(protects(&["youki", "create", "-b", "bundle", "id"]));
        assert!(protects(&["youki", "--root", "start", "create", "id"]));
        assert!(protects(&["youki", "--log-level", "debug", "run", "id"]));
        assert!(protects(&["youki", "exec", "id", "true"]));
        assert!(protects(&["youki", "no-such-command"]));
        assert!(protects(&["youki", "--no-such-option", "start", "id"]));
    }

    #[test]
    fn skips_commands_that_start_no_container_process() {
        assert!(!protects(&["youki", "--version"]));
        assert!(!protects(&["youki", "--root", "create", "start", "id"]));
        assert!(!protects(&["youki", "state", "id"]));
        assert!(!protects(&["youki", "kill", "id", "KILL"]));
        assert!(!protects(&["youki", "delete", "-f", "id"]));
        assert!(!protects(&["youki", "list"]));
    }

    #[test]
    fn every_subcommand_is_decided() {
        for subcommand in Opts::command().get_subcommands() {
            let name = subcommand.get_name();
            let starts = matches!(name, "create" | "run" | "exec");
            assert_eq!(
                NO_CONTAINER_PROCESS.contains(&name),
                !starts,
                "decide whether `{name}` starts a process inside a container"
            );
        }
    }
}
