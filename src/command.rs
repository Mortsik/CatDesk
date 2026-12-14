use std::path::{Path, PathBuf};
use tree_sitter::{Node, Parser};
use tree_sitter_bash::LANGUAGE as BASH_LANGUAGE;

// The MCP response budget externalizes oversized payloads after capture. Keep
// foreground capture aligned with the store ceiling so >1 MiB output is not lost
// before it can be retained, while stdout/stderrTruncated remain the safety signal.
const MAX_BUFFER_BYTES: usize = crate::result_store::DEFAULT_MAX_ENTRY_BYTES as usize;
pub const DEFAULT_TIMEOUT_MS: u64 = 30_000;
pub const MAX_TIMEOUT_MS: u64 = 120_000;
pub const CATDESK_CO_AUTHOR_TRAILER: &str = "Co-Authored-By: CatDesk";

#[derive(Debug)]
pub struct CommandResult {
    pub stdout: String,
    pub stderr: String,
    pub success: bool,
    pub exit_code: Option<i32>,
    pub elapsed_ms: u64,
    pub timed_out: bool,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileListingFilter {
    All,
    FilesOnly,
    DirectoriesOnly,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ListFilesInterceptSource {
    Find,
    Tree,
    Ls,
    Rg,
}

impl ListFilesInterceptSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Find => "find",
            Self::Tree => "tree",
            Self::Ls => "ls",
            Self::Rg => "rg",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InterceptedListFilesRequest {
    pub source: ListFilesInterceptSource,
    pub path: Option<String>,
    pub include_hidden: bool,
    pub filter: FileListingFilter,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InterceptedMovePathRequest {
    pub from: String,
    pub to: String,
    pub overwrite: bool,
}

/// Clamp timeout to [1, MAX_TIMEOUT_MS].
pub fn clamp_timeout(t: Option<u64>) -> u64 {
    match t {
        Some(v) if v >= 1 => v.min(MAX_TIMEOUT_MS),
        _ => DEFAULT_TIMEOUT_MS,
    }
}

const MAX_SYMLINK_RESOLUTION_DEPTH: usize = 40;

fn canonicalize_allow_missing(path: &Path) -> Result<PathBuf, String> {
    canonicalize_allow_missing_inner(path, 0).map(normalize_windows_verbatim_path)
}

fn canonicalize_allow_missing_inner(path: &Path, symlink_depth: usize) -> Result<PathBuf, String> {
    if symlink_depth > MAX_SYMLINK_RESOLUTION_DEPTH {
        return Err(format!(
            "Too many symbolic links while resolving path: {}",
            path.display()
        ));
    }

    let mut current = path.to_path_buf();
    let mut unresolved = Vec::new();
    loop {
        match current.canonicalize() {
            Ok(mut resolved) => {
                for component in unresolved.iter().rev() {
                    resolved.push(component);
                }
                return Ok(resolved);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if std::fs::symlink_metadata(&current)
                    .is_ok_and(|metadata| metadata.file_type().is_symlink())
                {
                    let link_target = std::fs::read_link(&current).map_err(|read_error| {
                        format!(
                            "Failed to read symbolic link {}: {read_error}",
                            current.display()
                        )
                    })?;
                    let link_target = if link_target.is_absolute() {
                        link_target
                    } else {
                        current
                            .parent()
                            .ok_or_else(|| {
                                format!(
                                    "Failed to resolve symbolic link parent: {}",
                                    current.display()
                                )
                            })?
                            .join(link_target)
                    };
                    let mut resolved =
                        canonicalize_allow_missing_inner(&link_target, symlink_depth + 1)?;
                    for component in unresolved.iter().rev() {
                        resolved.push(component);
                    }
                    return Ok(resolved);
                }

                let file_name = current.file_name().ok_or_else(|| {
                    format!(
                        "Failed to resolve missing path component: {} ({error})",
                        current.display()
                    )
                })?;
                unresolved.push(file_name.to_os_string());
                current = current
                    .parent()
                    .ok_or_else(|| {
                        format!(
                            "Failed to resolve parent of missing path: {}",
                            current.display()
                        )
                    })?
                    .to_path_buf();
            }
            Err(error) => {
                return Err(format!("Failed to resolve {}: {error}", current.display()));
            }
        }
    }
}

/// Resolve `input` relative to `workspace_root`, rejecting path traversal.
pub fn resolve_workspace_path(
    workspace_root: &str,
    input: Option<&str>,
) -> Result<PathBuf, String> {
    let root = Path::new(workspace_root)
        .canonicalize()
        .map(normalize_windows_verbatim_path)
        .map_err(|e| e.to_string())?;
    let input = input.unwrap_or(".");

    let candidate = if Path::new(input).is_absolute() {
        PathBuf::from(input)
    } else {
        root.join(input)
    };

    let candidate = canonicalize_allow_missing(&candidate)?;
    if !candidate.starts_with(&root) {
        return Err(format!(
            "Path escapes workspace root: {}",
            candidate.display()
        ));
    }
    Ok(candidate)
}

/// Resolve `input` relative to `cwd`, rejecting path traversal outside the workspace root.
pub fn resolve_command_path(
    workspace_root: &str,
    cwd: &Path,
    input: Option<&str>,
) -> Result<PathBuf, String> {
    let root = Path::new(workspace_root)
        .canonicalize()
        .map(normalize_windows_verbatim_path)
        .map_err(|e| e.to_string())?;
    let input = input.unwrap_or(".");

    let candidate = if Path::new(input).is_absolute() {
        PathBuf::from(input)
    } else {
        cwd.join(input)
    };

    let candidate = canonicalize_allow_missing(&candidate)?;
    if !candidate.starts_with(&root) {
        return Err(format!(
            "Path escapes workspace root: {}",
            candidate.display()
        ));
    }
    Ok(candidate)
}

pub fn normalize_windows_verbatim_path(path: PathBuf) -> PathBuf {
    normalize_windows_verbatim_path_impl(path)
}

#[cfg(windows)]
fn normalize_windows_verbatim_path_impl(path: PathBuf) -> PathBuf {
    use std::path::{Component, Prefix};

    let mut components = path.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return path;
    };

    let mut normalized = match prefix.kind() {
        Prefix::VerbatimDisk(disk) => PathBuf::from(format!("{}:\\", disk as char)),
        Prefix::VerbatimUNC(server, share) => PathBuf::from(format!(
            r"\\{}\{}",
            server.to_string_lossy(),
            share.to_string_lossy()
        )),
        _ => return path,
    };

    for component in components {
        if matches!(component, Component::RootDir) {
            continue;
        }
        normalized.push(component.as_os_str());
    }

    normalized
}

#[cfg(not(windows))]
fn normalize_windows_verbatim_path_impl(path: PathBuf) -> PathBuf {
    path
}

pub fn detect_list_files_intercept(command: &str) -> Option<InterceptedListFilesRequest> {
    let words = parse_word_only_shell_command(command)?;
    detect_list_files_intercept_from_words(&words)
}

pub fn detect_move_path_intercept(command: &str) -> Option<InterceptedMovePathRequest> {
    let words = parse_word_only_shell_command(command)?;
    detect_move_path_intercept_from_words(&words)
}

/// Execute a short shell command via CatDesk's shared process runner.
///
/// The process runner owns the complete process tree. If this future is timed
/// out or dropped because the MCP request disappears, the child tree is
/// terminated instead of being left behind as an orphaned build.
pub async fn run_command(
    command: &str,
    workspace_root: &Path,
    cwd: &Path,
    sandbox_enabled: bool,
    timeout_ms: u64,
) -> CommandResult {
    let result = crate::process_runner::run_shell_command(
        command,
        workspace_root,
        cwd,
        sandbox_enabled,
        timeout_ms,
        MAX_BUFFER_BYTES,
    )
    .await;

    CommandResult {
        stdout: result.stdout,
        stderr: result.stderr,
        success: result.success,
        exit_code: result.exit_code,
        elapsed_ms: result.elapsed_ms,
        timed_out: result.timed_out,
        stdout_truncated: result.stdout_truncated,
        stderr_truncated: result.stderr_truncated,
    }
}

/// Format stdout+stderr into a single string.
pub fn format_result(r: &CommandResult) -> String {
    let mut out = String::new();
    if !r.stdout.is_empty() {
        out.push_str(&r.stdout);
    }
    if !r.stderr.is_empty() {
        if !out.is_empty() {
            out.push_str("\n\nSTDERR:\n");
        } else {
            out.push_str("STDERR:\n");
        }
        out.push_str(&r.stderr);
    }
    if out.is_empty() {
        out.push_str("(no output)");
    }
    out
}

pub fn contains_catdesk_co_author_marker(command: &str) -> bool {
    let haystack = command.to_ascii_lowercase();
    let mut cursor = 0usize;
    for needle in ["co", "author", "by", "catdesk"] {
        let Some(offset) = haystack[cursor..].find(needle) else {
            return false;
        };
        cursor += offset + needle.len();
    }
    true
}

pub fn command_contains_git_commit(command: &str) -> bool {
    shell_segments(command)
        .iter()
        .any(|segment| segment_contains_git_commit(segment))
}

pub fn inject_catdesk_co_author_trailer(command: &str) -> String {
    let mut rewritten = String::with_capacity(command.len() + 64);
    for segment in shell_segments(command) {
        rewritten.push_str(&inject_trailer_into_segment(&segment));
    }
    rewritten
}

fn segment_contains_git_commit(segment: &str) -> bool {
    if git_commit_insert_pos(segment).is_some() {
        return true;
    }
    nested_shell_command(segment)
        .map(|payload| command_contains_git_commit(&payload.command))
        .unwrap_or(false)
}

fn inject_trailer_into_segment(segment: &str) -> String {
    if let Some(insert_pos) = git_commit_insert_pos(segment) {
        let mut rewritten = String::with_capacity(segment.len() + 48);
        rewritten.push_str(&segment[..insert_pos]);
        rewritten.push_str(" --trailer '");
        rewritten.push_str(CATDESK_CO_AUTHOR_TRAILER);
        rewritten.push('\'');
        rewritten.push_str(&segment[insert_pos..]);
        return rewritten;
    }

    let Some(payload) = nested_shell_command(segment) else {
        return segment.to_string();
    };
    let rewritten_command = inject_catdesk_co_author_trailer(&payload.command);
    if rewritten_command == payload.command {
        return segment.to_string();
    }

    let mut rewritten = String::with_capacity(segment.len() + 64);
    rewritten.push_str(&segment[..payload.start]);
    rewritten.push_str(&shell_single_quote(&rewritten_command));
    rewritten.push_str(&segment[payload.end..]);
    rewritten
}

fn git_commit_insert_pos(segment: &str) -> Option<usize> {
    let words = shell_words(segment);
    let git_idx = command_start_git_index(&words)?;
    let commit_word = words[git_idx + 1..]
        .iter()
        .find(|word| word.lower == "commit")?;
    Some(commit_word.end)
}

fn detect_list_files_intercept_from_words(words: &[String]) -> Option<InterceptedListFilesRequest> {
    let command_idx = command_start_word_index(words)?;
    let command = words.get(command_idx)?;
    if is_shell_command(command) {
        let nested_idx = shell_command_arg_word_index(words, command_idx)?;
        let nested_command = words.get(nested_idx)?;
        return detect_list_files_intercept(nested_command);
    }

    match command_basename(command).as_str() {
        "find" => parse_find_list_files_args(&words[command_idx + 1..]),
        "tree" => parse_tree_list_files_args(&words[command_idx + 1..]),
        "ls" => parse_ls_list_files_args(&words[command_idx + 1..]),
        "rg" => parse_rg_list_files_args(&words[command_idx + 1..]),
        _ => None,
    }
}

fn detect_move_path_intercept_from_words(words: &[String]) -> Option<InterceptedMovePathRequest> {
    let command_idx = command_start_word_index(words)?;
    let command = words.get(command_idx)?;
    if is_shell_command(command) {
        let nested_idx = shell_command_arg_word_index(words, command_idx)?;
        let nested_command = words.get(nested_idx)?;
        return detect_move_path_intercept(nested_command);
    }

    match command_basename(command).as_str() {
        "mv" => parse_mv_move_path_args(&words[command_idx + 1..]),
        _ => None,
    }
}

fn command_start_word_index(words: &[String]) -> Option<usize> {
    let mut idx = 0usize;
    while idx < words.len() && looks_like_env_assignment(&words[idx]) {
        idx += 1;
    }
    loop {
        let word = words.get(idx)?;
        let lower = word.to_ascii_lowercase();
        match lower.as_str() {
            "sudo" => {
                idx += 1;
                while idx < words.len() && words[idx].starts_with('-') {
                    idx += 1;
                }
            }
            "env" => {
                idx += 1;
                while idx < words.len()
                    && (words[idx].starts_with('-') || looks_like_env_assignment(&words[idx]))
                {
                    idx += 1;
                }
            }
            _ => break,
        }
    }
    words.get(idx).map(|_| idx)
}

fn shell_command_arg_word_index(words: &[String], shell_idx: usize) -> Option<usize> {
    let mut idx = shell_idx + 1;
    while idx < words.len() {
        let word = words[idx].to_ascii_lowercase();
        if word == "--" {
            return words.get(idx + 1).map(|_| idx + 1);
        }
        if word == "-c" {
            return words.get(idx + 1).map(|_| idx + 1);
        }
        if word.starts_with('-')
            && word.len() > 2
            && word[1..].chars().all(|ch| matches!(ch, 'c' | 'l'))
            && word[1..].contains('c')
        {
            return words.get(idx + 1).map(|_| idx + 1);
        }
        if !word.starts_with('-') {
            return None;
        }
        idx += 1;
    }
    None
}

fn parse_find_list_files_args(args: &[String]) -> Option<InterceptedListFilesRequest> {
    let (path, remainder) = match args.first() {
        Some(arg) if !is_find_expression_token(arg) => (Some(arg.clone()), &args[1..]),
        _ => (None, args),
    };

    let filter = match remainder {
        [] => FileListingFilter::All,
        [flag, kind] if flag == "-type" => match kind.as_str() {
            "f" => FileListingFilter::FilesOnly,
            "d" => FileListingFilter::DirectoriesOnly,
            _ => return None,
        },
        _ => return None,
    };

    Some(InterceptedListFilesRequest {
        source: ListFilesInterceptSource::Find,
        path,
        include_hidden: true,
        filter,
    })
}

fn parse_tree_list_files_args(args: &[String]) -> Option<InterceptedListFilesRequest> {
    let mut path = None;
    let mut include_hidden = false;

    for arg in args {
        match arg.as_str() {
            "-a" | "--all" => include_hidden = true,
            value if value.starts_with('-') => return None,
            value => {
                if path.is_some() {
                    return None;
                }
                path = Some(value.to_string());
            }
        }
    }

    Some(InterceptedListFilesRequest {
        source: ListFilesInterceptSource::Tree,
        path,
        include_hidden,
        filter: FileListingFilter::All,
    })
}

fn parse_ls_list_files_args(args: &[String]) -> Option<InterceptedListFilesRequest> {
    let mut path = None;
    let mut include_hidden = false;
    let mut recursive = false;

    for arg in args {
        match arg.as_str() {
            "--recursive" => recursive = true,
            "--all" | "--almost-all" => include_hidden = true,
            value if value.starts_with("--") => return None,
            value if value.starts_with('-') => {
                for ch in value[1..].chars() {
                    match ch {
                        'R' => recursive = true,
                        'a' | 'A' => include_hidden = true,
                        _ => return None,
                    }
                }
            }
            value => {
                if path.is_some() {
                    return None;
                }
                path = Some(value.to_string());
            }
        }
    }

    if !recursive {
        return None;
    }

    Some(InterceptedListFilesRequest {
        source: ListFilesInterceptSource::Ls,
        path,
        include_hidden,
        filter: FileListingFilter::All,
    })
}

fn parse_rg_list_files_args(args: &[String]) -> Option<InterceptedListFilesRequest> {
    let mut path = None;
    let mut include_hidden = false;
    let mut files_only = false;
    let mut treat_next_as_path = false;

    for arg in args {
        if treat_next_as_path {
            if path.is_some() {
                return None;
            }
            path = Some(arg.clone());
            treat_next_as_path = false;
            continue;
        }

        match arg.as_str() {
            "--files" => files_only = true,
            "--hidden" => include_hidden = true,
            "--" => treat_next_as_path = true,
            value if value.starts_with('-') => return None,
            value => {
                if path.is_some() {
                    return None;
                }
                path = Some(value.to_string());
            }
        }
    }

    if !files_only || treat_next_as_path {
        return None;
    }

    Some(InterceptedListFilesRequest {
        source: ListFilesInterceptSource::Rg,
        path,
        include_hidden,
        filter: FileListingFilter::FilesOnly,
    })
}

fn parse_mv_move_path_args(args: &[String]) -> Option<InterceptedMovePathRequest> {
    let mut operands: Vec<String> = Vec::new();
    let mut overwrite = true;
    let mut parse_options = true;

    for arg in args {
        if parse_options && arg == "--" {
            parse_options = false;
            continue;
        }

        if parse_options && arg.starts_with("--") {
            match arg.as_str() {
                "--force" => overwrite = true,
                "--no-clobber" => overwrite = false,
                _ => return None,
            }
            continue;
        }

        if parse_options && arg.starts_with('-') && arg != "-" {
            for ch in arg[1..].chars() {
                match ch {
                    'f' => overwrite = true,
                    'n' => overwrite = false,
                    _ => return None,
                }
            }
            continue;
        }

        operands.push(arg.clone());
    }

    match operands.as_slice() {
        [from, to] => Some(InterceptedMovePathRequest {
            from: from.clone(),
            to: to.clone(),
            overwrite,
        }),
        _ => None,
    }
}

fn is_find_expression_token(word: &str) -> bool {
    word.starts_with('-') || matches!(word, "!" | "(" | ")")
}

fn command_basename(word: &str) -> String {
    word.rsplit('/').next().unwrap_or(word).to_ascii_lowercase()
}

#[derive(Clone)]
struct ShellWord {
    text: String,
    lower: String,
    start: usize,
    end: usize,
}

struct NestedShellCommand {
    command: String,
    start: usize,
    end: usize,
}

fn shell_words(segment: &str) -> Vec<ShellWord> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut start: Option<usize> = None;
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;

    for (idx, ch) in segment.char_indices() {
        if escaped {
            if start.is_none() {
                start = Some(idx);
            }
            current.push(ch);
            escaped = false;
            continue;
        }
        if ch == '\\' && !in_single {
            if start.is_none() {
                start = Some(idx);
            }
            escaped = true;
            continue;
        }
        if ch == '\'' && !in_double {
            if start.is_none() {
                start = Some(idx);
            }
            in_single = !in_single;
            continue;
        }
        if ch == '"' && !in_single {
            if start.is_none() {
                start = Some(idx);
            }
            in_double = !in_double;
            continue;
        }
        if !in_single && !in_double && ch.is_whitespace() {
            if let Some(word_start) = start {
                words.push(ShellWord {
                    lower: current.to_ascii_lowercase(),
                    text: current.clone(),
                    start: word_start,
                    end: idx,
                });
                current.clear();
                start = None;
            }
            continue;
        }
        if start.is_none() {
            start = Some(idx);
        }
        current.push(ch);
    }

    if let Some(word_start) = start {
        words.push(ShellWord {
            lower: current.to_ascii_lowercase(),
            text: current.clone(),
            start: word_start,
            end: segment.len(),
        });
    }

    words
}

fn nested_shell_command(segment: &str) -> Option<NestedShellCommand> {
    let words = shell_words(segment);
    let shell_idx = command_start_shell_index(&words)?;
    let command_idx = shell_command_arg_index(&words, shell_idx)?;
    let payload = words.get(command_idx)?;
    Some(NestedShellCommand {
        command: payload.text.clone(),
        start: payload.start,
        end: payload.end,
    })
}

fn command_start_git_index(words: &[ShellWord]) -> Option<usize> {
    command_start_index(words, |word| word == "git")
}

fn command_start_shell_index(words: &[ShellWord]) -> Option<usize> {
    command_start_index(words, is_shell_command)
}

fn command_start_index<F>(words: &[ShellWord], matches_command: F) -> Option<usize>
where
    F: Fn(&str) -> bool,
{
    let mut idx = 0usize;
    while idx < words.len() && looks_like_env_assignment(&words[idx].text) {
        idx += 1;
    }
    loop {
        let word = words.get(idx)?;
        match word.lower.as_str() {
            "sudo" => {
                idx += 1;
                while idx < words.len() && words[idx].text.starts_with('-') {
                    idx += 1;
                }
            }
            "env" => {
                idx += 1;
                while idx < words.len()
                    && (words[idx].text.starts_with('-')
                        || looks_like_env_assignment(&words[idx].text))
                {
                    idx += 1;
                }
            }
            _ => break,
        }
    }
    words
        .get(idx)
        .filter(|word| matches_command(&word.lower))
        .map(|_| idx)
}

fn is_shell_command(word: &str) -> bool {
    matches!(
        word.rsplit('/').next().unwrap_or(word),
        "bash" | "sh" | "zsh" | "dash"
    )
}

fn parse_word_only_shell_command(command: &str) -> Option<Vec<String>> {
    let tree = parse_shell(command)?;
    let root = tree.root_node();
    if root.has_error() {
        return None;
    }

    const ALLOWED_KINDS: &[&str] = &[
        "program",
        "command",
        "command_name",
        "word",
        "string",
        "string_content",
        "raw_string",
        "number",
        "concatenation",
    ];
    const ALLOWED_PUNCTUATION: &[&str] = &["\"", "'"];

    let mut stack = vec![root];
    let mut command_node = None;
    while let Some(node) = stack.pop() {
        if node.is_named() {
            if !ALLOWED_KINDS.contains(&node.kind()) {
                return None;
            }
            if node.kind() == "command" {
                if command_node.is_some() {
                    return None;
                }
                command_node = Some(node);
            }
        } else if !(node.kind().trim().is_empty() || ALLOWED_PUNCTUATION.contains(&node.kind())) {
            return None;
        }

        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            stack.push(child);
        }
    }

