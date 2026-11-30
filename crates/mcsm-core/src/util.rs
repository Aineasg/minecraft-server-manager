//! Small filesystem and formatting helpers used across the crate.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::error::{Error, Result};

/// Write `bytes` to `path` atomically: write a sibling temp file, `fsync`, then
/// rename over the target. A crash mid-write can never leave a half-written
/// `server.properties` or `state.toml`.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write as _;

    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dir).map_err(|e| Error::io(dir, e))?;

    let tmp = path.with_extension(format!(
        "{}.tmp",
        path.extension().and_then(|e| e.to_str()).unwrap_or("")
    ));

    let mut file = std::fs::File::create(&tmp).map_err(|e| Error::io(&tmp, e))?;
    file.write_all(bytes).map_err(|e| Error::io(&tmp, e))?;
    file.sync_all().map_err(|e| Error::io(&tmp, e))?;
    drop(file);

    std::fs::rename(&tmp, path).map_err(|e| Error::io(path, e))
}

/// Whether `dir` can be created (when missing) and written into.
///
/// Probes by creating and deleting a marker file rather than trusting the
/// directory's permission bits: on Unix those miss a read-only mount, a path
/// owned by someone else, an unmounted drive, or a `dir` that is actually a
/// regular file. Used to decide whether a configured backup folder is still
/// usable before every backup, so a path saved on another machine (or one
/// whose drive is absent) falls back instead of failing silently.
#[must_use]
pub fn dir_is_writable(dir: &Path) -> bool {
    if std::fs::create_dir_all(dir).is_err() {
        return false;
    }
    let probe = dir.join(".mcsm-write-test");
    match std::fs::File::create(&probe) {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// The next `\n`-terminated line from a child's pipe, decoded lossily, or
/// `None` at end of stream. A trailing `\r\n` / `\n` is dropped.
///
/// `tokio`'s `Lines::next_line` fails on a line that is not valid UTF-8, and
/// treating that as end-of-stream stops draining the pipe: the child then
/// blocks on its next write once the pipe buffer fills. A mod logging one
/// Latin-1 byte would freeze the whole server. Lossy decoding never fails.
///
/// Cancel-safe in `select!` as long as the same `buf` is passed again: a
/// partial line stays in `buf` and is completed by the next call.
pub async fn next_line_lossy<R>(
    reader: &mut R,
    buf: &mut Vec<u8>,
) -> std::io::Result<Option<String>>
where
    R: tokio::io::AsyncBufRead + Unpin,
{
    use tokio::io::AsyncBufReadExt as _;

    let read = reader.read_until(b'\n', buf).await?;
    if read == 0 && buf.is_empty() {
        return Ok(None);
    }
    let mut line = std::mem::take(buf);
    if line.last() == Some(&b'\n') {
        line.pop();
        if line.last() == Some(&b'\r') {
            line.pop();
        }
    }
    Ok(Some(String::from_utf8_lossy(&line).into_owned()))
}

/// Read a file to a string, returning `Ok(None)` if it does not exist.
pub fn read_to_string_opt(path: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(s) => Ok(Some(s)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Error::io(path, e)),
    }
}

/// Format a `SystemTime` as `YYYY-MM-DD_HH-MM-SS` in UTC, for use in
/// filenames.
///
/// Dashes instead of colons because `:` is illegal in filenames on some
/// filesystems (FAT, NTFS shares, old SMB). This is also the shape
/// [`local_timestamp`] produces, kept pure and timezone-free so it is
/// unit-testable and can serve as its fallback. Uses Howard Hinnant's
/// `days_from_civil` inverse; no timezone database or external crate needed.
#[must_use]
pub fn format_utc_timestamp(time: SystemTime) -> String {
    let secs = time
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let (hour, minute, second) = (rem / 3600, (rem % 3600) / 60, rem % 60);

    // civil_from_days
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };

    format!("{year:04}-{month:02}-{day:02}_{hour:02}-{minute:02}-{second:02}")
}

