//! Runs the graphics benchmark in the player's game, trying each change in memory, and turns
//! what it measured into changes they can switch on. Other graphics APIs need a game of their
//! own, which runs on a copy of the settings in a scratch folder.
use horizon_bench::Gpu;
use horizon_bench::suggest::{
    API_KEY, API_NOISE, ApiRun, CANDIDATES, Change, Identity, Limit, Plan, RESULTS_VERSION,
    Results, Suggestion, gain,
};
use horizon_client::benchmark::{
    InGame, InGameEvent, PLAN_FILE, RESULTS_DIR, RESULTS_FILE, STOPPED_EXIT, SUGGEST_SCENARIO,
    WORLD,
};
use horizon_client::graphics::{GraphicsApi, PresentMode};
use horizon_client::graphics_ui::{
    BenchmarkApi, BenchmarkLimit, BenchmarkSuggestion, BenchmarkSummary, BenchmarkView,
};
use horizon_client::options_ui::Page;
use horizon_client::settings::Settings;
use serde::Serialize;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[path = "graphics_tuning/world.rs"]
mod world;

const STATE_DIR: &str = "graphics-benchmark";
/// One run measuring one graphics API.
const API_LIMIT: Duration = Duration::from_secs(5 * 60);
const WORKER_ENV: &str = "HORIZON_GRAPHICS_BENCHMARK_WORKER";
/// The player stopped the run, from this window or a worker's.
static STOP: AtomicBool = AtomicBool::new(false);

fn stopped() -> io::Error {
    io::Error::other("stopped")
}

/// What the API test is made from: the player's setup as it was when they started it.
struct Run {
    dir: PathBuf,
    /// Read at the start, for every worker.
    files: Files,
    resources: PathBuf,
    identity: Identity,
    render_distance: u32,
    /// The window's logical size, for a windowed worker the same size.
    window: [u32; 2],
    /// The API setting and the other APIs to measure.
    api: String,
    /// The API in use now.
    current_api: String,
    other_apis: Vec<&'static str>,
}

/// A setting's value as `options-set` takes it.
fn value_of(settings: &Settings, key: &str) -> Option<String> {
    if horizon_client::options_file::keys().contains(&key) {
        let value = settings.to_file().describe(key)?["value"].take();
        return Some(match value {
            serde_json::Value::String(text) => text,
            other => other.to_string(),
        });
    }
    settings.horizon.serialize().lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        (name == key).then(|| value.to_owned())
    })
}

/// The candidates that would draw less than the player's settings do.
fn changes(settings: &Settings) -> Vec<Change> {
    CANDIDATES
        .iter()
        .filter_map(|c| {
            let before = value_of(settings, c.key)?;
            c.cuts(&before).then(|| Change {
                key: c.key.to_owned(),
                value: c.value.to_owned(),
                before,
            })
        })
        .collect()
}

/// The player's options and graphics files, read once: every worker of a run measures the same
/// settings, whatever is changed meanwhile.
struct Files {
    options: String,
    graphics: String,
}

fn read_settings(options_path: &Path) -> io::Result<Files> {
    let read = |path: &Path| match fs::read_to_string(path) {
        Ok(text) => Ok(text),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        Err(error) => Err(error),
    };
    let dir = options_path.parent().unwrap_or_else(|| Path::new("."));
    Ok(Files {
        options: read(options_path)?,
        graphics: read(&dir.join(horizon_client::graphics::FILE))?,
    })
}

/// The player's settings for a worker: as they are, but for what would hide a gain (VSync, a
/// frame limit, a resolution that moves to hold a frame rate) or pause it.
fn prepare_worker(dir: &Path, run: &Run, api: Option<&str>) -> io::Result<()> {
    let replace = |text: &str, lines: &[(&str, &str)]| {
        let mut out: String = text
            .lines()
            .filter(|line| {
                line.split_once(':')
                    .is_none_or(|(key, _)| lines.iter().all(|(k, _)| *k != key))
            })
            .map(|line| format!("{line}\n"))
            .collect();
        for (key, value) in lines {
            out.push_str(&format!("{key}:{value}\n"));
        }
        out
    };
    fs::write(
        dir.join("options.txt"),
        replace(
            &run.files.options,
            &[
                ("enableVsync", "false"),
                ("maxFps", "260"),
                ("pauseOnLostFocus", "false"),
            ],
        ),
    )?;
    let mut graphics = vec![("presentMode", "auto"), ("dynamicResolution", "false")];
    if let Some(api) = api {
        graphics.push((API_KEY, api));
    }
    fs::write(
        dir.join(horizon_client::graphics::FILE),
        replace(&run.files.graphics, &graphics),
    )?;
    for folder in ["resourcepacks", "shaderpacks"] {
        let from = run.dir.join(folder);
        if from.is_dir() {
            link_dir(&from, &dir.join(folder))?;
        }
    }
    Ok(())
}

