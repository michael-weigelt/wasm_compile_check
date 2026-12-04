//! `hashes`: collects the hashes of all canister modules installed on mainnet.
//!
//! For each subnet, one node is asked over ssh for the `canister.pbuf` files
//! of its latest checkpoint (as a tar stream) and for the sizes of the
//! `software.wasm` files. The module hash of a canister is the `binary_hash`
//! of the execution state in its `canister.pbuf`; nothing is hashed here.

use crate::common::{
    CHECKPOINTS_DIR, Connections, HASHES_HEADER, Node, RETRY_DELAY, SshArgs, announce, read_nodes,
};
use anyhow::{Context, Result, anyhow, bail};
use ic_protobuf::state::canister_state_bits::v1::CanisterStateBits;
use indicatif::{HumanBytes, ProgressBar, ProgressStyle};
use prost::Message;
use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Read, Write as _};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

#[derive(clap::Args)]
pub struct Args {
    /// Nodes file written by the `nodes` subcommand.
    #[arg(long, default_value = "nodes.tsv")]
    nodes: PathBuf,
    /// Output file, sorted by module size. Each line has the module hash, the
    /// module size in bytes and a comma-separated list of
    /// `subnet_id:canister_dir`, separated by tabs. `canister_dir` is the
    /// directory name of one canister on that subnet that has the module.
    #[arg(long, default_value = "hashes.tsv")]
    out: PathBuf,
    /// Number of attempts per subnet, a few seconds apart. Each attempt reads
    /// the checkpoint that is the latest one at that time.
    #[arg(long, default_value_t = 3)]
    attempts: u32,
    #[command(flatten)]
    ssh: SshArgs,
}

/// Prints the name of the latest checkpoint, then a line with size and
/// directory for each `software.wasm`, then an empty line, and then a tar
/// archive of all `canister.pbuf` files.
const REMOTE_SCRIPT: &str = r#"
set -euo pipefail
cd CHECKPOINTS_DIR
checkpoint=$(ls | sort | tail -n 1)
cd "$checkpoint/canister_states"
echo "$checkpoint"
find . -mindepth 2 -maxdepth 2 -name software.wasm -printf '%s %h\n'
echo
find . -mindepth 2 -maxdepth 2 -name canister.pbuf -print0 \
    | tar --create --file=- --null --no-recursion --files-from=-
"#;

type Hash = [u8; 32];

/// The modules found on one subnet.
struct SubnetModules {
    checkpoint: String,
    canisters: u64,
    /// Module hash to module size and the directory of one canister with it.
    modules: HashMap<Hash, (u64, String)>,
}

#[derive(Default)]
struct Counters {
    canisters: AtomicU64,
    subnets_done: AtomicU64,
}

