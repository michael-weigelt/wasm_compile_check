//! Helpers shared by the subcommands: the nodes file and ssh access to nodes.

use anyhow::{Context, Result, anyhow, bail};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Directory on a node that holds the checkpoints of the replicated state.
pub const CHECKPOINTS_DIR: &str = "/var/lib/ic/data/ic_state/checkpoints";

/// A line of the nodes file written by the `nodes` subcommand.
#[derive(Clone, Debug)]
pub struct Node {
    pub node_id: String,
    pub ip: String,
    pub subnet_id: String,
}

pub fn read_nodes(path: &Path) -> Result<Vec<Node>> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let mut nodes = Vec::new();
    for line in text.lines().filter(|line| is_data_line(line)) {
        let fields: Vec<&str> = line.split('\t').collect();
        let [node_id, ip, subnet_id] = fields[..] else {
            bail!("{}: expected 3 tab-separated fields: {line}", path.display());
        };
        nodes.push(Node {
            node_id: node_id.to_string(),
            ip: ip.to_string(),
            subnet_id: subnet_id.to_string(),
        });
    }
    Ok(nodes)
}

#[derive(clap::Args, Clone)]
pub struct SshArgs {
    /// Account to log in to on the nodes.
    #[arg(long, default_value = "admin")]
    pub ssh_user: String,
    /// File that the nodes' ssh host keys are recorded in on first contact and
    /// checked against afterwards.
    #[arg(long, default_value = "known_hosts")]
    pub known_hosts: PathBuf,
    /// Directory for the control sockets of the ssh connections while the
    /// command runs. Keep the path short: a socket path is limited to about
    /// 100 characters.
    #[arg(long, default_value = "ssh_sockets")]
    pub ssh_sockets: PathBuf,
    /// Seconds to wait for the login to one node, including a touch of the
    /// hardware token if the ssh key needs one.
    #[arg(long, default_value_t = 60)]
    pub login_timeout: u64,
}

impl SshArgs {
    fn socket(&self, ip: &str) -> PathBuf {
        // Not made absolute: ssh appends a suffix while it creates the socket,
        // and the whole path must stay below about 100 characters.
        self.ssh_sockets.join(ip.replace(':', "_"))
    }

    /// An ssh invocation for the node with the common options but without a
    /// remote command.
    fn ssh(&self, ip: &str) -> Result<Command> {
        let known_hosts = std::path::absolute(&self.known_hosts)?;
        let mut command = Command::new("ssh");
        command
            .args(["-o", "BatchMode=yes"])
            .args(["-o", "ConnectTimeout=20"])
            .args(["-o", "ServerAliveInterval=15"])
            .args(["-o", "StrictHostKeyChecking=accept-new"])
            .args(["-o", "LogLevel=ERROR"])
            .arg("-o")
            .arg(format!("UserKnownHostsFile={}", known_hosts.display()))
            .arg("-o")
            .arg(format!("ControlPath={}", self.socket(ip).display()))
            .arg(format!("{}@{ip}", self.ssh_user));
        Ok(command)
    }

