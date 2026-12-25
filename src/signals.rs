//! 第二层：信号。不看内容、只看系统已经记下来的东西：
//! 上次打开时间、从哪下载的、有没有一模一样的另一份、所在的 git 仓库推没推上去。

use crate::scan::{F_DATALESS, F_HARDLINK, F_SYMLINK};
use crate::tree::Tree;
use crate::util::getxattr;
use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::hash::Hasher;
use std::io::{Read, Seek, SeekFrom};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::*};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// 访达 / 应用上次打开它的时间（Spotlight 的 kMDItemLastUsedDate 就是从这个扩展属性来的）。
/// 命令行里读写文件不会更新它，所以没有不等于没用过。
pub fn last_used(path: &str) -> i64 {
    match getxattr(path, "com.apple.lastuseddate#PS") {
        Some(b) if b.len() >= 8 => i64::from_le_bytes(b[..8].try_into().unwrap()),
        _ => 0,
    }
}

/// 问 Spotlight 要上次打开时间（应用用这个；比读扩展属性慢，只对少数条目用）
pub fn spotlight_last_used(path: &str) -> i64 {
    let out = Command::new("/usr/bin/mdls").args(["-name", "kMDItemLastUsedDate", "-raw", path]).stderr(Stdio::null()).output();
    let Ok(out) = out else { return 0 };
    let s = String::from_utf8_lossy(&out.stdout);
    // 形如 2026-11-03 08:15:42 +0000
    let b = s.trim().as_bytes();
    if b.len() < 19 || b[4] != b'-' {
        return 0;
    }
    let num = |r: std::ops::Range<usize>| -> i64 { s.trim()[r].parse().unwrap_or(0) };
    let (y, m, d, hh, mm, ss) = (num(0..4), num(5..7), num(8..10), num(11..13), num(14..16), num(17..19));
    // 公历日期转成距 1970-01-01 的天数
    let (y2, m2) = if m <= 2 { (y - 1, m + 12) } else { (y, m) };
    let days = 365 * y2 + y2 / 4 - y2 / 100 + y2 / 400 + (153 * (m2 - 3) + 2) / 5 + d - 719469;
    days * 86400 + hh * 3600 + mm * 60 + ss
}

fn spot_cache() -> &'static Mutex<HashMap<String, i64>> {
    static C: std::sync::OnceLock<Mutex<HashMap<String, i64>>> = std::sync::OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 重新扫描时清掉，下次重新问 Spotlight
pub fn clear_spotlight_cache() {
    spot_cache().lock().unwrap().clear();
}

/// 一批应用的上次打开时间。每个要起一次 mdls（几十毫秒），所以并行着问，问过的记下来
pub fn spotlight_last_used_many(paths: &[String]) -> Vec<i64> {
    par_map(paths, 8, |p| {
        if let Some(v) = spot_cache().lock().unwrap().get(p) {
            return *v;
        }
        let v = spotlight_last_used(p);
        spot_cache().lock().unwrap().insert(p.clone(), v);
        v
    })
}

/// 下载来源网址（kMDItemWhereFroms）。扩展属性里是二进制 plist，这里只把里面的网址抠出来。
pub fn where_from(path: &str) -> Vec<String> {
    let Some(b) = getxattr(path, "com.apple.metadata:kMDItemWhereFroms") else { return vec![] };
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut flush = |cur: &mut String, out: &mut Vec<String>| {
        if let Some(i) = cur.find("://") {
            // 往前找协议名的开头
            let start = cur[..i].rfind(|c: char| !c.is_ascii_alphabetic()).map(|k| k + 1).unwrap_or(0);
            let url = cur[start..].to_string();
            if url.len() > 10 && !out.contains(&url) {
                out.push(url);
            }
        }
        cur.clear();
    };
    for &c in &b {
        if (0x21..0x7f).contains(&c) {
            cur.push(c as char);
        } else {
            flush(&mut cur, &mut out);
        }
    }
    flush(&mut cur, &mut out);
    out
}

/// 是哪个应用下载 / 接收的（隔离属性里记着）
pub fn quarantine_agent(path: &str) -> String {
    let Some(b) = getxattr(path, "com.apple.quarantine") else { return String::new() };
    let s = String::from_utf8_lossy(&b);
    s.split(';').nth(2).unwrap_or("").to_string()
}

/// 网址只留域名，给人看
pub fn host_of(url: &str) -> String {
    let rest = url.split("://").nth(1).unwrap_or(url);
    rest.split(|c| c == '/' || c == '?').next().unwrap_or(rest).to_string()
}

