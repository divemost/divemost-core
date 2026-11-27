//! Crash-recovery journal: an append-only plain-text file recording job
//! state (`PENDING <id> <input> <output>` / `DONE <id>`). On startup the CLI
//! reports unfinished jobs so they can be resumed. Appends are flushed and
//! fsync'd; outputs are already written atomically (.part + rename).

use std::path::{Path, PathBuf};

use crate::error::{Error, Result};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobRec {
    pub id: String,
    pub input: PathBuf,
    pub output: PathBuf,
}

/// Append one line to the journal (create if missing), fsync for durability.
fn append(path: &Path, line: &str) -> Result<()> {
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    f.write_all(line.as_bytes())?;
    f.write_all(b"\n")?;
    f.sync_data()?;
    Ok(())
}

/// Percent-encode a journal token: alphanumerics and `-._~` pass through,
/// everything else (incl. space, newline, `%`) becomes `%XX`. This keeps
/// one record per line and prevents path/id injection or forged DONE lines.
pub fn encode_token(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(*b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Decode a percent-encoded journal token. Err on malformed `%` sequences.
pub fn decode_token(s: &str) -> Result<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let h = bytes.get(i + 1).copied().ok_or_else(|| Error::Decode("journal: truncated %".into()))?;
            let l = bytes.get(i + 2).copied().ok_or_else(|| Error::Decode("journal: truncated %".into()))?;
            let hex = |c: u8| -> Result<u8> {
                match c {
                    b'0'..=b'9' => Ok(c - b'0'),
                    b'a'..=b'f' => Ok(c - b'a' + 10),
                    b'A'..=b'F' => Ok(c - b'A' + 10),
                    _ => Err(Error::Decode("journal: bad % hex".into())),
                }
            };
            out.push(hex(h)? * 16 + hex(l)?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|e| Error::Decode(format!("journal: bad utf8: {e}")))
}

pub fn mark_pending(path: &Path, job: &JobRec) -> Result<()> {
    append(
        path,
        &format!(
            "PENDING {} {} {}",
            encode_token(&job.id),
            encode_token(&job.input.display().to_string()),
            encode_token(&job.output.display().to_string())
        ),
    )
}

pub fn mark_done(path: &Path, id: &str) -> Result<()> {
    append(path, &format!("DONE {}", encode_token(id)))
}

/// Cap on journal file size read into memory (64 MB); larger journals are
/// a typed error rather than a memory blow-up.
pub const MAX_JOURNAL_BYTES: u64 = 64 << 20;

/// Read the journal (size-capped) and split into (pending, done) records.
/// Undecodable lines are rejected (skipped), never trusted.
pub fn recover(path: &Path) -> Result<(Vec<JobRec>, Vec<JobRec>)> {
    use std::io::Read;
    let mut f = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((Vec::new(), Vec::new())),
        Err(e) => return Err(Error::Io(e)),
    };
    let meta = f.metadata()?;
    if meta.len() > MAX_JOURNAL_BYTES {
        return Err(Error::Decode(format!(
            "journal {} bytes > {} cap",
            meta.len(),
            MAX_JOURNAL_BYTES
        )));
    }
    let mut text = String::new();
    f.read_to_string(&mut text)?;
    let mut pending: Vec<JobRec> = Vec::new();
    let mut done: Vec<JobRec> = Vec::new();
    let mut seen_done: Vec<String> = Vec::new();
    for line in text.lines() {
        let mut it = line.splitn(4, ' ');
        match it.next() {
            Some("PENDING") => {
                let (id, inp, out) = (it.next(), it.next(), it.next());
                if let (Some(id), Some(inp), Some(out)) = (id, inp, out) {
                    // reject undecodable tokens — never trust them
                    let Ok(id) = decode_token(id) else { continue };
                    let Ok(inp) = decode_token(inp) else { continue };
                    let Ok(out) = decode_token(out) else { continue };
                    let rec = JobRec {
                        id,
                        input: PathBuf::from(inp),
                        output: PathBuf::from(out),
                    };
                    if seen_done.contains(&rec.id) {
                        done.push(rec);
                    } else {
                        pending.push(rec);
                    }
                }
            }
            Some("DONE") => {
                if let Some(id) = it.next() {
                    let Ok(id) = decode_token(id) else { continue };
                    seen_done.push(id.clone());
                    if let Some(pos) = pending.iter().position(|j| j.id == id) {
                        done.push(pending.remove(pos));
                    }
                }
            }
            _ => {} // ignore malformed lines
        }
    }
    Ok((pending, done))
}

