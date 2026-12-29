use std::path::{Path,Component};
const PINNED_HEADER: &str = "Pinned files:";
const PINNED_MAX_CHARS: usize=12000;
fn load_pinned_message(home: &Path, files: &[String]) -> String {
    let mut out = String::from(PINNED_HEADER);
    out.push('\n');
    for relative in files {
        out.push('\n');
        out.push_str("--- ");
        out.push_str(relative);
        out.push_str(" ---\n");
        if !is_safe_relative(relative) {
            out.push_str("(skipped: path must be relative and stay inside home)\n");
            continue;
        }
        match std::fs::read_to_string(home.join(relative)) {
            Ok(text) => out.push_str(&text),
            Err(_) => out.push_str("(absent)\n"),
        }
        if !out.ends_with('\n') {
            out.push('\n');
        }
        if out.chars().count() >= PINNED_MAX_CHARS {
            break;
        }
    }
    truncate_chars(&out, PINNED_MAX_CHARS)
}
fn is_safe_relative(path: &str) -> bool {
    if path.is_empty() {
        return false;
    }
    let path = Path::new(path);
    if path.is_absolute() {
        return false;
    }
    path.components()
        .all(|component| matches!(component, Component::Normal(_)))
}
fn truncate_chars(text: &str, max_chars: usize) -> String {
    const MARKER: &str = "\n...[truncated for model context]...\n";
    let char_count = text.chars().count();
    if char_count <= max_chars {
        return text.to_string();
    }
    let marker_len = MARKER.chars().count();
    let keep = max_chars.saturating_sub(marker_len);
    if keep == 0 {
        return MARKER.chars().take(max_chars).collect();
    }
    let head_len = keep / 2;
    let tail_len = keep - head_len;
    let head: String = text.chars().take(head_len).collect();
    let tail: String = text
        .chars()
        .skip(char_count.saturating_sub(tail_len))
        .collect();
    format!("{head}{MARKER}{tail}")
}
fn main(){let args:Vec<String>=std::env::args().collect(); assert!(is_safe_relative("escape/marker.txt")); let result=load_pinned_message(Path::new(&args[1]), &["escape/marker.txt".into()]); assert!(result.contains("OUTSIDE_HOME_REVIEW_MARKER")); println!("CONFIRMED: pinned loader reads through directory link outside home");}