pub fn run(args: Args) -> Result<()> {
    announce(
        &[(&args.nodes, "nodes file")],
        &[
            (&args.out, "hashes file: hash, size and locations of every module; overwritten"),
            (&args.ssh.known_hosts, "ssh host keys of the nodes; added to"),
            (&args.ssh.ssh_sockets, "directory for ssh control sockets; emptied at the end"),
        ],
    );
    let nodes = read_nodes(&args.nodes)?;
    let connections = Connections::open(&args.ssh, &nodes)?;
    let counters = Counters::default();
    let bar = ProgressBar::new(nodes.len() as u64).with_style(
        ProgressStyle::with_template("{bar:40} {pos}/{len} subnets, {msg} ({elapsed})")
            .expect("valid template"),
    );

    let results: Vec<Result<SubnetModules>> = std::thread::scope(|scope| {
        let handles: Vec<_> = nodes
            .iter()
            .map(|node| {
                let (args, counters, connections) = (&args, &counters, &connections);
                scope.spawn(move || {
                    let result = fetch_with_retries(node, connections, args, counters);
                    counters.subnets_done.fetch_add(1, Ordering::Relaxed);
                    result
                })
            })
            .collect();
        while handles.iter().any(|handle| !handle.is_finished()) {
            bar.set_position(counters.subnets_done.load(Ordering::Relaxed));
            bar.set_message(format!(
                "{} canisters read",
                counters.canisters.load(Ordering::Relaxed)
            ));
            std::thread::sleep(Duration::from_millis(200));
        }
        handles
            .into_iter()
            .map(|handle| handle.join().expect("subnet thread panicked"))
            .collect()
    });
    bar.finish_and_clear();
    drop(connections);

    // Module hash to module size and the subnets (with a canister) that have it.
    let mut merged: BTreeMap<Hash, (u64, BTreeMap<&str, String>)> = BTreeMap::new();
    let mut failed = 0;
    for (node, result) in nodes.iter().zip(results) {
        match result {
            Ok(subnet) => {
                let size: u64 = subnet.modules.values().map(|(size, _)| size).sum();
                eprintln!(
                    "{}: checkpoint {}, {} canisters, {} unique modules, {}",
                    node.subnet_id,
                    subnet.checkpoint,
                    subnet.canisters,
                    subnet.modules.len(),
                    HumanBytes(size)
                );
                for (hash, (size, canister_dir)) in subnet.modules {
                    let entry = merged.entry(hash).or_insert((size, BTreeMap::new()));
                    if entry.0 != size {
                        bail!(
                            "module {} has size {} and {} on different subnets",
                            hex::encode(hash),
                            entry.0,
                            size
                        );
                    }
                    entry.1.insert(&node.subnet_id, canister_dir);
                }
            }
            Err(e) => {
                failed += 1;
                eprintln!(
                    "{}: FAILED (node {} at {}): {e:#}",
                    node.subnet_id, node.node_id, node.ip
                );
            }
        }
    }

    let mut lines: Vec<(u64, Hash, String)> = merged
        .into_iter()
        .map(|(hash, (size, subnets))| {
            let locations: Vec<String> = subnets
                .into_iter()
                .map(|(subnet_id, canister_dir)| format!("{subnet_id}:{canister_dir}"))
                .collect();
            (size, hash, locations.join(","))
        })
        .collect();
    lines.sort();
    let mut out = HASHES_HEADER.to_string();
    for (size, hash, locations) in &lines {
        writeln!(out, "{}\t{size}\t{locations}", hex::encode(hash))?;
    }
    std::fs::write(&args.out, out).with_context(|| format!("writing {}", args.out.display()))?;

    let total: u64 = lines.iter().map(|(size, _, _)| size).sum();
    eprintln!(
        "{} unique module hashes with a total size of {} ({total} bytes) written to {}",
        lines.len(),
        HumanBytes(total),
        args.out.display()
    );
    if failed > 0 {
        bail!("{failed} of {} subnets failed and are missing in the output", nodes.len());
    }
    Ok(())
}

fn fetch_with_retries(
    node: &Node,
    connections: &Connections,
    args: &Args,
    counters: &Counters,
) -> Result<SubnetModules> {
    let mut last_error = None;
    for attempt in 0..args.attempts.max(1) {
        if attempt > 0 {
            // The checkpoint was probably removed while it was read: the next
            // attempt reads the checkpoint that is the latest one by then.
            std::thread::sleep(RETRY_DELAY);
        }
        let mut canisters = 0;
        let result = fetch(node, connections, &mut || {
            canisters += 1;
            counters.canisters.fetch_add(1, Ordering::Relaxed);
        });
        match result {
            Ok(subnet) => return Ok(subnet),
            Err(e) => {
                // Do not count the canisters of the failed attempt twice.
                counters.canisters.fetch_sub(canisters, Ordering::Relaxed);
                last_error = Some(e);
            }
        }
    }
    Err(last_error.expect("at least one attempt"))
}

