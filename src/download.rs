//! `download`: downloads the canister modules listed in the hashes file.
//!
//! Each module is fetched from one of the subnets that have it, as the
//! `software.wasm` of the canister recorded in the hashes file, and stored as
//! `<module_hash>.wasm`. All subnets are downloaded from in parallel, each
//! starting with its smallest modules.
//!
//! Checkpoints are short-lived, canister directories are not: every attempt
//! reads from the checkpoint that is the latest one at that time. A module
//! that is still missing after all attempts (for example because its canister
//! was deleted) is counted as missed and reported.

use crate::common::{
    CHECKPOINTS_DIR, Connections, Module, Node, RETRY_DELAY, SshArgs, announce,
    read_modules, read_nodes,
};
use anyhow::{Context, Result, anyhow, bail};
use indicatif::{HumanBytes, ProgressBar, ProgressStyle};
use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::io::{Read, Write as _};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(clap::Args)]
pub struct Args {
    /// Nodes file written by the `nodes` subcommand.
    #[arg(long, default_value = "nodes.tsv")]
    nodes: PathBuf,
    /// Hashes file written by the `hashes` subcommand.
    #[arg(long, default_value = "hashes.tsv")]
    hashes: PathBuf,
    /// Directory to download the modules to, as `<module_hash>.wasm`. Modules
    /// that are already there are not downloaded again.
    #[arg(long, default_value = "modules")]
    out: PathBuf,
    /// Only download chunk K of M, written as `K/M` with K from 1 to M. The
    /// modules are dealt out to the chunks in order of size, so that all
    /// chunks have about the same number of modules and the same total size.
    #[arg(long, value_parser = parse_chunk)]
    chunk: Option<(usize, usize)>,
    /// Number of attempts per subnet, a few seconds apart, to get the modules
    /// that were not found before.
    #[arg(long, default_value_t = 4)]
    attempts: u32,
    #[command(flatten)]
    ssh: SshArgs,
}

fn parse_chunk(value: &str) -> Result<(usize, usize), String> {
    let parsed = value
        .split_once('/')
        .and_then(|(k, m)| Some((k.parse().ok()?, m.parse().ok()?)));
    match parsed {
        Some((k, m)) if 1 <= k && k <= m => Ok((k, m)),
        _ => Err("expected K/M with 1 <= K <= M, for example 2/8".to_string()),
    }
}

/// Changes to the latest checkpoint and prints a tar archive of the files
/// whose names follow the script. Files that do not exist are left out.
const REMOTE_SCRIPT: &str = r#"
set -uo pipefail
cd CHECKPOINTS_DIR || exit 1
checkpoint=$(ls | sort | tail -n 1)
cd "$checkpoint/canister_states" || exit 1
tar --create --file=- --no-recursion --ignore-failed-read --files-from=- 2>/dev/null <<'END_OF_FILES'
"#;

/// A module to download from a given subnet.
struct Job<'a> {
    module: &'a Module,
    canister_dir: &'a str,
}

struct Progress {
    bar: ProgressBar,
    downloaded: AtomicU64,
    missed: AtomicU64,
    total: u64,
}

impl Progress {
    fn update_message(&self) {
        self.bar.set_message(format!(
            "{}/{} modules, {} missed",
            self.downloaded.load(Ordering::Relaxed),
            self.total,
            self.missed.load(Ordering::Relaxed)
        ));
    }
}

