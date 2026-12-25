//! 并行扫描。
//!
//! 快：每个目录用一次 getattrlistbulk 把所有条目的属性整批取回，不逐个 stat；空目录不打开。
//!
//! 慢区：macOS 对“别的应用的数据”（~/Library/Containers/*/Data 等）每打开一个目录或文件
//! 都要过一遍权限守护进程，一次约 11 毫秒，谁来读都一样慢（系统自带的 du、find 也是）。
//! 应对办法：
//!   1. 打开一慢就把它的子目录排进“慢队列”，只留少数线程处理，别的线程先把快的部分读完；
//!   2. 慢区每个目录的结果单独缓存。下次扫描用 lstat（不触发检查）看目录修改时间，
//!      没变就直接用缓存，只有变过的目录才重新打开。
//!
//! 卡死：个别目录的 open 会一直不返回（比如失效的云盘挂载）。看门狗发现某线程在同一个
//! 目录上超过 8 秒，就把这个目录记成“卡住”跳过，它排着的活交给别的线程。

use std::collections::{HashMap, HashSet};
use std::ffi::CString;
use std::io::{BufReader, BufWriter, Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering::*};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

// ---- 目录里出现哪些“标志文件”，用来认出项目类型 ----
pub const M_GIT: u32 = 1 << 0;
pub const M_PYVENV: u32 = 1 << 1;
pub const M_PKGJSON: u32 = 1 << 2;
pub const M_CARGO: u32 = 1 << 3;
pub const M_CACHETAG: u32 = 1 << 4;
pub const M_CONDA: u32 = 1 << 5;
pub const M_CHROMIUM: u32 = 1 << 6;
pub const M_PYPROJ: u32 = 1 << 7;
pub const M_GRADLE: u32 = 1 << 8;
pub const M_GOMOD: u32 = 1 << 9;
pub const M_CMAKE: u32 = 1 << 10;
pub const M_MAVEN: u32 = 1 << 11;
pub const M_PODFILE: u32 = 1 << 12;
pub const M_HARMONY: u32 = 1 << 13;
pub const M_FLUTTER: u32 = 1 << 14;
pub const M_SWIFTPM: u32 = 1 << 15;
pub const M_XCODE: u32 = 1 << 16;
/// 任何一种“这是个代码项目”的标志
pub const M_PROJECT: u32 = M_PKGJSON
    | M_CARGO
    | M_PYPROJ
    | M_GRADLE
    | M_GOMOD
    | M_CMAKE
    | M_MAVEN
    | M_PODFILE
    | M_HARMONY
    | M_FLUTTER
    | M_SWIFTPM
    | M_XCODE;

// ---- 节点标记 ----
pub const F_ERR: u16 = 1; // 读不了（没权限等）
pub const F_MOUNT: u16 = 2; // 挂载点，没进去
pub const F_DATALESS: u16 = 4; // 内容在云端，本地只有占位
pub const F_SHARED: u16 = 8; // 可能和别的文件共用磁盘块（APFS 克隆）
pub const F_HARDLINK: u16 = 16; // 硬链接，空间已经算在别处
pub const F_SYMLINK: u16 = 32;
pub const F_SPARSE: u16 = 64;
pub const F_STUCK: u16 = 128; // 打开时卡住不返回，跳过了
pub const F_PENDING: u16 = 256; // 慢区里还没读到（只出现在中途的临时结果里）
pub const F_SLOWZONE: u16 = 512; // 属于慢区（受系统保护的应用数据）

/// 一个目录超过这么久还没读完，就当它卡住
const STUCK_AFTER: Duration = Duration::from_secs(8);
/// 打开一个目录超过这么多微秒，就认为进了慢区
const SLOW_US: u128 = 4000;
/// 同时处理慢区的线程数。权限守护进程基本是串行的，多开没用，只会白烧 CPU
const MAX_SLOW: usize = 3;

fn marker_for(name: &[u8]) -> u32 {
    match name {
        b".git" => M_GIT,
        b"pyvenv.cfg" => M_PYVENV,
        b"package.json" => M_PKGJSON,
        b"Cargo.toml" => M_CARGO,
        b"CACHEDIR.TAG" => M_CACHETAG,
        b"conda-meta" => M_CONDA,
        b"Local State" => M_CHROMIUM,
        b"pyproject.toml" | b"setup.py" | b"requirements.txt" | b"environment.yml" => M_PYPROJ,
        b"build.gradle" | b"build.gradle.kts" | b"settings.gradle" | b"settings.gradle.kts" => {
            M_GRADLE
        }
        b"go.mod" => M_GOMOD,
        b"CMakeLists.txt" | b"Makefile" => M_CMAKE,
        b"pom.xml" => M_MAVEN,
        b"Podfile" => M_PODFILE,
        b"hvigorfile.ts" | b"oh-package.json5" => M_HARMONY,
        b"pubspec.yaml" => M_FLUTTER,
        b"Package.swift" => M_SWIFTPM,
        _ => {
            if name.ends_with(b".xcodeproj") || name.ends_with(b".xcworkspace") {
                M_XCODE
            } else {
                0
            }
        }
    }
}

// ---- getattrlistbulk 的常量和结构（macOS 稳定 ABI）----
#[repr(C)]
struct AttrList {
    bitmapcount: u16,
    reserved: u16,
    commonattr: u32,
    volattr: u32,
    dirattr: u32,
    fileattr: u32,
    forkattr: u32,
}