/// Scratch folders are removed with `remove_dir_all`, which removes a link, not what it names.
#[cfg(unix)]
fn link_dir(from: &Path, to: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(from, to)
}

/// Windows lets few accounts make links, so the packs are copied.
#[cfg(not(unix))]
fn link_dir(from: &Path, to: &Path) -> io::Result<()> {
    world::copy_tree(from, to, &|_, _| true)
}

/// Start before entering graphics initialization, which may hang in the driver. Keeping the
/// pipe open is the only work the parent must do to keep its specific child alive.
pub(crate) fn exit_if_supervisor_is_gone() {
    if std::env::var_os(WORKER_ENV).as_deref() != Some(std::ffi::OsStr::new("1")) {
        return;
    }
    std::thread::spawn(|| {
        use std::io::Read;
        let mut input = io::stdin().lock();
        let mut buffer = [0_u8; 1];
        loop {
            match input.read(&mut buffer) {
                Ok(0) => std::process::exit(1),
                Ok(_) => continue,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => std::process::exit(1),
            }
        }
    });
}

fn wait_for_worker(mut worker: Worker, limit: Duration) -> io::Result<()> {
    let start = Instant::now();
    loop {
        if STOP.load(Ordering::Relaxed) {
            return Err(stopped());
        }
        match worker.0.try_wait()? {
            Some(status) if status.success() => return Ok(()),
            Some(status) if status.code() == Some(STOPPED_EXIT) => {
                STOP.store(true, Ordering::Relaxed);
                return Err(stopped());
            }
            Some(status) => return Err(io::Error::other(format!("the worker ended: {status}"))),
            None if start.elapsed() >= limit => {
                return Err(io::Error::other("the worker took too long"));
            }
            None => std::thread::sleep(Duration::from_millis(100)),
        }
    }
}

/// Measures the player's settings on one API, in a game of its own.
fn measure(run: &Run, world: &world::Cache, api: Option<&str>) -> io::Result<Results> {
    let scratch = Scratch::new(&run.dir.join(STATE_DIR))?;
    prepare_worker(&scratch.0, run, api)?;
    world.copy_to(&scratch.0.join("saves").join(WORLD), run.render_distance)?;
    write_json(&scratch.0.join(PLAN_FILE), &Plan::default())?;
    let worker = spawn_worker(&scratch.0, run, SUGGEST_SCENARIO)?;
    let results = wait_for_worker(worker, API_LIMIT).and_then(|()| {
        read_json::<Results>(&scratch.0.join(RESULTS_DIR).join(RESULTS_FILE))?
            .ok_or_else(|| io::Error::other("the worker wrote no results"))
    });
    if results.is_err() {
        log_worker_tail(&scratch.0);
    }
    results
}

fn spawn_worker(dir: &Path, run: &Run, scenario: &str) -> io::Result<Worker> {
    let log = File::create(dir.join("worker.log"))?;
    let stderr = log.try_clone()?;
    let [width, height] = run.window.map(|v| v.to_string());
    Command::new(std::env::current_exe()?)
        .current_dir(dir)
        .arg("--game-dir")
        .arg(dir)
        .arg("--resources")
        .arg(&run.resources)
        .args(["--benchmark", scenario, "--no-pause"])
        .args(["--width", &width, "--height", &height])
        .env(WORKER_ENV, "1")
        .env("HORIZON_HOME", dir.join("home"))
        .env("HORIZON_LAUNCHER_HOME", dir.join("launcher"))
        .env("XDG_DATA_HOME", dir.join("data"))
        .env("XDG_CONFIG_HOME", dir.join("config"))
        .env("HORIZON_LAUNCHER_TRASH", dir.join("trash"))
        .env("HORIZON_LAUNCHER_CLIPBOARD", dir.join("clipboard"))
        .env("HORIZON_LAUNCHER_DESKTOP", dir.join("desktop"))
        .env("HORIZON_LAUNCHER_NO_SELF_UPDATE", "1")
        .env("HORIZON_NO_AUDIO", "1")
        .env_remove("HORIZON_GRAPHICS_API")
        .stdin(Stdio::piped())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(stderr))
        .spawn()
        .map(Worker)
}

