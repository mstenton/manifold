//! Splitting a desktop entry's `Exec` value into an argument list, without
//! a shell.
//!
//! Rules (from the Desktop Entry spec): arguments are separated by spaces;
//! an argument containing special characters is double-quoted, and inside
//! quotes a backslash escapes the next character. Field codes (`%f`, `%U`
//! and friends) are *dropped* for now, and `%%` is a literal percent sign.

/// `None` if there is no command at all.
pub fn split(exec: &str) -> Option<Vec<String>> {
    let mut args: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut started = false; // saw a quote or a real character
    let mut in_quotes = false;
    let mut chars = exec.chars();

    while let Some(c) = chars.next() {
        match c {
            '"' => {
                in_quotes = !in_quotes;
                started = true;
            }
            '\\' if in_quotes => {
                if let Some(next) = chars.next() {
                    current.push(next);
                    started = true;
                }
            }
            '%' => {
                // `%%` is a literal percent; any other code is a field code
                // and is dropped (as is a trailing lone `%`).
                if chars.next() == Some('%') {
                    current.push('%');
                    started = true;
                }
            }
            c if c.is_whitespace() && !in_quotes => {
                if started {
                    args.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            c => {
                current.push(c);
                started = true;
            }
        }
    }
    if started {
        args.push(current);
    }
    (!args.is_empty()).then_some(args)
}

#[cfg(test)]
mod tests {
    use super::split;

    fn s(exec: &str) -> Vec<String> {
        split(exec).unwrap()
    }

    #[test]
    fn plain_words() {
        assert_eq!(s("firefox --new-window"), ["firefox", "--new-window"]);
        assert_eq!(s("  a   b  "), ["a", "b"]);
    }

    #[test]
    fn quotes_group_and_backslash_escapes_inside_them() {
        assert_eq!(s(r#"sh -c "echo hi there""#), ["sh", "-c", "echo hi there"]);
        assert_eq!(s(r#"x "a \"quoted\" word""#), ["x", r#"a "quoted" word"#]);
        assert_eq!(s(r#"x "back\\slash""#), ["x", r"back\slash"]);
        assert_eq!(s(r#"x """#), ["x", ""]);
    }

    #[test]
    fn field_codes_are_dropped() {
        assert_eq!(s("viewer %f"), ["viewer"]);
        assert_eq!(s("viewer %U --flag"), ["viewer", "--flag"]);
        assert_eq!(s("viewer --file=%f"), ["viewer", "--file="]);
        assert_eq!(
            s("viewer --icon %i --name %c %k"),
            ["viewer", "--icon", "--name"]
        );
    }

    #[test]
    fn double_percent_is_a_literal_percent() {
        assert_eq!(s("printf 100%%"), ["printf", "100%"]);
    }

    #[test]
    fn nothing_to_run_is_none() {
        assert!(split("").is_none());
        assert!(split("  %U ").is_none());
    }

    #[test]
    fn no_shell_is_involved() {
        // Shell syntax is just text here.
        assert_eq!(s("a && b; $HOME"), ["a", "&&", "b;", "$HOME"]);
    }
}