const ATTR_CMN_NAME: u32 = 0x0000_0001;
const ATTR_CMN_OBJTYPE: u32 = 0x0000_0008;
const ATTR_CMN_MODTIME: u32 = 0x0000_0400;
const ATTR_CMN_ACCTIME: u32 = 0x0000_1000;
const ATTR_CMN_FLAGS: u32 = 0x0004_0000;
const ATTR_CMN_FILEID: u32 = 0x0200_0000;
const ATTR_CMN_ADDEDTIME: u32 = 0x1000_0000;
const ATTR_CMN_ERROR: u32 = 0x2000_0000;
const ATTR_CMN_RETURNED_ATTRS: u32 = 0x8000_0000;
const ATTR_DIR_ENTRYCOUNT: u32 = 0x0000_0002;
const ATTR_DIR_MOUNTSTATUS: u32 = 0x0000_0004;
const ATTR_FILE_LINKCOUNT: u32 = 0x0000_0001;
const ATTR_FILE_TOTALSIZE: u32 = 0x0000_0002;
const ATTR_FILE_ALLOCSIZE: u32 = 0x0000_0004;
const ATTR_CMNEXT_PRIVATESIZE: u32 = 0x0000_0008;
const ATTR_CMNEXT_CLONEID: u32 = 0x0000_0100;
const ATTR_CMNEXT_EXT_FLAGS: u32 = 0x0000_0200;
const ATTR_CMNEXT_CLONE_REFCNT: u32 = 0x0000_1000;
const FSOPT_ATTR_CMN_EXTENDED: u64 = 0x20;
const VREG: u32 = 1;
const VDIR: u32 = 2;
const VLNK: u32 = 5;
const SF_DATALESS: u32 = 0x4000_0000;
const EF_MAY_SHARE_BLOCKS: u64 = 0x1;
const EF_SHARES_ALL_BLOCKS: u64 = 0x40;
const FSOPT_NOFOLLOW: u64 = 0x1;
const EF_IS_SPARSE: u64 = 0x10;

extern "C" {
    fn getattrlistbulk(
        dirfd: libc::c_int,
        alist: *mut AttrList,
        buf: *mut libc::c_void,
        size: libc::size_t,
        options: u64,
    ) -> libc::c_int;
    fn getattrlistat(
        fd: libc::c_int,
        path: *const libc::c_char,
        alist: *mut AttrList,
        buf: *mut libc::c_void,
        size: libc::size_t,
        options: libc::c_ulong,
    ) -> libc::c_int;
    fn setiopolicy_np(iotype: libc::c_int, scope: libc::c_int, policy: libc::c_int) -> libc::c_int;
}

/// 一个文件自己独占、删了马上能腾出来的字节数。这个属性系统算起来很慢
/// （带扩展属性的文件尤其慢，十几万个文件的目录要多花一分钟），所以不放进批量读取里，
/// 只对少数说不清的文件单独问。`name` 必须以 0 结尾。
unsafe fn private_size_at(dirfd: libc::c_int, name: *const libc::c_char) -> Option<u64> {
    let mut al = AttrList {
        bitmapcount: 5,
        reserved: 0,
        commonattr: ATTR_CMN_RETURNED_ATTRS,
        volattr: 0,
        dirattr: 0,
        fileattr: 0,
        forkattr: ATTR_CMNEXT_PRIVATESIZE,
    };
    let mut buf = [0u8; 64];
    let rc = getattrlistat(
        dirfd,
        name,
        &mut al,
        buf.as_mut_ptr() as *mut libc::c_void,
        buf.len(),
        (FSOPT_NOFOLLOW | FSOPT_ATTR_CMN_EXTENDED) as libc::c_ulong,
    );
    if rc != 0 {
        return None;
    }
    let len: u32 = rd(buf.as_ptr());
    let ret: [u32; 5] = rd(buf.as_ptr().add(4));
    if len < 32 || ret[4] & ATTR_CMNEXT_PRIVATESIZE == 0 {
        return None;
    }
    let v: i64 = rd(buf.as_ptr().add(24));
    Some(v.max(0) as u64)
}

/// 让本进程读到“内容在云端”的文件时直接报错，而不是触发下载。
pub fn never_materialize_cloud_files() {
    // IOPOL_TYPE_VFS_MATERIALIZE_DATALESS_FILES = 3, IOPOL_SCOPE_PROCESS = 0, ..._OFF = 1
    unsafe {
        setiopolicy_np(3, 0, 1);
    }
}

#[derive(Clone)]
pub struct RawDir {
    pub id: u32,
    pub parent: u32,
    pub name: Box<[u8]>,
    pub markers: u32,
    pub flags: u16,
    /// 直接放在这个目录里、没单独记录的小文件
    pub small_files: u32,
    pub small_alloc: u64,
    pub small_logical: u64,
    /// 这些小文件里，删了也腾不出来的部分（磁盘块和克隆共用，或者还有别的硬链接指着）
    pub small_shared: u64,
    /// 直接子文件里最新的修改时间
    pub mtime_max: i64,
    pub atime_max: i64,
    pub dir_mtime: i64,
}

impl RawDir {
    fn new(id: u32, parent: u32, name: Box<[u8]>, dir_mtime: i64, flags: u16) -> RawDir {
        RawDir {
            id,
            parent,
            name,
            markers: 0,
            flags,
            small_files: 0,
            small_alloc: 0,
            small_logical: 0,
            small_shared: 0,
            mtime_max: 0,
            atime_max: 0,
            dir_mtime,
        }
    }
}

#[derive(Clone)]
pub struct RawFile {
    pub dir: u32,
    pub name: Box<[u8]>,
    pub alloc: u64,
    pub logical: u64,
    pub mtime: i64,
    pub atime: i64,
    pub added: i64,
    pub flags: u16,
    /// 删了也腾不出来的部分
    pub shared: u64,
    /// 属于哪个共用组（克隆组编号，或硬链接的文件编号）；`skind` 为 0 表示不和谁共用
    pub skey: u64,
    /// 这个组一共有几个成员（系统报的数）
    pub srefs: u32,
    pub skind: u8,
}

/// 共用组的种类
pub const SK_CLONE: u8 = 1;
pub const SK_HARD: u8 = 2;
/// 同一个文件的又一个硬链接（磁盘占用已经记在先读到的那个名字上）
pub const SK_EXTRA: u8 = 4;

/// 一个小文件和别处共用磁盘块的记录（大文件的记在 RawFile 自己身上）。
/// 扫完以后按 `key` 归组：一个组的成员全都找到了，才知道“它们一起删能腾出多少”。
#[derive(Clone, Copy)]
pub struct ShareRec {
    pub key: u64,
    /// 这个文件记进 `small_shared` 的字节数
    pub bytes: u64,
    pub dir: u32,
    pub refs: u32,
    pub kind: u8,
}