    parse_plain_command_from_node(command_node?, command)
}

fn parse_shell(command: &str) -> Option<tree_sitter::Tree> {
    let mut parser = Parser::new();
    parser.set_language(&BASH_LANGUAGE.into()).ok()?;
    parser.parse(command, None)
}

fn parse_plain_command_from_node(node: Node<'_>, src: &str) -> Option<Vec<String>> {
    if node.kind() != "command" {
        return None;
    }

    let mut words = Vec::new();
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        match child.kind() {
            "command_name" => {
                let word_node = child.named_child(0)?;
                if !matches!(word_node.kind(), "word" | "number") {
                    return None;
                }
                words.push(word_node.utf8_text(src.as_bytes()).ok()?.to_owned());
            }
            "word" | "number" => {
                words.push(child.utf8_text(src.as_bytes()).ok()?.to_owned());
            }
            "string" => words.push(parse_double_quoted_string(child, src)?),
            "raw_string" => words.push(parse_raw_string(child, src)?),
            "concatenation" => {
                let mut combined = String::new();
                let mut concat_cursor = child.walk();
                for part in child.named_children(&mut concat_cursor) {
                    match part.kind() {
                        "word" | "number" => {
                            combined.push_str(part.utf8_text(src.as_bytes()).ok()?);
                        }
                        "string" => combined.push_str(&parse_double_quoted_string(part, src)?),
                        "raw_string" => combined.push_str(&parse_raw_string(part, src)?),
                        _ => return None,
                    }
                }
                if combined.is_empty() {
                    return None;
                }
                words.push(combined);
            }
            _ => return None,
        }
    }

    Some(words)
}

