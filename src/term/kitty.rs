use std::ffi::{CStr, CString};
use std::fmt::Write as _;
use std::fs::File;
use std::io::Write as _;
use std::os::fd::{AsRawFd, FromRawFd};
use std::path::Path;

use crate::tmp::{self, write_private};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Medium {
    Shm,
    Temp,
    Direct,
    Zlib,
}

impl Medium {
    pub fn inline(self) -> bool {
        matches!(self, Medium::Direct | Medium::Zlib)
    }
}

pub const TILE_BYTES: usize = 8 << 20;
const _: () = assert!(TILE_BYTES >= 1920 * 1080 * 4, "a screen of several tiles comes in a strip at a time");
/// Ghostty (`graphics_image.zig`) and herdr's libghostty-vt refuse an image taller or wider than this many pixels.
pub const MAX_IMAGE_SIDE: u32 = 10_000;

/// The most rows of `cell_h` px a tile `width` px wide may take: under `TILE_BYTES` and `MAX_IMAGE_SIDE`.
pub fn tile_rows(width: u32, cell_h: u32) -> u32 {
    (TILE_BYTES as u32 / (width.max(1) * 4) / cell_h).min(MAX_IMAGE_SIDE / cell_h)
}

/// Rex keeps 128 MiB of images per pane and drops the oldest past that without telling. The limit leaves room for
/// one more tile, which is sent before the tiles it replaces are freed.
pub fn storage_limit(herdr: bool, rex: bool) -> usize {
    if herdr {
        56 << 20
    } else if rex {
        (128 << 20) - TILE_BYTES
    } else {
        300 << 20
    }
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn base64(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (u32::from(c[0]) << 16) | (u32::from(*c.get(1).unwrap_or(&0)) << 8) | u32::from(*c.get(2).unwrap_or(&0));
        out.push(B64[(n >> 18) as usize & 63] as char);
        out.push(B64[(n >> 12) as usize & 63] as char);
        out.push(if c.len() > 1 { B64[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if c.len() > 2 { B64[n as usize & 63] as char } else { '=' });
    }
    out
}

pub struct Shm {
    name: String,
    ptr: *mut u8,
    len: usize,
    owned: bool,
}

impl Shm {
    pub fn create(name: String, len: usize) -> Option<Shm> {
        let c = CString::new(name.as_str()).ok()?;
        let file = shm_open(&c, libc::O_CREAT | libc::O_RDWR | libc::O_EXCL)?;
        let len = if file.set_len(len as u64).is_ok() { len } else { 0 };
        let shm = Shm::map(&file, name, len, true);
        if shm.is_none() {
            unlink(&c);
        }
        shm
    }

    #[cfg(test)]
    pub fn open(name: &str) -> Option<Shm> {
        let file = shm_open(&CString::new(name).ok()?, libc::O_RDWR)?;
        let len = file.metadata().map_or(0, |m| m.len() as usize);
        Shm::map(&file, name.to_string(), len, false)
    }

    fn map(file: &File, name: String, len: usize, owned: bool) -> Option<Shm> {
        if len == 0 {
            return None;
        }
        // SAFETY: a new shared mapping of an open fd, which no Rust reference can alias yet.
        let p = unsafe { libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, file.as_raw_fd(), 0) };
        (p != libc::MAP_FAILED).then(|| Shm { name, ptr: p.cast(), len, owned })
    }

    /// Removes the name now and keeps the mapping, so a kill can't leave the object behind.
    /// Only for memory that no other process opens by name after this.
    pub fn unlink(&mut self) {
        if std::mem::take(&mut self.owned) {
            shm_unlink(&self.name);
        }
    }

    pub fn hand_off(mut self) -> String {
        self.owned = false;
        std::mem::take(&mut self.name)
    }
}

// SAFETY: the mapping belongs to this value alone, like a Box<[u8]>, so another thread may own it.
unsafe impl Send for Shm {}

impl std::ops::Deref for Shm {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        // SAFETY: ptr maps len bytes until drop. The only other mapping is the terminal's, which only reads it.
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
}

impl std::ops::DerefMut for Shm {
    fn deref_mut(&mut self) -> &mut [u8] {
        // SAFETY: ptr maps len bytes until drop, and &mut self is the only reference in this process; other
        // processes write only while this side waits for their reply.
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
    }
}

impl Drop for Shm {
    fn drop(&mut self) {
        // SAFETY: ptr and len are the mapping map made, and no reference to it outlives self.
        unsafe { libc::munmap(self.ptr.cast(), self.len) };
        if self.owned {
            shm_unlink(&self.name);
        }
    }
}

pub fn shm_name() -> String {
    static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    format!("/mddog-{:08x}-{}", crate::tmp::nonce() as u32, SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
}

pub fn shm_write(name: &str, data: &[u8]) -> bool {
    Shm::create(name.to_string(), data.len())
        .map(|mut m| {
            m.copy_from_slice(data);
            m.hand_off();
        })
        .is_some()
}

pub fn shm_unlink(name: &str) {
    if let Ok(c) = CString::new(name) {
        unlink(&c);
    }
}

fn unlink(c: &CStr) {
    // SAFETY: c is a NUL-terminated string that outlives the call.
    unsafe { libc::shm_unlink(c.as_ptr()) };
}

/// Opens a shared memory object as a File, which then sizes, stats, and closes it.
fn shm_open(c: &CStr, flags: libc::c_int) -> Option<File> {
    // SAFETY: c is a NUL-terminated string, and the mode is a plain integer that shm_open reads only with O_CREAT.
    let fd = unsafe { libc::shm_open(c.as_ptr(), flags, 0o600) };
    // SAFETY: shm_open returned a new fd that nothing else owns.
    (fd >= 0).then(|| unsafe { File::from_raw_fd(fd) })
}

pub fn temp_path(tag: &str) -> String {
    tmp::graphics_file(tag).to_string_lossy().into_owned()
}

pub fn transmit(out: &mut Vec<u8>, medium: Medium, id: u32, width: usize, height: usize, rgba: Shm, seq: u64) -> Medium {
    if medium == Medium::Shm {
        let len = rgba.len();
        let _ = write!(out, "\x1b_Ga=t,f=32,s={width},v={height},t=s,S={len},i={id},q=2;{}\x1b\\", base64(rgba.hand_off().as_bytes()));
        return Medium::Shm;
    }
    if medium == Medium::Temp {
        let path = temp_path(&seq.to_string());
        if write_private(Path::new(&path), &rgba).is_ok() {
            let _ = write!(out, "\x1b_Ga=t,f=32,s={width},v={height},t=t,i={id},q=2;{}\x1b\\", base64(path.as_bytes()));
            return Medium::Temp;
        }
    }
    let (payload, format) = if medium == Medium::Zlib {
        (miniz_oxide::deflate::compress_to_vec_zlib(&rgba, 1), format!("f=32,s={width},v={height},o=z"))
    } else if let Some(png) = png(width, height, &rgba) {
        (png, "f=100".to_string())
    } else {
        (rgba.to_vec(), format!("f=32,s={width},v={height}"))
    };
    let encoded = base64(&payload);
    let chunks: Vec<&[u8]> = encoded.as_bytes().chunks(4096).collect();
    for (i, c) in chunks.iter().enumerate() {
        let more = u8::from(i + 1 < chunks.len());
        let chunk = std::str::from_utf8(c).unwrap_or("");
        if i == 0 {
            let _ = write!(out, "\x1b_Ga=t,{format},t=d,i={id},q=2,m={more};{chunk}\x1b\\");
        } else {
            let _ = write!(out, "\x1b_Gm={more};{chunk}\x1b\\");
        }
    }
    medium
}

pub fn png(width: usize, height: usize, rgba: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut enc = png::Encoder::new(&mut out, u32::try_from(width).ok()?, u32::try_from(height).ok()?);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    enc.set_compression(png::Compression::Fast);
    enc.write_header().ok()?.write_image_data(rgba).ok()?;
    Some(out)
}

pub struct Place {
    pub id: u32,
    pub row: u32,
    pub col: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub cols: u32,
    pub rows: u32,
    pub z: u32,
}

pub fn place(out: &mut String, p: &Place) {
    let _ = write!(out, "\x1b[{};{}H\x1b_Ga=p,i={},p=1,x=0,y={},w={},h={},c={},r={},C=1,", p.row + 1, p.col + 1, p.id, p.y, p.width, p.height, p.cols, p.rows);
    if p.z != 0 {
        let _ = write!(out, "z={},", p.z);
    }
    // Errors only, so a placement of an image the terminal dropped answers ENOENT.
    out.push_str("q=1\x1b\\");
}

/// The image a graphics reply says is missing, from the `ENOENT` a terminal answers a placement of an image it
/// no longer holds. `apc` is the reply between `ESC _` and its ST.
pub fn gone(apc: &str) -> Option<u32> {
    let (keys, msg) = apc.strip_prefix('G')?.split_once(';')?;
    if !msg.starts_with("ENOENT") {
        return None;
    }
    keys.split(',').find_map(|k| k.strip_prefix("i=")?.parse().ok())
}

/// The id that ends a check. No image has it, so the terminal answers ENOENT once it has read the whole check.
pub const END_CHECK: u32 = u32::MAX;

/// Asks whether the terminal still holds image `id`: places it in one cell as placement 2, then removes that.
/// Only a missing image answers, with ENOENT.
pub fn check(out: &mut String, id: u32) {
    let _ = write!(out, "\x1b[1;1H\x1b_Ga=p,i={id},p=2,c=1,r=1,C=1,q=1\x1b\\\x1b_Ga=d,d=i,i={id},p=2,q=2\x1b\\");
}

pub fn unplace(out: &mut String, id: u32) {
    let _ = write!(out, "\x1b_Ga=d,d=i,i={id},p=1,q=2\x1b\\");
}

pub fn free(out: &mut String, id: u32) {
    let _ = write!(out, "\x1b_Ga=d,d=I,i={id},q=2\x1b\\");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_rfc4648() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn unlink_keeps_the_mapping() {
        let mut shm = Shm::create(shm_name(), 4).unwrap();
        shm.copy_from_slice(b"abcd");
        shm.unlink();
        assert!(Shm::open(&shm.name).is_none());
        assert_eq!(&shm[..], b"abcd");
    }

    #[test]
    fn direct_sends_png() {
        let rgba: Vec<u8> = (0..3 * 2 * 4).map(|i| i as u8 * 10).collect();
        let mut shm = Shm::create(shm_name(), rgba.len()).unwrap();
        shm.copy_from_slice(&rgba);
        let name = shm.name.clone();
        let mut out = Vec::new();
        assert_eq!(transmit(&mut out, Medium::Direct, 7, 3, 2, shm, 0), Medium::Direct);
        assert!(Shm::open(&name).is_none(), "an object that was not handed off is unlinked");
        let out = String::from_utf8(out).unwrap();
        let payload = out.strip_prefix("\x1b_Ga=t,f=100,t=d,i=7,q=2,m=0;").and_then(|p| p.strip_suffix("\x1b\\")).unwrap();
        let mut reader = png::Decoder::new(std::io::Cursor::new(unbase64(payload))).read_info().unwrap();
        let mut back = vec![0; reader.output_buffer_size().unwrap()];
        reader.next_frame(&mut back).unwrap();
        assert_eq!(back, rgba);
    }

    #[test]
    fn zlib_sends_deflated_rgba_which_tmux_decodes_without_libpng() {
        let rgba: Vec<u8> = (0..3 * 2 * 4).map(|i| i as u8 * 10).collect();
        let mut shm = Shm::create(shm_name(), rgba.len()).unwrap();
        shm.copy_from_slice(&rgba);
        let mut out = Vec::new();
        assert_eq!(transmit(&mut out, Medium::Zlib, 7, 3, 2, shm, 0), Medium::Zlib);
        let out = String::from_utf8(out).unwrap();
        let payload = out.strip_prefix("\x1b_Ga=t,f=32,s=3,v=2,o=z,t=d,i=7,q=2,m=0;").and_then(|p| p.strip_suffix("\x1b\\")).unwrap();
        assert_eq!(miniz_oxide::inflate::decompress_to_vec_zlib(&unbase64(payload)).unwrap(), rgba);
    }

    #[test]
    fn placement_uses_explicit_size_and_cursor() {
        let mut s = String::new();
        place(&mut s, &Place { id: 7, row: 2, col: 0, y: 38, width: 1292, height: 76, cols: 68, rows: 2, z: 0 });
        assert_eq!(s, "\x1b[3;1H\x1b_Ga=p,i=7,p=1,x=0,y=38,w=1292,h=76,c=68,r=2,C=1,q=1\x1b\\");
        s.clear();
        place(&mut s, &Place { id: 8, row: 2, col: 0, y: 0, width: 1292, height: 76, cols: 68, rows: 2, z: 1 });
        assert_eq!(s, "\x1b[3;1H\x1b_Ga=p,i=8,p=1,x=0,y=0,w=1292,h=76,c=68,r=2,C=1,z=1,q=1\x1b\\");
    }

    #[test]
    fn a_missing_image_reply_names_the_image() {
        assert_eq!(gone("Gi=26,p=1;ENOENT: image not found"), Some(26));
        assert_eq!(gone("Gi=7,p=1;ENOENT:Put command refers to non-existent image with id: 7 and number: 0"), Some(7));
        assert_eq!(gone("Gi=4001;OK"), None);
        assert_eq!(gone("Gi=9,p=1;EINVAL: bad placement"), None);
        assert_eq!(gone("Ga=p;ENOENT: no id"), None);
    }

    #[test]
    fn a_check_places_the_image_in_one_cell_and_removes_it() {
        let mut s = String::new();
        check(&mut s, 7);
        assert_eq!(s, "\x1b[1;1H\x1b_Ga=p,i=7,p=2,c=1,r=1,C=1,q=1\x1b\\\x1b_Ga=d,d=i,i=7,p=2,q=2\x1b\\");
    }

    #[test]
    fn unplace_names_the_placement_so_the_image_stays() {
        // iTerm2 frees the image on d=i without p, as if it were d=I.
        let mut s = String::new();
        unplace(&mut s, 7);
        assert_eq!(s, "\x1b_Ga=d,d=i,i=7,p=1,q=2\x1b\\");
    }

    #[test]
    fn direct_splits_a_large_png_into_chunks() {
        let mut x = 0x2545_f491u32;
        let rgba: Vec<u8> = (0..64 * 64 * 4)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                x as u8
            })
            .collect();
        let mut shm = Shm::create(shm_name(), rgba.len()).unwrap();
        shm.copy_from_slice(&rgba);
        let mut out = Vec::new();
        assert_eq!(transmit(&mut out, Medium::Direct, 9, 64, 64, shm, 0), Medium::Direct);
        let out = String::from_utf8(out).unwrap();
        let chunks: Vec<(&str, &str)> = out.split("\x1b\\").filter(|c| !c.is_empty()).map(|c| c.strip_prefix("\x1b_G").unwrap().split_once(';').unwrap()).collect();
        assert!(chunks.len() > 2, "{}", chunks.len());
        let mut payload = String::new();
        for (i, (keys, data)) in chunks.iter().enumerate() {
            let last = i + 1 == chunks.len();
            assert_eq!(keys.contains("m=0"), last, "chunk {i}: {keys}");
            assert_eq!(keys.contains("m=1"), !last, "chunk {i}: {keys}");
            assert_eq!(keys.contains("a=t") && keys.contains("f=100"), i == 0, "chunk {i}: {keys}");
            assert!(data.len() <= 4096, "chunk {i}: {}", data.len());
            payload.push_str(data);
        }
        let bytes = unbase64(&payload);
        let mut reader = png::Decoder::new(std::io::Cursor::new(bytes)).read_info().unwrap();
        let mut back = vec![0; reader.output_buffer_size().unwrap()];
        reader.next_frame(&mut back).unwrap();
        assert_eq!(back, rgba);
    }

    fn unbase64(s: &str) -> Vec<u8> {
        let val = |c: u8| B64.iter().position(|&b| b == c).unwrap() as u32;
        s.as_bytes()
            .chunks(4)
            .flat_map(|q| {
                let n = q.iter().fold(0u32, |n, &c| (n << 6) | if c == b'=' { 0 } else { val(c) });
                let keep = 3 - q.iter().filter(|&&c| c == b'=').count();
                n.to_be_bytes()[1..1 + keep].to_vec()
            })
            .collect::<Vec<u8>>()
    }
}
