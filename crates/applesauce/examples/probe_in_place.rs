//! Probe for how the running kernel/filesystem handles in-place compression.
//!
//! See <https://github.com/Dr-Emann/applesauce/issues/273>. APFS is closed source, so the only way
//! to find out whether `fcntl(F_MAKECOMPRESSED)` and its possible alternatives work there is to try
//! them. This reports what happens rather than asserting anything: it exits successfully even if
//! nothing is supported.
//!
//! ```text
//! cargo run -p applesauce --example probe_in_place -- [DIR] [STRESS_SECONDS]
//! ```
//!
//! 0 stress seconds skips the stress test.
//!
//! Only files inside a new temp dir in `DIR` (default: the system temp dir) are touched.

use std::collections::BTreeMap;
use std::ffi::{CStr, CString};
use std::fmt::Display;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::macos::fs::MetadataExt as _;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, MetadataExt as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Barrier;
use std::time::{Duration, Instant, UNIX_EPOCH};
use std::{env, hint, mem, ptr, thread};

const F_MAKECOMPRESSED: libc::c_int = 80;
const F_BARRIERFSYNC: libc::c_int = 85;
// _IOWR('A', 20, struct fsioc_cas_bsdflags)
const FSIOC_CAS_BSDFLAGS: libc::c_ulong = 0xC00C_4114;
// _IOWR('A', 21, uint32_t)
const FSIOC_FD_ONLY_OPEN_ONCE: libc::c_ulong = 0xC004_4115;

const DECMPFS: &CStr = c"com.apple.decmpfs";
const RSRC: &CStr = c"com.apple.ResourceFork";
const BLOCK: usize = 64 * 1024;
const LEN: usize = 200_000;
const PAIRS: usize = 3;

extern "C" {
    fn ffsctl(
        fd: libc::c_int,
        request: libc::c_ulong,
        data: *mut libc::c_void,
        options: libc::c_uint,
    ) -> libc::c_int;
}

#[repr(C)]
struct CasBsdFlags {
    expected: u32,
    new: u32,
    actual: u32,
}

fn check(rc: libc::c_int) -> io::Result<()> {
    if rc == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn errno_name(e: &io::Error) -> String {
    let name = match e.raw_os_error() {
        Some(libc::EPERM) => "EPERM",
        Some(libc::EBADF) => "EBADF",
        Some(libc::EACCES) => "EACCES",
        Some(libc::EBUSY) => "EBUSY",
        Some(libc::EINVAL) => "EINVAL",
        Some(libc::ENOTTY) => "ENOTTY",
        Some(libc::ENOTSUP) => "ENOTSUP",
        Some(libc::ESTALE) => "ESTALE",
        Some(libc::EAGAIN) => "EAGAIN",
        Some(libc::ENOENT) => "ENOENT",
        _ => return e.to_string(),
    };
    name.to_owned()
}

fn show<T: Display>(r: &io::Result<T>) -> String {
    match r {
        Ok(v) => v.to_string(),
        Err(e) => errno_name(e),
    }
}

fn show_ok(r: &io::Result<()>) -> String {
    show(&r.as_ref().map(|()| "ok").map_err(clone_err))
}

fn clone_err(e: &io::Error) -> io::Error {
    match e.raw_os_error() {
        Some(code) => io::Error::from_raw_os_error(code),
        None => io::Error::other(e.to_string()),
    }
}

fn cstr(path: &Path) -> CString {
    CString::new(path.as_os_str().as_bytes()).unwrap()
}

fn make_compressed(f: &File, gen: u32) -> io::Result<()> {
    // SAFETY: fd is valid, the argument is passed by value
    check(unsafe { libc::fcntl(f.as_raw_fd(), F_MAKECOMPRESSED, libc::c_ulong::from(gen)) })
}

fn sync(f: &File, cmd: Option<libc::c_int>) -> io::Result<()> {
    match cmd {
        // SAFETY: fd is valid, these commands take no argument
        Some(cmd) => check(unsafe { libc::fcntl(f.as_raw_fd(), cmd) }),
        // SAFETY: fd is valid
        None => check(unsafe { libc::fsync(f.as_raw_fd()) }),
    }
}

/// The write generation counter, or `ENOTSUP` if the filesystem doesn't return it
fn gen_count(f: &File) -> io::Result<u32> {
    // SAFETY: attrlist is plain old data
    let mut attrs: libc::attrlist = unsafe { mem::zeroed() };
    attrs.bitmapcount = libc::ATTR_BIT_MAP_COUNT;
    attrs.commonattr = libc::ATTR_CMN_RETURNED_ATTRS | libc::ATTR_CMN_GEN_COUNT;
    // length, attribute_set_t (5 words), gen count
    let mut buf = [0u32; 7];
    // SAFETY: both pointers are valid, and the size matches the buffer
    check(unsafe {
        libc::fgetattrlist(
            f.as_raw_fd(),
            ptr::from_mut(&mut attrs).cast(),
            buf.as_mut_ptr().cast(),
            size_of_val(&buf),
            libc::FSOPT_ATTR_CMN_EXTENDED,
        )
    })?;
    if buf[1] & libc::ATTR_CMN_GEN_COUNT == 0 {
        return Err(io::Error::from_raw_os_error(libc::ENOTSUP));
    }
    Ok(buf[6])
}

/// `make_compressed`, for when the gencount may read as 0 because the file is mapped
///
/// Guesses the real one: a wrong guess fails with `ESTALE`. Only works for files that are new
/// enough to have a low count.
fn make_compressed_any_gen(f: &File) -> io::Result<()> {
    (0..64)
        .map(|gen| make_compressed(f, gen))
        .find(|r| !matches!(r, Err(e) if e.raw_os_error() == Some(libc::ESTALE)))
        .unwrap_or_else(|| Err(io::Error::from_raw_os_error(libc::ESTALE)))
}

fn cas_flags(f: &File, expected: u32, new: u32) -> io::Result<()> {
    let mut cas = CasBsdFlags {
        expected,
        new,
        actual: !0,
    };
    // SAFETY: fd is valid, and data points to the struct this ioctl expects
    check(unsafe {
        ffsctl(
            f.as_raw_fd(),
            FSIOC_CAS_BSDFLAGS,
            ptr::from_mut(&mut cas).cast(),
            0,
        )
    })?;
    if cas.actual != expected {
        return Err(io::Error::other(format!(
            "flags mismatch (actual {:#x})",
            cas.actual
        )));
    }
    Ok(())
}

fn only_open_once(f: &File) -> io::Result<()> {
    let mut arg = 0u32;
    // SAFETY: fd is valid, and data points to the u32 this ioctl expects
    check(unsafe {
        ffsctl(
            f.as_raw_fd(),
            FSIOC_FD_ONLY_OPEN_ONCE,
            ptr::from_mut(&mut arg).cast(),
            0,
        )
    })
}

fn fchflags(f: &File, flags: u32) -> io::Result<()> {
    // SAFETY: fd is valid
    check(unsafe { libc::fchflags(f.as_raw_fd(), flags) })
}

fn rename_swap(a: &Path, b: &Path) -> io::Result<()> {
    let (a, b) = (cstr(a), cstr(b));
    // SAFETY: both are valid, null terminated strings
    check(unsafe { libc::renamex_np(a.as_ptr(), b.as_ptr(), libc::RENAME_SWAP) })
}

fn set_xattr(f: &File, name: &CStr, data: &[u8], offset: usize) -> io::Result<()> {
    // SAFETY: fd, name, and data are all valid
    check(unsafe {
        libc::fsetxattr(
            f.as_raw_fd(),
            name.as_ptr(),
            data.as_ptr().cast(),
            data.len(),
            u32::try_from(offset).unwrap(),
            libc::XATTR_SHOWCOMPRESSION,
        )
    })
}

fn remove_xattr(f: &File, name: &CStr) -> io::Result<()> {
    // SAFETY: fd and name are valid
    check(unsafe { libc::fremovexattr(f.as_raw_fd(), name.as_ptr(), libc::XATTR_SHOWCOMPRESSION) })
}

struct Mapping(*mut libc::c_void, usize);

impl Mapping {
    fn new(f: &File, len: usize, prot: libc::c_int) -> io::Result<Self> {
        // SAFETY: requesting a new mapping of a valid fd
        let p = unsafe {
            libc::mmap(
                ptr::null_mut(),
                len,
                prot,
                libc::MAP_SHARED,
                f.as_raw_fd(),
                0,
            )
        };
        if p == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(p, len))
    }

    fn poke(&self, byte: u8) {
        // SAFETY: only called on writable mappings, which are at least one byte long
        unsafe { self.0.cast::<u8>().write_volatile(byte) }
    }

    fn sync(&self) -> io::Result<()> {
        // SAFETY: this is a valid mapping of this length
        check(unsafe { libc::msync(self.0, self.1, libc::MS_SYNC) })
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: we own this mapping
        unsafe { libc::munmap(self.0, self.1) };
    }
}

fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i ^ (i >> 8) ^ 0x5A) as u8).collect()
}

/// LZVN decmpfs data, using only "stored" blocks, so the probe doesn't depend on a compressor.
///
/// Returns the decmpfs xattr, and the resource fork
fn payload(data: &[u8]) -> (Vec<u8>, Option<Vec<u8>>) {
    const STORED: u8 = 0x06;
    let inline = data.len() < 3000;
    let mut xattr = b"fpmc".to_vec();
    xattr.extend(if inline { 7u32 } else { 8u32 }.to_le_bytes());
    xattr.extend((data.len() as u64).to_le_bytes());
    if inline {
        xattr.push(STORED);
        xattr.extend(data);
        return (xattr, None);
    }

    let mut offset = (data.len().div_ceil(BLOCK) + 1) * 4;
    let mut fork = Vec::with_capacity(offset + data.len() + data.len() / BLOCK + 1);
    fork.extend((offset as u32).to_le_bytes());
    for block in data.chunks(BLOCK) {
        offset += block.len() + 1;
        fork.extend((offset as u32).to_le_bytes());
    }
    for block in data.chunks(BLOCK) {
        fork.push(STORED);
        fork.extend(block);
    }
    (xattr, Some(fork))
}

/// Write the compressed form of `data` next to the existing data fork
fn prepare(f: &File, data: &[u8]) -> io::Result<()> {
    let (xattr, fork) = payload(data);
    if let Some(fork) = fork {
        set_xattr(f, RSRC, &fork, 0)?;
    }
    set_xattr(f, DECMPFS, &xattr, 0)
}

fn unprepare(f: &File) {
    let _ = remove_xattr(f, DECMPFS);
    let _ = remove_xattr(f, RSRC);
}

fn open_rw(path: &Path) -> io::Result<File> {
    OpenOptions::new().read(true).write(true).open(path)
}

fn read_all(f: &File, len: usize) -> io::Result<Vec<u8>> {
    let mut buf = vec![0; len];
    f.read_exact_at(&mut buf, 0)?;
    Ok(buf)
}

fn describe(path: &Path, expected: &[u8]) -> String {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) => return format!("stat failed: {}", errno_name(&e)),
    };
    let content = match fs::read(path) {
        Ok(data) if data == expected => "INTACT".to_owned(),
        Ok(data) if data.is_empty() => "EMPTY (data lost)".to_owned(),
        Ok(data) if data.iter().all(|&b| b == 0) => "ALL ZEROS (data lost)".to_owned(),
        Ok(_) => "DIFFERENT".to_owned(),
        Err(e) => format!("read failed: {}", errno_name(&e)),
    };
    format!(
        "compressed={} size={} blocks={} content={content}",
        meta.st_flags() & libc::UF_COMPRESSED != 0,
        meta.len(),
        meta.blocks(),
    )
}

struct Probe {
    dir: PathBuf,
    data: Vec<u8>,
}

fn line(label: &str, value: impl Display) {
    println!("  {label:<52} {value}");
}

impl Probe {
    fn section(&self, title: &str, f: impl FnOnce(&Self) -> io::Result<()>) {
        println!("\n## {title}");
        if let Err(e) = f(self) {
            line("PROBE STOPPED EARLY", errno_name(&e));
        }
    }

    fn file(&self, name: &str) -> io::Result<PathBuf> {
        let path = self.dir.join(name);
        fs::write(&path, &self.data)?;
        Ok(path)
    }

    fn compressed_file(&self, name: &str) -> io::Result<PathBuf> {
        let path = self.dir.join(name);
        write_compressed(&path, &self.data)?;
        Ok(path)
    }

    fn payload_control(&self) -> io::Result<()> {
        let path = self.compressed_file("control")?;
        line("new file + fchflags", describe(&path, &self.data));
        Ok(())
    }

