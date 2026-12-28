//! Writes jobs into a folder, as PDFs where Ghostscript can make them. Every job
//! goes to disk in its own language at once and stays there until its PDF is complete.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::{Job, Language, Output};

/// Jobs waiting for the disk or Ghostscript, before the printer gets busy.
const MAX_WAITING: usize = 64 << 20;
/// What a job counts at least, so that small ones cannot pile up.
const MIN_JOB: usize = 1 << 20;
const MAX_TITLE: usize = 80;

#[derive(Clone, Copy)]
struct Limits {
    time: Duration,
    /// How long a job may still take once the machine is off. The Mac app waits 3 seconds.
    closing: Duration,
    /// Bytes on disk while it runs, the PDF included.
    disk: u64,
    memory_kib: u32,
}

const LIMITS: Limits = Limits { time: Duration::from_secs(600), closing: Duration::from_secs(2), disk: 1 << 30, memory_kib: 1 << 20 };

pub struct Folder {
    jobs: Option<Sender<Job>>,
    waiting: Arc<AtomicUsize>,
    closing: Arc<AtomicBool>,
    workers: Vec<JoinHandle<()>>,
}

impl Folder {
    /// Prints into `folder`, with the Ghostscript at `ghostscript` or else the one that is installed.
    pub fn new(folder: PathBuf, ghostscript: Option<PathBuf>) -> Folder {
        Folder::with_limits(folder, ghostscript, LIMITS)
    }

    fn with_limits(folder: PathBuf, ghostscript: Option<PathBuf>, limits: Limits) -> Folder {
        let (jobs, queue) = channel();
        let (saved, to_convert) = channel();
        let (waiting, closing) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicBool::new(false)));
        let writer = Writer { folder, waiting: waiting.clone() };
        let press = Press { ghostscript, limits, waiting: waiting.clone(), closing: closing.clone() };
        let start = |name: &str, run: Box<dyn FnOnce() + Send>| {
            let thread = std::thread::Builder::new().name(name.into()).spawn(run);
            thread.map_err(|e| eprintln!("printer: cannot start its thread: {e}")).ok()
        };
        let writer = start("printer", Box::new(move || writer.run(queue, saved)));
        let press = start("printer pdf", Box::new(move || press.run(to_convert)));
        Folder { jobs: Some(jobs), waiting, closing, workers: writer.into_iter().chain(press).collect() }
    }
}

impl Output for Folder {
    fn print(&mut self, job: Job) {
        self.waiting.fetch_add(job.data.len().max(MIN_JOB), Ordering::Relaxed);
        if self.jobs.as_ref().is_none_or(|j| j.send(job).is_err()) {
            eprintln!("printer: a job is lost because the printer's thread is gone");
        }
    }

    fn busy(&self) -> bool {
        self.waiting.load(Ordering::Relaxed) > MAX_WAITING
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        self.closing.store(true, Ordering::Relaxed);
        self.jobs = None;
        for w in self.workers.drain(..) {
            let _ = w.join();
        }
    }
}

/// A job on disk that can become a PDF.
struct Saved {
    raw: PathBuf,
    title: String,
    /// What it counts in `waiting`.
    size: usize,
}

struct Writer {
    folder: PathBuf,
    waiting: Arc<AtomicUsize>,
}

impl Writer {
    fn run(self, queue: Receiver<Job>, saved: Sender<Saved>) {
        let mut names = Names::default();
        for job in queue {
            let size = job.data.len().max(MIN_JOB);
            let kept = self.save(&mut names, job, size).is_some_and(|s| saved.send(s).is_ok());
            if !kept {
                self.waiting.fetch_sub(size, Ordering::Relaxed);
            }
        }
    }

    fn save(&self, names: &mut Names, job: Job, size: usize) -> Option<Saved> {
        let title = file_name(&job.title);
        let written = names.write(&self.folder, &title, job.language.extension(), &mut &job.data[..]);
        let raw = written.or_else(|e| {
            let spare = std::env::temp_dir().join("pcslop prints");
            eprintln!("printer: cannot write to {}: {e}; using {}", self.folder.display(), spare.display());
            names.write(&spare, &title, job.language.extension(), &mut &job.data[..])
        });
        let raw = raw.map_err(|e| eprintln!("printer: a job is lost: {e}")).ok()?;
        if job.language != Language::PostScript {
            eprintln!("printer: saved {}; only PostScript becomes a PDF", raw.display());
            return None;
        }
        Some(Saved { raw, title, size })
    }
}

