//! Parsing a desktop entry's `Exec` value, without a shell, into a
//! [`Template`]: literal arguments plus the places where a file goes.
//!
//! Rules (from the Desktop Entry spec): arguments are separated by spaces;
//! an argument containing special characters is double-quoted, and inside
//! quotes a backslash escapes the next character. `%%` is a literal percent
//! sign. Field codes:
//!
//! - `%f %F %u %U` are *file slots* (one file or many, a path or a URL). They
//!   stay in the template and are filled by [`Template::expand`]; with no file
//!   they vanish, and so does the whole argument they were in (`--url=%u`
//!   with no URL is not `--url=`, which some apps read as an empty URL).
//! - `%i` becomes `--icon <Icon>` (nothing if the entry has no icon), `%c` the
//!   app's name and `%k` the path of the desktop file, all fixed when parsed.
//! - The deprecated codes (`%d %D %n %N %v %m`) and unknown ones are removed.
//! - A `%` that starts no code (at the end, before a quote or a space) is an
//!   ordinary character.

/// What the other codes stand for; known from the desktop entry itself.
pub struct Fixed<'a> {
    /// `%c`: the app's (translated) name.
    pub name: &'a str,
    /// `%i`: the `Icon` value, if the entry has one.
    pub icon: Option<&'a str>,
    /// `%k`: where the desktop file is, if known.
    pub desktop_file: Option<&'a str>,
}

/// What a file slot takes, as the code said.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Slot {
    /// `%F` and `%U` take any number of files; `%f` and `%u` one.
    pub many: bool,
    /// `%u` and `%U` take URLs; `%f` and `%F` take paths.
    pub url: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Piece {
    Text(String),
    File(Slot),
}

/// One argument: text and slots joined. `dead` when a fixed code had no value.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct Arg {
    pieces: Vec<Piece>,
    dead: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Template {
    args: Vec<Arg>,
}

impl Template {
    /// The slot the command takes files in, if it has one (the first, if the
    /// entry wrongly has several).
    // Used by "open with" (0.5), which has to know what to pass; tested here.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn slot(&self) -> Option<Slot> {
        self.args
            .iter()
            .flat_map(|a| &a.pieces)
            .find_map(|p| match p {
                Piece::File(slot) => Some(*slot),
                Piece::Text(_) => None,
            })
    }

    /// The argument list for `files` (paths or URLs, as [`Template::slot`] says;
    /// the caller converts). With none, every argument holding a slot is
    /// dropped, which is what `launch` wants. A slot that is an argument of
    /// its own takes all the files if it is a many-slot; inside a longer
    /// argument it takes the first.
    pub fn expand(&self, files: &[&str]) -> Vec<String> {
        let mut argv = Vec::new();
        for arg in self.args.iter().filter(|a| !a.dead) {
            let has_slot = arg.pieces.iter().any(|p| matches!(p, Piece::File(_)));
            if !has_slot {
                argv.push(text_of(arg, ""));
                continue;
            }
            let Some(first) = files.first() else {
                continue;
            };
            match arg.pieces.as_slice() {
                [Piece::File(Slot { many: true, .. })] => {
                    argv.extend(files.iter().map(|f| f.to_string()));
                }
                _ => argv.push(text_of(arg, first)),
            }
        }
        argv
    }
}

fn text_of(arg: &Arg, file: &str) -> String {
    arg.pieces
        .iter()
        .map(|p| match p {
            Piece::Text(t) => t.as_str(),
            Piece::File(_) => file,
        })
        .collect()
}

