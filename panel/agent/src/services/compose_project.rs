//! `dockpanel-agent --compose-project <json>`: move a Docker Compose project
//! that already exists in a folder on this server to another version.
//!
//! The folder is usually under `/home`, which the agent's own unit cannot see
//! (`ProtectHome=yes`). So the agent starts itself once more in a transient unit
//! and the whole deploy happens there, not one command at a time: an agent that
//! restarts in the middle (its self-update does) leaves the deploy, its rollback
//! and its lock running to the end.
//!
//! This is the operator's project, run by the real `docker compose`.
//! [`super::compose`] is the panel's own engine for its own apps.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::dotenv;
use super::files::PinnedDir;
use crate::safe_cmd::{safe_command, safe_command_unsandboxed};

pub const FLAG: &str = "--compose-project";

const ENV_FILE: &str = ".env";
/// A fixed name, so a run that was killed leaves at most one, and the next
/// run removes it.
const ENV_TEMP: &str = ".env.dockpanel-new";
const MAX_ENV_BYTES: u64 = 1024 * 1024;
const MAX_OUTPUT: usize = 20 * 1024;
const COMPOSE_FILES: [&str; 4] =
    ["compose.yaml", "compose.yml", "docker-compose.yml", "docker-compose.yaml"];

const QUICK: Duration = Duration::from_secs(60);
const PULL: Duration = Duration::from_secs(30 * 60);
const UP: Duration = Duration::from_secs(15 * 60);
/// How long a container without a healthcheck has to stay up.
const SETTLE: Duration = Duration::from_secs(10);

#[derive(Serialize, Deserialize)]
pub struct Target {
    pub directory: String,
    pub env_var: String,
    pub service: String,
}

#[derive(Serialize, Deserialize)]
pub struct DeployRequest {
    #[serde(flatten)]
    pub target: Target,
    pub version: String,
    pub health_timeout_secs: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Inspect(Target),
    Deploy(DeployRequest),
}

/// What the unit prints, and the agent answers with.
#[derive(Serialize, Deserialize)]
pub struct Reply {
    pub status: u16,
    pub body: serde_json::Value,
}

/// Why nothing was started.
#[derive(Debug)]
enum Refusal {
    Busy,
    Invalid(String),
}

impl From<String> for Refusal {
    fn from(message: String) -> Self {
        Self::Invalid(message)
    }
}

#[derive(Serialize)]
struct Inspection {
    services: Vec<String>,
    current_version: String,
}

#[derive(Serialize, Debug)]
struct Step {
    step: &'static str,
    label: String,
    status: &'static str,
    output: String,
}

#[derive(Serialize, Debug)]
struct Report {
    success: bool,
    previous_version: String,
    rolled_back: bool,
    error: Option<String>,
    steps: Vec<Step>,
}

/// Run `action` in a transient unit and return what it answered. There is no
/// timeout here: every step inside has its own, and stopping the unit from
/// outside would leave the project between two versions.
pub async fn outside_sandbox(action: &Action) -> Result<Reply, String> {
    let request = serde_json::to_string(action).map_err(|e| e.to_string())?;
    let out = safe_command_unsandboxed(super::app_process::AGENT_BIN, &[])
        .args([FLAG, &request])
        .output()
        .await
        .map_err(|e| format!("Could not start systemd-run: {e}"))?;
    serde_json::from_slice(&out.stdout).map_err(|_| {
        let detail = String::from_utf8_lossy(&out.stderr);
        format!("The compose project helper did not finish: {}", tail(detail.trim(), 500))
    })
}

/// The other side of [`outside_sandbox`]. Returns the exit code.
pub async fn run(args: &[String]) -> i32 {
    let Some(Ok(action)) = args.first().map(|a| serde_json::from_str::<Action>(a)) else {
        eprintln!("{FLAG} is only for the agent itself");
        return 2;
    };
    let result = match &action {
        Action::Inspect(target) => inspect(target).await.map(|i| serde_json::json!(i)),
        Action::Deploy(request) => deploy(request).await.map(|r| serde_json::json!(r)),
    };
    let (status, body) = match result {
        Ok(body) => (200, body),
        Err(Refusal::Busy) => (
            409,
            serde_json::json!({ "error": "A deploy of this folder is already running" }),
        ),
        Err(Refusal::Invalid(e)) => (422, serde_json::json!({ "error": e })),
    };
    println!("{}", serde_json::json!(Reply { status, body }));
    0
}

// ── Validation ─────────────────────────────────────────────────────────────

fn is_valid_env_var(name: &str) -> bool {
    name.len() <= 64
        && name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Set in the environment of `docker compose` itself (see [`Project::compose`]),
/// where they would win over the same name in `.env`, or read by it as settings.
fn is_reserved_env_var(name: &str) -> bool {
    matches!(name, "PATH" | "HOME" | "PWD") || name.starts_with("DOCKER_") || name.starts_with("COMPOSE_")
}

fn is_valid_service(name: &str) -> bool {
    name.len() <= 128
        && name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
}

/// A docker image tag.
fn is_valid_version(version: &str) -> bool {
    version.len() <= 128
        && version.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
        && version.chars().all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c))
}

