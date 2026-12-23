use std::path::Path;
use std::process::Command;

pub fn configured_editor() -> String {
    std::env::var("VISUAL")
        .or_else(|_| std::env::var("EDITOR"))
        .unwrap_or_else(|_| "vi".into())
}

pub fn is_gui(editor: &str) -> bool {
    let first = editor.split_whitespace().next().unwrap_or(editor);
    let bin = Path::new(first)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(first);
    matches!(
        bin,
        "code" | "code-insiders" | "codium" | "cursor" | "zed" | "subl" | "sublime_text"
    )
}

pub fn argv(file: &str, line: u32) -> Vec<String> {
    argv_with(&configured_editor(), file, line)
}

pub fn argv_with(editor: &str, file: &str, line: u32) -> Vec<String> {
    let mut parts: Vec<String> = editor.split_whitespace().map(str::to_string).collect();
    if parts.is_empty() {
        parts.push("vi".into());
    }
    let bin = Path::new(&parts[0])
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(&parts[0]);
    match bin {
        "code" | "code-insiders" | "codium" | "cursor" => {
            parts.push("-g".into());
            parts.push(format!("{file}:{line}"));
        }
        "zed" | "subl" | "sublime_text" => {
            parts.push(format!("{file}:{line}"));
        }
        _ => {
            parts.push(format!("+{line}"));
            parts.push(file.to_string());
        }
    }
    parts
}

pub fn open(file: &str, line: u32) -> Result<(), String> {
    let args = argv(file, line);
    let mut cmd = Command::new(&args[0]);
    cmd.args(&args[1..])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

pub fn open_blocking(file: &str, line: u32) -> Result<(), String> {
    let args = argv(file, line);
    let mut cmd = Command::new(&args[0]);
    cmd.args(&args[1..])
        .status()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vi_uses_plus_line() {
        assert_eq!(
            argv_with("vi", "src/a.rs", 12),
            vec!["vi", "+12", "src/a.rs"]
        );
    }

    #[test]
    fn code_uses_goto() {
        assert_eq!(
            argv_with("code", "src/a.rs", 12),
            vec!["code", "-g", "src/a.rs:12"]
        );
    }

    #[test]
    fn editor_with_flags_splits_into_argv() {
        assert_eq!(
            argv_with("code --wait", "src/a.rs", 12),
            vec!["code", "--wait", "-g", "src/a.rs:12"]
        );
        assert!(is_gui("code --wait"));
        assert!(!is_gui("nvim"));
    }
}
