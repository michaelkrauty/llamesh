use anyhow::{anyhow, Context, Result};
use parking_lot::Mutex;
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::os::unix::process::ExitStatusExt;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::sync::LazyLock;
use std::time::{Duration, Instant};
use tokio::io::AsyncRead;
use tokio::process::{Child, Command};
use tokio::sync::Notify;
use tracing::{info, warn, Instrument};

use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

/// Cap on a single captured output line from `llama-server`. Bytes past this
/// limit on the same line are drained until the next newline so the reader
/// never grows its buffer unboundedly and never closes the pipe.
const MAX_OUTPUT_LINE_BYTES: usize = 64 * 1024;

/// Counter for local `llama-server` instances that exited abnormally, observed
/// by the liveness check (`Instance::is_alive`). This is the sole runtime crash
/// observer: `is_alive` sets the child handle to `None` on the first poll that
/// sees an exit, so each crash is counted exactly once, and the proxy's own
/// `stop()` takes the handle first so its intentional teardown never reaches the
/// counting arm. Deliberately not counted: a clean exit (status 0, e.g. a
/// server that handles a shutdown signal and exits on its own), a plain
/// `SIGTERM` (how systemd's whole-control-group `systemctl restart` and
/// operators ask a process to stop — an expected shutdown, not a crash), and a
/// `try_wait` poll failure (which means "status unknown", not "exited"). Fault
/// signals (SIGSEGV/SIGABRT/SIGKILL/…) and non-zero exit codes are counted.
/// Exposed as `proxy_instances_crashed_total`; runtime-only (resets on restart).
pub static INSTANCES_CRASHED_TOTAL: AtomicU64 = AtomicU64::new(0);

/// Model parameters parsed from llama-server startup log.
/// This is the ground truth for model capabilities.
///
/// `Deserialize` (all fields are `Option`, so missing fields are tolerated)
/// allows these to be persisted per `args_hash` in the metrics snapshot and
/// served from `/v1/models` when no instance is running.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ParsedModelParams {
    // Core context/batch
    pub n_ctx_train: Option<u64>,
    /// Effective per-request context window the instance is serving, parsed from
    /// the slot-init line (`n_ctx_slot`, or `new slot, n_ctx` on older builds).
    /// May be smaller than `n_ctx_train` when the instance is launched with a
    /// reduced context. Unlike the model-metadata fields below, the slot-init
    /// line is present in every healthy startup log regardless of llama.cpp log
    /// verbosity.
    pub n_ctx: Option<u64>,
    /// Number of parallel decode slots the instance initialized, parsed from the
    /// same slot-init line as `n_ctx` (`n_slots`). This is the number of requests
    /// the instance can serve concurrently. When a profile does not pin
    /// `--parallel`/`-np`, llama-server derives this automatically, so it may
    /// differ from the proxy's configured `max_concurrent_requests_per_instance`.
    pub n_slots: Option<u64>,
    pub n_batch: Option<u64>,
    pub n_ubatch: Option<u64>,

    // Model architecture
    pub arch: Option<String>,
    pub n_layer: Option<u64>,
    pub n_embd: Option<u64>,
    pub n_head: Option<u64>,
    pub n_head_kv: Option<u64>,
    pub n_vocab: Option<u64>,
    pub n_ff: Option<u64>,

    // Model identity
    pub model_name: Option<String>,
    pub model_type: Option<String>,
    pub model_params: Option<String>,
    pub file_type: Option<String>,

    // Rope/attention
    pub rope_type: Option<String>,
    pub n_ctx_orig_yarn: Option<u64>,
    pub freq_base_train: Option<f64>,
}

/// Static compiled regex for the model-metadata block (`print_info: <key> = <value>`).
///
/// Since llama.cpp build ~9425 these lines are emitted only *above* the default
/// log verbosity threshold (`-lv 3`), so they are typically absent from a
/// default-verbosity startup log; they are still parsed here for older builds
/// and for instances launched with raised verbosity. The pattern is
/// intentionally unanchored so the timestamp/severity prefix that newer builds
/// prepend (e.g. `0.00.670.006 I print_info: ...`) is ignored.
static LOG_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"print_info:\s+(\S+)\s+=\s+(.+)").unwrap());

/// Effective per-slot context window in the spelling older builds emit at
/// default verbosity: `slot load_model: ... new slot, n_ctx = <N>`. Current
/// llama.cpp logs this line at trace level, so it is absent unless verbosity is
/// raised; [`N_CTX_SLOT_REGEX`] covers those builds.
static SLOT_N_CTX_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"new slot, n_ctx = (\d+)").unwrap());

/// Effective per-slot context window as current llama.cpp reports it, on the
/// consolidated slot-init line `srv load_model: initializing, n_slots = <N>,
/// n_ctx_slot = <M>, kv_unified = '<bool>'`. That line is info level, so unlike
/// `new slot, n_ctx` it survives at default verbosity. Every slot's `n_ctx` is
/// initialized from `n_ctx_slot` and never reassigned, so the two agree; that
/// also makes matching the key unanchored safe, even though llama.cpp repeats it
/// on a trace-level `new prompt, n_ctx_slot = <M>` line during serving.
static N_CTX_SLOT_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"n_ctx_slot = (\d+)").unwrap());

/// Number of parallel decode slots the instance initialized, logged at info
/// level on the slot-init line. Current llama.cpp spells it `initializing,
/// n_slots = <N>, ...`; older builds spelled it `initializing slots, n_slots =
/// <N>`. This is the instance's real concurrency capacity, present whether
/// `--parallel`/`-np` was set explicitly or left for llama-server to resolve
/// automatically.
static N_SLOTS_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"initializing(?: slots)?, n_slots = (\d+)").unwrap());

/// Trained context length from llama.cpp's core context-capacity messages,
/// `n_ctx_seq (<x>) < n_ctx_train (<N>)` and its `>` counterpart. Both are still
/// emitted, but at different levels: the `<` form is library-level INFO, which
/// is gated behind the same verbosity threshold as the `print_info:` block and
/// so is absent from a default-verbosity log, while the `>` form is a warning
/// and survives. Keep this pattern — it is the only one that matches either
/// message, and [`N_CTX_TRAIN_CAP_REGEX`] does not supersede it.
static N_CTX_TRAIN_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"n_ctx_train \((\d+)\)").unwrap());

/// Trained context length from the server's own capping warning, emitted when
/// the requested slot context exceeds what the model was trained on: `the slot
/// context (<x>) exceeds the training context of the model (<N>) - capping`.
/// This is a warning, so unlike the `<` message above it is visible at default
/// verbosity. Net effect: at default verbosity `n_ctx_train` is observable only
/// when the requested context *exceeds* the trained one; a startup that asked
/// for the same or a smaller context leaves it `None`, which is expected rather
/// than a parse failure.
static N_CTX_TRAIN_CAP_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"exceeds the training context of the model \((\d+)\)").unwrap());

/// Maximum number of startup log lines to buffer per instance.
/// Prevents unbounded memory growth if an instance floods stdout before becoming ready.
const MAX_STARTUP_LOG_LINES: usize = 10_000;

/// Most `llama-server` error lines a startup failure report includes.
const MAX_STARTUP_ERROR_LINES: usize = 5;

/// Most `llama-server` error messages an instance keeps for explaining an
/// unexpected exit.
const MAX_RECENT_ERRORS: usize = 5;

/// How long to wait, once a process is seen to have exited, for its output
/// readers to collect what is still in its pipes before reporting the exit.
const EXITED_OUTPUT_WAIT: Duration = Duration::from_secs(1);

// Allocation failures can come directly from the backend, without a llama.cpp
// error prefix, and be followed by a generic model-load error.
static OOM_ERROR_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)out of (?:device |host )?memory|insufficient memory|cannot allocate memory|",
        r"cudaErrorMemoryAllocation|bad_alloc|VK_ERROR_OUT_OF_(?:DEVICE|HOST)_MEMORY|",
        r"ggml_backend_alloc\w*.*fail|failed to allocate(?:$|:| \d| .*\b(?:memory|buffer|tensor))|",
        r"(?:^|\s)oom(?:$|[ :!])"
    ))
    .unwrap()
});

/// An error-level line in `llama-server`'s log, which llama.cpp marks with an
/// `E` after the timestamp: `0.00.448.659 E srv    load_model: failed to load
/// model`. Captures the message.
static ERROR_LINE_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*(?:\d+(?:\.\d+)+\s+)?E\s+(\S.*)$").unwrap());

/// The line llama.cpp writes when it aborts, as on a failed `GGML_ASSERT`: the
/// source location, then the message, without a timestamp or level, as in
/// `/src/ggml/src/ggml.c:1234: GGML_ASSERT(x) failed`. Captures it without the
/// source file's directory.
static ABORT_LINE_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:\S*/)?(\S+\.(?:c|cc|cpp|cu|cuh|h|hpp|m|mm):\d+: \S.*)$").unwrap()
});

/// A line of `llama-server`'s log of a level other than error: debug, info or
/// warning. Errors this follows were not the last thing the server reported,
/// as with the error it logs for a rejected request and then carries on.
static OTHER_LOG_LINE_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*(?:\d+(?:\.\d+)+\s+)?[DIW]\s+\S").unwrap());

