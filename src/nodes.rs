//! `nodes`: lists one mainnet replica node per subnet that DFINITY has admin
//! access to.
//!
//! The list of all nodes comes from the public dashboard API. Each replica
//! node's orchestrator dashboard (port 7070) is then asked for its admin SSH
//! keys; a node with a non-empty admin key list is a DFINITY node.

use crate::common::{NODES_HEADER, announce};
use anyhow::{Context, Result, bail};
use futures::StreamExt;
use indicatif::{ProgressBar, ProgressStyle};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::PathBuf;
use std::time::Duration;

#[derive(clap::Args)]
pub struct Args {
    /// Output file: one DFINITY node per subnet, one per line, with node id,
    /// IP and subnet id separated by tabs.
    #[arg(long, default_value = "nodes.tsv")]
    out: PathBuf,
    /// Public dashboard API endpoint that lists all nodes.
    #[arg(long, default_value = "https://ic-api.internetcomputer.org/api/v3/nodes")]
    api_url: String,
    /// Number of nodes to query at the same time.
    #[arg(long, default_value_t = 64)]
    concurrency: usize,
    /// Timeout in seconds for one request to a node's dashboard.
    #[arg(long, default_value_t = 10)]
    timeout: u64,
    /// Number of attempts per node before it counts as unreachable.
    #[arg(long, default_value_t = 3)]
    attempts: u32,
}

/// A replica node as listed by the public dashboard API.
struct ApiNode {
    node_id: String,
    ip: String,
    subnet_id: String,
}

/// What a node's orchestrator dashboard says about it.
struct Probe {
    node_id: String,
    subnet_id: String,
    has_admin_keys: bool,
}

pub fn run(args: Args) -> Result<()> {
    tokio::runtime::Runtime::new()?.block_on(run_async(args))
}

async fn run_async(args: Args) -> Result<()> {
    announce(
        &[],
        &[(&args.out, "nodes file: one DFINITY node per subnet; overwritten")],
    );
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(args.timeout))
        .build()?;

    let api_nodes = fetch_api_nodes(&client, &args.api_url).await?;
    let all_subnets: BTreeSet<&str> = api_nodes.iter().map(|n| n.subnet_id.as_str()).collect();
    eprintln!(
        "{} replica nodes in {} subnets listed by {}",
        api_nodes.len(),
        all_subnets.len(),
        args.api_url
    );

    let bar = ProgressBar::new(api_nodes.len() as u64).with_style(
        ProgressStyle::with_template("{bar:40} {pos}/{len} nodes probed, {msg} ({elapsed})")
            .expect("valid template"),
    );
    let mut dfinity = Vec::new();
    let mut unreachable = Vec::new();
    let mut probes = futures::stream::iter(api_nodes.iter().map(|node| {
        let client = &client;
        async move { (node, probe(client, &node.ip, args.attempts).await) }
    }))
    .buffer_unordered(args.concurrency);
    while let Some((node, result)) = probes.next().await {
        match result {
            Ok(p) if p.has_admin_keys => dfinity.push((p.subnet_id, p.node_id, node.ip.clone())),
            Ok(_) => {}
            Err(e) => unreachable.push((node, e)),
        }
        bar.set_message(format!("{} DFINITY", dfinity.len()));
        bar.inc(1);
    }
    bar.finish();

    // Keep one DFINITY node per subnet: the one with the smallest node id, so
    // that the choice is stable across runs.
    dfinity.sort();
    let mut per_subnet: BTreeMap<&str, (&str, &str)> = BTreeMap::new();
    for (subnet_id, node_id, ip) in &dfinity {
        per_subnet.entry(subnet_id).or_insert((node_id, ip));
    }
    let mut out = NODES_HEADER.to_string();
    for (subnet_id, (node_id, ip)) in &per_subnet {
        writeln!(out, "{node_id}\t{ip}\t{subnet_id}")?;
    }
    std::fs::write(&args.out, out).with_context(|| format!("writing {}", args.out.display()))?;

    let uncovered: Vec<&str> = all_subnets
        .iter()
        .filter(|s| !per_subnet.contains_key(*s))
        .copied()
        .collect();
    eprintln!(
        "{} DFINITY nodes found; one for each of {} subnets written to {}",
        dfinity.len(),
        per_subnet.len(),
        args.out.display()
    );
    eprintln!("{} subnets without a DFINITY node:", uncovered.len());
    for subnet_id in uncovered {
        eprintln!("  {subnet_id}");
    }
    eprintln!("{} nodes could not be probed:", unreachable.len());
    for (node, e) in unreachable {
        eprintln!("  {} [{}] subnet {}: {e:#}", node.node_id, node.ip, node.subnet_id);
    }
    Ok(())
}

async fn fetch_api_nodes(client: &reqwest::Client, url: &str) -> Result<Vec<ApiNode>> {
    let body: serde_json::Value = client
        .get(url)
        .timeout(Duration::from_secs(60))
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .with_context(|| format!("fetching {url}"))?
        .json()
        .await
        .with_context(|| format!("parsing the response of {url}"))?;
    let nodes = body["nodes"]
        .as_array()
        .with_context(|| format!("no `nodes` array in the response of {url}"))?;
    let mut result = Vec::new();
    for node in nodes {
        // Unassigned and API boundary nodes have no subnet and no canisters.
        let Some(subnet_id) = node["subnet_id"].as_str() else {
            continue;
        };
        let field = |name: &str| {
            node[name]
                .as_str()
                .map(str::to_string)
                .with_context(|| format!("node without `{name}`: {node}"))
        };
        result.push(ApiNode {
            node_id: field("node_id")?,
            ip: field("ip_address")?,
            subnet_id: subnet_id.to_string(),
        });
    }
    Ok(result)
}

async fn probe(client: &reqwest::Client, ip: &str, attempts: u32) -> Result<Probe> {
    let url = format!("http://[{ip}]:7070/");
    let mut last_error = None;
    for _ in 0..attempts.max(1) {
        let response = async { client.get(&url).send().await?.error_for_status()?.text().await };
        match response.await {
            Ok(text) => return parse_dashboard(&text),
            Err(e) => last_error = Some(e),
        }
    }
    Err(last_error.expect("at least one attempt").into())
}

fn parse_dashboard(text: &str) -> Result<Probe> {
    let field = |name: &str| {
        text.lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix(':'))
            .map(str::trim)
            .with_context(|| format!("no `{name}` line in the dashboard"))
    };
    let admin_keys = field("admin keys")?;
    // The orchestrator prints an error in place of the keys if it cannot read
    // them. A missing authorized_keys file is the normal case for a node
    // without admin access; anything else is unexpected.
    let read_failed = admin_keys.starts_with("Failed to read");
    if read_failed && !admin_keys.contains("No such file or directory") {
        bail!("dashboard: {admin_keys}");
    }
    // The dashboard joins the lines of the authorized_keys file with ", ". Some
    // nodes without admin access have a file that only holds the comment lines
    // of a template ("# Please insert your SSH public keys here."), so only
    // lines that are not comments count as keys.
    let has_key = admin_keys
        .split(", ")
        .map(str::trim)
        .any(|line| !line.is_empty() && !line.starts_with('#'));
    Ok(Probe {
        node_id: field("node id")?.to_string(),
        subnet_id: field("subnet id")?.to_string(),
        has_admin_keys: !read_failed && has_key,
    })
}