/// The folder, without trailing or doubled slashes.
fn checked_directory(directory: &str) -> Result<PathBuf, String> {
    let path = Path::new(directory);
    if !path.is_absolute()
        || directory.len() > 1024
        || directory.chars().any(char::is_control)
        || path.components().any(|c| c == Component::ParentDir)
    {
        return Err("The folder must be an absolute path without '..'".into());
    }
    Ok(path.components().collect())
}

fn check_target(target: &Target) -> Result<PathBuf, String> {
    if !is_valid_env_var(&target.env_var) {
        return Err("The variable name may hold only letters, digits and '_'".into());
    }
    if is_reserved_env_var(&target.env_var) {
        return Err(format!("{} cannot hold the version: Docker uses that name itself", target.env_var));
    }
    if !is_valid_service(&target.service) {
        return Err("The service name is not valid".into());
    }
    checked_directory(&target.directory)
}

fn check_deploy(request: &DeployRequest) -> Result<(), String> {
    if !is_valid_version(&request.version) {
        return Err("The version is not a valid Docker tag".into());
    }
    if !(10..=900).contains(&request.health_timeout_secs) {
        return Err("The health timeout must be between 10 and 900 seconds".into());
    }
    Ok(())
}

// ── The .env file ──────────────────────────────────────────────────────────

/// The last `max` bytes of `text`, on a character boundary.
fn tail(text: &str, max: usize) -> &str {
    let mut from = text.len().saturating_sub(max);
    while !text.is_char_boundary(from) {
        from += 1;
    }
    &text[from..]
}

/// Removes what docker may print of a `.env`: its values, the text Compose
/// quotes from a file it cannot read, and the pieces of a password with a `$`
/// in it that Compose takes for the names of unset variables.
struct Scrubber {
    values: Vec<String>,
    dollar_names: Vec<String>,
}

impl Scrubber {
    fn new(env: &[u8], version_var: &str) -> Self {
        let text = String::from_utf8_lossy(env);
        let mut values: Vec<String> = dotenv::entries(env)
            .unwrap_or_default()
            .iter()
            .filter(|e| e.key != version_var)
            .flat_map(|e| {
                // The pieces too: Compose expands `$NAME` and `\\` in a value.
                let value = e.value(env).into_owned();
                let pieces: Vec<_> = value.split(['$', '\\']).map(str::to_string).collect();
                pieces.into_iter().chain([value])
            })
            // Shorter ones are ports, "true" and the like: removing them would
            // hide nothing and garble every message.
            .filter(|v| v.len() >= 6)
            .collect();
        values.sort_by_key(|v| std::cmp::Reverse(v.len()));
        let dollar_names = text
            .split('$')
            .skip(1)
            .map(|s| s.trim_start_matches('{'))
            .map(|s| s.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').collect())
            .filter(|n: &String| !n.is_empty())
            .collect();
        Self { values, dollar_names }
    }

    fn clean(&self, output: &str) -> String {
        let mut out = String::new();
        for line in output.lines() {
            if let Some(at) = line.find("failed to read ") {
                let end = line[at..].find(": ").map_or(line.len(), |n| at + n);
                out.push_str(&line[..end]);
                break;
            }
            let unset = line.contains("variable is not set")
                && self.dollar_names.iter().any(|n| line.contains(&format!("\"{n}\\\"")) || line.contains(&format!("\"{n}\"")));
            if !unset {
                out.push_str(line);
                out.push('\n');
            }
        }
        for value in &self.values {
            out = out.replace(value.as_str(), "***");
        }
        tail(out.trim_end(), MAX_OUTPUT).to_string()
    }
}

fn read_env(dir: &PinnedDir) -> Result<Vec<u8>, String> {
    let path = dir.entry(ENV_FILE).map_err(|e| e.to_string())?;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| match e.raw_os_error() {
            Some(libc::ENOENT) => "There is no .env file in this folder".to_string(),
            Some(libc::ELOOP) => "The .env file is a symbolic link, which is not supported".to_string(),
            _ => format!("The .env file cannot be read: {e}"),
        })?;
    let meta = file.metadata().map_err(|e| format!("The .env file cannot be read: {e}"))?;
    if !meta.is_file() {
        return Err(".env is not a file".into());
    }
    let mut text = Vec::new();
    file.take(MAX_ENV_BYTES + 1)
        .read_to_end(&mut text)
        .map_err(|e| format!("The .env file cannot be read: {e}"))?;
    if text.len() as u64 > MAX_ENV_BYTES {
        return Err("The .env file is larger than 1 MB".into());
    }
    Ok(text)
}

/// Replace `.env` in one step, with the owner, group and mode it has now.
fn write_env(dir: &PinnedDir, text: &[u8]) -> Result<(), String> {
    let attempt = || -> std::io::Result<()> {
        let path = dir.entry(ENV_FILE)?;
        let temp = dir.entry(ENV_TEMP)?;
        let meta = std::fs::symlink_metadata(&path)?;
        if !meta.is_file() {
            return Err(std::io::Error::other("it is not a regular file"));
        }
        dir.remove(ENV_TEMP)?;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)?;
        file.write_all(text)?;
        std::os::unix::fs::fchown(&file, Some(meta.uid()), Some(meta.gid()))?;
        file.set_permissions(std::fs::Permissions::from_mode(meta.mode() & 0o7777))?;
        file.sync_all()?;
        std::fs::rename(&temp, &path)
    };
    attempt().map_err(|e| {
        let _ = dir.remove(ENV_TEMP);
        format!("The .env file could not be written: {e}")
    })
}

