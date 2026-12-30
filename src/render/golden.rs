//! Compares a page with every kind of block, in each built-in theme, with `tests/look/`. After a change of look, run
//! with `UPDATE_GOLDEN=1` and read the diff.
use crate::render::doc::{Callouts, parse_for};
use crate::render::images::Images;
use crate::render::layout::{Opts, layout};
use crate::render::page::{Kind, NO_TEXT, Page};
use crate::render::text::Fonts;
use crate::render::theme::Theme;
use std::collections::BTreeSet;
use std::fmt::Write;

const PAGE: &str = include_str!("../../tests/look/page.md");
const CORNERS: &str = include_str!("../../tests/look/corners.md");
const MATH: &str = include_str!("../../tests/look/math.txt");
const MERMAID: &str = include_str!("../../tests/look/mermaid.md");

fn compare(name: &str, got: &str) {
    let path = format!("tests/look/{name}.golden");
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        std::fs::write(&path, got).unwrap();
    }
    let want = std::fs::read_to_string(&path).unwrap();
    if let Some((n, (w, g))) = want.lines().zip(got.lines()).enumerate().find(|(_, (w, g))| w != g) {
        panic!("{path}:{}\n  golden: {w}\n  now:    {g}\nRun again with UPDATE_GOLDEN=1 if the change is meant, and read the diff.", n + 1);
    }
    assert_eq!(want.lines().count(), got.lines().count(), "{path} has another number of lines");
}

fn fixed_fonts() -> Fonts {
    let mut f = Fonts::new();
    f.fixed = true;
    f
}

/// At 1.5 device px per CSS px, so a size in the wrong unit shows.
fn page(theme: &str, callouts: Callouts, gutter: bool) -> Page {
    page_of(PAGE, theme, callouts, gutter)
}

fn page_of(md: &str, theme: &str, callouts: Callouts, gutter: bool) -> Page {
    let th = Theme::new(crate::theme::builtin(theme).unwrap());
    let doc = parse_for(md, callouts, th.dark);
    let o = Opts { width: 1200.0, scale: 1.5, max_width: 1050.0, wrap_code: false, toggled: Default::default(), gutter, line_shift: 0 };
    layout(&mut fixed_fonts(), &th, &o, &doc, &mut Images::new("tests/look".into()))
}

fn look(k: &Kind) -> String {
    match k {
        Kind::Rect { fill, stroke, radius } => match stroke {
            Some((w, c)) => format!("rect {fill:08x} stroke {w:.1} {c:08x} r{radius:.1}"),
            None => format!("rect {fill:08x} r{radius:.1}"),
        },
        Kind::Text { s, f, color, under, strike, tx, .. } => {
            let line = |on: &bool, name| if *on { name } else { "" };
            let mark = if *tx == NO_TEXT { " unsearched" } else { "" };
            format!("text {s:?} {:.2}px style {:x} track {} {color:06x}{}{}{mark}", f.px(), f.style, f.track, line(under, " under"), line(strike, " strike"))
        }
        Kind::Img(b) => {
            let middle = (b.h / 2 * b.w + b.w / 2) as usize * 4;
            format!("img {}x{} {:02x?}", b.w, b.h, &b.px[middle..middle + 4])
        }
        Kind::Poly { pts, color, width, fill } => format!("poly {} points {color:08x} {width:.1} fill={fill}", pts.len()),
    }
}

/// Places are from the block's own top, so a change of height shows once and not in every block below.
fn dump(p: &Page) -> String {
    let mut out = vec![vec![]; p.blocks.len()];
    let at = |y: f32| {
        let i = p.blocks.iter().rposition(|b| b.top <= y + 0.5).unwrap_or(0);
        (i, y - p.blocks[i].top)
    };
    let mut put = |y: f32, line: &dyn Fn(f32) -> String| {
        let (i, y) = at(y);
        out[i].push(line(y));
    };
    for i in &p.items {
        let bidi = if i.phrases.is_empty() { "" } else { " bidi" };
        put(i.y, &|y| format!("{:.1} {y:.1} {:.1} {:.1} c{} {}{bidi}", i.x, i.w, i.h, i.clip, look(&i.k)));
    }
    for l in &p.links {
        put(l.y, &|y| format!("link {:.1} {y:.1} {:.1} {:.1} {}", l.x, l.w, l.h, p.urls[l.link as usize - 1]));
    }
    for h in &p.heads {
        put(h.y, &|y| format!("head {} {y:.1} {:?}", h.level, h.text));
    }
    for h in &p.hscroll {
        put(h.y, &|y| format!("scroll {:.1} {y:.1} {:.1} {:.1} max {:.1} bar {:.1}", h.x, h.w, h.h, h.max, h.bar_y - h.y));
    }
    for b in &p.buttons {
        put(b.y, &|y| format!("button {:?} {:.1} {y:.1} {:.1} {:.1}", b.kind, b.x, b.w, b.h));
    }
    for (x, y, w, h, id) in &p.toggles {
        put(*y, &|y| format!("toggle {id} {x:.1} {y:.1} {w:.1} {h:.1}"));
    }
    for n in &p.numbers {
        put(n.baseline, &|y| format!("number {} {y:.1}", n.line));
    }
    for (id, y) in p.anchors.iter().collect::<std::collections::BTreeMap<_, _>>() {
        put(*y, &|y| format!("anchor {id} {y:.1}"));
    }
    let mut all = String::new();
    let mut end = 0.0;
    for (b, lines) in p.blocks.iter().zip(out) {
        writeln!(all, "\nlines {}-{} gap {:.1} height {:.1} {:?}", b.start, b.end, b.top - end, b.h, p.text_str(b.tx.0, b.tx.1)).unwrap();
        for l in &lines {
            writeln!(all, "  {l}").unwrap();
        }
        end = b.top + b.h;
    }
    writeln!(all, "\nend {:.1}", p.h - end).unwrap();
    p.copies.iter().for_each(|c| writeln!(all, "copy {c:?}").unwrap());
    all
}