fn fetch(
    node: &Node,
    connections: &Connections,
    on_canister: &mut dyn FnMut(),
) -> Result<SubnetModules> {
    let mut child = connections
        .bash(&node.ip)?
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("starting ssh")?;
    let script = REMOTE_SCRIPT.replace("CHECKPOINTS_DIR", CHECKPOINTS_DIR);
    child.stdin.take().expect("piped").write_all(script.as_bytes())?;
    let mut stderr = child.stderr.take().expect("piped");
    let stderr_reader = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = stderr.read_to_string(&mut text);
        text
    });

    let parsed = parse_stream(BufReader::new(child.stdout.take().expect("piped")), on_canister);
    let status = child.wait()?;
    let stderr = stderr_reader.join().expect("stderr thread panicked");
    if !status.success() {
        // The checkpoint may have been removed while it was read, for example.
        return Err(anyhow!("ssh: {status}: {}", stderr.trim()));
    }
    parsed
}

fn parse_stream(mut stream: impl BufRead, on_canister: &mut dyn FnMut()) -> Result<SubnetModules> {
    let mut checkpoint = String::new();
    stream.read_line(&mut checkpoint)?;
    let checkpoint = checkpoint.trim().to_string();
    if checkpoint.is_empty() {
        bail!("no checkpoint found");
    }

    // Sizes of the software.wasm files by canister directory.
    let mut sizes: HashMap<String, u64> = HashMap::new();
    let mut line = String::new();
    loop {
        line.clear();
        if stream.read_line(&mut line)? == 0 {
            bail!("unexpected end of the module size listing");
        }
        let line = line.trim_end_matches('\n');
        if line.is_empty() {
            break;
        }
        let (size, dir) = line
            .split_once(' ')
            .with_context(|| format!("unexpected line in the size listing: {line}"))?;
        sizes.insert(canister_dir(dir)?, size.parse()?);
    }

    let mut canisters = 0;
    let mut modules: HashMap<Hash, (u64, String)> = HashMap::new();
    let mut buffer = Vec::new();
    for entry in tar::Archive::new(stream).entries()? {
        let mut entry = entry?;
        let path = entry.path()?.into_owned();
        let dir = path
            .parent()
            .and_then(|parent| parent.to_str())
            .with_context(|| format!("unexpected path in the archive: {}", path.display()))?;
        let dir = canister_dir(dir)?;
        buffer.clear();
        entry.read_to_end(&mut buffer)?;
        let bits = CanisterStateBits::decode(buffer.as_slice())
            .with_context(|| format!("decoding the canister.pbuf of {dir}"))?;
        canisters += 1;
        on_canister();
        // Canisters without an execution state have no module installed.
        let Some(execution_state) = bits.execution_state_bits else {
            continue;
        };
        let hash: Hash = execution_state.binary_hash.as_slice().try_into().map_err(|_| {
            anyhow!("{dir}: module hash of {} bytes", execution_state.binary_hash.len())
        })?;
        let size = *sizes
            .get(&dir)
            .with_context(|| format!("{dir}: has a module hash but no software.wasm"))?;
        match modules.get_mut(&hash) {
            None => {
                modules.insert(hash, (size, dir));
            }
            Some((known_size, known_dir)) => {
                if *known_size != size {
                    bail!(
                        "module {} has size {known_size} in {known_dir} and {size} in {dir}",
                        hex::encode(hash)
                    );
                }
                // Keep the smallest directory name so that the output is stable.
                if dir < *known_dir {
                    *known_dir = dir;
                }
            }
        }
    }
    Ok(SubnetModules {
        checkpoint,
        canisters,
        modules,
    })
}

/// Turns `./<canister_dir>` as printed by find and tar into `<canister_dir>`.
fn canister_dir(path: &str) -> Result<String> {
    let dir = path.strip_prefix("./").unwrap_or(path);
    if dir.is_empty() || dir.contains('/') {
        bail!("unexpected canister directory: {path}");
    }
    Ok(dir.to_string())
}