/// 慢区里一个目录的缓存
#[derive(Clone)]
pub struct CachedDir {
    pub mtime_ns: i64,
    pub markers: u32,
    pub flags: u16,
    pub small_files: u32,
    pub small_alloc: u64,
    pub small_logical: u64,
    pub small_shared: u64,
    pub mtime_max: i64,
    pub atime_max: i64,
    pub files: Vec<RawFile>,
    pub subdirs: Vec<Box<[u8]>>,
    pub shares: Vec<ShareRec>,
}

pub type DirCache = HashMap<Box<[u8]>, CachedDir>;

struct Job {
    id: u32,
    parent: u32,
    path: Vec<u8>,
    name: Box<[u8]>,
    mtime: i64,
    mtime_ns: i64,
    slow: bool,
}

#[derive(Default)]
pub struct Progress {
    pub files: AtomicU64,
    pub dirs: AtomicU64,
    pub bytes: AtomicU64,
    pub errors: AtomicU64,
    pub done: AtomicU32,
    /// 快的部分读完用了多少毫秒（0 = 还没读完）
    pub fast_ms: AtomicU64,
    /// 慢区：已经读完的目录数、还排着的目录数、直接用了缓存的目录数
    pub slow_done: AtomicU64,
    pub slow_left: AtomicU64,
    pub cache_hits: AtomicU64,
    /// 单独问过独占大小的文件数、一共花的微秒（调试用）
    pub priv_calls: AtomicU64,
    pub priv_us: AtomicU64,
    /// 卡住被跳过的目录
    pub stuck: Mutex<Vec<String>>,
}

#[derive(Default)]
struct Out {
    dirs: Vec<RawDir>,
    files: Vec<RawFile>,
    shares: Vec<ShareRec>,
    cache: Vec<(Box<[u8]>, CachedDir)>,
}

/// 每个线程一格：手里排着的目录、正在读的目录、已经读完的结果。
/// 都放在共享区里，线程卡死时别人还能把它排着的活接走、把它读完的结果取走。
struct Slot {
    local: Mutex<Vec<Job>>,
    current: Mutex<Option<(Instant, u32, u32, Vec<u8>, bool)>>,
    out: Mutex<Out>,
    abandoned: AtomicBool,
}

#[derive(Default)]
struct Queues {
    fast: Vec<Job>,
    slow: Vec<Job>,
    slow_active: usize,
}

struct Shared {
    queue: Mutex<Queues>,
    cv: Condvar,
    /// 还没处理完的目录总数（排着的 + 正在读的）
    pending: AtomicUsize,
    /// 其中属于快队列的
    pending_fast: AtomicUsize,
    idle: AtomicUsize,
    next_id: AtomicU32,
    root_dev: i32,
    min_file: u64,
    hard: Vec<Mutex<HashSet<u64>>>,
    prog: Arc<Progress>,
    slots: Mutex<Vec<Arc<Slot>>>,
    cache: DirCache,
    debug: bool,
}

pub struct ScanResult {
    pub dirs: Vec<RawDir>,
    pub files: Vec<RawFile>,
    pub shares: Vec<ShareRec>,
    pub n_ids: u32,
    pub cache: Vec<(Box<[u8]>, CachedDir)>,
    /// 慢区还没读完时给出的临时结果
    pub partial: bool,
}

fn errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

/// 打开目录。路径超过系统上限时，分段用 openat 一级级走进去。
fn open_dir(path: &[u8]) -> Result<libc::c_int, i32> {
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    let c = CString::new(path).map_err(|_| libc::EINVAL)?;
    let fd = unsafe { libc::open(c.as_ptr(), flags) };
    if fd >= 0 {
        return Ok(fd);
    }
    let e = errno();
    if e != libc::ENAMETOOLONG {
        return Err(e);
    }
    let mut cur = unsafe { libc::open(b"/\0".as_ptr() as *const libc::c_char, flags) };
    if cur < 0 {
        return Err(errno());
    }
    for comp in path.split(|b| *b == b'/').filter(|c| !c.is_empty()) {
        let c = CString::new(comp).map_err(|_| libc::EINVAL)?;
        let next = unsafe { libc::openat(cur, c.as_ptr(), flags) };
        let e = errno();
        unsafe { libc::close(cur) };
        if next < 0 {
            return Err(e);
        }
        cur = next;
    }
    Ok(cur)
}

fn lstat(path: &[u8]) -> Option<libc::stat> {
    let c = CString::new(path).ok()?;
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::lstat(c.as_ptr(), &mut st) } != 0 {
        return None;
    }
    Some(st)
}

fn join(dir: &[u8], name: &[u8]) -> Vec<u8> {
    let mut p = Vec::with_capacity(dir.len() + 1 + name.len());
    p.extend_from_slice(dir);
    if dir.last() != Some(&b'/') {
        p.push(b'/');
    }
    p.extend_from_slice(name);
    p
}

#[inline]
unsafe fn rd<T: Copy>(p: *const u8) -> T {
    std::ptr::read_unaligned(p as *const T)
}

/// 硬链接只算一次：第一次见到返回 true
fn first_link(sh: &Shared, fileid: u64) -> bool {
    let shard = &sh.hard[(fileid as usize) & (sh.hard.len() - 1)];
    shard.lock().unwrap().insert(fileid)
}

