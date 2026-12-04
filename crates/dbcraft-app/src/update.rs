//! Updates from GitHub Releases (#500): DbCraft looks for a newer release
//! once the user agreed to, downloads the package it was installed from,
//! checks it against the release's `SHA256SUMS.txt`, puts it in place and
//! starts again when the user wants.
//!
//! How the new version is put in place depends on how DbCraft was installed
//! ([`Method`]): the AppImage file, the program of a `.tar.gz` or `.zip` and
//! the macOS app bundle are replaced, the `.deb` is installed with apt
//! through pkexec, and the Windows installers (setup.exe, MSI) run once
//! DbCraft has exited, as they can't replace a running program.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use dbcraft_config::Settings;
use egui::RichText;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tracing::{info, warn};

const LATEST: &str = "https://api.github.com/repos/ortic/dbcraft/releases/latest";
const RELEASES: &str = "https://github.com/ortic/dbcraft/releases";
const USER_AGENT: &str = concat!("DbCraft/", env!("CARGO_PKG_VERSION"));
const CHECK_EVERY: Duration = Duration::from_secs(24 * 60 * 60);
const CURRENT: &str = env!("CARGO_PKG_VERSION");

/// A release as GitHub's API describes it.
#[derive(Debug, Clone, Deserialize)]
pub struct Release {
    pub tag_name: String,
    #[serde(default)]
    pub body: Option<String>,
    pub html_url: String,
    #[serde(default)]
    pub assets: Vec<Asset>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Asset {
    pub name: String,
    pub browser_download_url: String,
    #[serde(default)]
    pub size: u64,
}

impl Release {
    pub fn version(&self) -> &str {
        self.tag_name.trim_start_matches('v')
    }
}

/// `0.18.0` as its numbers; `None` for anything else.
fn parse_version(v: &str) -> Option<Vec<u64>> {
    v.trim()
        .trim_start_matches('v')
        .split('.')
        .map(|p| p.parse().ok())
        .collect()
}

/// Whether `candidate` is a later version than `current`.
pub fn is_newer(candidate: &str, current: &str) -> bool {
    match (parse_version(candidate), parse_version(current)) {
        (Some(a), Some(b)) => a > b,
        _ => false,
    }
}

/// How this DbCraft was installed, which says how to update it. Each
/// system knows only some of them.
#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq)]
pub enum Method {
    /// The AppImage file (`$APPIMAGE`): replaced by the new one.
    AppImage(PathBuf),
    /// The `.deb` package: the new one is installed with apt.
    Deb,
    /// The Windows installer (setup.exe): runs when DbCraft exits.
    Nsis,
    /// The Windows MSI package: runs when DbCraft exits.
    Msi,
    /// The macOS app bundle of the disk image: replaced by the new one.
    MacApp(PathBuf),
    /// The program of a `.tar.gz` or `.zip`: replaced by the new one.
    Archive,
    /// DbCraft can't update itself here; why.
    Manual(String),
}

impl Method {
    fn detect(exe: Option<&Path>) -> Method {
        if cfg!(debug_assertions) {
            return Method::Manual("This is a development build.".into());
        }
        let Some(exe) = exe else {
            return Method::Manual("DbCraft could not tell where it is installed.".into());
        };
        Self::detect_at(exe)
    }

    #[cfg(target_os = "linux")]
    fn detect_at(exe: &Path) -> Method {
        if let Some(appimage) = std::env::var_os("APPIMAGE") {
            return Method::AppImage(appimage.into());
        }
        if exe.starts_with("/usr") || exe.starts_with("/opt") {
            let deb = ["dbcraft", "dbcraft-instantclient"]
                .iter()
                .any(|p| Path::new(&format!("/var/lib/dpkg/info/{p}.list")).exists());
            return if deb {
                Method::Deb
            } else {
                Method::Manual(
                    "DbCraft was installed by the system's package manager: update it there."
                        .into(),
                )
            };
        }
        Method::Archive
    }

    #[cfg(windows)]
    fn detect_at(exe: &Path) -> Method {
        // cargo-packager's NSIS installer leaves its uninstaller beside the
        // program; the MSI installs into Program Files without one.
        if exe
            .parent()
            .is_some_and(|d| d.join("uninstall.exe").exists())
        {
            return Method::Nsis;
        }
        let program_files = ["ProgramFiles", "ProgramW6432", "ProgramFiles(x86)"]
            .iter()
            .filter_map(std::env::var_os)
            .any(|dir| exe.starts_with(dir));
        if program_files {
            Method::Msi
        } else {
            Method::Archive
        }
    }

    #[cfg(target_os = "macos")]
    fn detect_at(exe: &Path) -> Method {
        // …/DbCraft.app/Contents/MacOS/dbcraft
        match exe.ancestors().nth(3) {
            Some(bundle) if bundle.extension().is_some_and(|e| e == "app") => {
                Method::MacApp(bundle.to_owned())
            }
            _ => Method::Archive,
        }
    }