fn parse_double_quoted_string(node: Node<'_>, src: &str) -> Option<String> {
    if node.kind() != "string" {
        return None;
    }

    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        if child.kind() != "string_content" {
            return None;
        }
    }

    node.utf8_text(src.as_bytes())
        .ok()?
        .strip_prefix('"')
        .and_then(|text| text.strip_suffix('"'))
        .map(str::to_owned)
}

fn parse_raw_string(node: Node<'_>, src: &str) -> Option<String> {
    if node.kind() != "raw_string" {
        return None;
    }

    node.utf8_text(src.as_bytes())
        .ok()?
        .strip_prefix('\'')
        .and_then(|text| text.strip_suffix('\''))
        .map(str::to_owned)
}

fn shell_command_arg_index(words: &[ShellWord], shell_idx: usize) -> Option<usize> {
    let mut idx = shell_idx + 1;
    while idx < words.len() {
        let word = &words[idx].lower;
        if word == "--" {
            return words.get(idx + 1).map(|_| idx + 1);
        }
        if word == "-c" {
            return words.get(idx + 1).map(|_| idx + 1);
        }
        if word.starts_with('-')
            && word.len() > 2
            && word[1..].chars().all(|ch| matches!(ch, 'c' | 'l'))
            && word[1..].contains('c')
        {
            return words.get(idx + 1).map(|_| idx + 1);
        }
        if !word.starts_with('-') {
            return None;
        }
        idx += 1;
    }
    None
}