/// 目录没变，直接用缓存；子目录和大文件只做 lstat（不触发权限检查）
fn reuse(job: &Job, c: &CachedDir, children: &mut Vec<Job>, out: &mut Out, sh: &Shared) {
    let mut d = RawDir::new(job.id, job.parent, job.name.clone(), job.mtime, (c.flags & !F_ERR) | F_SLOWZONE);
    d.markers = c.markers;
    d.small_files = c.small_files;
    d.small_alloc = c.small_alloc;
    d.small_logical = c.small_logical;
    d.small_shared = c.small_shared;
    d.mtime_max = c.mtime_max;
    d.atime_max = c.atime_max;
    for r in &c.shares {
        out.shares.push(ShareRec { dir: job.id, ..*r });
    }
    let mut n_bytes = c.small_alloc;
    for f in &c.files {
        let mut nf = f.clone();
        nf.dir = job.id;
        if let Some(st) = lstat(&join(&job.path, &f.name)) {
            nf.alloc = (st.st_blocks.max(0) as u64) * 512;
            nf.logical = st.st_size.max(0) as u64;
            nf.mtime = st.st_mtime;
            nf.atime = st.st_atime;
            let linked = st.st_nlink > 1;
            let extra = linked && !first_link(sh, st.st_ino);
            if extra {
                nf.alloc = 0;
                nf.flags |= F_HARDLINK;
            }
            if nf.skind & SK_CLONE != 0 {
                // 克隆共用了多少只能沿用上次读到的数
                nf.shared = if extra { 0 } else { nf.shared.min(nf.alloc) };
                nf.skind = SK_CLONE | if extra { SK_EXTRA } else { 0 };
            } else if linked {
                nf.skind = SK_HARD | if extra { SK_EXTRA } else { 0 };
                nf.skey = st.st_ino;
                nf.srefs = st.st_nlink as u32;
                nf.shared = nf.alloc;
            } else {
                nf.skind = 0;
                nf.shared = 0;
            }
            if nf.mtime > d.mtime_max {
                d.mtime_max = nf.mtime;
            }
        }
        n_bytes += nf.alloc;
        out.files.push(nf);
    }
    for name in &c.subdirs {
        let p = join(&job.path, name);
        let Some(st) = lstat(&p) else { continue };
        if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR {
            continue;
        }
        if st.st_dev != sh.root_dev || st.st_flags & SF_DATALESS != 0 {
            let id = sh.next_id.fetch_add(1, Relaxed);
            let fl = if st.st_dev != sh.root_dev { F_MOUNT } else { F_DATALESS };
            sh.prog.dirs.fetch_add(1, Relaxed);
            out.dirs.push(RawDir::new(id, job.id, name.clone(), st.st_mtime, fl));
            continue;
        }
        if st.st_nlink <= 2 {
            sh.prog.dirs.fetch_add(1, Relaxed);
            continue; // 空目录
        }
        let id = sh.next_id.fetch_add(1, Relaxed);
        children.push(Job {
            id,
            parent: job.id,
            path: p,
            name: name.clone(),
            mtime: st.st_mtime,
            mtime_ns: st.st_mtime.wrapping_mul(1_000_000_000).wrapping_add(st.st_mtime_nsec),
            slow: false,
        });
    }
    sh.prog.files.fetch_add(c.small_files as u64 + c.files.len() as u64, Relaxed);
    sh.prog.bytes.fetch_add(n_bytes, Relaxed);
    sh.prog.cache_hits.fetch_add(1, Relaxed);
    out.cache.push((job.path.clone().into(), c.clone()));
    out.dirs.push(d);
}

