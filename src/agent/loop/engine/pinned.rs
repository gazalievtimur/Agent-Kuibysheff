use super::*;
use cap_std::fs::{Dir, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};

// Bound file I/O separately from the rendered character budget.
const PINNED_MAX_BYTES: usize = PINNED_MAX_CHARS * 4;

pub(super) async fn load_pinned_message(
    home: &Path,
    files: &[String],
    cancel: &RunCancel,
) -> io::Result<String> {
    let home = home.to_path_buf();
    let files = files.to_vec();
    let cancel = cancel.clone();
    // cap-std has synchronous APIs. Keep path resolution and bounded reads off
    // Tokio workers; the caller can stop waiting when the run is cancelled.
    tokio::task::spawn_blocking(move || {
        let home = Dir::open_ambient_dir(home, cap_std::ambient_authority())?;
        load_pinned_from_dir(&home, &files, &cancel)
    })
    .await
    .map_err(io::Error::other)?
}

fn load_pinned_from_dir(home: &Dir, files: &[String], cancel: &RunCancel) -> io::Result<String> {
    let mut out = String::from(PINNED_HEADER);
    out.push('\n');
    for relative in files {
        if cancel.is_cancelled() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "run cancelled"));
        }
        out.push('\n');
        out.push_str("--- ");
        // A malformed or excessively long configured path must not defeat the
        // context budget, even when it fails before opening a file.
        out.extend(relative.chars().take(PINNED_MAX_CHARS));
        out.push_str(" ---\n");
        if out.chars().count() >= PINNED_MAX_CHARS {
            break;
        }
        if !is_safe_relative(relative) || relative.len() > PINNED_MAX_BYTES {
            out.push_str("(skipped: path must be relative and stay inside home)\n");
        } else {
            match read_pinned_file(home, relative) {
                Ok(text) => out.push_str(&text),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    out.push_str("(absent)\n");
                }
                Err(error) => {
                    // Report the kind, not an OS message that may expose the
                    // resolved target of a denied link outside home.
                    out.push_str(&format!("(unavailable: {})\n", error.kind()));
                }
            }
        }
        if !out.ends_with('\n') {
            out.push('\n');
        }
        if out.chars().count() >= PINNED_MAX_CHARS {
            break;
        }
    }
    Ok(truncate_chars(&out, PINNED_MAX_CHARS))
}

fn read_pinned_file(home: &Dir, relative: &str) -> io::Result<String> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        // A FIFO substituted for a file must not block opening indefinitely.
        options.custom_flags(libc::O_NONBLOCK);
    }
    // Resolution is relative to an open directory capability, including every
    // symlink component. No canonicalize-then-open race can escape home.
    let mut file = home.open_with(relative, &options)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "pinned path is not a regular file",
        ));
    }
    if metadata.len() <= PINNED_MAX_BYTES as u64 {
        return read_pinned_prefix(file);
    }
    // Keep the same head/tail context as truncate_chars without reading the
    // middle of a large file. Both windows share the fixed byte budget.
    let window = (PINNED_MAX_BYTES / 2) as u64;
    let mut head = Vec::new();
    (&mut file).take(window).read_to_end(&mut head)?;
    file.seek(SeekFrom::End(-(window as i64)))?;
    let mut tail = Vec::new();
    file.take(window).read_to_end(&mut tail)?;
    // The tail can start inside a UTF-8 code point (at most three continuation
    // bytes). Other invalid UTF-8 still produces an explicit read error.
    let start = tail
        .iter()
        .take(3)
        .take_while(|byte| (**byte & 0xc0) == 0x80)
        .count();
    drop(tail.drain(..start));
    let tail = decode_pinned_bytes(tail, false)?;
    let head = decode_pinned_bytes(head, true)?;
    Ok(format!(
        "{head}\n...[pinned file byte limit reached]...\n{tail}"
    ))
}