struct Press {
    ghostscript: Option<PathBuf>,
    limits: Limits,
    waiting: Arc<AtomicUsize>,
    closing: Arc<AtomicBool>,
}

impl Press {
    fn run(self, queue: Receiver<Saved>) {
        let closed_at = OnceLock::new();
        let mut names = Names::default();
        for job in queue {
            self.print(&mut names, &job, &closed_at);
            self.waiting.fetch_sub(job.size, Ordering::Relaxed);
        }
    }

    fn print(&self, names: &mut Names, job: &Saved, closed_at: &OnceLock<Instant>) {
        let raw = &job.raw;
        let Some(gs) = self.ghostscript.clone().or_else(find_ghostscript) else {
            return eprintln!("printer: saved {}; install Ghostscript to get PDFs", raw.display());
        };
        match self.convert(names, &gs, job, closed_at) {
            Ok(pdf) => {
                eprintln!("printer: saved {}", pdf.display());
                if let Err(e) = fs::remove_file(raw) {
                    eprintln!("printer: cannot remove {}: {e}", raw.display());
                }
            }
            Err(e) => eprintln!("printer: saved {}; no PDF: {e}", raw.display()),
        }
    }

    fn convert(&self, names: &mut Names, gs: &Path, job: &Saved, closed_at: &OnceLock<Instant>) -> Result<PathBuf, String> {
        let work = WorkDir::new().map_err(|e| format!("no temporary folder: {e}"))?;
        let log = File::create(work.0.join("log")).map_err(|e| e.to_string())?;
        let errors = log.try_clone().map_err(|e| e.to_string())?;
        let input = File::open(&job.raw).map_err(|e| e.to_string())?;
        let mut child = Command::new(gs)
            .args(["-dSAFER", "-dBATCH", "-dNOPAUSE", "-q", "-sDEVICE=pdfwrite", "-sOutputFile=out.pdf"])
            .arg(format!("-K{}", self.limits.memory_kib))
            .arg("-")
            .current_dir(&work.0)
            .env("TMPDIR", &work.0)
            .env_remove("GS_OPTIONS")
            .stdin(input)
            .stdout(Stdio::from(log))
            .stderr(errors)
            .spawn()
            .map_err(|e| format!("cannot run {}: {e}", gs.display()))?;
        let started = Instant::now();
        let status = loop {
            if let Some(s) = child.try_wait().map_err(|e| e.to_string())? {
                break s;
            }
            let closing = self.closing.load(Ordering::Relaxed) && closed_at.get_or_init(Instant::now).elapsed() > self.limits.closing;
            let why = if closing {
                Some("the machine is off")
            } else if started.elapsed() > self.limits.time {
                Some("Ghostscript takes too long")
            } else if work.size() > self.limits.disk {
                Some("it gets too big")
            } else {
                None
            };
            if let Some(why) = why {
                let _ = child.kill();
                let _ = child.wait();
                return Err(why.into());
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        if !status.success() {
            return Err(format!("Ghostscript failed ({status}): {}", work.complaint()));
        }
        let mut pdf = File::open(work.0.join("out.pdf")).map_err(|_| "Ghostscript made no pages".to_string())?;
        let folder = job.raw.parent().ok_or("no folder")?;
        names.write(folder, &job.title, "pdf", &mut pdf).map_err(|e| e.to_string())
    }
}

/// A private temporary folder that goes away again.
struct WorkDir(PathBuf);

impl WorkDir {
    fn new() -> io::Result<WorkDir> {
        use std::os::unix::fs::DirBuilderExt;
        static COUNT: AtomicUsize = AtomicUsize::new(0);
        let name = format!("pcslop-print-{}-{}", std::process::id(), COUNT.fetch_add(1, Ordering::Relaxed));
        let dir = std::env::temp_dir().join(name);
        let _ = fs::remove_dir_all(&dir);
        fs::DirBuilder::new().mode(0o700).create(&dir)?;
        Ok(WorkDir(dir))
    }

    fn size(&self) -> u64 {
        let entries = fs::read_dir(&self.0).into_iter().flatten().flatten();
        entries.filter_map(|e| e.metadata().ok()).map(|m| m.len()).sum()
    }

    /// The line of Ghostscript's output that says what went wrong.
    fn complaint(&self) -> String {
        use std::io::Read;
        let mut text = Vec::new();
        let _ = File::open(self.0.join("log")).and_then(|f| f.take(64 << 10).read_to_end(&mut text));
        let text = String::from_utf8_lossy(&text);
        let line = text.lines().find(|l| l.contains("Error")).or(text.lines().next()).unwrap_or("no message");
        line.chars().filter(|c| !c.is_control()).take(200).collect()
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The number each name got last, so that the thousandth file of a name does not try them all.
#[derive(Default)]
struct Names(HashMap<PathBuf, u32>);

impl Names {
    /// Writes `from` to `title.extension`, or `title 2.extension` and so on if there is one.
    fn write(&mut self, folder: &Path, title: &str, extension: &str, from: &mut dyn io::Read) -> io::Result<PathBuf> {
        fs::create_dir_all(folder)?;
        if self.0.len() > 1000 {
            self.0.clear();
        }
        let first = folder.join(format!("{title}.{extension}"));
        let last = self.0.entry(first.clone()).or_default();
        if !first.exists() {
            *last = 0;
        }
        loop {
            *last += 1;
            let path = if *last == 1 { first.clone() } else { folder.join(format!("{title} {last}.{extension}")) };
            let mut file = match File::create_new(&path) {
                Ok(f) => f,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            };
            if let Err(e) = io::copy(from, &mut file).and_then(|_| file.flush()) {
                let _ = fs::remove_file(&path);
                return Err(e);
            }
            return Ok(path);
        }
    }
}

/// A file name out of whatever the guest called its job.
fn file_name(title: &str) -> String {
    let safe = |c: char| if c.is_alphanumeric() || " -_.,()+&'".contains(c) { c } else { ' ' };
    let words: String = title.chars().take(4 * MAX_TITLE).map(safe).collect();
    let words: String = words.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(MAX_TITLE).collect();
    let name = words.trim_matches(|c: char| c == '.' || c == ' ' || c == '-');
    let name = name.strip_suffix(".pdf").unwrap_or(name);
    if name.is_empty() { "Print job".into() } else { name.into() }
}

/// Ghostscript from `PATH` or where Homebrew and Nix put it. An app starts without the shell's `PATH`.
pub fn find_ghostscript() -> Option<PathBuf> {
    let var = |v| std::env::var_os(v).unwrap_or_default();
    let mut folders: Vec<PathBuf> = std::env::split_paths(&var("PATH")).filter(|p| p.is_absolute()).collect();
    folders.extend(["/opt/homebrew/bin", "/usr/local/bin", "/run/current-system/sw/bin", "/nix/var/nix/profiles/default/bin"].map(PathBuf::from));
    folders.push(Path::new(&var("HOME")).join(".nix-profile/bin"));
    folders.push(Path::new("/etc/profiles/per-user").join(var("USER")).join("bin"));
    folders.into_iter().map(|f| f.join("gs")).find(|p| p.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Temp(PathBuf);

    impl Temp {
        fn new(name: &str) -> Temp {
            let dir = std::env::temp_dir().join(format!("pcslop-folder-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Temp(dir)
        }
        fn script(&self, body: &str) -> PathBuf {
            use std::os::unix::fs::PermissionsExt;
            let path = self.0.join("fake-gs");
            fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
            path
        }
        fn out(&self) -> PathBuf {
            self.0.join("out")
        }
        fn files(&self) -> Vec<String> {
            let mut names: Vec<_> = fs::read_dir(self.out()).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
            names.sort();
            names
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn job(title: &str, data: &[u8]) -> Job {
        Job { title: title.into(), language: Language::PostScript, data: data.to_vec() }
    }

    /// Prints with a stand-in for Ghostscript and waits until it is done.
    fn print(t: &Temp, gs: PathBuf, limits: Limits, jobs: Vec<Job>) {
        let mut f = Folder::with_limits(t.out(), Some(gs), limits);
        jobs.into_iter().for_each(|j| f.print(j));
    }

    #[test]
    fn a_job_becomes_a_pdf_and_leaves_nothing_else() {
        let t = Temp::new("pdf");
        let gs = t.script("cat > out.pdf");
        print(&t, gs, LIMITS, vec![job("Letter", b"%!PS one"), job("Letter", b"%!PS two")]);
        assert_eq!(t.files(), ["Letter 2.pdf", "Letter.pdf"]);
        assert_eq!(fs::read(t.out().join("Letter.pdf")).unwrap(), b"%!PS one");
    }

    #[test]
    fn earlier_files_are_never_overwritten() {
        let t = Temp::new("keep");
        fs::create_dir_all(t.out()).unwrap();
        for name in ["a.pdf", "a.ps"] {
            fs::write(t.out().join(name), "mine").unwrap();
        }
        let gs = t.script("cat > out.pdf");
        print(&t, gs, LIMITS, vec![job("a", b"%!PS")]);
        assert_eq!(t.files(), ["a 2.pdf", "a.pdf", "a.ps"]);
        for name in ["a.pdf", "a.ps"] {
            assert_eq!(fs::read(t.out().join(name)).unwrap(), b"mine");
        }
    }

    #[test]
    fn the_postscript_stays_when_ghostscript_is_missing_or_fails() {
        let t = Temp::new("fails");
        let none = t.0.join("nowhere");
        print(&t, none, LIMITS, vec![job("missing", b"%!PS")]);
        print(&t, t.script("echo half > out.pdf; echo 'Error: /undefined in x'; exit 1"), LIMITS, vec![job("fails", b"%!PS")]);
        print(&t, t.script("exit 0"), LIMITS, vec![job("no pages", b"%!PS")]);
        assert_eq!(t.files(), ["fails.ps", "missing.ps", "no pages.ps"]);
        assert_eq!(fs::read(t.out().join("fails.ps")).unwrap(), b"%!PS");
    }

    #[test]
    fn a_runaway_job_is_stopped() {
        let t = Temp::new("runaway");
        let short = Limits { time: Duration::from_millis(100), ..LIMITS };
        let closing = Limits { closing: Duration::from_millis(100), ..LIMITS };
        let small = Limits { disk: 1000, ..LIMITS };
        print(&t, t.script("exec sleep 60"), short, vec![job("slow", b"%!PS")]);
        print(&t, t.script("exec sleep 60"), closing, vec![job("off", b"%!PS")]);
        print(&t, t.script("head -c 5000 /dev/zero > out.pdf; exec sleep 60"), small, vec![job("big", b"%!PS")]);
        assert_eq!(t.files(), ["big.ps", "off.ps", "slow.ps"]);
    }

    #[test]
    fn a_slow_job_does_not_keep_the_next_ones_off_the_disk() {
        let t = Temp::new("queue");
        fs::create_dir_all(t.out()).unwrap();
        let mut f = Folder::with_limits(t.out(), Some(t.script("exec sleep 60")), Limits { closing: Duration::ZERO, ..LIMITS });
        (0..3).for_each(|n| f.print(job(&format!("job {n}"), b"%!PS")));
        let start = Instant::now();
        while t.files().len() < 3 && start.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(t.files(), ["job 0.ps", "job 1.ps", "job 2.ps"]);
    }

    #[test]
    fn many_tiny_jobs_make_the_printer_busy() {
        let t = Temp::new("tiny");
        let mut f = Folder::with_limits(t.out(), Some(t.script("exec sleep 60")), Limits { closing: Duration::ZERO, ..LIMITS });
        (0..65).for_each(|_| f.print(job("x", b"%!PS")));
        assert!(f.busy());
    }

    #[test]
    fn other_languages_are_saved_as_they_are() {
        let t = Temp::new("pcl");
        let gs = t.script("cat > out.pdf");
        print(&t, gs, LIMITS, vec![Job { title: String::new(), language: Language::Pcl, data: b"\x1bE".to_vec() }]);
        assert_eq!(t.files(), ["Print job.pcl"]);
    }

    #[test]
    fn the_guest_cannot_choose_the_path() {
        for (title, name) in [
            ("../../etc/passwd", "etc passwd"),
            ("/abs", "abs"),
            (".hidden", "hidden"),
            ("..", "Print job"),
            ("a\0b\nc:d%d", "a b c d d"),
            ("Microsoft Word - Größe.doc", "Microsoft Word - Größe.doc"),
            ("report.pdf", "report"),
            ("", "Print job"),
        ] {
            assert_eq!(file_name(title), name, "{title:?}");
        }
        assert!(file_name(&"x".repeat(5000)).len() <= MAX_TITLE);
    }

    #[test]
    fn the_real_ghostscript_makes_a_pdf_and_cannot_read_files() {
        let Some(gs) = find_ghostscript() else { return eprintln!("no Ghostscript here") };
        let t = Temp::new("real");
        fs::write(t.0.join("secret"), "secret").unwrap();
        let theft = format!("%!PS\n({}) (r) file 100 string readstring pop == showpage\n", t.0.join("secret").display());
        print(&t, gs, LIMITS, vec![job("page", b"%!PS\n1 0 0 setrgbcolor 72 72 200 200 rectfill showpage\n"), job("theft", theft.as_bytes())]);
        assert_eq!(t.files(), ["page.pdf", "theft.ps"]);
        assert!(fs::read(t.out().join("page.pdf")).unwrap().starts_with(b"%PDF"));
    }
}