/// `.env` as it was before the deploy. An edit the operator made to another
/// line while the deploy ran is kept.
fn restored_env(now: &[u8], written: &[u8], before: &[u8], version_var: &str) -> Vec<u8> {
    if now != written
        && let (Ok(entry), Ok(old)) =
            (dotenv::single(now, version_var), dotenv::single(before, version_var))
    {
        return entry.replaced(now, &old.value(before));
    }
    before.to_vec()
}

// ── docker compose ─────────────────────────────────────────────────────────

struct Output {
    ok: bool,
    stdout: String,
    stderr: String,
}

impl Output {
    fn all(&self) -> String {
        format!("{}\n{}", self.stderr.trim_end(), self.stdout.trim_end())
    }
}

/// Run to completion. On a timeout the whole process group goes: `docker
/// compose` is a plugin in a process of its own, which outlives its parent.
async fn finish(mut cmd: tokio::process::Command, limit: Duration) -> Result<Output, String> {
    cmd.process_group(0)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let child = cmd.spawn().map_err(|e| format!("docker could not be started: {e}"))?;
    let group = child.id().and_then(|id| rustix::process::Pid::from_raw(id as i32));
    let signal = |signal| {
        if let Some(group) = group {
            let _ = rustix::process::kill_process_group(group, signal);
        }
    };
    let done = child.wait_with_output();
    tokio::pin!(done);
    match tokio::time::timeout(limit, &mut done).await {
        Ok(Ok(out)) => Ok(Output {
            ok: out.status.success(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        }),
        Ok(Err(e)) => Err(format!("docker failed: {e}")),
        Err(_) => {
            signal(rustix::process::Signal::TERM);
            let _ = tokio::time::timeout(SETTLE, &mut done).await;
            signal(rustix::process::Signal::KILL);
            Err(format!("docker did not finish within {} seconds", limit.as_secs()))
        }
    }
}

/// The image of every service, from `docker compose config --format json`.
fn service_images(config: &str) -> Result<BTreeMap<String, Option<String>>, String> {
    #[derive(Deserialize)]
    struct Config {
        #[serde(default)]
        services: BTreeMap<String, Service>,
    }
    #[derive(Deserialize)]
    struct Service {
        image: Option<String>,
    }
    // No detail: serde quotes the text it stumbles over, which holds the .env.
    let config: Config = serde_json::from_str(config)
        .map_err(|_| "docker compose answered something unexpected".to_string())?;
    Ok(config.services.into_iter().map(|(name, s)| (name, s.image)).collect())
}

struct Project<'a> {
    path: PathBuf,
    dir: PinnedDir,
    target: &'a Target,
}

/// What a project looks like before anything is changed.
struct Current {
    env: Vec<u8>,
    version: String,
    images: BTreeMap<String, Option<String>>,
    scrub: Scrubber,
}

impl<'a> Project<'a> {
    fn open(target: &'a Target) -> Result<Self, String> {
        let path = check_target(target)?;
        let missing = || format!("There is no folder {} on this server", path.display());
        let real = path.canonicalize().map_err(|_| missing())?;
        let dir = PinnedDir::open(&real).map_err(|_| missing())?;
        Ok(Self { path, dir, target })
    }

    /// Held on the folder itself: it covers every spelling of the path, ends
    /// with the process, and leaves no file behind.
    fn lock(&self) -> Result<std::fs::File, Refusal> {
        use rustix::fs::{flock, FlockOperation};
        let file = std::fs::File::open(self.dir.proc_path())
            .map_err(|e| format!("The folder cannot be opened: {e}"))?;
        match flock(&file, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => Ok(file),
            Err(rustix::io::Errno::WOULDBLOCK) => Err(Refusal::Busy),
            Err(e) => Err(format!("The folder cannot be locked: {e}").into()),
        }
    }

    /// `docker compose …` as if typed in the folder by its owner. A variable
    /// set here wins over the same name in `.env`, so there are only these.
    /// `HOME` is the owner's because Compose expands `~` in volume paths with
    /// it: root's would mount an empty `/root/data` in place of their data.
    /// `PWD` keeps the folder's own name when it is reached through a symlink,
    /// and Compose takes the project's name from that.
    fn compose(&self, args: &[&str]) -> tokio::process::Command {
        let home = std::fs::metadata(self.dir.proc_path())
            .ok()
            .and_then(|m| super::accounts::home_of(m.uid()));
        let mut cmd = safe_command("docker");
        cmd.env_remove("LANG").env_remove("LC_ALL");
        if let Some(home) = home {
            cmd.env("HOME", home);
        }
        cmd.env("PWD", &self.path).current_dir(&self.path);
        cmd.args(["compose", "--ansi", "never"]).args(args);
        cmd
    }

    async fn images(&self, scrub: &Scrubber) -> Result<BTreeMap<String, Option<String>>, String> {
        let out = finish(self.compose(&["config", "--format", "json"]), QUICK).await?;
        if !out.ok {
            let detail = scrub.clean(&out.stderr);
            return Err(format!("docker compose cannot read this project: {}", tail(&detail, 1000)));
        }
        service_images(&out.stdout)
    }

