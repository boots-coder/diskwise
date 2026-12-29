//! 清理：只把东西移到废纸篓，每次写一份撤销清单；能原样放回，也能在确认后彻底删除并实测腾出了多少。
//!
//! 几条不让步的规矩：
//!   - 移走只用 rename 进废纸篓，绝不直接删。彻底删除是单独的一步，只动本工具自己移进去、
//!     而且还对得上号（同一个 inode）的东西。
//!   - 保护名单、密钥、云盘同步目录、系统应用的资料库、系统区域：服务端直接拒绝，不看页面怎么说。
//!   - 动手前重新看一眼磁盘：东西不在了、变成了别的、扫描之后又有人写过、所属的应用正在运行，
//!     都跳过并说明原因。
//!   - 每一步先记账再动手，中途断电也能从清单里对上号。

use crate::classify::{self, under, Config, Item};
use crate::scan::{F_DATALESS, F_MOUNT};
use crate::server::{self, Server};
use crate::tree::{Node, Tree};
use crate::{reclaim, tr, trf, util};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::ffi::CString;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::atomic::Ordering::SeqCst;

// ---------------- 撤销清单 ----------------

pub const ST_MOVING: &str = "moving"; // 记了账、正要挪（只会在中途断掉时留下）
pub const ST_TRASHED: &str = "trashed"; // 在废纸篓里，空间还没腾出来
pub const ST_RESTORED: &str = "restored"; // 放回去了
pub const ST_PURGED: &str = "purged"; // 本工具彻底删掉了
pub const ST_EMPTIED: &str = "emptied"; // 已不在废纸篓里（多半是用户自己清倒了废纸篓）

#[derive(Clone, Default)]
pub struct Entry {
    /// 磁盘上原来的路径
    pub original: String,
    /// 给人看的路径
    pub display: String,
    /// 在废纸篓里的路径
    pub trash: String,
    pub is_dir: bool,
    /// 账面占用
    pub size: u64,
    /// 只删这一条预计能腾出的
    pub free: u64,
    pub files: u64,
    pub ino: u64,
    pub dev: u64,
    pub bucket: u8,
    pub cat: String,
    pub what: String,
    pub status: String,
    pub note: String,
}

#[derive(Clone, Default)]
pub struct Skip {
    pub display: String,
    pub size: u64,
    pub reason: String,
}

#[derive(Clone, Default)]
pub struct Batch {
    pub id: String,
    pub created_at: i64,
    pub entries: Vec<Entry>,
    /// 这几条（entries 的下标）全都删掉才多腾出的字节数：它们之间共用磁盘块
    pub ties: Vec<(Vec<usize>, u64)>,
    pub skipped: Vec<Skip>,
    pub purged_at: i64,
    /// 彻底删除的那部分预计腾出多少、实测腾出多少（实测可能是负数：同时有别的程序在写盘）
    pub expected: u64,
    pub freed: i64,
    /// 彻底删除时，卷上有几个本地快照（有快照的话，磁盘块要等快照过期才真正腾出）
    pub snapshots: u32,
    /// 演示数据：不碰磁盘，也不存盘
    pub demo: bool,
}

impl Batch {
    /// 挑出来的这些条一起删，预计腾出多少
    pub fn predicted(&self, pick: impl Fn(&Entry) -> bool) -> u64 {
        let own: u64 = self.entries.iter().filter(|e| pick(e)).map(|e| e.free).sum();
        let extra: u64 = self
            .ties
            .iter()
            .filter(|(ids, _)| ids.iter().all(|&i| self.entries.get(i).map_or(false, |e| pick(e))))
            .map(|(_, b)| *b)
            .sum();
        own + extra
    }

    fn to_json(&self) -> Value {
        json!({
            "v": 1, "id": self.id, "created_at": self.created_at,
            "entries": self.entries.iter().map(|e| json!({
                "original": e.original, "display": e.display, "trash": e.trash, "dir": e.is_dir,
                "size": e.size, "free": e.free, "files": e.files, "ino": e.ino, "dev": e.dev,
                "bucket": e.bucket, "cat": e.cat, "what": e.what, "status": e.status, "note": e.note,
            })).collect::<Vec<_>>(),
            "ties": self.ties.iter().map(|(ids, b)| json!({"entries": ids, "bytes": b})).collect::<Vec<_>>(),
            "skipped": self.skipped.iter().map(|k| json!({"display": k.display, "size": k.size, "reason": k.reason})).collect::<Vec<_>>(),
            "purged_at": self.purged_at, "expected": self.expected, "freed": self.freed, "snapshots": self.snapshots,
        })
    }

    fn from_json(v: &Value) -> Option<Batch> {
        let s = |x: &Value| x.as_str().unwrap_or("").to_string();
        let mut b = Batch { id: v["id"].as_str()?.to_string(), created_at: v["created_at"].as_i64()?, ..Default::default() };
        for e in v["entries"].as_array()? {
            b.entries.push(Entry {
                original: s(&e["original"]),
                display: s(&e["display"]),
                trash: s(&e["trash"]),
                is_dir: e["dir"].as_bool().unwrap_or(false),
                size: e["size"].as_u64().unwrap_or(0),
                free: e["free"].as_u64().unwrap_or(0),
                files: e["files"].as_u64().unwrap_or(0),
                ino: e["ino"].as_u64().unwrap_or(0),
                dev: e["dev"].as_u64().unwrap_or(0),
                bucket: e["bucket"].as_u64().unwrap_or(3) as u8,
                cat: s(&e["cat"]),
                what: s(&e["what"]),
                status: s(&e["status"]),
                note: s(&e["note"]),
            });
        }
        for t in v["ties"].as_array().map(|a| a.as_slice()).unwrap_or(&[]) {
            let ids: Vec<usize> = t["entries"].as_array()?.iter().filter_map(|x| x.as_u64().map(|n| n as usize)).collect();
            b.ties.push((ids, t["bytes"].as_u64().unwrap_or(0)));
        }
        for k in v["skipped"].as_array().map(|a| a.as_slice()).unwrap_or(&[]) {
            b.skipped.push(Skip { display: s(&k["display"]), size: k["size"].as_u64().unwrap_or(0), reason: s(&k["reason"]) });
        }
        b.purged_at = v["purged_at"].as_i64().unwrap_or(0);
        b.expected = v["expected"].as_u64().unwrap_or(0);
        b.freed = v["freed"].as_i64().unwrap_or(0);
        b.snapshots = v["snapshots"].as_u64().unwrap_or(0) as u32;
        Some(b)
    }

    /// 给页面和命令行看的样子：清单本身，加上几个现算的合计
    pub fn view(&self) -> Value {
        let count = |st: &str| self.entries.iter().filter(|e| e.status == st).count();
        let mut v = self.to_json();
        v["book"] = json!(self.entries.iter().map(|e| e.size).sum::<u64>());
        v["predicted"] = json!(self.predicted(|_| true));
        v["n_trashed"] = json!(count(ST_TRASHED));
        v["n_restored"] = json!(count(ST_RESTORED));
        v["n_purged"] = json!(count(ST_PURGED));
        v["n_emptied"] = json!(count(ST_EMPTIED));
        v["pending_free"] = json!(self.predicted(|e| e.status == ST_TRASHED));
        v["pending_book"] = json!(self.entries.iter().filter(|e| e.status == ST_TRASHED).map(|e| e.size).sum::<u64>());
        v["demo"] = json!(self.demo);
        v
    }
}

fn journal_dir(data_dir: &str) -> String {
    format!("{}/cleanups", data_dir)
}

fn save(data_dir: &str, b: &Batch) -> Result<(), String> {
    if b.demo {
        return Ok(());
    }
    let dir = journal_dir(data_dir);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let path = format!("{}/{}.json", dir, b.id);
    let tmp = format!("{}.tmp", path);
    let text = serde_json::to_string_pretty(&b.to_json()).map_err(|e| e.to_string())?;
    std::fs::write(&tmp, text).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, &path).map_err(|e| e.to_string())
}