    fn gen_count(&self) -> io::Result<()> {
        let path = self.file("gen")?;
        let f = open_rw(&path)?;
        let mut last = gen_count(&f);
        line("initial", show(&last));
        let mut step = |label: &str, r: io::Result<()>| {
            let now = gen_count(&f);
            let change = match (&last, &now) {
                (Ok(a), Ok(b)) => format!("{a} -> {b} ({:+})", i64::from(*b) - i64::from(*a)),
                _ => show(&now),
            };
            line(label, format!("{change} [op: {}]", show_ok(&r)));
            last = now;
        };
        step("no-op", Ok(()));
        step("same-size write", f.write_all_at(b"x", 0));
        step("two writes", {
            f.write_all_at(b"y", 0)
                .and_then(|()| f.write_all_at(b"z", 9))
        });
        step("same write through another fd", {
            open_rw(&path).and_then(|f| f.write_all_at(b"x", 0))
        });
        step("fsync", sync(&f, None));
        step("resource fork, one call", set_xattr(&f, RSRC, &[1; 300], 0));
        step("resource fork, second call", {
            set_xattr(&f, RSRC, &[1; 300], 300)
        });
        step(
            "resource fork, 1MiB call",
            set_xattr(&f, RSRC, &vec![1; 1 << 20], 0),
        );
        step("decmpfs xattr", set_xattr(&f, DECMPFS, &[1; 100], 0));
        step(
            "unrelated xattr",
            set_xattr(&f, c"applesauce.probe", b"x", 0),
        );
        step("remove decmpfs xattr", remove_xattr(&f, DECMPFS));
        step("remove resource fork", remove_xattr(&f, RSRC));
        step("fchmod", {
            fs::metadata(&path).and_then(|m| f.set_permissions(m.permissions()))
        });
        step("set mtime", f.set_modified(UNIX_EPOCH));
        let moved = self.dir.join("gen-moved");
        step("rename", fs::rename(&path, &moved));
        let other = self.file("gen-other")?;
        step("RENAME_SWAP", rename_swap(&moved, &other));
        let map = Mapping::new(&f, LEN, libc::PROT_READ)?;
        step("mapped read-only", Ok(()));
        drop(map);
        step("unmapped", Ok(()));
        let map = Mapping::new(&f, LEN, libc::PROT_READ | libc::PROT_WRITE)?;
        step("mapped writable (expect 0)", Ok(()));
        map.poke(b'q');
        step("written through mapping", Ok(()));
        drop(map);
        step("unmapped", Ok(()));
        step("fsync after unmap", sync(&f, None));
        Ok(())
    }

    fn make_compressed_basic(&self) -> io::Result<()> {
        for (label, len, write) in [
            ("resource fork, O_RDWR fd", LEN, true),
            ("resource fork, O_RDONLY fd", LEN, false),
            ("inline xattr, O_RDWR fd", 2000, true),
        ] {
            let data = &self.data[..len];
            let path = self.dir.join("basic");
            let _ = fs::remove_file(&path);
            fs::write(&path, data)?;
            let f = OpenOptions::new().read(true).write(write).open(&path)?;
            prepare(&f, data)?;
            sync(&f, None)?;
            f.set_modified(UNIX_EPOCH + Duration::from_secs(1_000_000_000))?;
            let before = f.metadata()?;
            let gen = gen_count(&f);
            // Still worth calling without a gencount, to see whether it's recognized
            let r = make_compressed(&f, *gen.as_ref().unwrap_or(&1));
            line(label, format!("{} [gen {}]", show_ok(&r), show(&gen)));
            line("  result", describe(&path, data));
            let after = fs::metadata(&path)?;
            line("  same inode", before.ino() == after.ino());
            line("  mtime kept", before.modified()? == after.modified()?);
            line("  gen after", show(&gen_count(&f)));
            line(
                "  same fd reads",
                show(&read_all(&f, len).map(|d| if d == data { "INTACT" } else { "DIFFERENT" })),
            );
            if r.is_ok() && write {
                line(
                    "  write through our old fd",
                    show_ok(&f.write_all_at(b"!", 0)),
                );
                line("  after that write", describe(&path, data));
                line(
                    "  second call",
                    show_ok(&make_compressed(&f, gen_count(&f)?)),
                );
            }
        }
        Ok(())
    }

    /// Prepare a file, let `interfere` do something, and then try to commit
    ///
    /// The generation count is read before `interfere` runs.
    fn commit_after<T>(
        &self,
        label: &str,
        interfere: impl FnOnce(&Path, &File) -> io::Result<T>,
    ) -> io::Result<()> {
        let path = self.dir.join("commit");
        let _ = fs::remove_file(&path);
        fs::write(&path, &self.data)?;
        let f = open_rw(&path)?;
        prepare(&f, &self.data)?;
        sync(&f, None)?;
        let gen = gen_count(&f).unwrap_or(1);
        let held = interfere(&path, &f)?;
        let r = make_compressed(&f, gen);
        line(label, show_ok(&r));
        line("  result", describe(&path, &self.data));
        drop(held);
        Ok(())
    }

    fn make_compressed_conflicts(&self) -> io::Result<()> {
        self.commit_after("nothing (control)", |_, _| Ok(()))?;
        self.commit_after("stale gencount (expect ESTALE)", |_, f| {
            // Write back the same byte, so content=INTACT still means nothing was lost
            f.write_all_at(&self.data[..1], 0)
        })?;
        self.commit_after("write by another fd, closed (expect ESTALE)", |p, _| {
            open_rw(p)?.write_all_at(&self.data[..1], 0)
        })?;
        self.commit_after("open O_RDONLY elsewhere (expect EBUSY)", |p, _| {
            File::open(p)
        })?;
        self.commit_after("open O_RDWR elsewhere (expect EBUSY)", |p, _| open_rw(p))?;
        self.commit_after("dup of our fd", |_, f| f.try_clone())?;
        self.commit_after("mapped read-only, fd closed (expect EBUSY)", |p, _| {
            Mapping::new(&File::open(p)?, LEN, libc::PROT_READ)
        })?;
        self.commit_after("mapped writable, fd closed (expect EBUSY)", |p, _| {
            Mapping::new(&open_rw(p)?, LEN, libc::PROT_READ | libc::PROT_WRITE)
        })?;
        self.commit_after("another file renamed over path (expect INTACT)", |p, _| {
            let new = self.file("replacement")?;
            fs::rename(new, p)
        })?;
        self.commit_after("UF_IMMUTABLE set (expect EINVAL)", |p, f| {
            fchflags(f, libc::UF_IMMUTABLE)?;
            Ok(Unflag(p.to_owned()))
        })?;
        self.commit_after("no decmpfs xattr", |_, f| remove_xattr(f, DECMPFS))?;
        self.commit_after("garbage decmpfs xattr", |_, f| {
            set_xattr(f, DECMPFS, &[1; 100], 0)
        })?;
        Ok(())
    }