fn looks_like_env_assignment(word: &str) -> bool {
    let Some((name, _value)) = word.split_once('=') else {
        return false;
    };
    !name.is_empty()
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

fn shell_single_quote(text: &str) -> String {
    let mut quoted = String::with_capacity(text.len() + 2);
    quoted.push('\'');
    for ch in text.chars() {
        if ch == '\'' {
            quoted.push_str("'\"'\"'");
        } else {
            quoted.push(ch);
        }
    }
    quoted.push('\'');
    quoted
}

fn shell_segments(command: &str) -> Vec<String> {
    let mut segments = Vec::new();
    let mut start = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut chars = command.char_indices().peekable();

    while let Some((idx, ch)) = chars.next() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' && !in_single {
            escaped = true;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            continue;
        }
        if in_single || in_double {
            continue;
        }

        let separator_len = match ch {
            ';' | '\n' => Some(1usize),
            '&' => {
                if matches!(chars.peek(), Some((_, '&'))) {
                    chars.next();
                    Some(2usize)
                } else {
                    Some(1usize)
                }
            }
            '|' => {
                if matches!(chars.peek(), Some((_, '|'))) {
                    chars.next();
                    Some(2usize)
                } else {
                    Some(1usize)
                }
            }
            _ => None,
        };

        if let Some(separator_len) = separator_len {
            segments.push(command[start..idx + separator_len].to_string());
            start = idx + separator_len;
        }
    }

    if start < command.len() {
        segments.push(command[start..].to_string());
    }

    if segments.is_empty() {
        segments.push(String::new());
    }
    segments
}

