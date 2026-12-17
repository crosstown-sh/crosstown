//! Classification looks at argv only. It never runs a shell or a package script.
use std::path::Path;

use serde::{Deserialize, Serialize};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Class {
    #[default]
    Pass,
    Check,
    Test,
    Browser,
    Build,
}

impl Class {
    /// Opting a command class into automatic movement can require an
    /// operator declaration even when the worker can measure the tool.
    pub(crate) fn movement_tag(self) -> Option<&'static str> {
        match self {
            Self::Browser => Some("browser"),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Check => "check",
            Self::Test => "test",
            Self::Browser => "browser",
            Self::Build => "build",
        }
    }
}

#[derive(Debug, PartialEq)]
pub struct Classification {
    pub class: Class,
    pub reason: &'static str,
}

fn script(name: &str) -> Class {
    use Class::*;
    match name {
        "test" | "ci" => Test,
        s if s.starts_with("test:") => Test,
        "e2e" | "playwright" => Browser,
        "build" => Build,
        "lint" | "typecheck" => Check,
        _ => Pass,
    }
}

// Skip options with a separate value before looking for a subcommand. Never
// scan a command's payload for words such as 'build' or 'test'.
fn command<'a>(args: &'a [&str]) -> (&'a str, &'a [&'a str]) {
    let mut args = args;
    while let Some((&word, rest)) = args.split_first() {
        args = rest;
        if matches!(
            word,
            "-C" | "--dir"
                | "--cwd"
                | "-w"
                | "--workspace"
                | "--filter"
                | "-F"
                | "--prefix"
                | "--config"
                | "--color"
                | "--manifest-path"
                | "--sdk"
                | "--toolchain"
                | "-sdk"
                | "-toolchain"
                | "-p"
                | "--package"
        ) {
            args = args.get(1..).unwrap_or_default();
        } else if !word.starts_with(['-', '+']) {
            return (word, args);
        }
    }
    ("", &[])
}

// Inspect only the scheduling wrapper. Keep the original argv for execution.
fn payload<'a, 'b>(mut words: &'a [&'b str]) -> &'a [&'b str] {
    while let Some((&"nice", rest)) = words.split_first() {
        let rest = match rest {
            ["-n", n, tail @ ..] if n.parse::<i32>().is_ok() => tail,
            [flag, tail @ ..] if flag.strip_prefix("-n").is_some_and(|n| n.parse::<i32>().is_ok()) => tail,
            [flag, ..] if flag.starts_with('-') && *flag != "--" => return &[],
            _ => rest,
        };
        words = rest.strip_prefix(&["--"]).unwrap_or(rest);
    }
    words
}

fn compound(line: &str) -> bool {
    line.contains([';', '|', '&', '>', '<', '\n', '`', '$', '(', ')'])
}

pub(crate) fn explicit_tool(command: &[String]) -> Option<&str> {
    let first = command.first()?;
    if let [line] = command {
        let word = line.split_whitespace().next()?;
        if word != "nice" {
            return Some(word);
        }
        if compound(line) {
            return None;
        }
        return payload(&line.split_whitespace().collect::<Vec<_>>()).first().copied();
    }
    if first != "nice" {
        return Some(first);
    }
    payload(&command.iter().map(String::as_str).collect::<Vec<_>>()).first().copied()
}

pub fn classify(argv: &[&str]) -> Classification {
    classify_with(argv, &[])
}