// ---------------- 重复文件 ----------------

#[derive(Clone)]
pub struct DupGroup {
    pub size: u64,
    pub nodes: Vec<u32>,
    pub paths: Vec<String>,
    /// true：整个文件内容比过，确认相同；false：只比了大小和头、中、尾三段
    pub verified: bool,
}

#[derive(Default)]
pub struct DupProgress {
    pub stage: AtomicU64, // 0 没开始 1 抽样 2 全文 3 完成
    pub done_bytes: AtomicU64,
    pub total_bytes: AtomicU64,
}

fn sample_hash(path: &str, size: u64) -> Option<u64> {
    let mut f = std::fs::File::open(path).ok()?;
    let mut h = DefaultHasher::new();
    let mut buf = vec![0u8; 64 * 1024];
    let offs = [0u64, (size / 2).saturating_sub(32 * 1024), size.saturating_sub(64 * 1024)];
    for off in offs {
        f.seek(SeekFrom::Start(off)).ok()?;
        let mut got = 0;
        while got < buf.len() {
            let n = f.read(&mut buf[got..]).ok()?;
            if n == 0 {
                break;
            }
            got += n;
        }
        h.write(&buf[..got]);
    }
    Some(h.finish())
}

fn full_hash(path: &str, prog: &DupProgress) -> Option<u64> {
    let mut f = std::fs::File::open(path).ok()?;
    let mut h = DefaultHasher::new();
    let mut buf = vec![0u8; 4 << 20];
    loop {
        let n = f.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        h.write(&buf[..n]);
        prog.done_bytes.fetch_add(n as u64, Relaxed);
    }
    Some(h.finish())
}

fn par_map<T: Send + Sync, R: Send>(items: &[T], threads: usize, f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let next = AtomicUsize::new(0);
    let out: Mutex<Vec<(usize, R)>> = Mutex::new(Vec::with_capacity(items.len()));
    std::thread::scope(|s| {
        for _ in 0..threads.max(1).min(items.len().max(1)) {
            s.spawn(|| loop {
                let i = next.fetch_add(1, Relaxed);
                if i >= items.len() {
                    break;
                }
                let r = f(&items[i]);
                out.lock().unwrap().push((i, r));
            });
        }
    });
    let mut v = out.into_inner().unwrap();
    v.sort_by_key(|x| x.0);
    v.into_iter().map(|x| x.1).collect()
}

/// 找内容相同的大文件。先按大小分组，再比头、中、尾三段，最后在预算内读全文确认。
pub fn find_dups(t: &Tree, min_size: u64, full_budget: u64, prog: &DupProgress) -> Vec<DupGroup> {
    let mut by_size: HashMap<u64, Vec<u32>> = HashMap::new();
    for (i, n) in t.nodes.iter().enumerate() {
        if n.is_dir || n.alloc < min_size || n.logical < min_size {
            continue;
        }
        if n.flags & (F_HARDLINK | F_DATALESS | F_SYMLINK) != 0 {
            continue;
        }
        by_size.entry(n.logical).or_default().push(i as u32);
    }
    let cands: Vec<(u64, u32, String)> = by_size
        .into_iter()
        .filter(|(_, v)| v.len() > 1)
        .flat_map(|(sz, v)| v.into_iter().map(move |i| (sz, i)))
        .map(|(sz, i)| (sz, i, t.path(i)))
        .collect();
    prog.stage.store(1, SeqCst);
    let sampled = par_map(&cands, 8, |(sz, _, p)| sample_hash(p, *sz));
    let mut groups: HashMap<(u64, u64), Vec<usize>> = HashMap::new();
    for (k, h) in sampled.iter().enumerate() {
        if let Some(h) = h {
            groups.entry((cands[k].0, *h)).or_default().push(k);
        }
    }
    let mut gs: Vec<((u64, u64), Vec<usize>)> = groups.into_iter().filter(|(_, v)| v.len() > 1).collect();
    // 能省得多的先确认
    gs.sort_by_key(|(k, v)| std::cmp::Reverse(k.0 * (v.len() as u64 - 1)));
    let mut budget = full_budget;
    let mut to_full: Vec<usize> = Vec::new();
    let mut in_budget = vec![false; gs.len()];
    for (gi, (k, v)) in gs.iter().enumerate() {
        let need = k.0 * v.len() as u64;
        if need <= budget {
            budget -= need;
            in_budget[gi] = true;
            to_full.extend(v.iter().copied());
        }
    }
    prog.total_bytes.store(to_full.iter().map(|k| cands[*k].0).sum(), SeqCst);
    prog.stage.store(2, SeqCst);
    let full = par_map(&to_full, 4, |k| full_hash(&cands[*k].2, prog));
    let full_of: HashMap<usize, Option<u64>> = to_full.iter().copied().zip(full).collect();
    let mut out = Vec::new();
    for (gi, (k, v)) in gs.into_iter().enumerate() {
        if in_budget[gi] {
            let mut sub: HashMap<u64, Vec<usize>> = HashMap::new();
            for i in v {
                if let Some(Some(h)) = full_of.get(&i) {
                    sub.entry(*h).or_default().push(i);
                }
            }
            for (_, m) in sub {
                if m.len() > 1 {
                    out.push(DupGroup {
                        size: k.0,
                        nodes: m.iter().map(|i| cands[*i].1).collect(),
                        paths: m.iter().map(|i| cands[*i].2.clone()).collect(),
                        verified: true,
                    });
                }
            }
        } else {
            out.push(DupGroup {
                size: k.0,
                nodes: v.iter().map(|i| cands[*i].1).collect(),
                paths: v.iter().map(|i| cands[*i].2.clone()).collect(),
                verified: false,
            });
        }
    }
    out.sort_by_key(|g| std::cmp::Reverse(g.size * (g.nodes.len() as u64 - 1)));
    prog.stage.store(3, SeqCst);
    out
}

