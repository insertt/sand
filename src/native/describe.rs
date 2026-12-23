//! A plain-words label for a shell command, for a command the agent gave no
//! description: `cat README.md | head; git log` reads `Read README.md, show
//! the git log`. For an unfamiliar program, name it without its arguments.

/// The label of `command`, or `None` when there is no recognizable program.
pub fn describe(command: &str) -> Option<String> {
    // A heredoc's text is the command's input, not more commands.
    let command = command.split("<<").next().unwrap_or_default().replace('\n', ";");
    let mut actions: Vec<Action> = Vec::new();
    let commands = segments(&command, false);
    for words in &commands {
        let Some(action) = action(words) else { continue };
        if actions.contains(&action) {
            continue;
        }
        match actions.iter_mut().find(|a| a.verb == action.verb && a.merges && action.merges) {
            Some(same) => {
                for object in action.objects {
                    if !same.objects.contains(&object) {
                        same.objects.push(object);
                    }
                }
            }
            None => actions.push(action),
        }
    }
    if actions.is_empty() {
        // Name what the command is about, not the `sleep` or the test beside it.
        let programs: Vec<String> = commands.iter().filter_map(|words| words.first()).map(|w| base(w)).collect();
        let program = programs
            .iter()
            .find(|p| !quiet(p))
            .or_else(|| programs.iter().find(|p| matches!(p.as_str(), "echo" | "printf")))
            .or(programs.first())?;
        if matches!(program.as_str(), "echo" | "printf") {
            return Some("Print text".to_string());
        }
        // Keep shell syntax and inline code out of the title.
        return program
            .chars()
            .all(|c| c.is_alphanumeric() || "._+-".contains(c))
            .then(|| format!("Run {}", clip(program, 40)));
    }
    let more = actions.len().saturating_sub(3);
    let mut parts: Vec<String> = actions.iter().take(3).map(Action::phrase).collect();
    if more > 0 {
        parts.push(format!("{more} more"));
    }
    let mut label = match parts.split_last() {
        Some((last, rest)) if more > 0 => format!("{} and {last}", rest.join(", ")),
        _ => parts.join(", "),
    };
    if let Some(first) = label.get(..1) {
        label = first.to_uppercase() + &label[1..];
    }
    Some(label)
}

#[derive(Debug, PartialEq)]
struct Action {
    verb: String,
    objects: Vec<String>,
    /// Actions of the same verb share one phrase: `read a and b`.
    merges: bool,
}

impl Action {
    fn new(verb: impl Into<String>, objects: Vec<String>) -> Self {
        Self { verb: verb.into(), objects, merges: true }
    }

    /// An action that reads alone, as `run the tests`.
    fn alone(verb: impl Into<String>) -> Self {
        Self { verb: verb.into(), objects: Vec::new(), merges: false }
    }

    fn phrase(&self) -> String {
        let objects = match self.objects.as_slice() {
            // Its files are only known when it runs: `rm "$f"`.
            [] if self.merges => "files".to_string(),
            [] => return self.verb.clone(),
            [one] => one.clone(),
            [first, second] => format!("{first} and {second}"),
            [first, second, rest @ ..] => format!("{first}, {second} and {} more", rest.len()),
        };
        format!("{} {objects}", self.verb)
    }
}

/// A single invocation whose output can be attributed to one program.
pub(super) fn single_command(line: &str) -> Option<Vec<String>> {
    if line.contains(['\n', '`']) || line.contains("$(") {
        return None;
    }
    segments(line, true).pop()
}