/// Compact the journal: rewrite it with pending records only (done history
/// is dropped). Atomic via .part + rename. Pending set is preserved.
pub fn compact(path: &Path) -> Result<usize> {
    let (pending, _done) = recover(path)?;
    let mut body = String::new();
    for rec in &pending {
        body.push_str(&format!(
            "PENDING {} {} {}\n",
            encode_token(&rec.id),
            encode_token(&rec.input.display().to_string()),
            encode_token(&rec.output.display().to_string())
        ));
    }
    let part = path.with_extension("journal.part");
    std::fs::write(&part, body)?;
    std::fs::rename(&part, path)?;
    Ok(pending.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn journal_recovery_pending_and_done() {
        let dir = std::env::temp_dir().join(format!("rip_journal_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let j = dir.join("jobs.journal");
        let a = JobRec { id: "1".into(), input: "a.png".into(), output: "a.tif".into() };
        let b = JobRec { id: "2".into(), input: "b.png".into(), output: "b.tif".into() };
        mark_pending(&j, &a).unwrap();
        mark_pending(&j, &b).unwrap();
        mark_done(&j, "1").unwrap();
        let (pending, done) = recover(&j).unwrap();
        assert_eq!(pending, vec![b.clone()]);
        assert_eq!(done, vec![a.clone()]);
        // missing journal = empty
        let (p2, d2) = recover(&dir.join("nope.journal")).unwrap();
        assert!(p2.is_empty() && d2.is_empty());
        // crash simulation: pending written, process "died" before DONE
        let c = JobRec { id: "3".into(), input: "c.pdf".into(), output: "c.tif".into() };
        mark_pending(&j, &c).unwrap();
        let (pending, _) = recover(&j).unwrap();
        assert!(pending.iter().any(|r| r.id == "3"), "resumable after crash");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod r7_tests {
    use super::*;

    #[test]
    fn percent_roundtrip_and_no_forged_done() {
        let dir = std::env::temp_dir().join(format!("rip_j7_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let j = dir.join("j.log");
        let nasty = "job with spaces\nand newline\t%50.png";
        let rec = JobRec {
            id: nasty.into(),
            input: PathBuf::from(format!("in/{nasty}")),
            output: PathBuf::from("out/x.tif"),
        };
        mark_pending(&j, &rec).unwrap();
        // a forged raw "DONE" line containing a newline cannot forge a record:
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new().append(true).open(&j).unwrap();
            f.write_all(b"DONE job with spaces\nPENDING fake%20injected x y\n").unwrap();
        }
        mark_done(&j, nasty).unwrap();
        let (pending, done) = recover(&j).unwrap();
        assert_eq!(pending.len(), 1, "injected PENDING line is not a valid record");
        assert_eq!(pending[0].id, "fake injected");
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].id, nasty, "real DONE applies after percent-decoding");
        assert!(done[0].input.to_string_lossy().contains("and newline"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn undecodable_tokens_rejected() {
        assert!(decode_token("%zz").is_err());
        assert!(decode_token("%1").is_err());
        assert_eq!(decode_token("a%20b").unwrap(), "a b");
        assert_eq!(decode_token(&encode_token("x\ny%z")).unwrap(), "x\ny%z");
    }

    #[test]
    fn compaction_preserves_pending_set() {
        let dir = std::env::temp_dir().join(format!("rip_j7c_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let j = dir.join("j.log");
        let a = JobRec { id: "a".into(), input: "a.png".into(), output: "a.tif".into() };
        let b = JobRec { id: "b".into(), input: "b.png".into(), output: "b.tif".into() };
        mark_pending(&j, &a).unwrap();
        mark_pending(&j, &b).unwrap();
        mark_done(&j, "a").unwrap();
        let n = compact(&j).unwrap();
        assert_eq!(n, 1, "only b stays pending");
        let (pending, done) = recover(&j).unwrap();
        assert_eq!(pending, vec![b]);
        assert!(done.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
