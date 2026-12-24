//! Evidence for `no_edits`: how many tool calls a worker has made without
//! changing a project file or submitting a step. The transcript is read
//! incrementally, and no longer once either of those has happened.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use serde_json::Value;

/// Per-agent state kept between reads. Memory only.
#[derive(Debug, Default)]
pub struct EditWatch {
    /// Whether this task is to change files; `None` until the dispatch
    /// records have been read.
    eligible: Option<bool>,
    /// Bytes of complete transcript lines already counted.
    offset: u64,
    /// The worker's working directory (the transcript `session` line).
    project: Option<PathBuf>,
    /// Ids of the calls counted since the start or the latest model change.
    calls: HashSet<String>,
    /// An edit or a `step_done` was seen: the rule is off for this dispatch.
    done: bool,
}

impl EditWatch {
    /// Read what is new in `dir` and return the number of tool calls without
    /// a file change, or `None` when the rule does not apply (not a task to
    /// change files, unknown facts, or already changed). Blocking I/O.
    pub fn poll(&mut self, dir: &Path) -> Option<u64> {
        if self.eligible.is_none() {
            self.eligible = changes_files(dir);
        }
        if self.eligible != Some(true) || self.done {
            return None;
        }
        self.read(&dir.join("transcript.jsonl"))?;
        (!self.done).then_some(self.calls.len() as u64)
    }

    fn read(&mut self, transcript: &Path) -> Option<()> {
        let mut file = std::fs::File::open(transcript).ok()?;
        // A shorter file was replaced: start again.
        if file.metadata().ok()?.len() < self.offset {
            self.offset = 0;
            self.calls.clear();
        }
        file.seek(SeekFrom::Start(self.offset)).ok()?;
        let mut reader = std::io::BufReader::new(file);
        let mut line = Vec::new();
        while !self.done {
            line.clear();
            let n = reader.read_until(b'\n', &mut line).ok()?;
            if n == 0 || line.last() != Some(&b'\n') {
                break;
            }
            self.offset += n as u64;
            if let Ok(v) = serde_json::from_slice::<Value>(&line) {
                self.entry(&v);
            }
        }
        Some(())
    }

    fn entry(&mut self, v: &Value) {
        match v["type"].as_str() {
            Some("session") => self.project = v["cwd"].as_str().map(PathBuf::from),
            Some("model_change") => self.calls.clear(),
            Some("tool_call") => {
                let name =
                    crate::tool::normalize_tool_name(v["tool_name"].as_str().unwrap_or_default());
                // Looking after a job adds nothing: its start was counted.
                if matches!(
                    name.as_str(),
                    "job_wait" | "job_output" | "job_list" | "job_cancel"
                ) {
                    return;
                }
                if name == "step_done"
                    || changes_project(&name, &v["arguments"], self.project.as_deref())
                {
                    self.done = true;
                } else if let Some(id) = v["id"].as_str() {
                    self.calls.insert(id.to_string());
                }
            }
            _ => {}
        }
    }
}

/// Whether the dispatch in `dir` is a task to change files by a worker that
/// can: intent `implement`, or no intent and tag `coding`; an assessment
/// with no changed files or an open cause says no. `None` while the plan or
/// the tool record cannot be read.
fn changes_files(dir: &Path) -> Option<bool> {
    use crate::agent::brief::Intent;
    let plan = crate::agent::brief::load_plan(dir)?;
    let record: Value =
        serde_json::from_slice(&std::fs::read(dir.join("tools.json")).ok()?).ok()?;
    let tools = record.get("tools")?.as_array()?;
    // An empty list means every tool.
    let can_write = tools.is_empty()
        || tools.iter().filter_map(Value::as_str).any(|t| {
            matches!(
                crate::tool::normalize_tool_name(t).as_str(),
                "edit" | "write" | "apply_patch" | "bash" | "job_start"
            )
        });
    let implements = match plan.intent {
        Some(i) => i == Intent::Implement,
        None => plan.tag() == Some("coding"),
    };
    let ruled_out = plan.assessment.as_ref().is_some_and(|a| {
        a.given.files_changed == 0 || a.given.answers.get("open_cause").copied() == Some(true)
    });
    Some(can_write && implements && !ruled_out)
}

