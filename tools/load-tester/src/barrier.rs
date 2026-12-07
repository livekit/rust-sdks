use std::{
    fs::{self, File},
    io,
    path::{Path, PathBuf},
};

use anyhow::Context;
use load_tester::{
    record::{now_ms, UnixMs},
    report::Verdict,
};

const HOUR_MS: UnixMs = 60 * 60 * 1000;

pub struct Barrier {
    dir: PathBuf,
    _lock: File,
}

pub enum Go {
    At(UnixMs),
    Stop,
}

impl Barrier {
    pub fn open(dir: &Path) -> anyhow::Result<Self> {
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        let lock_path = dir.join(".lock");
        let lock = File::create(&lock_path)
            .with_context(|| format!("creating {}", lock_path.display()))?;
        lock.try_lock()
            .map_err(|_| anyhow::anyhow!("{} is in use by another tester", dir.display()))?;
        let barrier = Self { dir: dir.to_path_buf(), _lock: lock };
        let now = now_ms();
        for entry in fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
            let name = entry?.file_name().to_string_lossy().into_owned();
            // a coordinator may write go-1 before it starts the tester
            let stale = match name.strip_prefix("go-").and_then(|step| step.parse::<u32>().ok()) {
                Some(1) => {
                    if let Some(Go::At(at)) = barrier.go_at(1, now)? {
                        anyhow::ensure!(
                            at >= now,
                            "{} holds go-1 for {at}, already past: left by an earlier run, or \
                             written too late for this tester",
                            dir.display()
                        );
                    }
                    false
                }
                Some(step) => step >= 2,
                None => name.starts_with("verdict-"),
            };
            anyhow::ensure!(!stale, "{} already holds {name} from an earlier run", dir.display());
        }
        Ok(barrier)
    }

    pub fn go(&self, step: u32) -> anyhow::Result<Option<Go>> {
        self.go_at(step, now_ms())
    }

    fn go_at(&self, step: u32, now: UnixMs) -> anyhow::Result<Option<Go>> {
        let path = self.dir.join(format!("go-{step}"));
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        match text.trim() {
            "" => Ok(None),
            "stop" => Ok(Some(Go::Stop)),
            text => match text.parse::<UnixMs>() {
                Ok(at) if at.abs_diff(now) <= HOUR_MS => Ok(Some(Go::At(at))),
                _ => anyhow::bail!(
                    "{} holds {text:?}, expected stop or a Unix time in ms within an hour of now",
                    path.display()
                ),
            },
        }
    }

    pub fn verdict(&self, step: u32, verdict: &Verdict) -> anyhow::Result<()> {
        let text = match verdict {
            Verdict::Pass => "pass\n",
            Verdict::Fail(_) | Verdict::Invalid(_) => "fail\n",
        };
        let tmp = self.dir.join(format!(".verdict-{step}.tmp"));
        let path = self.dir.join(format!("verdict-{step}"));
        fs::write(&tmp, text).with_context(|| format!("writing {}", tmp.display()))?;
        fs::rename(&tmp, &path).with_context(|| format!("renaming to {}", path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: UnixMs = 1_760_000_000_000;

    fn empty_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("load-tester-barrier-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    fn go_with(name: &str, content: Option<&str>) -> anyhow::Result<Option<Go>> {
        let dir = empty_dir(name);
        let barrier = Barrier::open(&dir).expect("opens");
        if let Some(content) = content {
            fs::write(dir.join("go-2"), content).expect("writes go-2");
        }
        barrier.go_at(2, NOW)
    }

    #[test]
    fn go_reads_not_yet_stop_or_a_start_time() {
        assert!(go_with("absent", None).expect("reads").is_none());
        assert!(go_with("empty", Some("")).expect("reads").is_none());
        assert!(matches!(go_with("stop", Some("stop")), Ok(Some(Go::Stop))));
        assert!(matches!(go_with("stop-newline", Some("stop\n")), Ok(Some(Go::Stop))));
        let at = NOW + 5_000;
        assert!(matches!(go_with("at", Some(&format!("{at}\n"))), Ok(Some(Go::At(t))) if t == at));
    }

    #[test]
    fn go_rejects_garbage_and_a_time_more_than_an_hour_off() {
        for (name, content) in
            [("garbage", "soon".to_string()), ("seconds", (NOW / 1000).to_string())]
        {
            let error = go_with(name, Some(&content)).err().expect("an error");
            let message = error.to_string();
            assert!(message.contains("go-2") && message.contains(&content), "{message}");
        }
    }

    #[test]
    fn verdict_leaves_only_the_renamed_file() {
        let dir = empty_dir("verdict");
        Barrier::open(&dir).expect("opens").verdict(1, &Verdict::Pass).expect("writes");
        let mut names: Vec<String> = fs::read_dir(&dir)
            .expect("lists")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, [".lock", "verdict-1"]);
        assert_eq!(fs::read_to_string(dir.join("verdict-1")).expect("reads"), "pass\n");
    }

    #[test]
    fn open_creates_a_missing_dir_and_refuses_one_with_a_verdict() {
        let dir = empty_dir("open").join("nested");
        drop(Barrier::open(&dir).expect("creates the directory"));
        fs::write(dir.join("verdict-1"), "pass\n").expect("writes");
        let error = Barrier::open(&dir).err().expect("refuses a leftover verdict");
        assert!(error.to_string().contains("verdict-1"), "{error}");
    }

    #[test]
    fn open_refuses_go_files_left_by_an_earlier_run() {
        let now = now_ms();
        let cases = [("go-2", "stop".to_string()), ("go-1", (now - 5_000).to_string())];
        for (i, (name, content)) in cases.into_iter().enumerate() {
            let dir = empty_dir(&format!("stale-{i}"));
            fs::create_dir_all(&dir).expect("creates");
            fs::write(dir.join(name), &content).expect("writes");
            let error = Barrier::open(&dir).err().expect("refuses a leftover go file");
            assert!(error.to_string().contains(name), "{name} {content}: {error}");
        }
    }

    #[test]
    fn open_accepts_a_go_1_a_coordinator_wrote_first() {
        for (i, go) in [(now_ms() + 60_000).to_string(), "stop".into()].iter().enumerate() {
            let dir = empty_dir(&format!("fresh-{i}"));
            fs::create_dir_all(&dir).expect("creates");
            fs::write(dir.join("go-1"), go).expect("writes");
            fs::write(dir.join("go-1.part"), "stop").expect("writes");
            Barrier::open(&dir).expect("opens");
        }
    }

    #[test]
    fn open_refuses_a_dir_another_tester_holds_until_it_lets_go() {
        let dir = empty_dir("held");
        let first = Barrier::open(&dir).expect("opens");
        let error = Barrier::open(&dir).err().expect("refuses a held directory");
        assert!(error.to_string().contains("in use by another tester"), "{error}");
        drop(first);
        Barrier::open(&dir).expect("opens once the first tester lets go");
    }
}