/// 读出所有清单（旧的在前）。上次中途断掉、停在“正要挪”的条目，按磁盘上的实际情况改回来。
pub fn load_all(data_dir: &str) -> Vec<Batch> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(journal_dir(data_dir)) else { return out };
    for e in rd.flatten() {
        let p = e.path();
        if p.extension().and_then(|x| x.to_str()) != Some("json") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&p) else { continue };
        let Ok(v) = serde_json::from_str::<Value>(&text) else { continue };
        let Some(mut b) = Batch::from_json(&v) else { continue };
        let mut fixed = false;
        b.entries.retain_mut(|en| {
            if en.status != ST_MOVING {
                return true;
            }
            fixed = true;
            // 原位置还在：没挪成，这条作废；原位置没了而废纸篓里有：挪成了
            if std::fs::symlink_metadata(&en.original).is_ok() {
                return false;
            }
            en.status = if std::fs::symlink_metadata(&en.trash).is_ok() { ST_TRASHED.into() } else { ST_EMPTIED.into() };
            true
        });
        if fixed {
            b.ties.clear(); // 下标可能对不上了，宁可少算
            let _ = save(data_dir, &b);
        }
        out.push(b);
    }
    out.sort_by(|a, b| a.created_at.cmp(&b.created_at).then_with(|| a.id.cmp(&b.id)));
    out
}

// ---------------- 哪些绝不能动 ----------------

pub fn trash_dir() -> String {
    if let Ok(t) = std::env::var("DISKWISE_TRASH") {
        if !t.trim().is_empty() {
            return t.trim_end_matches('/').to_string();
        }
    }
    format!("{}/.Trash", util::home())
}

fn strip_data(p: &str) -> &str {
    match p.strip_prefix(crate::DATA_ROOT) {
        Some(rest) if rest.starts_with('/') => rest,
        _ => p,
    }
}

/// 两个路径有没有包含关系（谁在谁里面都算）
fn overlaps(a: &str, b: &str) -> bool {
    under(a, b) || under(b, a)
}

pub struct Ctx {
    protect: Vec<String>,
    /// 内置的禁区：（路径，原因编号）
    never: Vec<(String, u8)>,
    own: Vec<String>,
    trash: String,
    home: String,
}

impl Ctx {
    pub fn new(cfg: &Config, data_dir: &str, config_dir: &str) -> Ctx {
        let home = util::home();
        let h = |rest: &str| format!("{}/{}", home, rest);
        let never = vec![
            (h(".ssh"), 0),
            (h(".gnupg"), 0),
            (h(".aws"), 0),
            (h(".kube"), 0),
            (h(".config"), 0),
            (h("Library/Keychains"), 0),
            (h("Library/Mobile Documents"), 1),
            (h("Library/CloudStorage"), 1),
            (h("Library/Mail"), 2),
            (h("Library/Messages"), 2),
            (h("Library/Calendars"), 2),
            (h("Library/Application Support/AddressBook"), 2),
            (h(".claude"), 3),
            (h(".codex"), 3),
        ];
        let mut own = vec![data_dir.to_string(), config_dir.to_string()];
        if let Ok(exe) = std::env::current_exe() {
            own.push(exe.to_string_lossy().into_owned());
        }
        let own = own.iter().map(|p| strip_data(p).trim_end_matches('/').to_string()).filter(|p| p.len() > 1).collect();
        Ctx { protect: cfg.protect.clone(), never, own, trash: strip_data(&trash_dir()).to_string(), home }
    }
}

/// 这一条为什么不能清理（不看磁盘现状，只看它是什么、在哪）。None = 可以。
pub fn lock_reason(it: &Item, flags: u16, ctx: &Ctx) -> Option<String> {
    let p = it.path.as_str();
    if it.protected || it.bucket == classify::B_PROTECTED {
        return Some(tr!("在保护名单里", "On your protect list").into());
    }
    if let Some(hit) = ctx.protect.iter().find(|x| under(p, x)) {
        return Some(trf!("在保护名单的目录 {} 里", "Inside {}, which is on your protect list", hit));
    }
    if let Some(hit) = ctx.protect.iter().find(|x| under(x, p)) {
        return Some(trf!("里面有保护名单里的目录：{}", "Contains a folder on your protect list: {}", hit));
    }
    if it.v.sys() || it.bucket == classify::B_SYSTEM {
        return Some(tr!("系统或其他用户的区域，只展示", "System or another user's area; shown for information only").into());
    }
    if it.rest {
        return Some(
            tr!(
                "这一条是目录里零散内容的合计，不是能整个挪走的一件东西；到面积图里进这个目录挑",
                "This row is the sum of loose files in a folder, not one thing that can be moved; open the folder in the map and pick there"
            )
            .into(),
        );
    }
    if let Some((_, kind)) = ctx.never.iter().find(|(x, _)| overlaps(p, x)) {
        return Some(
            match kind {
                0 => tr!("放着密钥和登录凭据，diskwise 不碰", "Holds keys and credentials; diskwise never touches it"),
                1 => tr!(
                    "在云盘同步目录里：这里删了，云端和其他设备上也会跟着删。请在访达或云盘应用里处理",
                    "Inside a cloud-synced folder: deleting here also deletes it from the cloud and your other devices. Handle it in Finder or the cloud app"
                ),
                2 => tr!(
                    "系统应用自己管的资料库，直接挪走会弄坏它；请在对应的应用里删",
                    "A library managed by a system app; moving it would break the app. Delete from inside the app instead"
                ),
                _ => tr!(
                    "AI 编程工具的对话记录和记忆，删了找不回来，diskwise 不碰",
                    "Conversation history and memory of AI coding tools; it cannot be regenerated, so diskwise never touches it"
                ),
            }
            .into(),
        );
    }
    if p.split('/').any(|c| c.ends_with(".photoslibrary")) {
        return Some(tr!("照片图库，请在“照片”应用里删", "A Photos library; delete from inside Photos instead").into());
    }
    if ctx.own.iter().any(|x| overlaps(p, x)) {
        return Some(tr!("这是 diskwise 自己的文件", "These are diskwise's own files").into());
    }
    if overlaps(p, &ctx.trash) {
        return Some(
            tr!(
                "已经在废纸篓里了：在访达里清倒废纸篓，空间才会腾出来",
                "Already in the Trash: empty the Trash in Finder to actually free the space"
            )
            .into(),
        );
    }
    // 太靠上的目录：整个个人目录、“文稿”“资源库”这类总目录，范围太大
    let rel: Option<Vec<&str>> = if p == ctx.home {
        Some(Vec::new())
    } else if under(p, &ctx.home) {
        Some(p[ctx.home.len() + 1..].split('/').collect())
    } else {
        None
    };
    let too_broad = match &rel {
        Some(r) => {
            r.is_empty()
                || (r.len() == 1
                    && matches!(r[0], "Documents" | "Desktop" | "Downloads" | "Movies" | "Music" | "Pictures" | "Library" | "Public" | "Applications"))
                || (r.len() == 2
                    && r[0] == "Library"
                    && matches!(
                        r[1],
                        "Application Support" | "Containers" | "Group Containers" | "Preferences" | "Caches" | "Developer" | "Logs"
                    ))
        }
        None => p.split('/').filter(|c| !c.is_empty()).count() < 2,
    };
    if too_broad {
        return Some(
            tr!(
                "这是一整类东西的总目录，范围太大；进去挑具体的条目",
                "This is the top folder of a whole category and too broad; open it and pick specific items"
            )
            .into(),
        );
    }
    if flags & F_DATALESS != 0 {
        return Some(tr!("内容在云端，本地只是占位，删了腾不出空间", "The content lives in the cloud; the local copy is a placeholder and frees nothing").into());
    }
    if flags & F_MOUNT != 0 {
        return Some(tr!("这是另一个卷的挂载点", "This is the mount point of another volume").into());
    }
    None
}