/// Keep both driver failures and benchmark validation errors visible after cleanup.
fn log_worker_tail(dir: &Path) {
    if let Ok(output) = fs::read_to_string(dir.join("worker.log")) {
        let lines: Vec<&str> = output.lines().collect();
        for line in &lines[lines.len().saturating_sub(12)..] {
            log::warn!("Horizon graphics benchmark worker: {line}");
        }
    }
}

struct Worker(Child);
impl Drop for Worker {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

struct Scratch(PathBuf);
impl Scratch {
    fn new(parent: &Path) -> io::Result<Self> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = parent.join(format!("trial-{}-{now}", std::process::id()));
        fs::create_dir(&dir)?;
        Ok(Self(dir))
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_dir_all(&self.0) {
            log::warn!("Horizon graphics benchmark: couldn't remove its trial folder: {error}");
        }
    }
}

/// A single writer per instance. The lock is released by the OS if the supervisor dies.
fn lock(state: &Path) -> io::Result<File> {
    fs::create_dir_all(state)?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(state.join("session.lock"))?;
    lock.try_lock().map_err(io::Error::from)?;
    reclaim_abandoned_trials(state);
    Ok(lock)
}

fn reclaim_abandoned_trials(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let is_trial = entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with("trial-"));
        if is_trial
            && entry.path().is_dir()
            && let Err(error) = fs::remove_dir_all(entry.path())
        {
            log::warn!(
                "Horizon graphics benchmark: couldn't reclaim abandoned trial folder {}: {error}",
                entry.path().display()
            );
        }
    }
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> io::Result<Option<T>> {
    match File::open(path) {
        Ok(file) => serde_json::from_reader(file)
            .map(Some)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn write_json(path: &Path, value: &impl Serialize) -> io::Result<()> {
    let temporary = path.with_extension("new");
    let mut file = File::create(&temporary)?;
    serde_json::to_writer(&mut file, value).map_err(io::Error::other)?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    drop(file);
    fs::rename(temporary, path)
}

/// Measures the current API and each other one, and replaces the API suggestions of `results`.
fn test_apis(
    run: &Run,
    mut results: Results,
    progress: &mut dyn FnMut(f64),
) -> io::Result<Results> {
    let state = run.dir.join(STATE_DIR);
    let _lock = lock(&state)?;
    let world = world::Cache::new(&state, &run.identity.game_build);
    let total = (run.other_apis.len() + 1) as f64;
    progress(0.0);
    let current = measure(run, &world, None)?;
    results.suggestions.retain(|s| s.change.key != API_KEY);
    results.apis = vec![ApiRun {
        api: run.current_api.clone(),
        sample: Some(current.baseline),
    }];
    for (index, api) in run.other_apis.iter().enumerate() {
        progress((index + 1) as f64 / total);
        let other = measure(run, &world, Some(api));
        if STOP.load(Ordering::Relaxed) {
            return Err(stopped());
        }
        results.apis.push(ApiRun {
            api: (*api).to_owned(),
            sample: other.as_ref().ok().map(|o| o.baseline),
        });
        match other {
            // An API this computer can't run is just not suggested.
            Err(error) => log::info!("Horizon graphics benchmark: {api} didn't run: {error}"),
            Ok(other) => {
                if let Some(gain) = gain(
                    &current.baseline,
                    &other.baseline,
                    &current.baseline,
                    API_NOISE,
                ) {
                    results.suggestions.push(Suggestion {
                        change: Change {
                            key: API_KEY.to_owned(),
                            value: (*api).to_owned(),
                            before: run.api.clone(),
                        },
                        gain,
                        screenshot: String::new(),
                    });
                }
            }
        }
    }
    results
        .suggestions
        .sort_by(|a, b| b.gain.total_cmp(&a.gain));
    write_json(&state.join(RESULTS_DIR).join(RESULTS_FILE), &results)?;
    Ok(results)
}

/// A run in the player's own game, until its world is closed again.
struct Session {
    events: Receiver<InGameEvent>,
    /// What the run restores.
    settings: Settings,
    hide_gui: bool,
    world: world::Cache,
    taken: world::Taken,
    generated: bool,
    /// Extra settings are tried, not only the player's own measured.
    tests: bool,
    outcome: Option<Result<(), String>>,
    scratch: Scratch,
    _lock: File,
}

static SESSION: Mutex<Option<Session>> = Mutex::new(None);

static TUNING: OnceLock<Mutex<Tuning>> = OnceLock::new();

struct Tuning {
    dir: PathBuf,
    options_path: PathBuf,
    resources: PathBuf,
    identity: Identity,
    backend: String,
    results: Option<Results>,
    /// The values the player's settings have for the results' suggestions.
    current: Vec<Option<String>>,
    previous_hardware: bool,
    /// Percent of the API test, while it runs.
    testing_apis: Option<u32>,
    /// A run in this window is going; true when it tries extra settings.
    in_game: Option<bool>,
    next_title_frame: Instant,
    error: Option<&'static str>,
    view: Arc<BenchmarkView>,
    /// The view the screen was last given: what a click's row index names.
    shown: Arc<BenchmarkView>,
}

fn resolve_resources(dir: &Path, resources: PathBuf) -> PathBuf {
    let absolute = if resources.is_relative() {
        std::env::current_dir().map_or_else(|_| dir.join(&resources), |cwd| cwd.join(&resources))
    } else {
        resources
    };
    fs::canonicalize(&absolute).unwrap_or(absolute)
}

impl Tuning {
    fn open(dir: PathBuf, options_path: PathBuf, resources: PathBuf) -> Option<Self> {
        let resources = resolve_resources(&dir, resources);
        let adapter = horizon_client::gfx::adapter()?;
        let build = option_env!("HORIZON_COMMIT").map_or_else(
            || {
                // Source builds may have no embedded revision. An executable's metadata changes
                // on rebuild, but not on restart.
                let stamp = std::env::current_exe()
                    .ok()
                    .and_then(|p| fs::metadata(p).ok())
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok());
                format!("{}:{stamp:?}", env!("CARGO_PKG_VERSION"))
            },
            str::to_owned,
        );
        let mut backend = adapter.backend.to_ascii_lowercase();
        if backend == "gl" {
            backend = "opengl".into();
        }
        let gpu = Gpu {
            name: adapter.name,
            vendor: adapter.vendor,
            driver: adapter.driver,
            backend: adapter.backend,
            kind: adapter.kind,
            vram_mb: None,
        };
        let identity = Identity::new(&gpu, build);
        let saved = read_json::<Results>(&dir.join(STATE_DIR).join(RESULTS_DIR).join(RESULTS_FILE))
            .unwrap_or_else(|error| {
                log::warn!("Horizon graphics benchmark: couldn't read saved results: {error}");
                None
            });
        let previous_hardware = saved.as_ref().is_some_and(|r| r.identity != identity);
        let results = saved.filter(|r| r.version == RESULTS_VERSION && r.identity == identity);
        let mut tuning = Self {
            dir,
            options_path,
            resources,
            identity,
            backend,
            results,
            current: Vec::new(),
            previous_hardware,
            testing_apis: None,
            in_game: None,
            next_title_frame: Instant::now(),
            error: None,
            view: Arc::default(),
            shown: Arc::default(),
        };
        tuning.refresh();
        Some(tuning)
    }

    fn busy(&self) -> bool {
        self.in_game.is_some() || self.testing_apis.is_some()
    }

    /// The APIs this computer may run besides the one in use.
    fn other_apis(&self) -> Vec<&'static str> {
        GraphicsApi::choices()
            .iter()
            .filter(|&&choice| choice != GraphicsApi::Auto)
            .map(|choice| choice.name())
            .filter(|&name| name != self.backend)
            .collect()
    }

    fn read_current(&self, settings: &Settings) -> Vec<Option<String>> {
        self.results
            .iter()
            .flat_map(|r| &r.suggestions)
            .map(|s| value_of(settings, &s.change.key))
            .collect()
    }

    fn refresh(&mut self) {
        let status = if let Some(error) = self.error {
            error
        } else if self.testing_apis.is_some() {
            "Testing graphics APIs in a second window"
        } else if let Some(tests) = self.in_game {
            if tests {
                "Testing settings"
            } else {
                "Measuring your settings"
            }
        } else if let Some(results) = &self.results {
            if !results.tested {
                "Done."
            } else if results.suggestions.is_empty() {
                "Done. No change made a measurable difference."
            } else {
                "Done. Each gain is measured on its own."
            }
        } else if self.previous_hardware {
            "Outdated results. Run a new benchmark."
        } else {
            "No benchmark has run yet."
        };
        let results = self.results.as_ref();
        let shots = self.dir.join(STATE_DIR).join(RESULTS_DIR);
        self.view = Arc::new(BenchmarkView {
            status,
            progress: self.testing_apis,
            can_start: !self.busy(),
            in_world: false,
            can_test_settings: !self.busy() && results.is_some(),
            can_test_apis: !self.busy() && results.is_some() && !self.other_apis().is_empty(),
            apis: results
                .into_iter()
                .flat_map(|r| &r.apis)
                .enumerate()
                .map(|(i, run)| BenchmarkApi {
                    faster: results
                        .and_then(|r| r.apis.first()?.sample)
                        .zip(run.sample)
                        .filter(|_| i > 0)
                        .map(|(current, other)| percent_faster(current.avg_fps, other.avg_fps)),
                    name: GraphicsApi::from_name(&run.api)
                        .map_or_else(|| run.api.clone(), |api| api.label().to_owned()),
                    frames: run
                        .sample
                        .map(|s| (s.avg_fps.round() as u32, s.low_1pct_fps.round() as u32)),
                })
                .collect(),
            summary: results.map(|r| BenchmarkSummary {
                average: r.baseline.avg_fps.round() as u32,
                low: r.baseline.low_1pct_fps.round() as u32,
                stutters: r.baseline.stutters,
                limit: match r.baseline.limit() {
                    Limit::Cpu => BenchmarkLimit::Cpu,
                    Limit::Gpu => BenchmarkLimit::Gpu,
                    Limit::Even => BenchmarkLimit::Even,
                    Limit::Unknown => BenchmarkLimit::Unknown,
                },
            }),
            // None while a run is going: its end replaces the list, and a click on a row drawn
            // from the old one would reach another suggestion.
            suggestions: results
                .filter(|_| !self.busy())
                .into_iter()
                .flat_map(|r| r.suggestions.iter().map(move |s| (r, s)))
                .enumerate()
                .map(|(i, (r, s))| BenchmarkSuggestion {
                    key: s.change.key.clone(),
                    value: s.change.value.clone(),
                    gain: (s.gain * 100.0).round() as u32,
                    on: self.current.get(i).and_then(Option::as_ref) == Some(&s.change.value),
                    pictures: (!s.screenshot.is_empty())
                        .then(|| [shots.join(&r.screenshot), shots.join(&s.screenshot)]),
                })
                .collect(),
        });
    }
}

