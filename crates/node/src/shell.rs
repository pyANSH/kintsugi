//! What a shell command does, as far as the hooks have to know: whether it changes anything, and whether it repeats another.
//!
//! What ran before can come back in other words: in a chain, in a loop, with other quotes, by another path. So commands
//! are taken apart, and compared piece by piece. That needs no perfect shell. A command that is misread here is asked
//! about once too often, or runs as if nobody had looked.
use std::mem::take;

/// Commands that may run any number of times, so they are neither journalled nor held back.
#[rustfmt::skip]
const HARMLESS: [&str; 63] = [
    "basename", "cat", "cd", "cmp", "cut", "date", "df", "diff", "dirname", "du", "echo", "egrep", "false", "fgrep",
    "file", "grep", "head", "jq", "ls", "md5sum", "printf", "ps", "pwd", "readlink", "realpath", "rg", "sha256sum",
    "sleep", "stat", "tail", "test", "[", "tr", "tree", "true", "type", "uname", "uniq", "wc", "which", "whoami",
    "git status", "git diff", "git log", "git show", "git blame", "git rev-parse", "git ls-files", "git describe",
    "cargo build", "cargo check", "cargo clippy", "cargo test", "cargo tree", "go build", "go test", "go vet",
    "npm test", "npm run build", "npm run lint", "npm run test", "pytest", "tsc",
];

/// Options that make a command from the list above write a file, change something or start another program: single
/// letters, the letters whose argument may follow at once, and the beginnings of words. `uniq` does it without an option,
/// since its second file is the output, and `date` with a time.
#[rustfmt::skip]
const HARMFUL: [(&str, &str, &str, &[&str]); 10] = [
    ("git", "", "", &["--ou", "--ext-", "--textc"]),
    ("tree", "oR", "", &["--output"]),
    ("rg", "", "", &["--pre", "--hostname-bin"]),
    ("date", "s", "dfrI", &["--s"]),
    ("file", "C", "efFmP", &["--co"]),
    ("cargo", "", "", &["--fix", "--config", "--target-dir", "--artifact-dir", "--out-dir", "--logfile"]),
    ("go", "", "", &[
        "-exec", "-toolexec", "-vettool", "-fix", "-ldflags", "-gccgoflags", "-o", "-trace", "-coverprofile", "-cpuprofile",
        "-memprofile", "-blockprofile", "-mutexprofile",
    ]),
    ("npm", "", "", &["--fix", "--script-shell", "--node-options"]),
    ("pytest", "p", "ckmnorW", &["--basetemp", "--junit", "--pastebin", "--log-file", "--debug"]),
    ("tsc", "", "", &["--out", "--generate"]),
];

/// They change something, but no more when they run again. So they are journalled, and held back if a whole call is only
/// that. In a longer one they are no reason to ask: `git add -A` stands before every commit.
const PREPARING: [&str; 8] =
    ["git add", "git fetch", "mkdir", "touch", "chmod", "npm ci", "npm install", "pip install"];

const SEPARATORS: [char; 4] = ['|', ';', '&', '\n'];

/// Whether a command that starts like one of [`HARMLESS`] is not.
fn is_harmful(part: &str) -> bool {
    let part = part.replace(['"', '\'', '\\'], "");
    let mut words = part.split_whitespace();
    let program = words.next().unwrap_or_default();
    if program == "uniq" {
        return words.filter(|word| *word == "-" || !word.starts_with('-')).count() > 1;
    }
    let Some((_, letters, with_argument, options)) = HARMFUL.iter().find(|(name, ..)| *name == program) else {
        return false;
    };
    words.any(|word| {
        // `tree -ao f` is `tree -a -o f`, but `date -Is` has no `-s` in it.
        let joined = word.strip_prefix('-').unwrap_or_default();
        let joined = joined.split_inclusive(|c| with_argument.contains(c)).next().unwrap_or_default();
        let is_time = program == "date" && word.len() >= 8 && word.bytes().all(|b| b.is_ascii_digit() || b == b'.');
        // Go takes its options with one dash or two.
        let same = |word: &str| options.iter().any(|option| word.starts_with(option));
        joined.contains(|c| letters.contains(c)) && !joined.starts_with('-')
            || is_time
            || same(word)
            || word.strip_prefix('-').is_some_and(same)
    })
}