// ---------------- 动手前看一眼现状 ----------------

struct AppInfo {
    name: String,
    bid: String,
    path: String,
}

struct Live {
    exes: Vec<(u32, String)>,
    cwds: Vec<(u32, String)>,
    apps: Vec<AppInfo>,
    trash_dev: u64,
    scan_start: i64,
    home: String,
}

fn run_cmd(cmd: &str, args: &[&str]) -> String {
    std::process::Command::new(cmd)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default()
}

impl Live {
    fn gather(trash: &str, scan_start: i64) -> Result<Live, String> {
        let md = std::fs::metadata(trash).map_err(|e| {
            trf!("找不到废纸篓 {}（{}）", "Cannot find the Trash at {} ({})", trash, e)
        })?;
        let me = std::process::id();
        // 所有进程的可执行文件路径
        let mut exes = Vec::new();
        for l in run_cmd("/bin/ps", &["-axo", "pid=,stat=,comm="]).lines() {
            let mut it = l.trim_start().splitn(3, char::is_whitespace);
            let (Some(pid), Some(rest)) = (it.next(), it.next().map(|st| (st, it.next().unwrap_or("")))) else { continue };
            let (stat, comm) = (rest.0, rest.1.trim());
            let Ok(pid) = pid.parse::<u32>() else { continue };
            // 正在退出的（E）和已经死了只等收尸的（Z）不算在运行
            if pid != me && !stat.contains('E') && !stat.contains('Z') && !comm.is_empty() {
                exes.push((pid, comm.to_string()));
            }
        }
        // 各进程的当前目录
        let mut cwds = Vec::new();
        let mut pid = 0u32;
        for l in run_cmd("/usr/sbin/lsof", &["-n", "-P", "-a", "-d", "cwd", "-Fpn"]).lines() {
            if let Some(p) = l.strip_prefix('p') {
                pid = p.parse().unwrap_or(0);
            } else if let Some(n) = l.strip_prefix('n') {
                if pid != 0 && pid != me && n.len() > 1 && exes.iter().any(|(p, _)| *p == pid) {
                    cwds.push((pid, n.to_string()));
                }
            }
        }
        // 正在运行的应用：名字、bundle id、所在位置
        let mut apps: Vec<AppInfo> = Vec::new();
        let mut name = String::new();
        let mut bid = String::new();
        for l in run_cmd("/usr/bin/lsappinfo", &["list"]).lines() {
            let t = l.trim();
            if let Some(i) = t.find(") \"") {
                if t[..i].chars().all(|c| c.is_ascii_digit()) {
                    name = t[i + 3..].split('"').next().unwrap_or("").to_string();
                    bid.clear();
                    continue;
                }
            }
            if let Some(r) = t.strip_prefix("bundleID=\"") {
                bid = r.trim_end_matches('"').to_string();
            } else if let Some(r) = t.strip_prefix("bundle path=\"") {
                let path = r.trim_end_matches('"').to_string();
                if !name.is_empty() {
                    apps.push(AppInfo { name: name.clone(), bid: bid.clone(), path });
                }
            }
        }
        Ok(Live { exes, cwds, apps, trash_dev: md.dev(), scan_start, home: util::home() })
    }

    fn proc_name(&self, pid: u32) -> String {
        self.exes
            .iter()
            .find(|(p, _)| *p == pid)
            .map(|(_, e)| e.rsplit('/').next().unwrap_or(e).to_string())
            .unwrap_or_else(|| "?".into())
    }
}

fn norm(s: &str) -> String {
    s.chars().filter(|c| c.is_alphanumeric()).flat_map(|c| c.to_lowercase()).collect()
}

/// 这个路径是哪个正在运行的应用的数据。只认 ~/Library 下面按应用分目录的那几处。
fn owner_running(disp: &str, home: &str, apps: &[AppInfo]) -> Option<String> {
    // 条目本身是应用，或在某个应用包里面
    if let Some(i) = disp.find(".app") {
        let end = i + 4;
        if disp.len() == end || disp.as_bytes()[end] == b'/' {
            let bundle = &disp[..end];
            if let Some(a) = apps.iter().find(|a| overlaps(&a.path, bundle)) {
                return Some(a.name.clone());
            }
        }
    }
    if !under(disp, home) || disp == home {
        return None;
    }
    let rel: Vec<&str> = disp[home.len() + 1..].split('/').collect();
    if rel.len() < 3 || rel[0] != "Library" {
        return None;
    }
    if !matches!(
        rel[1],
        "Caches" | "Application Support" | "Containers" | "Group Containers" | "Logs" | "Saved Application State" | "WebKit" | "HTTPStorages"
            | "Application Scripts" | "Cookies"
    ) {
        return None;
    }
    let k1 = rel[2].to_lowercase();
    let n1 = norm(rel[2]);
    let n2 = rel.get(3).map(|s| norm(s)).unwrap_or_default();
    const GENERIC: [&str; 14] =
        ["helper", "app", "client", "agent", "desktop", "mac", "macos", "osx", "launcher", "main", "daemon", "service", "renderer", "plugin"];
    for a in apps {
        let name = norm(&a.name);
        let bid = a.bid.to_lowercase();
        let mut hit = false;
        if !bid.is_empty() {
            let last = norm(bid.rsplit('.').next().unwrap_or(""));
            hit = k1 == bid
                || k1.starts_with(&format!("{}.", bid))
                || k1.ends_with(&format!(".{}", bid))
                || bid.starts_with(&format!("{}.", k1)) && k1.contains('.')
                || (last.len() >= 4 && !GENERIC.contains(&last.as_str()) && (n1 == last || (!n2.is_empty() && n2 == last)));
        }
        if !hit && name.len() >= 3 {
            hit = n1 == name || (!n2.is_empty() && (format!("{}{}", n1, n2) == name || (n2 == name && name.len() >= 4)));
        }
        if hit {
            return Some(a.name.clone());
        }
    }
    None
}

/// 目录里有没有扫描开始之后改过的东西；有就返回其中一个的路径（尽量给一个具体的文件）
fn changed_since(root: &str, since: i64) -> Option<String> {
    let now = util::now();
    let fresh = |m: &std::fs::Metadata| m.mtime() > since && m.mtime() < now + 86400;
    // 改过的目录先看：改动多半就在它里面
    let mut hot: Vec<String> = Vec::new();
    let mut cold = vec![root.to_string()];
    let mut dir_hit: Option<String> = None;
    loop {
        let dir = match hot.pop() {
            Some(d) => d,
            // 已经知道有目录变过，变过的目录也都看完了：不用再把剩下的全走一遍
            None if dir_hit.is_some() => return dir_hit,
            None => match cold.pop() {
                Some(d) => d,
                None => return None,
            },
        };
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            let Ok(md) = std::fs::symlink_metadata(&p) else { continue };
            let ps = p.to_string_lossy().into_owned();
            if md.is_dir() {
                if fresh(&md) {
                    if dir_hit.is_none() {
                        dir_hit = Some(ps.clone());
                    }
                    hot.push(ps);
                } else {
                    cold.push(ps);
                }
            } else if fresh(&md) {
                return Some(ps);
            }
        }
    }
}

/// 能重新生成的东西：扫描之后又写过也无所谓
fn regenerable(it: &Item) -> bool {
    !it.v.rule.is_empty() && matches!(it.v.cat, "缓存" | "日志" | "构建产物" | "依赖包" | "模型缓存")
}

/// 对着磁盘现状再核一遍。通过就返回这个东西的 (inode, 设备号)。
fn running_msg(app: &str) -> String {
    trf!("{} 正在运行，先退出它再清理它的数据", "{} is running; quit it before cleaning its data", app)
}

