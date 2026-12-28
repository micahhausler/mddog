# Contributing

How to change, test, and release mddog.

## Rules

mddog turns a Markdown file into image tiles: `render::doc::parse` makes the block tree, `render::layout` makes the display list, `Engine::snapshot` draws tiles, and the viewer or headless mode sends them.

These rules hold across modules. `rules.mjs` checks the ones that a text search can see, and that the docs, the workflows, and the code agree on names, keys, and numbers. When you move the code a rule watches, the rule fails until you point it at the new place.

- `render` doesn't use `viewer`, `term`, `headless`, or `config`. The caller passes in what it needs.
- The engine keeps no bitmap of the whole page. It draws each tile from the display list when asked.
- Search marks, the selection, hover, and other overlays stay out of the display list, so changing one never needs a new layout.
- Math, Mermaid diagrams, and local images are ready before layout, so they are in the first paint. Only remote images arrive late.
- Every write to the terminal holds the `term::WRITE` lock.
- `viewer/app.rs` and `viewer/chrome.rs` hold no terminal or engine state, so their tests run without a terminal.
- `viewer/cache.rs` doesn't write to the terminal. `Viewer` passes it a function that draws a tile.
- `headless` doesn't use `viewer`. It calls the `Engine` directly.
- `rex_plugin` starts viewers and never draws. It runs `mdd -- FILE`, the only interface between an old plugin and a newer viewer.
- Each theme file is read once per run, because the viewer tells themes apart by address.
- Only `theme.rs` formats SGR colors. Parts drawn in cells get their colors through `Palette`.
- The terminal decides light or dark, and the system setting counts only when the terminal doesn't answer. The background color (OSC 11) wins over the scheme report, because Ghostty reports the desktop's scheme.
- mddog refuses a terminal that can't show and scroll its images. It never falls back to drawing the page as text. `term::refused_by_env` runs before the probe, because a tmux without images takes the probe as the pane's title.

A Markdown file is untrusted input:

- The viewer never passes a local path to the system `open` command, since a cloned repo can link to an app or a script. Local links open inside mddog.
- Local links and images stay inside one root: the nearest folder with `.git`, else the home folder, else the file's own folder. Compare canonical paths, so a symlink or `..` can't leave it.
- Only `render::remote` uses the network. It refuses private and reserved addresses, checks each redirect, and connects only to the addresses it checked.
- Text drawn in terminal cells has its control characters replaced, so a file can't inject escape sequences.
- mddog never writes the file it shows.

Comment code only to say why, when the names, structure, and tests can't show it. Keep a comment to a line or two.

## Checks

