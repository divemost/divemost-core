//! Priority job queue for serve mode: P0..P3 ordering, hold/release/reprint,
//! per-job printer-env selection, and a JSONL job history.
//!
//! `hrip queue --list|--hold <id>|--release <id>|--reprint <id> [--dir <qdir>]`

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

/// Priority: P0 highest .. P3 lowest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Priority {
    P3 = 0,
    P2 = 1,
    P1 = 2,
    P0 = 3,
}

impl Priority {
    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "P0" => Ok(Priority::P0),
            "P1" => Ok(Priority::P1),
            "P2" => Ok(Priority::P2),
            "P3" => Ok(Priority::P3),
            _ => Err(Error::Input(format!("bad priority '{s}' (P0..P3)"))),
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Priority::P0 => "P0",
            Priority::P1 => "P1",
            Priority::P2 => "P2",
            Priority::P3 => "P3",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum QStatus {
    Queued,
    Held,
    Done,
    Failed,
}

/// One queued job record (persisted as JSONL, one per line).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QJob {
    pub id: String,
    pub path: PathBuf,
    pub priority: Priority,
    pub status: QStatus,
    /// Per-job printer environment name (overrides the serve default).
    pub env: Option<String>,
}

/// In-memory priority queue with JSONL persistence.
pub struct Queue {
    pub jobs: Vec<QJob>,
    path: PathBuf,
    history_path: PathBuf,
}

impl Queue {
    pub fn open(dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(dir)?;
        let path = dir.join("queue.jsonl");
        let history_path = dir.join("history.jsonl");
        let mut q = Queue {
            jobs: Vec::new(),
            path,
            history_path,
        };
        q.load()?;
        Ok(q)
    }

    fn load(&mut self) -> Result<()> {
        let text = read_capped(&self.path)?;
        for line in text.lines() {
            if line.trim().is_empty() {
                continue;
            }
            // skip-and-warn on individual bad lines instead of failing the load
            match serde_json::from_str::<QJob>(line) {
                Ok(j) => self.jobs.push(j),
                Err(e) => tracing::warn!("skipping corrupt queue line: {e}"),
            }
        }
        Ok(())
    }

    fn persist(&self) -> Result<()> {
        let mut s = String::new();
        for j in &self.jobs {
            s.push_str(&serde_json::to_string(j).map_err(|e| Error::Decode(e.to_string()))?);
            s.push('\n');
        }
        let part = self.path.with_extension("jsonl.part");
        std::fs::write(&part, s)?;
        std::fs::rename(&part, &self.path)?;
        Ok(())
    }

    fn hist(&self, job: &QJob, action: &str) -> Result<()> {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.history_path)?;
        let rec = serde_json::json!({
            "action": action,
            "id": job.id,
            "path": job.path,
            "priority": job.priority.label(),
            "status": job.status,
            "env": job.env,
        });
        writeln!(f, "{rec}")?;
        Ok(())
    }

    pub fn push(&mut self, job: QJob) -> Result<()> {
        self.jobs.push(job);
        self.persist()
    }

    /// Next runnable job: highest priority; FIFO tie-break among equal
    /// priorities (first inserted wins). Held jobs are skipped.
    pub fn next(&self) -> Option<usize> {
        self.jobs
            .iter()
            .enumerate()
            .filter(|(_, j)| j.status == QStatus::Queued)
            .min_by_key(|(i, j)| (std::cmp::Reverse(j.priority), *i))
            .map(|(i, _)| i)
    }

    pub fn hold(&mut self, id: &str) -> Result<()> {
        let i = self.find(id)?;
        if self.jobs[i].status != QStatus::Queued {
            return Err(Error::Input(format!("job {id} not queued")));
        }
        self.jobs[i].status = QStatus::Held;
        self.hist(&self.jobs[i], "hold")?;
        self.persist()
    }

    pub fn release(&mut self, id: &str) -> Result<()> {
        let i = self.find(id)?;
        if self.jobs[i].status != QStatus::Held {
            return Err(Error::Input(format!("job {id} not held")));
        }
        self.jobs[i].status = QStatus::Queued;
        self.hist(&self.jobs[i], "release")?;
        self.persist()
    }

    /// Reprint: clone a Done/Failed job as a fresh Queued entry.
    pub fn reprint(&mut self, id: &str) -> Result<String> {
        let i = self.find(id)?;
        if !matches!(self.jobs[i].status, QStatus::Done | QStatus::Failed) {
            return Err(Error::Input(format!("job {id} not finished, cannot reprint")));
        }
        let new_id = format!("{id}-reprint{}", self.jobs.iter().filter(|j| j.id.starts_with(id)).count());
        let mut j = self.jobs[i].clone();
        j.id = new_id.clone();
        j.status = QStatus::Queued;
        self.hist(&j, "reprint")?;
        self.jobs.push(j);
        self.persist()?;
        Ok(new_id)
    }

    pub fn mark_done(&mut self, id: &str, ok: bool) -> Result<()> {
        let i = self.find(id)?;
        self.jobs[i].status = if ok { QStatus::Done } else { QStatus::Failed };
        self.hist(&self.jobs[i], if ok { "done" } else { "failed" })?;
        self.persist()
    }

    fn find(&self, id: &str) -> Result<usize> {
        self.jobs
            .iter()
            .position(|j| j.id == id)
            .ok_or_else(|| Error::Input(format!("no job '{id}'")))
    }

    pub fn history(&self) -> Result<Vec<String>> {
        Ok(read_capped(&self.history_path)?
            .lines()
            .map(|l| l.to_string())
            .collect())
    }
}

