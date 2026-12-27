//! Updating from the fork's `main`: fetch it, pull it, build it here, then swap the running
//! program for the new build. The old file stays next to the new one and watches over the first
//! seconds of it: if it does not start, everything goes back to how it was.
use crate::jobs::{Link, Msg};
use crate::{guard, win};
use smooth_core::i18n::tr;
use smooth_core::release::{Memory, Note, Release, Version, REPO};
use smooth_core::store;
use smooth_platform::util::thread;
use std::collections::VecDeque;
use std::io::{BufRead, BufReader};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use windows::Win32::System::Threading::{CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, DETACHED_PROCESS};

/// What came of looking for a new version.
pub enum Answer {
    /// A newer version on the fork's main, with the commit to build.
    Newest { release: Release, commit: String },
    /// Running the newest commit on main.
    Nothing,
    /// The fork could not be reached.
    Silence,
    /// Local repository or build problem.
    Error(String),
}

/// What is remembered between two runs.
pub fn memory_file() -> PathBuf {
    crate::app::file("update.json")
}
fn exe() -> PathBuf {
    std::env::current_exe().unwrap_or_default()
}
/// The files next to the program that updating needs: the one to come and the one before.
fn new(exe: &Path) -> PathBuf {
    exe.with_extension("new.exe")
}
fn old(exe: &Path) -> PathBuf {
    exe.with_extension("old.exe")
}
/// Once nobody needs them any more.
pub fn clean() {
    clean_beside(&exe());
}
pub fn clean_beside(exe: &Path) {
    for f in [new(exe), old(exe)] {
        let _ = std::fs::remove_file(f);
    }
}

/// The commit this program was built from, stamped in by `build.rs`.
pub fn build_commit() -> &'static str {
    env!("SMOOTH_BUILD_COMMIT")
}
/// The source folder this program was built from; `SMOOTH_REPO` overrides it.
pub fn repo_dir() -> PathBuf {
    std::env::var_os("SMOOTH_REPO").filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(|| PathBuf::from(env!("SMOOTH_REPO_DIR")))
}
fn short(commit: &str) -> String {
    commit.chars().take(8).collect()
}

fn git(repo: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .current_dir(repo)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW.0)
        .output()
        .map_err(|e| format!("git: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(if err.is_empty() { format!("git {} failed", args.join(" ")) } else { err })
    }
}

fn version_in(toml: &str) -> Option<Version> {
    toml.lines().find_map(|l| {
        let v = l.trim().strip_prefix("version = ")?.trim().trim_matches('"');
        Version::parse(v)
    })
}

fn notes(repo: &Path, build: &str, target: &str) -> Vec<Note> {
    let mut out = vec![];
    if !build.is_empty() && build != target {
        out.push(Note::Head(format!("{} → {}", short(build), short(target))));
    }
    let subjects = if !build.is_empty() && build != target {
        git(repo, &["log", "--format=%s", &format!("{build}..{target}")]).ok()
    } else {
        None
    };
    let subjects = subjects.filter(|s| !s.trim().is_empty()).or_else(|| git(repo, &["log", "-n", "1", "--format=%s", target]).ok()).unwrap_or_default();
    for line in subjects.lines().take(40) {
        let line = line.trim();
        if !line.is_empty() {
            out.push(Note::Item(line.to_string()));
        }
    }
    if out.is_empty() {
        out.push(Note::Text("New commit on main".into()));
    }
    out
}

/// Look at the fork's main without touching the working tree. The installed copy knows the
/// commit it was built from; if main is anywhere else, that is an update.
fn check() -> Answer {
    let repo = repo_dir();
    if !repo.join(".git").exists() {
        return Answer::Error(format!("Smooth source folder is not a git repository: {}", repo.display()));
    }
    let build = build_commit();
    if build.is_empty() {
        return Answer::Error("This copy was built without a git commit; rebuild from the source folder".into());
    }
    let fetched = git(&repo, &["fetch", "--quiet", "origin"]);
    let head = git(&repo, &["rev-parse", "HEAD"]).ok();
    let remote = if fetched.is_ok() { git(&repo, &["rev-parse", "origin/main"]).ok() } else { None };
    let target = match (&remote, &head) {
        (Some(r), _) if r != build => Some(r.clone()),
        (_, Some(h)) if h != build => Some(h.clone()),
        _ => None,
    };
    let Some(target) = target else {
        return match fetched {
            Ok(_) => Answer::Nothing,
            Err(_) => Answer::Silence,
        };
    };
    let version = git(&repo, &["show", &format!("{target}:Cargo.toml")]).ok().and_then(|t| version_in(&t)).unwrap_or_else(Version::own);
    let page = format!("https://github.com/{REPO}/compare/{}...{}", build, target);
    let release = Release { version, notes: notes(&repo, build, &target), url: String::new(), api: String::new(), size: 0, sum: String::new(), page };
    Answer::Newest { release, commit: target }
}

pub fn look(link: &Link) {
    let link = link.clone();
    thread("update", move || {
        link.send(Msg::Release(check()));
    });
}