pub(super) fn worker() -> bool {
    std::env::var_os(WORKER_ENV).as_deref() == Some(std::ffi::OsStr::new("1"))
}

pub(super) fn running() -> bool {
    TUNING
        .get()
        .is_some_and(|state| state.lock().unwrap().testing_apis.is_some())
}

/// Limit the idle title panorama while a separate process measures the GPU.
pub(super) fn title_redraw() -> Option<(bool, Instant)> {
    let mut tuning = TUNING.get()?.lock().unwrap();
    tuning.testing_apis?;
    let now = Instant::now();
    let redraw = now >= tuning.next_title_frame;
    if redraw {
        tuning.next_title_frame = now + Duration::from_millis(125);
    }
    Some((redraw, tuning.next_title_frame))
}

/// Called once a normal title-screen renderer has selected an adapter.
pub(super) fn ready_at_title(resources: &Path) {
    if TUNING.get().is_some()
        || !cfg!(feature = "horizon-extras")
        || worker()
        || std::env::var_os("HORIZON_GRAPHICS_API").is_some()
    {
        return;
    }
    if let Some(tuning) = Tuning::open(
        super::Game::game_dir(),
        super::Game::options_path(),
        resources.to_owned(),
    ) {
        let _ = TUNING.set(Mutex::new(tuning));
    }
}