- `./check.sh` runs every check that CI runs on the Rust code and the plugin.
- Run `git config core.hooksPath .githooks` once per clone. The hooks then run `./check.sh` before each push and check commit subjects.
- PR titles follow [Conventional Commits](https://www.conventionalcommits.org/en/v1.0.0/): `type(scope)!: summary`, 72 characters at most. The squash commit uses the title as its subject.
- When the `--headless` options or its JSON fields change, bump `PROTOCOL` in both `src/headless.rs` and `plugins/claude-code/hooks/headless.ts`, then run `MDDOG_BLESS=1 cargo test --test headless`. The plugin and `mdd` ship apart, so an old one can meet a new one.
- The plugin's checks need `claude` and `npx`. CI pins Claude Code in `plugins/claude-code/claude-code-version`. Move the pin by hand.
- For the docs site, run `cd website && pnpm install && pnpm types:check && pnpm build`. A push to `main` deploys it. To deploy by hand, use `pnpm run deploy`. Plain `pnpm deploy` is a different, built-in command, and it fails.

## Tests

After you change how mddog draws, scrolls, or detects a terminal, test it by hand in the terminal alone and inside Herdr. Scroll down many screens and back up in a fast burst, resize, split the pane, switch tabs, and quit. Look for blank, stale, or leftover images. Known terminal problems are in `website/content/docs/compatibility.mdx`.

The renderer differs on macOS and Linux. To run the suite on Linux from a Mac:

```sh
docker run --rm --shm-size=2g -v "$PWD":/src -w /src rust:1-bookworm sh -c 'apt-get update && apt-get install -y fontconfig fonts-noto-core fonts-noto-mono fonts-noto-color-emoji fonts-dejavu fonts-stix && cargo test'
```

The pty tests need the bigger `--shm-size`, and the render tests need the fonts.

- `UPDATE_GOLDEN=1 cargo test` rewrites the golden files. Read their diff: each changed line in `tests/look/` is something a reader sees change.
- `tests/look/page.md` holds every kind of block. When you add a kind, or fix how one draws, add it there.
- A debug build checks itself: each time the viewer has nothing left to do, `src/viewer/view/check.rs` compares its state and the tiles on screen with a fresh drawing, and panics when they differ. So each pty test also looks for state that a change forgot to update. When you add state that has to agree with other state, add it there.
- `tests/screen.rs` uses the viewer inside a model of the terminal. When you add a screen, a mode, or a key that moves the page, add a step to its walk.
- Pty tests start `mdd` with the helpers in `tests/pty/`. Wait with `Keys::settle` or `until`, never with a sleep, because CI is slower than any sleep. A test also removes the files it makes.
- A test that launches `mdd` sets `MDDOG_CACHE_DIR` to `$TMPDIR/mddog-test-cache`, so it leaves the real cache alone.
- A pty test that clicks a given word or button sets `MDDOG_DISPLAY_SCALE=2`, since CI runners have a 1x screen. Other tests run at the screen's own scale, because a forced 2x changes how tiles line up.

## The Rex plugin

`tests/rex_plugin.rs` plays the Rex server, so the tests need no Rex.
To try a change in Rex, start a separate server with its own socket, config, and state, which leaves your own server alone:

```sh
cargo build
mkdir -p target/rex
printf 'rex.plugin{ name = "mdd", command = { "%s/target/debug/mdd", "--rex-plugin" } }\n' "$PWD" > target/rex/init.lua
rex server run --listen unix:///tmp/mddog-rex.sock --config target/rex/init.lua --state-dir target/rex/state
```

In a second shell, `rex -S unix:///tmp/mddog-rex.sock new` starts a session on it, and `rex -S unix:///tmp/mddog-rex.sock server stop` stops it.

## Reference tools

| Tool | Use |
|---|---|
| `reference/e2e/` | Drives mddog in a herdr pane inside Ghostty. `MDDOG_PANE` names the pane |
| `reference/capture.mjs` | Captures github.com's view of a file, to compare by eye. Don't commit the captures |
| `reference/export-grammars.mjs` | Rebuilds `assets/textmate/` from starry-night |
| `reference/colrv1-font.py` | Rebuilds `fixtures/colrv1.ttf`, the color font the Linux text tests draw |
| `reference/bench/` | Benchmarks the viewer. `viewer.py` explains the setup |
| `reference/look.sh` | Lists the fixtures that a change draws differently than `main`, with a picture of each before and after |
| `reference/probes/langs.md` | Code samples in many languages, for highlight checks |

For a benchmark, alternate old and new builds, and report medians of 10 or more rounds. Don't export `XDG_CONFIG_HOME`: herdr keeps its socket under it, so every call misses the test session.

## Debug variables

| Variable | Effect |
|---|---|
| `MDDOG_TRACE=FILE` | Log keys, renders, scrolling, placed images, and timing marks |
| `MDDOG_DUMP_VIEW=FILE` | With `MDDOG_TRACE`, write a PNG of the viewport after each frame |
| `MDDOG_DUMP_TILES=DIR` | Write each tile as it is sent |
| `MDDOG_DEBUG` | Print timing marks to stderr |
| `MDDOG_DISPLAY_SCALE` | Pixels per CSS pixel in place of the screen's, for tests |
| `MDDOG_CACHE_DIR=DIR` | Use `DIR` as the cache root |
| `MDDOG_BIN` | The binary that the plugin and `reference/e2e/` run |

## Versioning

mddog follows [semver](https://semver.org). A change that breaks a config key or value, a CLI flag, a key binding, or the plugin protocol is a major bump. Mark it `feat!:` or add a `BREAKING CHANGE:` footer. `feat:` is a minor bump, and anything else is a patch.

## Releasing

You need `brew install cargo-about cargo-release git-cliff` and a crates.io token from `cargo login`.

1. Push `main` and wait for its Linux checks to pass. `./release.sh` runs the checks on your machine only, so a Mac never tests the Linux code.
2. On a clean `main`, run `./release.sh`. It picks the version from the commits and shows what it will do without changing anything.
3. Run `./release.sh --execute`. It publishes the crate, then pushes the release commit and the tag. The tag starts the workflow that builds and publishes the binaries.

Homebrew picks up the new version on its own.