/// The command without this redirection. `>/dev/nullx` is another one.
fn without(command: &str, redirection: &str) -> String {
    let mut parts = command.split(redirection);
    let mut rest = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        let ends = part.chars().next().is_none_or(|c| c.is_whitespace() || SEPARATORS.contains(&c));
        rest.push_str(if ends { " " } else { redirection });
        rest.push_str(part);
    }
    rest
}

/// Whether a shell command changes nothing, or nothing that matters when it runs again. A command that this does not
/// understand is not harmless. It splits at every separator, even at those in quotes: then a word is taken for a
/// command that is none, which can only make a harmless command look like another.
pub fn is_harmless(command: &str, repeatable: &[String]) -> bool {
    let nowhere = ["2>&1", "2>/dev/null", ">/dev/null"];
    let command = nowhere.iter().fold(command.to_owned(), |command, redirection| without(&command, redirection));
    if command.contains(['>', '`']) || command.contains("$(") || command.contains("<(") {
        return false;
    }
    let mut parts = command.split(SEPARATORS).map(str::trim).filter(|part| !part.is_empty()).peekable();
    parts.peek().is_some()
        && parts.all(|part| {
            repeatable.iter().any(|known| begins_with(part, known))
                || HARMLESS.iter().any(|known| begins_with(part, known)) && !is_harmful(part)
        })
}

/// `make tests` does not begin with `make test`.
fn begins_with(command: &str, known: &str) -> bool {
    command.strip_prefix(known).is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
}

/// Stands in a word for what only the shell knows, such as `$x`. No command can have this character.
const ANY: char = '\0';
/// Between two words.
const GAP: &str = "\u{1}";
/// Of commands in commands, such as `$(..)`. Whoever writes more of them into each other is not understood.
const MAX_DEPTH: usize = 8;
const MAX_SCRIPT: usize = 100_000;
/// Words before a command that do not make it another one, and how many go with them.
#[rustfmt::skip]
const BEFORE: [(&str, usize); 20] = [
    ("if", 1), ("then", 1), ("elif", 1), ("else", 1), ("fi", 1), ("while", 1), ("until", 1), ("do", 1), ("done", 1),
    ("esac", 1), ("!", 1), ("{", 1), ("}", 1), ("time", 1), ("env", 1), ("exec", 1), ("command", 1), ("nohup", 1),
    ("sudo", 1), ("timeout", 2),
];
/// Not commands, or without an effect outside the shell.
#[rustfmt::skip]
const INSIDE: [&str; 18] = [
    "for", "select", "case", "function", ":", "[[", "break", "continue", "declare", "exit", "export", "local", "read",
    "return", "set", "shift", "unset", "wait",
];
const SHELLS: [&str; 4] = ["bash", "sh", "zsh", "dash"];

/// One command of a script, without those around it.
#[derive(Clone, Debug)]
pub struct Part {
    /// As it was written.
    pub text: String,
    /// The program without its folder, the arguments without quotes, and the input.
    what: String,
    /// The files that it writes.
    outputs: String,
    /// It changes nothing but those files, or only prepares something.
    is_harmless: bool,
}

impl Part {
    pub fn has_effect(&self) -> bool {
        !self.is_harmless || !self.outputs.is_empty()
    }

    /// Whether it stands for more than one action, as in a loop.
    pub fn is_open(&self) -> bool {
        self.what.contains(ANY)
    }

    pub fn is_same(&self, other: &Part) -> bool {
        self.compare(other, |a, b| a == b)
    }