fn read_pinned_prefix(reader: impl Read) -> io::Result<String> {
    let mut bytes = Vec::new();
    reader
        .take((PINNED_MAX_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    let truncated = bytes.len() > PINNED_MAX_BYTES;
    if truncated {
        bytes.truncate(PINNED_MAX_BYTES);
    }
    let mut text = decode_pinned_bytes(bytes, truncated)?;
    if truncated {
        text.push_str("\n...[pinned file byte limit reached]...\n");
    }
    Ok(text)
}

fn decode_pinned_bytes(mut bytes: Vec<u8>, allow_incomplete: bool) -> io::Result<String> {
    let valid_len = match std::str::from_utf8(&bytes) {
        Ok(_) => bytes.len(),
        Err(error) if allow_incomplete && error.error_len().is_none() => error.valid_up_to(),
        Err(error) => return Err(io::Error::new(io::ErrorKind::InvalidData, error)),
    };
    bytes.truncate(valid_len);
    String::from_utf8(bytes).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pinned_read_stops_at_byte_budget() {
        let mut reader = io::Cursor::new(vec![b'a'; 1_000_000]);
        let text = read_pinned_prefix(&mut reader).expect("bounded prefix");
        assert_eq!(reader.position(), 48_001);
        assert!(text.contains("pinned file byte limit reached"));
        assert!(text.len() < 49_000);
    }

    #[test]
    fn pinned_read_accepts_utf8_cut_by_byte_budget() {
        let input = format!("{}😀tail", "a".repeat(47_999));
        let text = read_pinned_prefix(input.as_bytes()).expect("UTF-8 prefix");
        assert!(text.starts_with(&"a".repeat(47_999)));
        assert!(!text.contains('\u{fffd}'));
        assert!(text.contains("pinned file byte limit reached"));
    }

    #[test]
    fn pinned_read_reports_invalid_utf8() {
        let error = read_pinned_prefix(&b"invalid\xff"[..]).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn pinned_errors_distinguish_missing_invalid_and_directory() {
        let home = tempfile::tempdir().expect("home");
        std::fs::write(home.path().join("invalid"), [0xff]).expect("invalid UTF-8");
        std::fs::create_dir(home.path().join("directory")).expect("directory");
        let text = load_pinned_message(
            home.path(),
            &["missing".into(), "invalid".into(), "directory".into()],
            &RunCancel::new(),
        )
        .await
        .expect("context");
        assert_eq!(text.matches("(absent)").count(), 1);
        assert_eq!(text.matches("(unavailable:").count(), 2);
    }

    #[tokio::test]
    async fn pinned_invalid_paths_and_large_files_respect_context_budget() {
        let home = tempfile::tempdir().expect("home");
        std::fs::write(home.path().join("large"), "界".repeat(100_000)).expect("large file");
        for files in [
            vec!["../outside".to_string(); 1_000],
            vec!["x".repeat(100_000)],
            vec!["large".into()],
        ] {
            let text = load_pinned_message(home.path(), &files, &RunCancel::new())
                .await
                .expect("context");
            assert!(text.chars().count() <= 12_000);
            assert!(text.contains("truncated for model context"));
        }
    }

    #[tokio::test]
    async fn pinned_read_observes_cancellation() {
        let home = tempfile::tempdir().expect("home");
        let cancel = RunCancel::new();
        cancel.cancel();
        let error = load_pinned_message(home.path(), &["missing".into()], &cancel)
            .await
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
    }

    #[tokio::test]
    async fn pinned_large_file_keeps_head_and_tail_with_utf8_window_boundaries() {
        let home = tempfile::tempdir().expect("home");
        std::fs::write(
            home.path().join("memory"),
            format!("HEAD_MARKER{}TAIL_MARKER", "😀".repeat(100_000)),
        )
        .expect("memory");
        let text = load_pinned_message(home.path(), &["memory".into()], &RunCancel::new())
            .await
            .expect("context");
        assert!(text.contains("HEAD_MARKER"));
        assert!(text.contains("TAIL_MARKER"));
        assert!(!text.contains('\u{fffd}'));
        assert!(text.chars().count() <= 12_000);
    }

    #[cfg(any(unix, windows))]
    #[tokio::test]
    async fn pinned_directory_link_cannot_escape_home() {
        let root = tempfile::tempdir().expect("root");
        let home = root.path().join("home");
        let outside = root.path().join("outside");
        std::fs::create_dir(&home).expect("home");
        std::fs::create_dir(&outside).expect("outside");
        std::fs::write(outside.join("secret"), "OUTSIDE_HOME_SECRET").expect("secret");
        let link = home.join("escape");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, &link).expect("directory symlink");
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // Junctions work without the administrator privilege needed by
            // Windows symlinks. Keep the helper window hidden (CREATE_NO_WINDOW).
            let output = std::process::Command::new("powershell.exe")
                .args([
                    "-NoProfile", "-NonInteractive", "-Command",
                    "New-Item -ItemType Junction -Path $env:PINNED_TEST_LINK -Target $env:PINNED_TEST_TARGET -ErrorAction Stop | Out-Null",
                ])
                .env("PINNED_TEST_LINK", &link)
                .env("PINNED_TEST_TARGET", &outside)
                .creation_flags(0x0800_0000)
                .output()
                .expect("create junction");
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let text = load_pinned_message(&home, &["escape/secret".into()], &RunCancel::new())
            .await
            .expect("context");
        assert!(!text.contains("OUTSIDE_HOME_SECRET"), "{text}");
        assert!(text.contains("(unavailable:"), "{text}");
        assert!(!text.contains(&outside.display().to_string()));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pinned_file_link_cannot_escape_home() {
        let root = tempfile::tempdir().expect("root");
        let home = root.path().join("home");
        std::fs::create_dir(&home).expect("home");
        std::fs::write(root.path().join("secret"), "OUTSIDE_HOME_SECRET").expect("secret");
        std::os::unix::fs::symlink("../secret", home.join("escape")).expect("file symlink");
        let text = load_pinned_message(&home, &["escape".into()], &RunCancel::new())
            .await
            .expect("context");
        assert!(!text.contains("OUTSIDE_HOME_SECRET"));
        assert!(text.contains("(unavailable:"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pinned_relative_link_inside_home_remains_readable() {
        let home = tempfile::tempdir().expect("home");
        std::fs::write(home.path().join("memory"), "remember this").expect("memory");
        std::os::unix::fs::symlink("memory", home.path().join("link")).expect("internal link");
        let text = load_pinned_message(home.path(), &["link".into()], &RunCancel::new())
            .await
            .expect("context");
        assert!(text.contains("remember this"));
    }

    #[cfg(unix)]
    #[test]
    fn pinned_open_directory_stays_anchored_when_home_is_replaced() {
        let root = tempfile::tempdir().expect("root");
        let home = root.path().join("home");
        let outside = root.path().join("outside");
        std::fs::create_dir(&home).expect("home");
        std::fs::create_dir(&outside).expect("outside");
        std::fs::write(home.join("memory"), "INSIDE_HOME").expect("memory");
        std::fs::write(outside.join("memory"), "OUTSIDE_HOME_SECRET").expect("secret");
        let dir = Dir::open_ambient_dir(&home, cap_std::ambient_authority()).expect("open home");
        std::fs::rename(&home, root.path().join("original-home")).expect("rename home");
        std::os::unix::fs::symlink(&outside, &home).expect("replace home with link");
        let text = load_pinned_from_dir(&dir, &["memory".into()], &RunCancel::new())
            .expect("anchored context");
        assert!(text.contains("INSIDE_HOME"));
        assert!(!text.contains("OUTSIDE_HOME_SECRET"));
    }
}