pub fn run(args: Args) -> Result<()> {
    announce(
        &[(&args.nodes, "nodes file"), (&args.hashes, "hashes file")],
        &[
            (&args.out, "modules directory: one <module_hash>.wasm per module; added to"),
            (&args.ssh.known_hosts, "ssh host keys of the nodes; added to"),
            (&args.ssh.ssh_sockets, "directory for ssh control sockets; emptied at the end"),
        ],
    );
    let nodes = read_nodes(&args.nodes)?;
    let mut modules = read_modules(&args.hashes)?;
    if let Some((k, m)) = args.chunk {
        let mut index = 0;
        modules.retain(|_| {
            index += 1;
            (index - 1) % m == k - 1
        });
    }
    let selected = modules.len();
    let selected_bytes: u64 = modules.iter().map(|module| module.size).sum();
    std::fs::create_dir_all(&args.out)
        .with_context(|| format!("creating {}", args.out.display()))?;

    modules.retain(|module| !module_path(&args.out, &module.hash).exists());
    let present = selected - modules.len();
    let bytes: u64 = modules.iter().map(|module| module.size).sum();
    eprintln!(
        "{selected} modules ({}) selected{}; {present} are already in {}, {} ({}) to download",
        HumanBytes(selected_bytes),
        args.chunk
            .map(|(k, m)| format!(" as chunk {k} of {m}"))
            .unwrap_or_default(),
        args.out.display(),
        modules.len(),
        HumanBytes(bytes)
    );
    if modules.is_empty() {
        return Ok(());
    }

    // Assign each module to one of its subnets, the one with the fewest bytes
    // assigned so far, so that the load is spread over the subnets.
    let node_by_subnet: HashMap<&str, &Node> =
        nodes.iter().map(|node| (node.subnet_id.as_str(), node)).collect();
    let mut jobs: BTreeMap<&str, Vec<Job>> = BTreeMap::new();
    let mut assigned_bytes: HashMap<&str, u64> = HashMap::new();
    let mut unreachable: Vec<&Module> = Vec::new();
    for module in &modules {
        let location = module
            .locations
            .iter()
            .filter(|(subnet_id, _)| node_by_subnet.contains_key(subnet_id.as_str()))
            .min_by_key(|(subnet_id, _)| assigned_bytes.get(subnet_id.as_str()).copied());
        let Some((subnet_id, canister_dir)) = location else {
            unreachable.push(module);
            continue;
        };
        *assigned_bytes.entry(subnet_id).or_default() += module.size;
        jobs.entry(subnet_id).or_default().push(Job { module, canister_dir });
    }
    if !unreachable.is_empty() {
        eprintln!(
            "{} modules are only on subnets that are not in {}",
            unreachable.len(),
            args.nodes.display()
        );
    }

    let used_nodes: Vec<Node> = jobs.keys().map(|subnet_id| node_by_subnet[subnet_id].clone()).collect();
    let connections = Connections::open(&args.ssh, &used_nodes)?;

    let progress = Progress {
        bar: ProgressBar::new(bytes).with_style(
            ProgressStyle::with_template(
                "{bar:40} {bytes}/{total_bytes} {binary_bytes_per_sec}, {msg} ({elapsed}, eta {eta})",
            )
            .expect("valid template"),
        ),
        downloaded: AtomicU64::new(0),
        missed: AtomicU64::new(unreachable.len() as u64),
        total: modules.len() as u64,
    };
    progress.update_message();

    // The modules that could not be downloaded, per subnet.
    let missed_per_subnet: Vec<Vec<&Module>> = std::thread::scope(|scope| {
        let handles: Vec<_> = jobs
            .iter()
            .map(|(subnet_id, jobs)| {
                let (args, connections, progress) = (&args, &connections, &progress);
                let node = node_by_subnet[subnet_id];
                scope.spawn(move || download_subnet(node, jobs, args, connections, progress))
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().expect("subnet thread panicked"))
            .collect()
    });
    progress.bar.finish();
    drop(connections);

    let mut missed: Vec<&Module> = unreachable;
    missed.extend(missed_per_subnet.into_iter().flatten());

    let missed_bytes: u64 = missed.iter().map(|module| module.size).sum();
    eprintln!(
        "downloaded {} of {} modules to {}",
        progress.downloaded.load(Ordering::Relaxed),
        modules.len(),
        args.out.display()
    );
    eprintln!(
        "missed {} of {} modules ({:.2}%, {})",
        missed.len(),
        modules.len(),
        100.0 * missed.len() as f64 / modules.len() as f64,
        HumanBytes(missed_bytes),
    );
    Ok(())
}

fn module_path(out: &Path, hash: &str) -> PathBuf {
    out.join(format!("{hash}.wasm"))
}

/// Downloads the modules from one subnet and returns those that it could not
/// get.
fn download_subnet<'a>(
    node: &Node,
    jobs: &[Job<'a>],
    args: &Args,
    connections: &Connections,
    progress: &Progress,
) -> Vec<&'a Module> {
    // Still to download, in order of size.
    let mut pending: Vec<&Job> = jobs.iter().collect();
    for attempt in 0..args.attempts.max(1) {
        if pending.is_empty() {
            break;
        }
        if attempt > 0 {
            // The checkpoint was probably removed in the meantime: the next
            // attempt reads the checkpoint that is the latest one by then.
            std::thread::sleep(RETRY_DELAY);
        }
        let mut received: HashMap<&str, ()> = HashMap::new();
        let result = fetch(node, &pending, &args.out, connections, progress, &mut |dir| {
            received.insert(dir, ());
        });
        if let Err(e) = result {
            progress.bar.suspend(|| {
                eprintln!("{}: attempt {} ended early: {e:#}", node.subnet_id, attempt + 1)
            });
        }
        pending.retain(|job| !received.contains_key(job.canister_dir));
    }
    for job in &pending {
        // The bar counts bytes: do not leave it short of the total.
        progress.bar.inc(job.module.size);
    }
    progress.missed.fetch_add(pending.len() as u64, Ordering::Relaxed);
    progress.update_message();
    pending.iter().map(|job| job.module).collect()
}