    /// What another process sees if it has the file open or mapped while we commit
    fn held_across_commit(&self) -> io::Result<()> {
        let setup = |name: &str| -> io::Result<(PathBuf, File)> {
            let path = self.file(name)?;
            let f = File::open(&path)?;
            prepare(&f, &self.data)?;
            Ok((path, f))
        };
        let commit = |f: &File| make_compressed(f, gen_count(f)?);
        let mut changed = self.data.clone();
        changed[0] = b'!';

        let (path, f) = setup("held-fd")?;
        let other = open_rw(&path)?;
        line("held O_RDWR fd: commit", show_ok(&commit(&f)));
        line("  read through it", {
            let r = read_all(&other, LEN);
            show(&r.map(|d| {
                if d == self.data {
                    "INTACT"
                } else {
                    "DIFFERENT"
                }
            }))
        });
        let r = other.write_all_at(b"!", 0);
        line("  write through it", show_ok(&r));
        let expected = if r.is_ok() { &changed } else { &self.data };
        line(
            "  file (INTACT = nothing silently lost)",
            describe(&path, expected),
        );
        line(
            "  someone else opens it O_RDWR",
            show_ok(&open_rw(&path).map(drop)),
        );
        line(
            "  write through held fd now",
            show_ok(&other.write_all_at(b"!", 0)),
        );
        line("  file", describe(&path, &changed));

        for touch_first in [false, true] {
            let (path, f) = setup("held-map")?;
            let map = Mapping::new(&open_rw(&path)?, LEN, libc::PROT_READ | libc::PROT_WRITE)?;
            if touch_first {
                map.poke(self.data[0]);
            }
            let gen = show(&gen_count(&f));
            let r = make_compressed_any_gen(&f);
            line(
                &format!("mapped writable, dirtied first={touch_first}: commit"),
                format!("{} [gen reads {gen}]", show_ok(&r)),
            );
            let committed = describe(&path, &self.data);
            line("  file", committed);
            map.poke(b'!');
            line("  msync after writing", show_ok(&map.sync()));
            drop(map);
            line(
                "  file (INTACT = mapped write kept)",
                describe(&path, &changed),
            );
        }
        Ok(())
    }

    fn links_and_clones(&self) -> io::Result<()> {
        let link = self.dir.join("commit-link");
        self.commit_after("hard linked file", |p, _| fs::hard_link(p, &link))?;
        line("  through the other link", describe(&link, &self.data));

        let source = self.file("clone-source")?;
        let clone = self.dir.join("clone");
        let (from, to) = (cstr(&source), cstr(&clone));
        // SAFETY: both are valid, null terminated strings
        let r = check(unsafe { libc::clonefile(from.as_ptr(), to.as_ptr(), 0) });
        line("clonefile", show_ok(&r));
        if r.is_ok() {
            let f = open_rw(&clone)?;
            prepare(&f, &self.data)?;
            let gen = gen_count(&f).unwrap_or(1);
            line("compress the clone", show_ok(&make_compressed(&f, gen)));
            line("  clone", describe(&clone, &self.data));
            line("  source", describe(&source, &self.data));
        }
        Ok(())
    }

    /// Which step, if any, stops an executable from being run again?
    ///
    /// Each step gets its own copy of the executable, since the damage sticks to the inode.
    fn executables(&self) -> io::Result<()> {
        // Anything returned is kept open until the executable was run again
        type Step = fn(&Path, &[u8]) -> io::Result<Option<File>>;
        fn compress(f: &File, data: &[u8]) -> io::Result<()> {
            let r = prepare(f, data).and_then(|()| make_compressed_any_gen(f));
            if r.is_err() {
                unprepare(f);
            }
            r
        }
        fn touch_xattrs(f: &File, data: &[u8]) -> io::Result<()> {
            prepare(f, data)?;
            unprepare(f);
            Ok(())
        }
        let steps: [(&str, Step); 9] = [
            ("nothing (control)", |_, _| Ok(None)),
            ("write + remove xattrs", |p, data| {
                touch_xattrs(&File::open(p)?, data).map(|()| None)
            }),
            ("write + remove xattrs, fd held", |p, data| {
                let f = File::open(p)?;
                touch_xattrs(&f, data).map(|()| Some(f))
            }),
            ("open O_RDWR, write + remove xattrs", |p, data| {
                drop(open_rw(p)?);
                touch_xattrs(&File::open(p)?, data).map(|()| None)
            }),
            ("open O_RDWR, fd held", |p, _| {
                drop(open_rw(p)?);
                File::open(p).map(Some)
            }),
            ("F_MAKECOMPRESSED", |p, data| {
                compress(&File::open(p)?, data).map(|()| None)
            }),
            ("open O_RDWR, F_MAKECOMPRESSED", |p, data| {
                drop(open_rw(p)?);
                compress(&File::open(p)?, data).map(|()| None)
            }),
            ("open O_RDWR, F_MAKECOMPRESSED, fd held", |p, data| {
                drop(open_rw(p)?);
                let f = File::open(p)?;
                // Refused on HFS+, but keep the fd open anyway
                let _ = compress(&f, data);
                Ok(Some(f))
            }),
            ("replaced by rename (today)", |p, data| {
                let tmp = p.with_extension("tmp");
                write_compressed(&tmp, data)?;
                fs::set_permissions(&tmp, fs::metadata(p)?.permissions())?;
                fs::rename(&tmp, p).map(|()| None)
            }),
        ];
        let exe = env::current_exe()?;
        let data = fs::read(&exe)?;
        for state in ["never run", "run before, not running", "running"] {
            println!("\n  ### {state}");
            for (i, (name, step)) in steps.iter().enumerate() {
                let path = self.dir.join(format!("exe-{}-{i}", state.len()));
                fs::copy(&exe, &path)?;
                let mut child = None;
                if state != "never run" {
                    let mut c = Command::new(&path)
                        .arg("--wait")
                        .stdin(Stdio::piped())
                        .stdout(Stdio::piped())
                        .spawn()?;
                    // Wait for it to actually be running
                    c.stdout.take().unwrap().read_exact(&mut [0])?;
                    if state == "running" {
                        child = Some(c);
                    } else {
                        drop(c.stdin.take());
                        c.wait()?;
                    }
                }
                let once = show_ok(&File::open(&path).and_then(|f| only_open_once(&f)));
                let (held, r) = match step(&path, &data) {
                    Ok(held) => (held, Ok(())),
                    Err(e) => (None, Err(e)),
                };
                line(name, format!("{} [open-once before: {once}]", show_ok(&r)));
                if let Some(mut child) = child {
                    drop(child.stdin.take());
                    line("  running process", child.wait()?);
                }
                let run = |path: &Path| {
                    let r = Command::new(path)
                        .arg("--wait")
                        .stdin(Stdio::null())
                        .output();
                    show(&r.map(|o| o.status))
                };
                line("  run again", run(&path));
                drop(held);
                line("  run again, after closing any fd", run(&path));
                line("  file", describe(&path, &data));
                // Same contents, new inode
                let copy = path.with_extension("copy");
                fs::write(&copy, fs::read(&path)?)?;
                fs::set_permissions(&copy, fs::metadata(&path)?.permissions())?;
                line("  run a copy", run(&copy));
            }
        }
        Ok(())
    }