    #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
    fn detect_at(_exe: &Path) -> Method {
        Method::Manual("There are no DbCraft packages for this system.".into())
    }
}

/// The release file of `version` for an install by `method` on `os` and
/// `arch` (Rust's names), as release.yml names them.
fn asset_name(method: &Method, version: &str, os: &str, arch: &str, thick: bool) -> Option<String> {
    let flavor = if thick { "-instantclient" } else { "" };
    let package = |suffix: &str| format!("dbcraft{flavor}_{version}_{suffix}");
    Some(match (method, os, arch) {
        (Method::AppImage(_), "linux", "x86_64") => package("x86_64.AppImage"),
        (Method::Deb, "linux", "x86_64") => package("amd64.deb"),
        (Method::Nsis, "windows", "x86_64") => package("x64-setup.exe"),
        (Method::Nsis, "windows", "aarch64") => package("arm64-setup.exe"),
        (Method::Msi, "windows", "x86_64") => package("x64_en-US.msi"),
        (Method::Msi, "windows", "aarch64") => package("arm64_en-US.msi"),
        (Method::MacApp(_), "macos", "x86_64") => package("x64.dmg"),
        (Method::MacApp(_), "macos", "aarch64") => package("aarch64.dmg"),
        (Method::Archive, "linux", "x86_64") | (Method::Archive, "macos", "x86_64" | "aarch64") => {
            format!("dbcraft-v{version}-{os}-{arch}{flavor}.tar.gz")
        }
        (Method::Archive, "windows", "x86_64" | "aarch64") => {
            format!("dbcraft-v{version}-windows-{arch}{flavor}.zip")
        }
        _ => return None,
    })
}

/// The checksum `SHA256SUMS.txt` (sha256sum's output) gives for `name`.
fn checksum_of(sums: &str, name: &str) -> Option<String> {
    sums.lines().find_map(|line| {
        let (hash, file) = line.split_once(char::is_whitespace)?;
        (file.trim().trim_start_matches('*') == name).then(|| hash.to_ascii_lowercase())
    })
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(30)))
        .timeout_recv_response(Some(Duration::from_secs(60)))
        .proxy(ureq::Proxy::try_from_env())
        .build()
        .into()
}

fn failed(url: &str) -> impl Fn(ureq::Error) -> String + '_ {
    move |e| match e {
        ureq::Error::StatusCode(status) => format!("{url}: HTTP {status}"),
        ureq::Error::HostNotFound => format!("host not found: {url}"),
        ureq::Error::ConnectionFailed => format!("could not connect to {url}"),
        e => format!("{url}: {e}"),
    }
}

fn get_text(url: &str) -> Result<String, String> {
    let mut response = agent()
        .get(url)
        .header("user-agent", USER_AGENT)
        .header("accept", "application/vnd.github+json")
        .call()
        .map_err(failed(url))?;
    response
        .body_mut()
        .with_config()
        .limit(4 << 20)
        .read_to_string()
        .map_err(failed(url))
}

/// The latest release on GitHub (not drafts or pre-releases).
fn latest() -> Result<Release, String> {
    let text = get_text(LATEST)?;
    serde_json::from_str(&text).map_err(|e| format!("GitHub's answer: {e}"))
}

/// How far a download is.
#[derive(Default)]
pub struct Progress {
    done: AtomicU64,
    total: AtomicU64,
    installing: std::sync::atomic::AtomicBool,
}

/// Downloads `url` to `to`, which must have the SHA-256 `expected`.
fn download(url: &str, to: &Path, expected: &str, progress: &Progress) -> Result<(), String> {
    let mut response = agent()
        .get(url)
        .header("user-agent", USER_AGENT)
        .call()
        .map_err(failed(url))?;
    if let Some(length) = response
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok())
    {
        progress.total.store(length, Ordering::Relaxed);
    }
    let mut reader = response.body_mut().with_config().limit(u64::MAX).reader();
    let mut file =
        std::fs::File::create(to).map_err(|e| format!("Could not write {}: {e}", to.display()))?;
    let mut hash = Sha256::new();
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let n = reader
            .read(&mut buffer)
            .map_err(|e| format!("{url}: {e}"))?;
        if n == 0 {
            break;
        }
        hash.update(&buffer[..n]);
        file.write_all(&buffer[..n])
            .map_err(|e| format!("Could not write {}: {e}", to.display()))?;
        progress.done.fetch_add(n as u64, Ordering::Relaxed);
    }
    file.sync_all()
        .map_err(|e| format!("Could not write {}: {e}", to.display()))?;
    let got: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
    if got != expected {
        let _ = std::fs::remove_file(to);
        return Err(format!(
            "The download doesn't match the release's checksum (SHA-256 {got}, expected {expected})"
        ));
    }
    Ok(())
}

/// What is left to do once the new version is in place.
#[derive(Debug, Clone)]
enum Done {
    /// Installed: starting DbCraft so runs the new version.
    Installed(Relaunch),
    /// Windows: the installer runs once DbCraft exited; then `exe` is the
    /// new version.
    OnExit {
        installer: PathBuf,
        msi: bool,
        exe: PathBuf,
    },
}

/// How DbCraft is started again.
#[derive(Debug, Clone)]
enum Relaunch {
    Program(PathBuf),
    /// An AppImage, started without the old one's environment.
    AppImage(PathBuf),
    /// A macOS app bundle, opened with `open`.
    App(PathBuf),
}