    async fn current(&self) -> Result<Current, String> {
        let env = read_env(&self.dir)?;
        // Compose would go on looking in the folders above.
        let has_file = COMPOSE_FILES
            .iter()
            .any(|f| self.dir.entry(f).is_ok_and(|p| p.is_file()));
        if !has_file && dotenv::single(&env, "COMPOSE_FILE").is_err() {
            return Err("There is no compose file (compose.yml) in this folder".into());
        }
        let var = &self.target.env_var;
        let version = dotenv::single(&env, var)?.value(&env).into_owned();
        // Most likely the wrong variable, so its value may be a secret.
        if !version.is_empty() && !is_valid_version(&version) {
            return Err(format!("The value of {var} in the .env file is not a version"));
        }
        let scrub = Scrubber::new(&env, var);
        let images = self.images(&scrub).await?;
        if !images.contains_key(&self.target.service) {
            return Err(format!("The compose project has no service called {}", self.target.service));
        }
        Ok(Current { env, version, images, scrub })
    }

    /// Wait until every container of the service is well. The text says how
    /// they were at the end.
    async fn wait_healthy(&self, limit: Duration) -> Result<String, String> {
        let started = tokio::time::Instant::now();
        let mut watch = HealthWatch::new(limit);
        loop {
            let containers = self.containers().await;
            match watch.observe(started.elapsed(), containers.as_deref().unwrap_or_default()) {
                Verdict::Ready => return Ok(describe(containers.as_deref().unwrap_or_default())),
                Verdict::Failed(why) => return Err(why),
                Verdict::Waiting => tokio::time::sleep(Duration::from_secs(1)).await,
            }
        }
    }

    async fn containers(&self) -> Result<Vec<Container>, String> {
        let ids = finish(self.compose(&["ps", "-a", "-q", &self.target.service]), QUICK).await?;
        if !ids.ok || ids.stdout.trim().is_empty() {
            return Ok(Vec::new());
        }
        let mut cmd = safe_command("docker");
        cmd.args(["inspect", "--type", "container", "--format", INSPECT_FORMAT]);
        cmd.args(ids.stdout.split_whitespace());
        parse_containers(&finish(cmd, QUICK).await?.stdout)
    }

    async fn logs(&self) -> String {
        let args = ["logs", "--no-color", "--tail", "50", &self.target.service];
        match finish(self.compose(&args), QUICK).await {
            Ok(out) => out.all(),
            Err(e) => e,
        }
    }
}

// ── Health ─────────────────────────────────────────────────────────────────

const INSPECT_FORMAT: &str = r#"{"name":{{json .Name}},"status":{{json .State.Status}},"exit_code":{{.State.ExitCode}},"started_at":{{json .State.StartedAt}},"restarts":{{.RestartCount}},"health":{{if .State.Health}}{{json .State.Health.Status}}{{else}}null{{end}},"oneoff":{{json (index .Config.Labels "com.docker.compose.oneoff")}}}"#;

#[derive(Deserialize, Clone, Debug, PartialEq)]
struct Container {
    name: String,
    status: String,
    exit_code: i64,
    started_at: String,
    restarts: i64,
    health: Option<String>,
    oneoff: String,
}

impl Container {
    fn has_healthcheck(&self) -> bool {
        self.health.as_deref().is_some_and(|h| h != "none")
    }

    fn state(&self) -> String {
        let name = self.name.trim_start_matches('/');
        match &self.health {
            Some(h) if self.status == "running" && self.has_healthcheck() => format!("{name} is running, {h}"),
            _ if self.status == "exited" => format!("{name} has exited with code {}", self.exit_code),
            _ => format!("{name} is {}", self.status),
        }
    }
}

/// One container per line; `docker compose run` ones are not the service.
fn parse_containers(inspected: &str) -> Result<Vec<Container>, String> {
    inspected
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str::<Container>(l).map_err(|e| e.to_string()))
        .filter(|c| !c.as_ref().is_ok_and(|c| c.oneoff.eq_ignore_ascii_case("true")))
        .collect()
}

fn describe(containers: &[Container]) -> String {
    if containers.is_empty() {
        return "the service has no container".into();
    }
    containers.iter().map(Container::state).collect::<Vec<_>>().join(", ")
}

#[derive(Debug, PartialEq)]
enum Verdict {
    Ready,
    Waiting,
    Failed(String),
}

/// A container's name, when it was last started and how often it restarted.
type ContainerRun = (String, String, i64);

struct HealthWatch {
    limit: Duration,
    /// Since when the containers without a healthcheck are the same ones, in
    /// the same run.
    settling: Option<(Vec<ContainerRun>, Duration)>,
}

impl HealthWatch {
    fn new(limit: Duration) -> Self {
        Self { limit, settling: None }
    }