/// Whether `s` has exactly the `YYYY-MM-DD_HH-MM-SS` shape the timestamp
/// helpers above produce: 19 characters, separators in the right spots, digits
/// everywhere else.
///
/// Used to sanity-check the output of the external `date` call in
/// [`local_timestamp`] before trusting it with a filename.
#[must_use]
pub fn looks_like_timestamp(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 19
        && b[4] == b'-'
        && b[7] == b'-'
        && b[10] == b'_'
        && b[13] == b'-'
        && b[16] == b'-'
        && b.iter()
            .enumerate()
            .all(|(i, &c)| i == 4 || i == 7 || i == 10 || i == 13 || i == 16 || c.is_ascii_digit())
}

/// The current date and time in the machine's local timezone, as
/// `YYYY-MM-DD_HH-MM-SS`.
///
/// Backup filenames embed this so the user can match an archive to when they
/// actually took it — a backup made at 22:07 must be called 22:07, not the UTC
/// 19:07, or the name might as well be a random number. The timezone offset
/// (and DST) come from coreutils' `date`, which reads the system timezone
/// database — the same shell-out-to-system-tools philosophy as using `tar`
/// instead of an archive-crate stack.
///
/// If `date` is somehow missing or says something unexpected, fall back to the
/// pure-UTC [`format_utc_timestamp`]; a correct-but-UTC name beats no name.
#[must_use]
pub fn local_timestamp() -> String {
    std::process::Command::new("date")
        .arg("+%Y-%m-%d_%H-%M-%S")
        .output()
        .ok()
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned())
        .filter(|s| looks_like_timestamp(s))
        .unwrap_or_else(|| format_utc_timestamp(SystemTime::now()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dir_is_writable_creates_missing_dirs_and_probes() {
        let root = std::env::temp_dir().join(format!("mcsm-wr-{}", std::process::id()));
        let nested = root.join("a").join("b");
        assert!(!nested.exists());
        assert!(dir_is_writable(&nested), "should create the tree and pass");
        assert!(nested.is_dir());
        // The probe file must not be left behind.
        assert!(!nested.join(".mcsm-write-test").exists());

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn dir_is_writable_is_false_when_the_path_is_a_file() {
        let root = std::env::temp_dir().join(format!("mcsm-wr-file-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let as_file = root.join("not-a-dir");
        std::fs::write(&as_file, b"x").unwrap();

        assert!(!dir_is_writable(&as_file));

        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn invalid_utf8_lines_are_decoded_not_fatal() {
        let mut reader: &[u8] = b"ok\r\ncaf\xe9 latin-1\nlast without newline";
        let mut buf = Vec::new();
        let mut lines = Vec::new();
        while let Some(line) = next_line_lossy(&mut reader, &mut buf).await.unwrap() {
            lines.push(line);
        }
        assert_eq!(lines, ["ok", "caf\u{fffd} latin-1", "last without newline"]);
    }

    #[test]
    fn utc_timestamp_formats_known_instants() {
        assert_eq!(
            format_utc_timestamp(SystemTime::UNIX_EPOCH),
            "1970-01-01_00-00-00"
        );
        // 2026-01-01 00:00:00 UTC = 56 years, 14 leap days after the epoch.
        let t = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_767_225_600);
        assert_eq!(format_utc_timestamp(t), "2026-01-01_00-00-00");
    }

    #[test]
    fn timestamp_shape_check_accepts_only_timestamps() {
        assert!(looks_like_timestamp("2026-08-26_22-07-07"));
        assert!(looks_like_timestamp("1970-01-01_00-00-00"));
        // The old compact shape and near misses must not pass.
        assert!(!looks_like_timestamp("20260826-220707"));
        assert!(!looks_like_timestamp("2026-08-26 22-07-07")); // space, not `_`
        assert!(!looks_like_timestamp("2026-08-26_22:07:07")); // colons
        assert!(!looks_like_timestamp("2026-8-26_22-07-07")); // unpadded month
        assert!(!looks_like_timestamp("")); // empty
        assert!(!looks_like_timestamp("2026-08-26_22-07-07x")); // trailing junk
    }

    #[test]
    fn local_timestamp_has_the_filename_shape() {
        // Whatever timezone the test machine is on (and whether or not `date`
        // exists), the result must be a valid filename component of the exact
        // documented shape.
        let s = local_timestamp();
        assert!(looks_like_timestamp(&s), "got: {s}");
    }
}