fn find_cargo() -> Result<PathBuf, String> {
    if let Some(c) = std::env::var_os("CARGO").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(c));
    }
    let mut bases: Vec<PathBuf> = vec![];
    if let Some(h) = std::env::var_os("CARGO_HOME") {
        bases.push(PathBuf::from(h));
    }
    if let Some(h) = std::env::var_os("USERPROFILE") {
        bases.push(PathBuf::from(h).join(".cargo"));
    }
    for base in bases {
        let p = base.join("bin").join("cargo.exe");
        if p.is_file() {
            return Ok(p);
        }
    }
    Ok(PathBuf::from("cargo.exe"))
}

/// Build the pulled tree in place, reporting progress as Cargo starts its units.
fn build_here(repo: &Path, link: Option<&Link>) -> Result<PathBuf, String> {
    let cargo = find_cargo()?;
    let mut cmd = Command::new(&cargo);
    cmd.current_dir(repo).args(["build", "--release", "-p", "smooth-shell"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped()).creation_flags(CREATE_NO_WINDOW.0);
    let mut dirs: Vec<PathBuf> = cargo.parent().map(|p| vec![p.to_path_buf()]).unwrap_or_default();
    dirs.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()));
    if let Ok(joined) = std::env::join_paths(dirs) {
        cmd.env("PATH", joined);
    }
    let mut child = cmd.spawn().map_err(|e| format!("{} {e}", tr("Smooth cannot start cargo:")))?;
    let stderr = child.stderr.take().ok_or("cargo has no error stream")?;
    let mut tail: VecDeque<String> = VecDeque::new();
    let mut step = 0.12f32;
    for line in BufReader::new(stderr).lines().map_while(Result::ok) {
        if !line.trim().is_empty() {
            if tail.len() == 12 {
                tail.pop_front();
            }
            tail.push_back(line.clone());
        }
        if line.trim_start().starts_with("Compiling") {
            step = (step + 0.04).min(0.85);
            if let Some(l) = link {
                l.send(Msg::Fetched(step));
            }
        }
    }
    let status = child.wait().map_err(|e| format!("cargo: {e}"))?;
    if !status.success() {
        let detail: Vec<String> = tail.into_iter().collect();
        return Err(format!("cargo build failed:\n{}", detail.join("\n")));
    }
    Ok(repo.join("target").join("release").join("smooth.exe"))
}

fn tell(link: Option<&Link>, at: f32) {
    if let Some(l) = link {
        l.send(Msg::Fetched(at));
    }
}

/// Pull the fork's main, build it here and put the built copy in place.
fn build_and_replace(link: Option<&Link>, r: &Release, trial: bool) -> Result<(), String> {
    let repo = repo_dir();
    if !repo.join(".git").exists() {
        return Err(format!("Smooth source folder is not a git repository: {}", repo.display()));
    }
    tell(link, 0.03);
    git(&repo, &["pull", "--ff-only", "--quiet", "origin", "main"])?;
    tell(link, 0.12);
    let built = build_here(&repo, link)?;
    tell(link, 0.9);
    let bytes = std::fs::read(&built).map_err(|e| format!("{} {e}", tr("Smooth cannot read the built program:")))?;
    replace(&exe(), &bytes, r, trial)
}

/// Fetch it and put it in place. When that has worked, this program only has to end.
pub fn fetch(link: &Link, r: Release, trial: bool) {
    let link = link.clone();
    thread("update", move || {
        let done = build_and_replace(Some(&link), &r, trial);
        link.send(Msg::Updated(done));
    });
}

/// `smooth.exe --update`: stop a running copy, pull, build and restart with the new one.
pub fn update_now() -> Result<(), String> {
    match check() {
        Answer::Newest { release, commit } => {
            if let Some(pid) = win::call(win::Call::Quit) {
                let _ = guard::ended(pid, Duration::from_secs(10));
            }
            println!("Building Smooth {} from {}…", release.version, short(&commit));
            build_and_replace(None, &release, false)?;
            println!("Installed; starting Smooth {}", release.version);
            Ok(())
        }
        Answer::Nothing => {
            println!("Smooth is up to date ({}).", short(build_commit()));
            Ok(())
        }
        Answer::Silence => Err("Could not reach origin".into()),
        Answer::Error(e) => Err(e),
    }
}