pub(super) fn view(settings: &Settings, in_world: bool) -> Option<Arc<BenchmarkView>> {
    let mut tuning = TUNING.get()?.lock().unwrap();
    let current = tuning.read_current(settings);
    if current != tuning.current {
        tuning.current = current;
        tuning.refresh();
    }
    tuning.shown = Arc::clone(&tuning.view);
    if in_world {
        tuning.shown = Arc::new(BenchmarkView {
            status: "Leave the world to run the benchmark",
            progress: None,
            can_start: false,
            in_world,
            can_test_settings: false,
            can_test_apis: false,
            ..(*tuning.view).clone()
        });
    }
    Some(Arc::clone(&tuning.shown))
}

/// The view a click was made on.
pub(super) fn shown() -> Option<Arc<BenchmarkView>> {
    Some(Arc::clone(&TUNING.get()?.lock().unwrap().shown))
}

/// The setting and value a suggestion's toggle moves to: the suggested one, or back.
pub(super) fn toggle(settings: &Settings, index: usize) -> Option<(String, String)> {
    let tuning = TUNING.get()?.lock().unwrap();
    let row = tuning.shown.suggestions.get(index)?;
    let change = &tuning
        .results
        .as_ref()?
        .suggestions
        .iter()
        .find(|s| s.change.key == row.key && s.change.value == row.value)?
        .change;
    let on = value_of(settings, &change.key).as_ref() == Some(&change.value);
    let value = if on { &change.before } else { &change.value };
    Some((change.key.clone(), value.clone()))
}

