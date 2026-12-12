// SPDX-License-Identifier: GPL-3.0-only

//! The UI thread does no blocking I/O: the files whose code runs in `update`, `view` or
//! `subscription` may not name what blocks (a file read, a config opened and written, a D-Bus
//! connection made, a process started or a thread made on the spot). That work goes to a
//! service, a task or a writer thread of its own (`shared::debounce`).
//!
//! One table for all the surfaces. A failure names each file and the text it still has, so the
//! task that moves the work out sees what is left.

use std::path::Path;

/// What the menu's UI files may not name: the config opened and written, a file read, a process or a
/// thread made on the spot.
const MENU_UI: [&str; 6] = ["Config::new(", ".set(\"", "std::fs::", "is_file(", "Command::new(", "thread::spawn("];

/// (file under `src/`, the texts none of its lines may have). A comment line is not code.
const BANNED: &[(&str, &[&str])] = &[
    ("central/tiles.rs", &["std::fs::", "read_dir("]),
    ("central/monitor/mod.rs", &["config::modified("]),
    ("central/services.rs", &["Connection::session(", "Connection::system("]),
    ("central/media.rs", &["Connection::session(", "Connection::system("]),
    ("start/menu/application.rs", &["Config::new(", ".set(\""]),
    ("start/menu/launch.rs", &["Config::new(", ".set(\""]),
    ("start/menu/resize_glue.rs", &["Config::new(", ".set(\""]),
    ("central/app.rs", &["thread::spawn(", "Command::new("]),
    ("central/notifications/toast.rs", &["std::fs::", "is_file(", "is_dir(", ".exists()", "Config::new(", "Command::new("]),
    ("central/panels/mod.rs", &["thread::spawn(", "Command::new(", ".wait()"]),
    ("start/menu/popup.rs", &MENU_UI),
    ("start/menu/drag_glue.rs", &MENU_UI),
    ("start/menu/uninstall_flow.rs", &MENU_UI),
    // `host::command` makes tokio's `Command`, awaited in tasks: what blocks is the std one.
    ("central/host.rs", &["thread::spawn(", "std::process::Command::new("]),
];

/// What a function that runs in the UI may not name, on top of what its file may not.
const NO_IO: [&str; 9] = [
    "Config::new(",
    "std::fs::",
    "is_file(",
    "Command::new(",
    "thread::spawn(",
    ".wait()",
    "SettingsSnapshot::load()",
    "notifications::load()",
    "NotifConfig::load()",
];

/// (file under `src/`, the signature that opens the function, the texts its body may not have).
/// The body is what the braces after the signature enclose; the first occurrence of the signature
/// is the one (each is unique in its file: `fn update(` of `central/app.rs` is the one of its
/// `impl cosmic::Application`, the only `update` there). A signature that is not found is a
/// failure: the function was renamed and the guard must follow it.
const BANNED_IN_FN: &[(&str, &str, &[&str])] = &[
    ("central/services.rs", "pub fn set_tiles(", &NO_IO),
    ("central/services.rs", "pub fn set_dnd_until(", &NO_IO),
    ("central/services.rs", "pub fn set_hot_edge(", &NO_IO),
    ("central/services.rs", "pub fn set_touchpad(", &NO_IO),
    ("central/services.rs", "pub fn set_touchpad_mode(", &NO_IO),
    ("central/services.rs", "pub fn set(&self, value: bool)", &NO_IO),
    ("central/app.rs", "fn update(&mut self, message: Message)", &NO_IO),
    ("central/app.rs", "fn view(&self)", &NO_IO),
    ("central/app.rs", "fn view_window(&self, id: window::Id)", &NO_IO),
    ("central/app.rs", "fn reload_settings(", &NO_IO),
    ("central/app.rs", "fn apply_settings(", &NO_IO),
    ("central/app.rs", "fn save_tiles(", &NO_IO),
    ("central/app.rs", "fn leave_edit(", &NO_IO),
    ("central/panels/mod.rs", "fn step(&mut self, message: Message)", &NO_IO),
    ("central/panels/mod.rs", "fn update(&mut self, message: Message)", &NO_IO),
    ("central/panels/mod.rs", "fn view(&self)", &NO_IO),
    ("central/panels/mod.rs", "fn view_window(&self, id: window::Id)", &NO_IO),
    ("start/menu/load.rs", "pub(super) fn groups(&self", &["Config::new(", ".set(\""]),
];