impl Relaunch {
    fn spawn(&self) -> std::io::Result<()> {
        let mut command = match self {
            Relaunch::Program(exe) => std::process::Command::new(exe),
            Relaunch::AppImage(file) => {
                let mut c = std::process::Command::new(file);
                // The old AppImage's mount goes away when this one exits.
                for var in ["APPIMAGE", "APPDIR", "ARGV0", "OWD", "LD_LIBRARY_PATH"] {
                    c.env_remove(var);
                }
                c
            }
            Relaunch::App(bundle) => {
                let mut c = std::process::Command::new("open");
                c.arg("-n").arg(bundle);
                c
            }
        };
        command.spawn().map(drop)
    }
}

/// What runs once DbCraft exited: the Windows installer, a restart.
#[derive(Default)]
struct AtExit {
    install: Option<(PathBuf, bool)>,
    restart: Option<Relaunch>,
    /// The program the installer replaces, started again after it.
    exe: Option<PathBuf>,
}

static AT_EXIT: Mutex<AtExit> = Mutex::new(AtExit {
    install: None,
    restart: None,
    exe: None,
});

/// Runs what an update left for after the window closed (main.rs).
pub fn run_at_exit() {
    let at_exit = std::mem::take(&mut *AT_EXIT.lock().unwrap_or_else(|e| e.into_inner()));
    if let Some((installer, msi)) = &at_exit.install {
        let restart = at_exit
            .restart
            .is_some()
            .then_some(at_exit.exe.as_deref())
            .flatten();
        info!("running the installer {}", installer.display());
        if let Err(e) = run_installer(installer, *msi, restart) {
            warn!("could not run the installer {}: {e}", installer.display());
        }
        return;
    }
    if let Some(restart) = at_exit.restart {
        info!("starting DbCraft again: {restart:?}");
        if let Err(e) = restart.spawn() {
            warn!("could not start DbCraft again: {e}");
        }
    }
}

/// The `cmd` line that waits a moment for DbCraft to end, runs the
/// installer (which asks for administrator rights itself) and starts
/// `restart` after it.
fn installer_line(installer: &Path, msi: bool, restart: Option<&Path>) -> String {
    let mut line = String::from("/C ping -n 3 127.0.0.1 >nul & ");
    if msi {
        line += &format!(
            "start \"\" /wait msiexec /i \"{}\" /passive /norestart",
            installer.display()
        );
    } else {
        line += &format!("start \"\" /wait \"{}\" /S", installer.display());
    }
    if let Some(exe) = restart {
        line += &format!(" & start \"\" \"{}\"", exe.display());
    }
    line
}

#[cfg(windows)]
fn run_installer(installer: &Path, msi: bool, restart: Option<&Path>) -> std::io::Result<()> {
    use std::os::windows::process::CommandExt;
    crate::desktop::command("cmd")
        .raw_arg(installer_line(installer, msi, restart))
        .spawn()
        .map(drop)
}

#[cfg(not(windows))]
fn run_installer(installer: &Path, msi: bool, restart: Option<&Path>) -> std::io::Result<()> {
    let _ = installer_line(installer, msi, restart);
    Err(std::io::Error::other("installers run on Windows only"))
}

fn run(command: &mut std::process::Command, what: &str) -> Result<(), String> {
    let output = command
        .output()
        .map_err(|e| format!("Could not run {what}: {e}"))?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    Err(format!(
        "{what} failed ({}): {}",
        output.status,
        stderr.trim()
    ))
}