    fn observe(&mut self, now: Duration, containers: &[Container]) -> Verdict {
        // A restart policy shows as "restarting"; "exited" is final.
        if containers.iter().any(|c| matches!(c.status.as_str(), "exited" | "dead")) {
            return Verdict::Failed(describe(containers));
        }
        let well = |c: &Container| {
            c.status == "running" && (!c.has_healthcheck() || c.health.as_deref() == Some("healthy"))
        };
        let late = now >= self.limit;
        if containers.is_empty() || !containers.iter().all(well) {
            self.settling = None;
            return match late {
                true => Verdict::Failed(format!(
                    "{} after {} seconds",
                    describe(containers),
                    self.limit.as_secs()
                )),
                false => Verdict::Waiting,
            };
        }
        let runs: Vec<_> = containers
            .iter()
            .filter(|c| !c.has_healthcheck())
            .map(|c| (c.name.clone(), c.started_at.clone(), c.restarts))
            .collect();
        if runs.is_empty() {
            return Verdict::Ready;
        }
        match &self.settling {
            Some((seen, since)) if *seen == runs => match now.saturating_sub(*since) >= SETTLE {
                true => Verdict::Ready,
                // Not cut short by the limit: this ends within SETTLE anyway.
                false => Verdict::Waiting,
            },
            Some(_) if late => Verdict::Failed(format!("{}, but keeps restarting", describe(containers))),
            _ => {
                self.settling = Some((runs, now));
                Verdict::Waiting
            }
        }
    }
}

// ── Inspect and deploy ─────────────────────────────────────────────────────

async fn inspect(target: &Target) -> Result<Inspection, Refusal> {
    let current = Project::open(target)?.current().await?;
    Ok(Inspection {
        services: current.images.into_keys().collect(),
        current_version: current.version,
    })
}

/// The services to pull: those the new version changes, and the one the deploy
/// is about even when it is deployed again under the same tag. The others stay
/// as they are, or a `postgres:latest` would move with every deploy and not
/// come back with a rollback.
fn to_pull(
    service: &str,
    before: &BTreeMap<String, Option<String>>,
    after: &BTreeMap<String, Option<String>>,
) -> Vec<String> {
    after
        .iter()
        .filter(|(name, image)| image.is_some() && (*name == service || before.get(*name) != Some(*image)))
        .map(|(name, _)| name.clone())
        .collect()
}

#[derive(Clone, Copy, PartialEq, PartialOrd, Debug)]
enum Stage {
    SetVersion,
    Pull,
    Up,
    Health,
}

/// A failure before `up` left the running containers alone, so putting `.env`
/// back is the whole rollback.
fn must_restart_old(failed_at: Stage) -> bool {
    failed_at >= Stage::Up
}

struct Deploy<'a> {
    project: Project<'a>,
    request: &'a DeployRequest,
    before: Current,
    steps: Vec<Step>,
}

impl Deploy<'_> {
    fn record(&mut self, step: &'static str, label: String, ok: bool, output: &str) {
        self.steps.push(Step {
            step,
            label,
            status: if ok { "done" } else { "error" },
            output: self.before.scrub.clean(output),
        });
        // Leading white space to the JSON that follows. It keeps the unit's
        // output file fresh, which is otherwise swept as abandoned after an hour.
        println!();
        let _ = std::io::stdout().flush();
    }

    /// Record a command as a step; its error is a sentence for the operator.
    fn command(
        &mut self,
        step: &'static str,
        label: String,
        result: Result<Output, String>,
        failure: &str,
    ) -> Result<(), String> {
        let (ok, output, error) = match result {
            Ok(out) if out.ok => (true, out.all(), String::new()),
            Ok(out) => {
                let last = self.before.scrub.clean(&out.stderr);
                let last = last.lines().last().unwrap_or_default();
                (false, out.all(), format!("{failure}: {}", tail(last, 500)))
            }
            Err(e) => (false, e.clone(), format!("{failure}: {e}")),
        };
        self.record(step, label, ok, &output);
        if ok { Ok(()) } else { Err(error) }
    }

    async fn set_version(&mut self, written: &[u8]) -> Result<Vec<String>, String> {
        write_env(&self.project.dir, written)?;
        let after = self.project.images(&self.before.scrub).await?;
        if self.request.version != self.before.version && after == self.before.images {
            return Err(format!(
                "No image in the compose file uses {}, so changing it deploys nothing",
                self.project.target.env_var
            ));
        }
        Ok(to_pull(&self.project.target.service, &self.before.images, &after))
    }

    async fn forward(&mut self, written: &[u8]) -> Result<(), (Stage, String)> {
        let version = &self.request.version;
        let service = &self.project.target.service;

        let label = format!("Set {} to {version}", self.project.target.env_var);
        let result = self.set_version(written).await;
        let output = result.as_ref().err().cloned().unwrap_or_default();
        self.record("set_version", label, result.is_ok(), &output);
        let services = result.map_err(|e| (Stage::SetVersion, e))?;

        let label = format!("Pull {version}");
        if services.is_empty() {
            self.record("pull", label, true, "No service has an image to pull");
        } else {
            let mut args = vec!["pull", "--"];
            args.extend(services.iter().map(String::as_str));
            let result = finish(self.project.compose(&args), PULL).await;
            self.command("pull", label, result, &format!("Version {version} could not be pulled"))
                .map_err(|e| (Stage::Pull, e))?;
        }

        let result = self.up().await;
        self.command("up", format!("Start {version}"), result, &format!("Version {version} could not be started"))
            .map_err(|e| (Stage::Up, e))?;

        let label = format!("Wait for {service}");
        match self.project.wait_healthy(self.limit()).await {
            Ok(state) => {
                self.record("health", label, true, &state);
                Ok(())
            }
            Err(state) => {
                let logs = self.project.logs().await;
                self.record("health", label, false, &format!("{state}\n\n{logs}"));
                Err((Stage::Health, format!("Version {version} did not become healthy: {state}")))
            }
        }
    }

    fn limit(&self) -> Duration {
        Duration::from_secs(self.request.health_timeout_secs)
    }

    /// `--no-build`: a compose file with both `build:` and `image:` would
    /// otherwise build whatever source lies in the folder and call it the version.
    async fn up(&self) -> Result<Output, String> {
        finish(self.project.compose(&["up", "-d", "--no-build"]), UP).await
    }

    /// Put the previous version back. `Ok` only when it is known to be up, or
    /// was never replaced.
    async fn back(&mut self, failed_at: Stage, written: &[u8]) -> Result<(), String> {
        let label = match self.before.version.as_str() {
            "" => "Put the previous version back".to_string(),
            version => format!("Put {version} back"),
        };
        let now = read_env(&self.project.dir);
        let now = now.as_deref().unwrap_or(written);
        let old = restored_env(now, written, &self.before.env, &self.project.target.env_var);
        if let Err(e) = write_env(&self.project.dir, &old) {
            self.record("rollback", label, false, &e);
            return Err(e);
        }
        if !must_restart_old(failed_at) {
            self.record("rollback", label, true, "The running containers were not touched");
            return Ok(());
        }
        let (ok, output) = match self.up().await {
            Ok(out) if out.ok => match self.project.wait_healthy(self.limit()).await {
                Ok(state) => (true, format!("{}\n{state}", out.all())),
                Err(state) => (false, format!("{}\n{state}", out.all())),
            },
            Ok(out) => (false, out.all()),
            Err(e) => (false, e),
        };
        self.record("rollback", label, ok, &output);
        if ok { Ok(()) } else { Err("the previous version did not come back up".into()) }
    }
}

