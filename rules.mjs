#!/usr/bin/env node
// Rules that no compiler checks: what each part may use, and facts that two files must agree on.
// A rule fails when the code or file it watches is gone, so it can't stop working in silence.
import { execFileSync } from 'node:child_process';
import { existsSync, readFileSync } from 'node:fs';
import { dirname, join } from 'node:path';

process.chdir(import.meta.dirname);

const files = execFileSync('git', ['ls-files', '-co', '--exclude-standard'], { encoding: 'utf8' }).split('\n').filter((f) => f && existsSync(f));
const cache = new Map();
const read = (path) => cache.get(path) ?? (cache.set(path, readFileSync(path, 'utf8')), cache.get(path));
const problems = [];
const fail = (why, where = '') => problems.push(where ? `${where}: ${why}` : why);
const lineOf = (text, index) => text.slice(0, index).split('\n').length;

function under(prefix, ends = '') {
  const found = files.filter((f) => f.startsWith(prefix) && f.endsWith(ends));
  if (!found.length) fail(`no ${prefix}*${ends}, so a rule in rules.mjs checks nothing`);
  return found;
}

/** Rust without its tests and comments. */
function product(path) {
  const text = read(path);
  const tests = text.search(/^#\[cfg\(test\)\]\nmod \w+ \{/m);
  return (tests < 0 ? text : text.slice(0, tests)).replace(/^\s*\/\/.*$/gm, '');
}

const plain = (path) => read(path);

/** Refuses `pattern` in `where`. `owner` is the one file that may have it, and must. */
function deny(why, pattern, where, { owner, text = product } = {}) {
  if (owner && !(existsSync(owner) && pattern.test(text(owner)))) fail(`${pattern} is not in ${owner}, so its rule in rules.mjs is out of date`);
  for (const path of where) {
    if (path === owner) continue;
    for (const m of text(path).matchAll(new RegExp(pattern, 'gm'))) fail(why, `${path}:${lineOf(text(path), m.index)}`);
  }
}

function need(why, pattern, path) {
  if (!existsSync(path)) fail(`${path} is gone, so its rule in rules.mjs is out of date`);
  else if (!pattern.test(read(path))) fail(why, path);
}

function fact(path, pattern) {
  const m = existsSync(path) && read(path).match(pattern);
  if (!m) fail(`${pattern} is not in ${path}, so its rule in rules.mjs is out of date`);
  return m ? m[1] : '';
}

const src = under('src/', '.rs');

deny('render uses viewer, term, headless or config', /crate::(\{|viewer|term|headless|config)/, under('src/render/', '.rs'));
deny('headless uses the viewer', /viewer::/, ['src/headless.rs', 'src/render_once.rs']);
deny('app.rs uses more than term::Key', /crate::(render|config|term::[^K])/, ['src/viewer/app.rs']);
deny('only theme.rs formats SGR colors', /\[[34]8;2;\{/, src, { owner: 'src/theme.rs' });
deny('only render::remote uses the network', /ureq|TcpStream/, src, { owner: 'src/render/remote.rs' });

// Rex deletes images on a full clear, and a placement that asks for no answer hides a dropped image.
deny('clear and switch screens through term', /\\x1b\[2J|\\x1b\[\?1049/, src, { owner: 'src/term/mod.rs' });
deny('a placement must let the terminal answer: q=1, not q=2', /a=p[^\\]*q=2/, src);

deny('ask render::media whether a URL is on the web', /starts_with\("https?"|eq_ignore_ascii_case\("http/, src, { owner: 'src/render/media.rs' });
deny('the Markdown extensions are in config.rs', /(?<!"name": )"markdown"|"mdown"|"mkd"/, src, { owner: 'src/config.rs' });

const HARMLESS = /remove_file|remove_dir|write!\(|write_all\(|\.flush\(|\.send\(|\.set\(|\.kill\(|\.wait\(|\.join\(|\.lock\(|compare_exchange|catch_unwind|thread::Builder|register\(|owner_only\(|read_to_end\(|shm_write\(|write_private\(|create_dir_all\(dir\)|lock\(&SPAWN\)|shutdown\(std::net::Shutdown::Write\)/;
for (const path of src) {
  for (const m of product(path).matchAll(/^ *let _\w* = ([^\n]*(?:\n *signal_hook[^\n]*)?)/gm)) {
    if (!HARMLESS.test(m[1])) fail(`handle the error, or add the call to HARMLESS in rules.mjs: ${m[1].slice(0, 60)}`, `${path}:${lineOf(product(path), m.index)}`);
  }
}

const tests = under('tests/', '.rs');
const helpers = 'tests/pty/mod.rs';
deny('a loaded machine takes longer than any sleep: use Keys::settle, or until', /thread::sleep/, tests.filter((f) => f !== 'tests/pty/web.rs'), { owner: helpers, text: plain });
deny('a loaded machine is slower: 5 s or more', /\.elapsed\(\) < (std::time::)?Duration::from_(millis|secs\([0-4]\))/, [...tests, ...src], { text: plain });
for (const path of src) {
  const [, unit = ''] = read(path).split(/^#\[cfg\(test\)\]\nmod tests \{/m);
  for (const m of unit.matchAll(/thread::sleep|recv_timeout\([^;]*?\)\.is_err\(\)/g)) fail(`a loaded machine takes longer than any sleep: wait for the state, not for time: ${m[0]}`, path);
}

const workflows = under('.github/workflows/', '.yml');
const scripts = files.filter((f) => f.endsWith('.sh') || f.startsWith('.githooks/'));
deny('pin an action to a commit', /uses: (?!\.\/)(?!\S+@[0-9a-f]{40}\b).*/, workflows, { text: plain });
deny('a cargo call that builds needs --locked', /cargo (build|check|clippy|package|test|run|publish)\b(?!.*--locked)/, [...workflows, ...scripts, 'flake.nix'], { text: (p) => read(p).replace(/^\s*#.*$/gm, '') });
deny('pull_request_target runs with secrets, and its check does not report on the PR', /pull_request_target/, workflows, { text: plain });
for (const path of ['.github/workflows/check.yml', '.github/workflows/pr-title.yml']) {
  // A required check that a path filter skips never reports, so the PR can't merge.
  const on = fact(path, /^ {2}pull_request:\n((?: {4}.*\n)*)/m);
  if (/paths/.test(on)) fail('a required check must run on every pull request', path);
}
for (const path of workflows) {
  for (const job of read(path).split(/^jobs:\n/m)[1].split(/^(?= {2}\S)/m)) {
    if (/^ {4}runs-on:/m.test(job) && !/^ {4}timeout-minutes:/m.test(job)) fail(`job ${job.trim().split(':')[0]} has no timeout-minutes`, path);
  }
}
need('publish waits for the checks', /^ {2}publish:\n {4}needs: \[check, build, nix\]/m, '.github/workflows/release.yml');

const docs = [...under('website/content/', '.mdx'), 'README.md', 'CONTRIBUTING.md'];
const prose = (path) => read(path).replace(/^```[^]*?^```/gm, (code) => code.replace(/[^\n]/g, ''));
for (const path of [...docs, ...under('fixtures/', '.md').filter((f) => !f.startsWith('fixtures/math/')), 'fixtures/math/SOURCES.md']) {
  for (const [, link] of prose(path).replace(/`[^`]*`/g, '').matchAll(/\]\((?!\w+:|#|\/)([^)#\s]+)/g)) {
    if (!existsSync(join(dirname(path), decodeURI(link)))) fail(`links to ${link}, which does not exist`, path);
  }
}
for (const [, name] of prose('CONTRIBUTING.md').matchAll(/`([^`]+)`/g)) {
  const path = name.replace(/^\.\//, '');
  if (/^(src|tests|fixtures|assets|reference|website|plugins|fonts-worker|viewer|\.github)\/[\w./-]+$/.test(path)) {
    if (!existsSync(path) && !existsSync(`src/${path}`)) fail(`names ${name}, which does not exist`, 'CONTRIBUTING.md');
  } else if (/^\w+(::\w+)+$/.test(name)) {
    const parts = name.split('::');
    const last = parts.at(-1);
    const parents = parts.slice(0, -1);
    const home = [...src, ...under('tests/', '.rs')].filter((f) => parents.every((p) => f.split(/[/.]/).includes(p) || new RegExp(`(struct|enum|impl|trait) ${p}\\b`).test(read(f))));
    const isModule = src.some((f) => parts.every((p) => f.split(/[/.]/).includes(p)));
    if (!isModule && !home.some((f) => new RegExp(`(fn|struct|enum|const|static|type|trait|mod) ${last}\\b`).test(read(f)))) fail(`names ${name}, which does not exist`, 'CONTRIBUTING.md');
  } else if (/^MDDOG_\w+/.test(name)) {
    const variable = name.split('=')[0];
    if (!files.some((f) => /^(src|tests|plugins|reference)\//.test(f) && !f.endsWith('.md') && read(f).includes(variable))) fail(`names ${variable}, which nothing reads`, 'CONTRIBUTING.md');
  }
}

const tokens = [...fact('src/theme.rs', /^const TOKENS[^\n]*\n([^]*?)^\];/m).matchAll(/\("([\w-]+)",/g), ...fact('src/theme.rs', /^const OPTIONAL[^\n]*\n([^]*?)^\];/m).matchAll(/\("([\w-]+)",/g)].map((m) => m[1]);
const themes = 'website/content/docs/themes.mdx';
const documented = new Set(['layout']);
for (const row of read(themes).matchAll(/^\| (`--mddog-[^|]*) \|/gm)) {
  let first = '';
  for (const [, full, short] of row[1].matchAll(/`(?:--mddog-([\w-]+)|-([\w-]+))`/g)) {
    // `-tip-bar` after `--mddog-alert-note-bar` stands for `--mddog-alert-tip-bar`.
    documented.add(full ?? first.replace(/^(\w+)-.*/, `$1-${short}`));
    first ||= full;
  }
}
for (const t of tokens) if (!documented.has(t)) fail(`has no row for --mddog-${t}`, themes);
for (const t of documented) if (!tokens.includes(t) && t !== 'base') fail(`has a row for --mddog-${t}, which src/theme.rs doesn't have`, themes);

const keysPage = read('website/content/docs/keys.mdx');
const spelled = { '↑': 'Up', '↓': 'Down', '←': 'Left', '→': 'Right', PgUp: 'PageUp', PgDn: 'PageDown' };
const bound = [...fact('src/viewer/keys.rs', /const ALL: [^\n]*\n([^]*?)^\];/m).matchAll(/\(Cmd::\w+, "(\w+)", &\[([^\n]*)\]\),/g)].flatMap(([, name, keys]) => [...keys.matchAll(/"([^"]+)"/g)].map(([, k]) => [name, spelled[k] ?? k]));
for (const [name, key] of bound) if (!keysPage.includes(`\`${key}\``)) fail(`leaves out \`${key}\`, which does ${name}`, 'website/content/docs/keys.mdx');
// The keys that no config can move.
const fixed = ['Shift', 'Ctrl-i', '1', '9', 'Esc', 'Ctrl-z', 'Ctrl-c'];
for (const section of ['Scroll', 'Table of contents', 'Other']) {
  const table = keysPage.split(`## ${section}\n`)[1]?.split('\n## ')[0] ?? fail(`has no section ${section}`, 'website/content/docs/keys.mdx') ?? '';
  for (const [, cell] of table.matchAll(/^\| ([^|]*) \|/gm)) {
    for (const [, key] of cell.matchAll(/`([^`]+)`/g)) if (!fixed.includes(key) && !bound.some(([, k]) => k === key)) fail(`names \`${key}\`, which is bound to nothing`, 'website/content/docs/keys.mdx');
  }
}

const example = read('config.example.toml');
const shown = fact('website/content/docs/config.mdx', /^```toml title="~\/\.config\/mddog\/config\.toml"\n([^]*?)^```/m);
for (const line of shown.split('\n').filter((l) => / = /.test(l))) {
  const setting = line.replace(/ # .*/, '');
  // Its default differs between macOS and Linux, so the example leaves it out.
  if (setting.startsWith('open_command')) continue;
  if (!example.split('\n').some((l) => l.replace(/(?<!^) # .*/, '') === setting)) fail(`shows \`${setting}\`, which is not the default in config.example.toml`, 'website/content/docs/config.mdx');
}

const cap = Number(fact('src/viewer/picker.rs', /const CAP: usize = ([\d_]+);/).replaceAll('_', '')).toLocaleString('en-US');
need(`the list shows up to ${cap} files`, new RegExp(`up to ${cap} files`), 'website/content/docs/file-list.mdx');
const compatibility = 'website/content/docs/compatibility.mdx';
for (const [, name] of fact('src/term/mod.rs', /pub enum Refused \{([^}]*)\}/).matchAll(/^\s*([A-Z]\w+)/gm)) {
  const rows = read(compatibility).split('\n').filter((l) => l.startsWith('|') && new RegExp(`\\b${name}\\b`, 'i').test(l.split('|')[1]));
  if (!rows.length) fail(`has no row for ${name}, which mdd refuses`, compatibility);
  // tmux is refused only when it was built without images.
  if (name !== 'Tmux' && rows.some((l) => !l.includes('<No />'))) fail(`says ${name} is supported, and mdd refuses it`, compatibility);
}

const site = fact('website/app/lib/shared.ts', /siteUrl = '([^']+)'/);
const allowed = fact('fonts-worker/index.js', /ALLOWED = \/(.+)\/;/);
if (allowed && !new RegExp(allowed).test(site)) fail(`refuses ${site}, so the site has no code font`, 'fonts-worker/index.js');

if (problems.length) {
  console.error(problems.map((p) => `rules: ${p}`).join('\n'));
  console.error('See Rules in CONTRIBUTING.md');
  process.exit(1);
}