pub(super) fn stop() {
    STOP.store(true, Ordering::Relaxed);
}

/// Held while a run measures: nothing that hides a gain or pauses it.
const HELD: [(&str, &str); 3] = [
    ("enableVsync", "false"),
    ("maxFps", "260"),
    ("pauseOnLostFocus", "false"),
];

fn set_setting(game: &mut super::Game, key: &str, value: &str) {
    let set = if horizon_client::options_file::keys().contains(&key) {
        game.apply_client_option(key, value)
    } else {
        game.set_graphics_option(key, value).map(drop)
    };
    if let Err(error) = set {
        log::warn!("Horizon graphics benchmark: couldn't set {key}: {error}");
    }
}

/// Percent more frames than `current`, 0 where the difference is within the noise.
fn percent_faster(current: f64, other: f64) -> i32 {
    let ratio = other / current.max(1.0) - 1.0;
    if ratio.abs() <= API_NOISE {
        0
    } else {
        (ratio * 100.0).round() as i32
    }
}

/// The widest a picture is taken.
const PICTURE_WIDTH: u32 = 7680;

/// The screenshot quality for pictures to zoom deep into, at a `window` this wide.
pub(super) fn picture_quality(window: u32) -> u32 {
    [4, 2]
        .into_iter()
        .find(|quality| window.saturating_mul(*quality) <= PICTURE_WIDTH)
        .unwrap_or(1)
}

/// Only the title may start a benchmark: it opens a world of its own. With `tests`, extra
/// settings are tried too.
pub(super) fn start(game: &mut super::Game, tests: bool) {
    let Some(state) = TUNING.get() else {
        return;
    };
    let mut tuning = state.lock().unwrap();
    if tuning.busy() || game.title.is_none() {
        return;
    }
    match begin(game, &tuning, tests) {
        Ok(session) => {
            *SESSION.lock().unwrap() = Some(session);
            tuning.in_game = Some(tests);
            tuning.error = None;
            tuning.previous_hardware = false;
        }
        Err(error) => {
            log::warn!("Horizon graphics benchmark: couldn't start: {error}");
            tuning.error = Some("The benchmark didn't finish. Try again.");
        }
    }
    tuning.refresh();
}

fn begin(game: &mut super::Game, tuning: &Tuning, tests: bool) -> io::Result<Session> {
    let state = tuning.dir.join(STATE_DIR);
    let lock = lock(&state)?;
    let scratch = Scratch::new(&state)?;
    write_json(
        &scratch.0.join(PLAN_FILE),
        &Plan {
            changes: if tests {
                changes(&game.settings)
            } else {
                Vec::new()
            },
        },
    )?;
    // What the player chose is on disk before anything is held in memory.
    game.settings.save(&super::Game::options_path());
    let world = world::Cache::new(&state, &tuning.identity.game_build);
    let radius = game.settings.render_distance.max(2) as u32;
    let taken = world.take(&tuning.dir, radius)?;
    let saved = tuning.dir.join("saves").join(WORLD);
    if saved.is_dir() {
        // It was made with these mods' worlds in mind: don't ask.
        horizon_client::save::level_mods::confirm(&saved);
    }
    let settings = game.settings.clone();
    let hide_gui = std::mem::replace(&mut game.ui.hide_gui, false);
    game.settings.hold_saves = true;
    for (key, value) in HELD {
        set_setting(game, key, value);
    }
    game.settings.horizon.present_mode = PresentMode::Auto;
    game.settings.horizon.dynamic_resolution = false;
    let window = game.window.as_ref().map_or(0, |w| w.inner_size().width);
    game.settings.horizon.screenshot_quality = picture_quality(window);
    game.apply_settings();
    // Locks the person's input out and shows the panel.
    game.options.benchmark = Some(SUGGEST_SCENARIO.into());
    game.set_screen(super::Screen::Playing);
    let control = game
        .control
        .get_or_insert_with(horizon_client::control::Server::local);
    let events = horizon_client::benchmark::start_in_game(
        control.sender(),
        InGame {
            dir: scratch.0.clone(),
            game_dir: tuning.dir.clone(),
            generate: taken.generate,
        },
    );
    Ok(Session {
        events,
        settings,
        hide_gui,
        world,
        taken,
        generated: false,
        tests,
        outcome: None,
        scratch,
        _lock: lock,
    })
}