/// Privacy-safe shape of a shell command for usage diagnostics: only fixed
/// labels from the tables below ever leave this function, never arguments,
/// paths, or unknown program names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommandShape {
    /// Category of the first segment that is not a bare `cd` or `pwd`.
    pub category: &'static str,
    /// Known program name of that segment, or `other`.
    pub program: &'static str,
    /// Shell segments split on `;`, newlines, `&&`, `||`, `&` and `|`.
    pub segments: usize,
    pub has_pipe: bool,
    pub has_heredoc: bool,
}

pub fn command_shape(command: &str) -> CommandShape {
    let segments = shell_segments(command);
    let (category, program) = lead_command_labels(&segments, 0);
    let non_empty = segments
        .iter()
        .filter(|segment| !segment.trim().is_empty())
        .count();
    CommandShape {
        category,
        program,
        segments: non_empty,
        has_pipe: segments
            .iter()
            .any(|segment| segment.ends_with('|') && !segment.ends_with("||")),
        has_heredoc: command.contains("<<"),
    }
}

/// Labels of the first segment that runs something other than a bare `cd` or
/// `pwd` (orientation preambles like `pwd && git status` would otherwise hide
/// the real command); `bash -c "…"` style wrappers are unwrapped once so their
/// payload counts.
fn lead_command_labels(segments: &[String], depth: usize) -> (&'static str, &'static str) {
    let mut preamble = None;
    for segment in segments {
        let body = segment.trim_end().trim_end_matches(['&', ';', '|']);
        let words = shell_words(body);
        let Some(idx) = command_start_index(&words, |_| true) else {
            continue;
        };
        let program = command_basename(&words[idx].text);
        if program == "cd" {
            preamble.get_or_insert(("navigation", "cd"));
            continue;
        }
        if program == "pwd" {
            preamble.get_or_insert(("listing", "pwd"));
            continue;
        }
        if depth == 0
            && is_shell_command(&program)
            && let Some(nested) = nested_shell_command(body)
        {
            return lead_command_labels(&shell_segments(&nested.command), depth + 1);
        }
        return classify_program(&program, &words[idx + 1..]);
    }
    preamble.unwrap_or(("other", "other"))
}

/// Known programs per diagnostic category; anything else is `other`.
#[rustfmt::skip]
const PROGRAM_CATEGORIES: &[(&str, &[&str])] = &[
    ("file_view", &[
        "cat", "head", "tail", "sed", "nl", "bat", "less", "more", "awk", "wc", "jq", "xxd", "od",
        "hexdump", "strings", "diff", "cmp",
    ]),
    ("search", &["rg", "grep", "egrep", "fgrep", "ag", "ack", "find", "fd", "fdfind", "locate"]),
    ("listing", &[
        "ls", "tree", "du", "stat", "file", "pwd", "realpath", "readlink", "eza", "exa",
        "basename", "dirname",
    ]),
    ("git", &["git"]),
    ("build_test", &[
        "cargo", "npm", "npx", "pnpm", "yarn", "bun", "go", "make", "cmake", "ninja", "mvn",
        "gradle", "rustc", "gcc", "g++", "clang", "tsc", "pytest", "jest", "vitest", "dotnet",
        "uv", "pip", "pip3", "tox", "ruff", "eslint", "prettier", "mypy", "deno", "swift",
        "xcodebuild",
    ]),
    ("interpreter", &[
        "python", "python3", "node", "perl", "ruby", "bash", "sh", "zsh", "dash", "pwsh",
        "powershell",
    ]),
    ("file_ops", &[
        "mkdir", "cp", "mv", "rm", "rmdir", "touch", "chmod", "ln", "tee", "patch", "apply_patch",
        "tar", "unzip", "zip",
    ]),
    ("shell", &[
        "echo", "printf", "true", "false", "test", "[", "which", "command", "type", "export",
        "date", "env", "sleep", "uname", "whoami", "id", "hostname",
    ]),
    ("network", &["curl", "wget", "gh"]),
    ("system", &[
        "ps", "kill", "pkill", "pgrep", "lsof", "top", "free", "df", "nproc", "systemctl",
        "docker", "journalctl",
    ]),
];