fn live_check(it: &Item, node: &Node, lv: &Live) -> Result<(u64, u64), String> {
    let md = match std::fs::symlink_metadata(&it.real) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(tr!("已经不在了（扫描之后被删掉或挪走了）", "No longer there (deleted or moved since the scan)").into())
        }
        Err(e) => return Err(trf!("现在读不了：{}", "Cannot be read now: {}", e)),
    };
    if md.file_type().is_symlink() {
        return Err(tr!("现在是个符号链接，不动它", "It is a symlink now; left alone").into());
    }
    if md.is_dir() != it.is_dir {
        return Err(tr!("和扫描时不是同一种东西了，重新扫描后再定", "It is no longer the same kind of thing as when scanned; rescan first").into());
    }
    // 路径中间不能有符号链接：不然挪走的可能是别处的东西
    match std::fs::canonicalize(&it.real) {
        Ok(c) if strip_data(&c.to_string_lossy()) == strip_data(&it.real) => {}
        _ => return Err(tr!("路径里有符号链接，不动它", "The path goes through a symlink; left alone").into()),
    }
    if md.dev() != lv.trash_dev {
        return Err(tr!("在另一个卷上，这一版只处理和废纸篓同一个卷上的东西", "On another volume; this version only handles items on the same volume as the Trash").into());
    }
    if !regenerable(it) {
        let stale = tr!("扫描之后改过，重新扫描后再定", "Modified since the scan; rescan first");
        if !it.is_dir {
            if md.mtime() != node.mtime || md.len() != node.logical {
                return Err(stale.into());
            }
        } else if md.mtime() > lv.scan_start {
            return Err(stale.into());
        } else if let Some(p) = changed_since(&it.real, lv.scan_start) {
            let name = p.rsplit('/').next().unwrap_or(&p).to_string();
            return Err(trf!("扫描之后里面又有改动（比如 {}），重新扫描后再定", "Something inside changed since the scan (e.g. {}); rescan first", name));
        }
    }
    let inside = |q: &str| under(strip_data(q), &it.path);
    if let Some((pid, exe)) = lv.exes.iter().find(|(_, e)| inside(e)) {
        let name = exe.rsplit('/').next().unwrap_or(exe);
        return Err(trf!("里面有程序正在运行（{}，进程 {}），先退出它", "A program inside it is running ({}, pid {}); quit it first", name, pid));
    }
    if it.is_dir {
        if let Some((pid, _)) = lv.cwds.iter().find(|(_, c)| inside(c)) {
            return Err(trf!(
                "有程序正在这个目录里工作（{}，进程 {}），先让它退出",
                "A program is working inside this folder ({}, pid {}); let it exit first",
                lv.proc_name(*pid),
                pid
            ));
        }
    }
    if let Some(app) = owner_running(&it.path, &lv.home, &lv.apps) {
        return Err(running_msg(&app));
    }
    Ok((md.ino(), md.dev()))
}

// ---------------- 挪进废纸篓、放回、彻底删除 ----------------

fn rename_excl(from: &str, to: &str) -> Result<(), i32> {
    let (Ok(a), Ok(b)) = (CString::new(from), CString::new(to)) else { return Err(libc::EINVAL) };
    // RENAME_EXCL：目标已经有东西就失败，绝不覆盖
    if unsafe { libc::renamex_np(a.as_ptr(), b.as_ptr(), libc::RENAME_EXCL) } == 0 {
        return Ok(());
    }
    let e = std::io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO);
    if e == libc::ENOTSUP || e == libc::EINVAL {
        // 这个文件系统不支持“不覆盖”的改名：自己先看一眼
        if std::fs::symlink_metadata(to).is_ok() {
            return Err(libc::EEXIST);
        }
        return std::fs::rename(from, to).map_err(|x| x.raw_os_error().unwrap_or(libc::EIO));
    }
    Err(e)
}

fn errno_text(e: i32) -> String {
    match e {
        libc::EACCES | libc::EPERM => tr!("没有权限挪动它（可能属于系统或别的用户，或者带了锁定标记）", "No permission to move it (owned by the system or another user, or locked)").into(),
        libc::EXDEV => tr!("在另一个卷上", "On another volume").into(),
        libc::ENOENT => tr!("已经不在了", "No longer there").into(),
        _ => std::io::Error::from_raw_os_error(e).to_string(),
    }
}

fn can_write(p: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(p.as_os_str().as_bytes()).map_or(false, |c| unsafe { libc::access(c.as_ptr(), libc::W_OK) } == 0)
}

/// 挪进废纸篓被拒时，尽量说清是哪一种
fn move_denied(src: &str, is_dir: bool) -> String {
    let p = Path::new(src);
    if !p.parent().map_or(false, can_write) {
        return errno_text(libc::EACCES);
    }
    if is_dir && !can_write(p) {
        // 目录搬到别处要改它里面的“..”，目录本身只读就搬不了
        return tr!("这个目录本身是只读的，挪不动（没有去改它的权限）", "The folder itself is read-only and cannot be moved (its permissions were left as they are)").into();
    }
    // 所在的目录能写、自己也没问题：多半是系统没让这个程序碰废纸篓
    tr!(
        "系统没让这个程序把它放进废纸篓。到“系统设置 → 隐私与安全性 → 完全磁盘访问权限”里，给运行 diskwise 的终端或应用打开，再试一次；它带了锁定标记的话，先在访达里解锁",
        "macOS did not let this program put it in the Trash. In System Settings → Privacy & Security → Full Disk Access, enable the terminal or app that runs diskwise and try again; if the item is locked, unlock it in Finder first"
    )
    .into()
}