/// Whether one tool call changes a file outside the scratch directories.
pub(crate) fn changes_project(name: &str, args: &Value, project: Option<&Path>) -> bool {
    let shell = Shell::new(project);
    match name {
        "edit" | "write" => args["path"].as_str().is_none_or(|p| !shell.scratch(p)),
        "apply_patch" => {
            args["dryRun"].as_bool() != Some(true)
                && args["files"].as_array().is_none_or(|files| {
                    files
                        .iter()
                        .any(|f| f["path"].as_str().is_none_or(|p| !shell.scratch(p)))
                })
        }
        "bash" | "job_start" => args["command"]
            .as_str()
            .is_some_and(|c| shell.clone().writes(c, 0)),
        _ => false,
    }
}

#[derive(Debug, PartialEq)]
enum Token {
    Word(String),
    /// An output redirect; its target is the next word.
    Redirect,
    /// End of one simple command.
    End,
    /// A subshell or substitution starts or ends: its `cd` stays inside.
    Open,
    Close,
}

/// A command split into words, redirects and command ends, with the heredoc
/// bodies taken out (in order of appearance).
fn tokenize(command: &str) -> (Vec<Token>, Vec<String>) {
    let mut tokens = Vec::new();
    let mut bodies = Vec::new();
    let mut heredocs: Vec<(String, bool)> = Vec::new();
    let mut word: Option<String> = None;
    let mut chars = command.chars().peekable();
    macro_rules! flush {
        () => {
            if let Some(w) = word.take() {
                tokens.push(Token::Word(w));
            }
        };
    }
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                let w = word.get_or_insert_default();
                w.extend(chars.by_ref().take_while(|&c| c != '\''));
            }
            '"' => {
                let w = word.get_or_insert_default();
                while let Some(c) = chars.next() {
                    match c {
                        '"' => break,
                        '\\' => w.extend(chars.next()),
                        _ => w.push(c),
                    }
                }
            }
            '\\' => match chars.next() {
                Some('\n') | None => {}
                Some(c) => word.get_or_insert_default().push(c),
            },
            '#' if word.is_none() => while chars.next_if(|&c| c != '\n').is_some() {},
            ' ' | '\t' => flush!(),
            '\n' => {
                flush!();
                tokens.push(Token::End);
                for (delimiter, indented) in heredocs.drain(..) {
                    let mut body = String::new();
                    while chars.peek().is_some() {
                        let line: String = chars.by_ref().take_while(|&c| c != '\n').collect();
                        let end = if indented {
                            line.trim_start_matches('\t')
                        } else {
                            &line
                        };
                        if end == delimiter {
                            break;
                        }
                        body.push_str(&line);
                        body.push('\n');
                    }
                    bodies.push(body);
                }
            }
            '<' => {
                flush!();
                if chars.next_if_eq(&'<').is_some() && chars.next_if_eq(&'<').is_none() {
                    let indented = chars.next_if_eq(&'-').is_some();
                    while chars.next_if(|&c| c == ' ').is_some() {}
                    let mut delimiter = String::new();
                    while let Some(c) = chars.next_if(|&c| !" \t\n;&|<>()".contains(c)) {
                        if !"'\"\\".contains(c) {
                            delimiter.push(c);
                        }
                    }
                    heredocs.push((delimiter, indented));
                }
            }
            '>' => {
                // `2>`: the digits are the descriptor, not a word.
                if word
                    .as_deref()
                    .is_some_and(|w| w.bytes().all(|b| b.is_ascii_digit()))
                {
                    word = None;
                }
                flush!();
                while chars.next_if(|&c| c == '>' || c == '|').is_some() {}
                if chars.next_if_eq(&'&').is_some() {
                    // `>&2` duplicates a descriptor; `>&file` writes.
                    if chars
                        .peek()
                        .is_some_and(|c| c.is_ascii_digit() || *c == '-')
                    {
                        chars.next();
                        continue;
                    }
                }
                tokens.push(Token::Redirect);
            }
            '&' if chars.peek() == Some(&'>') => flush!(),
            ';' | '&' | '|' => {
                flush!();
                tokens.push(Token::End);
            }
            '(' | ')' => {
                flush!();
                tokens.push(Token::End);
                tokens.push(if c == '(' { Token::Open } else { Token::Close });
            }
            _ => word.get_or_insert_default().push(c),
        }
    }
    flush!();
    tokens.push(Token::End);
    (tokens, bodies)
}