    fn cas_flags(&self) -> io::Result<()> {
        let path = self.file("cas")?;
        let f = open_rw(&path)?;
        let flags = f.metadata()?.st_flags();
        let on = flags | libc::UF_COMPRESSED;
        line(
            "without xattr (expect EPERM)",
            show_ok(&cas_flags(&f, flags, on)),
        );
        line("  result", describe(&path, &self.data));
        line("fchflags without xattr", show_ok(&fchflags(&f, on)));
        line("  result", describe(&path, &self.data));
        prepare(&f, &self.data)?;
        line(
            "wrong expected flags",
            show_ok(&cas_flags(&f, flags | libc::UF_HIDDEN, on)),
        );
        f.set_modified(UNIX_EPOCH)?;
        line("in place, valid xattr", show_ok(&cas_flags(&f, flags, on)));
        line("  result", describe(&path, &self.data));
        line("  mtime kept", f.metadata()?.modified()? == UNIX_EPOCH);

        let path = self.file("cas-busy")?;
        let f = open_rw(&path)?;
        prepare(&f, &self.data)?;
        let other = open_rw(&path)?;
        let flags = f.metadata()?.st_flags();
        line(
            "in place, open elsewhere O_RDWR",
            show_ok(&cas_flags(&f, flags, flags | libc::UF_COMPRESSED)),
        );
        line(
            "  write through the other fd",
            show_ok(&other.write_all_at(b"!", 0)),
        );
        line("  result", describe(&path, &self.data));

        let path = self.file("fchflags")?;
        let f = open_rw(&path)?;
        prepare(&f, &self.data)?;
        line("fchflags in place, valid xattr", show_ok(&fchflags(&f, on)));
        line("  result", describe(&path, &self.data));
        Ok(())
    }

    fn open_once(&self) -> io::Result<()> {
        let path = self.file("once")?;
        let f = File::open(&path)?;
        line("one fd (expect ok)", show_ok(&only_open_once(&f)));
        let other = File::open(&path)?;
        line("two fds (expect EBUSY)", show_ok(&only_open_once(&f)));
        let map = Mapping::new(&other, LEN, libc::PROT_READ)?;
        drop(other);
        line(
            "one fd + mapping (expect EBUSY)",
            show_ok(&only_open_once(&f)),
        );
        drop(map);
        line("back to one fd (expect ok)", show_ok(&only_open_once(&f)));
        prepare(&f, &self.data)?;
        line(
            "after writing the resource fork (expect ok)",
            show_ok(&only_open_once(&f)),
        );
        Ok(())
    }

    /// In-place decompression by the kernel: issue 274
    fn kernel_decompress(&self) -> io::Result<()> {
        let path = self.compressed_file("decompress")?;
        let link = self.dir.join("decompress-link");
        fs::hard_link(&path, &link)?;
        let set = File::open(&path)?;
        set.set_modified(UNIX_EPOCH)?;
        drop(set);
        let before = fs::metadata(&path)?;
        line("before", describe(&path, &self.data));
        line("open O_RDWR", show_ok(&open_rw(&path).map(drop)));
        let after = fs::metadata(&path)?;
        line("after", describe(&path, &self.data));
        line("  other hard link", describe(&link, &self.data));
        line("  same inode", before.ino() == after.ino());
        line("  mtime kept", before.modified()? == after.modified()?);
        Ok(())
    }

    fn sync_cost(&self) -> io::Result<()> {
        const COUNT: u32 = 40;
        for (label, cmd) in [
            ("none", None),
            ("fsync", Some(None)),
            ("F_BARRIERFSYNC", Some(Some(F_BARRIERFSYNC))),
            ("F_FULLFSYNC", Some(Some(libc::F_FULLFSYNC))),
        ] {
            let mut result = Ok(());
            let start = Instant::now();
            for i in 0..COUNT {
                let f = File::create(self.dir.join(format!("sync-{i}")))?;
                f.write_all_at(&self.data, 0)?;
                if let Some(cmd) = cmd {
                    result = result.and(sync(&f, cmd));
                }
            }
            line(
                label,
                format!(
                    "{:?} per {LEN} byte file [{}]",
                    start.elapsed() / COUNT,
                    show_ok(&result)
                ),
            );
        }
        Ok(())
    }

    /// Find out which part of the race loses writes: one write and one commit per new file
    fn single_shot(&self, duration: Duration) -> io::Result<()> {
        println!("  Each round uses a new file, with one write racing one F_MAKECOMPRESSED.");
        println!("  Opening a compressed file for writing makes the kernel decompress it, so if");
        println!("  the fd was opened before the commit, decompression can't be to blame.");
        for (name, mode) in [
            ("fd opened before the race, write vs commit", Race::Write),
            ("open + write vs commit", Race::OpenAndWrite),
            ("open + write after the commit (control)", Race::After),
        ] {
            println!("\n  ### {name}");
            let mut counts = Counts::new();
            let mut damaged = Vec::new();
            let mut rng = 0x2545_F491u32;
            let start = Instant::now();
            let mut rounds = 0u64;
            while start.elapsed() < duration {
                rounds += 1;
                let path = self.dir.join("single-shot");
                let _ = fs::remove_file(&path);
                fs::write(&path, &self.data)?;
                let (outcome, damage) = self.single_shot_round(&path, mode, &mut rng, rounds)?;
                *counts.entry(outcome).or_default() += 1;
                damaged.extend(damage);
            }
            line("rounds", rounds);
            for (outcome, count) in &counts {
                println!("    {count:>7}  {outcome}");
            }
            line("rounds with damage", damaged.len());
            for damage in damaged.iter().take(10) {
                line("  DAMAGED", damage);
            }
        }
        Ok(())
    }