fn replace(exe: &Path, bytes: &[u8], r: &Release, trial: bool) -> Result<(), String> {
    let (new, old) = (new(exe), old(exe));
    let write = || {
        use std::io::Write;
        let mut f = std::fs::File::create(&new)?;
        f.write_all(bytes)?;
        f.sync_all()
    };
    // A folder that belongs to administrators, for example.
    write().map_err(|e| format!("{} {e}", tr("Smooth cannot change its own file:")))?;
    if says(&new).as_deref() != Some(&format!("{} {}", smooth_core::APP, r.version)) {
        let _ = std::fs::remove_file(&new);
        return Err(tr("The new version does not start on this computer").into());
    }
    make_room(&old, Duration::from_secs(30));
    // Windows lets a program that is running be renamed, but not overwritten.
    let swapped = std::fs::rename(exe, &old).and_then(|_| std::fs::rename(&new, exe).inspect_err(|_| drop(std::fs::rename(&old, exe))));
    swapped.map_err(|e| format!("{} {e}", tr("Smooth cannot change its own file:")))?;
    let mut c = Command::new(&old);
    c.args(["--handover", &std::process::id().to_string(), &r.version.to_string()]).args(trial.then_some("--try"));
    c.creation_flags(CREATE_NEW_PROCESS_GROUP.0 | DETACHED_PROCESS.0).spawn().map(drop).map_err(|e| {
        let _ = std::fs::rename(exe, &new);
        let _ = std::fs::rename(&old, exe);
        e.to_string()
    })
}
/// Right after an update the program before it still watches over this one, and Windows keeps the file of whatever is running.
fn make_room(old: &Path, time: Duration) {
    let since = Instant::now();
    while std::fs::remove_file(old).is_err() && old.exists() && since.elapsed() < time {
        std::thread::sleep(Duration::from_millis(200));
    }
}
/// What a program answers to `--version`, if it does so within a moment.
fn says(exe: &Path) -> Option<String> {
    let mut p = Command::new(exe).arg("--version").stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).creation_flags(CREATE_NO_WINDOW.0).spawn().ok()?;
    // Whoever looks for viruses wants to see a new program first, and may take a while.
    let end = wait(&mut p, Duration::from_secs(20));
    if end.is_none() {
        let _ = p.kill();
    }
    let out = p.wait_with_output().ok()?;
    end.filter(|ok| *ok).map(|_| String::from_utf8_lossy(&out.stdout).trim().to_string())
}
/// `Some(true)`: it has ended well. `None`: it is still running after that time.
fn wait(p: &mut Child, time: Duration) -> Option<bool> {
    let since = Instant::now();
    loop {
        if let Ok(Some(s)) = p.try_wait() {
            return Some(s.success());
        }
        if since.elapsed() > time {
            return None;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The old program, started under its new name: wait for the running copy to end, start the new one,
/// and take its place again if it ends badly or never gets anywhere.
pub fn hand_over(pid: u32, version: &str, args: &[String]) {
    if !guard::ended(pid, Duration::from_secs(20)) {
        smooth_platform::wins::end(pid);
    }
    let me = exe();
    // smooth.old.exe → smooth.exe
    let exe = me.with_extension("").with_extension("exe");
    if exe == me {
        return;
    }
    let start = || Command::new(&exe).args(args).creation_flags(CREATE_NEW_PROCESS_GROUP.0 | DETACHED_PROCESS.0).spawn();
    let ok = start().is_ok_and(|mut p| match wait(&mut p, Duration::from_secs(20)) {
        // Somebody may have closed it already.
        Some(ok) => ok,
        None if win::there() => true,
        None => {
            let _ = p.kill();
            false
        }
    });
    if ok {
        return;
    }
    // Its guard may still be busy with the taskbar, so the file can be renamed but not deleted.
    let _ = std::fs::remove_file(new(&exe));
    if std::fs::rename(&exe, new(&exe)).and_then(|_| std::fs::rename(&me, &exe)).is_ok() {
        let mut m: Memory = store::load(&memory_file());
        m.failed = version.into();
        let _ = store::save(&memory_file(), &m);
    }
    let _ = start();
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn names_of_the_files() {
        let exe = Path::new(r"C:\Some.folder\smooth.exe");
        assert_eq!(new(exe), Path::new(r"C:\Some.folder\smooth.new.exe"));
        assert_eq!(old(exe).with_extension("").with_extension("exe"), exe);
    }
    /// Two updates in a row: the second one waits for the watch of the first to end.
    #[test]
    fn waits_for_a_file_in_use() {
        use std::os::windows::fs::OpenOptionsExt;
        let old = std::env::temp_dir().join(format!("smooth-room-{}.exe", std::process::id()));
        std::fs::write(&old, "the one before").unwrap();
        let held = std::fs::OpenOptions::new().read(true).share_mode(0).open(&old).unwrap();
        make_room(&old, Duration::from_millis(100));
        assert!(old.exists());
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(held);
        });
        make_room(&old, Duration::from_secs(20));
        assert!(!old.exists());
        t.join().unwrap();
    }
    /// Something that is not the program must leave the running one alone.
    #[test]
    fn a_wrong_file_changes_nothing() {
        let dir = std::env::temp_dir().join(format!("smooth-update-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("smooth.exe");
        std::fs::write(&exe, "the old one").unwrap();
        let r = Release { version: Version(9, 9, 9), notes: vec![], url: String::new(), api: String::new(), size: 0, sum: String::new(), page: String::new() };
        assert!(replace(&exe, b"not a program", &r, false).is_err());
        assert_eq!(std::fs::read_to_string(&exe).unwrap(), "the old one");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