fn process(job: Job, children: &mut Vec<Job>, out: &mut Out, buf: &mut [u8], sh: &Shared, slot: &Slot) {
    *slot.current.lock().unwrap() = Some((Instant::now(), job.id, job.parent, job.path.clone(), job.slow));
    sh.prog.dirs.fetch_add(1, Relaxed);
    if job.mtime_ns != 0 {
        if let Some(c) = sh.cache.get(&job.path[..]) {
            if c.mtime_ns == job.mtime_ns {
                reuse(&job, c, children, out, sh);
                return;
            }
        }
    }
    let mut d = RawDir::new(job.id, job.parent, job.name, job.mtime, 0);
    let t_open = Instant::now();
    let opened = open_dir(&job.path);
    let slow = t_open.elapsed().as_micros() >= SLOW_US;
    let fd = match opened {
        Ok(fd) => fd,
        Err(_) => {
            d.flags |= F_ERR;
            sh.prog.errors.fetch_add(1, Relaxed);
            out.dirs.push(d);
            return;
        }
    };
    // 不跨文件系统：挂载进来的盘、模拟器镜像等不算在这个卷上
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut st) } != 0 || st.st_dev != sh.root_dev {
        d.flags |= F_MOUNT;
        unsafe { libc::close(fd) };
        out.dirs.push(d);
        return;
    }
    if slow {
        d.flags |= F_SLOWZONE;
    }
    let mut centry = if slow {
        Some(CachedDir {
            mtime_ns: job.mtime_ns,
            markers: 0,
            flags: 0,
            small_files: 0,
            small_alloc: 0,
            small_logical: 0,
            small_shared: 0,
            mtime_max: 0,
            atime_max: 0,
            files: Vec::new(),
            subdirs: Vec::new(),
            shares: Vec::new(),
        })
    } else {
        None
    };

    let mut al = AttrList {
        bitmapcount: 5,
        reserved: 0,
        commonattr: ATTR_CMN_RETURNED_ATTRS
            | ATTR_CMN_ERROR
            | ATTR_CMN_NAME
            | ATTR_CMN_OBJTYPE
            | ATTR_CMN_MODTIME
            | ATTR_CMN_ACCTIME
            | ATTR_CMN_FLAGS
            | ATTR_CMN_FILEID
            | ATTR_CMN_ADDEDTIME,
        volattr: 0,
        dirattr: ATTR_DIR_ENTRYCOUNT | ATTR_DIR_MOUNTSTATUS,
        fileattr: ATTR_FILE_LINKCOUNT | ATTR_FILE_TOTALSIZE | ATTR_FILE_ALLOCSIZE,
        // 独占大小（PRIVATESIZE）不在这里要：太慢，见 private_size_at
        forkattr: ATTR_CMNEXT_CLONEID | ATTR_CMNEXT_EXT_FLAGS | ATTR_CMNEXT_CLONE_REFCNT,
    };
    let mut n_files = 0u64;
    let mut n_bytes = 0u64;
    let mut ok = true;
    let t_read = Instant::now();
    loop {
        let n = unsafe {
            getattrlistbulk(
                fd,
                &mut al,
                buf.as_mut_ptr() as *mut libc::c_void,
                buf.len(),
                FSOPT_ATTR_CMN_EXTENDED,
            )
        };
        if n < 0 {
            d.flags |= F_ERR;
            ok = false;
            sh.prog.errors.fetch_add(1, Relaxed);
            break;
        }
        if n == 0 {
            break;
        }
        // 报个平安：特别大的目录要读很多批，别被看门狗误判成卡住
        if let Some(c) = slot.current.lock().unwrap().as_mut() {
            c.0 = Instant::now();
        }
        let mut p = buf.as_ptr();
        for _ in 0..n {
            unsafe {
                let len: u32 = rd(p);
                let entry = p;
                let mut f = p.add(4);
                let ret: [u32; 5] = rd(f);
                f = f.add(20);
                let mut err = 0u32;
                if ret[0] & ATTR_CMN_ERROR != 0 {
                    err = rd(f);
                    f = f.add(4);
                }
                let mut name: &[u8] = &[];
                if ret[0] & ATTR_CMN_NAME != 0 {
                    let off: i32 = rd(f);
                    let l: u32 = rd(f.add(4));
                    let s = f.offset(off as isize);
                    name = std::slice::from_raw_parts(s, (l as usize).saturating_sub(1));
                    f = f.add(8);
                }
                let mut objtype = 0u32;
                if ret[0] & ATTR_CMN_OBJTYPE != 0 {
                    objtype = rd(f);
                    f = f.add(4);
                }
                let mut mtime = 0i64;
                let mut mtime_ns = 0i64;
                if ret[0] & ATTR_CMN_MODTIME != 0 {
                    mtime = rd(f);
                    let ns: i64 = rd(f.add(8));
                    mtime_ns = mtime.wrapping_mul(1_000_000_000).wrapping_add(ns);
                    f = f.add(16);
                }
                let mut atime = 0i64;
                if ret[0] & ATTR_CMN_ACCTIME != 0 {
                    atime = rd(f);
                    f = f.add(16);
                }
                let mut bsd_flags = 0u32;
                if ret[0] & ATTR_CMN_FLAGS != 0 {
                    bsd_flags = rd(f);
                    f = f.add(4);
                }
                let mut fileid = 0u64;
                if ret[0] & ATTR_CMN_FILEID != 0 {
                    fileid = rd(f);
                    f = f.add(8);
                }
                let mut added = 0i64;
                if ret[0] & ATTR_CMN_ADDEDTIME != 0 {
                    added = rd(f);
                    f = f.add(16);
                }
                let mut entries = u32::MAX;
                if ret[2] & ATTR_DIR_ENTRYCOUNT != 0 {
                    entries = rd(f);
                    f = f.add(4);
                }
                let mut mnt = 0u32;
                if ret[2] & ATTR_DIR_MOUNTSTATUS != 0 {
                    mnt = rd(f);
                    f = f.add(4);
                }
                let mut links = 1u32;
                if ret[3] & ATTR_FILE_LINKCOUNT != 0 {
                    links = rd(f);
                    f = f.add(4);
                }
                let mut logical = 0i64;
                if ret[3] & ATTR_FILE_TOTALSIZE != 0 {
                    logical = rd(f);
                    f = f.add(8);
                }
                let mut alloc = 0i64;
                if ret[3] & ATTR_FILE_ALLOCSIZE != 0 {
                    alloc = rd(f);
                    f = f.add(8);
                }
                // 扩展属性按位从低到高排：独占大小、克隆组编号、标记、克隆组成员数
                let mut private = -1i64;
                if ret[4] & ATTR_CMNEXT_PRIVATESIZE != 0 {
                    private = rd(f);
                    f = f.add(8);
                }
                let mut clone_id = 0u64;
                if ret[4] & ATTR_CMNEXT_CLONEID != 0 {
                    clone_id = rd(f);
                    f = f.add(8);
                }
                let mut ext = 0u64;
                if ret[4] & ATTR_CMNEXT_EXT_FLAGS != 0 {
                    ext = rd(f);
                    f = f.add(8);
                }
                let mut clone_refs = 0u32;
                if ret[4] & ATTR_CMNEXT_CLONE_REFCNT != 0 {
                    clone_refs = rd(f);
                }
                p = entry.add(len as usize);

                if name.is_empty() {
                    continue;
                }
                if err != 0 {
                    sh.prog.errors.fetch_add(1, Relaxed);
                }
                d.markers |= marker_for(name);
                if objtype == VDIR {
                    if let Some(c) = centry.as_mut() {
                        c.subdirs.push(name.into());
                    }
                    if mnt & 1 != 0 || bsd_flags & SF_DATALESS != 0 {
                        // 挂载点或云端占位目录：记一笔，不进去
                        let id = sh.next_id.fetch_add(1, Relaxed);
                        sh.prog.dirs.fetch_add(1, Relaxed);
                        let fl = if mnt & 1 != 0 { F_MOUNT } else { F_DATALESS };
                        out.dirs.push(RawDir::new(id, job.id, name.into(), mtime, fl));
                        continue;
                    }
                    if entries == 0 {
                        // 空目录不用打开
                        sh.prog.dirs.fetch_add(1, Relaxed);
                        continue;
                    }
                    let id = sh.next_id.fetch_add(1, Relaxed);
                    children.push(Job {
                        id,
                        parent: job.id,
                        path: join(&job.path, name),
                        name: name.into(),
                        mtime,
                        mtime_ns,
                        slow,
                    });
                } else {
                    let mut alloc = alloc.max(0) as u64;
                    let logical = logical.max(0) as u64;
                    let mut fl = 0u16;
                    if objtype == VLNK {
                        fl |= F_SYMLINK;
                    }
                    if bsd_flags & SF_DATALESS != 0 {
                        fl |= F_DATALESS;
                    }
                    // 这个文件里删了也腾不出来的部分。“可能共用”的标记一旦打上就不会消，不能只看它：
                    // 带“整份共用”标记的是原样的克隆，整个文件都算；
                    // 只有“可能共用”的，要么克隆之后改过（部分共用），要么另一头早就删了（不再共用），
                    // 这种才单独问一次独占大小，而且只问大文件。
                    let mut shared = 0u64;
                    if objtype == VREG && ext & EF_MAY_SHARE_BLOCKS != 0 && alloc > 0 {
                        if private >= 0 {
                            shared = alloc.saturating_sub(private as u64);
                        } else if ext & EF_SHARES_ALL_BLOCKS != 0 {
                            shared = alloc;
                        } else if alloc >= sh.min_file {
                            let t = Instant::now();
                            if let Some(p) = private_size_at(fd, name.as_ptr() as *const libc::c_char) {
                                shared = alloc.saturating_sub(p);
                            }
                            sh.prog.priv_calls.fetch_add(1, Relaxed);
                            sh.prog.priv_us.fetch_add(t.elapsed().as_micros() as u64, Relaxed);
                        }
                    }
                    let linked = objtype == VREG && links > 1;
                    let extra = linked && !first_link(sh, fileid);
                    if extra {
                        alloc = 0;
                        fl |= F_HARDLINK;
                    }
                    let (mut skind, mut skey, mut srefs) = (0u8, 0u64, 0u32);
                    if shared > 0 {
                        // 克隆：一部分磁盘块和别的文件共用
                        fl |= F_SHARED;
                        skind = SK_CLONE | if extra { SK_EXTRA } else { 0 };
                        skey = clone_id;
                        srefs = clone_refs;
                        if extra {
                            shared = 0;
                        }
                    } else if linked {
                        // 硬链接：所有名字都删掉才腾得出，占用记在先读到的那个名字上
                        skind = SK_HARD | if extra { SK_EXTRA } else { 0 };
                        skey = fileid;
                        srefs = links;
                        shared = alloc;
                    }
                    if ext & EF_IS_SPARSE != 0 {
                        fl |= F_SPARSE;
                    }
                    n_files += 1;
                    n_bytes += alloc;
                    if objtype == VREG {
                        if mtime > d.mtime_max {
                            d.mtime_max = mtime;
                        }
                        if atime > d.atime_max {
                            d.atime_max = atime;
                        }
                    }
                    if alloc >= sh.min_file {
                        let rf = RawFile {
                            dir: job.id,
                            name: name.into(),
                            alloc,
                            logical,
                            mtime,
                            atime,
                            added,
                            flags: fl,
                            shared,
                            skey,
                            srefs,
                            skind,
                        };
                        if let Some(c) = centry.as_mut() {
                            c.files.push(rf.clone());
                        }
                        out.files.push(rf);
                    } else {
                        d.small_files += 1;
                        d.small_alloc += alloc;
                        d.small_logical += logical;
                        d.small_shared += shared;
                        if skind != 0 {
                            let r = ShareRec { key: skey, bytes: shared, dir: job.id, refs: srefs, kind: skind };
                            if let Some(c) = centry.as_mut() {
                                c.shares.push(r);
                            }
                            out.shares.push(r);
                        }
                    }
                }
            }
        }
    }
    unsafe { libc::close(fd) };
    if sh.debug {
        let ms = t_read.elapsed().as_millis() as u64;
        if ms >= 50 {
            sh.prog.stuck.lock().unwrap().push(format!("[慢] {} 毫秒，{} 个文件：{}", ms, n_files, String::from_utf8_lossy(&job.path)));
        }
    }
    sh.prog.files.fetch_add(n_files, Relaxed);
    sh.prog.bytes.fetch_add(n_bytes, Relaxed);
    if let Some(mut c) = centry {
        sh.prog.slow_done.fetch_add(1, Relaxed);
        if ok && job.mtime_ns != 0 {
            c.markers = d.markers;
            c.flags = d.flags;
            c.small_files = d.small_files;
            c.small_alloc = d.small_alloc;
            c.small_logical = d.small_logical;
            c.small_shared = d.small_shared;
            c.mtime_max = d.mtime_max;
            c.atime_max = d.atime_max;
            out.cache.push((job.path.into(), c));
        }
    }
    out.dirs.push(d);
}