    fn single_shot_round(
        &self,
        path: &Path,
        mode: Race,
        rng: &mut u32,
        round: u64,
    ) -> io::Result<(String, Option<String>)> {
        let f = File::open(path)?;
        let gen = prepare_and_verify(&f)?
            .ok_or_else(|| io::Error::other("file changed without a writer"))?;
        let held = match mode {
            Race::Write => Some(open_rw(path)?),
            Race::OpenAndWrite | Race::After => None,
        };
        // Never matches the original contents
        let written = (round | 1 << 63).to_le_bytes();
        *rng ^= *rng << 13;
        *rng ^= *rng >> 17;
        *rng ^= *rng << 5;
        // Vary which side goes first, and by how much
        let commit_delay = Duration::from_nanos(u64::from(*rng % 60_000));
        let write_delay = Duration::from_nanos(u64::from((*rng >> 16) % 60_000));

        WRITER_PHASE.store(0, Ordering::Relaxed);
        COMMIT_PHASE.store(0, Ordering::Relaxed);
        ROUND.fetch_add(1, Ordering::Relaxed);
        let barrier = Barrier::new(2);
        let committed = AtomicBool::new(false);
        let (commit, write) = thread::scope(|s| {
            let writer = s.spawn(|| {
                barrier.wait();
                if mode == Race::After {
                    while !committed.load(Ordering::Acquire) {
                        hint::spin_loop();
                    }
                }
                spin(write_delay);
                WRITER_PHASE.store(1, Ordering::Relaxed);
                let open_start = Instant::now();
                let fd = match held {
                    Some(fd) => Ok(fd),
                    None => open_rw(path),
                };
                let open_end = Instant::now();
                WRITER_PHASE.store(2, Ordering::Relaxed);
                let r = fd.and_then(|fd| {
                    let r = fd.write_all_at(&written, 0);
                    WRITER_PHASE.store(3, Ordering::Relaxed);
                    r
                });
                WRITER_PHASE.store(4, Ordering::Relaxed);
                (r, open_start, open_end)
            });
            barrier.wait();
            spin(commit_delay);
            let start = Instant::now();
            COMMIT_PHASE.store(1, Ordering::Relaxed);
            let r = make_compressed(&f, gen);
            COMMIT_PHASE.store(2, Ordering::Relaxed);
            let end = Instant::now();
            committed.store(true, Ordering::Release);
            ((r, start, end), writer.join().unwrap())
        });

        let opened = if mode == Race::Write || write.2 <= commit.1 {
            "before commit"
        } else if write.1 >= commit.2 {
            "after commit"
        } else {
            "during commit"
        };
        let found = fs::read(path)?;
        let expected_rest = &self.data[8..];
        let kept = match found.get(..8) {
            Some(b) if b == written => "write kept",
            Some(b) if b == &self.data[..8] => match write.0 {
                Ok(()) => "LOST",
                Err(_) => "unchanged",
            },
            _ => "GARBAGE",
        };
        let outcome = format!(
            "opened {opened}: commit {}, write {} => {kept}",
            show_ok(&commit.0),
            show_ok(&write.0),
        );
        let damage = (found.get(8..) != Some(expected_rest)).then(|| {
            let detail = self
                .stress_damage(path)
                .unwrap_or_else(|| "INTACT when read again".to_owned());
            format!("{outcome}; first read {} bytes; {detail}", found.len())
        });
        Ok((outcome, damage))
    }

    /// Describe any damage outside of the first 8 bytes, which is all the stress test writes to
    fn stress_damage(&self, path: &Path) -> Option<String> {
        // Read twice, to tell a passing problem from lasting damage. Nothing else uses it any more.
        let look = || {
            let found = match fs::read(path) {
                Ok(found) => found,
                Err(e) => return Some(format!("read failed: {}", errno_name(&e))),
            };
            let bad: Vec<usize> = (8..LEN)
                .filter(|&i| found.get(i) != Some(&self.data[i]))
                .collect();
            let (Some(first), Some(last)) = (bad.first(), bad.last()) else {
                return (found.len() != LEN).then(|| format!("read {} bytes", found.len()));
            };
            let zeros = bad.iter().filter(|&&i| found.get(i) == Some(&0)).count();
            Some(format!(
                "read {} bytes, {} wrong in {first}..={last}, {zeros} of them zero",
                found.len(),
                bad.len(),
            ))
        };
        let first = look()?;
        thread::sleep(Duration::from_millis(100));
        let second = look().unwrap_or_else(|| "INTACT".to_owned());
        let state = match fs::metadata(path) {
            Ok(m) => format!(
                "compressed={} size={} blocks={}",
                m.st_flags() & libc::UF_COMPRESSED != 0,
                m.len(),
                m.blocks()
            ),
            Err(e) => errno_name(&e),
        };
        Some(format!("{first}; read again: {second}; {state}"))
    }