/// 重名时的备用名字：文件是 `名字 2.扩展名`，目录直接在后面加（目录名里的点不是扩展名）
fn alt_name(name: &str, k: usize, tag: &str, is_dir: bool) -> String {
    let (stem, ext) = match name.rfind('.') {
        Some(i) if !is_dir && i > 0 && name.len() - i <= 12 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    let mut stem = stem.to_string();
    while stem.len() > 200 {
        stem.pop();
    }
    format!("{}{} {}{}", stem, tag, k, ext)
}

fn vol_free(root: &str) -> u64 {
    util::volume_stats(root).1
}

/// 删完以后可用空间要过一会儿才稳定：每半秒看一次，连着三次不变或者等满 12 秒为止
fn settled_free(root: &str) -> u64 {
    let mut last = vol_free(root);
    let mut same = 0;
    for _ in 0..24 {
        std::thread::sleep(std::time::Duration::from_millis(500));
        let now = vol_free(root);
        if now == last {
            same += 1;
            if same >= 3 {
                break;
            }
        } else {
            same = 0;
            last = now;
        }
    }
    last
}

fn local_snapshots(root: &str) -> u32 {
    run_cmd("/usr/bin/tmutil", &["listlocalsnapshots", root]).lines().filter(|l| l.trim().starts_with("com.apple")).count() as u32
}

fn err_json(msg: &str) -> Value {
    json!({"ok": false, "error": msg})
}

fn batch_id(t: i64, taken: &[Batch]) -> String {
    let base = util::stamp(t);
    let mut id = base.clone();
    let mut k = 2;
    while taken.iter().any(|b| b.id == id) {
        id = format!("{}-{}", base, k);
        k += 1;
    }
    id
}

/// 和磁盘上的清单对齐：命令行那边可能刚撤销过一批
fn sync(s: &Server) -> bool {
    if s.demo.is_some() {
        return false;
    }
    let fresh = load_all(&s.data_dir);
    let print = |bs: &[Batch]| -> Vec<(String, Vec<String>)> { bs.iter().map(|b| (b.id.clone(), b.entries.iter().map(|e| e.status.clone()).collect())).collect() };
    let mut cur = s.batches.lock().unwrap();
    // 别的进程（比如命令行里的 undo）动过的话，调用的人要把条目上的标记也刷新
    let changed = print(&cur) != print(&fresh);
    *cur = fresh;
    changed
}

/// 选中的这些条一起删能腾出多少（只算、不动）。锁住的和已经移走的不算。
pub fn plan(s: &Server, ids: &[usize], gen: u64) -> Value {
    let Some(a) = s.app.read().unwrap().clone() else { return err_json(tr!("还没有扫描结果", "No scan results yet")) };
    if s.gen.load(SeqCst) != gen {
        return json!({"ok": false, "stale": true});
    }
    let mut ok: HashSet<usize> = HashSet::new();
    let mut locked = 0;
    for &i in ids {
        match a.items.get(i) {
            Some(it) if it.gone == 0 && it.lock.is_none() => {
                ok.insert(i);
            }
            Some(_) => locked += 1,
            None => {}
        }
    }
    let free = reclaim::together(&a.items, &a.cross, |i| ok.contains(&i.id));
    let book: u64 = ok.iter().map(|&i| a.items[i].size).sum();
    // 和没选的条目共用、现在删腾不出的部分
    let mut tied_out = 0u64;
    let mut partners: HashSet<u32> = HashSet::new();
    for c in a.cross.iter() {
        let inn = c.items.iter().filter(|&&i| ok.contains(&(i as usize))).count();
        if inn > 0 && inn < c.items.len() {
            tied_out += c.bytes;
            partners.extend(c.items.iter().filter(|&&i| !ok.contains(&(i as usize))));
        }
    }
    json!({"ok": true, "count": ok.len(), "free": free, "book": book, "tied_out": tied_out, "partners": partners.len(), "locked": locked})
}

/// 把选中的条目移到废纸篓。返回这一批的清单，以及跳过了哪些、为什么。
pub fn run(s: &Server, ids: &[usize], gen: u64) -> Value {
    if s.cleaning.swap(true, SeqCst) {
        return err_json(tr!("上一批还没做完，稍等", "The previous batch is still running; wait a moment"));
    }
    let out = run_inner(s, ids, gen);
    s.cleaning.store(false, SeqCst);
    out
}

fn run_inner(s: &Server, ids: &[usize], gen: u64) -> Value {
    let Some(a) = s.app.read().unwrap().clone() else { return err_json(tr!("还没有扫描结果", "No scan results yet")) };
    if s.gen.load(SeqCst) != gen {
        return err_json(tr!("结果刚刚更新过，请再看一眼再点", "The results were just refreshed; review them and click again"));
    }
    if s.scanning.load(SeqCst) || a.tree.meta.partial {
        return err_json(tr!("正在扫描，扫完再清理", "A scan is running; clean after it finishes"));
    }
    let demo = s.demo.is_some();
    sync(s);
    let cfg = Config::load(&s.config_dir, &util::home());
    let ctx = Ctx::new(&cfg, &s.data_dir, &s.config_dir);
    let m = &a.tree.meta;
    let scan_start = m.scanned_at - (m.duration_ms / 1000) as i64 - 2;
    let trash = trash_dir();
    let live = if demo {
        None
    } else {
        match Live::gather(&trash, scan_start) {
            Ok(l) => Some(l),
            Err(e) => return err_json(&e),
        }
    };
    let mut seen: HashSet<usize> = HashSet::new();
    let mut skipped: Vec<Skip> = Vec::new();
    let mut todo: Vec<(usize, u64, u64)> = Vec::new();
    for &i in ids {
        let Some(it) = a.items.get(i) else { continue };
        if !seen.insert(i) || it.gone != 0 {
            continue;
        }
        let node = &a.tree.nodes[it.node as usize];
        // 这里重新判一遍，不信条目上存着的结果：保护名单可能刚改过
        let verdict = match lock_reason(it, node.flags, &ctx) {
            Some(r) => Err(r),
            None => match &live {
                Some(lv) => live_check(it, node, lv),
                // 演示：没有真磁盘可查，只假装有一个应用开着
                None => match crate::demo::running(&it.path) {
                    Some(app) => Err(running_msg(app)),
                    None => Ok((0, 0)),
                },
            },
        };
        match verdict {
            Ok((ino, dev)) => todo.push((i, ino, dev)),
            Err(reason) => skipped.push(Skip { display: it.path.clone(), size: it.size, reason }),
        }
    }
    let now = util::now();
    let mut batch = Batch { created_at: now, demo, ..Default::default() };
    batch.id = batch_id(now, &s.batches.lock().unwrap());
    let mut moved_ids: Vec<usize> = Vec::new();
    for (i, ino, dev) in todo {
        let it = &a.items[i];
        let mut en = Entry {
            original: it.real.clone(),
            display: it.path.clone(),
            trash: String::new(),
            is_dir: it.is_dir,
            size: it.size,
            free: it.free,
            files: it.files,
            ino,
            dev,
            bucket: it.bucket,
            cat: it.v.cat.to_string(),
            what: it.v.what.clone(),
            status: ST_MOVING.into(),
            note: String::new(),
        };
        if demo {
            en.status = ST_TRASHED.into();
            batch.entries.push(en);
            moved_ids.push(i);
            continue;
        }
        let name = it.real.rsplit('/').next().unwrap_or("").to_string();
        if name.is_empty() || name == "." || name == ".." {
            skipped.push(Skip { display: it.path.clone(), size: it.size, reason: tr!("路径不对劲，没动它", "The path looks wrong; left alone").into() });
            continue;
        }
        let mut result: Result<(), String> = Err(tr!("废纸篓里重名的太多了", "Too many items with the same name in the Trash").into());
        batch.entries.push(en);
        let last = batch.entries.len() - 1;
        for k in 0..40 {
            let cand = if k == 0 { name.clone() } else { alt_name(&name, k + 1, "", it.is_dir) };
            batch.entries[last].trash = format!("{}/{}", trash, cand);
            // 先记账再动手
            if let Err(e) = save(&s.data_dir, &batch) {
                result = Err(trf!("撤销清单写不进去（{}），没动它", "Could not write the undo journal ({}); left alone", e));
                break;
            }
            match rename_excl(&it.real, &batch.entries[last].trash) {
                Ok(()) => {
                    result = Ok(());
                    break;
                }
                Err(e) if e == libc::EEXIST || e == libc::ENOTEMPTY => continue,
                Err(e) if e == libc::EACCES || e == libc::EPERM => {
                    result = Err(move_denied(&it.real, it.is_dir));
                    break;
                }
                Err(e) => {
                    result = Err(errno_text(e));
                    break;
                }
            }
        }
        match result {
            Ok(()) => {
                batch.entries[last].status = ST_TRASHED.into();
                moved_ids.push(i);
            }
            Err(reason) => {
                batch.entries.pop();
                skipped.push(Skip { display: it.path.clone(), size: it.size, reason });
            }
        }
    }
    batch.skipped = skipped;
    if batch.entries.is_empty() {
        // 一条也没挪成：不留清单，只把原因告诉页面
        if !demo {
            let _ = std::fs::remove_file(format!("{}/{}.json", journal_dir(&s.data_dir), batch.id));
        }
        return json!({"ok": true, "moved": 0, "batch": batch.view()});
    }
    // 这一批内部互相共用磁盘块的：一起删才腾得出，记进清单里
    let pos: HashMap<u32, usize> = moved_ids.iter().enumerate().map(|(k, &i)| (i as u32, k)).collect();
    for c in a.cross.iter() {
        if c.items.iter().all(|i| pos.contains_key(i)) {
            batch.ties.push((c.items.iter().map(|i| pos[i]).collect(), c.bytes));
        }
    }
    if let Err(e) = save(&s.data_dir, &batch) {
        eprintln!("{}", trf!("撤销清单没写成：{}", "Could not write the undo journal: {}", e));
    }
    let view = batch.view();
    let moved = batch.entries.len();
    s.batches.lock().unwrap().push(batch);
    server::refresh_gone(s);
    json!({"ok": true, "moved": moved, "batch": view})
}

fn restore_one(en: &mut Entry) -> Result<(), String> {
    let md = match std::fs::symlink_metadata(&en.trash) {
        Ok(m) => m,
        Err(_) => {
            en.status = ST_EMPTIED.into();
            return Err(tr!("已经不在废纸篓里了（废纸篓被清倒过），放不回来", "No longer in the Trash (it was emptied); cannot be put back").into());
        }
    };
    if md.ino() != en.ino || md.dev() != en.dev {
        en.status = ST_EMPTIED.into();
        return Err(tr!("废纸篓里那个同名的东西不是当初移进去的那个，没动它", "The item with that name in the Trash is not the one diskwise moved; left alone").into());
    }
    if let Some(parent) = Path::new(&en.original).parent() {
        std::fs::create_dir_all(parent).map_err(|e| trf!("原来所在的目录建不回来：{}", "Could not recreate the original folder: {}", e))?;
    }
    let (dir, name) = match en.original.rfind('/') {
        Some(i) => (&en.original[..i], &en.original[i + 1..]),
        None => return Err(tr!("原路径不对劲", "The original path looks wrong").into()),
    };
    for k in 0..40 {
        // 原位置又有了同名的新东西（比如应用重建了缓存）：不覆盖，放在旁边
        let alt = alt_name(name, k, tr!("（放回）", " (restored)"), en.is_dir);
        let target = if k == 0 { en.original.clone() } else { format!("{}/{}", dir, alt) };
        match rename_excl(&en.trash, &target) {
            Ok(()) => {
                en.status = ST_RESTORED.into();
                en.note = if k == 0 {
                    String::new()
                } else {
                    trf!("原位置已经有新的同名内容，放回到了它旁边，名字是 {}", "The original place already had a new item of the same name; restored next to it as {}", alt)
                };
                return Ok(());
            }
            Err(e) if e == libc::EEXIST || e == libc::ENOTEMPTY => continue,
            Err(e) => return Err(errno_text(e)),
        }
    }
    Err(tr!("原位置重名的太多了", "Too many items with the same name at the original place").into())
}

/// 撤销：把这一批（或其中一条）从废纸篓放回原处
pub fn undo(s: &Server, id: &str, only: Option<usize>) -> Value {
    if s.cleaning.swap(true, SeqCst) {
        return err_json(tr!("上一步还没做完，稍等", "The previous step is still running; wait a moment"));
    }
    sync(s);
    let out = (|| {
        let mut bs = s.batches.lock().unwrap();
        let Some(b) = bs.iter_mut().find(|b| b.id == id) else { return err_json(tr!("没有这一批", "No such batch")) };
        let mut restored = 0;
        let mut problems: Vec<Value> = Vec::new();
        for (k, en) in b.entries.iter_mut().enumerate() {
            if en.status != ST_TRASHED || only.map_or(false, |o| o != k) {
                continue;
            }
            let r = if b.demo {
                en.status = ST_RESTORED.into();
                Ok(())
            } else {
                restore_one(en)
            };
            match r {
                Ok(()) => restored += 1,
                Err(reason) => {
                    en.note = reason.clone();
                    problems.push(json!({"display": en.display, "reason": reason}));
                }
            }
        }
        if let Err(e) = save(&s.data_dir, b) {
            eprintln!("{}", trf!("撤销清单没写成：{}", "Could not write the undo journal: {}", e));
        }
        json!({"ok": true, "restored": restored, "problems": problems, "batch": b.view()})
    })();
    s.cleaning.store(false, SeqCst);
    server::refresh_gone(s);
    out
}

fn make_writable(root: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        if let Ok(md) = std::fs::symlink_metadata(&d) {
            let _ = std::fs::set_permissions(&d, std::fs::Permissions::from_mode(md.mode() | 0o700));
        }
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                stack.push(e.path());
            }
        }
    }
}