/// Downloads the release's package for `method` and puts it in place.
fn install(
    release: &Release,
    method: &Method,
    exe: &Path,
    progress: &Progress,
) -> Result<Done, String> {
    let version = release.version();
    let name = asset_name(
        method,
        version,
        std::env::consts::OS,
        std::env::consts::ARCH,
        dbcraft_db::THICK,
    )
    .ok_or("There is no DbCraft package for this system")?;
    let asset = release
        .assets
        .iter()
        .find(|a| a.name == name)
        .ok_or_else(|| format!("The release has no {name}"))?;
    let sums = release
        .assets
        .iter()
        .find(|a| a.name == "SHA256SUMS.txt")
        .ok_or("The release has no SHA256SUMS.txt to check the download with")?;
    let sums = get_text(&sums.browser_download_url)?;
    let expected =
        checksum_of(&sums, &name).ok_or_else(|| format!("SHA256SUMS.txt has no {name}"))?;
    progress.total.store(asset.size, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("dbcraft-update-{version}"));
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let file = dir.join(&name);
    info!("downloading {}", asset.browser_download_url);
    download(&asset.browser_download_url, &file, &expected, progress)?;
    progress.installing.store(true, Ordering::Relaxed);
    info!("installing {} ({method:?})", file.display());
    match method {
        Method::AppImage(target) => install_appimage(&file, target, version).map(Done::Installed),
        Method::Deb => {
            let mut command = std::process::Command::new("pkexec");
            if Path::new("/usr/bin/apt-get").exists() {
                command.args(["apt-get", "install", "-y", "--allow-downgrades"]);
            } else {
                command.args(["dpkg", "-i"]);
            }
            run(command.arg(&file), "Installing the package").map_err(|e| {
                format!(
                    "{e}\n\nInstall it yourself: sudo apt install {}",
                    file.display()
                )
            })?;
            Ok(Done::Installed(Relaunch::Program(exe.to_owned())))
        }
        Method::Nsis | Method::Msi => Ok(Done::OnExit {
            installer: file,
            msi: *method == Method::Msi,
            exe: exe.to_owned(),
        }),
        Method::MacApp(bundle) => {
            install_app(&file, &dir, bundle)?;
            Ok(Done::Installed(Relaunch::App(bundle.clone())))
        }
        Method::Archive => {
            let unpacked = dir.join("unpacked");
            let _ = std::fs::remove_dir_all(&unpacked);
            std::fs::create_dir_all(&unpacked)
                .map_err(|e| format!("{}: {e}", unpacked.display()))?;
            // tar reads the .zip too (Windows 10's bsdtar).
            run(
                crate::desktop::command("tar")
                    .arg(if name.ends_with(".zip") {
                        "-xf"
                    } else {
                        "-xzf"
                    })
                    .arg(&file)
                    .arg("-C")
                    .arg(&unpacked),
                "Unpacking the archive",
            )?;
            let program = unpacked.join(format!("dbcraft{}", std::env::consts::EXE_SUFFIX));
            replace_program(&program, exe)?;
            Ok(Done::Installed(Relaunch::Program(exe.to_owned())))
        }
        Method::Manual(why) => Err(why.clone()),
    }
}

/// Replaces the AppImage `target`. One named after this version is named
/// after the new one.
fn install_appimage(file: &Path, target: &Path, version: &str) -> Result<Relaunch, String> {
    let dir = target.parent().ok_or("The AppImage has no folder")?;
    let name = target.file_name().unwrap_or_default().to_string_lossy();
    let renamed = name
        .contains(CURRENT)
        .then(|| dir.join(name.replace(CURRENT, version)));
    let new = dir.join(".dbcraft-update.AppImage");
    let cannot = |e: std::io::Error| format!("Could not write to {}: {e}", dir.display());
    std::fs::copy(file, &new).map_err(cannot)?;
    make_executable(&new).map_err(cannot)?;
    let to = renamed.as_deref().unwrap_or(target);
    std::fs::rename(&new, to).map_err(cannot)?;
    if to != target {
        let _ = std::fs::remove_file(target);
    }
    Ok(Relaunch::AppImage(to.to_owned()))
}

#[cfg(unix)]
fn make_executable(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
}