/// An ANSI color sequence, which llama.cpp writes around the timestamp and
/// level when a profile turns log colors on.
static ANSI_COLOR_REGEX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\x1b\[[0-9;]*m").unwrap());

/// A line of `llama-server` output with color codes removed and runs of
/// whitespace collapsed.
fn clean_output_line(line: &str) -> String {
    ANSI_COLOR_REGEX
        .replace_all(line, "")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// The error a line of `llama-server` output, cleaned by
/// [`clean_output_line`], reports, if any: the message of an error-level line,
/// or the line llama.cpp writes when it aborts.
fn error_message(line: &str) -> Option<String> {
    ERROR_LINE_REGEX
        .captures(line)
        .or_else(|| ABORT_LINE_REGEX.captures(line))
        .map(|c| c[1].to_string())
}

/// What a `llama-server` startup log says about why the server failed: its
/// first error messages (see [`error_message`]; the cause tends to come first,
/// followed by its consequences), joined with `; `, with color codes removed
/// and runs of whitespace collapsed. When the log has no error, as with an
/// older or differently configured llama.cpp, its last non-empty line stands
/// in if `last_line_fallback` is set; that suits a server that exited, whose
/// last words explain it, but not one that is still loading. `None` when
/// there is nothing to report.
fn startup_error_lines(lines: &[String], last_line_fallback: bool) -> Option<String> {
    let errors: Vec<String> = lines
        .iter()
        .map(|line| clean_output_line(line))
        .filter_map(|line| error_message(&line))
        .take(MAX_STARTUP_ERROR_LINES)
        .collect();
    if !errors.is_empty() {
        return Some(errors.join("; "));
    }
    if !last_line_fallback {
        return None;
    }
    lines
        .iter()
        .rev()
        .map(|line| clean_output_line(line))
        .find(|line| !line.is_empty())
}

/// What an instance keeps of its process's output, collected by the readers
/// that copy the output to the proxy's log.
#[derive(Debug, Default)]
pub struct OutputLog {
    /// The output from the start, for parsing the model's parameters and
    /// explaining a failed startup: at most [`MAX_STARTUP_LOG_LINES`] lines,
    /// emptied and no longer collected once the startup has ended.
    startup: Vec<String>,
    startup_ended: bool,
    // Retained after the startup log is freed, for the request handling failure.
    startup_oom: bool,
    /// The error messages (see [`error_message`]) written since the last
    /// other log line, oldest first, for explaining an unexpected exit.
    recent_errors: VecDeque<String>,
}

impl OutputLog {
    fn push(&mut self, line: String) {
        let clean = clean_output_line(&line);
        if let Some(error) = error_message(&clean) {
            if self.recent_errors.len() == MAX_RECENT_ERRORS {
                self.recent_errors.pop_front();
            }
            self.recent_errors.push_back(error);
        } else if OTHER_LOG_LINE_REGEX.is_match(&clean) {
            self.recent_errors.clear();
        }
        if !self.startup_ended {
            self.startup_oom |= OOM_ERROR_REGEX.is_match(&clean);
            if self.startup.len() < MAX_STARTUP_LOG_LINES {
                self.startup.push(line);
            }
        }
    }

    /// The last [`MAX_RECENT_ERRORS`] of the error messages written since the
    /// last other log line, joined with `; `.
    fn recent_errors(&self) -> Option<String> {
        if self.recent_errors.is_empty() {
            return None;
        }
        let errors: Vec<&str> = self.recent_errors.iter().map(String::as_str).collect();
        Some(errors.join("; "))
    }
}

/// Tracks an instance's stdout and stderr readers, so that a startup failure
/// can be reported once they have collected everything the process wrote: an
/// exit can be noticed while its last lines are still in the pipes.
#[derive(Debug, Default)]
pub struct OutputReaders {
    open: AtomicUsize,
    closed: Notify,
}

impl OutputReaders {
    fn opened(&self) {
        self.open.fetch_add(1, Ordering::SeqCst);
    }

    fn closed(&self) {
        self.open.fetch_sub(1, Ordering::SeqCst);
        self.closed.notify_waiters();
    }

    /// Whether every reader has reached the end of its stream.
    fn all_closed(&self) -> bool {
        self.open.load(Ordering::SeqCst) == 0
    }

    /// Wait until every reader has reached the end of its stream, for at most
    /// `limit`. Returns whether they all did.
    pub async fn drained(&self, limit: Duration) -> bool {
        tokio::time::timeout(limit, async {
            loop {
                let notified = self.closed.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.all_closed() {
                    return;
                }
                notified.await;
            }
        })
        .await
        .is_ok()
    }
}

/// Parse llama-server startup log lines to extract model parameters.
pub fn parse_llama_server_log(lines: &[String]) -> ParsedModelParams {
    let mut params = ParsedModelParams::default();

    let re = &*LOG_REGEX;

    for line in lines {
        if let Some(caps) = re.captures(line) {
            let key = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            let value = caps.get(2).map(|m| m.as_str().trim()).unwrap_or("");

            match key {
                "n_ctx_train" => params.n_ctx_train = value.parse().ok(),
                "n_layer" => params.n_layer = value.parse().ok(),
                "n_embd" => params.n_embd = value.parse().ok(),
                "n_head" => params.n_head = value.parse().ok(),
                "n_head_kv" => params.n_head_kv = value.parse().ok(),
                "n_vocab" => params.n_vocab = value.parse().ok(),
                "n_ff" => params.n_ff = value.parse().ok(),
                "arch" => params.arch = Some(value.to_string()),
                "general.name" => params.model_name = Some(value.to_string()),
                "model" if value.contains("type") => {
                    // "model type" key has a space, handle specially
                }
                "rope" if value.contains("type") => {
                    // "rope type" has a space too
                }
                "n_ctx_orig_yarn" => params.n_ctx_orig_yarn = value.parse().ok(),
                "freq_base_train" => params.freq_base_train = value.parse().ok(),
                _ => {}
            }
        }

        // Handle keys with spaces like "model type", "file type", "rope type"
        if line.contains("print_info: model type") {
            if let Some(idx) = line.find('=') {
                params.model_type = Some(line[idx + 1..].trim().to_string());
            }
        } else if line.contains("print_info: file type") {
            if let Some(idx) = line.find('=') {
                params.file_type = Some(line[idx + 1..].trim().to_string());
            }
        } else if line.contains("print_info: rope type") {
            if let Some(idx) = line.find('=') {
                params.rope_type = Some(line[idx + 1..].trim().to_string());
            }
        } else if line.contains("print_info: model params") {
            if let Some(idx) = line.find('=') {
                params.model_params = Some(line[idx + 1..].trim().to_string());
            }
        }

        // Default-verbosity format (llama.cpp build ~9425+): the verbose
        // `print_info:` block above is suppressed, but the slot-init line still
        // reports the effective context window and slot count, and a capacity
        // warning reports the trained context length whenever it differs from
        // the requested one. Parsing these keeps model params observable without
        // raising verbosity. `print_info:` values, when present, are parsed first
        // and take precedence, hence the `is_none` guards. Each field accepts
        // both the current and the older spelling, so instances launched against
        // a pinned older llama.cpp keep parsing.
        if params.n_ctx.is_none() {
            if let Some(caps) = SLOT_N_CTX_REGEX
                .captures(line)
                .or_else(|| N_CTX_SLOT_REGEX.captures(line))
            {
                params.n_ctx = caps.get(1).and_then(|m| m.as_str().parse().ok());
            }
        }
        if params.n_ctx_train.is_none() {
            if let Some(caps) = N_CTX_TRAIN_REGEX
                .captures(line)
                .or_else(|| N_CTX_TRAIN_CAP_REGEX.captures(line))
            {
                params.n_ctx_train = caps.get(1).and_then(|m| m.as_str().parse().ok());
            }
        }
        if params.n_slots.is_none() {
            if let Some(caps) = N_SLOTS_REGEX.captures(line) {
                params.n_slots = caps.get(1).and_then(|m| m.as_str().parse().ok());
            }
        }
    }

    params
}

/// Compute a deterministic hash of llama-server launch args.
/// Filters out --host and --port (vary per instance, irrelevant to memory).
/// Sorts option groups, keeping each option with its following values (including
/// negative numbers). Leading values form their own groups. Tokens stay intact;
/// callers use build_pre_args to expand --opt=value before hashing.
/// Length prefixes delimit tokens and groups.
pub fn compute_args_hash(args: &[String]) -> String {
    let mut groups: Vec<Vec<&str>> = Vec::new();
    let mut skip_next = false;
    let mut has_option = false;

    for arg in args.iter() {
        if skip_next {
            skip_next = false;
            continue;
        }
        // Skip --host and --port as they vary per instance and don't affect memory
        if arg == "--host" || arg == "--port" {
            skip_next = true;
            continue;
        }
        if arg.starts_with("--host=") || arg.starts_with("--port=") {
            continue;
        }
        if arg.starts_with('-') && arg.parse::<f64>().is_err() {
            groups.push(vec![arg.as_str()]);
            has_option = true;
        } else if has_option {
            groups.last_mut().unwrap().push(arg);
        } else {
            groups.push(vec![arg]);
        }
    }

    groups.sort();

    // Use SHA-256 for a stable hash that won't change across Rust versions.
    // DefaultHasher is not guaranteed to be stable across toolchain upgrades,
    // and args_hash is persisted in metrics snapshots for learned memory data.
    let mut hash = Sha256::new();
    for group in groups {
        hash.update((group.len() as u64).to_be_bytes());
        for arg in group {
            hash.update((arg.len() as u64).to_be_bytes());
            hash.update(arg.as_bytes());
        }
    }
    let result = hash.finalize();
    format!(
        "{:016x}",
        u64::from_be_bytes(result[..8].try_into().unwrap())
    )
}

/// The API key the proxy sends, as `Authorization: Bearer <key>`, to a
/// `llama-server` started with `args`, or `None` if the server is given no key.
///
/// `llama-server` accepts every key it is given, in any of these forms: an
/// `--api-key` value is a comma-separated list, an `--api-key-file` names a
/// file with one key per line, and the `LLAMA_API_KEY` and
/// `LLAMA_ARG_API_KEY_FILE` environment variables, which the server inherits
/// from the proxy, take the same two forms. Since any one key is enough, this
/// returns the first key of the last argument that yields one, and consults the
/// environment only when no argument does. That key stays valid even if
/// `llama-server` someday keeps only the last occurrence of a repeated option,
/// or lets arguments replace the environment, as its warnings for those cases
/// already say. Keys from llama.cpp's own `config.ini` files are not read.
///
/// Fails when a key file it reads cannot be read, or when the key cannot be
/// sent in an HTTP header, such as a line of a file with Windows line endings,
/// which keeps its `\r` as it does in `llama-server`. Such an instance could
/// not be started or could not be authenticated to, so the spawn fails early
/// instead.
///
/// This reads key files, which can block, so call it off the async workers,
/// when the instance is started, which is also when `llama-server` reads them.
/// `args` must have any `--option=value` already split in two, as
/// `build_pre_args` does.
pub fn backend_api_key(args: &[String]) -> Result<Option<String>> {
    backend_api_key_with_env(args, |name| std::env::var(name).ok())
}

fn backend_api_key_with_env(
    args: &[String],
    env: impl Fn(&str) -> Option<String>,
) -> Result<Option<String>> {
    let mut key = None;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        // Like llama.cpp, read `_` in a long option's name as `-`.
        let option = if arg.starts_with("--") {
            arg.replace('_', "-")
        } else {
            continue;
        };
        // Take a value only for the key options: any other option may be a
        // flag without one, so the next argument may be a key option itself.
        let found = match option.as_str() {
            "--api-key" => args.next().and_then(|keys| first_listed_key(keys)),
            "--api-key-file" => match args.next() {
                Some(path) => first_key_in_file(path)?,
                None => None,
            },
            _ => continue,
        };
        if found.is_some() {
            key = found;
        }
    }
    if key.is_none() {
        key = env("LLAMA_API_KEY").and_then(|keys| first_listed_key(&keys));
    }
    if key.is_none() {
        if let Some(path) = env("LLAMA_ARG_API_KEY_FILE") {
            key = first_key_in_file(&path)?;
        }
    }
    if let Some(key) = &key {
        if axum::http::HeaderValue::from_str(&format!("Bearer {key}")).is_err() {
            let hint = if key.ends_with('\r') {
                " (it ends with a carriage return; is the key file saved with Windows line endings?)"
            } else {
                ""
            };
            return Err(anyhow!(
                "the API key cannot be sent in an HTTP header{hint}"
            ));
        }
    }
    Ok(key)
}

/// The first non-empty key in an `--api-key` value.
fn first_listed_key(keys: &str) -> Option<String> {
    parse_csv_row(keys).into_iter().find(|key| !key.is_empty())
}

/// The first key in an `--api-key-file`, read the way llama.cpp reads the
/// file: line by line as bytes, skipping empty lines and lines that start with
/// `#`, without trimming. Reading stops at the first key.
fn first_key_in_file(path: &str) -> Result<Option<String>> {
    use std::io::BufRead;
    let file =
        std::fs::File::open(path).with_context(|| format!("failed to open API key file {path}"))?;
    for line in std::io::BufReader::new(file).split(b'\n') {
        let line = line.with_context(|| format!("failed to read API key file {path}"))?;
        if line.is_empty() || line[0] == b'#' {
            continue;
        }
        return String::from_utf8(line)
            .map(Some)
            .map_err(|_| anyhow!("the first key in API key file {path} is not valid UTF-8"));
    }
    Ok(None)
}

/// Split a `llama-server` multi-value argument into fields the way llama.cpp's
/// `parse_csv_row` does: fields are separated by commas; a field that begins
/// with `"` is quoted, so it may contain commas, and `""` within it is a
/// literal quote; a quote anywhere else is literal.
fn parse_csv_row(input: &str) -> Vec<String> {
    let mut fields = Vec::new();
    let mut field = String::new();
    let mut in_quotes = false;
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '"' if !in_quotes => {
                if field.is_empty() {
                    in_quotes = true;
                } else {
                    field.push('"');
                }
            }
            '"' => {
                if chars.next_if_eq(&'"').is_some() {
                    field.push('"');
                } else {
                    in_quotes = false;
                }
            }
            ',' if !in_quotes => fields.push(std::mem::take(&mut field)),
            _ => field.push(ch),
        }
    }
    fields.push(field);
    fields
}

/// `llama-server` options whose value is a secret: API keys and the Hugging
/// Face access token.
const SECRET_VALUE_OPTIONS: [&str; 3] = ["--api-key", "--hf-token", "-hft"];

/// Placeholder logged in place of a secret option value.
const REDACTED: &str = "<redacted>";