    /// Whether both can stand for the same action.
    pub fn is_like(&self, other: &Part) -> bool {
        self.compare(other, |a, b| fits(a, b) || fits(b, a))
    }

    /// Where the output goes matters only if nothing else does.
    fn compare(&self, other: &Part, same: impl Fn(&str, &str) -> bool) -> bool {
        same(&self.what, &other.what) && (!self.is_harmless || same(&self.outputs, &other.outputs))
    }
}

/// Whether `text` can be what `pattern` stands for.
fn fits(pattern: &str, text: &str) -> bool {
    let mut pieces = pattern.split(ANY);
    let Some(mut rest) = text.strip_prefix(pieces.next().unwrap_or_default()) else { return false };
    let Some(last) = pieces.next_back() else { return rest.is_empty() };
    for piece in pieces {
        let Some(at) = rest.find(piece) else { return false };
        rest = &rest[at + piece.len()..];
    }
    rest.ends_with(last)
}

/// The commands of a script, also those in loops, in subshells and in `$(..)`.
pub fn parts(script: &str, repeatable: &[String]) -> Vec<Part> {
    let script = &script[..script.floor_char_boundary(MAX_SCRIPT)];
    let mut parts = Vec::new();
    Reader::new(script, 0, repeatable, &mut parts).read();
    parts
}

struct Reader<'a> {
    script: &'a str,
    /// Where it is, and where the present command began.
    at: usize,
    begun: usize,
    depth: usize,
    /// `(` that are not closed yet.
    open: usize,
    /// The word that is being read. It can be there and empty, as `''` is.
    word: Option<String>,
    words: Vec<String>,
    inputs: Vec<String>,
    outputs: Vec<String>,
    /// The last lines of the texts that begin after this line, as `EOF` in `<<EOF`.
    awaited: Vec<String>,
    repeatable: &'a [String],
    parts: &'a mut Vec<Part>,
}

impl<'a> Reader<'a> {
    fn new(script: &'a str, depth: usize, repeatable: &'a [String], parts: &'a mut Vec<Part>) -> Reader<'a> {
        Reader {
            script,
            at: 0,
            begun: 0,
            depth,
            open: 0,
            word: None,
            words: Vec::new(),
            inputs: Vec::new(),
            outputs: Vec::new(),
            awaited: Vec::new(),
            repeatable,
            parts,
        }
    }

    /// Up to the end, or to a `)` that closes nothing.
    fn read(&mut self) {
        while let Some(c) = self.peek() {
            if self.read_into_word() {
                continue;
            }
            let end = self.at;
            self.at += c.len_utf8();
            match c {
                ' ' | '\t' | '\r' => self.end_word(),
                '#' => self.at = self.script[end..].find('\n').map_or(self.script.len(), |n| end + n),
                '<' | '>' => self.redirect(c),
                '&' if self.peek() == Some('>') => {
                    self.end_word();
                    self.at += 1;
                    self.redirect('>');
                }
                ')' if self.open == 0 && self.depth > 0 => return self.end_command(end),
                // Numbers, as in `((n++))`.
                '(' if self.peek() == Some('(') && self.script[self.at..].contains("))") => drop(self.until("))")),
                _ => {
                    match c {
                        '(' => self.open += 1,
                        ')' => self.open = self.open.saturating_sub(1),
                        '\n' => self.read_awaited(),
                        _ => {}
                    }
                    self.end_command(end);
                }
            }
        }
        self.end_command(self.at);
    }

    fn peek(&self) -> Option<char> {
        self.script[self.at..].chars().next()
    }

    fn next(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.at += c.len_utf8();
        Some(c)
    }

    /// What comes before the next `end`, or the rest. It goes on after that.
    fn until(&mut self, end: &str) -> &'a str {
        let (inner, rest) = self.script[self.at..].split_once(end).unwrap_or((&self.script[self.at..], ""));
        self.at = self.script.len() - rest.len();
        inner
    }