#[test]
fn the_page_looks_as_it_did() {
    compare("github", &dump(&page("github-light", Callouts::Github, true)));
    compare("obsidian", &dump(&page("obsidian-light", Callouts::Obsidian, false)));
}

/// Each corner is a page of its own, so a `$` in one can't pair with one in another.
#[test]
fn the_corners_look_as_they_did() {
    let mut looks = vec![];
    for md in CORNERS.split("===\n") {
        let p = page_of(md, "github-light", Callouts::Github, false);
        // The parser marks places in the source with characters that no font has.
        assert!(p.text.iter().copied().chain(p.urls.iter().chain(&p.copies).flat_map(|s| s.chars())).all(|c| !('\u{e000}'..='\u{f8ff}').contains(&c)), "a mark of the parser is on the page of\n{md}");
        looks.push(format!("{}\n{}", md.lines().next().unwrap(), dump(&p)));
    }
    compare("corners", &looks.join("===\n"));
}

#[test]
fn line_ends_and_a_bom_change_nothing() {
    let look = |md: &str| dump(&page_of(md, "github-light", Callouts::Github, true));
    let fence = "```\n$$\n```\n\n$$\nx\n$$\n";
    for (name, page, md) in [("CRLF", PAGE, PAGE.replace('\n', "\r\n")), ("a BOM", PAGE, format!("\u{feff}{PAGE}")), ("a BOM before a fence", fence, format!("\u{feff}{fence}"))] {
        let (want, got) = (look(page), look(&md));
        if let Some((w, g)) = want.lines().zip(got.lines()).find(|(w, g)| w != g) {
            panic!("with {name}\n  want: {w}\n  got:  {g}");
        }
    }
}

/// The dark themes move nothing, so only what they draw differently is kept.
#[test]
fn dark_themes_change_only_colors() {
    for (light, dark, callouts) in [("github-light", "github-dark", Callouts::Github), ("obsidian-light", "obsidian-dark", Callouts::Obsidian)] {
        let (l, d) = (page(light, callouts, false), page(dark, callouts, false));
        assert_eq!(l.items.len(), d.items.len(), "{dark}");
        for (l, d) in l.items.iter().zip(&d.items) {
            assert!((l.x, l.y, l.w, l.h) == (d.x, d.y, d.w, d.h), "{dark} puts this at another place than {light}: {}", look(&d.k));
        }
        let looks: BTreeSet<String> = d.items.iter().map(|i| look(&i.k)).collect();
        compare(dark, &(looks.into_iter().collect::<Vec<_>>().join("\n") + "\n"));
    }
}

#[test]
fn math_looks_as_it_did() {
    use crate::render::math::{self, MItem};
    let mut out = String::new();
    for tex in MATH.lines() {
        for display in [false, true] {
            let b = math::layout(&mut fixed_fonts(), tex, 20.0, display);
            writeln!(out, "{tex}\n  {}{:.1} +{:.1} -{:.1}", if display { "display " } else { "" }, b.w, b.asc, b.desc).unwrap();
            for i in &b.items {
                match i {
                    MItem::Text { s, f, x, y } => writeln!(out, "  {x:.1} {y:.1} {s} {:.1}px {:x}", f.px(), f.style),
                    MItem::Rule { x, y, w, h } => writeln!(out, "  {x:.1} {y:.1} rule {w:.1}x{h:.1}"),
                    MItem::Path { pts, w } => writeln!(out, "  path {w:.1} {}", pts.iter().map(|(x, y)| format!("{x:.1},{y:.1}")).collect::<Vec<_>>().join(" ")),
                }
                .unwrap();
            }
        }
    }
    compare("math", &out);
}

/// Only the colors, the type and the words: where the renderer puts a shape depends on the machine's fonts.
#[test]
fn diagrams_look_as_they_did() {
    const KEPT: [&str; 9] = ["fill", "stroke", "stroke-width", "stroke-dasharray", "font-size", "font-weight", "text-anchor", "opacity", "fill-opacity"];
    let mut out = String::new();
    for theme in ["github-light", "github-dark", "obsidian-light", "obsidian-dark"] {
        let th = Theme::new(crate::theme::builtin(theme).unwrap());
        for src in MERMAID.split("===\n") {
            writeln!(out, "{theme} {}", src.lines().next().unwrap()).unwrap();
            let svg = crate::render::mermaid::svg(src, &th).unwrap_or_else(|| panic!("no diagram for {src}"));
            let svg = resvg::usvg::roxmltree::Document::parse(&svg).unwrap();
            let mut looks = vec![];
            for n in svg.descendants().filter(resvg::usvg::roxmltree::Node::is_element) {
                let words = n.children().filter(resvg::usvg::roxmltree::Node::is_text).filter_map(|c| c.text()).collect::<String>();
                let attrs: Vec<_> =
                    n.attributes().filter(|a| KEPT.contains(&a.name())).map(|a| format!(" {}={}", a.name(), a.value().parse::<f32>().map_or(a.value().into(), |v| format!("{v:.1}")))).collect();
                let look = format!("  {}{} {}", n.tag_name().name(), attrs.concat(), words.trim());
                if (!attrs.is_empty() || !words.trim().is_empty()) && !looks.contains(&look) {
                    looks.push(look);
                }
            }
            writeln!(out, "{}", looks.join("\n")).unwrap();
        }
    }
    compare("mermaid", &out);
}