/// The simple commands of `line`, as words, without what only shapes another
/// command's output (`| head`), changes directory, or is an assignment.
fn segments(line: &str, single: bool) -> Vec<Vec<String>> {
    let mut segments = Vec::new();
    let mut words: Vec<String> = Vec::new();
    let mut word = String::new();
    let mut piped = false;
    let mut chars = line.chars().peekable();
    let mut end = |words: &mut Vec<String>, word: &mut String, piped: bool| {
        if !word.is_empty() {
            words.push(std::mem::take(word));
        }
        let simple = simple(std::mem::take(words));
        if !simple.is_empty() && !(piped && filter(&simple[0])) {
            segments.push(simple);
        }
    };
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                for c in chars.by_ref() {
                    if c == '\'' {
                        break;
                    }
                    word.push(c);
                }
                // An empty quoted word is a word still.
                word.push('\0');
            }
            '"' => {
                while let Some(c) = chars.next() {
                    match c {
                        '"' => break,
                        // In double quotes a backslash escapes only these.
                        '\\' if matches!(chars.peek(), Some('"' | '\\' | '$' | '`')) => word.extend(chars.next()),
                        c => word.push(c),
                    }
                }
                word.push('\0');
            }
            '\\' => word.extend(chars.next()),
            '$' if chars.peek() == Some(&'(') => {
                // A substitution stays one word, unread.
                let mut depth = 0;
                word.push('$');
                for c in chars.by_ref() {
                    word.push(c);
                    match c {
                        '(' => depth += 1,
                        ')' => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                        _ => {}
                    }
                }
            }
            // `2>&1`, `&>file`: a redirection, not a separator.
            '&' if word.ends_with(['>', '<']) || chars.peek() == Some(&'>') => word.push(c),
            ';' | '&' | '|' => {
                if single {
                    return Vec::new();
                }
                let pipe = c == '|' && chars.peek() != Some(&'|');
                if matches!(chars.peek(), Some('&' | '|')) && chars.peek() == Some(&c) {
                    chars.next();
                }
                end(&mut words, &mut word, piped);
                piped = pipe;
            }
            // Arithmetic, `for ((i = 0; i < 3; i++))`, runs nothing.
            '(' if word.is_empty() && chars.peek() == Some(&'(') => {
                let mut last = ' ';
                for c in chars.by_ref() {
                    if last == ')' && c == ')' {
                        break;
                    }
                    last = c;
                }
            }
            '(' | ')' | '{' | '}' if word.is_empty() => {}
            c if c.is_whitespace() => {
                if !word.is_empty() {
                    words.push(std::mem::take(&mut word));
                }
            }
            c => word.push(c),
        }
    }
    end(&mut words, &mut word, piped);
    segments
}

/// `words` without assignments, `sudo`/`env`/`time`, redirections and the
/// keywords before a command (`do`, `if`); empty for a `cd` and for the parts
/// of a loop or condition that run nothing (`for f in *`, `done`).
fn simple(words: Vec<String>) -> Vec<String> {
    let mut out = Vec::new();
    let mut words = words.into_iter().map(|w| w.replace('\0', "")).peekable();
    while let Some(w) = words.peek() {
        let assignment = w
            .split_once('=')
            .is_some_and(|(name, _)| !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'));
        if assignment
            || matches!(w.as_str(), "sudo" | "env" | "time" | "nohup" | "exec" | "command")
            || matches!(w.as_str(), "do" | "then" | "else" | "elif" | "if" | "while" | "until" | "!")
        {
            words.next();
        } else {
            break;
        }
    }
    while let Some(w) = words.next() {
        let redirect = w.trim_start_matches(|c: char| c.is_ascii_digit() || c == '&');
        if let Some(rest) = redirect.strip_prefix(['>', '<']) {
            let rest = rest.trim_start_matches(['>', '<', '&']);
            if rest.is_empty() {
                words.next();
            }
            continue;
        }
        out.push(w);
    }
    let nothing = |w: &String| {
        matches!(w.as_str(), "cd" | "pushd" | "popd" | "set" | "export" | "source" | ".")
            || matches!(w.as_str(), "for" | "select" | "case" | "done" | "fi" | "esac")
    };
    if out.first().is_some_and(nothing) {
        return Vec::new();
    }
    out
}

/// A command that says little of what a script does.
fn quiet(program: &str) -> bool {
    matches!(program, "echo" | "printf" | "true" | "false" | "sleep" | "wait" | "clear")
        || matches!(program, "read" | "test" | "[" | "[[" | ":" | "break" | "continue" | "exit" | "return")
}

/// A command that only shapes what is piped into it.
fn filter(program: &str) -> bool {
    matches!(
        program,
        "head"
            | "tail"
            | "grep"
            | "rg"
            | "sort"
            | "uniq"
            | "wc"
            | "cut"
            | "tr"
            | "less"
            | "more"
            | "cat"
            | "tee"
            | "sed"
            | "awk"
            | "jq"
            | "column"
            | "xargs"
            | "fold"
            | "nl"
            | "fmt"
    )
}

/// The last part of a path, as a head shows it.
fn base(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    match trimmed.rsplit('/').next() {
        Some(name) if !name.is_empty() => name.to_string(),
        _ => path.to_string(),
    }
}

/// Words that are not options, `skip` of them first being the subcommands.
fn operands(words: &[String], skip: usize) -> Vec<&str> {
    words.iter().skip(1 + skip).map(String::as_str).filter(|w| !w.starts_with('-')).collect()
}

/// The alternatives of a search pattern, quoted and without regex syntax:
/// `^fn fact\b\|on_click(` is `"fn fact"` and `"on_click"`.
fn alternatives(pattern: &str) -> Vec<String> {
    let mut found = Vec::new();
    for alternative in pattern.split("\\|").flat_map(|a| a.split('|')) {
        let plain = alternative
            .replace("\\b", "")
            .replace("\\s+", " ")
            .replace("\\s*", " ")
            .replace(".*", " ")
            .replace(['^', '$', '\\', '(', ')', '[', ']', '?', '+', '*'], "");
        let plain = plain.split_whitespace().collect::<Vec<_>>().join(" ");
        let quoted = format!("\"{}\"", clip(&plain, 30));
        if !plain.is_empty() && !found.contains(&quoted) {
            found.push(quoted);
        }
    }
    if found.is_empty() {
        found.push(format!("\"{}\"", clip(pattern, 30)));
    }
    found
}

/// Shortens `text` to `max` characters with an ellipsis.
fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut clipped: String = text.chars().take(max - 1).collect();
    clipped.push('…');
    clipped
}