/// What a shell command has set up so far: where it is and its variables.
#[derive(Clone)]
struct Shell {
    project: Option<PathBuf>,
    /// The current directory is under a scratch directory.
    in_scratch: bool,
    vars: HashMap<String, String>,
}

impl Shell {
    fn new(project: Option<&Path>) -> Self {
        let mut shell = Self {
            project: project.map(Path::to_path_buf),
            in_scratch: false,
            vars: HashMap::new(),
        };
        shell.vars.insert("TMPDIR".into(), "/tmp".into());
        shell
    }

    fn expand(&self, word: &str) -> String {
        let mut out = word.to_string();
        if out.contains('$') {
            let mut names: Vec<&String> = self.vars.keys().collect();
            names.sort_by_key(|n| std::cmp::Reverse(n.len()));
            for name in names {
                out = out
                    .replace(&format!("${{{name}}}"), &self.vars[name])
                    .replace(&format!("${name}"), &self.vars[name]);
            }
        }
        out
    }

    /// Whether writing to `path` leaves the project alone.
    fn scratch(&self, path: &str) -> bool {
        let path = self.expand(path);
        if path.starts_with("/dev/") {
            return true;
        }
        if path.starts_with('/') {
            let p = Path::new(&path);
            if path.contains("/../") || self.project.as_ref().is_some_and(|w| p.starts_with(w)) {
                return false;
            }
            return ["/tmp", "/var/tmp"].iter().any(|t| p.starts_with(t));
        }
        self.in_scratch && !path.starts_with(['$', '~']) && !path.starts_with("..")
    }

    /// Whether the command plainly writes into the project; an unresolved
    /// target counts as one.
    fn writes(&mut self, command: &str, depth: u8) -> bool {
        let (tokens, bodies) = tokenize(command);
        let mut words: Vec<String> = Vec::new();
        let mut redirect = false;
        let mut programs: Vec<String> = Vec::new();
        let mut outer = Vec::new();
        for token in tokens {
            match token {
                Token::Open => outer.push(self.in_scratch),
                Token::Close => self.in_scratch = outer.pop().unwrap_or(self.in_scratch),
                Token::Redirect => redirect = true,
                Token::Word(w) if redirect => {
                    redirect = false;
                    if !self.scratch(&w) {
                        return true;
                    }
                }
                Token::Word(w) => words.push(w),
                Token::End => {
                    redirect = false;
                    if self.segment(&words, depth, &mut programs) {
                        return true;
                    }
                    words.clear();
                }
            }
        }
        // A heredoc is a script when an interpreter or a shell reads it.
        bodies.iter().any(|body| {
            programs
                .iter()
                .any(|p| self.script(p, body, depth.saturating_add(1)))
        })
    }

    fn script(&self, program: &str, body: &str, depth: u8) -> bool {
        match program {
            "sh" | "bash" | "zsh" => depth < 4 && self.clone().writes(body, depth),
            p if p.starts_with("python") || matches!(p, "perl" | "ruby" | "node") => {
                let writes = [
                    ".write(",
                    ".write_text(",
                    ".write_bytes(",
                    "writeFile",
                    ", 'w",
                    ", \"w",
                    ", 'a",
                    ", \"a",
                    ",'w",
                    ",\"w",
                    ",'a",
                    ",\"a",
                    "mode='w",
                    "mode=\"w",
                    "unlink(",
                    "os.remove",
                    "os.rename",
                    "shutil.",
                    "File.write",
                ]
                .iter()
                .any(|m| body.contains(m));
                // Quoted absolute paths that all point at scratch are fine.
                let paths: Vec<&str> = body
                    .split(['\'', '"'])
                    .filter(|s| s.starts_with('/') && !s.contains(char::is_whitespace))
                    .collect();
                writes
                    && !(paths.iter().all(|p| self.scratch(p))
                        && (self.in_scratch || !paths.is_empty()))
            }
            _ => false,
        }
    }