fn worker(sh: Arc<Shared>, slot: Arc<Slot>) {
    let mut buf = vec![0u8; 256 * 1024];
    let mut children: Vec<Job> = Vec::new();
    let mut out = Out::default();
    loop {
        if slot.abandoned.load(Relaxed) {
            return;
        }
        let mine = slot.local.lock().unwrap().pop();
        let job = match mine {
            Some(j) => j,
            None => {
                let mut q = sh.queue.lock().unwrap();
                let got = loop {
                    if let Some(j) = q.fast.pop() {
                        break Some(j);
                    }
                    if q.slow_active < MAX_SLOW {
                        if let Some(j) = q.slow.pop() {
                            q.slow_active += 1;
                            break Some(j);
                        }
                    }
                    if sh.pending.load(SeqCst) == 0 {
                        break None;
                    }
                    sh.idle.fetch_add(1, SeqCst);
                    q = sh.cv.wait(q).unwrap();
                    sh.idle.fetch_sub(1, SeqCst);
                };
                match got {
                    Some(j) => j,
                    None => {
                        drop(q);
                        sh.cv.notify_all();
                        return;
                    }
                }
            }
        };
        let was_slow = job.slow;
        process(job, &mut children, &mut out, &mut buf, &sh, &slot);
        {
            // 和看门狗用同一把锁判断，避免“刚读完”和“被判卡住”同时发生
            let mut cur = slot.current.lock().unwrap();
            if slot.abandoned.load(SeqCst) {
                // 卡了很久才回来：这个目录已经按“卡住”记过了，结果作废
                return;
            }
            *cur = None;
        }
        {
            let mut o = slot.out.lock().unwrap();
            o.dirs.append(&mut out.dirs);
            o.files.append(&mut out.files);
            o.shares.append(&mut out.shares);
            o.cache.append(&mut out.cache);
        }
        let added = children.len();
        if added > 0 {
            let n_fast = children.iter().filter(|j| !j.slow).count();
            sh.pending.fetch_add(added, SeqCst);
            sh.pending_fast.fetch_add(n_fast, SeqCst);
            let mut l = slot.local.lock().unwrap();
            if n_fast == added {
                l.append(&mut children);
            } else {
                let mut q = sh.queue.lock().unwrap();
                for j in children.drain(..) {
                    if j.slow {
                        q.slow.push(j);
                    } else {
                        l.push(j);
                    }
                }
                drop(q);
                sh.cv.notify_all();
            }
            // 有线程闲着就把手里较早的一半（通常是更大的子树）分出去
            if l.len() > 1 && sh.idle.load(Relaxed) > 0 {
                let give = l.len() / 2;
                let mut q = sh.queue.lock().unwrap();
                q.fast.extend(l.drain(..give));
                drop(q);
                sh.cv.notify_all();
            }
        }
        if was_slow {
            // 慢活干完一件，名额让出来；自己手里的快活不压着，全交出去
            let mut l = slot.local.lock().unwrap();
            let mut q = sh.queue.lock().unwrap();
            q.slow_active -= 1;
            q.fast.append(&mut l);
            drop(q);
            drop(l);
            sh.cv.notify_all();
        } else {
            sh.pending_fast.fetch_sub(1, SeqCst);
        }
        if sh.pending.fetch_sub(1, SeqCst) == 1 {
            let _g = sh.queue.lock().unwrap();
            sh.cv.notify_all();
        }
    }
}