fn action(words: &[String]) -> Option<Action> {
    let program = base(words.first()?);
    let files = |skip: usize| -> Vec<String> {
        operands(words, skip).into_iter().filter(|w| !w.starts_with('$')).map(base).collect()
    };
    Some(match program.as_str() {
        "cat" | "bat" | "less" | "more" | "head" | "tail" | "nl" | "xxd" | "hexdump" | "file" | "stat" => {
            let mut files = files(0);
            // `head -50 f`, `tail -n 20 f`: the count is not a file.
            files.retain(|f| f.parse::<u64>().is_err());
            if files.is_empty() && !operands(words, 0).iter().any(|w| w.starts_with('$')) {
                return None;
            }
            Action::new("read", files)
        }
        "sed" => {
            // `sed -n 1,80p file` reads; any other sed edits.
            let printing = words.iter().any(|w| w == "-n");
            let edit = words.iter().any(|w| w == "-i" || w.starts_with("-i"));
            let mut ops = operands(words, 0);
            if !ops.is_empty() && !words.iter().any(|w| w == "-e") {
                ops.remove(0);
            }
            if ops.is_empty() {
                return None;
            }
            let files: Vec<String> = ops.into_iter().filter(|w| !w.starts_with('$')).map(base).collect();
            if edit {
                Action::new("edit", files)
            } else if printing {
                Action::new("read", files)
            } else {
                Action::new("transform", files)
            }
        }
        "ls" | "tree" | "eza" | "exa" => {
            let dirs = files(0);
            if dirs.is_empty() { Action::alone("list files") } else { Action::new("list", dirs) }
        }
        "find" | "fd" => {
            let name = words.windows(2).find(|w| matches!(w[0].as_str(), "-name" | "-iname")).map(|w| w[1].clone());
            match name {
                Some(name) => Action::new("find", vec![clip(&name, 30)]),
                None => Action::alone("find files"),
            }
        }
        "rg" if words.iter().any(|w| w == "--files") => Action::alone("list files"),
        "grep" | "rg" | "ag" | "ack" | "git-grep" => {
            // The pattern follows `-e`, or is the first operand.
            let pattern = match words.iter().position(|w| w == "-e") {
                Some(at) => words.get(at + 1)?.as_str(),
                None => operands(words, 0).into_iter().next()?,
            };
            Action::new("search for", alternatives(pattern))
        }
        "wc" => Action::new("count lines in", files(0)),
        "du" | "df" => Action::alone("check disk usage"),
        "git" => git(words)?,
        "gh" => {
            let ops = operands(words, 0);
            match ops.as_slice() {
                [noun, verb, ..] => Action::new("GitHub", vec![format!("{noun} {verb}")]),
                [noun] => Action::new("GitHub", vec![noun.to_string()]),
                [] => return None,
            }
        }
        "cargo" => match operands(words, 0).first().copied()? {
            "build" | "b" => Action::alone("build the project"),
            "check" | "c" => Action::alone("check the project for errors"),
            "test" | "t" | "nextest" => Action::alone("run the tests"),
            "clippy" => Action::alone("lint"),
            "fmt" if words.iter().any(|w| w == "--check") => Action::alone("check formatting"),
            "fmt" => Action::alone("format the code"),
            "run" | "r" => Action::alone("run the program"),
            "add" => Action::new("add crate", files(1)),
            "update" => Action::alone("update dependencies"),
            "doc" => Action::alone("build the docs"),
            other => Action::new("cargo", vec![other.to_string()]),
        },
        "npm" | "pnpm" | "yarn" | "bun" => {
            let ops = operands(words, 0);
            match ops.as_slice() {
                [] if program == "yarn" => Action::alone("install dependencies"),
                ["install" | "i" | "ci" | "add"] => Action::alone("install dependencies"),
                ["install" | "i" | "add", rest @ ..] => {
                    Action::new("install", rest.iter().map(|s| s.to_string()).collect())
                }
                ["test" | "t", ..] => Action::alone("run the tests"),
                ["run", script, ..] | [script, ..] => match *script {
                    "build" => Action::alone("build"),
                    "test" => Action::alone("run the tests"),
                    "lint" => Action::alone("lint"),
                    "dev" | "start" | "serve" => Action::alone("start the dev server"),
                    "x" | "exec" | "dlx" => return None,
                    other => Action::new("run script", vec![other.to_string()]),
                },
                [] => return None,
            }
        }
        "npx" | "bunx" => Action::new("run", vec![operands(words, 0).first()?.to_string()]),
        "make" | "just" | "task" => match operands(words, 0).first() {
            Some(target) if *target == "test" => Action::alone("run the tests"),
            Some(target) => Action::new("make", vec![target.to_string()]),
            None => Action::alone("build"),
        },
        "go" => match operands(words, 0).first().copied()? {
            "build" => Action::alone("build"),
            "test" => Action::alone("run the tests"),
            "vet" => Action::alone("lint"),
            "run" => Action::alone("run the program"),
            "mod" => Action::alone("update modules"),
            other => Action::new("go", vec![other.to_string()]),
        },
        "pytest" | "jest" | "vitest" | "rspec" | "mocha" => Action::alone("run the tests"),
        "python" | "python3" | "node" | "ruby" | "deno" | "perl" => {
            if words.iter().any(|w| matches!(w.as_str(), "-c" | "-e" | "--eval")) {
                return Some(Action::alone(script_verb(&program)));
            }
            if words.iter().any(|w| w == "-m") {
                let module = words.iter().skip_while(|w| *w != "-m").nth(1)?;
                if module == "pytest" {
                    return Some(Action::alone("run the tests"));
                }
                return Some(Action::new("run", vec![module.clone()]));
            }
            match operands(words, 0).first() {
                Some(&"-") | None => Action::alone(script_verb(&program)),
                Some(script) => Action::new("run", vec![base(script)]),
            }
        }
        "bash" | "sh" | "zsh" => match words.iter().position(|w| w.starts_with('-') && w.contains('c')) {
            // `bash -lc "…"`: what runs inside.
            Some(at) => {
                return words.get(at + 1).and_then(|inner| describe(inner)).map(|l| Action::alone(lowercase_first(&l)));
            }
            None => Action::new("run", vec![base(operands(words, 0).first()?)]),
        },
        "mkdir" => Action::new("create", files(0)),
        "touch" => Action::new("create", files(0)),
        "rm" | "rmdir" | "unlink" => Action::new("delete", files(0)),
        "mv" => Action::new("move", files(0)),
        "cp" | "rsync" => Action::new("copy", files(0)),
        "chmod" | "chown" => Action::new("change permissions of", files(0).into_iter().skip(1).collect()),
        "ln" => Action::new("link", files(0)),
        "tar" | "unzip" | "zip" | "gzip" | "gunzip" => Action::new("unpack", files(0)),
        "curl" | "wget" | "http" => {
            let url = operands(words, 0).into_iter().find(|w| w.contains("://") || w.contains('.'))?;
            let host = url.split("://").last().unwrap_or(url).split('/').next().unwrap_or(url);
            Action::new("fetch", vec![host.to_string()])
        }
        "docker" | "podman" => {
            let ops = operands(words, 0);
            match ops.as_slice() {
                ["compose", verb, ..] => Action::new("docker compose", vec![verb.to_string()]),
                [verb, ..] => Action::new("docker", vec![verb.to_string()]),
                [] => return None,
            }
        }
        "kubectl" | "rkc" | "rkubectl" => {
            let ops = operands(words, 0);
            if ops.is_empty() {
                return None;
            }
            Action::new("kubectl", vec![ops.iter().take(2).copied().collect::<Vec<_>>().join(" ")])
        }
        "ps" | "pgrep" | "top" | "htop" => Action::alone("check processes"),
        "kill" | "pkill" | "killall" => Action::alone("stop processes"),
        "which" | "type" | "whereis" => Action::new("locate", files(0)),
        "diff" | "cmp" => Action::new("compare", files(0)),
        program if quiet(program) => return None,
        "pwd" => Action::alone("show the working directory"),
        "env" | "printenv" => Action::alone("show the environment"),
        "uname" | "sw_vers" | "hostname" | "whoami" | "id" => Action::alone("check the system"),
        "apt" | "apt-get" | "brew" | "pip" | "pip3" | "uv" => match operands(words, 0).as_slice() {
            ["install" | "add", rest @ ..] if !rest.is_empty() => {
                Action::new("install", rest.iter().map(|s| s.to_string()).collect())
            }
            ["run", rest @ ..] if !rest.is_empty() => Action::new("run", vec![base(rest[0])]),
            _ => Action::alone("manage packages"),
        },
        _ => return None,
    })
}