    fn segment(&mut self, words: &[String], depth: u8, programs: &mut Vec<String>) -> bool {
        let mut words: &[String] = words;
        // Assignments, keywords and wrappers in front of the program.
        while let Some(first) = words.first() {
            if let Some((name, value)) = first.split_once('=').filter(|(n, _)| {
                !n.is_empty() && n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            }) {
                let value = if value == "$" || value.starts_with("$(mktemp") {
                    // `X=$(mktemp …)`: the parenthesis ended the word, and the
                    // `mktemp` command follows. A quoted one is one word.
                    if value == "$" {
                        value.to_string()
                    } else {
                        "/tmp/mktemp".into()
                    }
                } else {
                    self.expand(value)
                };
                self.vars.insert(name.to_string(), value);
            } else if !(matches!(
                first.as_str(),
                "if" | "then"
                    | "else"
                    | "elif"
                    | "do"
                    | "while"
                    | "until"
                    | "!"
                    | "{"
                    | "time"
                    | "nice"
                    | "nohup"
                    | "env"
                    | "sudo"
                    | "timeout"
                    | "stdbuf"
                    | "command"
                    | "exec"
                    | "xargs"
                    | "setsid"
            ) || first.starts_with('-')
                || first.parse::<f64>().is_ok()
                || first
                    .trim_end_matches(['s', 'm', 'h'])
                    .parse::<u64>()
                    .is_ok())
            {
                break;
            }
            words = &words[1..];
        }
        let Some(first) = words.first() else {
            return false;
        };
        let program = first.rsplit('/').next().unwrap_or(first).to_string();
        let args = &words[1..];
        programs.push(program.clone());
        let flag = |f: &str| args.iter().any(|a| a == f);
        let operands: Vec<&String> = args.iter().filter(|a| !a.starts_with('-')).collect();
        let outside = |paths: &[&String]| paths.iter().any(|p| !self.scratch(p));
        let after = |f: &str| {
            args.iter()
                .position(|a| a == f)
                .and_then(|i| args.get(i + 1))
        };
        // Short option clusters such as `-ni` or `-xzf`.
        let short = |c: char| {
            args.iter()
                .any(|a| a.starts_with('-') && !a.starts_with("--") && a.contains(c))
        };
        match program.as_str() {
            "cd" | "pushd" => {
                if let Some(to) = operands.first() {
                    let to = self.expand(to);
                    // `X=$(mktemp -d); cd $X`: an unknown variable stays unknown.
                    self.in_scratch = self.scratch(&to);
                } else {
                    self.in_scratch = false;
                }
                false
            }
            "mktemp" => {
                for value in self.vars.values_mut().filter(|v| *v == "$") {
                    *value = "/tmp/mktemp".into();
                }
                false
            }
            "sed" => {
                // The first operand is the script unless `-e`/`-f` gave it.
                let skip = usize::from(!short('e') && !short('f'));
                (short('i') || args.iter().any(|a| a.starts_with("--in-place")))
                    && outside(operands.get(skip..).unwrap_or_default())
            }
            "perl" if short('i') => operands.last().is_some_and(|p| !self.scratch(p)),
            "tee" | "touch" | "mkdir" | "rm" | "rmdir" | "truncate" | "mv" => outside(&operands),
            "cp" | "ln" | "install" | "rsync" => {
                !flag("--dry-run")
                    && after("-t")
                        .or_else(|| operands.last().copied())
                        .is_some_and(|p| !self.scratch(p))
            }
            "dd" => args
                .iter()
                .filter_map(|a| a.strip_prefix("of="))
                .any(|p| !self.scratch(p)),
            "patch" => !flag("--dry-run") && !self.in_scratch,
            "apply_patch" => true,
            "tar" => {
                let extracts = flag("--extract")
                    || short('x')
                    || args
                        .first()
                        .is_some_and(|a| !a.starts_with('-') && a.contains('x'));
                extracts
                    && !flag("-O")
                    && after("-C").map_or(!self.in_scratch, |p| !self.scratch(p))
            }
            "unzip" => {
                !short('l')
                    && !short('p')
                    && after("-d").map_or(!self.in_scratch, |p| !self.scratch(p))
            }
            "curl" => {
                after("-o").is_some_and(|p| !self.scratch(p)) || (short('O') && !self.in_scratch)
            }
            "wget" => after("-O").map_or(!self.in_scratch, |p| p != "-" && !self.scratch(p)),
            "gofmt" | "goimports" => flag("-w") && outside(&operands),
            "prettier" | "eslint" => flag("--write") || flag("--fix"),
            "rustfmt" => !flag("--check") && outside(&operands),
            "cargo" => {
                let sub = operands.iter().find(|a| !a.starts_with('+'));
                let manifest = after("--manifest-path");
                let here = manifest.map_or(!self.in_scratch, |p| !self.scratch(p));
                match sub.map(|s| s.as_str()) {
                    Some("fmt") => here && !flag("--check"),
                    Some("fix" | "add" | "remove") => here,
                    Some("clippy") => here && flag("--fix"),
                    Some("new" | "init") => operands.last().is_some_and(|p| !self.scratch(p)),
                    _ => false,
                }
            }
            "git" => self.git_writes(args),
            "find" => {
                args.iter()
                    .position(|a| a == "-exec" || a == "-execdir")
                    .is_some_and(|i| self.segment(&args[i + 1..], depth, programs))
                    || (flag("-delete") && operands.first().is_some_and(|p| !self.scratch(p)))
            }
            "sh" | "bash" | "zsh" => {
                let inline = args
                    .iter()
                    .position(|a| a.starts_with('-') && !a.starts_with("--") && a.ends_with('c'));
                match inline {
                    Some(i) => {
                        depth < 4
                            && args
                                .get(i + 1)
                                .is_some_and(|c| self.clone().writes(c, depth + 1))
                    }
                    None => !flag("-n") && self.runs_unknown_script(args),
                }
            }
            p if p.starts_with("python") || matches!(p, "ruby" | "node" | "perl") => {
                match after("-c").or_else(|| after("-e")) {
                    // `node -c` and `ruby -c` only check the syntax of a file.
                    Some(c) if p.starts_with("python") || !flag("-c") => self.script(p, c, depth),
                    Some(_) => false,
                    None => !flag("-m") && !flag("--check") && self.runs_unknown_script(args),
                }
            }
            "source" | "." => self.runs_unknown_script(args),
            p if first.starts_with("./") || p.ends_with(".sh") || p.ends_with(".py") => {
                !self.in_scratch
            }
            _ => false,
        }
    }

    /// A script file may write anything. Run from a scratch directory it is
    /// taken to stay there.
    fn runs_unknown_script(&self, args: &[String]) -> bool {
        !self.in_scratch && args.iter().any(|a| a != "-" && !a.starts_with('-'))
    }

    fn git_writes(&self, args: &[String]) -> bool {
        let mut i = 0;
        let mut here = !self.in_scratch;
        while let Some(a) = args.get(i) {
            match a.as_str() {
                "-C" => {
                    here = args.get(i + 1).is_none_or(|p| !self.scratch(p));
                    i += 2;
                }
                "-c" => i += 2,
                a if a.starts_with('-') => i += 1,
                _ => break,
            }
        }
        let rest = args.get(i + 1..).unwrap_or_default();
        let flag = |f: &str| rest.iter().any(|a| a == f);
        here && match args.get(i).map(String::as_str) {
            Some("apply") => !flag("--check") && !flag("--stat") && !flag("--numstat"),
            Some(
                "am" | "mv" | "rm" | "restore" | "revert" | "cherry-pick" | "merge" | "rebase"
                | "checkout" | "switch" | "pull",
            ) => true,
            Some("reset") => flag("--hard"),
            Some("stash") => !flag("list") && !flag("show"),
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests;