fn new_slot() -> Arc<Slot> {
    Arc::new(Slot {
        local: Mutex::new(Vec::new()),
        current: Mutex::new(None),
        out: Mutex::new(Out::default()),
        abandoned: AtomicBool::new(false),
    })
}

fn snapshot(sh: &Shared, extra: &[RawDir]) -> ScanResult {
    let mut dirs: Vec<RawDir> = extra.to_vec();
    let mut files = Vec::new();
    let slots: Vec<Arc<Slot>> = sh.slots.lock().unwrap().clone();
    for slot in &slots {
        let o = slot.out.lock().unwrap();
        dirs.extend(o.dirs.iter().cloned());
        files.extend(o.files.iter().cloned());
    }
    // 还排着队、还没读的目录：放个占位，界面上能看到“还在读”
    let ph = |j: &Job| RawDir::new(j.id, j.parent, j.name.clone(), j.mtime, F_PENDING | F_SLOWZONE);
    {
        let q = sh.queue.lock().unwrap();
        dirs.extend(q.slow.iter().chain(q.fast.iter()).map(ph));
    }
    for slot in &slots {
        dirs.extend(slot.local.lock().unwrap().iter().map(ph));
        if let Some((_, id, parent, path, _)) = &*slot.current.lock().unwrap() {
            let name = path.rsplit(|b| *b == b'/').next().unwrap_or(path).to_vec();
            dirs.push(RawDir::new(*id, *parent, name.into(), 0, F_PENDING | F_SLOWZONE));
        }
    }
    // 同一个编号可能既有占位又刚好读完，留读完的那个
    dirs.sort_by_key(|d| (d.id, d.flags & F_PENDING != 0));
    dirs.dedup_by_key(|d| d.id);
    // 共用组要全盘读完才凑得齐，临时结果里不带
    ScanResult { dirs, files, shares: Vec::new(), n_ids: sh.next_id.load(SeqCst), cache: Vec::new(), partial: true }
}

/// 扫描。`on_partial`：快的部分读完、慢区还没完时会被调用一次，拿到一份临时结果。
pub fn scan(
    root: &str,
    threads: usize,
    min_file: u64,
    cache: DirCache,
    prog: Arc<Progress>,
    on_partial: &mut dyn FnMut(ScanResult),
) -> Result<ScanResult, String> {
    let threads = threads.max(1);
    let root_trim = if root.len() > 1 { root.trim_end_matches('/') } else { root };
    let c = CString::new(root_trim).map_err(|e| e.to_string())?;
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::stat(c.as_ptr(), &mut st) } != 0 {
        return Err(format!("打不开 {}: {}", root, std::io::Error::last_os_error()));
    }
    let sh = Arc::new(Shared {
        queue: Mutex::new(Queues::default()),
        cv: Condvar::new(),
        pending: AtomicUsize::new(1),
        pending_fast: AtomicUsize::new(1),
        idle: AtomicUsize::new(0),
        next_id: AtomicU32::new(1),
        root_dev: st.st_dev,
        min_file,
        hard: (0..64).map(|_| Mutex::new(HashSet::new())).collect(),
        prog: prog.clone(),
        slots: Mutex::new(Vec::new()),
        cache,
        debug: std::env::var("DISKWISE_DEBUG").is_ok(),
    });
    sh.queue.lock().unwrap().fast.push(Job {
        id: 0,
        parent: u32::MAX,
        path: root_trim.as_bytes().to_vec(),
        name: root_trim.as_bytes().into(),
        mtime: st.st_mtime,
        mtime_ns: 0,
        slow: false,
    });
    let spawn = |sh: &Arc<Shared>| {
        let slot = new_slot();
        sh.slots.lock().unwrap().push(slot.clone());
        let sh = sh.clone();
        std::thread::spawn(move || worker(sh, slot));
    };
    for _ in 0..threads {
        spawn(&sh);
    }
    let t0 = Instant::now();
    let mut fast_done = false;
    let mut extra_dirs: Vec<RawDir> = Vec::new();
    let mut replaced = 0usize;
    loop {
        let pending = sh.pending.load(SeqCst);
        if pending == 0 {
            break;
        }
        let pf = sh.pending_fast.load(SeqCst);
        prog.slow_left.store(pending.saturating_sub(pf) as u64, Relaxed);
        if !fast_done && pf == 0 {
            // 再确认一次，避免正好卡在“快活刚做完、子目录还没登记”的瞬间
            std::thread::sleep(Duration::from_millis(30));
            if sh.pending_fast.load(SeqCst) == 0 && sh.pending.load(SeqCst) != 0 {
                fast_done = true;
                prog.fast_ms.store(t0.elapsed().as_millis() as u64, SeqCst);
                on_partial(snapshot(&sh, &extra_dirs));
            }
        }
        std::thread::sleep(Duration::from_millis(20));
        // 看门狗
        let slots: Vec<Arc<Slot>> = sh.slots.lock().unwrap().clone();
        for slot in slots.iter() {
            if slot.abandoned.load(Relaxed) {
                continue;
            }
            let stuck = {
                let cur = slot.current.lock().unwrap();
                match &*cur {
                    Some((t, id, parent, path, slow)) if t.elapsed() > STUCK_AFTER => {
                        slot.abandoned.store(true, SeqCst);
                        Some((*id, *parent, path.clone(), *slow))
                    }
                    _ => None,
                }
            };
            let Some((id, parent, path, was_slow)) = stuck else { continue };
            let name = path.rsplit(|b| *b == b'/').next().unwrap_or(&path).to_vec();
            prog.stuck.lock().unwrap().push(String::from_utf8_lossy(&path).into_owned());
            prog.errors.fetch_add(1, Relaxed);
            extra_dirs.push(RawDir::new(id, parent, name.into(), 0, F_ERR | F_STUCK));
            // 它排着的活交回共享队列，占着的慢区名额也还回去
            {
                let mut l = slot.local.lock().unwrap();
                let mut q = sh.queue.lock().unwrap();
                q.fast.append(&mut l);
                if was_slow {
                    q.slow_active = q.slow_active.saturating_sub(1);
                }
            }
            // 这个目录算处理完了
            if !was_slow {
                sh.pending_fast.fetch_sub(1, SeqCst);
            }
            sh.pending.fetch_sub(1, SeqCst);
            // 原线程还卡在内核里，顶一个新线程上来（最多补 64 个，防止无限增长）
            if replaced < 64 {
                replaced += 1;
                spawn(&sh);
            }
            let _g = sh.queue.lock().unwrap();
            sh.cv.notify_all();
        }
    }
    {
        let _g = sh.queue.lock().unwrap();
        sh.cv.notify_all();
    }
    if !fast_done {
        prog.fast_ms.store(t0.elapsed().as_millis() as u64, SeqCst);
    }
    prog.slow_left.store(0, Relaxed);
    let mut dirs = extra_dirs;
    let mut files = Vec::new();
    let mut shares = Vec::new();
    let mut cache = Vec::new();
    for slot in sh.slots.lock().unwrap().iter() {
        let mut o = slot.out.lock().unwrap();
        dirs.append(&mut o.dirs);
        files.append(&mut o.files);
        shares.append(&mut o.shares);
        cache.append(&mut o.cache);
    }
    prog.done.store(1, SeqCst);
    Ok(ScanResult { dirs, files, shares, n_ids: sh.next_id.load(SeqCst), cache, partial: false })
}