    fn add(&mut self, c: char) {
        self.word.get_or_insert_default().push(c);
    }

    /// Reads a character that belongs to a word, with all that comes with a quote or a `$`. `false`: the next one belongs to
    /// none.
    fn read_into_word(&mut self) -> bool {
        match self.peek() {
            None | Some(' ' | '\t' | '\r' | '\n' | ';' | '&' | '|' | '(' | ')' | '<' | '>') => return false,
            Some('#') if self.word.is_none() => return false,
            _ => {}
        }
        match self.next() {
            Some('\\') => match self.next() {
                Some('\n') | None => {}
                Some(c) => self.add(c),
            },
            Some('\'') => {
                let text = self.until("'");
                self.word.get_or_insert_default().push_str(text);
            }
            Some('"') => {
                self.word.get_or_insert_default();
                while let Some(c) = self.next().filter(|c| *c != '"') {
                    match c {
                        '\\' => match self.next() {
                            Some('\n') | None => {}
                            Some(c @ ('$' | '`' | '"' | '\\')) => self.add(c),
                            Some(c) => {
                                self.add('\\');
                                self.add(c);
                            }
                        },
                        c => self.add_or_expand(c),
                    }
                }
            }
            Some(c) => self.add_or_expand(c),
            None => {}
        }
        true
    }

    /// `c` was read, outside of `'..'`.
    fn add_or_expand(&mut self, c: char) {
        match (c, self.peek()) {
            ('`', _) => {
                let inner = self.until("`");
                self.read_inner(inner);
            }
            ('$', Some('(')) if self.script[self.at..].starts_with("((") => drop(self.until("))")),
            ('$', Some('(')) => {
                self.at += 1;
                // A commit message often comes as `$(cat <<'EOF' ..)`. That is a text, and not just any.
                let before = self.parts.len();
                let inner = &self.script[self.at..];
                self.at += self.read_inner(inner);
                if let [only] = &self.parts[before..] {
                    if let Some(text) = only.what.strip_prefix("cat").and_then(|rest| rest.strip_prefix(GAP)) {
                        if only.text.contains("<<") {
                            let text = text.to_owned();
                            return self.word.get_or_insert_default().push_str(&text);
                        }
                    }
                }
            }
            ('$', Some('{')) => drop(self.until("}")),
            ('$', Some('a'..='z' | 'A'..='Z' | '_')) => {
                while self.peek().is_some_and(|c| c.is_ascii_alphanumeric() || c == '_') {
                    self.at += 1;
                }
            }
            ('$', Some('0'..='9' | '?' | '$' | '!' | '#' | '@' | '*' | '-')) => self.at += 1,
            // `$'..'` is `'..'` with escapes.
            ('$', Some('\'')) => return,
            _ => return self.add(c),
        }
        self.add(ANY);
    }

    /// The commands of a script in this one. Returns how far it went.
    fn read_inner(&mut self, script: &str) -> usize {
        if self.depth == MAX_DEPTH {
            return script.len();
        }
        let mut inner = Reader::new(script, self.depth + 1, self.repeatable, self.parts);
        inner.read();
        inner.at
    }

    /// `<` or `>` was read, and what it begins is not a part of the arguments.
    fn redirect(&mut self, first: char) {
        // The 2 in `2>x` is none either.
        self.word.take_if(|word| !word.is_empty() && word.bytes().all(|b| b.is_ascii_digit()));
        self.end_word();
        let mut operator = String::from(first);
        while let Some(c) = self.peek().filter(|c| "<>&|".contains(*c)) {
            operator.push(c);
            self.at += 1;
        }
        if operator.len() == 1 && self.peek() == Some('(') {
            self.at += 1;
            let inner = &self.script[self.at..];
            self.at += self.read_inner(inner);
            return self.words.push(ANY.to_string());
        }
        if operator == "<<" && self.peek() == Some('-') {
            self.at += 1;
        }
        while matches!(self.peek(), Some(' ' | '\t')) {
            self.at += 1;
        }
        while self.read_into_word() {}
        let target = self.word.take().unwrap_or_default();
        match operator.as_str() {
            "<<" => self.awaited.push(target),
            "<<<" => self.inputs.push(target),
            // To another stream, or to none.
            ">&" | "<&" if target == "-" || target.bytes().all(|b| b.is_ascii_digit()) => {}
            _ if target.starts_with("/dev/") => {}
            "<" | "<>" => self.inputs.push(target),
            _ => self.outputs.push(target),
        }
    }