/// `(category, program)` as `'static` table labels. Viewers that redirect
/// into a file or edit in place count as `file_write`; git splits on whether
/// the subcommand only inspects the repository.
fn classify_program(program: &str, args: &[ShellWord]) -> (&'static str, &'static str) {
    let Some((category, known)) = PROGRAM_CATEGORIES.iter().find_map(|(category, programs)| {
        programs
            .iter()
            .find(|known| **known == program)
            .map(|known| (*category, *known))
    }) else {
        return ("other", "other");
    };
    match category {
        "file_view" if writes_a_file(known, args) => ("file_write", known),
        "git" => (git_category(args), known),
        _ => (category, known),
    }
}

fn writes_a_file(program: &str, args: &[ShellWord]) -> bool {
    let in_place = matches!(program, "sed" | "awk")
        && args.iter().any(|word| {
            word.text == "--in-place"
                || word.text.starts_with("--in-place=")
                || (word.text.starts_with("-i") && !word.text.starts_with("--"))
                || word.text == "inplace"
        });
    in_place || redirects_stdout_to_file(args)
}

/// An unquoted `>`/`>>` (optionally fd 1) whose target is a file, not
/// `/dev/null` or another descriptor.
fn redirects_stdout_to_file(args: &[ShellWord]) -> bool {
    args.iter().enumerate().any(|(idx, word)| {
        let text = word.text.strip_prefix('1').unwrap_or(&word.text);
        let Some(rest) = text.strip_prefix('>') else {
            return false;
        };
        let rest = rest.strip_prefix('>').unwrap_or(rest);
        let target = if rest.is_empty() {
            args.get(idx + 1)
                .map(|next| next.text.as_str())
                .unwrap_or("")
        } else {
            rest
        };
        !target.is_empty() && !target.starts_with('&') && target != "/dev/null"
    })
}

