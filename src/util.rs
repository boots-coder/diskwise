use std::ffi::CString;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

pub fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

static HOME_OVERRIDE: OnceLock<String> = OnceLock::new();

/// 演示模式用假的个人目录，免得截图里带出真实的用户名
pub fn set_home(h: &str) {
    let _ = HOME_OVERRIDE.set(h.to_string());
}

pub fn home() -> String {
    if let Some(h) = HOME_OVERRIDE.get() {
        return h.clone();
    }
    std::env::var("HOME").unwrap_or_else(|_| "/".into())
}

// ---------------- 界面语言 ----------------
// 所有给人看的文字都写两份：`tr!("中文", "English")`，带参数的用 `trf!("…{}…", "…{}…", x)`。
// 语言是进程里的一个全局开关：本机工具只有一个人用，切换以后重新出一遍结论就行。

static LANG: AtomicU8 = AtomicU8::new(1); // 0 中文，1 English

pub fn zh() -> bool {
    LANG.load(Ordering::Relaxed) == 0
}

pub fn lang() -> &'static str {
    if zh() {
        "zh"
    } else {
        "en"
    }
}

pub fn set_lang(l: &str) {
    LANG.store(if l.trim().to_ascii_lowercase().starts_with("zh") { 0 } else { 1 }, Ordering::Relaxed);
}

/// 启动时定语言：环境变量 DISKWISE_LANG > 上次在页面上选的（配置目录里的 lang 文件）> 系统首选语言
pub fn init_lang(config_dir: &str) {
    if let Ok(l) = std::env::var("DISKWISE_LANG") {
        if !l.trim().is_empty() {
            return set_lang(&l);
        }
    }
    if let Ok(l) = std::fs::read_to_string(format!("{}/lang", config_dir)) {
        if !l.trim().is_empty() {
            return set_lang(&l);
        }
    }
    // macOS 的首选语言列表，形如 ( "zh-Hans-CN", "en-CN" )
    let sys = std::process::Command::new("/usr/bin/defaults")
        .args(["read", "-g", "AppleLanguages"])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    let first = sys.split('"').nth(1).map(|s| s.to_string()).or_else(|| std::env::var("LANG").ok()).unwrap_or_default();
    set_lang(if first.to_ascii_lowercase().starts_with("zh") { "zh" } else { "en" });
}

/// 记住页面上选的语言
pub fn save_lang(config_dir: &str) {
    let _ = std::fs::write(format!("{}/lang", config_dir), lang());
}

#[macro_export]
macro_rules! tr {
    ($zh:expr, $en:expr) => {
        if $crate::util::zh() {
            $zh
        } else {
            $en
        }
    };
}

#[macro_export]
macro_rules! trf {
    ($zh:literal, $en:literal $(, $($arg:tt)*)?) => {
        if $crate::util::zh() {
            format!($zh $(, $($arg)*)?)
        } else {
            format!($en $(, $($arg)*)?)
        }
    };
}

/// 人能读的大小，按 1000 进位：和访达、“关于本机”里看到的数对得上
pub fn human(b: u64) -> String {
    const U: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = b as f64;
    let mut i = 0;
    while v >= 1000.0 && i < 4 {
        v /= 1000.0;
        i += 1;
    }
    if i == 0 {
        format!("{} B", b)
    } else if v >= 100.0 {
        format!("{:.0} {}", v, U[i])
    } else if v >= 10.0 {
        format!("{:.1} {}", v, U[i])
    } else {
        format!("{:.2} {}", v, U[i])
    }
}

/// 距今多久
pub fn ago(t: i64, now: i64) -> String {
    if t <= 0 {
        return tr!("未知", "unknown").into();
    }
    let d = (now - t).max(0) / 86400;
    if d == 0 {
        tr!("今天", "today").into()
    } else if d < 30 {
        trf!("{} 天前", "{} d ago", d)
    } else if d < 365 {
        trf!("{} 个月前", "{} mo ago", d / 30)
    } else {
        let y = format!("{:.1}", d as f64 / 365.0);
        let y = y.trim_end_matches(".0");
        trf!("{} 年前", "{} y ago", y)
    }
}

/// 卷的总大小、可用、已用（字节）
pub fn volume_stats(path: &str) -> (u64, u64, u64) {
    let Ok(c) = CString::new(path) else { return (0, 0, 0) };
    let mut s: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(c.as_ptr(), &mut s) } != 0 {
        return (0, 0, 0);
    }
    let bs = s.f_bsize as u64;
    let total = s.f_blocks as u64 * bs;
    let free = s.f_bavail as u64 * bs;
    let used = volume_used(path).unwrap_or((s.f_blocks as u64).saturating_sub(s.f_bfree as u64) * bs);
    (total, free, used)
}

pub fn getxattr(path: &str, name: &str) -> Option<Vec<u8>> {
    let p = CString::new(path).ok()?;
    let n = CString::new(name).ok()?;
    // XATTR_NOFOLLOW = 1：不跟符号链接
    let len = unsafe { libc::getxattr(p.as_ptr(), n.as_ptr(), std::ptr::null_mut(), 0, 0, 1) };
    if len <= 0 {
        return None;
    }
    let mut buf = vec![0u8; len as usize];
    let got = unsafe {
        libc::getxattr(p.as_ptr(), n.as_ptr(), buf.as_mut_ptr() as *mut libc::c_void, buf.len(), 0, 1)
    };
    if got <= 0 {
        return None;
    }
    buf.truncate(got as usize);
    Some(buf)
}

/// 同一个文件吗（设备号和 inode 都一样）
pub fn same_inode(a: &str, b: &str) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (std::fs::symlink_metadata(a), std::fs::symlink_metadata(b)) {
        (Ok(x), Ok(y)) => x.dev() == y.dev() && x.ino() == y.ino(),
        _ => false,
    }
}

pub fn date(t: i64) -> String {
    if t <= 0 {
        return "".into();
    }
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let tt = t as libc::time_t;
    unsafe { libc::localtime_r(&tt, &mut tm) };
    format!("{:04}-{:02}-{:02}", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday)
}

/// 当地时间的“年月日-时分秒”，给清理清单起名用
pub fn stamp(t: i64) -> String {
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let tt = t as libc::time_t;
    unsafe { libc::localtime_r(&tt, &mut tm) };
    format!("{:04}{:02}{:02}-{:02}{:02}{:02}", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min, tm.tm_sec)
}

/// 这个卷自己用掉的空间。statfs 给的是整个 APFS 容器的数，这里单独问卷。
pub fn volume_used(path: &str) -> Option<u64> {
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
    extern "C" {
        fn getattrlist(path: *const libc::c_char, al: *mut AttrList, buf: *mut libc::c_void, size: libc::size_t, opts: u32) -> libc::c_int;
    }
    let c = CString::new(path).ok()?;
    // ATTR_VOL_INFO | ATTR_VOL_SPACEUSED
    let mut al = AttrList { bitmapcount: 5, reserved: 0, commonattr: 0, volattr: 0x8000_0000 | 0x0080_0000, dirattr: 0, fileattr: 0, forkattr: 0 };
    let mut buf = [0u8; 32];
    let r = unsafe { getattrlist(c.as_ptr(), &mut al, buf.as_mut_ptr() as *mut libc::c_void, buf.len(), 0) };
    if r != 0 {
        return None;
    }
    let len = u32::from_le_bytes(buf[0..4].try_into().ok()?);
    if len < 12 {
        return None;
    }
    let used = i64::from_le_bytes(buf[4..12].try_into().ok()?);
    if used <= 0 {
        None
    } else {
        Some(used as u64)
    }
}