// ---------------- git ----------------

#[derive(Clone, Default, Debug)]
pub struct GitInfo {
    /// 远端地址（没有远端则为空）
    pub remote: String,
    /// 有没提交的改动
    pub dirty: bool,
    /// 没推到任何远端的提交数
    pub unpushed: u32,
}

fn git(root: &str, args: &[&str], timeout: Duration) -> Option<(i32, String)> {
    let mut child = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["-c", "core.fsmonitor=false", "-c", "core.hooksPath=/dev/null"])
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut s = Vec::new();
        let _ = stdout.take(1 << 20).read_to_end(&mut s);
        s
    });
    let t0 = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(st)) => {
                let out = reader.join().ok()?;
                return Some((st.code().unwrap_or(-1), String::from_utf8_lossy(&out).into_owned()));
            }
            Ok(None) => {
                if t0.elapsed() > timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            Err(_) => return None,
        }
    }
}

pub fn git_info(root: &str) -> Option<GitInfo> {
    let t = Duration::from_secs(4);
    let (code, remote) = git(root, &["remote", "get-url", "origin"], t).or_else(|| Some((1, String::new())))?;
    let mut info = GitInfo { remote: if code == 0 { remote.trim().to_string() } else { String::new() }, ..Default::default() };
    if info.remote.is_empty() {
        if let Some((0, r)) = git(root, &["remote"], t) {
            if let Some(first) = r.lines().next() {
                if let Some((0, u)) = git(root, &["remote", "get-url", first], t) {
                    info.remote = u.trim().to_string();
                }
            }
        }
    }
    let (_, st) = git(root, &["status", "--porcelain", "--untracked-files=no"], Duration::from_secs(6))?;
    info.dirty = !st.trim().is_empty();
    if !info.remote.is_empty() {
        if let Some((0, n)) = git(root, &["rev-list", "--count", "--branches", "--not", "--remotes"], t) {
            info.unpushed = n.trim().parse().unwrap_or(0);
        }
    }
    Some(info)
}

/// 仓库里某个路径：（是否有被 git 跟踪的内容，是否被 .gitignore 忽略）
pub fn git_path_state(root: &str, rel: &str) -> (bool, bool) {
    let t = Duration::from_secs(4);
    let ignored = matches!(git(root, &["check-ignore", "-q", "--", rel], t), Some((0, _)));
    let tracked = match git(root, &["ls-files", "--", rel], t) {
        Some((0, out)) => !out.trim().is_empty(),
        _ => false,
    };
    (tracked, ignored)
}

/// 远端地址去掉账号密码，只留主机和仓库路径
pub fn clean_remote(url: &str) -> String {
    let u = url.trim();
    if let Some(i) = u.find("://") {
        let (scheme, rest) = u.split_at(i + 3);
        let rest = match rest.find('@') {
            Some(a) if rest[..a].find('/').is_none() => &rest[a + 1..],
            _ => rest,
        };
        return format!("{}{}", scheme, rest);
    }
    u.to_string()
}