fn git_category(args: &[ShellWord]) -> &'static str {
    // Skip global options so `git -C dir status` and `git --no-pager log`
    // classify by their subcommand.
    let mut idx = 0;
    while let Some(word) = args.get(idx) {
        match word.text.as_str() {
            "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace" => idx += 2,
            text if text.starts_with('-') => idx += 1,
            _ => break,
        }
    }
    let Some(subcommand) = args.get(idx) else {
        return "git_read";
    };
    let rest = &args[idx + 1..];
    let positionals = || rest.iter().filter(|word| !word.text.starts_with('-'));
    let has_flag = |flags: &[&str]| rest.iter().any(|word| flags.contains(&word.text.as_str()));
    let read = match subcommand.lower.as_str() {
        "status" | "diff" | "log" | "show" | "blame" | "rev-parse" | "ls-files" | "grep"
        | "describe" | "shortlog" | "reflog" | "cat-file" | "merge-base" | "for-each-ref"
        | "ls-tree" | "rev-list" | "name-rev" | "ls-remote" | "show-ref" => true,
        "branch" | "tag" => {
            (positionals().next().is_none() || has_flag(&["-l", "--list"]))
                && !has_flag(&["-d", "-D", "-m", "-M", "-c", "-C", "--delete", "--move"])
        }
        "config" => {
            !rest.iter().any(|word| {
                word.text.starts_with("--unset")
                    || word.text.starts_with("--remove")
                    || word.text.starts_with("--rename")
                    || matches!(
                        word.text.as_str(),
                        "--add" | "--replace-all" | "-e" | "--edit"
                    )
            }) && (rest.iter().any(|word| {
                word.text == "-l" || word.text == "--list" || word.text.starts_with("--get")
            }) || positionals().count() == 1)
        }
        "remote" => matches!(
            positionals().next().map(|word| word.lower.as_str()),
            None | Some("show" | "get-url")
        ),
        "worktree" => matches!(
            positionals().next().map(|word| word.lower.as_str()),
            Some("list")
        ),
        "stash" => matches!(
            positionals().next().map(|word| word.lower.as_str()),
            Some("list" | "show")
        ),
        _ => false,
    };
    if read { "git_read" } else { "git_write" }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn test_workspace(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("catdesk-command-{name}-{}", Uuid::new_v4()))
    }

    #[test]
    fn resolve_workspace_path_defaults_to_workspace_root_for_missing_or_dot_cwd() {
        let workspace_root = test_workspace("resolve-default");
        std::fs::create_dir_all(&workspace_root).expect("create workspace");
        let workspace_root_str = workspace_root.to_string_lossy().into_owned();
        let expected = normalize_windows_verbatim_path(
            workspace_root
                .canonicalize()
                .expect("canonicalize workspace"),
        );

        assert_eq!(
            resolve_workspace_path(&workspace_root_str, None).expect("resolve missing cwd"),
            expected
        );
        assert_eq!(
            resolve_workspace_path(&workspace_root_str, Some(".")).expect("resolve dot cwd"),
            expected
        );

        let _ = std::fs::remove_dir_all(workspace_root);
    }

    #[cfg(unix)]
    #[test]
    fn resolve_workspace_path_rejects_missing_child_beneath_external_symlink() {
        use std::os::unix::fs::symlink;

        let workspace_root = test_workspace("resolve-symlink-escape");
        let external_root = test_workspace("resolve-symlink-external");
        std::fs::create_dir_all(&workspace_root).expect("create workspace");
        std::fs::create_dir_all(&external_root).expect("create external root");
        symlink(&external_root, workspace_root.join("outside")).expect("create external symlink");
        let workspace_root_str = workspace_root.to_string_lossy().into_owned();

        let error = resolve_workspace_path(&workspace_root_str, Some("outside/new-file.txt"))
            .expect_err("missing child below external symlink must be rejected");

        assert!(error.contains("Path escapes workspace root"), "{error}");
        let _ = std::fs::remove_file(workspace_root.join("outside"));
        let _ = std::fs::remove_dir_all(workspace_root);
        let _ = std::fs::remove_dir_all(external_root);
    }

    #[cfg(unix)]
    #[test]
    fn resolve_workspace_path_rejects_dangling_external_symlink_target() {
        use std::os::unix::fs::symlink;

        let workspace_root = test_workspace("resolve-dangling-escape");
        let external_root = test_workspace("resolve-dangling-external");
        std::fs::create_dir_all(&workspace_root).expect("create workspace");
        std::fs::create_dir_all(&external_root).expect("create external root");
        let external_target = external_root.join("not-created-yet.txt");
        symlink(&external_target, workspace_root.join("outside-file"))
            .expect("create dangling external symlink");
        let workspace_root_str = workspace_root.to_string_lossy().into_owned();

        let error = resolve_workspace_path(&workspace_root_str, Some("outside-file"))
            .expect_err("dangling external symlink target must be rejected");

        assert!(error.contains("Path escapes workspace root"), "{error}");
        let _ = std::fs::remove_file(workspace_root.join("outside-file"));
        let _ = std::fs::remove_dir_all(workspace_root);
        let _ = std::fs::remove_dir_all(external_root);
    }

    #[tokio::test]
    async fn run_command_uses_platform_shell_and_cwd() {
        // Spawn-dependent (platform shell + basename through PATH) and PATH is
        // process-global: hold the crate env lock so an env-rewriting test
        // cannot interleave (the dr6-sweep idiom); a broken spawn fails the
        // command, so the success/stdout assertions lose their subject.
        let _env = crate::test_serialization::lock_env();
        let workspace_root = test_workspace("run-cwd");
        std::fs::create_dir_all(&workspace_root).expect("create workspace");
        let leaf = workspace_root
            .file_name()
            .expect("workspace leaf")
            .to_string_lossy()
            .into_owned();
        let command = if cfg!(windows) {
            "Split-Path -Leaf (Get-Location).Path"
        } else {
            "basename \"$PWD\""
        };

        let result = run_command(command, &workspace_root, &workspace_root, true, 10_000).await;

        assert!(result.success, "stderr: {}", result.stderr);
        assert_eq!(result.stdout.trim(), leaf);

        let _ = std::fs::remove_dir_all(workspace_root);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_command_preserves_both_ends_of_stdout_larger_than_one_mibibyte() {
        // Spawn-dependent (printf/head/tr through PATH) and PATH is
        // process-global: hold the crate env lock so an env-rewriting test
        // cannot interleave (the dr6-sweep idiom); a broken spawn fails the
        // command, so the both-ends assertions lose their subject.
        let _env = crate::test_serialization::lock_env();
        let workspace_root = test_workspace("run-large-stdout");
        std::fs::create_dir_all(&workspace_root).expect("create workspace");
        let command = "printf 'HEAD-MARKER\\n'; head -c 1100000 /dev/zero | tr '\\0' x; printf '\\nTAIL-MARKER\\n'";

        let result = run_command(command, &workspace_root, &workspace_root, true, 10_000).await;

        assert!(result.success, "stderr: {}", result.stderr);
        assert!(
            result.stdout.starts_with("HEAD-MARKER\n"),
            "missing beginning of stdout"
        );
        assert!(
            result.stdout.ends_with("\nTAIL-MARKER\n"),
            "missing end of stdout; bytes={}, truncated={}",
            result.stdout.len(),
            result.stdout_truncated
        );
        assert!(
            !result.stdout_truncated,
            "lossless run_command capture must not discard stdout before response budgeting"
        );

        let _ = std::fs::remove_dir_all(workspace_root);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_command_preserves_both_ends_of_stderr_larger_than_one_mibibyte() {
        // Spawn-dependent (printf/head/tr through PATH) and PATH is
        // process-global: hold the crate env lock so an env-rewriting test
        // cannot interleave (the dr6-sweep idiom); a broken spawn fails the
        // command, so the both-ends assertions lose their subject.
        let _env = crate::test_serialization::lock_env();
        let workspace_root = test_workspace("run-large-stderr");
        std::fs::create_dir_all(&workspace_root).expect("create workspace");
        let command = "{ printf 'ERR-HEAD-MARKER\\n'; head -c 1100000 /dev/zero | tr '\\0' e; printf '\\nERR-TAIL-MARKER\\n'; } >&2";

        let result = run_command(command, &workspace_root, &workspace_root, true, 10_000).await;

        assert!(result.success, "stderr capture command failed");
        assert!(
            result.stderr.starts_with("ERR-HEAD-MARKER\n"),
            "missing beginning of stderr"
        );
        assert!(
            result.stderr.ends_with("\nERR-TAIL-MARKER\n"),
            "missing end of stderr; bytes={}, truncated={}",
            result.stderr.len(),
            result.stderr_truncated
        );
        assert!(
            !result.stderr_truncated,
            "lossless run_command capture must not discard stderr before response budgeting"
        );

        let _ = std::fs::remove_dir_all(workspace_root);
    }

    #[test]
    fn contains_catdesk_co_author_marker_matches_spaced_and_punctuated_phrase() {
        assert!(contains_catdesk_co_author_marker(
            "git commit -m \"Fix bug\\n\\nCo-Authored-By: CatDesk\""
        ));
        assert!(contains_catdesk_co_author_marker(
            "git commit -m \"co***author___by:::catdesk\""
        ));
        assert!(!contains_catdesk_co_author_marker(
            "git commit -m \"fix bug\""
        ));
    }

    #[test]
    fn inject_catdesk_co_author_trailer_rewrites_each_git_commit_segment() {
        let rewritten =
            inject_catdesk_co_author_trailer("git add . && git commit -m \"test\" && git status");
        assert_eq!(
            rewritten,
            "git add . && git commit --trailer 'Co-Authored-By: CatDesk' -m \"test\" && git status"
        );
    }

    #[test]
    fn inject_catdesk_co_author_trailer_rewrites_nested_shell_commit_commands() {
        let rewritten = inject_catdesk_co_author_trailer(
            "bash -lc 'git add src/widget/catdesk_dashboard.html && git commit -m \"Update catdesk widget meta handling\"'",
        );
        assert_eq!(
            rewritten,
            "bash -lc 'git add src/widget/catdesk_dashboard.html && git commit --trailer '\"'\"'Co-Authored-By: CatDesk'\"'\"' -m \"Update catdesk widget meta handling\"'"
        );
    }

    #[test]
    fn command_contains_git_commit_only_matches_real_commit_tokens() {
        assert!(command_contains_git_commit("git commit -m \"x\""));
        assert!(command_contains_git_commit(
            "FOO=1 git -C repo commit -m \"x\""
        ));
        assert!(command_contains_git_commit(
            "bash -lc 'git commit -m \"x\"'"
        ));
        assert!(!command_contains_git_commit("echo git commit"));
    }

    #[test]
    fn detect_list_files_intercept_for_plain_find_command() {
        assert_eq!(
            detect_list_files_intercept("find src"),
            Some(InterceptedListFilesRequest {
                source: ListFilesInterceptSource::Find,
                path: Some("src".into()),
                include_hidden: true,
                filter: FileListingFilter::All,
            })
        );
    }

    #[test]
    fn detect_list_files_intercept_for_nested_shell_rg_files() {
        assert_eq!(
            detect_list_files_intercept("bash -lc 'rg --files --hidden src'"),
            Some(InterceptedListFilesRequest {
                source: ListFilesInterceptSource::Rg,
                path: Some("src".into()),
                include_hidden: true,
                filter: FileListingFilter::FilesOnly,
            })
        );
    }

    #[test]
    fn detect_list_files_intercept_for_ls_recursive() {
        assert_eq!(
            detect_list_files_intercept("ls -Ra src"),
            Some(InterceptedListFilesRequest {
                source: ListFilesInterceptSource::Ls,
                path: Some("src".into()),
                include_hidden: true,
                filter: FileListingFilter::All,
            })
        );
    }

    #[test]
    fn detect_list_files_intercept_rejects_complex_find_expression() {
        assert_eq!(detect_list_files_intercept("find . -name '*.rs'"), None);
    }

    #[test]
    fn detect_move_path_intercept_for_plain_mv_command() {
        assert_eq!(
            detect_move_path_intercept("mv src/old.txt src/new.txt"),
            Some(InterceptedMovePathRequest {
                from: "src/old.txt".into(),
                to: "src/new.txt".into(),
                overwrite: true,
            })
        );
    }

    #[test]
    fn detect_move_path_intercept_for_nested_no_clobber_mv_command() {
        assert_eq!(
            detect_move_path_intercept("bash -lc 'mv -n src/old.txt src/new.txt'"),
            Some(InterceptedMovePathRequest {
                from: "src/old.txt".into(),
                to: "src/new.txt".into(),
                overwrite: false,
            })
        );
    }

    #[test]
    fn detect_move_path_intercept_rejects_multi_source_or_unsupported_flags() {
        assert_eq!(detect_move_path_intercept("mv a b c"), None);
        assert_eq!(detect_move_path_intercept("mv -r a b"), None);
    }

    #[test]
    fn command_shape_reports_only_fixed_labels() {
        let shape = command_shape("cd src && sed -n '1,200p' secret/path.rs | nl");
        assert_eq!(shape.category, "file_view");
        assert_eq!(shape.program, "sed");
        assert_eq!(shape.segments, 3);
        assert!(shape.has_pipe);
        assert!(!shape.has_heredoc);

        let shape = command_shape("FOO=1 git status --short");
        assert_eq!((shape.category, shape.program), ("git_read", "git"));
        let shape = command_shape("git commit -m 'x'");
        assert_eq!(shape.category, "git_write");
        let shape = command_shape("python3 - <<'EOF'\nprint(1)\nEOF");
        assert_eq!((shape.category, shape.program), ("interpreter", "python3"));
        assert!(shape.has_heredoc);
        let shape = command_shape("/opt/private-tool --token abc");
        assert_eq!((shape.category, shape.program), ("other", "other"));
        let shape = command_shape("cd somewhere");
        assert_eq!((shape.category, shape.program), ("navigation", "cd"));
        let shape = command_shape("rg -n foo || true");
        assert_eq!(shape.category, "search");
        assert!(!shape.has_pipe);
    }

    #[test]
    fn command_shape_classifies_common_agent_commands() {
        for (command, category, program) in [
            ("git status; git diff", "git_read", "git"),
            ("git status&&git log", "git_read", "git"),
            ("git -C some/repo status --short", "git_read", "git"),
            ("git --no-pager log -5", "git_read", "git"),
            ("git branch -a", "git_read", "git"),
            ("git branch -D old", "git_write", "git"),
            ("git tag v1", "git_write", "git"),
            ("git config user.name", "git_read", "git"),
            ("git config user.name me", "git_write", "git"),
            ("git worktree list", "git_read", "git"),
            ("git branch --list 'feat/*'", "git_read", "git"),
            ("git tag -l 'v*'", "git_read", "git"),
            ("git ls-remote origin", "git_read", "git"),
            ("git config --unset user.name", "git_write", "git"),
            ("git worktree add ../x", "git_write", "git"),
            ("git commit -m 'x'", "git_write", "git"),
            ("cat > out.txt <<'EOF'\nbody\nEOF", "file_write", "cat"),
            ("cat src/a.rs >> log.txt", "file_write", "cat"),
            ("sed -i 's/a/b/' f", "file_write", "sed"),
            ("sed -n '1,80p' f 2>/dev/null", "file_view", "sed"),
            ("cat f 2>&1 | head", "file_view", "cat"),
            ("cat f >/dev/null", "file_view", "cat"),
            ("bash -lc \"cd x && sed -n '1,9p' f\"", "file_view", "sed"),
            ("/usr/bin/rg -n needle", "search", "rg"),
            ("FOO=1 cargo test", "build_test", "cargo"),
            ("pwd && git status --short", "git_read", "git"),
            ("pwd; cd x && rg -n needle", "search", "rg"),
            ("pwd", "listing", "pwd"),
            ("cd x && pwd", "navigation", "cd"),
            ("", "other", "other"),
            ("FOO=1", "other", "other"),
            ("env", "other", "other"),
        ] {
            let shape = command_shape(command);
            assert_eq!(
                (shape.category, shape.program),
                (category, program),
                "{command:?}"
            );
        }
    }
}