    fn stress(&self, duration: Duration) -> io::Result<()> {
        println!(
            "  {PAIRS} pairs of threads: one writes a file, and checks that its write survived,"
        );
        println!("  while the other compresses it. Any LOST write was destroyed by compressing.");
        println!("  The rename strategy is the control: it is expected to lose writes.");
        let strategies: [(&str, Strategy); 5] = [
            ("verify + rename (today, with --verify)", by_rename),
            ("F_MAKECOMPRESSED", by_make_compressed),
            ("open-once, then F_MAKECOMPRESSED", by_open_once),
            ("open-once + gencount + CAS flags", by_cas),
            ("RENAME_SWAP, check, swap back", by_swap),
        ];
        for (name, strategy) in strategies {
            println!("\n  ### {name}");
            let paths = (0..PAIRS)
                .map(|i| self.file(&format!("stress-{i}")))
                .collect::<io::Result<Vec<_>>>()?;
            let stop = AtomicBool::new(false);
            let mut outcomes = Counts::new();
            let mut report = WriterReport::default();
            thread::scope(|s| {
                let pairs: Vec<_> = paths
                    .iter()
                    .map(|path| {
                        (
                            s.spawn(|| stress_writer(path, &stop)),
                            s.spawn(|| stress_compressor(path, strategy, &stop)),
                        )
                    })
                    .collect();
                thread::sleep(duration);
                stop.store(true, Ordering::Relaxed);
                for (writer, compressor) in pairs {
                    let r = writer.join().unwrap();
                    report.writes += r.writes;
                    merge(&mut report.lost, r.lost);
                    merge(&mut report.transient, r.transient);
                    merge(&mut report.errors, r.errors);
                    merge(&mut outcomes, compressor.join().unwrap());
                }
            });
            line("compression attempts", format!("{outcomes:?}"));
            line("successful writes", report.writes);
            line(
                "LOST writes",
                format!("{} {:?}", report.lost.values().sum::<u32>(), report.lost),
            );
            line(
                "temporarily missing writes",
                format!("{:?}", report.transient),
            );
            line("writer errors", format!("{:?}", report.errors));
            // The writer only touches the first 8 bytes
            let damage: Vec<_> = paths
                .iter()
                .filter_map(|path| self.stress_damage(path))
                .collect();
            line("rest of the files intact", damage.is_empty());
            for damage in damage {
                line("  DAMAGED", damage);
            }
        }
        Ok(())
    }
}

/// What each side of the current single shot round is doing, to report where it hangs
static WRITER_PHASE: AtomicUsize = AtomicUsize::new(0);
static COMMIT_PHASE: AtomicUsize = AtomicUsize::new(0);
static ROUND: AtomicUsize = AtomicUsize::new(0);

/// Report it if the single shot test stops making progress
///
/// The hung threads may be stuck in the kernel, so nothing can be done about it.
fn watch_for_hang(done: &AtomicBool) {
    let mut last = (0, Instant::now());
    while !done.load(Ordering::Relaxed) {
        thread::sleep(Duration::from_millis(100));
        let round = ROUND.load(Ordering::Relaxed);
        if round != last.0 {
            last = (round, Instant::now());
        } else if last.1.elapsed() > Duration::from_secs(10) {
            let writer = ["not started", "in open", "in write", "in close", "done"];
            let commit = ["not started", "in F_MAKECOMPRESSED", "done"];
            line(
                "HUNG",
                format!(
                    "round {round}: writer {}, commit {}",
                    writer[WRITER_PHASE.load(Ordering::Relaxed)],
                    commit[COMMIT_PHASE.load(Ordering::Relaxed)],
                ),
            );
            return;
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Race {
    Write,
    OpenAndWrite,
    After,
}

/// Sleeping isn't precise enough to hit a window of a few microseconds
fn spin(duration: Duration) {
    let start = Instant::now();
    while start.elapsed() < duration {
        hint::spin_loop();
    }
}

/// Clear flags on drop, so that the file can be deleted
struct Unflag(PathBuf);

impl Drop for Unflag {
    fn drop(&mut self) {
        let path = cstr(&self.0);
        // SAFETY: path is a valid, null terminated string
        unsafe { libc::chflags(path.as_ptr(), 0) };
    }
}

fn write_compressed(path: &Path, data: &[u8]) -> io::Result<()> {
    let _ = fs::remove_file(path);
    let f = File::create(path)?;
    prepare(&f, data)?;
    fchflags(&f, f.metadata()?.st_flags() | libc::UF_COMPRESSED)
}

type Counts = BTreeMap<String, u32>;

fn merge(into: &mut Counts, from: Counts) {
    for (k, v) in from {
        *into.entry(k).or_default() += v;
    }
}

#[derive(Default)]
struct WriterReport {
    writes: u64,
    lost: Counts,
    transient: Counts,
    errors: Counts,
}

fn stress_compressor(path: &Path, strategy: Strategy, stop: &AtomicBool) -> Counts {
    let mut outcomes = Counts::new();
    while !stop.load(Ordering::Relaxed) {
        // Like applesauce, leave compressed files alone. In particular, never open one for
        // writing: that makes the kernel decompress it, which is a race of its own.
        if fs::metadata(path).is_ok_and(|m| m.st_flags() & libc::UF_COMPRESSED != 0) {
            thread::sleep(Duration::from_micros(50));
            continue;
        }
        let outcome = match strategy(path) {
            Ok(outcome) => outcome.to_owned(),
            Err(e) => format!("error: {}", errno_name(&e)),
        };
        *outcomes.entry(outcome).or_default() += 1;
    }
    outcomes
}

fn stress_writer(path: &Path, stop: &AtomicBool) -> WriterReport {
    let mut report = WriterReport::default();
    let mut rng = 0x2545_F491u32;
    let mut seq = 0u64;
    // Ok if the last write is there, otherwise what we saw instead
    let check_survived = |seq: u64| {
        let mut buf = [0; 8];
        let f = File::open(path).map_err(|e| format!("open: {}", errno_name(&e)))?;
        f.read_exact_at(&mut buf, 0)
            .map_err(|e| format!("read: {}", errno_name(&e)))?;
        match u64::from_le_bytes(buf) {
            found if found == seq => Ok(()),
            found if found < seq => Err("older write".to_owned()),
            _ => Err("garbage".to_owned()),
        }
    };
    while !stop.load(Ordering::Relaxed) {
        seq += 1;
        let written = match open_rw(path) {
            Ok(f) => f
                .write_all_at(&seq.to_le_bytes(), 0)
                .map_err(|e| format!("write: {}", errno_name(&e))),
            Err(e) => Err(format!("open: {}", errno_name(&e))),
        };
        if let Err(e) = written {
            *report.errors.entry(e).or_default() += 1;
            continue;
        }
        report.writes += 1;

        rng ^= rng << 13;
        rng ^= rng >> 17;
        rng ^= rng << 5;
        // Mostly quick writes, but sometimes leave enough time for a compression to succeed
        thread::sleep(if rng.is_multiple_of(4) {
            Duration::from_millis(5)
        } else {
            Duration::from_micros(u64::from(rng % 300))
        });

        if let Err(first) = check_survived(seq) {
            // Swapping back takes a moment: only count it as lost if it doesn't come back
            let mut last = Err(first.clone());
            for _ in 0..20 {
                thread::sleep(Duration::from_millis(5));
                last = check_survived(seq);
                if last.is_ok() {
                    break;
                }
            }
            let (counts, what) = match last {
                Ok(()) => (&mut report.transient, first),
                Err(last) => (&mut report.lost, last),
            };
            *counts.entry(what).or_default() += 1;
        }
    }
    report
}

type Strategy = fn(&Path) -> io::Result<&'static str>;

fn by_rename(path: &Path) -> io::Result<&'static str> {
    let f = File::open(path)?;
    let data = read_all(&f, LEN)?;
    let tmp = path.with_extension("tmp");
    write_compressed(&tmp, &data)?;
    if read_all(&f, LEN)? != data {
        return Ok("changed (verify)");
    }
    fs::rename(&tmp, path)?;
    Ok("compressed")
}

/// Do everything up to the commit, returns the gencount to use, or None if the file changed
fn prepare_and_verify(f: &File) -> io::Result<Option<u32>> {
    let data = read_all(f, LEN)?;
    prepare(f, &data)?;
    sync(f, None)?;
    // Changes before here are caught by verification, changes after by the gencount
    let gen = gen_count(f)?;
    Ok((gen != 0 && read_all(f, LEN)? == data).then_some(gen))
}

fn by_make_compressed(path: &Path) -> io::Result<&'static str> {
    commit_in_place(path, make_compressed)
}

fn by_open_once(path: &Path) -> io::Result<&'static str> {
    commit_in_place(path, |f, gen| {
        only_open_once(f)?;
        make_compressed(f, gen)
    })
}