pub fn classify_with(argv: &[&str], extra: &[String]) -> Classification {
    use Class::*;
    let pass = |reason| Classification { class: Pass, reason };
    let Some((&path, args)) = payload(argv).split_first() else { return pass("no tool") };
    let tool = Path::new(path).file_name().and_then(|n| n.to_str()).unwrap_or(path);
    let flags = args.iter().copied().take_while(|a| *a != "--");
    if flags.clone().any(|s| matches!(s, "--version" | "--help" | "-h" | "-V" | "-version")) {
        return pass("help or version query");
    }
    if flags.clone().any(|s| {
        matches!(s, "--watch" | "--watchAll" | "--watch-all" | "--ui" | "--continuous")
            || (s == "-w" && matches!(tool, "tsc" | "vitest"))
    }) {
        return pass("watch or interactive mode");
    }
    let (verb, rest) = command(args);
    if matches!(tool, "npx" | "xcrun")
        || (matches!(tool, "pnpm" | "yarn" | "bun") && matches!(verb, "exec" | "dlx" | "x"))
    {
        if verb.is_empty() {
            return pass("no wrapped tool");
        }
        let nested = if matches!(tool, "npx" | "xcrun") { &args[args.len() - rest.len() - 1..] } else { rest };
        return classify_with(nested, extra);
    }
    if matches!(tool, "npm" | "pnpm" | "yarn" | "bun") {
        let name = if matches!(verb, "run" | "run-script") {
            command(rest).0
        } else if tool == "npm" && verb == "ci" {
            return pass("npm ci installs dependencies");
        } else {
            verb
        };
        if matches!(name, "dev" | "start" | "watch") {
            return pass("long-running package script");
        }
        if matches!(name, "install" | "add" | "i") {
            return pass("dependency installation");
        }
        if !matches!(verb, "run" | "run-script") && matches!(name, "vitest" | "jest" | "tsc" | "playwright") {
            return classify(&args[args.len() - rest.len() - 1..]);
        }
        let class = script(name);
        if class == Pass {
            return pass("unrecognised package script");
        }
        return Classification { class, reason: "package script name" };
    }
    let class = match (tool, verb) {
        ("cargo", "test" | "bench") | ("go" | "swift" | "bazel", "test") => Test,
        ("cargo", "nextest") if matches!(command(rest).0, "run" | "r") => Test,
        ("cargo", "check" | "clippy" | "fmt") | ("go", "vet" | "fmt") => Check,
        ("cargo", "build" | "b" | "rustc") | ("go" | "swift" | "bazel", "build") => Build,
        ("cargo", "t") => Test,
        ("cargo", "c") => Check,
        ("xcodebuild", _)
            if flags
                .clone()
                .any(|a| matches!(a, "-list" | "-showBuildSettings" | "-showsdks" | "-showdestinations")) =>
        {
            Pass
        }
        ("xcodebuild", _) if flags.clone().any(|a| matches!(a, "test" | "test-without-building")) => Test,
        ("xcodebuild", _) => Build,
        ("tsc", _) if flags.clone().any(|a| matches!(a, "--noEmit" | "--noEmit=true")) => Check,
        ("tsc", _) => Build,
        ("vitest", "watch" | "dev") => Pass,
        ("jest" | "vitest" | "pytest", _) => Test,
        ("playwright", "test") => Browser,
        ("gradle" | "gradlew", _) => match verb.rsplit(':').next().unwrap_or("") {
            "test" => Test,
            "build" | "assemble" => Build,
            "check" | "lint" => Check,
            _ => Pass,
        },
        ("make", "test") => Test,
        ("make", "check" | "lint") => Check,
        ("make", "" | "all" | "build") => Build,
        (name, verb) if extra.iter().any(|t| t == name) => script(verb),
        _ => Pass,
    };
    if class == Pass {
        return pass("no heavy command rule");
    }
    Classification { class, reason: "tool and arguments" }
}

/// Explicit xt runs also allow one shell string. Treat compound shell programs
/// as unclassified rather than claiming to understand their effects.
pub fn explicit(command: &[String]) -> Classification {
    if let [line] = command {
        if compound(line) {
            return Classification { class: Class::Pass, reason: "compound shell command" };
        }
        classify(&line.split_whitespace().collect::<Vec<_>>())
    } else {
        classify(&command.iter().map(String::as_str).collect::<Vec<_>>())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scripts_and_wrappers() {
        use Class::*;
        for (line, expected) in [
            ("cargo +stable test -p server", Test),
            ("cargo nextest run", Test),
            ("cargo check", Check),
            ("nice -n 15 cargo test", Test),
            ("nice -- cargo check", Check),
            ("nice -n5 -- go vet ./...", Check),
            ("nice cargo build", Build),
            ("nice -n cargo test", Pass),
            ("nice -n x cargo test", Pass),
            ("nice --help cargo test", Pass),
            ("nice -n 15 cargo test | cat", Pass),
            ("go vet ./...", Check),
            ("swift build", Build),
            ("xcrun --sdk iphonesimulator xcodebuild -scheme App test", Test),
            ("gradle :app:test", Test),
            ("bazel test //...", Test),
            ("tsc --noEmit", Check),
            ("npx playwright test", Browser),
            ("pnpm --filter web run test:unit", Test),
            ("pnpm exec tsc --noEmit", Check),
            ("npm run ci", Test),
            ("yarn e2e", Browser),
            ("bun run lint", Check),
            ("pnpm build", Build),
            ("npm ci", Pass),
            ("npm run watch", Pass),
            ("cargo test --help", Pass),
            ("cargo test -- --help", Test),
            ("npm install test", Pass),
            ("vitest --watch", Pass),
            ("xcodebuild -list", Pass),
            ("echo cargo build", Pass),
            ("cargo test; echo next", Pass),
        ] {
            assert_eq!(explicit(&[line.into()]).class, expected, "{line}");
        }
    }
}
