Throwaway measuring code for docs/reviews/item-detail.org. Not part of the Manifold workspace.
Read-only against the user's files. Raw output is in results/.

- probe/: one binary, one subcommand per measurement (`probe lists|stat|stat2|mime|cold|icons|meta|metacold|wire|apps|valid|events|metrics|commands|rel`).
  Build: `cd probe && cargo build --release --all-features`.
  Each command takes a file list (one absolute path per line). Lists were made with
  `probe lists ROOT OUT` which walks ROOT with Manifold's rules (hidden files in, default ignores, .gitignore honoured).
  In the results, `df` = the Dwarf Fortress game folder, `home` = the whole home folder, `home20k` = every 20th file of it,
  `s200` = 199 files spread over home, `projects` = ~/Projects, `music` = ~/Music, `pictures` = ~/Pictures.
- size/: one tiny crate with a feature per candidate library; `measure.sh` clean-builds each alone and prints build time and binary size.
- Shell-out timings: python3 timing loop (results/shell.txt); the script is not kept (30 runs, 3 warmups, subprocess.run).