fn commit_in_place(
    path: &Path,
    commit: impl FnOnce(&File, u32) -> io::Result<()>,
) -> io::Result<&'static str> {
    let f = File::open(path)?;
    let r = prepare_and_verify(&f).and_then(|gen| match gen {
        Some(gen) => commit(&f, gen).map(|()| "compressed"),
        None => Ok("changed (verify)"),
    });
    if !matches!(r, Ok("compressed")) {
        unprepare(&f);
    }
    r
}

fn by_cas(path: &Path) -> io::Result<&'static str> {
    commit_in_place(path, |f, gen| {
        let flags = f.metadata()?.st_flags();
        only_open_once(f)?;
        if gen_count(f)? != gen {
            return Err(io::Error::from_raw_os_error(libc::ESTALE));
        }
        cas_flags(f, flags, flags | libc::UF_COMPRESSED)
    })
}

fn by_swap(path: &Path) -> io::Result<&'static str> {
    let f = File::open(path)?;
    let data = read_all(&f, LEN)?;
    let tmp = path.with_extension("tmp");
    write_compressed(&tmp, &data)?;
    rename_swap(&tmp, path)?;
    // The original is now at the temp path, where nobody else will open it. If nobody still has it
    // open, it can't change any more, so this comparison is final.
    let result = if fs::metadata(&tmp)?.ino() != f.metadata()?.ino() {
        "swapped back (replaced)"
    } else if only_open_once(&f).is_err() {
        "swapped back (open elsewhere)"
    } else if read_all(&f, LEN)? != data {
        "swapped back (changed)"
    } else {
        fs::remove_file(&tmp)?;
        return Ok("compressed");
    };
    rename_swap(&tmp, path)?;
    Ok(result)
}

fn print_environment(dir: &Path) -> io::Result<()> {
    let sw_vers = Command::new("sw_vers").output()?;
    let uname = Command::new("uname").arg("-a").output()?;
    for text in [sw_vers.stdout, uname.stdout] {
        for l in String::from_utf8_lossy(&text).lines() {
            println!("  {l}");
        }
    }
    // SAFETY: statfs is plain old data
    let mut fs_info: libc::statfs = unsafe { mem::zeroed() };
    // SAFETY: fd and the out pointer are valid
    check(unsafe { libc::fstatfs(File::open(dir)?.as_raw_fd(), &mut fs_info) })?;
    // SAFETY: the kernel null terminates this field
    let fs_type = unsafe { CStr::from_ptr(fs_info.f_fstypename.as_ptr()) };
    line("filesystem", fs_type.to_string_lossy());
    // SAFETY: always safe to call
    line("euid", unsafe { libc::geteuid() });
    Ok(())
}

fn main() -> io::Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    if args.first().is_some_and(|a| a == "--wait") {
        // Used by `running_executable`: stay alive until stdin is closed
        io::stdout().write_all(b"r")?;
        io::stdout().flush()?;
        io::stdin().read_to_end(&mut Vec::new())?;
        return Ok(());
    }
    let parent = args.first().map_or_else(env::temp_dir, PathBuf::from);
    let seconds = args
        .get(1)
        .and_then(|a| a.to_str()?.parse().ok())
        .unwrap_or(6);

    let dir = tempfile::Builder::new()
        .prefix("applesauce-probe")
        .tempdir_in(parent)?;
    println!("# In-place compression probe");
    print_environment(dir.path())?;

    let p = Probe {
        dir: dir.path().to_owned(),
        data: pattern(LEN),
    };
    p.section("Payload control (everything below relies on this)", |p| {
        p.payload_control()
    });
    p.section("ATTR_CMN_GEN_COUNT", Probe::gen_count);
    p.section("F_MAKECOMPRESSED", Probe::make_compressed_basic);
    p.section(
        "F_MAKECOMPRESSED after interference",
        Probe::make_compressed_conflicts,
    );
    p.section("Held open across a commit", Probe::held_across_commit);
    p.section("Hard links and clones", Probe::links_and_clones);
    p.section("Executables", Probe::executables);
    p.section("FSIOC_CAS_BSDFLAGS and fchflags", Probe::cas_flags);
    p.section("FSIOC_FD_ONLY_OPEN_ONCE", Probe::open_once);
    p.section(
        "Kernel in-place decompression (open for write)",
        Probe::kernel_decompress,
    );
    p.section("Sync cost", Probe::sync_cost);
    if seconds > 0 {
        p.section("Which part of the race loses writes?", |p| {
            let done = AtomicBool::new(false);
            thread::scope(|s| {
                s.spawn(|| watch_for_hang(&done));
                let r = p.single_shot(Duration::from_secs(seconds));
                done.store(true, Ordering::Relaxed);
                r
            })
        });
        p.section("Concurrent writer stress test", |p| {
            p.stress(Duration::from_secs(seconds))
        });
    }
    Ok(())
}
