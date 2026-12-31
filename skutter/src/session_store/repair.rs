//! Repair after a conversation writer's unclean death (#1106): the
//! contiguity cut.

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader};
use std::path::Path;

use anyhow::{Context, Result};

use super::layout::session_files;
use super::line::decode;
use super::tail::repair_torn_tail;

/// After an unclean death: keep only the conversation-wide prefix of `c`
/// that every write completed (`1..=k` all present), cutting each session
/// file at its first line past `k`. Serial writes make anything past the
/// first missing `c` an orphan of a lost write. Returns the lines cut.
pub fn contiguity_cut(dir: &Path) -> Result<usize> {
    let files = session_files(dir)?;
    let mut per_file = Vec::new();
    let mut all = Vec::new();
    for (_, path) in &files {
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .with_context(|| format!("Failed to open session file: {}", path.display()))?;
        repair_torn_tail(&mut file, path)?;
        let offsets = line_offsets(path)?;
        all.extend(offsets.iter().map(|(_, c)| *c));
        per_file.push((path, file, offsets));
    }
    let keep = contiguous_len(all);
    let mut cut = 0;
    for (path, file, offsets) in per_file {
        let Some(at) = offsets.iter().position(|(_, c)| *c > keep) else {
            continue;
        };
        cut += offsets.len() - at;
        file.set_len(offsets[at].0)
            .with_context(|| format!("Failed to cut {}", path.display()))?;
        tracing::error!(
            "session log {}: cut {} line(s) past c={keep} left by an unclean shutdown",
            path.display(),
            offsets.len() - at
        );
    }
    Ok(cut)
}

/// The highest `k` with every `c` of `1..=k` among `cs`: the prefix every
/// write completed.
pub fn contiguous_len(mut cs: Vec<u64>) -> u64 {
    cs.sort_unstable();
    cs.dedup();
    cs.iter().zip(1..).take_while(|(c, i)| **c == *i).count() as u64
}

/// Each line's start offset and `c`. An undecodable line is an error: the
/// tail was repaired just before, so it is interior corruption.
fn line_offsets(path: &Path) -> Result<Vec<(u64, u64)>> {
    let file = File::open(path)
        .with_context(|| format!("Failed to open session file: {}", path.display()))?;
    let mut reader = BufReader::new(file);
    let mut out = Vec::new();
    let mut offset = 0u64;
    let mut raw = String::new();
    loop {
        raw.clear();
        let n = reader
            .read_line(&mut raw)
            .with_context(|| format!("Failed to read session file: {}", path.display()))?;
        if n == 0 {
            break;
        }
        if !raw.trim().is_empty() {
            let line = decode(raw.trim_end())
                .map_err(anyhow::Error::new)
                .with_context(|| {
                    format!("Interior corruption in session file {}", path.display())
                })?;
            out.push((offset, line.c));
        }
        offset += n as u64;
    }
    Ok(out)
}