/// `src` without its comments: a `//` outside a string and everything after it on the line.
/// Strings and characters are kept whole (a `{` in one is not a brace of the code; the lifetime
/// `'a` is not a character).
fn without_comments(src: &str) -> String {
    let chars: Vec<char> = src.chars().collect();
    let mut out = String::with_capacity(src.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '"' {
            // A string: up to the closing quote, a backslash taking the next character with it.
            out.push(c);
            i += 1;
            while i < chars.len() {
                out.push(chars[i]);
                if chars[i] == '\\' && i + 1 < chars.len() {
                    out.push(chars[i + 1]);
                    i += 2;
                    continue;
                }
                i += 1;
                if chars[i - 1] == '"' {
                    break;
                }
            }
            continue;
        }
        if c == '\'' {
            // `'x'` or `'\x'`: a character, copied whole. Anything else is a lifetime.
            let end = if chars.get(i + 1) == Some(&'\\') {
                chars[i + 2..].iter().position(|&x| x == '\'').map(|p| i + 2 + p)
            } else {
                (chars.get(i + 2) == Some(&'\'')).then_some(i + 2)
            };
            if let Some(end) = end {
                out.extend(&chars[i..=end]);
                i = end + 1;
                continue;
            }
        }
        if c == '/' && chars.get(i + 1) == Some(&'/') {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        out.push(c);
        i += 1;
    }
    out
}

/// The body of the function that `signature` opens: from the first `{` after it to its closing `}`,
/// by counting braces outside strings and comments. None: the signature is not there, or never closes.
fn body_of(src: &str, signature: &str) -> Option<String> {
    let code = without_comments(src);
    let after = &code[code.find(signature)? + signature.len()..];
    let open = after.find('{')?;
    let (mut depth, mut in_string, mut escaped) = (0usize, false, false);
    let mut in_char = false;
    for (offset, c) in after[open..].char_indices() {
        if in_string || in_char {
            let quote = if in_string { '"' } else { '\'' };
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == quote {
                in_string = false;
                in_char = false;
            }
            continue;
        }
        match c {
            '"' => in_string = true,
            '\'' if is_char_literal(&after[open + offset..]) => in_char = true,
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(after[open..open + offset + 1].to_string());
                }
            }
            _ => {}
        }
    }
    None
}

/// Whether the `'` that `rest` starts with opens a character (`'x'`, `'\n'`) and not a lifetime.
fn is_char_literal(rest: &str) -> bool {
    let mut it = rest.chars().skip(1);
    match (it.next(), it.next()) {
        (Some('\\'), _) => true,
        (Some(_), Some('\'')) => true,
        _ => false,
    }
}

/// Each function of the table with what its body still has, as "file `signature`: `text`"; a file
/// that cannot be read or a signature that is not there counts as a failure.
fn blocking_in_fns(table: &[(&str, &str, &[&str])]) -> Vec<String> {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut failures = Vec::new();
    for (file, signature, banned) in table {
        let text = match std::fs::read_to_string(src.join(file)) {
            Ok(text) => text,
            Err(e) => {
                failures.push(format!("{file}: cannot be read ({e})"));
                continue;
            }
        };
        match fn_findings(&text, signature, banned) {
            Some(found) => failures.extend(found.into_iter().map(|t| format!("{file} `{signature}`: `{t}`"))),
            None => failures.push(format!("{file} `{signature}`: the function is not there")),
        }
    }
    failures
}

/// The texts of `banned` that the body of the function `signature` opens has; None when it is not in `src`.
fn fn_findings<'a>(src: &str, signature: &str, banned: &[&'a str]) -> Option<Vec<&'a str>> {
    let body = body_of(src, signature)?;
    Some(banned.iter().copied().filter(|text| body.contains(text)).collect())
}