/// Cap on queue/history file reads (64 MB); larger files are a typed error.
pub const MAX_QUEUE_FILE_BYTES: u64 = 64 << 20;

/// Size-capped read; missing file = empty string.
fn read_capped(path: &Path) -> Result<String> {
    use std::io::Read;
    let mut f = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(String::new()),
        Err(e) => return Err(Error::Io(e)),
    };
    let len = f.metadata()?.len();
    if len > MAX_QUEUE_FILE_BYTES {
        return Err(Error::Decode(format!(
            "{} is {len} bytes > {MAX_QUEUE_FILE_BYTES} cap",
            path.display()
        )));
    }
    let mut s = String::new();
    f.read_to_string(&mut s)?;
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn qdir() -> PathBuf {
        let d = std::env::temp_dir().join(format!("rip_queue_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    fn job(id: &str, p: Priority) -> QJob {
        QJob {
            id: id.into(),
            path: PathBuf::from(format!("{id}.png")),
            priority: p,
            status: QStatus::Queued,
            env: Some("mutoh".into()),
        }
    }

    #[test]
    fn ordering_hold_release_reprint() {
        let d = qdir();
        let mut q = Queue::open(&d).unwrap();
        q.push(job("a", Priority::P3)).unwrap();
        q.push(job("b", Priority::P0)).unwrap();
        q.push(job("c", Priority::P1)).unwrap();
        assert_eq!(q.next().unwrap(), 1, "P0 first");
        q.hold("b").unwrap();
        assert_eq!(q.next().unwrap(), 2, "P1 next while P0 held");
        q.release("b").unwrap();
        assert_eq!(q.next().unwrap(), 1);
        q.mark_done("b", true).unwrap();
        let rid = q.reprint("b").unwrap();
        assert!(rid.starts_with("b-reprint"));
        assert_eq!(q.jobs.last().unwrap().status, QStatus::Queued);
        // persistence: reopen keeps jobs
        let q2 = Queue::open(&d).unwrap();
        assert_eq!(q2.jobs.len(), 4);
        // history appended
        let h = q2.history().unwrap();
        assert!(h.iter().any(|l| l.contains("\"hold\"")));
        assert!(h.iter().any(|l| l.contains("\"reprint\"")));
        // bad transitions are typed errors
        assert!(q.hold("zzz").is_err());
        assert!(q.release("a").is_err(), "a is queued not held");
        let _ = std::fs::remove_dir_all(&d);
    }
}

#[cfg(test)]
mod r9_tests {
    use super::*;

    #[test]
    fn fifo_tiebreak_among_equal_priority() {
        let d = std::env::temp_dir().join(format!("rip_q9_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let mut q = Queue::open(&d).unwrap();
        for id in ["x", "y", "z"] {
            q.push(QJob {
                id: id.into(),
                path: PathBuf::from(format!("{id}.png")),
                priority: Priority::P2,
                status: QStatus::Queued,
                env: None,
            })
            .unwrap();
        }
        assert_eq!(q.next(), Some(0), "first inserted wins on tie");
        q.jobs[0].status = QStatus::Done;
        assert_eq!(q.next(), Some(1));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn corrupt_lines_skipped_oversize_typed_error() {
        let d = std::env::temp_dir().join(format!("rip_q9b_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        // one good line, one corrupt line
        std::fs::write(
            d.join("queue.jsonl"),
            "{\"id\":\"ok\",\"path\":\"a.png\",\"priority\":\"P1\",\"status\":\"Queued\",\"env\":null}\n{not json\n",
        )
        .unwrap();
        let q = Queue::open(&d).unwrap();
        assert_eq!(q.jobs.len(), 1, "corrupt line skipped");
        assert_eq!(q.jobs[0].id, "ok");
        // oversize file -> typed error
        let big = d.join("big.jsonl");
        // sparse-ish large file
        let f = std::fs::File::create(&big).unwrap();
        f.set_len(MAX_QUEUE_FILE_BYTES + 1).unwrap();
        let mut q2 = Queue {
            jobs: Vec::new(),
            path: big.clone(),
            history_path: d.join("h.jsonl"),
        };
        assert!(matches!(q2.load(), Err(Error::Decode(_))));
        let _ = std::fs::remove_dir_all(&d);
    }
}