#[cfg(not(unix))]
fn make_executable(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

/// Replaces the running program `exe` with `program`.
fn replace_program(program: &Path, exe: &Path) -> Result<(), String> {
    let dir = exe.parent().ok_or("The program has no folder")?;
    let cannot = |e: std::io::Error| format!("Could not write to {}: {e}", dir.display());
    if cfg!(windows) {
        // A running program can't be overwritten on Windows, but renamed;
        // the next start removes it.
        let old = old_program(exe);
        let _ = std::fs::remove_file(&old);
        std::fs::rename(exe, &old).map_err(cannot)?;
        if let Err(e) = std::fs::copy(program, exe) {
            let _ = std::fs::rename(&old, exe);
            return Err(cannot(e));
        }
    } else {
        let new = dir.join(".dbcraft-update");
        std::fs::copy(program, &new).map_err(cannot)?;
        make_executable(&new).map_err(cannot)?;
        std::fs::rename(&new, exe).map_err(cannot)?;
    }
    Ok(())
}

/// Where Windows' running program goes while the new one takes its place.
fn old_program(exe: &Path) -> PathBuf {
    let mut name = exe.file_name().unwrap_or_default().to_owned();
    name.push(".old");
    exe.with_file_name(name)
}

/// Replaces the app bundle `bundle` with the one in the disk image `dmg`.
fn install_app(dmg: &Path, dir: &Path, bundle: &Path) -> Result<(), String> {
    let mount = dir.join("mount");
    std::fs::create_dir_all(&mount).map_err(|e| format!("{}: {e}", mount.display()))?;
    run(
        std::process::Command::new("hdiutil")
            .args([
                "attach",
                "-nobrowse",
                "-readonly",
                "-noautoopen",
                "-mountpoint",
            ])
            .arg(&mount)
            .arg(dmg),
        "Opening the disk image",
    )?;
    let result = (|| {
        let app = std::fs::read_dir(&mount)
            .map_err(|e| format!("{}: {e}", mount.display()))?
            .filter_map(Result::ok)
            .map(|e| e.path())
            .find(|p| p.extension().is_some_and(|e| e == "app"))
            .ok_or("The disk image has no app")?;
        let parent = bundle.parent().ok_or("The app has no folder")?;
        let new = parent.join(".DbCraft-update.app");
        let old = parent.join(".DbCraft-old.app");
        let _ = std::fs::remove_dir_all(&new);
        let _ = std::fs::remove_dir_all(&old);
        run(
            std::process::Command::new("ditto").arg(&app).arg(&new),
            "Copying the app",
        )
        .map_err(|e| {
            format!(
                "{e}\n\nDrag DbCraft from {} to {} yourself.",
                dmg.display(),
                parent.display()
            )
        })?;
        let cannot = |e: std::io::Error| format!("Could not replace {}: {e}", bundle.display());
        std::fs::rename(bundle, &old).map_err(cannot)?;
        if let Err(e) = std::fs::rename(&new, bundle) {
            let _ = std::fs::rename(&old, bundle);
            return Err(cannot(e));
        }
        let _ = std::fs::remove_dir_all(&old);
        Ok(())
    })();
    let _ = std::process::Command::new("hdiutil")
        .args(["detach", "-quiet"])
        .arg(&mount)
        .status();
    result
}

enum State {
    Idle,
    Checking(Receiver<Result<Release, String>>),
    UpToDate,
    Available(Release),
    Working {
        release: Release,
        progress: Arc<Progress>,
        rx: Receiver<Result<Done, String>>,
    },
    Installed {
        version: String,
        done: Done,
    },
    Failed(String),
}

/// What the app does after [`Updater::ui`].
pub enum UpdateAction {
    None,
    /// The update settings changed: save them.
    SettingsChanged,
    /// Exit, to restart or to run the installer.
    Exit,
}

/// Looks for, downloads and installs updates, with their window.
pub struct Updater {
    exe: Option<PathBuf>,
    method: Method,
    state: State,
    /// The window is shown.
    open: bool,
    /// The user asked: the window also says that nothing is new.
    manual: bool,
    last_check: Option<Instant>,
    /// The user put off the question whether to check.
    question_closed: bool,
    /// The user skipped a version this frame: the settings changed.
    skip_changed: bool,
    /// Never in tests, nor with `DBCRAFT_NO_UPDATE` (for those who
    /// distribute DbCraft themselves).
    disabled: bool,
}

impl Updater {
    pub fn new() -> Self {
        let exe = std::env::current_exe().ok();
        if cfg!(windows)
            && let Some(exe) = &exe
        {
            // What an update of the .zip's program left.
            let _ = std::fs::remove_file(old_program(exe));
        }
        let method = Method::detect(exe.as_deref());
        Self {
            exe,
            method,
            state: State::Idle,
            open: false,
            manual: false,
            last_check: None,
            question_closed: false,
            skip_changed: false,
            disabled: cfg!(test) || std::env::var_os("DBCRAFT_NO_UPDATE").is_some(),
        }
    }

    /// The question whether to check for updates is shown.
    pub fn asking(&self, settings: &Settings) -> bool {
        !self.disabled && settings.updates.check.is_none() && !self.question_closed
    }

    /// Help → Check for Updates.
    pub fn check_now(&mut self, ctx: &egui::Context) {
        self.open = true;
        self.manual = true;
        if matches!(self.state, State::Idle | State::UpToDate | State::Failed(_)) {
            self.start_check(ctx);
        }
    }

    fn start_check(&mut self, ctx: &egui::Context) {
        self.last_check = Some(Instant::now());
        let (tx, rx) = channel();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(latest());
            ctx.request_repaint();
        });
        self.state = State::Checking(rx);
    }

    fn poll(&mut self, ctx: &egui::Context, settings: &Settings) {
        match &self.state {
            State::Checking(rx) => {
                let Ok(result) = rx.try_recv() else {
                    return;
                };
                self.state = match result {
                    Ok(release) if is_newer(release.version(), CURRENT) => {
                        info!("DbCraft {} is available", release.version());
                        if self.manual || settings.updates.skip_version != release.version() {
                            self.open = true;
                        }
                        State::Available(release)
                    }
                    Ok(_) => State::UpToDate,
                    Err(e) => {
                        warn!("looking for updates: {e}");
                        State::Failed(format!("Could not look for updates: {e}"))
                    }
                };
            }
            State::Working { rx, .. } => match rx.try_recv() {
                Ok(Ok(done)) => {
                    let State::Working { release, .. } =
                        std::mem::replace(&mut self.state, State::Idle)
                    else {
                        return;
                    };
                    if let Done::OnExit {
                        installer,
                        msi,
                        exe,
                    } = &done
                    {
                        let mut at_exit = AT_EXIT.lock().unwrap_or_else(|e| e.into_inner());
                        at_exit.install = Some((installer.clone(), *msi));
                        at_exit.exe = Some(exe.clone());
                    }
                    info!("DbCraft {} is installed", release.version());
                    self.state = State::Installed {
                        version: release.version().to_owned(),
                        done,
                    };
                    self.open = true;
                }
                Ok(Err(e)) => {
                    warn!("updating: {e}");
                    self.state = State::Failed(e);
                    self.open = true;
                }
                Err(_) => ctx.request_repaint_after(Duration::from_millis(200)),
            },
            _ => {}
        }
    }

    fn start_install(&mut self, ctx: &egui::Context, release: Release) {
        let Some(exe) = self.exe.clone() else {
            self.state = State::Failed("DbCraft could not tell where it is installed.".into());
            return;
        };
        let progress = Arc::new(Progress::default());
        let (tx, rx) = channel();
        let method = self.method.clone();
        let (r, p, ctx2) = (release.clone(), progress.clone(), ctx.clone());
        std::thread::spawn(move || {
            let _ = tx.send(install(&r, &method, &exe, &p));
            ctx2.request_repaint();
        });
        self.state = State::Working {
            release,
            progress,
            rx,
        };
    }

    /// Checks when it's time, and shows the question and the window.
    pub fn ui(&mut self, ctx: &egui::Context, settings: &mut Settings) -> UpdateAction {
        if self.disabled {
            return UpdateAction::None;
        }
        let mut action = UpdateAction::None;
        if self.asking(settings) {
            action = self.question(ctx, settings);
        }
        self.poll(ctx, settings);
        if settings.updates.check == Some(true) {
            let due = self.last_check.is_none_or(|t| t.elapsed() >= CHECK_EVERY);
            let idle = matches!(self.state, State::Idle | State::UpToDate)
                || matches!(self.state, State::Failed(_) | State::Available(_)) && !self.open;
            if due && idle {
                self.manual = false;
                self.start_check(ctx);
            }
            ctx.request_repaint_after(CHECK_EVERY);
        }
        if self.open && matches!(self.window(ctx, settings), Some(true)) {
            action = UpdateAction::Exit;
        }
        if let UpdateAction::None = action
            && self.skip_changed
        {
            action = UpdateAction::SettingsChanged;
        }
        self.skip_changed = false;
        action
    }

    fn question(&mut self, ctx: &egui::Context, settings: &mut Settings) -> UpdateAction {
        let mut action = UpdateAction::None;
        let modal = egui::Modal::new(egui::Id::new("update-question")).show(ctx, |ui| {
            ui.set_max_width(420.0);
            ui.heading("Look for updates?");
            ui.label(
                "DbCraft can ask GitHub for its latest release at start and once a day, \
                 and offer to install a new version. Nothing about you or your databases \
                 is sent.",
            );
            ui.weak("Settings → Updates changes it later.");
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if ui.button("Look for updates").clicked() {
                    settings.updates.check = Some(true);
                    action = UpdateAction::SettingsChanged;
                }
                if ui.button("Don't look").clicked() {
                    settings.updates.check = Some(false);
                    action = UpdateAction::SettingsChanged;
                }
            });
        });
        if modal.should_close() {
            self.question_closed = true;
        }
        action
    }

    /// The update window; `Some(true)` when DbCraft should exit.
    fn window(&mut self, ctx: &egui::Context, settings: &mut Settings) -> Option<bool> {
        let mut open = self.open;
        let mut exit = false;
        let mut close = false;
        let mut install = None;
        egui::Window::new("DbCraft update")
            .id(egui::Id::new("update-window"))
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.set_max_width(460.0);
                match &self.state {
                    State::Idle => close = true,
                    State::Checking(_) => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label("Looking for a new version…");
                        });
                    }
                    State::UpToDate => {
                        ui.label(format!("DbCraft {CURRENT} is the latest version."));
                        if ui.button("Close").clicked() {
                            close = true;
                        }
                    }
                    State::Available(release) => {
                        ui.heading(format!("DbCraft {} is available", release.version()));
                        ui.label(format!("You have {CURRENT}."));
                        if let Some(notes) = release.body.as_deref().filter(|b| !b.trim().is_empty()) {
                            ui.add_space(4.0);
                            egui::ScrollArea::vertical()
                                .max_height(260.0)
                                .show(ui, |ui| ui.label(notes.trim()));
                        }
                        ui.add_space(6.0);
                        if let Method::Manual(why) = &self.method {
                            ui.label(why);
                        } else if matches!(self.method, Method::Nsis | Method::Msi) {
                            ui.weak("The installer runs when DbCraft exits.");
                        }
                        ui.horizontal(|ui| {
                            if !matches!(self.method, Method::Manual(_))
                                && ui.button("Update now").clicked()
                            {
                                install = Some(release.clone());
                            }
                            if ui.button("Release notes").clicked() {
                                open_url(&release.html_url);
                            }
                            if ui
                                .button("Skip this version")
                                .on_hover_text("Not told about it again; Help → Check for Updates still offers it")
                                .clicked()
                            {
                                settings.updates.skip_version = release.version().to_owned();
                                self.skip_changed = true;
                                close = true;
                            }
                            if ui.button("Later").clicked() {
                                close = true;
                            }
                        });
                    }
                    State::Working { release, progress, .. } => {
                        let done = progress.done.load(Ordering::Relaxed);
                        let total = progress.total.load(Ordering::Relaxed);
                        if progress.installing.load(Ordering::Relaxed) {
                            ui.horizontal(|ui| {
                                ui.spinner();
                                ui.label(format!("Installing DbCraft {}…", release.version()));
                            });
                            if self.method == Method::Deb {
                                ui.weak("The system asks for your password.");
                            }
                        } else {
                            ui.label(format!("Downloading DbCraft {}…", release.version()));
                            let fraction = if total > 0 { done as f32 / total as f32 } else { 0.0 };
                            ui.add(
                                egui::ProgressBar::new(fraction)
                                    .text(format!("{:.1} of {:.1} MB", mb(done), mb(total))),
                            );
                        }
                    }
                    State::Installed { version, done } => match done {
                        Done::Installed(_) => {
                            ui.label(format!(
                                "DbCraft {version} is installed. Restart DbCraft to use it; \
                                 it starts the next time otherwise."
                            ));
                            ui.horizontal(|ui| {
                                if ui.button("Restart now").clicked() {
                                    exit = true;
                                }
                                if ui.button("Later").clicked() {
                                    close = true;
                                }
                            });
                        }
                        Done::OnExit { .. } => {
                            ui.label(format!(
                                "DbCraft {version} is downloaded. Its installer runs when \
                                 DbCraft exits, and asks for administrator rights."
                            ));
                            ui.horizontal(|ui| {
                                if ui.button("Exit, update and restart").clicked() {
                                    exit = true;
                                }
                                if ui.button("Update on exit").clicked() {
                                    close = true;
                                }
                            });
                        }
                    },
                    State::Failed(e) => {
                        ui.label(RichText::new(e).color(ui.visuals().error_fg_color));
                        ui.horizontal(|ui| {
                            if ui.button("Open the releases page").clicked() {
                                open_url(RELEASES);
                            }
                            if ui.button("Close").clicked() {
                                close = true;
                            }
                        });
                    }
                }
            });
        if let Some(release) = install {
            self.start_install(ctx, release);
        }
        if exit {
            let mut at_exit = AT_EXIT.lock().unwrap_or_else(|e| e.into_inner());
            if let State::Installed { done, .. } = &self.state {
                at_exit.restart = Some(match done {
                    Done::Installed(relaunch) => relaunch.clone(),
                    Done::OnExit { exe, .. } => Relaunch::Program(exe.clone()),
                });
            }
        }
        // The download goes on with the window closed; it opens again when
        // it's done.
        self.open = open && !close;
        if !self.open && matches!(self.state, State::Failed(_) | State::UpToDate) {
            self.state = State::Idle;
        }
        Some(exit)
    }
}