/// `None` if there is no command at all (nothing, or only slots).
pub fn parse(exec: &str, fixed: &Fixed) -> Option<Template> {
    let mut args: Vec<Arg> = Vec::new();
    let mut current = Arg::default();
    let mut text = String::new();
    let mut started = false; // saw a quote, a real character or a code
    let mut in_quotes = false;
    let mut chars = exec.chars().peekable();

    // Move the text read so far into the current argument.
    fn settle(arg: &mut Arg, text: &mut String) {
        if !text.is_empty() {
            arg.pieces.push(Piece::Text(std::mem::take(text)));
        }
    }
    fn finish(args: &mut Vec<Arg>, arg: &mut Arg, text: &mut String, started: &mut bool) {
        if *started {
            settle(arg, text);
            args.push(std::mem::take(arg));
            *started = false;
        }
    }

    while let Some(c) = chars.next() {
        match c {
            '"' => {
                in_quotes = !in_quotes;
                started = true;
            }
            '\\' if in_quotes => {
                if let Some(next) = chars.next() {
                    text.push(next);
                    started = true;
                }
            }
            '%' => match chars.peek().copied() {
                Some('%') => {
                    chars.next();
                    text.push('%');
                    started = true;
                }
                Some(code) if code.is_ascii_alphabetic() => {
                    chars.next();
                    match code {
                        'f' | 'F' | 'u' | 'U' => {
                            started = true;
                            settle(&mut current, &mut text);
                            current.pieces.push(Piece::File(Slot {
                                many: code.is_ascii_uppercase(),
                                url: matches!(code, 'u' | 'U'),
                            }));
                        }
                        'i' => {
                            // Two arguments of its own, wherever it stands.
                            finish(&mut args, &mut current, &mut text, &mut started);
                            if let Some(icon) = fixed.icon {
                                for word in ["--icon", icon] {
                                    args.push(Arg {
                                        pieces: vec![Piece::Text(word.into())],
                                        dead: false,
                                    });
                                }
                            }
                        }
                        'c' => {
                            started = true;
                            text.push_str(fixed.name);
                        }
                        'k' => {
                            started = true;
                            match fixed.desktop_file {
                                Some(path) => text.push_str(path),
                                None => current.dead = true,
                            }
                        }
                        // Deprecated and unknown codes: nothing.
                        _ => {}
                    }
                }
                // A lone percent (end, before a quote or a space): itself.
                _ => {
                    text.push('%');
                    started = true;
                }
            },
            c if c.is_whitespace() && !in_quotes => {
                finish(&mut args, &mut current, &mut text, &mut started);
            }
            c => {
                text.push(c);
                started = true;
            }
        }
    }
    finish(&mut args, &mut current, &mut text, &mut started);
    let template = Template { args };
    // Something has to be left to run once the slots are gone.
    (!template.expand(&[]).is_empty()).then_some(template)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXED: Fixed = Fixed {
        name: "Viewer",
        icon: Some("viewer-icon"),
        desktop_file: Some("/usr/share/applications/viewer.desktop"),
    };
    const BARE: Fixed = Fixed {
        name: "Viewer",
        icon: None,
        desktop_file: None,
    };

    fn t(exec: &str) -> Template {
        parse(exec, &FIXED).unwrap()
    }

    fn s(exec: &str) -> Vec<String> {
        t(exec).expand(&[])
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
    fn each_file_code_is_a_slot_of_its_kind() {
        let slot = |exec: &str| t(exec).slot();
        let of = |many, url| Some(Slot { many, url });
        assert_eq!(slot("v %f"), of(false, false));
        assert_eq!(slot("v %F"), of(true, false));
        assert_eq!(slot("v %u"), of(false, true));
        assert_eq!(slot("v %U"), of(true, true));
        assert_eq!(slot("v"), None);
    }

    #[test]
    fn with_no_file_the_slot_goes_and_launch_is_what_it_was() {
        assert_eq!(s("viewer %f"), ["viewer"]);
        assert_eq!(s("viewer %U --flag"), ["viewer", "--flag"]);
        assert_eq!(s("mpv --pseudo-gui -- %U"), ["mpv", "--pseudo-gui", "--"]);
    }

    #[test]
    fn a_file_goes_where_the_slot_was() {
        let template = t("viewer --flag %f after");
        assert_eq!(
            template.expand(&["/a b.txt"]),
            ["viewer", "--flag", "/a b.txt", "after"]
        );
        // One-file slots take the first of several.
        assert_eq!(t("viewer %u").expand(&["x", "y"]), ["viewer", "x"]);
    }

    #[test]
    fn many_file_slots_take_every_file_as_its_own_argument() {
        assert_eq!(
            t("viewer %F").expand(&["/a", "/b c", "/d"]),
            ["viewer", "/a", "/b c", "/d"]
        );
        assert_eq!(t("viewer %U").expand(&["u1", "u2"]), ["viewer", "u1", "u2"]);
    }

    #[test]
    fn a_code_inside_an_argument_drops_the_whole_argument_without_a_file() {
        assert_eq!(s("viewer --file=%f --keep"), ["viewer", "--keep"]);
        assert_eq!(s("viewer --url=%u"), ["viewer"]);
        // With a file it is filled in place, never spread over several.
        assert_eq!(
            t("viewer --url=%u").expand(&["http://x/", "http://y/"]),
            ["viewer", "--url=http://x/"]
        );
        assert_eq!(
            t("viewer --files=%F").expand(&["a", "b"]),
            ["viewer", "--files=a"]
        );
    }

    #[test]
    fn icon_name_and_desktop_file_are_expanded_when_parsed() {
        assert_eq!(
            s("viewer %i --name %c --from %k"),
            [
                "viewer",
                "--icon",
                "viewer-icon",
                "--name",
                "Viewer",
                "--from",
                "/usr/share/applications/viewer.desktop"
            ]
        );
        assert_eq!(s("viewer --title=%c"), ["viewer", "--title=Viewer"]);
        // With no icon there is no `--icon`; with no known file, the argument holding `%k` goes.
        let bare = parse("viewer %i --from %k --keep", &BARE).unwrap();
        assert_eq!(bare.expand(&[]), ["viewer", "--from", "--keep"]);
    }

    #[test]
    fn deprecated_and_unknown_codes_vanish() {
        assert_eq!(s("viewer %d %D %n %N %v %m end"), ["viewer", "end"]);
        assert_eq!(s("viewer %z end"), ["viewer", "end"]);
    }

    #[test]
    fn double_percent_is_a_literal_percent() {
        assert_eq!(s("printf 100%%"), ["printf", "100%"]);
        assert_eq!(s("printf %%f"), ["printf", "%f"]);
    }

    #[test]
    fn a_lone_percent_is_itself_and_never_eats_what_follows() {
        assert_eq!(s("echo 100%"), ["echo", "100%"]);
        assert_eq!(
            s(r#"sh -c "echo 100%" tail"#),
            ["sh", "-c", "echo 100%", "tail"]
        );
        assert_eq!(s("echo 5% off"), ["echo", "5%", "off"]);
    }

    #[test]
    fn nothing_to_run_is_none() {
        assert!(parse("", &FIXED).is_none());
        assert!(parse("  %U ", &FIXED).is_none());
    }

    #[test]
    fn no_shell_is_involved() {
        // Shell syntax is just text here.
        assert_eq!(s("a && b; $HOME"), ["a", "&&", "b;", "$HOME"]);
    }

    // Lines as they stand in /usr/share/applications (after the desktop
    // file's own `\\` unescaping).
    #[test]
    fn real_exec_lines() {
        assert_eq!(
            s("emacs -f message-mailto %u"),
            ["emacs", "-f", "message-mailto"]
        );
        assert_eq!(s("/usr/bin/chromium %U"), ["/usr/bin/chromium"]);
        assert_eq!(
            s("/usr/bin/steam steam://open/friends"),
            ["/usr/bin/steam", "steam://open/friends"]
        );
        assert_eq!(
            s(r#"qutebrowser "qute://settings""#),
            ["qutebrowser", "qute://settings"]
        );
        assert_eq!(s("kitty +open %U"), ["kitty", "+open"]);
        assert_eq!(
            s(
                r#"kde-geo-uri-handler --coordinate-template "https://www.google.com/maps/@<LAT>,<LON>,<Z>z" --fallback "https://www.google.com/maps/" %u"#
            ),
            [
                "kde-geo-uri-handler",
                "--coordinate-template",
                "https://www.google.com/maps/@<LAT>,<LON>,<Z>z",
                "--fallback",
                "https://www.google.com/maps/"
            ]
        );
        let emacs = t(
            r#"sh -c "if [ -n \"\$*\" ]; then exec /usr/bin/emacsclient --reuse-frame \"\$@\"; else exec /usr/bin/emacsclient --create-frame; fi" sh %F"#,
        );
        let none = emacs.expand(&[]);
        assert_eq!(none.len(), 4);
        assert!(
            none[2].starts_with(r#"if [ -n "$*" ]; then exec"#),
            "{none:?}"
        );
        assert_eq!(emacs.expand(&["/a", "/b"])[4..], ["/a", "/b"]);
    }
}
