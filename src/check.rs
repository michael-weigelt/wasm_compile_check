//! `check`: validates and compiles downloaded canister modules like the IC.
//!
//! The modules are checked one at a time: Wasmtime already compiles a module
//! on all cores, so checking several modules at once would only make them
//! compete for the cores and distort the timings.
//!
//! The steps are those of the IC's compiler sandbox (`wasm_utils::compile`),
//! called one by one so that they can be timed separately:
//!   1. validation: `decode_wasm` (unzips the module if needed), then
//!      validation and instrumentation;
//!   2. compilation: Wasmtime compilation of the instrumented module, then
//!      pre-instantiation.
//! The IC's last step, the serialization of the compiled module, is not
//! public in `ic-embedders` and is left out.

use crate::common::{announce, read_modules};
use anyhow::{Context, Result};
use ic_config::embedders::Config as EmbeddersConfig;
use ic_embedders::WasmtimeEmbedder;
use ic_embedders::wasm_utils::{decoding::decode_wasm, validate_and_instrument_for_testing};
use ic_logger::replica_logger::no_op_logger;
use indicatif::{HumanBytes, ProgressBar, ProgressStyle};
use std::backtrace::Backtrace;
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Name of the progress file inside the modules directory.
const PROGRESS_FILE: &str = "check_progress.tsv";

const PROGRESS_HEADER: &str = "#state (started, finished or interrupted)\tmodule_hash\n";
const FAILURES_HEADER: &str = "#module_hash\tsubnet_ids (comma-separated)\terror (further \
    lines of the error follow, each indented with a tab)\n";
const TIMINGS_HEADER: &str = "#module_hash\tvalidation_seconds (unzip, validate, instrument)\t\
    compilation_seconds (compile, pre-instantiate; - if not reached)\n";

#[derive(clap::Args)]
pub struct Args {
    /// Directory with the modules to check, as written by `download`.
    #[arg(long, default_value = "modules")]
    modules: PathBuf,
    /// Hashes file written by the `hashes` subcommand; only used to look up
    /// the subnets of a module for the failures file.
    #[arg(long, default_value = "hashes.tsv")]
    hashes: PathBuf,
    /// File that the modules that fail are reported in.
    #[arg(long, default_value = "failures.tsv")]
    failures: PathBuf,
    /// File that the validation and compilation times are recorded in.
    #[arg(long, default_value = "timings.tsv")]
    timings: PathBuf,
    /// Start over: delete the progress file, the failures file and the timings
    /// file first, instead of resuming where the previous run stopped.
    #[arg(long)]
    fresh: bool,
}

/// The module that is being checked, if any. Also serves as the lock for
/// writing the result of a module, so that Ctrl-C cannot fall in between.
static CURRENT: Mutex<Option<String>> = Mutex::new(None);

/// Message and stack trace of the first panic while a module is checked.
static PANIC: Mutex<Option<String>> = Mutex::new(None);

/// What the progress file says about a module.
#[derive(Clone, Copy, PartialEq)]
enum State {
    /// The check was started and neither finished nor interrupted: the
    /// process died during the check.
    Started,
    Finished,
    /// The run was stopped (Ctrl-C) during the check.
    Interrupted,
}

#[derive(Default)]
struct Timings {
    validation: Option<Duration>,
    compilation: Option<Duration>,
}

struct Output {
    progress: File,
    failures: File,
    timings: File,
}

impl Output {
    fn progress(&mut self, state: &str, hash: &str) -> Result<()> {
        writeln!(self.progress, "{state}\t{hash}").context("writing the progress file")
    }

    /// Writes a segment of the failures file: the first line starts with the
    /// module hash, further lines of the error are indented with a tab.
    fn failure(&mut self, hash: &str, subnets: &str, error: &str) -> Result<()> {
        let mut lines = error.trim_end().lines();
        let mut segment = format!("{hash}\t{subnets}\t{}\n", lines.next().unwrap_or_default());
        for line in lines {
            segment.push('\t');
            segment.push_str(line);
            segment.push('\n');
        }
        self.failures
            .write_all(segment.as_bytes())
            .context("writing the failures file")
    }

    fn timings(&mut self, hash: &str, timings: &Timings) -> Result<()> {
        let seconds = |duration: Option<Duration>| match duration {
            Some(duration) => format!("{:.6}", duration.as_secs_f64()),
            None => "-".to_string(),
        };
        writeln!(
            self.timings,
            "{hash}\t{}\t{}",
            seconds(timings.validation),
            seconds(timings.compilation)
        )
        .context("writing the timings file")
    }
}