    fn read_awaited(&mut self) {
        for last in take(&mut self.awaited) {
            let mut text = String::new();
            while self.at < self.script.len() {
                let line = self.until("\n");
                if line.trim_start_matches('\t') == last {
                    break;
                }
                text.push_str(line);
                text.push('\n');
            }
            self.inputs.push(text);
        }
    }

    fn end_word(&mut self) {
        self.words.extend(self.word.take());
    }

    /// The present command ended at `end`, and the next begins here.
    fn end_command(&mut self, end: usize) {
        self.end_word();
        let text = self.script[self.begun..end].trim();
        self.begun = self.at;
        let (words, inputs, outputs) = (take(&mut self.words), take(&mut self.inputs), take(&mut self.outputs));
        let Some(words) = without_beginning(&words) else { return };
        let program = words[0].rsplit('/').next().unwrap_or_default();
        if SHELLS.contains(&program) {
            if let Some(at) = words.iter().position(|word| word.starts_with('-') && word.ends_with('c')) {
                if let Some(script) = words.get(at + 1) {
                    self.read_inner(script);
                }
                return;
            }
        }
        // What starts something that nobody knows cannot be compared.
        if program.is_empty() || program.contains(ANY) || INSIDE.contains(&program) {
            return;
        }
        // Without quotes, a separator in a word must not look like one between commands.
        let plain = words.join(" ").replace(['|', ';', '&', '\n', '>', '<', '`', '$'], "_");
        let arguments = words[1..].iter().map(|word| word.strip_prefix("./").unwrap_or(word));
        let what: Vec<&str> = [program].into_iter().chain(arguments).chain(inputs.iter().map(String::as_str)).collect();
        self.parts.push(Part {
            text: text.to_owned(),
            what: what.join(GAP),
            outputs: outputs.join(GAP),
            is_harmless: is_harmless(&plain, self.repeatable)
                || PREPARING.iter().any(|known| begins_with(&plain, known)),
        });
    }
}