fn script_verb(program: &str) -> &'static str {
    match program {
        "python" | "python3" => "run a Python script",
        "node" | "deno" => "run a JavaScript script",
        "ruby" => "run a Ruby script",
        _ => "run a script",
    }
}

fn lowercase_first(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_lowercase().chain(chars).collect(),
        None => String::new(),
    }
}

fn git(words: &[String]) -> Option<Action> {
    // Options before the subcommand: `git -C dir log`.
    let mut rest = words.iter().skip(1).peekable();
    while let Some(w) = rest.peek() {
        if w.starts_with('-') {
            let takes = matches!(w.as_str(), "-C" | "-c" | "--git-dir" | "--work-tree");
            rest.next();
            if takes {
                rest.next();
            }
        } else {
            break;
        }
    }
    let sub = rest.next()?.as_str();
    let args: Vec<&str> = rest.map(String::as_str).filter(|w| !w.starts_with('-')).collect();
    Some(match sub {
        "status" => Action::alone("check git status"),
        "log" | "shortlog" | "reflog" => Action::alone("show the git log"),
        "show" => Action::alone("show a commit"),
        "diff" => Action::alone("show the diff"),
        "blame" => Action::new("blame", args.iter().map(|a| base(a)).collect()),
        "add" => Action::alone("stage changes"),
        "commit" => Action::alone("commit"),
        "push" => Action::alone("push"),
        "pull" => Action::alone("pull"),
        "fetch" => Action::alone("fetch from the remote"),
        "checkout" | "switch" => match args.first() {
            Some(branch) => Action::new("switch to", vec![branch.to_string()]),
            None => Action::alone("switch branch"),
        },
        "branch" => Action::alone("list branches"),
        "merge" => Action::alone("merge"),
        "rebase" => Action::alone("rebase"),
        "stash" => Action::alone("stash changes"),
        "worktree" => Action::alone("manage worktrees"),
        "remote" => Action::alone("check remotes"),
        "reset" => Action::alone("reset"),
        "restore" => Action::alone("restore files"),
        "rm" => Action::new("delete", args.iter().map(|a| base(a)).collect()),
        "mv" => Action::new("move", args.iter().map(|a| base(a)).collect()),
        "grep" => Action::new("search for", alternatives(args.first()?)),
        "ls-files" => Action::alone("list tracked files"),
        "tag" => Action::alone("manage tags"),
        "clone" => Action::alone("clone a repository"),
        "cherry-pick" => Action::alone("cherry-pick"),
        "rev-parse" => Action::alone("check git refs"),
        other => Action::new("git", vec![other.to_string()]),
    })
}