fn purge_one(en: &mut Entry, trash: &str) -> Result<(), String> {
    // 只删废纸篓里的直接子项，而且必须还是当初移进去的那一个
    let p = Path::new(&en.trash);
    let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let parent_ok = p.parent().map_or(false, |d| d == Path::new(trash));
    if en.trash.is_empty() || name.is_empty() || name == "." || name == ".." || !parent_ok {
        return Err(tr!("清单里记的位置不在废纸篓里，没动它", "The journal entry does not point into the Trash; left alone").into());
    }
    let md = match std::fs::symlink_metadata(p) {
        Ok(m) => m,
        Err(_) => {
            en.status = ST_EMPTIED.into();
            return Err(tr!("已经不在废纸篓里了", "No longer in the Trash").into());
        }
    };
    if md.ino() != en.ino || md.dev() != en.dev {
        en.status = ST_EMPTIED.into();
        return Err(tr!("废纸篓里那个同名的东西不是当初移进去的那个，没动它", "The item with that name in the Trash is not the one diskwise moved; left alone").into());
    }
    let rm = |p: &Path| if md.is_dir() { std::fs::remove_dir_all(p) } else { std::fs::remove_file(p) };
    if rm(p).is_err() && std::fs::symlink_metadata(p).is_ok() {
        // 只读目录（比如 Go 的模块缓存）删不动：先加上写权限再试一次
        if md.is_dir() {
            make_writable(p);
        }
        if let Err(e) = rm(p) {
            return Err(trf!("删不掉（{}）；可以在访达里清倒废纸篓", "Could not delete it ({}); try emptying the Trash in Finder", e));
        }
    }
    en.status = ST_PURGED.into();
    Ok(())
}

/// 彻底删除这一批里还在废纸篓的那些，并实测可用空间多了多少
pub fn purge(s: &Server, id: &str) -> Value {
    if s.cleaning.swap(true, SeqCst) {
        return err_json(tr!("上一步还没做完，稍等", "The previous step is still running; wait a moment"));
    }
    sync(s);
    let out = (|| {
        let mut bs = s.batches.lock().unwrap();
        let Some(b) = bs.iter_mut().find(|b| b.id == id) else { return err_json(tr!("没有这一批", "No such batch")) };
        let trash = trash_dir();
        let before = if b.demo { 0 } else { vol_free(&s.root) };
        let mut done: HashSet<usize> = HashSet::new();
        let mut problems: Vec<Value> = Vec::new();
        for (k, en) in b.entries.iter_mut().enumerate() {
            if en.status != ST_TRASHED {
                continue;
            }
            let r = if b.demo {
                en.status = ST_PURGED.into();
                Ok(())
            } else {
                purge_one(en, &trash)
            };
            match r {
                Ok(()) => {
                    done.insert(k);
                }
                Err(reason) => {
                    en.note = reason.clone();
                    problems.push(json!({"display": en.display, "reason": reason}));
                }
            }
        }
        if !done.is_empty() {
            let own: u64 = done.iter().map(|&k| b.entries[k].free).sum();
            let extra: u64 = b.ties.iter().filter(|(ids, _)| ids.iter().all(|i| done.contains(i))).map(|(_, x)| *x).sum();
            let expected = own + extra;
            let freed = if b.demo {
                s.demo.as_ref().map(|d| d.purge(expected)).unwrap_or(expected as i64)
            } else {
                settled_free(&s.root) as i64 - before as i64
            };
            b.expected += expected;
            b.freed += freed;
            b.purged_at = util::now();
            b.snapshots = if b.demo { 0 } else { local_snapshots(&s.root) };
        }
        if let Err(e) = save(&s.data_dir, b) {
            eprintln!("{}", trf!("撤销清单没写成：{}", "Could not write the undo journal: {}", e));
        }
        json!({"ok": true, "purged": done.len(), "problems": problems, "batch": b.view()})
    })();
    s.cleaning.store(false, SeqCst);
    server::refresh_gone(s);
    out
}

/// 清理记录（新的在前）。顺便看一眼还记着“在废纸篓里”的那些是不是还在。
pub fn history(s: &Server) -> Value {
    let mut changed = !s.cleaning.load(SeqCst) && sync(s);
    let mut bs = s.batches.lock().unwrap();
    for b in bs.iter_mut() {
        if b.demo {
            continue;
        }
        let mut touched = false;
        for en in b.entries.iter_mut() {
            if en.status == ST_TRASHED && std::fs::symlink_metadata(&en.trash).is_err() {
                en.status = ST_EMPTIED.into();
                touched = true;
            }
        }
        if touched {
            let _ = save(&s.data_dir, b);
            changed = true;
        }
    }
    let list: Vec<Value> = bs.iter().rev().take(50).map(|b| b.view()).collect();
    drop(bs);
    if changed {
        server::refresh_gone(s);
    }
    json!({"batches": list, "trash": strip_data(&trash_dir())})
}