/// Called every frame: once the run is over, closes its world and then puts everything back.
pub(super) fn tick(game: &mut super::Game) {
    if let Err(error) = game.refill_benchmark_compare() {
        log::warn!("Horizon graphics benchmark: couldn't show the pictures: {error}");
        game.ui.options.compare = None;
    }
    let mut slot = SESSION.lock().unwrap();
    let Some(session) = slot.as_mut() else {
        return;
    };
    loop {
        match session.events.try_recv() {
            Ok(InGameEvent::Generated) => session.generated = true,
            Ok(InGameEvent::Done(done)) => session.outcome = Some(done),
            Err(TryRecvError::Disconnected) if session.outcome.is_none() => {
                session.outcome = Some(Err("the benchmark thread ended".into()));
            }
            Err(_) => break,
        }
    }
    if session.outcome.is_none() || game.pending_save.is_some() || game.rest_loader.is_some() {
        return;
    }
    if game.title.is_none() {
        if let Err(error) = game.begin_closing_save(false) {
            log::warn!("Horizon graphics benchmark: couldn't close its world: {error}");
        }
        return;
    }
    let Some(session) = slot.take() else {
        return;
    };
    drop(slot);
    finish(game, session);
}

fn finish(game: &mut super::Game, session: Session) {
    horizon_client::benchmark::clear_step();
    game.options.benchmark = None;
    game.ui.hide_gui = session.hide_gui;
    // Each through its own setter, for what it rebuilds, where a stopped run left it changed.
    for key in CANDIDATES
        .iter()
        .map(|c| c.key)
        .chain(HELD.iter().map(|(key, _)| *key))
    {
        let was = value_of(&session.settings, key);
        if let Some(was) = was
            && value_of(&game.settings, key).as_ref() != Some(&was)
        {
            set_setting(game, key, &was);
        }
    }
    game.settings = session.settings;
    game.apply_settings();

    let Some(state) = TUNING.get() else {
        return;
    };
    let mut tuning = state.lock().unwrap();
    let stopped = session.outcome.as_ref().is_some_and(Result::is_err);
    let radius = match session.taken.generate {
        Some(radius) if session.generated => radius,
        // Half generated: thrown away.
        Some(_) if stopped => 0,
        Some(radius) => radius,
        None => session.taken.held,
    };
    let saved = tuning.dir.join("saves").join(WORLD);
    if saved.is_dir()
        && let Err(error) = session.world.keep(&saved, radius)
    {
        log::warn!("Horizon graphics benchmark: couldn't keep its world: {error}");
    }
    let kept = tuning.dir.join(STATE_DIR).join(RESULTS_DIR);
    let results = match session.outcome {
        Some(Ok(())) => {
            // Trying settings keeps what the API test found.
            let previous = tuning.results.as_ref().filter(|_| session.tests);
            publish(
                &session.scratch.0,
                &kept,
                &tuning.identity,
                session.tests,
                previous,
            )
            .map_err(|error| error.to_string())
        }
        Some(Err(error)) => Err(error),
        None => Err("no outcome".into()),
    };
    tuning.in_game = None;
    match results {
        Ok(results) => {
            tuning.results = Some(results);
            tuning.current.clear();
        }
        Err(error) if error.ends_with("stopped") => tuning.error = Some("Stopped."),
        Err(error) => {
            log::warn!("Horizon graphics benchmark failed: {error}");
            tuning.error = Some("The benchmark didn't finish. Try again.");
        }
    }
    tuning.refresh();
    drop(tuning);
    game.open_options_at(true, Page::Graphics);
    game.ui.options.show_benchmark();
}