#[cfg(test)]
mod tests {
    use super::describe;

    #[test]
    fn known_commands_read_in_plain_words() {
        let cases = [
            ("ls", "List files"),
            ("rg --files src", "List files"),
            ("cargo fmt --check", "Check formatting"),
            ("cargo check", "Check the project for errors"),
            ("python3 -c 'print(42)'", "Run a Python script"),
            ("./scripts/release.sh --dry-run", "Run release.sh"),
            ("frobnicate --all", "Run frobnicate"),
            ("echo hi", "Print text"),
            ("cat README.md | head -150; cat Cargo.toml", "Read README.md and Cargo.toml"),
            (
                "cd /w && cat README.md | head -150; cat Cargo.toml; find src -type f | head -80; git log --oneline | head -10",
                "Read README.md and Cargo.toml, find files, show the git log",
            ),
            ("sed -n 1,80p src/update.rs; sed -n 180,320p src/update.rs", "Read update.rs"),
            (
                "grep -rn \"fn intent\\|fn target\" src --include=*.rs | head",
                "Search for \"fn intent\" and \"fn target\"",
            ),
            (
                "grep -n \"^fn fact\\b\" a.rs; grep -n \"on_click(\\|Msg::Auto\" b.rs",
                "Search for \"fn fact\", \"on_click\" and 1 more",
            ),
            (
                "cargo fmt && git add -A && git commit -qm x && git push",
                "Format the code, stage changes, commit and 1 more",
            ),
            ("cargo test 2>&1 | grep -E \"test result\"", "Run the tests"),
            ("cargo fmt && cargo test && cargo clippy --all-targets", "Format the code, run the tests, lint"),
            ("git -C /w status --short", "Check git status"),
            ("git worktree add -b x .claude/worktrees/x HEAD && cd .claude/worktrees/x", "Manage worktrees"),
            ("python3 - <<'EOF'\nimport re\nEOF", "Run a Python script"),
            ("bash -lc \"npm run build\"", "Build"),
            ("FOO=1 sudo rm -rf build dist", "Delete build and dist"),
            ("curl -s https://example.com/api | jq .", "Fetch example.com"),
            ("head -50 a b c d", "Read a, b and 2 more"),
        ];
        for (command, label) in cases {
            assert_eq!(describe(command).as_deref(), Some(label), "{command}");
        }
    }