/// 把清理记录落到条目上：0 还在，1 在废纸篓里（还占着空间），2 已经彻底删了。
/// 只认这次扫描开始之后挪走的；更早的那些，扫描结果里本来就没有了。
/// 返回每个节点的子树里有多少字节已经不在原处，画面积图时要减掉。
pub fn mark_gone(items: &mut [Item], t: &Tree, batches: &[Batch], demo: bool) -> Vec<u64> {
    let m = &t.meta;
    let scan_start = m.scanned_at - (m.duration_ms / 1000) as i64 - 2;
    let mut state: HashMap<&str, u8> = HashMap::new();
    for b in batches {
        if b.demo != demo || b.created_at < scan_start {
            continue;
        }
        for e in &b.entries {
            let st = match e.status.as_str() {
                ST_TRASHED => 1,
                ST_PURGED | ST_EMPTIED => 2,
                _ => continue,
            };
            // 原位置又有东西了（应用重建了缓存之类）：那是新的，照常显示
            if !demo && std::fs::symlink_metadata(&e.original).is_ok() {
                continue;
            }
            state.insert(e.original.as_str(), st);
        }
    }
    let mut under_gone = vec![0u64; t.nodes.len()];
    for it in items.iter_mut() {
        it.gone = if it.rest { 0 } else { state.get(it.real.as_str()).copied().unwrap_or(0) };
        if it.gone > 0 {
            under_gone[it.node as usize] += t.nodes[it.node as usize].alloc;
        }
    }
    for i in (1..t.nodes.len()).rev() {
        let p = t.nodes[i].parent;
        if p != u32::MAX && under_gone[i] > 0 {
            under_gone[p as usize] += under_gone[i];
        }
    }
    under_gone
}

// ---------------- 命令行 ----------------

fn status_name(st: &str) -> &'static str {
    match st {
        ST_TRASHED => tr!("在废纸篓里", "in the Trash"),
        ST_RESTORED => tr!("已放回", "put back"),
        ST_PURGED => tr!("已彻底删除", "deleted for good"),
        ST_EMPTIED => tr!("已不在废纸篓里", "no longer in the Trash"),
        _ => tr!("没挪成", "not moved"),
    }
}

/// diskwise history：列出清理记录
pub fn cli_history(data_dir: &str) {
    let bs = load_all(data_dir);
    if bs.is_empty() {
        println!("{}", tr!("还没有清理记录。", "No cleanups yet."));
        return;
    }
    for b in bs.iter().rev() {
        let book: u64 = b.entries.iter().map(|e| e.size).sum();
        println!(
            "{}  {}",
            b.id,
            trf!("移走 {} 条，账面 {}，预计腾出 {}", "{} moved, listed {}, predicted to free {}", b.entries.len(), util::human(book), util::human(b.predicted(|_| true)))
        );
        if b.purged_at > 0 {
            println!(
                "    {}",
                trf!("彻底删除的部分：预计腾出 {}，实测腾出 {}", "Deleted for good: predicted {}, measured {}", util::human(b.expected), util::human(b.freed.max(0) as u64))
            );
        }
        for e in &b.entries {
            println!("    [{}] {}  {}", status_name(&e.status), util::human(e.size), e.display);
        }
    }
    println!();
    println!("{}", tr!("放回一批：diskwise undo <编号>（或 diskwise undo last 放回最近一批还在废纸篓里的）", "Put a batch back: diskwise undo <id> (or diskwise undo last for the most recent batch still in the Trash)"));
}

