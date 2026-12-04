//! Checks whether changes to canister limits break canister modules that are
//! installed on mainnet. See ../outline.md.

mod check;
mod common;
mod download;
mod hashes;
mod nodes;

use clap::{Parser, Subcommand};

/// Checks whether a change to what canisters are allowed to do breaks the
/// validation or compilation of canister modules installed on mainnet.
///
/// The subcommands are meant to be run in this order: nodes, hashes, download,
/// check. Each one reads the files that the previous ones wrote. All default
/// file names are relative to the current directory.
///
/// Every subcommand first prints which files it reads and which ones it writes.
/// Every file that is written starts with a header line that begins with `#`
/// and describes the columns.
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Find one DFINITY-owned replica node per mainnet subnet.
    ///
    /// Takes all replica nodes from the public dashboard API and asks each
    /// node's orchestrator dashboard (http, port 7070) for its admin ssh keys.
    /// A node with at least one admin key is a DFINITY node. Uses no ssh.
    ///
    /// Input files: none.
    ///
    /// Result files: the nodes file (--out, default nodes.tsv), overwritten.
    /// One line per subnet: node id, IP address and subnet id, separated by
    /// tabs.
    ///
    /// Side-effect files: none.
    #[command(verbatim_doc_comment)]
    Nodes(nodes::Args),

    /// Collect the hashes and sizes of all installed canister modules.
    ///
    /// Logs in to each node of the nodes file (one after another, one touch of
    /// the hardware token each), then reads from all of them in parallel: the
    /// canister.pbuf of every canister in the latest checkpoint, which holds
    /// the module hash, and the size of every software.wasm. Nothing is
    /// written or changed on the nodes. The ssh connections are closed before
    /// the command exits.
    ///
    /// Input files: the nodes file (--nodes, default nodes.tsv).
    ///
    /// Result files: the hashes file (--out, default hashes.tsv), overwritten.
    /// One line per unique module, sorted by size: module hash, size in bytes
    /// and a comma-separated list of subnet_id:canister_dir, separated by
    /// tabs. canister_dir is the directory of one canister on that subnet
    /// that has the module.
    ///
    /// Side-effect files:
    ///   - known_hosts (--known-hosts): ssh host keys of the nodes, added on
    ///     first contact and checked afterwards. Kept.
    ///   - ssh_sockets/ (--ssh-sockets): control sockets of the ssh
    ///     connections. Emptied when the command exits; the empty directory
    ///     stays.
    #[command(verbatim_doc_comment)]
    Hashes(hashes::Args),

    /// Download the modules listed in the hashes file.
    ///
    /// Logs in to the nodes like `hashes`, then downloads from all subnets in
    /// parallel, each starting with its smallest modules. A module is read as
    /// the software.wasm of the canister recorded in the hashes file, from the
    /// checkpoint that is the latest one at that time; the files are not
    /// verified. Modules that cannot be found after a few attempts (for
    /// example because the canister was deleted) are counted as missed; their
    /// number and percentage are printed at the end.
    ///
    /// Input files:
    ///   - the nodes file (--nodes, default nodes.tsv);
    ///   - the hashes file (--hashes, default hashes.tsv).
    ///
    /// Result files:
    ///   - the modules directory (--out, default modules/): one file
    ///     <module_hash>.wasm per module. Modules that are already there are
    ///     kept and not downloaded again, so a second run only fetches what
    ///     is missing.
    ///
    /// Side-effect files:
    ///   - <module_hash>.wasm.part in the modules directory while a module is
    ///     being written; one may be left behind if the command is killed,
    ///     and is overwritten by the next run.
    ///   - known_hosts and ssh_sockets/, as for `hashes`.
    #[command(verbatim_doc_comment)]
    Download(download::Args),

    /// Validate and compile the downloaded modules like the IC would.
    ///
    /// Checks one module at a time, smallest first, with the ic-embedders code
    /// of the ic checkout in ../ic that this tool was built against: validation and
    /// instrumentation, then Wasmtime compilation. To test a change, edit the
    /// ic checkout, rebuild this tool and run `check --fresh`. Uses no ssh.
    ///
    /// A run resumes where the previous one stopped, unless --fresh is given.
    /// A panic is caught and reported as the failure of that module. A module
    /// that kills the process (stack overflow, segmentation fault, kill -9) is
    /// reported as crashed by the next run and not tried again. A module that
    /// was being checked when Ctrl-C was pressed is checked again.
    ///
    /// Input files:
    ///   - the modules directory (--modules, default modules/): every
    ///     <module_hash>.wasm in it is checked;
    ///   - the hashes file (--hashes, default hashes.tsv): only to look up the
    ///     subnets of a module.
    ///
    /// Result files (appended to when resuming, deleted first with --fresh):
    ///   - the failures file (--failures, default failures.tsv): one segment
    ///     per failing module, none for modules that pass. A segment starts
    ///     with a line "module hash, subnet ids, error" separated by tabs;
    ///     further lines of the error (a stack trace, for example) follow,
    ///     each indented with a tab. So every line that starts with neither a
    ///     tab nor # (the header line) starts a new module.
    ///   - the timings file (--timings, default timings.tsv): one line per
    ///     checked module: module hash, validation time and compilation time
    ///     in seconds, separated by tabs. The validation time includes
    ///     unzipping and instrumentation. A time is "-" if that step was not
    ///     reached or did not return.
    ///
    /// Side-effect files:
    ///   - check_progress.tsv in the modules directory: which modules were
    ///     started, finished or interrupted. It is what a resumed run goes by;
    ///     --fresh deletes it.
    #[command(verbatim_doc_comment)]
    Check(check::Args),
}

fn main() -> anyhow::Result<()> {
    match Cli::parse().command {
        Command::Nodes(args) => nodes::run(args),
        Command::Hashes(args) => hashes::run(args),
        Command::Download(args) => download::run(args),
        Command::Check(args) => check::run(args),
    }
}