/// Without `if`, `sudo`, `A=1` and the like. `None`: nothing is left.
fn without_beginning(words: &[String]) -> Option<&[String]> {
    let mut words = words;
    loop {
        let first = words.first()?;
        let is_assignment = first
            .split_once('=')
            .is_some_and(|(name, _)| !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'));
        let is_script = SHELLS.contains(&first.as_str()) && words.get(1).is_some_and(|word| !word.starts_with('-'));
        let known = BEFORE.iter().find(|(word, _)| word == first).map(|(_, count)| *count);
        match known.or((is_assignment || is_script).then_some(1)) {
            Some(count) => words = words.get(count..)?,
            None => return Some(words),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_is_harmless_only_if_all_of_it_is() {
        let extra = ["make test".to_owned()];
        for command in [
            "ls -la",
            "cat a.txt | grep x | wc -l",
            "cd sub && cargo test --workspace 2>&1 | tail -5",
            "make test",
            "git status\ngit diff",
            "ls nowhere 2>/dev/null || true",
            "cat f | uniq -c",
            "git log --oneline --stat",
            "date -d yesterday -Iseconds && date +%s",
            "tree -L 2 --noreport",
            "ls >/dev/null 2>&1; ls 2>/dev/null|wc -l",
            "rg -o x",
            "date -Is",
            "go test -count=1 -run TestOne ./...",
            "cargo test -p core -- --nocapture",
            "pytest -k send -x",
        ] {
            assert!(is_harmless(command, &extra), "{command}");
        }
        for command in [
            "",
            ";",
            "echo a >> log.txt",
            "ls; rm x",
            "ls\nrm x",
            "cat x | sh",
            "echo $(rm x)",
            "echo `rm x`",
            "diff <(rm x) y",
            "lsof",
            "make tests",
            "make",
            "git push",
            "A=1 rm x",
            "(rm x)",
            "cat x & rm y",
            "find . -delete",
            "cargo run",
            "git diff --output=patch.txt",
            "git log -p --output log.txt",
            "git show '--output=o.txt'",
            "git diff --ext-diff",
            "uniq f g",
            "uniq -c f g",
            "tree -o tree.txt .",
            "tree -ao tree.txt",
            "rg --pre ./send x .",
            "date -s 2020-01-01",
            "date --set=2020-01-01",
            "cargo clippy --fix",
            "echo a >/dev/nullx",
            "echo a 2>/dev/null/../x",
            "echo a 2>&1x",
            "uniq - out.txt",
            "cat a | uniq - out.txt",
            "tree -aR -L 1",
            "date -Rus 12:00",
            "date 010100002020",
            "file -bC -m magic",
            "git log --ext-d -p",
            "cargo test --config target.x.runner=./send",
            "cargo test '--config=target.x.runner=\"./send\"'",
            "go test -exec ./send ./...",
            "go test --exec=./send ./...",
            "go build -toolexec ./send",
            "go vet -vettool=./send",
            "go build -o /usr/bin/x .",
            "npm test --script-shell=./send",
            "pytest --basetemp=out",
            "pytest -xp send",
            "tsc --outDir out",
        ] {
            assert!(!is_harmless(command, &extra), "{command}");
        }
    }

    fn texts(script: &str) -> Vec<String> {
        parts(script, &[]).into_iter().map(|part| part.text).collect()
    }

    #[test]
    fn a_script_is_taken_apart() {
        assert_eq!(texts("./send 1 && ./send 2; ls -l | wc -l &"), ["./send 1", "./send 2", "ls -l", "wc -l"]);
        assert_eq!(texts("echo 'a; b' \"c | d\" e\\;f; g"), ["echo 'a; b' \"c | d\" e\\;f", "g"]);
        assert_eq!(texts("for n in 1 2; do ./send $n || exit 1; done"), ["do ./send $n"]);
        assert_eq!(texts("(cd a; make install) 2>&1"), ["cd a", "make install"]);
        // The inner ones come first, as they do in the shell.
        assert_eq!(
            texts("echo \"$(./send \"$(./next)\")\" `./last`"),
            ["./next", "./send \"$(./next)\"", "./last", "echo \"$(./send \"$(./next)\")\" `./last`"]
        );
        // What stands in a text is no command.
        assert_eq!(
            texts("cat <<'E' >x; ./send 1\n./send 2 $(\nE\n./send 3 # ./send 4\n"),
            ["cat <<'E' >x", "./send 1", "./send 3 # ./send 4"]
        );
        assert_eq!(texts("# nothing\nA=1; : \"$x\"; [[ -f a ]] && $program x; ((n++)); m=$((m + 1))"), [""; 0]);
        assert_eq!(texts("for ((i=0; i<3; i++)); do ./send $i; done"), ["do ./send $i"]);
    }

    /// Whether the guard takes one for a repetition of the other.
    fn is_like(new: &str, old: &str) -> bool {
        let old = parts(old, &[]);
        parts(new, &[]).iter().filter(|part| part.has_effect()).any(|part| old.iter().any(|old| part.is_like(old)))
    }

    #[test]
    fn a_command_is_known_again_in_other_words() {
        for words in [
            "./append line-1",
            "./append line-1 && ./append line-2",
            "cd /tmp && ./append  'line-1' 2>&1 | tail -3",
            "./append line-1; echo \"exit=$?\"",
            "./append line-1 >out.txt 2>/dev/null </dev/null",
            "./append line-1 &>out.txt",
            "/home/me/work/append \"line-1\"",
            "bash ./append line-1",
            "bash -c './append line-1; echo $?'",
            "if ! ./append line-1; then echo no; fi",
            "N=1 sudo timeout 5 ./append line-1",
            "echo \"$(./append line-1)\"",
            "(./append line-1) &",
            "./append \\\n  line-1  # the first",
            "for n in 1 2 3; do ./append line-$n; done",
            "for n in 1 2 3\ndo\n\t./append \"line-${n}\" || exit 1\ndone",
            "seq 3 | while read -r n; do ./append line-$((n)); done",
            "x=line-1; ./append \"$x\"",
        ] {
            assert!(is_like(words, "./append line-1"), "{words}");
            assert!(is_like("./append line-1", words), "{words}");
        }
        for other in [
            "./append line-2",
            "./append line-11",
            "./append",
            "./append line-1 line-2",
            "cat append line-1",
            "echo ./append line-1",
            "grep './append line-1' log.txt",
            "git commit -m './append line-1'",
            "for n in 1 2; do ./append row-$n; done",
            "cat >run.sh <<'E'\n./append line-1\nE",
            "$x line-1",
        ] {
            assert!(!is_like(other, "./append line-1"), "{other}");
        }
        // It is the file that matters if nothing else does.
        assert!(is_like("echo a >>log && echo b >>log", "echo a >>log"));
        assert!(!is_like("echo a >>log2", "echo a >>log"));
        assert!(!is_like("echo a", "echo a >>log"));
        // And the input.
        assert!(!is_like("sqlite3 x.db <b.sql", "sqlite3 x.db <a.sql"));
        assert!(!is_like("python3 - <<E\nprint(1)\nE", "python3 - <<E\nprint(2)\nE"));
        assert!(is_like("python3 - <<E\nprint(1)\nE\nls", "cd x; python3 - <<'X'\nprint(1)\nX"));
    }

    #[test]
    fn commits_differ_by_their_messages() {
        let commit = |message: &str| format!("git add -A && git commit -q -m \"$(cat <<'EOF'\n{message}\nEOF\n)\"");
        let without_add = |message: &str| commit(message).replace("git add -A && ", "");
        assert!(is_like(&commit("Don't (crash"), &without_add("Don't (crash")));
        assert!(!is_like(&commit("Don't crash"), &commit("Don't stop")));
        assert!(is_like("git commit -q -m \"$(./message)\"", &commit("Don't crash")));
    }

    /// A model can write anything, and a hook that dies takes the journal of the session with it.
    #[test]
    fn any_text_can_be_read() {
        let pieces = [
            "$(", ")", "(", "`", "'", "\"", "\\", "<<E", "E", "\n", "${", "}", "$((", "))", "<(", ">", "&", "|", ";",
            " ",
        ];
        let pieces: Vec<&str> =
            pieces.into_iter().chain(["$x", "ü", "#", "2>&1", "bash -c ", "do ", "a=", "x/", "-", "\0"]).collect();
        let mut random = 1_u64;
        for _ in 0..50_000 {
            let mut script = String::new();
            for _ in 0..12 {
                random = random.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
                script.push_str(pieces[(random >> 33) as usize % pieces.len()]);
            }
            let parts = parts(&script, &[]);
            parts.iter().for_each(|part| assert!(part.is_like(part), "{script:?}: {part:?}"));
        }
        for deep in ["$(", "`", "bash -c '", "(", "<(", "\"$(", "${"] {
            parts(&deep.repeat(MAX_SCRIPT), &[]);
        }
    }
}