    fn is_connected(&self, ip: &str) -> Result<bool> {
        Ok(self
            .ssh(ip)?
            .args(["-O", "check"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?
            .success())
    }
}

/// One ssh connection per node, open for as long as this value lives.
///
/// A new ssh connection may need a touch of a hardware token. The connections
/// are therefore opened one after another before the actual work starts, and
/// all ssh sessions of the subcommand then run over them without logging in
/// again. Dropping the value closes the connections, so that none stays open
/// after the subcommand.
pub struct Connections {
    ssh: SshArgs,
    /// The ssh processes that hold the connections, by node IP.
    masters: HashMap<String, Child>,
    /// Why there is no connection to a node, by node IP.
    errors: HashMap<String, String>,
}

impl Connections {
    /// Connects to all nodes. A node that cannot be connected to does not make
    /// this fail: the error is returned by `bash` for that node.
    pub fn open(ssh: &SshArgs, nodes: &[Node]) -> Result<Self> {
        std::fs::create_dir_all(&ssh.ssh_sockets)
            .with_context(|| format!("creating {}", ssh.ssh_sockets.display()))?;
        let mut connections = Connections {
            ssh: ssh.clone(),
            masters: HashMap::new(),
            errors: HashMap::new(),
        };
        for (i, node) in nodes.iter().enumerate() {
            eprintln!(
                "[{}/{}] logging in to {} (subnet {}); touch your token if it blinks",
                i + 1,
                nodes.len(),
                node.ip,
                node.subnet_id
            );
            if let Err(e) = connections.connect(&node.ip) {
                eprintln!("    FAILED: {e:#}");
                connections.errors.insert(node.ip.clone(), format!("{e:#}"));
            }
        }
        eprintln!(
            "connected to {} of {} nodes",
            connections.masters.len(),
            nodes.len()
        );
        Ok(connections)
    }

    fn connect(&mut self, ip: &str) -> Result<()> {
        // Left behind if an earlier run was killed.
        let _ = std::fs::remove_file(self.ssh.socket(ip));
        // -N runs no remote command: the process only holds the connection. It
        // stays a child of this process and in its process group, so that it
        // also ends on Ctrl-C.
        let mut master = self
            .ssh
            .ssh(ip)?
            .args(["-o", "ControlMaster=yes", "-o", "ControlPersist=no", "-N"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .context("starting ssh")?;
        let deadline = Instant::now() + Duration::from_secs(self.ssh.login_timeout);
        loop {
            if let Some(status) = master.try_wait()? {
                bail!("ssh: {status}");
            }
            if self.ssh.is_connected(ip)? {
                break;
            }
            if Instant::now() > deadline {
                let _ = master.kill();
                let _ = master.wait();
                bail!("no login within {} seconds", self.ssh.login_timeout);
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        self.masters.insert(ip.to_string(), master);
        Ok(())
    }

    /// An ssh invocation over the connection to the node that runs `bash -s`
    /// there, i.e. executes the script that is written to its stdin.
    pub fn bash(&self, ip: &str) -> Result<Command> {
        if let Some(error) = self.errors.get(ip) {
            bail!("no connection: {error}");
        }
        if !self.masters.contains_key(ip) {
            return Err(anyhow!("no connection to {ip} was opened"));
        }
        let mut command = self.ssh.ssh(ip)?;
        // Never log in again if the connection is gone.
        command.args(["-o", "ControlMaster=no", "bash", "-s"]);
        Ok(command)
    }
}

impl Drop for Connections {
    fn drop(&mut self) {
        for (ip, master) in &mut self.masters {
            // Ask the connection to close, then make sure the process is gone.
            if let Ok(mut command) = self.ssh.ssh(ip) {
                let _ = command
                    .args(["-O", "exit"])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
            let _ = master.kill();
            let _ = master.wait();
            let _ = std::fs::remove_file(self.ssh.socket(ip));
        }
        if !self.masters.is_empty() {
            eprintln!("closed the ssh connections to {} nodes", self.masters.len());
        }
    }
}

/// How long to wait before a read from a node is tried again. Checkpoints are
/// short-lived: if a file is unexpectedly missing, its checkpoint was probably
/// removed and a newer one exists by the time of the next attempt.
pub const RETRY_DELAY: Duration = Duration::from_secs(5);

/// A line of the hashes file written by the `hashes` subcommand.
#[derive(Clone, Debug)]
pub struct Module {
    /// Hex-encoded module hash.
    pub hash: String,
    /// Size of the module in bytes.
    pub size: u64,
    /// Where to find the module: subnet id and the directory name of one
    /// canister on that subnet that has it.
    pub locations: Vec<(String, String)>,
}

/// Reads the hashes file; the modules are returned sorted by size.
pub fn read_modules(path: &Path) -> Result<Vec<Module>> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let mut modules = Vec::new();
    for line in text.lines().filter(|line| is_data_line(line)) {
        let fields: Vec<&str> = line.split('\t').collect();
        let [hash, size, locations] = fields[..] else {
            bail!("{}: expected 3 tab-separated fields: {line}", path.display());
        };
        let locations = locations
            .split(',')
            .map(|location| {
                let (subnet_id, canister_dir) = location
                    .split_once(':')
                    .with_context(|| format!("{}: bad location: {location}", path.display()))?;
                Ok((subnet_id.to_string(), canister_dir.to_string()))
            })
            .collect::<Result<Vec<_>>>()?;
        modules.push(Module {
            hash: hash.to_string(),
            size: size
                .parse()
                .with_context(|| format!("{}: bad size: {line}", path.display()))?,
            locations,
        });
    }
    modules.sort_by(|a, b| (a.size, &a.hash).cmp(&(b.size, &b.hash)));
    Ok(modules)
}

/// First line of the nodes file.
pub const NODES_HEADER: &str = "#node_id\tip_address\tsubnet_id\n";

/// First line of the hashes file and of the file of missed modules.
pub const HASHES_HEADER: &str = "#module_hash\tsize_in_bytes\tlocations (comma-separated \
    subnet_id:canister_dir; canister_dir is one canister on that subnet that has the module)\n";

/// Whether a line of one of the files holds data: the header line, which
/// starts with `#` and describes the columns, and empty lines do not.
pub fn is_data_line(line: &str) -> bool {
    !line.starts_with('#') && !line.trim().is_empty()
}

/// Tells the user which files the subcommand reads and which ones it writes,
/// before it starts. Each entry is a file and what it is.
pub fn announce(reads: &[(&Path, &str)], writes: &[(&Path, &str)]) {
    let list = |label: &str, files: &[(&Path, &str)]| {
        if files.is_empty() {
            eprintln!("{label} no files");
        }
        for (path, what) in files {
            eprintln!("{label} {} ({what})", path.display());
        }
    };
    list("reads: ", reads);
    list("writes:", writes);
}
