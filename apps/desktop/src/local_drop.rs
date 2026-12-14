//! Drag-and-drop file/folder path insertion for local terminals (macOS Terminal.app style).
use cshell_ipc::MAX_TERMINAL_INPUT_BYTES;
use std::{
    borrow::Cow,
    path::{Path, PathBuf},
};

pub(crate) const MAX_DROPPED_LOCAL_PATHS: usize = 128;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum LocalShellDialect {
    Posix,
    PowerShell,
    Cmd,
    Wsl,
    GitBash,
}

impl LocalShellDialect {
    #[must_use]
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Posix => "POSIX Shell",
            Self::PowerShell => "PowerShell",
            Self::Cmd => "CMD",
            Self::Wsl => "WSL · 自动转换路径",
            Self::GitBash => "Git Bash · 自动转换路径",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct FormattedDropPaths {
    pub(crate) text: String,
    pub(crate) count: usize,
    pub(crate) requires_review: bool,
    pub(crate) cmd_expansion: bool,
}

#[must_use]
pub(crate) fn detect_shell_dialect(program: Option<&str>, is_windows: bool) -> LocalShellDialect {
    let base = program
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .and_then(|path| path.rsplit(['/', '\\']).next())
        .map(str::to_ascii_lowercase);
    match base.as_deref() {
        Some("pwsh" | "pwsh.exe" | "powershell" | "powershell.exe") => {
            LocalShellDialect::PowerShell
        }
        Some("cmd" | "cmd.exe") => LocalShellDialect::Cmd,
        Some("wsl" | "wsl.exe") => LocalShellDialect::Wsl,
        Some(
            "bash" | "bash.exe" | "sh" | "sh.exe" | "git-bash" | "git-bash.exe" | "mintty"
            | "mintty.exe",
        ) if is_windows => LocalShellDialect::GitBash,
        Some(other) if is_windows => {
            if other.contains("powershell") || other.contains("pwsh") {
                LocalShellDialect::PowerShell
            } else if other.contains("wsl") {
                LocalShellDialect::Wsl
            } else if other.contains("bash")
                || other.contains("zsh")
                || other.contains("fish")
                || other.contains("msys")
                || other.contains("cygwin")
            {
                LocalShellDialect::GitBash
            } else {
                LocalShellDialect::Cmd
            }
        }
        Some(_) => LocalShellDialect::Posix,
        None if is_windows => LocalShellDialect::PowerShell,
        None => LocalShellDialect::Posix,
    }
}

fn is_invisible_unicode(c: char) -> bool {
    matches!(
        c,
        '\u{061c}'
            | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}'
            | '\u{feff}'
    )
}

fn has_suspicious_char(text: &str) -> bool {
    text.chars()
        .any(|c| c.is_control() || is_invisible_unicode(c))
}

fn strip_ascii_prefix_ignore_case<'a>(value: &'a str, prefix: &[u8]) -> Option<&'a str> {
    let head = value.as_bytes().get(..prefix.len())?;
    if head.eq_ignore_ascii_case(prefix) {
        value.get(prefix.len()..)
    } else {
        None
    }
}

fn strip_windows_verbatim_prefix(raw: &str) -> Cow<'_, str> {
    if let Some(rest) = strip_ascii_prefix_ignore_case(raw, br"\\?\UNC\") {
        return Cow::Owned(format!(r"\\{rest}"));
    }
    if let Some(rest) = raw.strip_prefix(r"\\?\")
        && rest.as_bytes().get(1) == Some(&b':')
    {
        return Cow::Borrowed(rest);
    }
    Cow::Borrowed(raw)
}

fn windows_drive_parts(path: &str) -> Option<(char, &str)> {
    let bytes = path.as_bytes();
    if bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes.len() == 2 || bytes[2] == b'\\' || bytes[2] == b'/')
    {
        Some(((bytes[0] as char).to_ascii_lowercase(), &path[2..]))
    } else {
        None
    }
}

