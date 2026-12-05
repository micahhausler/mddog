#![allow(clippy::unwrap_used, reason = "a failed step should fail the test")]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("mddog-render-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn mdd(args: &[&str], file: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_mdd"))
        .env("MDDOG_CACHE_DIR", std::env::temp_dir().join("mddog-test-cache"))
        .env("MDDOG_SCALE", "1")
        .env("XDG_CONFIG_HOME", file.parent().unwrap())
        .args(args)
        .arg(file)
        .output()
        .unwrap()
}

fn png(path: &Path) -> image::RgbaImage {
    image::open(path).unwrap().to_rgba8()
}

fn bound(out: &Output) -> (u32, u32) {
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let s = String::from_utf8(out.stdout.clone()).unwrap();
    let (a, b) = s.trim_end().split_once(' ').unwrap();
    (a.parse().unwrap(), b.parse().unwrap())
}

#[test]
fn one_screen_at_the_scroll_clamped_to_the_end() {
    let d = dir("screen");
    let file = d.join("doc.md");
    std::fs::write(&file, "# top\n\n".to_string() + &"line\n\n".repeat(100)).unwrap();
    let out = d.join("out.png");
    let o = out.to_str().unwrap();
    let (scroll, max) = bound(&mdd(&["--render", o, "--cols", "40", "--rows", "10"], &file));
    assert_eq!(scroll, 0);
    assert!(max > 50, "{max}");
    let first = png(&out);
    assert_eq!((first.width() % 40, first.height() % 10), (0, 0));
    let (cell_w, cell_h) = (first.width() / 40, first.height() / 10);
    assert_eq!(bound(&mdd(&["--render", o, "--cols", "40", "--rows", "10", "--scroll", "5"], &file)), (5, max));
    assert_ne!(png(&out), first);
    assert_eq!(bound(&mdd(&["--render", o, "--cols", "40", "--rows", "10", "--scroll", "100000"], &file)), (max, max));
    let last = png(&out);
    assert_eq!((last.width(), last.height()), (40 * cell_w, 10 * cell_h));
    assert_eq!(bound(&mdd(&["--render", o, "--cols", "40", "--rows", "10", "--scroll", &max.to_string()], &file)), (max, max));
    assert_eq!(png(&out), last);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn render_never_shows_line_numbers() {
    let d = dir("gutter");
    let file = d.join("doc.md");
    std::fs::write(&file, "# one\n\ntext\n").unwrap();
    let out = d.join("out.png");
    let o = out.to_str().unwrap();
    let args = ["--render", o, "--cols", "60", "--rows", "10"];
    bound(&mdd(&args, &file));
    let plain = png(&out);
    std::fs::create_dir_all(d.join("mddog")).unwrap();
    std::fs::write(d.join("mddog/config.toml"), "line_numbers = true\n").unwrap();
    bound(&mdd(&args, &file));
    assert_eq!(png(&out), plain);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_short_page_fills_the_screen_and_cannot_scroll() {
    let d = dir("short");
    let file = d.join("doc.md");
    std::fs::write(&file, "# one\n").unwrap();
    let out = d.join("out.png");
    assert_eq!(bound(&mdd(&["--render", out.to_str().unwrap(), "--cols", "30", "--rows", "20", "--scroll", "3"], &file)), (0, 0));
    assert_eq!(png(&out).height() % 20, 0);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn the_theme_flag_picks_dark_or_light() {
    let d = dir("theme");
    let file = d.join("doc.md");
    std::fs::write(&file, "text\n").unwrap();
    let out = d.join("out.png");
    let o = out.to_str().unwrap();
    let corner = |theme: &str| {
        bound(&mdd(&["--render", o, "--cols", "20", "--rows", "5", "--theme", theme], &file));
        let p = png(&out);
        let px = p.get_pixel(p.width() - 1, p.height() - 1).0;
        u32::from(px[0]) + u32::from(px[1]) + u32::from(px[2])
    };
    assert!(corner("dark") < 200 && corner("light") > 600);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_web_image_is_never_fetched() {
    let d = dir("offline");
    let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    server.set_nonblocking(true).unwrap();
    let file = d.join("doc.md");
    std::fs::write(&file, format!("![alt](http://{}/never.png)\n", server.local_addr().unwrap())).unwrap();
    let out = d.join("out.png");
    bound(&mdd(&["--render", out.to_str().unwrap(), "--cols", "20", "--rows", "5"], &file));
    assert_eq!(server.accept().map(|_| ()).unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn render_needs_its_size_and_a_file() {
    let d = dir("usage");
    let file = d.join("doc.md");
    std::fs::write(&file, "text\n").unwrap();
    let out = d.join("out.png");
    let o = out.to_str().unwrap();
    let err = |args: &[&str]| {
        let r = mdd(args, &file);
        assert_eq!(r.status.code(), Some(2));
        String::from_utf8(r.stderr).unwrap()
    };
    assert!(err(&["--render", o, "--cols", "40"]).contains("--render needs --cols and --rows"));
    assert!(err(&["--cols", "40", "--rows", "10"]).contains("need --render"));
    assert!(err(&["--render", o, "--cols", "0", "--rows", "10"]).contains("--cols needs a number from 1 to 1000"));
    assert!(err(&["--render", o, "--cols", "40", "--rows", "10", "--theme", "blue"]).contains("--theme needs dark or light"));
    assert!(err(&["--render", o, "--cols", "40", "--rows", "10", "--headless", "40"]).contains("can't go with --headless"));
    assert!(!out.exists());
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn render_guards_its_source_its_size_and_the_output_s_mode() {
    let d = dir("guards");
    let file = d.join("doc.md");
    std::fs::write(&file, "text\n").unwrap();
    let link = d.join("link.png");
    std::os::unix::fs::symlink(&file, &link).unwrap();
    for out in [&file, &link] {
        let r = mdd(&["--render", out.to_str().unwrap(), "--cols", "20", "--rows", "5"], &file);
        assert_eq!(r.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&r.stderr).contains("would replace"));
    }
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "text\n");
    let out = d.join("out.png");
    let r = mdd(&["--render", out.to_str().unwrap(), "--cols", "1000", "--rows", "1000"], &file);
    assert_eq!(r.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&r.stderr).contains("too big"));
    assert!(!out.exists());
    assert_eq!(std::fs::read_dir(&d).unwrap().count(), 2);
    let gone = {
        let mut c = Command::new("true").spawn().unwrap();
        let pid = c.id();
        c.wait().unwrap();
        pid
    };
    let stale = d.join(format!(".out.png.mdd-{gone}.part"));
    std::fs::write(&stale, "half").unwrap();
    std::fs::write(&out, "old").unwrap();
    std::fs::set_permissions(&out, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    bound(&mdd(&["--render", out.to_str().unwrap(), "--cols", "20", "--rows", "5"], &file));
    assert_eq!(std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&out).unwrap().permissions()) & 0o777, 0o600);
    assert!(!stale.exists(), "a dead run's .part file was left");
    let fifo = d.join("pipe.md");
    assert!(Command::new("mkfifo").arg(&fifo).status().unwrap().success());
    for input in [Path::new("/dev/zero"), fifo.as_path()] {
        let r = mdd(&["--render", out.to_str().unwrap(), "--cols", "20", "--rows", "5"], input);
        assert_eq!(r.status.code(), Some(1), "{}", input.display());
        assert!(String::from_utf8_lossy(&r.stderr).contains("isn't a regular file"));
    }
    let _ = std::fs::remove_dir_all(&d);
}
