/// The shell line a target runs. One argument is already a shell line; several
/// are quoted so the shell runs exactly that argv.
pub fn shell_line(args: &[String]) -> String {
    match args {
        [line] => line.clone(),
        _ => args.iter().map(|a| quote(a)).collect::<Vec<_>>().join(" "),
    }
}

/// Quote a word for a POSIX shell.
pub fn quote(word: &str) -> String {
    let plain = !word.is_empty() && word.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_./=:,+@%".contains(&b));
    if plain { word.to_string() } else { format!("'{}'", word.replace('\'', r"'\''")) }
}

/// Quote each word and join them, for a command line a remote shell parses.
pub fn quote_all<S: AsRef<str>>(words: &[S]) -> String {
    words.iter().map(|w| quote(w.as_ref())).collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn one_argument_is_a_shell_line() {
        assert_eq!(shell_line(&s(&["cargo build && cargo test"])), "cargo build && cargo test");
    }

    #[test]
    fn several_arguments_keep_their_argv() {
        assert_eq!(shell_line(&s(&["cargo", "test", "-p", "a b", "it's"])), r"cargo test -p 'a b' 'it'\''s'");
    }

    #[test]
    fn empty_word_is_quoted() {
        assert_eq!(quote(""), "''");
        assert_eq!(quote_all(&["a", "", "$x"]), "a '' '$x'");
    }
}