// ---- 慢区目录缓存的存取 ----

fn wb<W: Write>(w: &mut W, b: &[u8]) -> std::io::Result<()> {
    w.write_all(&(b.len() as u32).to_le_bytes())?;
    w.write_all(b)
}
fn rb<R: Read>(r: &mut R) -> std::io::Result<Box<[u8]>> {
    let mut l = [0u8; 4];
    r.read_exact(&mut l)?;
    let mut b = vec![0u8; u32::from_le_bytes(l) as usize];
    r.read_exact(&mut b)?;
    Ok(b.into())
}
fn r8<R: Read>(r: &mut R) -> std::io::Result<u64> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b)?;
    Ok(u64::from_le_bytes(b))
}

pub fn save_cache(path: &str, entries: &[(Box<[u8]>, CachedDir)]) -> std::io::Result<()> {
    let tmp = format!("{}.tmp", path);
    {
        let mut w = BufWriter::with_capacity(1 << 20, std::fs::File::create(&tmp)?);
        w.write_all(b"DSKC0002")?;
        w.write_all(&(entries.len() as u64).to_le_bytes())?;
        for (p, c) in entries {
            wb(&mut w, p)?;
            for v in [
                c.mtime_ns as u64,
                c.markers as u64,
                c.flags as u64,
                c.small_files as u64,
                c.small_alloc,
                c.small_logical,
                c.small_shared,
                c.mtime_max as u64,
                c.atime_max as u64,
                c.files.len() as u64,
                c.subdirs.len() as u64,
                c.shares.len() as u64,
            ] {
                w.write_all(&v.to_le_bytes())?;
            }
            for f in &c.files {
                wb(&mut w, &f.name)?;
                for v in [
                    f.alloc,
                    f.logical,
                    f.mtime as u64,
                    f.atime as u64,
                    f.added as u64,
                    f.flags as u64,
                    f.shared,
                    f.skey,
                    f.srefs as u64,
                    f.skind as u64,
                ] {
                    w.write_all(&v.to_le_bytes())?;
                }
            }
            for s in &c.subdirs {
                wb(&mut w, s)?;
            }
            for r in &c.shares {
                for v in [r.key, r.bytes, r.refs as u64, r.kind as u64] {
                    w.write_all(&v.to_le_bytes())?;
                }
            }
        }
        w.flush()?;
    }
    std::fs::rename(&tmp, path)
}

pub fn load_cache(path: &str) -> DirCache {
    let mut map = DirCache::new();
    let Ok(f) = std::fs::File::open(path) else { return map };
    let mut r = BufReader::with_capacity(1 << 20, f);
    let mut magic = [0u8; 8];
    if r.read_exact(&mut magic).is_err() || &magic != b"DSKC0002" {
        return map;
    }
    let inner = |r: &mut BufReader<std::fs::File>, map: &mut DirCache| -> std::io::Result<()> {
        let n = r8(r)?;
        for _ in 0..n {
            let p = rb(r)?;
            let mut h = [0u64; 12];
            for v in h.iter_mut() {
                *v = r8(r)?;
            }
            let mut files = Vec::with_capacity((h[9] as usize).min(1 << 16));
            for _ in 0..h[9] {
                let name = rb(r)?;
                let mut v = [0u64; 10];
                for x in v.iter_mut() {
                    *x = r8(r)?;
                }
                files.push(RawFile {
                    dir: 0,
                    name,
                    alloc: v[0],
                    logical: v[1],
                    mtime: v[2] as i64,
                    atime: v[3] as i64,
                    added: v[4] as i64,
                    flags: v[5] as u16,
                    shared: v[6],
                    skey: v[7],
                    srefs: v[8] as u32,
                    skind: v[9] as u8,
                });
            }
            let mut subdirs = Vec::with_capacity((h[10] as usize).min(1 << 16));
            for _ in 0..h[10] {
                subdirs.push(rb(r)?);
            }
            let mut shares = Vec::with_capacity((h[11] as usize).min(1 << 16));
            for _ in 0..h[11] {
                let mut v = [0u64; 4];
                for x in v.iter_mut() {
                    *x = r8(r)?;
                }
                shares.push(ShareRec { key: v[0], bytes: v[1], dir: 0, refs: v[2] as u32, kind: v[3] as u8 });
            }
            map.insert(
                p,
                CachedDir {
                    mtime_ns: h[0] as i64,
                    markers: h[1] as u32,
                    flags: h[2] as u16,
                    small_files: h[3] as u32,
                    small_alloc: h[4],
                    small_logical: h[5],
                    small_shared: h[6],
                    mtime_max: h[7] as i64,
                    atime_max: h[8] as i64,
                    files,
                    subdirs,
                    shares,
                },
            );
        }
        Ok(())
    };
    if inner(&mut r, &mut map).is_err() {
        map.clear();
    }
    map
}