#[must_use]
pub(crate) fn extract_wsl_distro_from_args(args: &[String]) -> Option<String> {
    cshell_domain::extract_wsl_distro_from_args(args)
}

fn parse_wsl_unc_path(path: &str) -> Option<(&str, String)> {
    let after_prefix = strip_ascii_prefix_ignore_case(path, br"\\wsl$\")
        .or_else(|| strip_ascii_prefix_ignore_case(path, br"\\wsl.localhost\"))?;
    let (distro, rest) = match after_prefix.find(['\\', '/']) {
        Some(idx) => (&after_prefix[..idx], &after_prefix[idx + 1..]),
        None => (after_prefix, ""),
    };
    if distro.is_empty() {
        return None;
    }
    let normalized = rest.replace('\\', "/");
    let trimmed = normalized.trim_start_matches('/');
    let posix = if trimmed.is_empty() {
        "/".to_owned()
    } else {
        format!("/{trimmed}")
    };
    Some((distro, posix))
}

fn convert_windows_to_wsl(raw: &str, target_distro: Option<&str>) -> Result<String, String> {
    let stripped = strip_windows_verbatim_prefix(raw);
    if let Some((source_distro, posix_path)) = parse_wsl_unc_path(&stripped) {
        if target_distro.is_some_and(|target| target.eq_ignore_ascii_case(source_distro)) {
            return Ok(posix_path);
        }
        return Err(match target_distro {
            Some(target) => format!(
                "拖入路径属于 WSL 发行版「{source_distro}」，与当前终端「{target}」不一致，未转换路径"
            ),
            None => {
                format!("无法确认当前 WSL 终端与路径所属发行版「{source_distro}」一致，未转换路径")
            }
        });
    }
    if stripped.starts_with(r"\\") || stripped.starts_with("//") {
        return Err("无法确定网络共享在 WSL 中的挂载点，请使用挂载后的 Linux 路径".to_owned());
    }
    if let Some((drive, rest)) = windows_drive_parts(&stripped) {
        let converted = rest.replace('\\', "/");
        if converted.is_empty() || converted == "/" {
            return Ok(format!("/mnt/{drive}/"));
        }
        return Ok(if converted.starts_with('/') {
            format!("/mnt/{drive}{converted}")
        } else {
            format!("/mnt/{drive}/{converted}")
        });
    }
    Ok(stripped.into_owned())
}

fn convert_windows_to_git_bash(raw: &str) -> String {
    let stripped = strip_windows_verbatim_prefix(raw);
    if let Some((drive, rest)) = windows_drive_parts(&stripped) {
        let converted = rest.replace('\\', "/");
        if converted.is_empty() || converted == "/" {
            return format!("/{drive}/");
        }
        return if converted.starts_with('/') {
            format!("/{drive}{converted}")
        } else {
            format!("/{drive}/{converted}")
        };
    }
    stripped.replace('\\', "/")
}

fn is_posix_unquoted_safe(c: char) -> bool {
    c.is_ascii_alphanumeric()
        || matches!(c, '/' | '.' | '_' | '-' | '+' | '@' | ':' | ',')
        || (!c.is_ascii() && !c.is_whitespace() && !c.is_control() && !is_invisible_unicode(c))
}

fn escape_posix(path: &str) -> String {
    if path.is_empty() {
        return "''".to_owned();
    }
    // Backslash followed by LF is a POSIX line continuation rather than a literal
    // newline, so paths with embedded line breaks must be single-quoted.
    if path.contains(['\n', '\r']) {
        let mut out = String::with_capacity(path.len() + 2);
        out.push('\'');
        for ch in path.chars() {
            if ch == '\'' {
                out.push_str("'\\''");
            } else {
                out.push(ch);
            }
        }
        out.push('\'');
        return out;
    }
    let mut out = String::with_capacity(path.len());
    for ch in path.chars() {
        if !is_posix_unquoted_safe(ch) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

fn is_powershell_single_quote(c: char) -> bool {
    matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201a}' | '\u{201b}')
}

fn is_powershell_special_unicode(c: char) -> bool {
    // PowerShell lexes Unicode smart quotes (U+2018..=U+201E) and Unicode dashes
    // (U+2013..=U+2015) as syntax tokens even when unquoted.
    matches!(c, '\u{2013}'..='\u{2015}' | '\u{2018}'..='\u{201e}')
}

fn is_powershell_unquoted_safe(c: char) -> bool {
    c.is_ascii_alphanumeric()
        || matches!(c, '\\' | '/' | ':' | '.' | '_' | '-')
        || (!c.is_ascii()
            && !c.is_whitespace()
            && !c.is_control()
            && !is_invisible_unicode(c)
            && !is_powershell_special_unicode(c))
}

fn escape_powershell(path: &str) -> String {
    if !path.is_empty() && path.chars().all(is_powershell_unquoted_safe) {
        return path.to_owned();
    }
    let mut out = String::with_capacity(path.len() + 2);
    out.push('\'');
    for ch in path.chars() {
        out.push(ch);
        if is_powershell_single_quote(ch) {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

fn is_cmd_unquoted_safe(c: char) -> bool {
    c.is_ascii_alphanumeric()
        || matches!(c, '\\' | '/' | ':' | '.' | '_' | '-' | '+' | '@')
        || (!c.is_ascii() && !c.is_whitespace() && !c.is_control() && !is_invisible_unicode(c))
}

fn escape_cmd(path: &str) -> String {
    if !path.is_empty() && path.chars().all(is_cmd_unquoted_safe) {
        return path.to_owned();
    }
    format!("\"{}\"", path.replace('"', "\"\""))
}

fn format_single_path(
    raw: &str,
    dialect: LocalShellDialect,
    wsl_distro: Option<&str>,
) -> Result<String, String> {
    match dialect {
        LocalShellDialect::Posix => Ok(escape_posix(raw)),
        LocalShellDialect::PowerShell => {
            let stripped = strip_windows_verbatim_prefix(raw);
            Ok(escape_powershell(&stripped))
        }
        LocalShellDialect::Cmd => {
            let stripped = strip_windows_verbatim_prefix(raw);
            Ok(escape_cmd(&stripped))
        }
        LocalShellDialect::Wsl => {
            let converted = convert_windows_to_wsl(raw, wsl_distro)?;
            Ok(escape_posix(&converted))
        }
        LocalShellDialect::GitBash => {
            let converted = convert_windows_to_git_bash(raw);
            Ok(escape_posix(&converted))
        }
    }
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn format_dropped_paths(
    paths: &[PathBuf],
    dialect: LocalShellDialect,
) -> Result<FormattedDropPaths, String> {
    format_dropped_paths_for_target(paths, dialect, None)
}

pub(crate) fn format_dropped_paths_for_target(
    paths: &[PathBuf],
    dialect: LocalShellDialect,
    wsl_distro: Option<&str>,
) -> Result<FormattedDropPaths, String> {
    if paths.is_empty() {
        return Err("没有可插入的文件或文件夹路径".to_owned());
    }
    if paths.len() > MAX_DROPPED_LOCAL_PATHS {
        return Err(format!(
            "一次最多拖入 {MAX_DROPPED_LOCAL_PATHS} 个文件或文件夹"
        ));
    }
    let mut requires_review = false;
    let mut cmd_expansion = false;
    let mut formatted = Vec::with_capacity(paths.len());
    for path in paths {
        let raw = path
            .to_str()
            .ok_or_else(|| "文件路径不是有效 Unicode".to_owned())?;
        cmd_expansion |= dialect == LocalShellDialect::Cmd && raw.contains(['%', '!']);
        requires_review |= has_suspicious_char(raw);
        formatted.push(format_single_path(raw, dialect, wsl_distro)?);
    }
    // Match macOS Terminal.app: separate multiple paths with a single space and
    // append one trailing space so the user can type further arguments or drop again.
    let mut text = formatted.join(" ");
    text.push(' ');
    if text.len() > MAX_TERMINAL_INPUT_BYTES {
        return Err(format!(
            "拖入路径总长度超过 {} MiB 上限，未发送",
            MAX_TERMINAL_INPUT_BYTES / (1024 * 1024)
        ));
    }
    if crate::sync_input::compose::has_truncated_preview_line(&text) {
        requires_review = true;
    }
    Ok(FormattedDropPaths {
        text,
        count: paths.len(),
        requires_review: requires_review || cmd_expansion,
        cmd_expansion,
    })
}

fn hovered_item_name(path: &Path) -> Option<String> {
    path.file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .or_else(|| path.to_str().filter(|s| !s.is_empty()).map(str::to_owned))
}

fn summarize_hovered_files(hovered: &[egui::HoveredFile]) -> Option<String> {
    let names: Vec<String> = hovered
        .iter()
        .filter_map(|file| file.path.as_deref().and_then(hovered_item_name))
        .collect();
    if names.is_empty() {
        return None;
    }
    if names.len() == 1 {
        Some(names[0].clone())
    } else if names.len() == 2 {
        Some(format!("{}、{}", names[0], names[1]))
    } else {
        Some(format!("{}、{} 等 {} 项", names[0], names[1], names.len()))
    }
}

pub(crate) fn summarize_paths(paths: &[PathBuf]) -> Option<String> {
    let names: Vec<String> = paths
        .iter()
        .filter_map(|path| hovered_item_name(path))
        .collect();
    if names.is_empty() {
        return None;
    }
    if names.len() == 1 {
        Some(names[0].clone())
    } else if names.len() == 2 {
        Some(format!("{}、{}", names[0], names[1]))
    } else {
        Some(format!("{}、{} 等 {} 项", names[0], names[1], names.len()))
    }
}

pub(crate) fn draw_ambiguous_drop_hover_notice(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    hovered_files: &[egui::HoveredFile],
) {
    if !rect.is_positive() {
        return;
    }
    let color = cshell_ui::theme::WARNING;
    ui.painter().rect_filled(
        rect.shrink(3.0),
        6.0,
        egui::Color32::from_rgba_unmultiplied(20, 35, 46, 210),
    );
    ui.painter().rect_stroke(
        rect.shrink(3.0),
        6.0,
        egui::Stroke::new(2.0, color),
        egui::StrokeKind::Inside,
    );
    let header = format!(
        "当前系统未提供拖放落点坐标（{} 项）\n松手后请选择目标终端面板或取消，不会自动上传",
        hovered_files.len()
    );
    let message = match summarize_hovered_files(hovered_files) {
        Some(summary) => format!("{header}\n{summary}"),
        None => header,
    };
    let painter = ui.painter().with_clip_rect(rect);
    let galley = painter.layout(
        message,
        egui::FontId::proportional(16.0),
        color,
        (rect.width() - 24.0).max(1.0),
    );
    painter.galley(rect.center() - galley.size() / 2.0, galley, color);
}

pub(crate) fn draw_local_drop_overlay(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    dialect: LocalShellDialect,
    hovered_files: &[egui::HoveredFile],
    ready: bool,
    blocked: bool,
    switch_blocked: bool,
) {
    let allowed = ready && !blocked && !switch_blocked;
    let color = if allowed {
        cshell_ui::theme::ACCENT
    } else {
        cshell_ui::theme::WARNING
    };
    ui.painter().rect_filled(
        rect.shrink(3.0),
        6.0,
        egui::Color32::from_rgba_unmultiplied(20, 35, 46, 225),
    );
    ui.painter().rect_stroke(
        rect.shrink(3.0),
        6.0,
        egui::Stroke::new(2.0, color),
        egui::StrokeKind::Inside,
    );
    let message = if blocked {
        "请先关闭当前打开的对话框或面板，再拖入路径".to_owned()
    } else if switch_blocked {
        "工作区布局已暂停或正忙，暂时无法切换到此分屏拖入路径".to_owned()
    } else if !ready {
        "当前本地终端未运行，请先重新打开终端后再拖入路径".to_owned()
    } else {
        let count = hovered_files.len();
        let header = if count > 1 {
            format!("松手插入 {count} 个路径到当前终端（{}）", dialect.label())
        } else {
            format!("松手插入路径到当前终端（{}）", dialect.label())
        };
        if let Some(summary) = summarize_hovered_files(hovered_files) {
            format!("{header}\n{summary}\n仅回显路径，不会自动执行命令")
        } else {
            format!("{header}\n仅回显路径，不会自动执行命令")
        }
    };
    let painter = ui.painter().with_clip_rect(rect);
    let galley = painter.layout(
        message,
        egui::FontId::proportional(17.0),
        color,
        (rect.width() - 24.0).max(1.0),
    );
    painter.galley(rect.center() - galley.size() / 2.0, galley, color);
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn shell_dialect_detection_covers_windows_and_unix_shells() {
        assert_eq!(
            detect_shell_dialect(Some(r"C:\Program Files\PowerShell\7\pwsh.exe"), true),
            LocalShellDialect::PowerShell
        );
        assert_eq!(
            detect_shell_dialect(
                Some(r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe"),
                true
            ),
            LocalShellDialect::PowerShell
        );
        assert_eq!(
            detect_shell_dialect(Some(r"C:\Windows\System32\cmd.exe"), true),
            LocalShellDialect::Cmd
        );
        assert_eq!(
            detect_shell_dialect(Some(r"C:\Windows\System32\wsl.exe"), true),
            LocalShellDialect::Wsl
        );
        assert_eq!(
            detect_shell_dialect(Some(r"C:\Program Files\Git\bin\bash.exe"), true),
            LocalShellDialect::GitBash
        );
        assert_eq!(
            detect_shell_dialect(None, true),
            LocalShellDialect::PowerShell
        );
        assert_eq!(
            detect_shell_dialect(Some("/bin/zsh"), false),
            LocalShellDialect::Posix
        );
        assert_eq!(
            detect_shell_dialect(Some("/opt/homebrew/bin/fish"), false),
            LocalShellDialect::Posix
        );
        assert_eq!(detect_shell_dialect(None, false), LocalShellDialect::Posix);
    }

    #[test]
    fn posix_formatting_matches_macos_terminal_backslash_escaping_and_trailing_space() {
        let paths = vec![
            PathBuf::from("/Users/alice/Documents/报告.pdf"),
            PathBuf::from("/Users/alice/My Docs/a'b & $c (1).txt"),
        ];
        let out = format_dropped_paths(&paths, LocalShellDialect::Posix).unwrap();
        assert_eq!(out.count, 2);
        assert!(!out.requires_review);
        assert_eq!(
            out.text,
            r"/Users/alice/Documents/报告.pdf /Users/alice/My\ Docs/a\'b\ \&\ \$c\ \(1\).txt "
        );
    }

    #[test]
    fn powershell_and_cmd_formatting_strip_verbatim_prefix_and_quote_safely() {
        let simple = vec![PathBuf::from(r"\\?\C:\Users\Alice\proj\main.rs")];
        let ps_simple = format_dropped_paths(&simple, LocalShellDialect::PowerShell).unwrap();
        assert_eq!(ps_simple.text, r"C:\Users\Alice\proj\main.rs ");
        assert!(!ps_simple.requires_review);

        let tricky = vec![PathBuf::from(r"C:\Users\Alice\My Docs\a'b $x [1].txt")];
        let ps_tricky = format_dropped_paths(&tricky, LocalShellDialect::PowerShell).unwrap();
        assert_eq!(ps_tricky.text, r"'C:\Users\Alice\My Docs\a''b $x [1].txt' ");
        assert!(!ps_tricky.requires_review);

        let unc = vec![PathBuf::from(r"\\?\UNC\fileserver\share\dir name")];
        let cmd_unc = format_dropped_paths(&unc, LocalShellDialect::Cmd).unwrap();
        assert_eq!(cmd_unc.text, "\"\\\\fileserver\\share\\dir name\" ");
        assert!(!cmd_unc.requires_review);

        // CMD expands %VAR% even inside double quotes -> must flag review.
        let cmd_percent = vec![PathBuf::from(r"C:\tmp\%TEMP%\file.txt")];
        let cmd_flagged = format_dropped_paths(&cmd_percent, LocalShellDialect::Cmd).unwrap();
        assert!(cmd_flagged.requires_review);
        assert!(cmd_flagged.cmd_expansion);
        assert_eq!(cmd_flagged.text, "\"C:\\tmp\\%TEMP%\\file.txt\" ");
    }

    #[test]
    fn cmd_delayed_expansion_requires_review_even_inside_quotes() {
        for raw in [r"C:\tmp\!NAME!\file.txt", r"C:\my files\wow!.txt"] {
            let paths = [PathBuf::from(raw)];
            let formatted = format_dropped_paths(&paths, LocalShellDialect::Cmd).unwrap();
            assert!(formatted.requires_review);
            assert!(formatted.cmd_expansion);
            assert_eq!(formatted.text, format!("\"{raw}\" "));
            assert!(
                !format_dropped_paths(&paths, LocalShellDialect::PowerShell)
                    .unwrap()
                    .requires_review
            );
        }
    }

    #[test]
    fn wsl_rejects_the_entire_drop_for_unmapped_network_shares() {
        for raw in [
            r"\\server\share\file",
            r"\\?\UNC\server\share\file",
            "//server/share/file",
        ] {
            let paths = [PathBuf::from(r"C:\valid.txt"), PathBuf::from(raw)];
            let error =
                format_dropped_paths_for_target(&paths, LocalShellDialect::Wsl, Some("Ubuntu"))
                    .unwrap_err();
            assert!(error.contains("挂载"));
        }
    }

    #[test]
    fn wsl_and_git_bash_convert_windows_paths_and_escape_posix() {
        let paths = vec![PathBuf::from(r"C:\Users\Alice\My Docs\file.txt")];
        let wsl = format_dropped_paths(&paths, LocalShellDialect::Wsl).unwrap();
        assert!(!wsl.requires_review);
        assert_eq!(wsl.text, r"/mnt/c/Users/Alice/My\ Docs/file.txt ");

        let same_distro_paths = vec![
            PathBuf::from(r"\\wsl$\Ubuntu\home\alice\my project"),
            PathBuf::from(r"\\wsl.localhost\ubuntu\var\log"),
        ];
        let wsl_same = format_dropped_paths_for_target(
            &same_distro_paths,
            LocalShellDialect::Wsl,
            Some("Ubuntu"),
        )
        .unwrap();
        assert!(!wsl_same.requires_review);
        assert_eq!(wsl_same.text, r"/home/alice/my\ project /var/log ");

        // Cross-distro or unknown-distro WSL UNC paths must be rejected instead of silently
        // pointing at another distribution's root filesystem.
        let debian_file = vec![PathBuf::from(
            r"\\wsl.localhost\Debian\home\alice\notes.txt",
        )];
        let mismatch =
            format_dropped_paths_for_target(&debian_file, LocalShellDialect::Wsl, Some("Ubuntu"))
                .unwrap_err();
        assert!(mismatch.contains("Debian"));
        assert!(mismatch.contains("Ubuntu"));
        let unknown = format_dropped_paths_for_target(&debian_file, LocalShellDialect::Wsl, None)
            .unwrap_err();
        assert!(unknown.contains("Debian"));

        assert_eq!(
            extract_wsl_distro_from_args(&["-d".into(), "Ubuntu".into()]).as_deref(),
            Some("Ubuntu")
        );
        assert_eq!(
            extract_wsl_distro_from_args(&["--distribution".into(), "Debian".into()]).as_deref(),
            Some("Debian")
        );
        assert_eq!(
            extract_wsl_distro_from_args(&["--distribution=Ubuntu-22.04".into()]).as_deref(),
            Some("Ubuntu-22.04")
        );
        assert_eq!(
            extract_wsl_distro_from_args(&["--cd".into(), "~".into()]),
            None
        );
        // Arguments after `--`, `-e`, `--exec`, or a positional Linux command must NOT be
        // mistaken for a WSL `-d` distribution selector.
        assert_eq!(
            extract_wsl_distro_from_args(&[
                "--exec".into(),
                "sh".into(),
                "./start-shell.sh".into(),
                "-d".into(),
                "Debian".into(),
            ]),
            None
        );
        assert_eq!(
            extract_wsl_distro_from_args(&[
                "-e".into(),
                "mytool".into(),
                "--distribution=Debian".into(),
            ]),
            None
        );
        assert_eq!(
            extract_wsl_distro_from_args(&[
                "--".into(),
                "mytool".into(),
                "-d".into(),
                "Ubuntu".into(),
            ]),
            None
        );
        assert_eq!(
            extract_wsl_distro_from_args(&[
                "sh".into(),
                "-c".into(),
                "echo".into(),
                "-d".into(),
                "Debian".into(),
            ]),
            None
        );
        assert_eq!(
            extract_wsl_distro_from_args(&[
                "--cd".into(),
                "~".into(),
                "-d".into(),
                "Ubuntu".into(),
                "--exec".into(),
                "sh".into(),
                "-d".into(),
                "Debian".into(),
            ])
            .as_deref(),
            Some("Ubuntu")
        );

        let git_paths = vec![
            PathBuf::from(r"D:\Work Space\app's"),
            PathBuf::from(r"\\server\share\a b"),
        ];
        let git = format_dropped_paths(&git_paths, LocalShellDialect::GitBash).unwrap();
        assert!(!git.requires_review);
        assert_eq!(git.text, r"/d/Work\ Space/app\'s //server/share/a\ b ");
    }

    #[test]
    fn chinese_paths_crossing_utf8_prefix_boundaries_never_panic() {
        // "C:\中文\report.txt": bytes 7 and 8 lie inside '文' (bytes 6..9).
        // "C:\一二三四五\报告.txt": byte 16 lies inside '五' (bytes 15..18).
        let paths = vec![
            PathBuf::from(r"C:\中文\report.txt"),
            PathBuf::from(r"C:\一二三四五\报告.txt"),
            PathBuf::from(r"\\?\C:\中文\文档.txt"),
        ];
        let ps = format_dropped_paths(&paths, LocalShellDialect::PowerShell).unwrap();
        assert_eq!(
            ps.text,
            r"C:\中文\report.txt C:\一二三四五\报告.txt C:\中文\文档.txt "
        );
        let cmd = format_dropped_paths(&paths, LocalShellDialect::Cmd).unwrap();
        assert_eq!(
            cmd.text,
            r"C:\中文\report.txt C:\一二三四五\报告.txt C:\中文\文档.txt "
        );
        let wsl = format_dropped_paths(&paths, LocalShellDialect::Wsl).unwrap();
        assert_eq!(
            wsl.text,
            r"/mnt/c/中文/report.txt /mnt/c/一二三四五/报告.txt /mnt/c/中文/文档.txt "
        );
        let git = format_dropped_paths(&paths, LocalShellDialect::GitBash).unwrap();
        assert_eq!(
            git.text,
            r"/c/中文/report.txt /c/一二三四五/报告.txt /c/中文/文档.txt "
        );
    }

    #[test]
    fn powershell_escapes_unicode_smart_quotes_and_dashes_into_single_literal_argument() {
        let with_space = vec![PathBuf::from("C:\\Documents\\O\u{2019}Brien notes.txt")];
        let ps_space = format_dropped_paths(&with_space, LocalShellDialect::PowerShell).unwrap();
        assert_eq!(
            ps_space.text,
            "'C:\\Documents\\O\u{2019}\u{2019}Brien notes.txt' "
        );

        let no_space_smart_single = vec![PathBuf::from("C:\\Documents\\O\u{2019}Brien.txt")];
        let ps_no_space =
            format_dropped_paths(&no_space_smart_single, LocalShellDialect::PowerShell).unwrap();
        assert_eq!(
            ps_no_space.text,
            "'C:\\Documents\\O\u{2019}\u{2019}Brien.txt' "
        );

        let all_smart_single = vec![PathBuf::from(
            "C:\\Docs\\\u{2018}a\u{2019}\u{201a}b\u{201b}.txt",
        )];
        let ps_all_single =
            format_dropped_paths(&all_smart_single, LocalShellDialect::PowerShell).unwrap();
        assert_eq!(
            ps_all_single.text,
            "'C:\\Docs\\\u{2018}\u{2018}a\u{2019}\u{2019}\u{201a}\u{201a}b\u{201b}\u{201b}.txt' "
        );

        let smart_double = vec![PathBuf::from("C:\\Docs\\\u{201c}quoted\u{201d}.txt")];
        let ps_double = format_dropped_paths(&smart_double, LocalShellDialect::PowerShell).unwrap();
        assert_eq!(ps_double.text, "'C:\\Docs\\\u{201c}quoted\u{201d}.txt' ");

        let em_dash = vec![PathBuf::from("C:\\Docs\\a\u{2014}b.txt")];
        let ps_dash = format_dropped_paths(&em_dash, LocalShellDialect::PowerShell).unwrap();
        assert_eq!(ps_dash.text, "'C:\\Docs\\a\u{2014}b.txt' ");
    }

    #[test]
    fn suspicious_control_invisible_long_and_too_many_paths_are_guarded() {
        let newline = vec![PathBuf::from("/tmp/bad\nrm -rf /")];
        let formatted_nl = format_dropped_paths(&newline, LocalShellDialect::Posix).unwrap();
        assert!(formatted_nl.requires_review);
        assert_eq!(formatted_nl.text, "'/tmp/bad\nrm -rf /' ");

        let bidi = vec![PathBuf::from("/tmp/hello\u{202e}txt")];
        let formatted_bidi = format_dropped_paths(&bidi, LocalShellDialect::Posix).unwrap();
        assert!(formatted_bidi.requires_review);

        let long_path = vec![PathBuf::from(format!("/tmp/{}", "a".repeat(4100)))];
        let formatted_long = format_dropped_paths(&long_path, LocalShellDialect::Posix).unwrap();
        assert!(formatted_long.requires_review);

        let too_many: Vec<PathBuf> = (0..=MAX_DROPPED_LOCAL_PATHS)
            .map(|i| PathBuf::from(format!("/tmp/file-{i}.txt")))
            .collect();
        assert!(format_dropped_paths(&too_many, LocalShellDialect::Posix).is_err());
        assert!(format_dropped_paths(&[], LocalShellDialect::Posix).is_err());
    }

    #[test]
    fn overlay_renders_cleanly_for_ready_disconnected_and_blocked_states() {
        let ctx = crate::ui_layout_gate::context();
        let rect = egui::Rect::from_min_max(egui::pos2(20.0, 40.0), egui::pos2(520.0, 360.0));
        let hovered = vec![
            egui::HoveredFile {
                path: Some(PathBuf::from("/tmp/alpha.txt")),
                mime: String::new(),
            },
            egui::HoveredFile {
                path: Some(PathBuf::from("/tmp/beta_dir")),
                mime: String::new(),
            },
            egui::HoveredFile {
                path: Some(PathBuf::from("/tmp/gamma.rs")),
                mime: String::new(),
            },
        ];
        assert_eq!(
            summarize_hovered_files(&hovered).as_deref(),
            Some("alpha.txt、beta_dir 等 3 项")
        );
        for (ready, blocked, switch_blocked) in [
            (true, false, false),
            (false, false, false),
            (true, true, false),
            (true, false, true),
        ] {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(640.0, 480.0),
                    )),
                    ..Default::default()
                },
                |ui| {
                    draw_local_drop_overlay(
                        ui,
                        rect,
                        LocalShellDialect::Wsl,
                        &hovered,
                        ready,
                        blocked,
                        switch_blocked,
                    );
                },
            );
            output.textures_delta.clear();
            assert!(!output.shapes.is_empty());
        }
    }
}