/// diskwise undo <编号|last>：把一批还在废纸篓里的东西放回原处。成功返回 true。
pub fn cli_undo(data_dir: &str, which: &str) -> bool {
    let mut bs = load_all(data_dir);
    let pending = |b: &Batch| b.entries.iter().any(|e| e.status == ST_TRASHED);
    let found = if which == "last" { bs.iter_mut().rev().find(|b| pending(b)) } else { bs.iter_mut().find(|b| b.id == which) };
    let Some(b) = found else {
        println!("{}", tr!("没有找到要放回的那一批。用 diskwise history 看编号。", "No such batch to put back. Run diskwise history to see the ids."));
        return false;
    };
    let (mut ok, mut bad) = (0, 0);
    for en in b.entries.iter_mut() {
        if en.status != ST_TRASHED {
            continue;
        }
        match restore_one(en) {
            Ok(()) => {
                ok += 1;
                println!("  {}  {}{}", tr!("已放回", "put back"), en.display, if en.note.is_empty() { String::new() } else { format!("  ({})", en.note) });
            }
            Err(reason) => {
                bad += 1;
                en.note = reason.clone();
                println!("  {}  {}  ({})", tr!("没放回", "NOT put back"), en.display, reason);
            }
        }
    }
    if let Err(e) = save(data_dir, b) {
        eprintln!("{}", trf!("撤销清单没写成：{}", "Could not write the undo journal: {}", e));
    }
    println!("{}", trf!("批次 {}：放回 {} 条，{} 条没放回。", "Batch {}: {} put back, {} not.", b.id, ok, bad));
    bad == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// 每个测试一个临时目录，用完删掉
    struct Tmp(PathBuf);
    impl Tmp {
        fn new(tag: &str) -> Tmp {
            let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
            let d = std::env::temp_dir().join(format!("diskwise-unit-{}-{}-{}", tag, std::process::id(), t));
            std::fs::create_dir_all(&d).unwrap();
            Tmp(d.canonicalize().unwrap())
        }
        fn path(&self, rel: &str) -> String {
            self.0.join(rel).to_string_lossy().into_owned()
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn entry(original: &str, trash: &str) -> Entry {
        let md = std::fs::symlink_metadata(trash).unwrap();
        Entry { original: original.into(), display: original.into(), trash: trash.into(), is_dir: md.is_dir(), ino: md.ino(), dev: md.dev(), status: ST_TRASHED.into(), ..Default::default() }
    }

    #[test]
    fn alt_name_keeps_the_extension() {
        assert_eq!(alt_name("installer.dmg", 2, "", false), "installer 2.dmg");
        assert_eq!(alt_name("archive.tar.gz", 3, "", false), "archive.tar 3.gz");
        assert_eq!(alt_name("node_modules", 2, "", true), "node_modules 2");
        // 目录名里的点不是扩展名；以点开头的文件整个名字都是主干
        assert_eq!(alt_name("App.photoslibrary", 2, "", true), "App.photoslibrary 2");
        assert_eq!(alt_name(".zshrc", 2, "", false), ".zshrc 2");
        assert_eq!(alt_name("a.dmg", 1, " (restored)", false), "a (restored) 1.dmg");
    }

    #[test]
    fn overlaps_is_true_in_both_directions() {
        assert!(overlaps("/Users/alex/.ssh", "/Users/alex/.ssh/id_ed25519"));
        assert!(overlaps("/Users/alex/.ssh/id_ed25519", "/Users/alex/.ssh"));
        assert!(!overlaps("/Users/alex/.ssh2", "/Users/alex/.ssh"));
    }

    #[test]
    fn strip_data_removes_only_the_data_volume_prefix() {
        assert_eq!(strip_data("/System/Volumes/Data/Users/alex"), "/Users/alex");
        assert_eq!(strip_data("/Users/alex"), "/Users/alex");
        assert_eq!(strip_data("/System/Volumes/Database"), "/System/Volumes/Database");
    }

    #[test]
    fn predicted_adds_shared_blocks_only_when_all_partners_are_picked() {
        let e = |free: u64, status: &str| Entry { free, status: status.into(), ..Default::default() };
        let b = Batch { entries: vec![e(10, ST_TRASHED), e(0, ST_TRASHED), e(5, ST_RESTORED)], ties: vec![(vec![0, 1], 100), (vec![1, 2], 40)], ..Default::default() };
        assert_eq!(b.predicted(|_| true), 10 + 0 + 5 + 100 + 40);
        // 第三条放回去了：它和第二条共用的 40 腾不出来
        assert_eq!(b.predicted(|e| e.status == ST_TRASHED), 10 + 100);
        assert_eq!(b.predicted(|e| e.free == 10), 10);
    }

    #[test]
    fn journal_survives_a_write_and_read() {
        let t = Tmp::new("journal");
        let mut b = Batch { id: "20260101-120000".into(), created_at: 1_767_268_800, expected: 7, freed: -3, snapshots: 2, purged_at: 9, ..Default::default() };
        b.entries.push(Entry { original: "/a/b".into(), display: "/a/b".into(), trash: "/t/b".into(), is_dir: true, size: 5, free: 4, files: 3, ino: 2, dev: 1, bucket: 0, cat: "缓存".into(), what: "w".into(), status: ST_TRASHED.into(), note: "n".into() });
        b.ties.push((vec![0], 11));
        b.skipped.push(Skip { display: "/x".into(), size: 1, reason: "r".into() });
        save(&t.path(""), &b).unwrap();
        let back = load_all(&t.path(""));
        assert_eq!(back.len(), 1);
        assert_eq!(back[0].to_json(), b.to_json());
    }

    #[test]
    fn rename_never_overwrites() {
        let t = Tmp::new("rename");
        std::fs::write(t.path("a"), b"new").unwrap();
        std::fs::write(t.path("b"), b"old").unwrap();
        assert_eq!(rename_excl(&t.path("a"), &t.path("b")), Err(libc::EEXIST));
        assert_eq!(std::fs::read(t.path("b")).unwrap(), b"old");
        assert_eq!(rename_excl(&t.path("a"), &t.path("c")), Ok(()));
        assert_eq!(std::fs::read(t.path("c")).unwrap(), b"new");
    }

    #[test]
    fn restore_puts_the_same_file_back() {
        let t = Tmp::new("restore");
        std::fs::create_dir_all(t.path("trash")).unwrap();
        std::fs::write(t.path("trash/f.bin"), b"data").unwrap();
        // 原来所在的目录已经不在了，放回时要重新建出来
        let mut en = entry(&t.path("home/Downloads/f.bin"), &t.path("trash/f.bin"));
        assert_eq!(restore_one(&mut en), Ok(()));
        assert_eq!(en.status, ST_RESTORED);
        assert_eq!(std::fs::read(t.path("home/Downloads/f.bin")).unwrap(), b"data");
        assert!(std::fs::symlink_metadata(t.path("trash/f.bin")).is_err());
    }

    #[test]
    fn restore_goes_next_to_a_newer_item_of_the_same_name() {
        let t = Tmp::new("restore-taken");
        std::fs::create_dir_all(t.path("trash")).unwrap();
        std::fs::create_dir_all(t.path("home")).unwrap();
        std::fs::write(t.path("trash/f.bin"), b"old").unwrap();
        std::fs::write(t.path("home/f.bin"), b"new").unwrap();
        let mut en = entry(&t.path("home/f.bin"), &t.path("trash/f.bin"));
        assert_eq!(restore_one(&mut en), Ok(()));
        // 新的那个原样留着，放回来的在旁边
        assert_eq!(std::fs::read(t.path("home/f.bin")).unwrap(), b"new");
        assert_eq!(std::fs::read(t.path("home/f (restored) 1.bin")).unwrap(), b"old");
        assert!(!en.note.is_empty());
    }

    #[test]
    fn restore_refuses_a_different_item_with_the_same_name() {
        let t = Tmp::new("restore-other");
        std::fs::create_dir_all(t.path("trash")).unwrap();
        std::fs::write(t.path("trash/f.bin"), b"mine").unwrap();
        let mut en = entry(&t.path("home/f.bin"), &t.path("trash/f.bin"));
        // 废纸篓里那个被换成了别的同名文件
        std::fs::remove_file(t.path("trash/f.bin")).unwrap();
        std::fs::write(t.path("trash/keep-me"), b"x").unwrap();
        std::fs::write(t.path("trash/f.bin"), b"someone else's").unwrap();
        en.ino = std::fs::symlink_metadata(t.path("trash/keep-me")).unwrap().ino();
        assert!(restore_one(&mut en).is_err());
        assert_eq!(en.status, ST_EMPTIED);
        assert_eq!(std::fs::read(t.path("trash/f.bin")).unwrap(), b"someone else's");
        assert!(std::fs::symlink_metadata(t.path("home/f.bin")).is_err());
    }

    #[test]
    fn purge_deletes_only_what_diskwise_moved_into_the_trash() {
        let t = Tmp::new("purge");
        let trash = t.path("trash");
        std::fs::create_dir_all(t.path("trash/cache/deep")).unwrap();
        std::fs::write(t.path("trash/cache/deep/blob"), b"x").unwrap();
        std::fs::write(t.path("trash/users-own.txt"), b"not ours").unwrap();
        std::fs::create_dir_all(t.path("elsewhere")).unwrap();
        std::fs::write(t.path("elsewhere/precious"), b"keep").unwrap();

        // 正常情况：整个目录删掉
        let mut ok = entry("/orig/cache", &t.path("trash/cache"));
        assert_eq!(purge_one(&mut ok, &trash), Ok(()));
        assert_eq!(ok.status, ST_PURGED);
        assert!(std::fs::symlink_metadata(t.path("trash/cache")).is_err());

        // 清单里的位置不在废纸篓里：不动
        let mut outside = entry("/orig/precious", &t.path("elsewhere/precious"));
        assert!(purge_one(&mut outside, &trash).is_err());
        assert_eq!(outside.status, ST_TRASHED);
        assert_eq!(std::fs::read(t.path("elsewhere/precious")).unwrap(), b"keep");

        // 想用 .. 绕出去：不动
        let mut dotdot = entry("/orig/precious", &t.path("elsewhere/precious"));
        dotdot.trash = format!("{}/../elsewhere/precious", trash);
        assert!(purge_one(&mut dotdot, &trash).is_err());
        assert_eq!(std::fs::read(t.path("elsewhere/precious")).unwrap(), b"keep");

        // 同名但不是当初移进去的那个：不动
        let mut other = entry("/orig/users-own.txt", &t.path("trash/users-own.txt"));
        other.ino += 1;
        assert!(purge_one(&mut other, &trash).is_err());
        assert_eq!(other.status, ST_EMPTIED);
        assert_eq!(std::fs::read(t.path("trash/users-own.txt")).unwrap(), b"not ours");

        // 已经不在了：只改状态
        let mut gone = entry("/orig/users-own.txt", &t.path("trash/users-own.txt"));
        gone.trash = t.path("trash/never-existed");
        assert!(purge_one(&mut gone, &trash).is_err());
        assert_eq!(gone.status, ST_EMPTIED);
    }

    #[test]
    fn purge_can_delete_a_read_only_folder() {
        let t = Tmp::new("purge-ro");
        let trash = t.path("trash");
        std::fs::create_dir_all(t.path("trash/mod/pkg")).unwrap();
        std::fs::write(t.path("trash/mod/pkg/file.go"), b"x").unwrap();
        // 像 Go 的模块缓存那样：目录只读
        for d in ["trash/mod/pkg", "trash/mod"] {
            let mut p = std::fs::metadata(t.path(d)).unwrap().permissions();
            std::os::unix::fs::PermissionsExt::set_mode(&mut p, 0o555);
            std::fs::set_permissions(t.path(d), p).unwrap();
        }
        let mut en = entry("/orig/mod", &t.path("trash/mod"));
        assert_eq!(purge_one(&mut en, &trash), Ok(()));
        assert!(std::fs::symlink_metadata(t.path("trash/mod")).is_err());
    }
}