fn mb(bytes: u64) -> f64 {
    bytes as f64 / 1_000_000.0
}

fn open_url(url: &str) {
    if let Err(e) = crate::desktop::open_path(Path::new(url)) {
        warn!("could not open {url}: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert!(is_newer("0.19.0", "0.18.0"));
        assert!(is_newer("v0.18.1", "0.18.0"));
        assert!(is_newer("1.0.0", "0.99.9"));
        assert!(is_newer("0.10.0", "0.9.0"));
        assert!(!is_newer("0.18.0", "0.18.0"));
        assert!(!is_newer("0.17.3", "0.18.0"));
        assert!(!is_newer("0.19.0-rc1", "0.18.0"));
    }

    /// The names release.yml gives the packages of v0.18.0.
    #[test]
    fn asset_names() {
        let names = |thick: bool| {
            let appimage = Method::AppImage(PathBuf::new());
            let app = Method::MacApp(PathBuf::new());
            [
                (&appimage, "linux", "x86_64"),
                (&Method::Deb, "linux", "x86_64"),
                (&Method::Archive, "linux", "x86_64"),
                (&Method::Nsis, "windows", "x86_64"),
                (&Method::Nsis, "windows", "aarch64"),
                (&Method::Msi, "windows", "x86_64"),
                (&Method::Msi, "windows", "aarch64"),
                (&Method::Archive, "windows", "x86_64"),
                (&Method::Archive, "windows", "aarch64"),
                (&app, "macos", "x86_64"),
                (&app, "macos", "aarch64"),
                (&Method::Archive, "macos", "x86_64"),
                (&Method::Archive, "macos", "aarch64"),
            ]
            .map(|(m, os, arch)| asset_name(m, "0.18.0", os, arch, thick).unwrap())
        };
        assert_eq!(
            names(false),
            [
                "dbcraft_0.18.0_x86_64.AppImage",
                "dbcraft_0.18.0_amd64.deb",
                "dbcraft-v0.18.0-linux-x86_64.tar.gz",
                "dbcraft_0.18.0_x64-setup.exe",
                "dbcraft_0.18.0_arm64-setup.exe",
                "dbcraft_0.18.0_x64_en-US.msi",
                "dbcraft_0.18.0_arm64_en-US.msi",
                "dbcraft-v0.18.0-windows-x86_64.zip",
                "dbcraft-v0.18.0-windows-aarch64.zip",
                "dbcraft_0.18.0_x64.dmg",
                "dbcraft_0.18.0_aarch64.dmg",
                "dbcraft-v0.18.0-macos-x86_64.tar.gz",
                "dbcraft-v0.18.0-macos-aarch64.tar.gz",
            ]
        );
        assert_eq!(
            names(true)[0],
            "dbcraft-instantclient_0.18.0_x86_64.AppImage"
        );
        assert_eq!(
            names(true)[2],
            "dbcraft-v0.18.0-linux-x86_64-instantclient.tar.gz"
        );
        assert_eq!(
            names(true)[8],
            "dbcraft-v0.18.0-windows-aarch64-instantclient.zip"
        );
        assert_eq!(
            asset_name(&Method::Deb, "0.18.0", "linux", "aarch64", false),
            None
        );
        assert_eq!(
            asset_name(
                &Method::Manual(String::new()),
                "0.18.0",
                "linux",
                "x86_64",
                false
            ),
            None
        );
    }

    #[test]
    fn checksums() {
        let sums = "8a90  dbcraft-instantclient_0.18.0_aarch64.dmg\n\
                    45EC  dbcraft_0.18.0_amd64.deb\n\
                    fbcf *dbcraft_0.18.0_x64-setup.exe\n";
        assert_eq!(
            checksum_of(sums, "dbcraft_0.18.0_amd64.deb").as_deref(),
            Some("45ec")
        );
        assert_eq!(
            checksum_of(sums, "dbcraft_0.18.0_x64-setup.exe").as_deref(),
            Some("fbcf")
        );
        assert_eq!(checksum_of(sums, "dbcraft_0.18.0_aarch64.dmg"), None);
    }

    /// Downloads v0.18.0's Linux archive from GitHub and checks it as an
    /// update does: `cargo test -p dbcraft-app update -- --ignored`.
    #[test]
    #[ignore = "downloads from GitHub"]
    fn downloads_and_checks_a_release() {
        let text =
            get_text("https://api.github.com/repos/ortic/dbcraft/releases/tags/v0.18.0").unwrap();
        let release: Release = serde_json::from_str(&text).unwrap();
        assert_eq!(release.version(), "0.18.0");
        let name = asset_name(&Method::Archive, "0.18.0", "linux", "x86_64", false).unwrap();
        let asset = release.assets.iter().find(|a| a.name == name).unwrap();
        let sums = release
            .assets
            .iter()
            .find(|a| a.name == "SHA256SUMS.txt")
            .unwrap();
        let expected = checksum_of(&get_text(&sums.browser_download_url).unwrap(), &name).unwrap();
        let to = std::env::temp_dir().join(format!("dbcraft-download-test-{}", std::process::id()));
        let progress = Progress::default();
        download(&asset.browser_download_url, &to, &expected, &progress).unwrap();
        assert_eq!(progress.done.load(Ordering::Relaxed), asset.size);
        let wrong = "0".repeat(64);
        let error = download(&asset.browser_download_url, &to, &wrong, &progress).unwrap_err();
        assert!(error.contains("doesn't match"), "{error}");
        assert!(!to.exists());
        // The whole update of an unpacked archive's program.
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        if !dbcraft_db::THICK {
            let dir =
                std::env::temp_dir().join(format!("dbcraft-archive-test-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let exe = dir.join("dbcraft");
            std::fs::write(&exe, "old").unwrap();
            let done = install(&release, &Method::Archive, &exe, &Progress::default()).unwrap();
            assert!(matches!(done, Done::Installed(Relaunch::Program(p)) if p == exe));
            let new = std::fs::read(&exe).unwrap();
            assert!(new.starts_with(b"\x7fELF") && new.len() > 1 << 20);
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(exe.metadata().unwrap().permissions().mode() & 0o777, 0o755);
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[test]
    fn installer_lines() {
        let setup = Path::new(r"C:\Temp\dbcraft_0.19.0_x64-setup.exe");
        let exe = Path::new(r"C:\Program Files\DbCraft\dbcraft.exe");
        assert_eq!(
            installer_line(setup, false, Some(exe)),
            r#"/C ping -n 3 127.0.0.1 >nul & start "" /wait "C:\Temp\dbcraft_0.19.0_x64-setup.exe" /S & start "" "C:\Program Files\DbCraft\dbcraft.exe""#
        );
        let msi = Path::new(r"C:\Temp\dbcraft_0.19.0_x64_en-US.msi");
        assert_eq!(
            installer_line(msi, true, None),
            r#"/C ping -n 3 127.0.0.1 >nul & start "" /wait msiexec /i "C:\Temp\dbcraft_0.19.0_x64_en-US.msi" /passive /norestart"#
        );
    }

    #[test]
    fn replaces_an_appimage_named_after_its_version() {
        let dir =
            std::env::temp_dir().join(format!("dbcraft-appimage-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let new = dir.join("downloaded");
        std::fs::write(&new, "new").unwrap();
        let versioned = dir.join(format!("dbcraft_{CURRENT}_x86_64.AppImage"));
        std::fs::write(&versioned, "old").unwrap();
        let Relaunch::AppImage(to) = install_appimage(&new, &versioned, "99.0.0").unwrap() else {
            panic!("expected an AppImage");
        };
        assert_eq!(to, dir.join("dbcraft_99.0.0_x86_64.AppImage"));
        assert_eq!(std::fs::read_to_string(&to).unwrap(), "new");
        assert!(!versioned.exists());
        let plain = dir.join("DbCraft.AppImage");
        std::fs::write(&plain, "old").unwrap();
        let Relaunch::AppImage(to) = install_appimage(&new, &plain, "99.0.0").unwrap() else {
            panic!("expected an AppImage");
        };
        assert_eq!(to, plain);
        assert_eq!(std::fs::read_to_string(&plain).unwrap(), "new");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