/// `args` with the value of every option in [`SECRET_VALUE_OPTIONS`] replaced
/// by [`REDACTED`], for logging. Both the `--option value` and the
/// `--option=value` forms are covered, and like llama.cpp, a long option's
/// name may spell `-` as `_`.
fn redact_secret_args(args: &[String]) -> Vec<String> {
    let is_secret_option = |name: &str| {
        let name = if name.starts_with("--") {
            name.replace('_', "-")
        } else {
            name.to_string()
        };
        SECRET_VALUE_OPTIONS.contains(&name.as_str())
    };
    let mut redacted = Vec::with_capacity(args.len());
    let mut redact_next = false;
    for arg in args {
        if std::mem::take(&mut redact_next) {
            redacted.push(REDACTED.to_string());
        } else if is_secret_option(arg) {
            redacted.push(arg.clone());
            redact_next = true;
        } else {
            match arg.split_once('=') {
                Some((name, _)) if is_secret_option(name) => {
                    redacted.push(format!("{name}={REDACTED}"));
                }
                _ => redacted.push(arg.clone()),
            }
        }
    }
    redacted
}

/// Per-probe timeout for a single readiness health check (see [`probe_ready`]).
/// Short enough that the readiness loop keeps its polling cadence and respects
/// the overall startup timeout even when a probe stalls, yet generous enough to
/// tolerate a busy server that is briefly slow to answer `/health`.
const HEALTH_CHECK_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// Issue a single readiness probe against `health_addr`, bounded by `timeout`.
///
/// Returns `true` only on a 2xx response — the server is up and the model is
/// loaded and ready to serve. A 503 (model still loading), any other status, a
/// connection error, or a timeout all return `false`, signalling the caller to
/// keep polling. The timeout is essential: without it a server that accepts the
/// connection but never sends a response would block the readiness loop
/// indefinitely, past the overall startup deadline.
async fn probe_ready(
    client: &reqwest::Client,
    health_addr: &str,
    api_key: Option<&str>,
    timeout: Duration,
) -> bool {
    let mut req = client.get(health_addr).timeout(timeout);
    if let Some(key) = api_key {
        req = req.header("Authorization", format!("Bearer {key}"));
    }
    matches!(req.send().await, Ok(resp) if resp.status().is_success())
}

#[derive(Debug, Clone, PartialEq)]
pub enum InstanceStatus {
    Starting,
    Ready,
    Failed,
}

#[derive(Debug)]
pub struct Instance {
    pub id: String,
    pub model_name: String,
    pub profile_id: String,
    pub host: String,
    pub port: u16,
    pub start_time: Instant,
    pub last_activity: Instant,
    pub child: Mutex<Option<Child>>,
    pub in_flight_requests: usize,
    pub status: Mutex<InstanceStatus>,
    pub ready_signal: Arc<Notify>,
    /// Hash of launch args (excluding --host/--port) for learned memory lookup.
    pub args_hash: String,
    /// What the instance keeps of its process's output.
    pub output_log: Arc<Mutex<OutputLog>>,
    /// The readers that copy the process's output into `output_log`.
    pub output_readers: Arc<OutputReaders>,
    /// Parsed model parameters from startup log (populated after ready).
    pub parsed_params: Mutex<Option<ParsedModelParams>>,
    /// Whether this is a cold start (no learned memory data for this args_hash).
    pub is_cold_start: bool,
    /// Whether this instance is draining (no new requests should be assigned).
    pub draining: AtomicBool,
    /// Only scheduler drains may be cancelled when competing demand disappears.
    /// Forced drains clear this under a read lock (readiness may hold one).
    /// Scheduling and cancellation require the instance write lock.
    pub draining_for_competitor: AtomicBool,
    /// Earliest time this instance can be drained for a competing model.
    /// Set to `now() + tenure` when instance reaches Ready.
    pub evictable_after: Mutex<Option<Instant>>,
    /// llama.cpp version (commit) recorded at spawn time — i.e. of the binary
    /// this process was exec'd from. Captured before the spawn rather than at
    /// readiness because a rebuild can swap the live binary while the model is
    /// still loading; parsed params must be attributed to the binary that
    /// actually produced them. `None` when no version was recorded.
    pub llama_cpp_version: Option<String>,
    /// Accounting ownership follows the child through asynchronous teardown.
    pub memory_reservation: Option<Arc<crate::node_state::MemoryReservation>>,
    /// Streaming responses from this instance that are waiting on their client:
    /// a chunk was handed to the downstream writer, which has not asked for the
    /// next one. The wedged-instance watchdog does not count such requests as
    /// waiting on the instance.
    pub streams_awaiting_downstream: Arc<AtomicUsize>,
    /// Set by `claim_startup_failure`.
    startup_failure_claimed: AtomicBool,
    /// A key the process accepts, resolved from its arguments when it was
    /// started (see [`backend_api_key`]). Requests forwarded to this instance
    /// send this key, including when a later cookbook reload or key-file edit
    /// has a different one. `None` means the process was started without a key.
    pub backend_api_key: Option<String>,
}

/// Transfer process ownership before returning: dropping a caller's wait must
/// not drop the child or its memory accounting before the process exits.
fn reap_child(
    mut child: Child,
    reservation: Option<Arc<crate::node_state::MemoryReservation>>,
    graceful: bool,
) -> Option<tokio::task::JoinHandle<()>> {
    if graceful {
        if let Some(pid) = child.id() {
            let _ = nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(pid as i32),
                nix::sys::signal::Signal::SIGTERM,
            );
        }
    } else {
        let _ = child.start_kill();
    }

    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        Some(handle.spawn(async move {
            let exited = graceful
                && matches!(
                    tokio::time::timeout(Duration::from_secs(10), child.wait()).await,
                    Ok(Ok(_))
                );
            if !exited {
                loop {
                    let _ = child.start_kill();
                    match child.wait().await {
                        Ok(_) => break,
                        Err(error) => {
                            warn!(%error, "Failed to reap child; retaining memory accounting");
                            tokio::time::sleep(Duration::from_secs(1)).await;
                        }
                    }
                }
            }
            if let Some(reservation) = reservation {
                reservation.finish();
            }
        }))
    } else {
        std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                if !graceful || Instant::now() >= deadline {
                    let _ = child.start_kill();
                }
                if matches!(child.try_wait(), Ok(Some(_))) {
                    if let Some(reservation) = reservation {
                        reservation.finish();
                    }
                    return;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        });
        None
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        let mut guard = self.child.lock();
        if let Some(child) = guard.take() {
            reap_child(child, self.memory_reservation.clone(), false);
        }
    }
}

/// The `host:port` authority of a URL that reaches a server listening on
/// `host` (its `--host` value) and `port`. A server listening on the
/// unspecified address (`0.0.0.0` or `::`) accepts connections on every
/// interface, so it is reached through the loopback address of the same
/// family. An IPv6 address is enclosed in brackets, as URLs require; a host
/// name is used as given.
fn connect_authority(host: &str, port: u16) -> String {
    match host.parse::<IpAddr>() {
        Ok(ip) => {
            let ip = match ip {
                IpAddr::V4(v4) if v4.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
                IpAddr::V6(v6) if v6.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
                ip => ip,
            };
            SocketAddr::new(ip, port).to_string()
        }
        Err(_) => format!("{host}:{port}"),
    }
}

impl Instance {
    pub fn new(
        id: String,
        model: String,
        profile: String,
        host: String,
        port: u16,
        args_hash: String,
        is_cold_start: bool,
    ) -> Self {
        Self {
            id,
            model_name: model,
            profile_id: profile,
            host,
            port,
            start_time: Instant::now(),
            last_activity: Instant::now(),
            child: Mutex::new(None),
            in_flight_requests: 0,
            status: Mutex::new(InstanceStatus::Starting),
            ready_signal: Arc::new(Notify::new()),
            args_hash,
            output_log: Arc::new(Mutex::new(OutputLog::default())),
            output_readers: Arc::new(OutputReaders::default()),
            parsed_params: Mutex::new(None),
            is_cold_start,
            draining: AtomicBool::new(false),
            draining_for_competitor: AtomicBool::new(false),
            evictable_after: Mutex::new(None),
            llama_cpp_version: None,
            memory_reservation: None,
            streams_awaiting_downstream: Arc::new(AtomicUsize::new(0)),
            startup_failure_claimed: AtomicBool::new(false),
            backend_api_key: None,
        }
    }

    /// The `host:port` to connect to this instance at; see [`connect_authority`].
    pub fn connect_authority(&self) -> String {
        connect_authority(&self.host, self.port)
    }

    /// Get the PID of the child process, if running.
    pub fn get_pid(&self) -> Option<u32> {
        let guard = self.child.lock();
        guard.as_ref()?.id()
    }

    // Spawn only starts the process, does not wait for readiness
    pub fn spawn(&self, binary_path: &str, args: &[String]) -> Result<()> {
        info!(
            "Spawning instance {} for {} on {}:{} with args: {:?}",
            self.id,
            self.model_name,
            self.host,
            self.port,
            redact_secret_args(args)
        );

        let mut cmd = Command::new(binary_path);
        cmd.args(args);
        cmd.kill_on_drop(true);

        // Set LD_LIBRARY_PATH to the directory containing the resolved binary so
        // shared libraries (libllama.so, libggml.so, libmtmd.so, etc.) that live
        // alongside the binary can be found by the dynamic linker at runtime.
        // The binary_path is often a symlink (e.g., build/bin/llama-server ->
        // build-<hash>/bin/llama-server), so we resolve it first.
        if let Ok(resolved) = std::fs::canonicalize(binary_path) {
            if let Some(parent) = resolved.parent() {
                let lib_dir = parent.to_string_lossy();
                let existing = std::env::var("LD_LIBRARY_PATH").unwrap_or_default();
                let new_path = if existing.is_empty() {
                    lib_dir.to_string()
                } else {
                    format!("{lib_dir}:{existing}")
                };
                cmd.env("LD_LIBRARY_PATH", new_path);
            }
        }

        // Pipe output to capture logs
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());

        let mut child = cmd.spawn().context("Failed to spawn llama-server")?;

        // Copy stdout and stderr to the log, keeping what output_log needs.
        if let Some(stdout) = child.stdout.take() {
            self.read_output(stdout, "stdout");
        }
        if let Some(stderr) = child.stderr.take() {
            self.read_output(stderr, "stderr");
        }

        {
            let mut guard = self.child.lock();
            if let (Some(reservation), Some(pid)) = (&self.memory_reservation, child.id()) {
                reservation.set_pid(pid);
            }
            *guard = Some(child);
        }