/// Replaces the last run's results and pictures with this one's.
fn publish(
    scratch: &Path,
    kept: &Path,
    identity: &Identity,
    tested: bool,
    previous: Option<&Results>,
) -> io::Result<Results> {
    let made = scratch.join(RESULTS_DIR);
    let mut results: Results = read_json(&made.join(RESULTS_FILE))?
        .ok_or_else(|| io::Error::other("the run wrote no results"))?;
    results.identity = identity.clone();
    results.tested = tested;
    if let Some(previous) = previous {
        results.apis = previous.apis.clone();
        let apis = previous.suggestions.iter();
        results
            .suggestions
            .extend(apis.filter(|s| s.change.key == API_KEY).cloned());
        results
            .suggestions
            .sort_by(|a, b| b.gain.total_cmp(&a.gain));
    }
    write_json(&made.join(RESULTS_FILE), &results)?;
    match fs::remove_dir_all(kept) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    fs::rename(made, kept)?;
    Ok(results)
}

/// The other graphics APIs, each in a game of its own.
pub(super) fn start_apis(settings: &Settings, window: [u32; 2]) {
    let Some(state) = TUNING.get() else {
        return;
    };
    let mut tuning = state.lock().unwrap();
    let Some(results) = tuning.results.clone().filter(|_| !tuning.busy()) else {
        return;
    };
    let files = match read_settings(&tuning.options_path) {
        Ok(files) => files,
        Err(error) => {
            log::warn!("Horizon graphics benchmark: couldn't read the settings: {error}");
            tuning.error = Some("The benchmark didn't finish. Try again.");
            tuning.refresh();
            return;
        }
    };
    let run = Run {
        dir: tuning.dir.clone(),
        files,
        resources: tuning.resources.clone(),
        identity: tuning.identity.clone(),
        render_distance: settings.render_distance.max(2) as u32,
        window,
        api: settings.horizon.api.name().to_owned(),
        current_api: tuning.backend.clone(),
        other_apis: tuning.other_apis(),
    };
    STOP.store(false, Ordering::Relaxed);
    tuning.testing_apis = Some(0);
    tuning.error = None;
    tuning.refresh();
    let spawned = std::thread::Builder::new()
        .name("Graphics benchmark".into())
        .spawn(move || {
            let outcome = test_apis(&run, results, &mut |done| {
                let mut tuning = TUNING.get().unwrap().lock().unwrap();
                tuning.testing_apis = Some((done * 100.0).round() as u32);
                tuning.refresh();
            });
            let mut tuning = TUNING.get().unwrap().lock().unwrap();
            tuning.testing_apis = None;
            match outcome {
                Err(_) if STOP.load(Ordering::Relaxed) => tuning.error = Some("Stopped."),
                Ok(results) => {
                    tuning.results = Some(results);
                    tuning.current.clear();
                }
                Err(error) => {
                    log::warn!("Horizon graphics benchmark failed: {error}");
                    tuning.error = Some("The benchmark didn't finish. Try again.");
                }
            }
            tuning.refresh();
        });
    if let Err(error) = spawned {
        log::warn!("Horizon graphics benchmark: couldn't start supervisor: {error}");
        tuning.testing_apis = None;
        tuning.error = Some("The benchmark didn't finish. Try again.");
        tuning.refresh();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use horizon_client::graphics::Graphics;

    #[test]
    fn a_worker_runs_the_players_settings_without_what_would_hide_a_gain() {
        let root = tempfile::tempdir().unwrap();
        let (game, scratch) = (root.path().join("game"), root.path().join("scratch"));
        fs::create_dir_all(&game).unwrap();
        fs::create_dir_all(&scratch).unwrap();
        fs::write(
            game.join("options.txt"),
            "renderDistance:24\nenableVsync:true\n",
        )
        .unwrap();
        fs::write(
            game.join(horizon_client::graphics::FILE),
            "lodDistance:128\ndynamicResolution:true\n",
        )
        .unwrap();
        let run = Run {
            dir: game.clone(),
            files: read_settings(&game.join("options.txt")).unwrap(),
            resources: PathBuf::new(),
            identity: Identity::default(),
            render_distance: 24,
            window: [1280, 720],
            api: "auto".into(),
            current_api: "vulkan".into(),
            other_apis: Vec::new(),
        };
        // A change made during the run reaches no worker.
        fs::write(game.join("options.txt"), "renderDistance:2\n").unwrap();
        prepare_worker(&scratch, &run, Some("vulkan")).unwrap();
        let options = fs::read_to_string(scratch.join("options.txt")).unwrap();
        assert_eq!(
            options,
            "renderDistance:24\nenableVsync:false\nmaxFps:260\npauseOnLostFocus:false\n"
        );
        let graphics = Graphics::load(&scratch);
        assert_eq!(graphics.lod_distance, 128);
        assert!(!graphics.dynamic_resolution);
        assert_eq!(graphics.api, GraphicsApi::Vulkan);
    }
}