pub fn run(args: Args) -> Result<()> {
    let progress_path = args.modules.join(PROGRESS_FILE);
    let resume = if args.fresh { "deleted first" } else { "appended to" };
    announce(
        &[
            (&args.modules, "modules directory: every <module_hash>.wasm in it is checked"),
            (&args.hashes, "hashes file: to look up the subnets of a module"),
        ],
        &[
            (&args.failures, &format!("modules that fail, with the error; {resume}")),
            (&args.timings, &format!("validation and compilation times; {resume}")),
            (&progress_path, &format!("progress file, to resume from; {resume}")),
        ],
    );
    if args.fresh {
        for path in [&progress_path, &args.failures, &args.timings] {
            match std::fs::remove_file(path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    return Err(e).with_context(|| format!("deleting {}", path.display()));
                }
                _ => {}
            }
        }
    }

    // Subnets by module hash, for the failures file.
    let subnets: HashMap<String, String> = read_modules(&args.hashes)?
        .into_iter()
        .map(|module| {
            let subnet_ids: Vec<String> = module.locations.into_iter().map(|l| l.0).collect();
            (module.hash, subnet_ids.join(","))
        })
        .collect();
    let subnets_of = |hash: &str| subnets.get(hash).map(String::as_str).unwrap_or("-").to_string();

    // The modules in the directory, smallest first.
    let mut modules: Vec<(u64, String, PathBuf)> = Vec::new();
    for entry in std::fs::read_dir(&args.modules)
        .with_context(|| format!("reading {}", args.modules.display()))?
    {
        let path = entry?.path();
        if path.extension().is_some_and(|extension| extension == "wasm") {
            let hash = path.file_stem().unwrap_or_default().to_string_lossy().to_string();
            modules.push((path.metadata()?.len(), hash, path));
        }
    }
    modules.sort();

    let states = read_progress(&progress_path)?;
    // Opens a file to append to and gives it its header line if it is new.
    let append = |path: &Path, header: &str| -> Result<File> {
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .with_context(|| format!("opening {}", path.display()))?;
        if file.metadata()?.len() == 0 {
            file.write_all(header.as_bytes())?;
        }
        Ok(file)
    };
    let mut output = Output {
        progress: append(&progress_path, PROGRESS_HEADER)?,
        failures: append(&args.failures, FAILURES_HEADER)?,
        timings: append(&args.timings, TIMINGS_HEADER)?,
    };

    // A module whose check was started but not finished took the process down
    // with it. It is reported and not tried again.
    let mut crashed = 0;
    for (_, hash, _) in &modules {
        if states.get(hash) == Some(&State::Started) {
            crashed += 1;
            output.failure(
                hash,
                &subnets_of(hash),
                "crashed: the process died while it checked this module (for example of a \
                 stack overflow, a segmentation fault or because it was killed); there is no \
                 error message",
            )?;
            output.progress("finished", hash)?;
        }
    }
    let total = modules.len();
    modules.retain(|(_, hash, _)| {
        !matches!(states.get(hash), Some(State::Started | State::Finished))
    });
    let bytes: u64 = modules.iter().map(|(size, _, _)| size).sum();
    eprintln!(
        "{total} modules in {}: {} were checked before{}, {} ({}) to check",
        args.modules.display(),
        total - modules.len(),
        if crashed > 0 {
            format!(" ({crashed} of them crashed the previous run and are now reported)")
        } else {
            String::new()
        },
        modules.len(),
        HumanBytes(bytes)
    );

    install_panic_hook();
    install_signal_handler(progress_path.clone())?;
    let embedder = WasmtimeEmbedder::new(EmbeddersConfig::default(), no_op_logger());

    let bar = ProgressBar::new(bytes).with_style(
        ProgressStyle::with_template("{bar:40} {bytes}/{total_bytes}, {msg} ({elapsed}, eta {eta})")
            .expect("valid template"),
    );
    let mut failed = 0;
    for (index, (size, hash, path)) in modules.iter().enumerate() {
        bar.set_message(format!(
            "module {}/{}, {failed} failed, checking {}… ({})",
            index + 1,
            modules.len(),
            &hash[..hash.len().min(8)],
            HumanBytes(*size)
        ));
        *CURRENT.lock().unwrap() = Some(hash.clone());
        output.progress("started", hash)?;

        let mut timings = Timings::default();
        *PANIC.lock().unwrap() = None;
        let result = catch_unwind(AssertUnwindSafe(|| check(&embedder, path, &mut timings)));
        let error = match result {
            Ok(Ok(())) => None,
            Ok(Err(error)) => Some(error),
            Err(_) => Some(PANIC.lock().unwrap().take().unwrap_or_else(|| "panic".to_string())),
        };

        // Holding the lock keeps Ctrl-C from stopping the process between
        // these writes.
        let mut current = CURRENT.lock().unwrap();
        output.timings(hash, &timings)?;
        if let Some(error) = error {
            failed += 1;
            output.failure(hash, &subnets_of(hash), &error)?;
        }
        output.progress("finished", hash)?;
        *current = None;
        drop(current);
        bar.inc(*size);
    }
    bar.finish_and_clear();

    eprintln!(
        "checked {} modules: {failed} failed, {} passed",
        modules.len(),
        modules.len() - failed
    );
    eprintln!(
        "failures of all runs since the last fresh start are in {}, timings in {}",
        args.failures.display(),
        args.timings.display()
    );
    Ok(())
}