/// Makes one attempt to download the given modules from the latest checkpoint
/// of the node and calls `on_received` with the canister directory of each
/// module that arrived.
fn fetch<'a>(
    node: &Node,
    jobs: &[&'a Job],
    out: &Path,
    connections: &Connections,
    progress: &Progress,
    on_received: &mut dyn FnMut(&'a str),
) -> Result<()> {
    let job_by_dir: HashMap<&str, &Job> = jobs.iter().map(|job| (job.canister_dir, *job)).collect();
    let mut script = REMOTE_SCRIPT.replace("CHECKPOINTS_DIR", CHECKPOINTS_DIR);
    for job in jobs {
        writeln!(script, "{}/software.wasm", job.canister_dir)?;
    }
    script.push_str("END_OF_FILES\nexit 0\n");

    let mut child = connections
        .bash(&node.ip)?
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("starting ssh")?;
    let mut stdin = child.stdin.take().expect("piped");
    let stdin_writer = std::thread::spawn(move || stdin.write_all(script.as_bytes()));
    let mut stderr = child.stderr.take().expect("piped");
    let stderr_reader = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = stderr.read_to_string(&mut text);
        text
    });

    let stream = child.stdout.take().expect("piped");
    let received = receive(stream, &job_by_dir, out, progress, on_received);
    if received.is_err() {
        let _ = child.kill();
    }
    let status = child.wait()?;
    let _ = stdin_writer.join();
    let stderr = stderr_reader.join().expect("stderr thread panicked");
    received?;
    if !status.success() {
        return Err(anyhow!("ssh: {status}: {}", stderr.trim()));
    }
    Ok(())
}

fn receive<'a>(
    stream: impl Read,
    job_by_dir: &HashMap<&str, &'a Job>,
    out: &Path,
    progress: &Progress,
    on_received: &mut dyn FnMut(&'a str),
) -> Result<()> {
    let mut buffer = vec![0; 1 << 16];
    for entry in tar::Archive::new(stream).entries()? {
        let mut entry = entry?;
        let path = entry.path()?.into_owned();
        let job = path
            .parent()
            .and_then(|dir| dir.to_str())
            .and_then(|dir| job_by_dir.get(dir))
            .with_context(|| format!("unexpected file in the archive: {}", path.display()))?;

        // Written under another name first, so that an interrupted download
        // does not leave a truncated module behind.
        let target = module_path(out, &job.module.hash);
        let partial = target.with_extension("wasm.part");
        let mut file = std::fs::File::create(&partial)
            .with_context(|| format!("creating {}", partial.display()))?;
        let mut size = 0;
        loop {
            let n = entry.read(&mut buffer)?;
            if n == 0 {
                break;
            }
            file.write_all(&buffer[..n])?;
            size += n as u64;
            // Count at most the expected size, to keep the bar consistent.
            progress.bar.inc((n as u64).min(job.module.size.saturating_sub(size - n as u64)));
        }
        if size != entry.header().size()? {
            bail!("{}: truncated", path.display());
        }
        drop(file);
        std::fs::rename(&partial, &target)?;
        progress.bar.inc(job.module.size.saturating_sub(size));
        progress.downloaded.fetch_add(1, Ordering::Relaxed);
        progress.update_message();
        on_received(job.canister_dir);
    }
    Ok(())
}