        Ok(())
    }

    /// Copy the lines of one of the process's output streams to the log as
    /// they arrive, prefixed with `name`, and into `output_log`.
    fn read_output(&self, stream: impl AsyncRead + Unpin + Send + 'static, name: &'static str) {
        let id = self.id.clone();
        let output_log = self.output_log.clone();
        let readers = self.output_readers.clone();
        readers.opened();
        tokio::spawn(async move {
            let mut reader = BufReader::new(stream);
            let mut buf = Vec::new();
            loop {
                buf.clear();
                match (&mut reader)
                    .take(MAX_OUTPUT_LINE_BYTES as u64)
                    .read_until(b'\n', &mut buf)
                    .await
                {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let mut hit_eof = false;
                        if buf.len() == MAX_OUTPUT_LINE_BYTES && buf.last() != Some(&b'\n') {
                            loop {
                                match reader.fill_buf().await {
                                    Ok([]) | Err(_) => {
                                        hit_eof = true;
                                        break;
                                    }
                                    Ok(chunk) => {
                                        if let Some(pos) = chunk.iter().position(|&b| b == b'\n') {
                                            reader.consume(pos + 1);
                                            break;
                                        }
                                        let len = chunk.len();
                                        reader.consume(len);
                                    }
                                }
                            }
                        }
                        while matches!(buf.last(), Some(b'\n' | b'\r')) {
                            buf.pop();
                        }
                        let line = String::from_utf8_lossy(&buf).into_owned();
                        info!(instance_id = %id, "{}: {}", name, line);
                        output_log.lock().push(line);
                        if hit_eof {
                            break;
                        }
                    }
                }
            }
            readers.closed();
        });
    }

    /// Parse the buffered startup log and store the result.
    /// Call this after wait_for_ready() succeeds.
    pub fn parse_and_store_startup_params(&self) {
        let log = self.output_log.lock();
        let lines = &log.startup;
        let params = parse_llama_server_log(lines);

        // Check if we got any meaningful data. Both `n_ctx` and `n_slots` are
        // present in every healthy startup log regardless of verbosity, so a
        // parse yielding none of these reliably indicates a genuinely
        // malformed/empty log rather than an upstream log-format change. Each
        // extracted field is included so a successfully parsed value is never
        // discarded just because a sibling line drifted in spelling.
        let has_data = params.n_ctx.is_some()
            || params.n_slots.is_some()
            || params.n_ctx_train.is_some()
            || params.arch.is_some()
            || params.model_name.is_some();

        if has_data {
            info!(
                instance_id = %self.id,
                "Parsed model params: n_ctx={:?}, n_ctx_train={:?}, n_slots={:?}, arch={:?}, n_layer={:?}, model_name={:?}",
                params.n_ctx, params.n_ctx_train, params.n_slots, params.arch, params.n_layer, params.model_name
            );
            *self.parsed_params.lock() = Some(params);
        } else {
            warn!(
                instance_id = %self.id,
                "Failed to parse model params from startup log ({} lines buffered)",
                lines.len()
            );
        }
    }

    /// The error messages `llama-server` logged while starting, for reporting
    /// why the instance failed to become ready (see [`startup_error_lines`]).
    /// For a process that has exited, its last line stands in when it logged
    /// no error; for one that is still running, only errors are reported.
    pub fn startup_failure_reason(&self) -> Option<String> {
        let exited = self.get_pid().is_none();
        startup_error_lines(&self.output_log.lock().startup, exited)
    }

    pub fn is_cold_start_oom(&self) -> bool {
        self.is_cold_start && self.output_log.lock().startup_oom
    }

    /// Free the startup log and stop collecting it, once the startup has
    /// ended and the log has been used.
    pub fn end_startup_log(&self) {
        let mut log = self.output_log.lock();
        log.startup = Vec::new();
        log.startup_ended = true;
    }

    /// Get parsed model parameters, if available.
    pub fn get_parsed_params(&self) -> Option<ParsedModelParams> {
        self.parsed_params.lock().clone()
    }

    /// Poll the instance's `/health` until it reports ready, the process
    /// exits, or the startup timeout elapses.
    ///
    /// Takes the instance's lock rather than `&self`, and holds it only for
    /// each brief state check, never across a probe or the pause between
    /// probes. A load can take up to the startup timeout (an hour by default
    /// for a Hugging Face download), and a read lock held for that long stops
    /// every writer of this instance: a request joining it while it loads,
    /// which takes the write lock while holding the instances map's lock, or
    /// a cancelled request releasing its slot. Since tokio's lock queues
    /// readers behind a waiting writer, either stalls every endpoint that
    /// reads the instances map until the load finishes.
    pub async fn wait_for_ready(
        instance: &tokio::sync::RwLock<Instance>,
        startup_timeout_secs: u64,
        api_key: Option<String>,
        client: &reqwest::Client,
    ) -> Result<()> {
        let health_addr = format!(
            "http://{}/health",
            instance.read().await.connect_authority()
        );
        let start = Instant::now();

        // Enforce minimum timeout to prevent infinite wait
        const MIN_STARTUP_TIMEOUT_SECS: u64 = 30;
        let effective_timeout = if startup_timeout_secs == 0 {
            MIN_STARTUP_TIMEOUT_SECS
        } else {
            startup_timeout_secs
        };
        let timeout = Duration::from_secs(effective_timeout);

        loop {
            if start.elapsed() >= timeout {
                break;
            }

            {
                let inst = instance.read().await;
                if !inst.is_alive() {
                    // Collect the last error from the pipes before waking the
                    // request that will decide whether to evict other models.
                    let readers = inst.output_readers.clone();
                    drop(inst);
                    readers.drained(EXITED_OUTPUT_WAIT).await;
                    instance.read().await.mark_failed();
                    return Err(anyhow!(
                        "Instance process exited unexpectedly while waiting for readiness"
                    ));
                }
            }

            // Only use /health to determine readiness: it returns 503 while the
            // model is still loading and 200 once it can serve. (/v1/models can
            // return 200 before the model is loaded, so it is not reliable.)
            // Each probe is bounded by HEALTH_CHECK_REQUEST_TIMEOUT so a server
            // that accepts the connection but never answers cannot block this
            // loop past the overall startup timeout.
            if probe_ready(
                client,
                &health_addr,
                api_key.as_deref(),
                HEALTH_CHECK_REQUEST_TIMEOUT,
            )
            .await
            {
                instance.write().await.mark_ready();
                return Ok(());
            }

            tokio::time::sleep(Duration::from_millis(500)).await;
        }

        instance.read().await.mark_failed();
        Err(anyhow!("Instance failed to become ready within timeout"))
    }

    fn mark_ready(&mut self) {
        self.last_activity = Instant::now();
        if let Some(reservation) = &self.memory_reservation {
            reservation.mark_ready();
        }
        let mut status = self.status.lock();
        *status = InstanceStatus::Ready;
        self.ready_signal.notify_waiters();
    }

    /// Decrement `in_flight_requests` when a request finishes or is cancelled,
    /// returning whether the instance became idle. Stamps `last_activity` only
    /// on transition to idle so the idle timeout starts at completion without
    /// disturbing `last_activity` while other requests remain in flight.
    pub fn release_request_slot(&mut self) -> bool {
        self.in_flight_requests = self.in_flight_requests.saturating_sub(1);
        let became_idle = self.in_flight_requests == 0;
        if became_idle {
            self.last_activity = Instant::now();
        }
        became_idle
    }

    fn mark_failed(&self) {
        *self.status.lock() = InstanceStatus::Failed;
        self.ready_signal.notify_waiters();
    }

    pub async fn stop(&self) -> Result<()> {
        self.stop_with_mode(true).await
    }

    pub async fn force_stop(&self) -> Result<()> {
        self.stop_with_mode(false).await
    }

    async fn stop_with_mode(&self, graceful: bool) -> Result<()> {
        let child_opt = {
            let mut guard = self.child.lock();
            guard.take()
        };

        if let Some(child) = child_opt {
            if graceful {
                info!(
                    "Stopping instance {} (up for {:?})",
                    self.id,
                    self.start_time.elapsed()
                );
            } else {
                info!(
                    "Force-killing instance {} (up for {:?})",
                    self.id,
                    self.start_time.elapsed()
                );
            }

            if let Some(cleanup) = reap_child(child, self.memory_reservation.clone(), graceful) {
                cleanup.await.context("Child cleanup task failed")?;
            }
        }
        Ok(())
    }

    /// Whether the instance has finished loading and is serving requests.
    pub fn is_ready(&self) -> bool {
        matches!(*self.status.lock(), InstanceStatus::Ready)
    }

    /// Whether the instance's startup failed. Its process may still be
    /// running briefly until the readiness task stops it.
    pub fn has_failed(&self) -> bool {
        matches!(*self.status.lock(), InstanceStatus::Failed)
    }

    /// Whether the instance is still loading its model.
    pub fn is_loading(&self) -> bool {
        matches!(*self.status.lock(), InstanceStatus::Starting)
    }

    /// Claim the handling of this instance's failed startup. Every request
    /// waiting on the load wakes when it fails; the first to claim it counts
    /// the failure and runs cold-start recovery, and the rest retry as if
    /// they had arrived after the failure. Returns true for the first caller.
    pub fn claim_startup_failure(&self) -> bool {
        !self.startup_failure_claimed.swap(true, Ordering::AcqRel)
    }

    /// Log an exit the proxy did not cause, with the last error messages the
    /// process wrote (see [`error_message`]). Its last lines can still be in
    /// its pipes when the exit is noticed, so unless the output readers have
    /// finished, the report waits for them, for at most
    /// [`EXITED_OUTPUT_WAIT`].
    fn report_exit(&self, status: std::process::ExitStatus) {
        let output_log = self.output_log.clone();
        let readers = self.output_readers.clone();
        let (id, model, profile) = (
            self.id.clone(),
            self.model_name.clone(),
            self.profile_id.clone(),
        );
        let report = move || {
            let errors = output_log.lock().recent_errors();
            warn!(
                event = "instance_exited",
                instance_id = %id,
                model = %model,
                profile = %profile,
                exit_status = %status,
                error = errors.as_deref(),
                "Instance exited unexpectedly"
            );
        };
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) if !readers.all_closed() => {
                runtime.spawn(
                    async move {
                        readers.drained(EXITED_OUTPUT_WAIT).await;
                        report();
                    }
                    .instrument(tracing::Span::current()),
                );
            }
            _ => report(),
        }
    }

    pub fn is_alive(&self) -> bool {
        let mut guard = self.child.lock();

        match &mut *guard {
            Some(child) => match child.try_wait() {
                Ok(Some(status)) => {
                    // Count only abnormal exits. A clean exit (status 0) is not a
                    // crash — llama-server may handle a shutdown signal and exit
                    // 0 on its own before stop() takes the handle. A plain
                    // SIGTERM is likewise a deliberate stop, not a crash: it is
                    // how systemd (whole control-group on a `systemctl restart`)
                    // and operators ask a process to terminate, and it reaches
                    // this arm out-of-band during a graceful node shutdown while
                    // the proxy's own stop() (which takes the handle first) has
                    // not run yet. Genuine crashes — a fault signal
                    // (SIGSEGV/SIGABRT/SIGKILL/…) or a non-zero exit code — are
                    // counted.
                    if !status.success() && status.signal() != Some(libc::SIGTERM) {
                        INSTANCES_CRASHED_TOTAL.fetch_add(1, Ordering::Relaxed);
                    }
                    if status.signal() == Some(libc::SIGKILL) || status.code() == Some(137) {
                        self.output_log.lock().startup_oom = true;
                    }
                    self.report_exit(status);
                    *guard = None;
                    if let Some(reservation) = &self.memory_reservation {
                        reservation.finish();
                    }
                    false
                }
                Ok(None) => true,
                Err(err) => {
                    warn!(
                        instance_id = %self.id,
                        model = %self.model_name,
                        profile = %self.profile_id,
                        error = %err,
                        "Failed to poll child status; terminating instance"
                    );
                    if let Some(child) = guard.take() {
                        reap_child(child, self.memory_reservation.clone(), false);
                    }
                    false
                }
            },
            None => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;

    fn strings(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| arg.to_string()).collect()
    }

    fn key_without_env(args: &[&str]) -> Option<String> {
        backend_api_key_with_env(&strings(args), |_| None).unwrap()
    }

    fn key_error(args: &[&str]) -> String {
        format!(
            "{:#}",
            backend_api_key_with_env(&strings(args), |_| None).unwrap_err()
        )
    }

    #[test]
    fn redact_secret_args_hides_keys_and_tokens() {
        let args = strings(&[
            "--api-key",
            "k1,k2",
            "-hft",
            "hf_abc",
            "--hf_token",
            "hf_def",
            "--api-key=inline",
            "--api-key-file",
            "/etc/keys",
            "-c",
            "4096",
        ]);
        assert_eq!(
            redact_secret_args(&args),
            strings(&[
                "--api-key",
                REDACTED,
                "-hft",
                REDACTED,
                "--hf_token",
                REDACTED,
                "--api-key=<redacted>",
                "--api-key-file",
                "/etc/keys",
                "-c",
                "4096",
            ])
        );
        // A secret option at the end, with no value, is kept as is.
        assert_eq!(
            redact_secret_args(&strings(&["-c", "0", "--api-key"])),
            strings(&["-c", "0", "--api-key"])
        );
    }

    #[tokio::test]
    async fn spawn_log_leaves_out_secret_values() {
        let capture = crate::test_support::capture_logs(tracing::Level::INFO);
        let instance = Instance::new(
            "redact-id".to_string(),
            "redact-model".to_string(),
            "default".to_string(),
            "127.0.0.1".to_string(),
            8080,
            "abc123".to_string(),
            false,
        );
        let args = strings(&["--api-key", "backend-secret", "-hft", "hf_secret_token"]);
        instance.spawn("true", &args).unwrap();
        let _ = instance.stop().await;

        let logs = capture.contents();
        assert!(logs.contains("Spawning instance redact-id"), "{logs}");
        assert!(!logs.contains("backend-secret"), "{logs}");
        assert!(!logs.contains("hf_secret_token"), "{logs}");
    }

    #[test]
    fn startup_oom_requires_memory_failure_evidence() {
        for message in [
            "CUDA error: out of memory",
            "E ggml_backend_alloc_buffer: allocation failed",
            "failed to allocate CUDA0 buffer",
            "std::bad_alloc",
            "VK_ERROR_OUT_OF_DEVICE_MEMORY",
            "OOM",
        ] {
            assert!(OOM_ERROR_REGEX.is_match(message), "{message}");
        }
        for message in [
            "failed to load model",
            "failed to allocate port",
            "missing file: boom.gguf",
            "HF download failed",
            "invalid argument: --oom",
        ] {
            assert!(!OOM_ERROR_REGEX.is_match(message), "{message}");
        }
    }

    #[test]
    fn startup_error_lines_report_the_servers_errors() {
        // A startup that failed on a Hugging Face repository without GGUF files.
        let log = strings(&[
            "0.00.001.331 I srv  llama_server: initializing ...",
            "0.00.448.659 E common_download_get_hf_plan: no GGUF files found in repository org/model",
            "0.00.448.667 I Available GGUF files:",
            "0.00.449.049 W srv  server_setup: security: no API key is set",
            "0.00.450.934 E llama_model_load_from_file_impl: exactly one out metadata, path_model, and file must be defined",
            "0.00.450.936 E cmn  common_init_: failed to load model ''",
            "0.00.450.938 E srv    load_model: failed to load model, ''",
            "0.00.450.938 I srv    operator(): operator(): cleaning up before exit...",
            "0.00.457.379 E srv  server_run_i: exiting due to model loading error",
        ]);
        assert_eq!(
            startup_error_lines(&log, true).as_deref(),
            Some(
                "common_download_get_hf_plan: no GGUF files found in repository org/model; \
                 llama_model_load_from_file_impl: exactly one out metadata, path_model, and file must be defined; \
                 cmn common_init_: failed to load model ''; \
                 srv load_model: failed to load model, ''; \
                 srv server_run_i: exiting due to model loading error"
            )
        );

        // At most the first MAX_STARTUP_ERROR_LINES errors.
        let many: Vec<String> = (0..8)
            .map(|i| format!("0.00.000.00{i} E error {i}"))
            .collect();
        assert_eq!(
            startup_error_lines(&many, true).as_deref(),
            Some("error 0; error 1; error 2; error 3; error 4")
        );

        // Color codes, which a profile can turn on with --log-colors, are removed.
        let colored = strings(&["\x1b[34m0.00.450.938 \x1b[31mE srv    load_model: failed\x1b[0m"]);
        assert_eq!(
            startup_error_lines(&colored, true).as_deref(),
            Some("srv load_model: failed")
        );

        // Without error-level lines, the last line logged stands in...
        let unleveled = strings(&["loading", "error: unknown argument: --bogus", ""]);
        assert_eq!(
            startup_error_lines(&unleveled, true).as_deref(),
            Some("error: unknown argument: --bogus")
        );
        // ...but not for a server that is still loading, whose last line is
        // just progress.
        assert_eq!(startup_error_lines(&unleveled, false), None);
        // The line llama.cpp writes when it aborts counts as an error, ahead
        // of a debugger's backtrace that follows it.
        let aborted = strings(&[
            "0.00.001.000 I srv load_model: loading model",
            "/src/ggml/src/ggml.c:1234: GGML_ASSERT(x) failed",
            "[Inferior 1 (process 42) detached]",
        ]);
        assert_eq!(
            startup_error_lines(&aborted, true).as_deref(),
            Some("ggml.c:1234: GGML_ASSERT(x) failed")
        );
        // An "E" inside a message is not a level.
        assert_eq!(
            startup_error_lines(&strings(&["0.00.001.000 I E is a letter", "done"]), true)
                .as_deref(),
            Some("done")
        );
        assert_eq!(startup_error_lines(&[], true), None);
    }

    #[tokio::test]
    async fn startup_failure_reason_waits_for_the_exited_process_output() {
        // The process writes its error and exits at once, as a server that
        // cannot open its model does. It exits with status 0 so the
        // process-wide crash counter, which crash_counter_classifies_exits
        // owns, is left alone.
        let instance = Instance::new(
            "fail-id".to_string(),
            "fail-model".to_string(),
            "default".to_string(),
            "127.0.0.1".to_string(),
            8080,
            "abc123".to_string(),
            false,
        );
        let script =
            "printf '0.00.000.001 I loading\\n0.00.000.002 E load_model: no such file\\n' >&2; exit 0";
        instance.spawn("sh", &strings(&["-c", script])).unwrap();
        while instance.is_alive() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            instance
                .output_readers
                .drained(Duration::from_secs(5))
                .await
        );
        assert_eq!(
            instance.startup_failure_reason().as_deref(),
            Some("load_model: no such file")
        );
    }

    #[test]
    fn csv_rows_split_like_llama_cpp() {
        assert_eq!(parse_csv_row("a"), ["a"]);
        assert_eq!(parse_csv_row("a,b,,c"), ["a", "b", "", "c"]);
        assert_eq!(parse_csv_row(""), [""]);
        assert_eq!(parse_csv_row("\"a,b\",c"), ["a,b", "c"]);
        assert_eq!(parse_csv_row("\"say \"\"hi\"\"\""), ["say \"hi\""]);
        // A quote inside an unquoted field is literal.
        assert_eq!(parse_csv_row("a\"b"), ["a\"b"]);
        // An unterminated quoted field runs to the end.
        assert_eq!(parse_csv_row("\"a,b"), ["a,b"]);
    }

    #[test]
    fn backend_api_key_reads_each_argument_form() {
        assert_eq!(key_without_env(&["-c", "4096"]), None);
        assert_eq!(
            key_without_env(&["--api-key", "secret"]).as_deref(),
            Some("secret")
        );
        // The first key of a comma-separated list, skipping empty fields.
        assert_eq!(
            key_without_env(&["--api-key", ",alpha,beta"]).as_deref(),
            Some("alpha")
        );
        // A quoted field may itself contain commas.
        assert_eq!(
            key_without_env(&["--api-key", "\"a,b\",c"]).as_deref(),
            Some("a,b")
        );
        // llama.cpp reads `_` in a long option's name as `-`.
        assert_eq!(
            key_without_env(&["--api_key", "secret"]).as_deref(),
            Some("secret")
        );
        // Other options, with or without a value, around the key option.
        assert_eq!(
            key_without_env(&["--embedding", "--api-key", "secret", "--no-kv-offload"]).as_deref(),
            Some("secret")
        );
        assert_eq!(
            key_without_env(&["--alias", "name", "--api-key", "secret", "-c", "0"]).as_deref(),
            Some("secret")
        );
        // A list of only empty fields gives the server no key.
        assert_eq!(key_without_env(&["--api-key", ",,"]), None);
        // A trailing option without a value has no key.
        assert_eq!(key_without_env(&["--api-key"]), None);
    }

    #[test]
    fn backend_api_key_reads_key_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("keys");
        std::fs::write(&path, "# rotated monthly\n\nfirst\nsecond\n").unwrap();
        let path = path.to_str().unwrap();
        assert_eq!(
            key_without_env(&["--api-key-file", path]).as_deref(),
            Some("first")
        );
        assert_eq!(
            key_without_env(&["--no-kv-offload", "--api-key-file", path]).as_deref(),
            Some("first")
        );
        assert_eq!(
            key_without_env(&["--api_key_file", path]).as_deref(),
            Some("first")
        );

        // Lines are not trimmed, as in llama.cpp.
        let spaced = dir.path().join("spaced");
        std::fs::write(&spaced, " padded \n").unwrap();
        assert_eq!(
            key_without_env(&["--api-key-file", spaced.to_str().unwrap()]).as_deref(),
            Some(" padded ")
        );

        // A file of only comments and blank lines has no key.
        let empty = dir.path().join("empty");
        std::fs::write(&empty, "# none yet\n\n").unwrap();
        assert_eq!(
            key_without_env(&["--api-key-file", empty.to_str().unwrap()]),
            None
        );

        // Bytes that are not UTF-8 after the first key do not matter.
        let latin1 = dir.path().join("latin1");
        std::fs::write(&latin1, b"first\n# caf\xe9\n").unwrap();
        assert_eq!(
            key_without_env(&["--api-key-file", latin1.to_str().unwrap()]).as_deref(),
            Some("first")
        );
    }

    #[test]
    fn backend_api_key_rejects_keys_it_cannot_send() {
        let dir = tempfile::tempdir().unwrap();
        // llama-server keeps the `\r` of a Windows line ending in the key,
        // which no client can send in a header.
        let crlf = dir.path().join("crlf");
        std::fs::write(&crlf, "secret\r\n").unwrap();
        let error = key_error(&["--api-key-file", crlf.to_str().unwrap()]);
        assert!(error.contains("carriage return"), "{error}");

        let latin1 = dir.path().join("latin1");
        std::fs::write(&latin1, b"caf\xe9\n").unwrap();
        let error = key_error(&["--api-key-file", latin1.to_str().unwrap()]);
        assert!(error.contains("not valid UTF-8"), "{error}");

        let error = key_error(&["--api-key", "line\nbreak"]);
        assert!(error.contains("cannot be sent"), "{error}");

        // llama-server fails to start on a key file it cannot open.
        let missing = dir.path().join("missing");
        let error = key_error(&["--api-key-file", missing.to_str().unwrap()]);
        assert!(error.contains("failed to open API key file"), "{error}");
    }

    #[test]
    fn backend_api_key_prefers_the_last_argument_with_a_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("keys");
        std::fs::write(&path, "from-file\n").unwrap();
        let path = path.to_str().unwrap();
        assert_eq!(
            key_without_env(&["--api-key", "first", "--api-key", "second"]).as_deref(),
            Some("second")
        );
        assert_eq!(
            key_without_env(&["--api-key", "inline", "--api-key-file", path]).as_deref(),
            Some("from-file")
        );
        // A later argument that yields no key does not discard an earlier key.
        assert_eq!(
            key_without_env(&["--api-key", "inline", "--api-key", ""]).as_deref(),
            Some("inline")
        );
    }

    #[test]
    fn backend_api_key_falls_back_to_the_environment() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("keys");
        std::fs::write(&path, "env-file\n").unwrap();
        let path = path.to_str().unwrap().to_string();
        let env = |api_key: Option<&str>, key_file: Option<&str>| {
            let api_key = api_key.map(str::to_string);
            let key_file = key_file.map(str::to_string);
            move |name: &str| match name {
                "LLAMA_API_KEY" => api_key.clone(),
                "LLAMA_ARG_API_KEY_FILE" => key_file.clone(),
                _ => None,
            }
        };
        let no_args: Vec<String> = Vec::new();
        assert_eq!(
            backend_api_key_with_env(&no_args, env(Some("env-a,env-b"), Some(&path)))
                .unwrap()
                .as_deref(),
            Some("env-a")
        );
        assert_eq!(
            backend_api_key_with_env(&no_args, env(None, Some(&path)))
                .unwrap()
                .as_deref(),
            Some("env-file")
        );
        // An argument's key wins over the environment.
        assert_eq!(
            backend_api_key_with_env(&strings(&["--api-key", "arg"]), env(Some("env"), None))
                .unwrap()
                .as_deref(),
            Some("arg")
        );
    }

    async fn accounted_child(
        ignore_term: bool,
    ) -> (
        Arc<crate::node_state::SpawnReservations>,
        Arc<Instance>,
        u32,
    ) {
        use tokio::io::AsyncReadExt;

        let reservations = Arc::new(crate::node_state::SpawnReservations::default());
        let mut guard = reservations.reserve("test:default".into(), (4096, 8192), None);
        let mut instance = Instance::new(
            "child-test".into(),
            "test".into(),
            "default".into(),
            "127.0.0.1".into(),
            0,
            "test-hash".into(),
            true,
        );
        instance.memory_reservation = Some(guard.memory());
        let mut command = Command::new("/bin/sh");
        command
            .args([
                "-c",
                if ignore_term {
                    "trap '' TERM; printf ready; exec sleep 60"
                } else {
                    "printf ready; exec sleep 60"
                },
            ])
            .stdout(Stdio::piped())
            .kill_on_drop(true);
        let mut child = command.spawn().unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let mut ready = [0; 5];
        tokio::time::timeout(Duration::from_secs(5), stdout.read_exact(&mut ready))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&ready, b"ready");
        let pid = child.id().unwrap();
        instance.memory_reservation.as_ref().unwrap().set_pid(pid);
        *instance.child.lock() = Some(child);
        guard.handoff();
        (reservations, Arc::new(instance), pid)
    }

    #[tokio::test]
    async fn cancelled_stop_retains_accounting_until_child_exit() {
        let (reservations, instance, pid) = accounted_child(true).await;
        let id = instance.memory_reservation.as_ref().unwrap().id();
        let mut stop = Box::pin(instance.stop());
        assert!(futures::poll!(stop.as_mut()).is_pending());
        drop(stop);
        assert!(instance.child.lock().is_none());
        assert!(reservations.snapshot().entries.contains_key(id));

        nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(pid as i32),
            nix::sys::signal::Signal::SIGKILL,
        )
        .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while reservations.snapshot().entries.contains_key(id) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("detached cleanup must finish accounting despite a surviving Instance");
    }

    #[tokio::test]
    async fn stopped_child_finishes_accounting_with_stale_instance_references() {
        let (reservations, instance, _) = accounted_child(false).await;
        let stale = instance.clone();
        instance.stop().await.unwrap();
        assert!(reservations.snapshot().entries.is_empty());
        assert!(stale.memory_reservation.is_some());
        stale.stop().await.unwrap();
        assert!(reservations.snapshot().entries.is_empty());
    }

    #[tokio::test]
    async fn observed_child_exit_finishes_accounting_with_stale_instance_references() {
        let (reservations, instance, pid) = accounted_child(false).await;
        nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(pid as i32),
            nix::sys::signal::Signal::SIGTERM,
        )
        .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while instance.is_alive() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(reservations.snapshot().entries.is_empty());
        assert!(instance.memory_reservation.is_some());
    }

    // Compile-time validation of timeout constant bounds
    const _: () = {
        const MIN_STARTUP_TIMEOUT_SECS: u64 = 30;
        assert!(
            MIN_STARTUP_TIMEOUT_SECS >= 10,
            "Minimum timeout should be at least 10 seconds"
        );
        assert!(
            MIN_STARTUP_TIMEOUT_SECS <= 120,
            "Minimum timeout should be at most 120 seconds"
        );
    };

    #[test]
    fn test_instance_status_transitions() {
        // Test that InstanceStatus can be cloned and compared
        let status = InstanceStatus::Starting;
        assert_eq!(status, InstanceStatus::Starting);

        let status = InstanceStatus::Ready;
        assert_eq!(status, InstanceStatus::Ready);

        let status = InstanceStatus::Failed;
        assert_eq!(status, InstanceStatus::Failed);
    }

    #[test]
    fn connect_authority_reaches_the_listening_address() {
        assert_eq!(connect_authority("127.0.0.1", 8080), "127.0.0.1:8080");
        assert_eq!(connect_authority("192.0.2.10", 8080), "192.0.2.10:8080");
        assert_eq!(connect_authority("0.0.0.0", 8080), "127.0.0.1:8080");
        assert_eq!(connect_authority("::1", 8080), "[::1]:8080");
        assert_eq!(
            connect_authority("2001:db8::10", 8080),
            "[2001:db8::10]:8080"
        );
        assert_eq!(connect_authority("::", 8080), "[::1]:8080");
        assert_eq!(connect_authority("localhost", 8080), "localhost:8080");
    }

    #[test]
    fn test_instance_creation() {
        let instance = Instance::new(
            "test-id".to_string(),
            "test-model".to_string(),
            "default".to_string(),
            "127.0.0.1".to_string(),
            8080,
            "abc123".to_string(),
            false,
        );

        assert_eq!(instance.id, "test-id");
        assert_eq!(instance.model_name, "test-model");
        assert_eq!(instance.profile_id, "default");
        assert_eq!(instance.host, "127.0.0.1");
        assert_eq!(instance.port, 8080);
        assert_eq!(instance.in_flight_requests, 0);
        assert_eq!(instance.args_hash, "abc123");
        assert!(!instance.is_cold_start);
        assert!(!instance.draining.load(Ordering::Relaxed));

        // Verify mutex works (parking_lot doesn't panic)
        let status = instance.status.lock().clone();
        assert_eq!(status, InstanceStatus::Starting);
    }

    #[test]
    fn test_compute_args_hash_preserves_option_values() {
        let hash = |args: &[&str]| {
            compute_args_hash(&args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>())
        };
        assert_ne!(
            hash(&["-c", "4096", "-b", "2048"]),
            hash(&["-c", "2048", "-b", "4096"])
        );
        assert_eq!(
            hash(&["-c", "4096", "-b", "2048"]),
            hash(&["-b", "2048", "-c", "4096"])
        );
        assert_eq!(
            hash(&["--override-kv", "a=1", "--override-kv", "b=2"]),
            hash(&["--override-kv", "b=2", "--override-kv", "a=1"])
        );
        assert_ne!(
            hash(&["--override-kv", "a=1", "--override-kv", "b=2"]),
            hash(&["--override-kv", "a=1", "b=2", "--override-kv"])
        );
    }

    #[test]
    fn test_compute_args_hash_group_boundaries() {
        let hash = |args: &[&str]| {
            compute_args_hash(&args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>())
        };
        let ambiguous = [
            hash(&["-a", "b c"]),
            hash(&["-a", "b", "c"]),
            hash(&["-a b", "c"]),
        ];
        for i in 0..ambiguous.len() {
            for j in i + 1..ambiguous.len() {
                assert_ne!(ambiguous[i], ambiguous[j]);
            }
        }
        assert_ne!(hash(&["-a", "b", "c"]), hash(&["-a", "c", "b"]));
        assert_ne!(
            hash(&["leading", "-a", "value"]),
            hash(&["-a", "leading", "value"])
        );
        assert_ne!(hash(&["-a", "", "-b"]), hash(&["-a", "-b", ""]));
    }

    #[test]
    fn test_compute_args_hash_negative_and_inline_values() {
        let hash = |args: &[&str]| {
            compute_args_hash(&args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>())
        };
        for value in ["-1", "-0.5"] {
            assert_ne!(hash(&["--threads", value]), hash(&[value, "--threads"]));
        }
        assert_ne!(
            hash(&["--override-kv", "-foo=bar"]),
            hash(&["--override-kv", "-foo", "bar"])
        );
        // Direct calls keep inline tokens intact; build_pre_args expands them.
        assert_ne!(hash(&["--opt=value"]), hash(&["--opt", "value"]));
        assert_eq!(
            hash(&["--host=localhost", "-c", "4096", "--port=8080"]),
            hash(&["-c", "4096", "--host", "127.0.0.1", "--port", "9000"])
        );
        assert_eq!(
            hash(&["-c", "4096"]),
            hash(&["--port=8080", "-c", "4096", "--host=localhost"])
        );
        let profile_hash = |args: &str| {
            let profile: crate::config::Profile = serde_yaml::from_str(&format!(
                "id: test\nmodel_path: /models/test.gguf\nllama_server_args: '{args}'"
            ))
            .unwrap();
            let (args, _, _) = crate::node_state::build_pre_args(&profile);
            compute_args_hash(&args)
        };
        for value in ["value", "\"\"", "-1", "-0.5"] {
            assert_eq!(
                profile_hash(&format!("--opt={value}")),
                profile_hash(&format!("--opt {value}"))
            );
        }
        assert_ne!(
            profile_hash("--override-kv=-foo=bar"),
            profile_hash("--override-kv -foo bar")
        );
    }

    #[test]
    fn test_compute_args_hash_determinism() {
        // Same args should produce same hash
        let args1 = vec![
            "-m".to_string(),
            "/models/foo.gguf".to_string(),
            "-c".to_string(),
            "4096".to_string(),
        ];
        let args2 = vec![
            "-m".to_string(),
            "/models/foo.gguf".to_string(),
            "-c".to_string(),
            "4096".to_string(),
        ];
        assert_eq!(compute_args_hash(&args1), compute_args_hash(&args2));

        // Different args should produce different hash
        let args3 = vec![
            "-m".to_string(),
            "/models/foo.gguf".to_string(),
            "-c".to_string(),
            "8192".to_string(),
        ];
        assert_ne!(compute_args_hash(&args1), compute_args_hash(&args3));
    }

    #[test]
    fn test_compute_args_hash_filters_host_port() {
        let args_with_host_port = vec![
            "-m".to_string(),
            "/models/foo.gguf".to_string(),
            "--host".to_string(),
            "0.0.0.0".to_string(),
            "--port".to_string(),
            "8080".to_string(),
        ];
        let args_without = vec!["-m".to_string(), "/models/foo.gguf".to_string()];

        // Should produce same hash since --host and --port are filtered out
        assert_eq!(
            compute_args_hash(&args_with_host_port),
            compute_args_hash(&args_without)
        );
    }

    #[test]
    fn test_compute_args_hash_order_independent() {
        // Args in different order should produce same hash (after sorting)
        let args1 = vec![
            "-c".to_string(),
            "4096".to_string(),
            "-m".to_string(),
            "/models/foo.gguf".to_string(),
        ];
        let args2 = vec![
            "-m".to_string(),
            "/models/foo.gguf".to_string(),
            "-c".to_string(),
            "4096".to_string(),
        ];
        assert_eq!(compute_args_hash(&args1), compute_args_hash(&args2));
    }

    #[test]
    fn test_parking_lot_mutex_no_poison() {
        // parking_lot::Mutex doesn't have poisoning behavior at all
        // This test verifies we can acquire lock, release it, and acquire again
        // (std::sync::Mutex would require handling PoisonError)

        let instance = Instance::new(
            "test-id".to_string(),
            "test-model".to_string(),
            "default".to_string(),
            "127.0.0.1".to_string(),
            8080,
            "hash123".to_string(),
            false,
        );

        // Acquire and release lock multiple times
        {
            let mut status = instance.status.lock();
            *status = InstanceStatus::Ready;
        }

        {
            let status = instance.status.lock();
            assert_eq!(*status, InstanceStatus::Ready);
        }

        // With parking_lot, .lock() returns the guard directly
        // No need for .unwrap() or error handling
        let mut status = instance.status.lock();
        *status = InstanceStatus::Failed;
        drop(status);

        let status = instance.status.lock();
        assert_eq!(*status, InstanceStatus::Failed);
    }

    #[test]
    fn test_get_pid_returns_none_before_spawn() {
        let instance = Instance::new(
            "test-id".to_string(),
            "test-model".to_string(),
            "default".to_string(),
            "127.0.0.1".to_string(),
            8080,
            "hash123".to_string(),
            false,
        );
        // Before spawn, get_pid should return None
        assert!(instance.get_pid().is_none());
    }

    #[test]
    fn end_startup_log_stops_collecting_the_startup_output() {
        let instance = Instance::new(
            "test-id".to_string(),
            "test-model".to_string(),
            "default".to_string(),
            "127.0.0.1".to_string(),
            8080,
            "hash123".to_string(),
            false,
        );
        let push = |line: &str| instance.output_log.lock().push(line.to_string());

        push("0.00.000.001 I srv load_model: loading model");
        assert_eq!(instance.output_log.lock().startup.len(), 1);

        instance.end_startup_log();
        assert!(instance.output_log.lock().startup.is_empty());
        // A ready instance's output is no longer collected; its errors still are.
        push("0.10.000.001 I slot release: id 0 | task 7 | stop processing");
        push("0.10.000.002 E CUDA error: out of memory");
        assert!(instance.output_log.lock().startup.is_empty());
        assert_eq!(
            instance.output_log.lock().recent_errors().as_deref(),
            Some("CUDA error: out of memory")
        );

        // Only the latest MAX_RECENT_ERRORS errors are kept, oldest first.
        for i in 0..7 {
            push(&format!("0.20.000.00{i} E error {i}"));
        }
        assert_eq!(
            instance.output_log.lock().recent_errors().as_deref(),
            Some("error 2; error 3; error 4; error 5; error 6")
        );

        // Output other than a llama.cpp log line, such as a debugger's
        // backtrace after an abort, leaves them; another log line, after
        // which the server carried on, clears them.
        push("#0 0x00007f9daa2a08f2 in ?? () from /usr/lib/libc.so.6");
        assert_eq!(
            instance.output_log.lock().recent_errors().as_deref(),
            Some("error 2; error 3; error 4; error 5; error 6")
        );
        push("0.30.000.001 I slot release: id 0 | task 8 | stop processing");
        assert_eq!(instance.output_log.lock().recent_errors(), None);
    }

    #[test]
    fn error_message_recognizes_errors_and_aborts() {
        assert_eq!(
            error_message("0.52.946.845 E CUDA error: an illegal memory access was encountered")
                .as_deref(),
            Some("CUDA error: an illegal memory access was encountered")
        );
        // The line llama.cpp writes when it aborts, without the directory.
        assert_eq!(
            error_message("/src/llama.cpp/ggml/src/ggml-cuda/ggml-cuda.cu:111: CUDA error")
                .as_deref(),
            Some("ggml-cuda.cu:111: CUDA error")
        );
        assert_eq!(
            error_message("ggml/src/ggml.c:1234: GGML_ASSERT(a->ne[2] == b->ne[2]) failed")
                .as_deref(),
            Some("ggml.c:1234: GGML_ASSERT(a->ne[2] == b->ne[2]) failed")
        );
        // Other output, including what a debugger writes for the backtrace
        // that follows an abort.
        for line in [
            "0.52.402.355 I slot launch_slot_: id 0 | task 402 | processing task",
            "/home/user/.gdbinit:10: Error in sourced command file:",
            "#3 0x00007f9db7533d2e in ggml_abort () from /lib/libggml-base.so.0",
            "#4 ggml_abort (file=0x1 \"x\", line=111) at /src/ggml/src/ggml.c:250",
            "[Inferior 1 (process 719246) detached]",
        ] {
            assert_eq!(error_message(line), None, "{line}");
        }
    }

    #[tokio::test]
    async fn unexpected_exit_reports_the_status_and_the_last_errors() {
        // The processes exit with status 0 so the process-wide crash counter,
        // which crash_counter_classifies_exits owns, is left alone.
        async fn exit_event(id: &str, script: &str) -> serde_json::Value {
            let capture = crate::test_support::capture_logs(tracing::Level::WARN);
            let instance = Instance::new(
                id.to_string(),
                "exit-model".to_string(),
                "default".to_string(),
                "127.0.0.1".to_string(),
                8080,
                "abc123".to_string(),
                false,
            );
            instance.spawn("sh", &strings(&["-c", script])).unwrap();
            instance.end_startup_log();
            while instance.is_alive() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            for _ in 0..500 {
                let event = capture
                    .contents()
                    .lines()
                    .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
                    .find(|event| event["fields"]["event"] == "instance_exited");
                if let Some(event) = event {
                    return event;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("no instance_exited event in {}", capture.contents());
        }

        // A server that reports a CUDA error and aborts, as llama.cpp does,
        // followed by a debugger's backtrace.
        let crashed = exit_event(
            "crashed-id",
            "printf '0.10.000.001 I slot launch_slot_: id 0 | task 9\\n\
             0.10.000.002 E CUDA error: an illegal memory access was encountered\\n\
             /src/ggml/src/ggml-cuda/ggml-cuda.cu:111: CUDA error\\n\
             [Inferior 1 (process 42) detached]\\n' >&2; exit 0",
        )
        .await;
        assert_eq!(crashed["fields"]["exit_status"], "exit status: 0");
        assert_eq!(
            crashed["fields"]["error"],
            "CUDA error: an illegal memory access was encountered; ggml-cuda.cu:111: CUDA error"
        );

        // Output still in transit when the exit is noticed: a process the
        // server started keeps its stderr open and writes the error after the
        // server has exited, so the report waits for the readers.
        let late = exit_event(
            "late-id",
            "(sleep 0.2; printf '0.10.000.002 E late error\\n' >&2) & exit 0",
        )
        .await;
        assert_eq!(late["fields"]["error"], "late error");

        // Without errors since the last other log line, as after a rejected
        // request the server carried on from, the event has no error field.
        let quiet = exit_event(
            "quiet-id",
            "printf '0.10.000.001 E srv send_error: task id = 3, error: request too large\\n\
             0.10.000.002 I slot release: id 0 | task 3\\n' >&2; exit 0",
        )
        .await;
        assert_eq!(quiet["fields"]["exit_status"], "exit status: 0");
        assert!(quiet["fields"].get("error").is_none(), "{quiet}");
    }

    #[test]
    fn test_get_parsed_params_default_none() {
        let instance = Instance::new(
            "test-id".to_string(),
            "test-model".to_string(),
            "default".to_string(),
            "127.0.0.1".to_string(),
            8080,
            "hash123".to_string(),
            false,
        );
        // Before parsing, should be None
        assert!(instance.get_parsed_params().is_none());
    }

    #[test]
    fn test_parse_and_store_keeps_n_slots_only() {
        // If a future llama.cpp build drifts the spelling of the `new slot,
        // n_ctx` line (or it is missing from the buffered log), the slot-init
        // line may be the only recognized value. `has_data` must still treat
        // that as a successful parse rather than discarding n_slots and logging
        // a spurious "Failed to parse" warning.
        let instance = Instance::new(
            "test-id".to_string(),
            "test-model".to_string(),
            "default".to_string(),
            "127.0.0.1".to_string(),
            8080,
            "hash123".to_string(),
            false,
        );
        instance
            .output_log
            .lock()
            .push("5.09.925.994 I srv    load_model: initializing slots, n_slots = 4".to_string());
        instance.parse_and_store_startup_params();

        let parsed = instance
            .get_parsed_params()
            .expect("slot count alone should count as parseable data");
        assert_eq!(parsed.n_slots, Some(4));
        assert_eq!(parsed.n_ctx, None);
    }

    #[test]
    fn test_parse_llama_server_log_extracts_params() {
        let lines = vec![
            "print_info: n_ctx_train = 32768".to_string(),
            "print_info: n_vocab = 128256".to_string(),
            "print_info: arch = llama".to_string(),
        ];
        let params = parse_llama_server_log(&lines);
        assert_eq!(params.n_ctx_train, Some(32768));
        assert_eq!(params.n_vocab, Some(128256));
        assert_eq!(params.arch, Some("llama".to_string()));
    }

    #[test]
    fn test_parse_llama_server_log_consolidated_slot_init_line() {
        // Verbatim default-verbosity startup output from a current llama.cpp
        // build. The `print_info:` block is suppressed, the per-slot `new slot,
        // n_ctx` line is now trace level (so absent entirely), and both the slot
        // count and the effective context window come from one consolidated
        // info-level line. Parsing must not regress when upstream reshapes this.
        let lines = vec![
            "0.00.364.805 I cmn  common_param: common_params_print_info: verbosity = 3 (adjust with the `-lv N` CLI arg)".to_string(),
            "0.00.508.091 I srv    load_model: loading model 'Qwen/Qwen3-Embedding-8B-GGUF'".to_string(),
            "0.05.107.617 I srv    load_model: initializing, n_slots = 4, n_ctx_slot = 40960, kv_unified = 'true'".to_string(),
            "0.05.111.957 I srv  llama_server: model loaded".to_string(),
        ];
        let params = parse_llama_server_log(&lines);
        assert_eq!(params.n_ctx, Some(40960));
        assert_eq!(params.n_slots, Some(4));
        // No capacity warning is printed when requested == trained context.
        assert_eq!(params.n_ctx_train, None);
    }

    #[test]
    fn test_parse_llama_server_log_n_ctx_train_from_capping_warning() {
        // Current llama.cpp reports the trained context in the opposite-direction
        // warning: it caps a slot context that exceeds what the model was trained
        // on, rather than warning that the running context is smaller.
        let lines = vec![
            "0.04.688.112 W srv    load_model: the slot context (262144) exceeds the training context of the model (131072) - capping".to_string(),
            "0.05.107.617 I srv    load_model: initializing, n_slots = 2, n_ctx_slot = 131072, kv_unified = 'false'".to_string(),
        ];
        let params = parse_llama_server_log(&lines);
        assert_eq!(params.n_ctx_train, Some(131072));
        // The slot context reported after capping is the trained maximum.
        assert_eq!(params.n_ctx, Some(131072));
        assert_eq!(params.n_slots, Some(2));
    }

    #[test]
    fn test_parse_llama_server_log_print_info_n_ctx_train_beats_capping_warning() {
        // When the metadata block is available it remains authoritative for
        // `n_ctx_train`, ahead of either capacity warning.
        let lines = vec![
            "0.00.670.006 I print_info: n_ctx_train           = 262144".to_string(),
            "0.04.688.112 W srv    load_model: the slot context (262144) exceeds the training context of the model (131072) - capping".to_string(),
        ];
        let params = parse_llama_server_log(&lines);
        assert_eq!(params.n_ctx_train, Some(262144));
    }

    #[test]
    fn test_parse_llama_server_log_legacy_default_verbosity_format() {
        // Older llama.cpp (build ~9425) spelled the slot-init line differently
        // and logged the per-slot context window at default verbosity. Instances
        // launched against a pinned older build must keep parsing.
        let lines = vec![
            "0.04.710.907 W llama_context: n_ctx_seq (4096) < n_ctx_train (131072) -- the full capacity of the model will not be utilized".to_string(),
            "0.04.730.906 I srv    load_model: initializing slots, n_slots = 4".to_string(),
            "0.04.789.423 I slot   load_model: id  0 | task -1 | new slot, n_ctx = 4096".to_string(),
            "0.04.789.437 I slot   load_model: id  1 | task -1 | new slot, n_ctx = 4096".to_string(),
        ];
        let params = parse_llama_server_log(&lines);
        assert_eq!(params.n_ctx, Some(4096));
        assert_eq!(params.n_ctx_train, Some(131072));
        assert_eq!(params.n_slots, Some(4));
    }

    #[test]
    fn test_parse_llama_server_log_n_slots() {
        // The per-slot-init line is present at default verbosity (same tier as
        // `new slot, n_ctx`) and carries the timestamp/severity prefix; the
        // unanchored regex must still extract the resolved slot count.
        let lines = vec![
            "5.08.226.892 I srv  llama_server: n_parallel is set to auto, using n_parallel = 4 and kv_unified = true".to_string(),
            "5.09.925.994 I srv    load_model: initializing slots, n_slots = 8".to_string(),
            "5.10.028.388 I slot   load_model: id  0 | task -1 | new slot, n_ctx = 202752".to_string(),
        ];
        let params = parse_llama_server_log(&lines);
        assert_eq!(params.n_slots, Some(8));
        assert_eq!(params.n_ctx, Some(202752));
    }

    #[test]
    fn test_parse_llama_server_log_high_verbosity_prefixed_print_info() {
        // At raised verbosity (or on older builds) the `print_info:` block
        // returns, prefixed with a timestamp/severity. The unanchored regex must
        // still extract it, and `print_info: n_ctx_train` must take precedence
        // over the capacity warning's value.
        let lines = vec![
            "0.00.670.006 I print_info: arch                  = gemma4".to_string(),
            "0.00.670.006 I print_info: n_ctx_train           = 131072".to_string(),
            "0.00.670.008 I print_info: n_layer               = 35".to_string(),
            "0.04.710.907 W llama_context: n_ctx_seq (4096) < n_ctx_train (131072) -- the full capacity of the model will not be utilized".to_string(),
            "0.04.789.423 I slot   load_model: id  0 | task -1 | new slot, n_ctx = 4096".to_string(),
        ];
        let params = parse_llama_server_log(&lines);
        assert_eq!(params.arch, Some("gemma4".to_string()));
        assert_eq!(params.n_ctx_train, Some(131072));
        assert_eq!(params.n_layer, Some(35));
        assert_eq!(params.n_ctx, Some(4096));
    }

    #[test]
    fn test_parse_llama_server_log_empty() {
        let lines: Vec<String> = vec!["no matching lines here".to_string()];
        let params = parse_llama_server_log(&lines);
        // All fields should be None
        assert!(params.n_ctx_train.is_none());
        assert!(params.n_ctx.is_none());
        assert!(params.n_slots.is_none());
        assert!(params.arch.is_none());
    }

    #[test]
    fn test_parsed_model_params_default() {
        let params = ParsedModelParams::default();
        assert!(params.n_ctx_train.is_none());
        assert!(params.n_slots.is_none());
        assert!(params.n_layer.is_none());
        assert!(params.arch.is_none());
        assert!(params.model_name.is_none());
    }

    // The per-probe timeout must be positive and stay well under the minimum
    // overall startup budget, so one probe can never consume the whole budget.
    const _: () = {
        assert!(
            HEALTH_CHECK_REQUEST_TIMEOUT.as_secs() >= 1,
            "health check request timeout must be at least 1 second"
        );
        assert!(
            HEALTH_CHECK_REQUEST_TIMEOUT.as_secs() <= 30,
            "health check request timeout must stay well under the startup budget"
        );
    };

    /// Spawn a one-shot TCP server that accepts a single connection, reads the
    /// request, and replies with the given HTTP status line. Returns the
    /// `http://host:port/health` URL to probe.
    async fn spawn_oneshot_http(status_line: &'static str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let resp = format!("HTTP/1.1 {status_line}\r\nContent-Length: 0\r\n\r\n");
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.flush().await;
            }
        });
        format!("http://{addr}/health")
    }

    #[tokio::test]
    async fn probe_ready_true_on_2xx() {
        let url = spawn_oneshot_http("200 OK").await;
        let client = reqwest::Client::builder().build().unwrap();
        assert!(probe_ready(&client, &url, None, Duration::from_secs(5)).await);
    }

    #[tokio::test]
    async fn probe_ready_false_on_503() {
        let url = spawn_oneshot_http("503 Service Unavailable").await;
        let client = reqwest::Client::builder().build().unwrap();
        assert!(!probe_ready(&client, &url, None, Duration::from_secs(5)).await);
    }

    #[tokio::test]
    async fn probe_ready_false_when_unreachable() {
        // Bind then immediately drop to obtain a port nothing is listening on.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let client = reqwest::Client::builder().build().unwrap();
        let url = format!("http://{addr}/health");
        assert!(!probe_ready(&client, &url, None, Duration::from_secs(5)).await);
    }

    #[tokio::test]
    async fn probe_ready_times_out_on_stalled_server() {
        // A server that accepts connections but never sends a response. Without
        // the per-probe timeout this would block forever.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((sock, _)) = listener.accept().await {
                held.push(sock); // hold the connection open, never respond
            }
        });
        let client = reqwest::Client::builder().build().unwrap();
        let url = format!("http://{addr}/health");
        let start = Instant::now();
        let ready = probe_ready(&client, &url, None, Duration::from_millis(300)).await;
        let elapsed = start.elapsed();
        assert!(!ready, "a stalled server must not be reported ready");
        assert!(
            elapsed < Duration::from_secs(3),
            "probe must time out promptly rather than hang, took {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn crash_counter_classifies_exits() {
        // The liveness check is the single authoritative crash observer. This is
        // the only test that touches the process-global INSTANCES_CRASHED_TOTAL,
        // and both cases run sequentially here, so its exact deltas stay
        // deterministic under the parallel test harness.
        fn make_instance(id: &str) -> Instance {
            Instance::new(
                id.to_string(),
                "test-model".to_string(),
                "default".to_string(),
                "127.0.0.1".to_string(),
                8080,
                "hash123".to_string(),
                false,
            )
        }
        async fn observe_dead(instance: &Instance) -> bool {
            for _ in 0..200 {
                if !instance.is_alive() {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            false
        }

        // 1. A non-zero exit stands in for a real crash: counted exactly once,
        //    and a later liveness check on the already-observed exit (handle now
        //    `None`) must not re-count.
        let before = INSTANCES_CRASHED_TOTAL.load(Ordering::Relaxed);
        let crashed = make_instance("crash-test");
        *crashed.child.lock() = Some(
            Command::new("sh")
                .arg("-c")
                .arg("exit 1")
                .spawn()
                .expect("spawn crashing child"),
        );
        assert!(
            observe_dead(&crashed).await,
            "is_alive should observe the exit"
        );
        assert_eq!(
            INSTANCES_CRASHED_TOTAL.load(Ordering::Relaxed),
            before + 1,
            "a non-zero exit must be counted exactly once"
        );
        assert!(!crashed.is_alive());
        assert_eq!(
            INSTANCES_CRASHED_TOTAL.load(Ordering::Relaxed),
            before + 1,
            "an already-observed crash must not be re-counted"
        );

        // 2. A deliberate SIGTERM (systemd's whole-cgroup `systemctl restart`, an
        //    operator stop) is an expected shutdown, not a crash: the liveness
        //    check still observes the exit but must not count it.
        let before_term = INSTANCES_CRASHED_TOTAL.load(Ordering::Relaxed);
        let terminated = make_instance("sigterm-test");
        let sleeper = Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn sleeping child");
        let pid = sleeper.id().expect("child pid") as i32;
        *terminated.child.lock() = Some(sleeper);
        nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(pid),
            nix::sys::signal::Signal::SIGTERM,
        )
        .expect("send SIGTERM to child");
        assert!(
            observe_dead(&terminated).await,
            "is_alive should observe the SIGTERM exit"
        );
        assert_eq!(
            INSTANCES_CRASHED_TOTAL.load(Ordering::Relaxed),
            before_term,
            "a SIGTERM (deliberate stop) must not count as a crash"
        );

        // 3. A clean exit (status 0) — e.g. a llama-server that handles a
        //    shutdown signal and exits on its own before stop() takes the handle
        //    — is not a crash: observed but not counted.
        let before_clean = INSTANCES_CRASHED_TOTAL.load(Ordering::Relaxed);
        let clean = make_instance("clean-exit-test");
        *clean.child.lock() = Some(
            Command::new("sh")
                .arg("-c")
                .arg("exit 0")
                .spawn()
                .expect("spawn clean-exit child"),
        );
        assert!(
            observe_dead(&clean).await,
            "is_alive should observe the clean exit"
        );
        assert_eq!(
            INSTANCES_CRASHED_TOTAL.load(Ordering::Relaxed),
            before_clean,
            "a clean exit (status 0) must not count as a crash"
        );
    }

    #[tokio::test]
    async fn read_output_survives_non_utf8_and_continues_reading() {
        use tokio::io::AsyncWriteExt;

        let instance = Instance::new(
            "utf8-test".to_string(),
            "test-model".to_string(),
            "default".to_string(),
            "127.0.0.1".to_string(),
            8080,
            "hash123".to_string(),
            false,
        );
        let (mut writer, reader) = tokio::io::duplex(4096);
        instance.read_output(reader, "stderr");

        writer
            .write_all(b"prefix \xff\xfe suffix\r\n")
            .await
            .expect("write non-utf8 line");
        writer.flush().await.expect("flush non-utf8 line");
        // Yield so the reader processes the invalid line before the next write;
        // if the reader died, the next write would fail with BrokenPipe.
        tokio::task::yield_now().await;
        writer
            .write_all(b"0.00.448.659 E srv load_model: failed to load model\n")
            .await
            .expect("reader must keep pipe open after invalid utf-8");
        writer
            .write_all(b"tail without newline")
            .await
            .expect("write final line without newline");
        drop(writer);

        assert!(
            instance
                .output_readers
                .drained(Duration::from_secs(2))
                .await,
            "output reader should finish cleanly after EOF"
        );
        let startup = instance.output_log.lock().startup.clone();
        assert_eq!(
            startup,
            vec![
                "prefix \u{FFFD}\u{FFFD} suffix".to_string(),
                "0.00.448.659 E srv load_model: failed to load model".to_string(),
                "tail without newline".to_string(),
            ]
        );
        assert_eq!(
            instance.startup_failure_reason().as_deref(),
            Some("srv load_model: failed to load model")
        );
    }

    #[tokio::test]
    async fn read_output_bounds_oversized_line_and_keeps_reading() {
        use tokio::io::AsyncWriteExt;

        let instance = Instance::new(
            "oversized-line-test".to_string(),
            "test-model".to_string(),
            "default".to_string(),
            "127.0.0.1".to_string(),
            8080,
            "hash123".to_string(),
            false,
        );
        let (mut writer, reader) = tokio::io::duplex(128 * 1024);
        instance.read_output(reader, "stdout");

        let mut payload = vec![b'a'; MAX_OUTPUT_LINE_BYTES + 1024];
        payload.push(b'\n');
        payload.extend_from_slice(b"after huge line\n");
        writer.write_all(&payload).await.expect("write payload");
        drop(writer);

        assert!(
            instance
                .output_readers
                .drained(Duration::from_secs(2))
                .await
        );
        let startup = instance.output_log.lock().startup.clone();
        assert_eq!(startup.len(), 2);
        assert_eq!(startup[0].len(), MAX_OUTPUT_LINE_BYTES);
        assert_eq!(startup[1], "after huge line");
    }

    #[test]
    fn release_request_slot_refreshes_last_activity_only_when_idle() {
        let mut instance = Instance::new(
            "slot-activity-test".to_string(),
            "test-model".to_string(),
            "default".to_string(),
            "127.0.0.1".to_string(),
            8080,
            "hash123".to_string(),
            false,
        );
        let stale = Instant::now() - Duration::from_secs(120);
        instance.last_activity = stale;
        instance.in_flight_requests = 2;

        // Dropping from 2 to 1 leaves work in flight, so last_activity stays
        // unchanged (preserving the wedge detector's activity check).
        assert!(!instance.release_request_slot());
        assert_eq!(instance.in_flight_requests, 1);
        assert_eq!(instance.last_activity, stale);

        // Dropping from 1 to 0 transitions to idle and refreshes last_activity.
        assert!(instance.release_request_slot());
        assert_eq!(instance.in_flight_requests, 0);
        assert!(instance.last_activity > stale);
        assert!(instance.last_activity.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn wait_for_ready_refreshes_last_activity_on_ready() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut req = [0u8; 512];
                let _ = sock.read(&mut req).await;
                let _ = sock
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
            }
        });

        let mut inst = Instance::new(
            "ready-activity-test".to_string(),
            "test-model".to_string(),
            "default".to_string(),
            "127.0.0.1".to_string(),
            port,
            "hash123".to_string(),
            false,
        );
        let stale = Instant::now() - Duration::from_secs(120);
        inst.last_activity = stale;
        *inst.child.lock() = Some(
            Command::new("sleep")
                .arg("30")
                .kill_on_drop(true)
                .spawn()
                .expect("spawn sleeper"),
        );
        let inst_lock = tokio::sync::RwLock::new(inst);
        let client = reqwest::Client::new();

        Instance::wait_for_ready(&inst_lock, 5, None, &client)
            .await
            .expect("instance should become ready");

        let inst = inst_lock.read().await;
        assert!(inst.is_ready());
        assert!(inst.last_activity > stale);
        assert!(inst.last_activity.elapsed() < Duration::from_secs(5));
        inst.stop().await.unwrap();
        let _ = server.await;
    }
}