    #[test]
    fn loops_and_conditions_read_as_what_they_run() {
        let cases = [
            (r#"for i in $(seq 1 14); do echo "step $i"; sleep 1; done"#, "Print text"),
            ("for t in a b; do cargo test --test $t; done", "Run the tests"),
            ("for f in *.rs; do\n  rm \"$f\"\ndone", "Delete files"),
            ("for f in a b; do cat $f; done | head", "Read files"),
            ("for f in a b; do sed -n 1,5p $f; done", "Read files"),
            ("for ((i = 0; i < 3; i++)); do frobnicate $i; done", "Run frobnicate"),
            ("while true; do git status; sleep 5; done", "Check git status"),
            ("until curl -s localhost.test; do sleep 1; done", "Fetch localhost.test"),
            ("ls | while read -r f; do wc -l \"$f\"; done", "List files, count lines in files"),
            ("if [ -f Cargo.toml ]; then cargo build; else make; fi", "Build the project, build"),
            ("if ! git diff --quiet; then git commit -am x; fi", "Show the diff, commit"),
            ("sleep 5", "Run sleep"),
            ("echo done", "Print text"),
        ];
        for (command, label) in cases {
            assert_eq!(describe(command).as_deref(), Some(label), "{command}");
        }
    }

    #[test]
    fn missing_programs_have_no_label() {
        for command in ["", "cd /tmp", "$COMMAND --all", "for f in a b; do", "[ -f a ]"] {
            assert_eq!(describe(command), None, "{command}");
        }
    }
}