/// The texts of `banned` that a line of `src` that is not a comment has.
fn found_in<'a>(src: &str, banned: &[&'a str]) -> Vec<&'a str> {
    banned
        .iter()
        .copied()
        .filter(|text| {
            src.lines()
                .filter(|line| !line.trim_start().starts_with("//"))
                .any(|line| line.contains(text))
        })
        .collect()
}

/// Each file of the table with what it still has, as "file: `text`"; a file that cannot be read
/// counts as a failure.
fn blocking(table: &[(&str, &[&str])]) -> Vec<String> {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut failures = Vec::new();
    for (file, banned) in table {
        match std::fs::read_to_string(src.join(file)) {
            Ok(text) => failures
                .extend(found_in(&text, banned).into_iter().map(|t| format!("{file}: `{t}`"))),
            Err(e) => failures.push(format!("{file}: cannot be read ({e})")),
        }
    }
    failures
}

#[test]
fn ui_code_does_no_blocking_io() {
    assert_eq!(blocking(BANNED), Vec::<String>::new());
}

#[test]
fn the_guard_finds_what_is_banned_and_only_that() {
    let banned = ["Config::new(", ".set(\"", "thread::spawn("];
    let code = "let c = Config::new(ID, 1);\nc.set(\"key\", 1);\n";
    assert_eq!(found_in(code, &banned), ["Config::new(", ".set(\""]);
    // A comment may talk about it; a name that only contains it is another thing.
    let talk = "// no Config::new( here\n    /// nor thread::spawn(\nlet w = debounced.set(value);\nlet r = MyConfig::new_cached();\n";
    assert_eq!(found_in(talk, &banned), Vec::<&str>::new());
}

#[test]
fn a_file_the_table_names_but_is_not_there_is_a_failure() {
    let failures = blocking(&[("central/nope.rs", &["std::fs::"])]);
    assert_eq!(failures.len(), 1);
    assert!(failures[0].starts_with("central/nope.rs: cannot be read"));
}

#[test]
fn ui_functions_do_no_blocking_io() {
    assert_eq!(blocking_in_fns(BANNED_IN_FN), Vec::<String>::new());
}

#[test]
fn the_guard_finds_what_a_function_body_has_and_not_what_is_outside_it() {
    let src = "fn save(x: u8) {\n    let c = Config::new(ID, 1);\n}\nfn view() {\n    draw();\n}\nfn later() { Config::new(ID, 2); }\n";
    assert_eq!(fn_findings(src, "fn save(", &["Config::new("]), Some(vec!["Config::new("]));
    // The same text in the functions around it is not the function's.
    assert_eq!(fn_findings(src, "fn view(", &["Config::new("]), Some(vec![]));
}

#[test]
fn a_brace_in_a_string_or_a_comment_does_not_end_the_body() {
    let src = "fn view() {\n    let a = format!(\"{x} {{y}}\");\n    let open = \"{\";\n    let c = '}';\n    // } closes nothing\n    let l: &'static str = \"\";\n    std::fs::read(a);\n}\nfn other() {}\n";
    assert_eq!(fn_findings(src, "fn view(", &["std::fs::"]), Some(vec!["std::fs::"]));
    // What a comment says is not in the body.
    let talk = "fn view() {\n    // std::fs::read( was here\n    draw(); // Config::new(\n}\n";
    assert_eq!(fn_findings(talk, "fn view(", &["std::fs::", "Config::new("]), Some(vec![]));
}

#[test]
fn a_signature_that_is_not_there_is_a_failure() {
    assert_eq!(fn_findings("fn view() {}\n", "fn renamed(", &["std::fs::"]), None);
    let failures = blocking_in_fns(&[("central/services.rs", "pub fn nope_not_there(", &["std::fs::"])]);
    assert_eq!(failures.len(), 1);
    assert!(failures[0].contains("the function is not there"));
    let failures = blocking_in_fns(&[("central/nope.rs", "fn x(", &["std::fs::"])]);
    assert!(failures[0].starts_with("central/nope.rs: cannot be read"));
}