/// Validates and compiles one module. Returns the error as text, with as much
/// detail as there is.
fn check(embedder: &WasmtimeEmbedder, path: &Path, timings: &mut Timings) -> Result<(), String> {
    let describe = |step: &str, display: String, debug: String| {
        if display == debug {
            format!("{step} failed: {display}")
        } else {
            format!("{step} failed: {display}\n{debug}")
        }
    };
    let bytes = std::fs::read(path).map_err(|e| format!("reading {}: {e}", path.display()))?;

    let start = Instant::now();
    let validated = decode_wasm(embedder.config().wasm_max_size, Arc::new(bytes))
        .map_err(|e| describe("decoding", e.to_string(), format!("{e:?}")))
        .and_then(|wasm| {
            validate_and_instrument_for_testing(embedder, &wasm)
                .map_err(|e| describe("validation", e.to_string(), format!("{e:?}")))
        });
    timings.validation = Some(start.elapsed());
    let (_validation_details, instrumentation_output) = validated?;

    let start = Instant::now();
    let compiled = embedder
        .compile(&instrumentation_output.binary)
        .map_err(|e| describe("compilation", e.to_string(), format!("{e:?}")))
        .and_then(|module| {
            embedder
                .pre_instantiate(&module)
                .map(|_| ())
                .map_err(|e| describe("pre-instantiation", e.to_string(), format!("{e:?}")))
        });
    timings.compilation = Some(start.elapsed());
    compiled
}

fn read_progress(path: &Path) -> Result<HashMap<String, State>> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let mut states = HashMap::new();
    for line in text.lines() {
        // A line may be cut short if the process was killed while it wrote.
        let Some((state, hash)) = line.split_once('\t') else {
            continue;
        };
        let state = match state {
            "started" => State::Started,
            "finished" => State::Finished,
            "interrupted" => State::Interrupted,
            _ => continue,
        };
        states.insert(hash.to_string(), state);
    }
    Ok(states)
}

/// Records the message and the stack trace of a panic instead of printing
/// them, so that they end up in the failures file. Wasmtime compiles on
/// several threads: the panic may happen on another thread than the one that
/// checks the module, hence the global variable.
fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let trace = Backtrace::force_capture();
        let mut panic = PANIC.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if panic.is_none() {
            *panic = Some(format!("panic: {info}\nstack trace:\n{trace}"));
        }
    }));
}

/// On Ctrl-C (or a plain `kill`), marks the module that is being checked as
/// interrupted, so that a resumed run checks it again instead of reporting it
/// as crashed, and exits.
fn install_signal_handler(progress_path: PathBuf) -> Result<()> {
    use signal_hook::consts::{SIGINT, SIGTERM};
    let mut signals = signal_hook::iterator::Signals::new([SIGINT, SIGTERM])?;
    std::thread::spawn(move || {
        if signals.forever().next().is_some() {
            let current = CURRENT.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(hash) = current.as_ref() {
                let written = OpenOptions::new()
                    .append(true)
                    .open(&progress_path)
                    .and_then(|mut file| writeln!(file, "interrupted\t{hash}"));
                if let Err(e) = written {
                    eprintln!("\ncould not mark {hash} as interrupted: {e}");
                }
            }
            eprintln!("\ninterrupted; run the same command again to resume");
            std::process::exit(130);
        }
    });
    Ok(())
}