async fn deploy(request: &DeployRequest) -> Result<Report, Refusal> {
    check_deploy(request)?;
    let project = Project::open(&request.target)?;
    let _lock = project.lock()?;
    let before = project.current().await?;
    let written = dotenv::single(&before.env, &request.target.env_var)?
        .replaced(&before.env, &request.version);
    let previous_version = before.version.clone();

    let mut deploy = Deploy { project, request, before, steps: Vec::new() };
    deploy.record("prepare", "Check the project".into(), true, "");
    let (rolled_back, error) = match deploy.forward(&written).await {
        Ok(()) => (false, None),
        Err((stage, error)) => match deploy.back(stage, &written).await {
            Ok(()) => (true, Some(error)),
            Err(e) => (false, Some(format!("{error}. Rollback failed: {e}"))),
        },
    };
    Ok(Report {
        success: error.is_none(),
        previous_version,
        rolled_back,
        error,
        steps: deploy.steps,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(directory: &str) -> Target {
        Target { directory: directory.into(), env_var: "IMAGE_TAG".into(), service: "app".into() }
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("dp-compose-{name}-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn hostile_settings_are_refused() {
        for ok in ["/srv/app", "/home/me/my app", "/srv/a..b"] {
            assert!(check_target(&target(ok)).is_ok(), "{ok}");
        }
        for bad in ["", "app", "./app", "/srv/../etc", "/srv/..", "/srv/a\nb", "/srv/a\0b"] {
            assert!(check_target(&target(bad)).is_err(), "{bad:?}");
        }
        assert_eq!(checked_directory("/srv//app/").unwrap().as_os_str(), "/srv/app");

        for bad in ["", "1A", "A-B", "A=B", "A B", "É", "PATH", "HOME", "DOCKER_HOST", "COMPOSE_FILE", &"A".repeat(65)] {
            assert!(check_target(&Target { env_var: bad.into(), ..target("/srv") }).is_err(), "{bad:?}");
        }
        for bad in ["", "-a", "--all", ".a", "a b", "a/b", "a;b", "$a", &"a".repeat(129)] {
            assert!(check_target(&Target { service: bad.into(), ..target("/srv") }).is_err(), "{bad:?}");
        }
        for ok in ["1.5.0", "_x", "latest", "1.0-rc.1", &"a".repeat(128)] {
            assert!(is_valid_version(ok), "{ok:?}");
        }
        for bad in ["", "-1", ".1", "1:2", "1/2", "1\n", "1 2", "$(x)", "1#", &"a".repeat(129)] {
            assert!(!is_valid_version(bad), "{bad:?}");
        }
    }

    #[test]
    fn the_env_file_keeps_its_mode_and_is_never_a_symlink() {
        let path = scratch("env");
        let env = path.join(".env");
        std::fs::write(&env, "IMAGE_TAG=1\n").unwrap();
        std::fs::set_permissions(&env, std::fs::Permissions::from_mode(0o640)).unwrap();
        std::fs::write(path.join(ENV_TEMP), "left by a killed run").unwrap();
        let dir = PinnedDir::open(&path).unwrap();
        write_env(&dir, b"IMAGE_TAG=2\n").unwrap();
        assert_eq!(read_env(&dir).unwrap(), b"IMAGE_TAG=2\n");
        assert_eq!(std::fs::metadata(&env).unwrap().mode() & 0o7777, 0o640);
        assert!(!path.join(ENV_TEMP).exists());

        std::fs::rename(&env, path.join("real")).unwrap();
        std::os::unix::fs::symlink("real", &env).unwrap();
        assert!(read_env(&dir).unwrap_err().contains("symbolic link"));
        assert!(write_env(&dir, b"x").is_err());
        assert_eq!(std::fs::read(path.join("real")).unwrap(), b"IMAGE_TAG=2\n");
        std::fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn a_rollback_keeps_an_edit_made_meanwhile() {
        let (before, written) = (b"IMAGE_TAG=1\nA=x\n", b"IMAGE_TAG=2\nA=x\n");
        assert_eq!(restored_env(written, written, before, "IMAGE_TAG"), before);
        assert_eq!(restored_env(b"IMAGE_TAG=2\nA=y\n", written, before, "IMAGE_TAG"), b"IMAGE_TAG=1\nA=y\n");
        assert_eq!(restored_env(b"", written, before, "IMAGE_TAG"), before);
    }

    #[test]
    fn output_holds_nothing_of_the_env_file() {
        let env = b"IMAGE_TAG=1.5.0-beta\nPASSWORD=\"ab$hunter2\"\nPORT=3000\n";
        let scrub = Scrubber::new(env, "IMAGE_TAG");
        let clean = |s: &str| scrub.clean(s);
        assert_eq!(clean("app:1.5.0-beta on 3000"), "app:1.5.0-beta on 3000");
        assert_eq!(clean("login with ab$hunter2 failed"), "login with *** failed");
        assert_eq!(Scrubber::new(b"P='hunter2$x'", "V").clean("is hunter2"), "is ***");
        assert_eq!(clean("msg=\"The \\\"hunter2\\\" variable is not set.\"\nrest"), "rest");
        assert_eq!(clean("The \"OTHER\" variable is not set."), "The \"OTHER\" variable is not set.");
        assert_eq!(clean("failed to read /srv/.env: line 3: near \"hunter2\nmore"), "failed to read /srv/.env");
        assert!(clean(&"é".repeat(MAX_OUTPUT)).len() <= MAX_OUTPUT);
    }

    #[test]
    fn only_what_the_version_changes_is_pulled() {
        let images = |tag: &str| {
            service_images(&format!(
                r#"{{"name":"x","services":{{"app":{{"image":"a:{tag}"}},"job":{{"image":"a:{tag}"}},"db":{{"image":"pg:latest"}},"local":{{"build":{{}}}}}}}}"#
            ))
            .unwrap()
        };
        assert_eq!(to_pull("app", &images("1"), &images("2")), ["app", "job"]);
        assert_eq!(to_pull("app", &images("1"), &images("1")), ["app"]);
        assert!(to_pull("local", &images("1"), &images("1")).is_empty());
        assert!(!service_images("PASSWORD=x").unwrap_err().contains("PASSWORD"));
    }

    #[test]
    fn containers_are_read_from_inspect() {
        let line = |name: &str, health: &str, oneoff: &str| {
            format!(r#"{{"name":"/{name}","status":"running","exit_code":0,"started_at":"t1","restarts":0,"health":{health},"oneoff":"{oneoff}"}}"#)
        };
        let text = [line("a", "\"healthy\"", "False"), line("b", "null", ""), line("c", "null", "True")].join("\n");
        let found = parse_containers(&text).unwrap();
        assert_eq!(found.iter().map(Container::state).collect::<Vec<_>>(), ["a is running, healthy", "b is running"]);
        assert!(parse_containers("\n").unwrap().is_empty());
        assert!(parse_containers("Error: no such object").is_err());
    }

    fn container(status: &str, health: Option<&str>, started_at: &str) -> Container {
        Container {
            name: "/app-1".into(),
            status: status.into(),
            exit_code: 1,
            started_at: started_at.into(),
            restarts: 0,
            health: health.map(Into::into),
            oneoff: "False".into(),
        }
    }

    #[test]
    fn a_healthcheck_decides_within_the_limit() {
        let at = Duration::from_secs;
        let mut watch = HealthWatch::new(at(30));
        assert_eq!(watch.observe(at(0), &[]), Verdict::Waiting);
        assert_eq!(watch.observe(at(1), &[container("running", Some("starting"), "a")]), Verdict::Waiting);
        // A slow start can be unhealthy first and healthy later.
        assert_eq!(watch.observe(at(9), &[container("running", Some("unhealthy"), "a")]), Verdict::Waiting);
        assert_eq!(watch.observe(at(12), &[container("running", Some("healthy"), "a")]), Verdict::Ready);
        let both = [container("running", Some("healthy"), "a"), container("running", Some("starting"), "a")];
        assert_eq!(watch.observe(at(13), &both), Verdict::Waiting);
        assert!(matches!(watch.observe(at(30), &both), Verdict::Failed(_)));
        assert!(matches!(watch.observe(at(30), &[]), Verdict::Failed(_)));
        assert!(matches!(watch.observe(at(1), &[container("exited", None, "a")]), Verdict::Failed(_)));
    }

    #[test]
    fn without_a_healthcheck_ten_quiet_seconds_decide() {
        let at = Duration::from_secs;
        let mut watch = HealthWatch::new(at(15));
        assert_eq!(watch.observe(at(1), &[container("running", None, "a")]), Verdict::Waiting);
        assert_eq!(watch.observe(at(8), &[container("restarting", None, "a")]), Verdict::Waiting);
        assert_eq!(watch.observe(at(9), &[container("running", None, "b")]), Verdict::Waiting);
        // Past the limit, but still inside its ten seconds.
        assert_eq!(watch.observe(at(16), &[container("running", None, "b")]), Verdict::Waiting);
        assert_eq!(watch.observe(at(19), &[container("running", None, "b")]), Verdict::Ready);

        let mut watch = HealthWatch::new(at(15));
        assert_eq!(watch.observe(at(10), &[container("running", None, "a")]), Verdict::Waiting);
        assert!(matches!(watch.observe(at(16), &[container("running", None, "b")]), Verdict::Failed(_)));
    }

    #[test]
    fn the_old_containers_are_started_again_only_when_they_were_replaced() {
        assert!(!must_restart_old(Stage::SetVersion));
        assert!(!must_restart_old(Stage::Pull));
        assert!(must_restart_old(Stage::Up));
        assert!(must_restart_old(Stage::Health));
    }

    #[test]
    fn a_request_survives_the_trip_to_the_unit() {
        let body = r#"{"directory":"/srv/a $HOME %h","env_var":"T","service":"app","version":"1","health_timeout_secs":10}"#;
        let action = Action::Deploy(serde_json::from_str(body).unwrap());
        let Action::Deploy(back) = serde_json::from_str(&serde_json::to_string(&action).unwrap()).unwrap() else {
            panic!("another action")
        };
        assert_eq!((back.target.directory.as_str(), back.health_timeout_secs), ("/srv/a $HOME %h", 10));
    }

    #[tokio::test]
    async fn a_second_deploy_of_the_folder_is_refused() {
        let path = scratch("lock");
        let link = path.with_extension("link");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        let (first, second) = (target(path.to_str().unwrap()), target(link.to_str().unwrap()));
        let held = Project::open(&first).unwrap().lock().unwrap();
        assert!(matches!(Project::open(&second).unwrap().lock(), Err(Refusal::Busy)));
        drop(held);
        assert!(Project::open(&second).unwrap().lock().is_ok());
        std::fs::remove_file(link).unwrap();
        std::fs::remove_dir_all(path).unwrap();
    }

    /// Against the real docker, on small public images. The app is healthy on
    /// alpine 3.20 and 3.21 and not on 3.19; there is no 0.0.1.
    /// `cargo test live_compose -- --ignored --nocapture`
    #[tokio::test]
    #[ignore]
    async fn live_compose_deploys_and_rolls_back() {
        let path = scratch("live");
        std::fs::write(path.join("compose.yml"), LIVE).unwrap();
        let env = "# note\r\nSECRET='hunter2$oops'\r\nexport IMAGE_TAG=\"3.20\" # version";
        std::fs::write(path.join(".env"), env).unwrap();
        let version = |v: &str| DeployRequest {
            target: target(path.to_str().unwrap()),
            version: v.into(),
            health_timeout_secs: 15,
        };
        let read = || std::fs::read_to_string(path.join(".env")).unwrap();
        let mut reports = Vec::new();
        for v in ["3.20", "0.0.1", "3.19", "3.21"] {
            let report = deploy(&version(v)).await.unwrap();
            println!("{}", serde_json::to_string_pretty(&report).unwrap());
            reports.push((report, read()));
        }
        let found = inspect(&target(path.to_str().unwrap())).await;
        let project = target(path.to_str().unwrap());
        let down = Project::open(&project).unwrap().compose(&["down", "-t", "0", "-v"]);
        finish(down, UP).await.unwrap();
        std::fs::remove_dir_all(&path).unwrap();

        let steps = |r: &Report| r.steps.iter().map(|s| format!("{}:{}", s.step, s.status)).collect::<Vec<_>>().join(" ");
        let good = "prepare:done set_version:done pull:done up:done health:done";
        assert!(reports[0].0.success && steps(&reports[0].0) == good);
        let pull = &reports[1];
        assert!(!pull.0.success && pull.0.rolled_back && pull.1 == env);
        assert_eq!(steps(&pull.0), "prepare:done set_version:done pull:error rollback:done");
        let sick = &reports[2];
        assert!(!sick.0.success && sick.0.rolled_back && sick.1 == env);
        assert_eq!(steps(&sick.0), "prepare:done set_version:done pull:done up:done health:error rollback:done");
        let last = &reports[3];
        assert!(last.0.success && steps(&last.0) == good);
        assert_eq!(last.0.previous_version, "3.20");
        assert_eq!(last.1, env.replace("3.20", "3.21"));
        for (report, _) in &reports {
            let text = format!("{report:?}");
            assert!(!text.contains("oops") && !text.contains("hunter2"));
        }
        let found = found.unwrap();
        assert_eq!((found.services.join(" "), found.current_version.as_str()), ("app job sidecar".into(), "3.21"));
    }

    const LIVE: &str = r#"
services:
  app:
    image: alpine:${IMAGE_TAG}
    command: ["sh", "-c", "echo secret $SECRET; exec sleep 600"]
    environment: { SECRET: "${SECRET}" }
    init: true
    healthcheck:
      test: ["CMD-SHELL", "! grep -q '^3.19' /etc/alpine-release"]
      interval: 1s
      retries: 2
    depends_on:
      job: { condition: service_completed_successfully }
  job:
    image: alpine:${IMAGE_TAG}
    command: ["true"]
  sidecar:
    image: alpine:latest
    command: ["sleep", "600"]
    init: true
    network_mode: "service:app"
"#;
}
