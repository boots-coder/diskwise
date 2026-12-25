//! 本地网页服务：只监听 127.0.0.1，页面和接口都从这里出。

use crate::classify::{self, Classifier, Config, Item};
use crate::scan::{self, F_DATALESS, F_ERR, F_MOUNT, F_SLOWZONE, F_STUCK};
use crate::signals::{self, DupGroup, DupProgress, GitInfo};
use crate::tree::Tree;
use crate::{ai, clean, reclaim, util};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::*};
use std::sync::{Arc, Mutex, RwLock};

#[derive(Clone)]
pub struct App {
    pub tree: Arc<Tree>,
    pub items: Arc<Vec<Item>>,
    pub dups: Arc<Vec<DupGroup>>,
    /// 每个节点的结论分组：0..6 见 classify；-1 里面有多条不同结论；-2 没有结论
    pub node_bucket: Arc<Vec<i8>>,
    pub node_item: Arc<HashMap<u32, usize>>,
    /// 每个节点里面三类候选各有多少字节（可放心删、大概率没用、需要你看）
    pub node_mix: Arc<Vec<[u64; 3]>>,
    /// 分在几条里的共用磁盘块：这几条一起删才腾得出
    pub cross: Arc<Vec<reclaim::Cross>>,
    /// 每个节点的子树里有多少字节已经被清理走了（面积图要减掉）
    pub gone_under: Arc<Vec<u64>>,
}

pub struct Server {
    pub app: RwLock<Option<App>>,
    pub version: AtomicU64,
    pub stage: Mutex<String>,
    pub scan_prog: Mutex<Option<Arc<scan::Progress>>>,
    pub scanning: AtomicBool,
    pub dup_prog: Arc<DupProgress>,
    pub git: Mutex<HashMap<String, Option<GitInfo>>>,
    pub root: String,
    pub threads: usize,
    pub data_dir: String,
    pub config_dir: String,
    pub web_dir: Option<String>,
    pub ai_run: Mutex<ai::RunState>,
    /// 条目编号换了一批就加一：页面拿旧编号来清理时能认出来
    pub gen: AtomicU64,
    /// 正在挪东西（一次只做一批）
    pub cleaning: AtomicBool,
    /// 清理记录（撤销清单），旧的在前
    pub batches: Mutex<Vec<clean::Batch>>,
    /// 演示模式：数据是编的，不碰磁盘
    pub demo: Option<DemoVol>,
}

/// 演示模式里那块假想的盘
pub struct DemoVol {
    pub total: u64,
    pub free: AtomicU64,
    pub used: AtomicU64,
}

impl DemoVol {
    /// “彻底删除”之后可用空间怎么变：比预计的少一点点，和真机上常见的情况一样
    pub fn purge(&self, expected: u64) -> i64 {
        let freed = expected - expected / 140;
        self.free.fetch_add(freed, SeqCst);
        self.used.fetch_sub(freed.min(self.used.load(SeqCst)), SeqCst);
        freed as i64
    }
}

/// 卷的总大小、可用、已用
pub fn vol_stats(s: &Server, root: &str) -> (u64, u64, u64) {
    match &s.demo {
        Some(d) => (d.total, d.free.load(SeqCst), d.used.load(SeqCst)),
        None => util::volume_stats(root),
    }
}

const INDEX_HTML: &str = include_str!("../web/index.html");

fn set_stage(s: &Server, text: &str) {
    *s.stage.lock().unwrap() = text.to_string();
    s.version.fetch_add(1, SeqCst);
}

/// 把重复文件的结果贴到条目上：每组留一份，其余标成“和某某内容相同”。
/// 留哪一份很要紧：留下的那份自己不能是建议删的，不然两份都会被建议删掉。
fn apply_dups(items: &mut [Item], dups: &[DupGroup], cfg: &Config, t: &Tree) {
    let unit_of: HashMap<u32, usize> = items.iter().filter(|i| !i.rest).map(|i| (i.node, i.id)).collect();
    let rest_of: HashMap<u32, usize> = items.iter().filter(|i| i.rest).map(|i| (i.node, i.id)).collect();
    // 一个文件归哪一条管：往上找到的第一个条目
    let cover = |node: u32| -> Option<usize> {
        let mut p = node;
        while p != u32::MAX {
            if let Some(&i) = unit_of.get(&p) {
                return Some(i);
            }
            if let Some(&i) = rest_of.get(&p) {
                return Some(i);
            }
            p = t.nodes[p as usize].parent;
        }
        None
    };
    for g in dups {
        let disp: Vec<String> = g.paths.iter().map(|p| Classifier::disp(p)).collect();
        // 每一份的情况：在不在保护名单、是不是应用自己管的数据、所在条目本来有几成把握能删
        let info: Vec<(bool, bool, i64)> = (0..disp.len())
            .map(|k| {
                let prot = cfg.protect.iter().any(|p| disp[k] == *p || disp[k].starts_with(&format!("{}/", p)));
                match g.nodes.get(k).and_then(|&n| cover(n)) {
                    Some(i) => (prot || items[i].protected, items[i].local || items[i].v.sys(), (items[i].conf * 100.0) as i64),
                    None => (prot, false, 0),
                }
            })
            .collect();
        // 你自己目录里的那些份（不在保护名单、也不在应用自己管的数据里）
        let user: Vec<usize> = (0..disp.len()).filter(|&k| !info[k].0 && !info[k].1).collect();
        let rank = |k: usize| (info[k].2, disp[k].matches('/').count(), disp[k].len());
        if user.len() >= 2 {
            // 自己目录里就有两份以上：留本来最不该删的那份，其余的才算多余
            let keep = *user.iter().min_by_key(|&&k| rank(k)).unwrap();
            if info[keep].2 >= 60 {
                // 连最该留的那份都在缓存、临时目录这类地方：各自按规则判断就行，不再互相指认
                continue;
            }
            for &k in &user {
                if k == keep {
                    continue;
                }
                if let Some(&id) = g.nodes.get(k).and_then(|n| unit_of.get(n)) {
                    items[id].dup = Some(format!("{}{}", disp[keep], if g.verified { "" } else { crate::tr!("（只比了大小和头中尾三段）", " (compared by size and three samples only)") }));
                    items[id].dup_weak = false;
                }
            }
        } else if user.len() == 1 {
            // 自己目录里只有这一份，另外的在保护名单或应用数据里：只记一笔，不据此建议删
            let k = user[0];
            let other = (0..disp.len()).filter(|&o| o != k).min_by_key(|&o| (!info[o].0, disp[o].len()));
            if let (Some(o), Some(&id)) = (other, g.nodes.get(k).and_then(|n| unit_of.get(n))) {
                items[id].dup = Some(disp[o].clone());
                items[id].dup_weak = true;
            }
        }
    }
}

/// 一组重复文件里，只留一份能省多少。带“可能共用磁盘块”标记的那些多半是 APFS 克隆，
/// 它们加在一起只算一份实际占用。返回（能省的字节数，可能是克隆的份数）。
fn dup_saving(g: &DupGroup, t: &Tree) -> (u64, usize) {
    let clones = g.nodes.iter().filter(|&&n| t.nodes[n as usize].shared > 0).count();
    let distinct = (g.nodes.len() - clones) + if clones > 0 { 1 } else { 0 };
    (g.size * (distinct.max(1) as u64 - 1), clones)
}

/// 目录级的“疑似重复”：名字、文件数、总字节数都一样的两个目录，多半是同一份东西拷了两处。
/// 没逐个比内容，所以只当线索，写进依据里。
fn apply_dir_twins(items: &mut [Item], t: &Tree) {
    let mut groups: HashMap<(String, u64, u64), Vec<usize>> = HashMap::new();
    for it in items.iter() {
        if !it.is_dir || it.rest || it.protected || it.v.sys() {
            continue;
        }
        let n = &t.nodes[it.node as usize];
        if n.files < 3 || n.logical < (50 << 20) {
            continue;
        }
        groups.entry((it.name.clone(), n.files, n.logical)).or_default().push(it.id);
    }
    for (_, ids) in groups {
        if ids.len() < 2 {
            continue;
        }
        let keep = *ids
            .iter()
            .min_by_key(|&&i| ((items[i].conf * 100.0) as i64, items[i].path.matches('/').count(), items[i].path.len()))
            .unwrap();
        if items[keep].conf >= 0.6 {
            continue;
        }
        let keep_path = items[keep].path.clone();
        for i in ids {
            if i != keep && items[i].dup.is_none() {
                items[i].dup = Some(crate::trf!("{}（文件数和总大小完全一致，没逐个比内容）", "{} (same file count and total size; contents not compared one by one)", keep_path));
            }
        }
    }
}

fn node_buckets(t: &Tree, items: &[Item]) -> (Vec<i8>, HashMap<u32, usize>) {
    let n = t.nodes.len();
    let mut unit: Vec<i8> = vec![-2; n]; // 这个节点整体是一条
    let mut rest: Vec<i8> = vec![-2; n]; // 这个节点有“其余内容”这一条
    let mut inside = vec![false; n]; // 子树里（不含自己）有条目
    let mut node_item = HashMap::new();
    for it in items {
        let i = it.node as usize;
        if it.rest {
            rest[i] = it.bucket as i8;
        } else {
            unit[i] = it.bucket as i8;
            node_item.insert(it.node, it.id);
        }
        let mut p = t.nodes[i].parent;
        while p != u32::MAX && !inside[p as usize] {
            inside[p as usize] = true;
            p = t.nodes[p as usize].parent;
        }
        if it.rest {
            node_item.entry(it.node).or_insert(it.id);
        }
    }
    let mut out = vec![-2i8; n];
    // 父节点编号一定比子节点小，顺着走一遍就能把结论往下传
    let mut inherit = vec![-2i8; n];
    for i in 0..n {
        let p = t.nodes[i].parent;
        let from_parent = if p == u32::MAX { -2 } else { inherit[p as usize] };
        if unit[i] != -2 {
            out[i] = unit[i];
            inherit[i] = unit[i];
        } else if p != u32::MAX && unit_covered(&unit, t, p) {
            out[i] = from_parent;
            inherit[i] = from_parent;
        } else if inside[i] {
            out[i] = -1;
            inherit[i] = if rest[i] != -2 { rest[i] } else { from_parent };
        } else if rest[i] != -2 {
            out[i] = rest[i];
            inherit[i] = rest[i];
        } else {
            out[i] = from_parent;
            inherit[i] = from_parent;
        }
    }
    (out, node_item)
}

/// 每个目录里面，三类候选各占多少：条目的大小记在自己的节点上，再一路加到祖先
fn node_mix(t: &Tree, items: &[Item]) -> Vec<[u64; 3]> {
    let mut m = vec![[0u64; 3]; t.nodes.len()];
    for it in items {
        let b = it.bucket as usize;
        if b < 3 && it.gone == 0 {
            m[it.node as usize][b] += it.size;
        }
    }
    for i in (1..t.nodes.len()).rev() {
        let p = t.nodes[i].parent;
        if p != u32::MAX {
            let v = m[i];
            for k in 0..3 {
                m[p as usize][k] += v[k];
            }
        }
    }
    m
}

/// 祖先里有没有整体成条的节点（有的话，下面所有节点都沿用它的结论）
fn unit_covered(unit: &[i8], t: &Tree, mut p: u32) -> bool {
    let mut hops = 0;
    while p != u32::MAX && hops < 4096 {
        if unit[p as usize] != -2 {
            return true;
        }
        p = t.nodes[p as usize].parent;
        hops += 1;
    }
    false
}

/// 用一棵新树重新出结论
pub fn rebuild(s: &Server, tree: Arc<Tree>, dups: Arc<Vec<DupGroup>>) {
    let cfg = Config::load(&s.config_dir, &util::home());
    let mut items = Classifier::new(&tree, &cfg).run();
    let cross = reclaim::apply(&mut items, &tree);
    let now = util::now();
    classify::finalize(&mut items, now);
    ai::apply_saved(&s.data_dir, &mut items);
    apply_dups(&mut items, &dups, &cfg, &tree);
    apply_dir_twins(&mut items, &tree);
    {
        let git = s.git.lock().unwrap();
        apply_git(&mut items, &git);
    }
    if s.demo.is_some() {
        crate::demo::decorate(&mut items, now);
    }
    for it in items.iter_mut() {
        classify::score(it, now);
    }
    // 哪些不能清理、哪些已经清理走了
    let ctx = clean::Ctx::new(&cfg, &s.data_dir, &s.config_dir);
    for it in items.iter_mut() {
        it.lock = clean::lock_reason(it, tree.nodes[it.node as usize].flags, &ctx);
        // 反正不能在这里清理的，不用再让模型猜用途
        if it.lock.is_some() {
            it.ai_wanted = false;
        }
    }
    let gone_under = clean::mark_gone(&mut items, &tree, &s.batches.lock().unwrap(), s.demo.is_some());
    let (nb, ni) = node_buckets(&tree, &items);
    let mix = node_mix(&tree, &items);
    let mut app = s.app.write().unwrap();
    *app = Some(App {
        tree,
        items: Arc::new(items),
        dups,
        node_bucket: Arc::new(nb),
        node_item: Arc::new(ni),
        node_mix: Arc::new(mix),
        cross: Arc::new(cross),
        gone_under: Arc::new(gone_under),
    });
    // 编号和内容一起换，中间不留空当
    s.gen.fetch_add(1, SeqCst);
    drop(app);
    s.version.fetch_add(1, SeqCst);
}

/// 清理、放回、彻底删除之后：条目编号不变，只重新标一遍哪些已经不在原处
pub fn refresh_gone(s: &Server) {
    let Some(mut a) = s.app.read().unwrap().clone() else { return };
    let mut items = (*a.items).clone();
    let gone_under = clean::mark_gone(&mut items, &a.tree, &s.batches.lock().unwrap(), s.demo.is_some());
    a.node_mix = Arc::new(node_mix(&a.tree, &items));
    a.items = Arc::new(items);
    a.gone_under = Arc::new(gone_under);
    let gen = s.gen.load(SeqCst);
    let mut app = s.app.write().unwrap();
    // 期间如果整个结果换过了，这份就作废（新结果建的时候已经标过了）
    if s.gen.load(SeqCst) == gen {
        *app = Some(a);
    }
    drop(app);
    s.version.fetch_add(1, SeqCst);
}

fn apply_git(items: &mut [Item], git: &HashMap<String, Option<GitInfo>>) {
    for it in items.iter_mut() {
        let Some(proj) = &it.project else { continue };
        let Some(Some(g)) = git.get(proj) else { continue };
        let name = proj.rsplit('/').next().unwrap_or(proj);
        let mut s = crate::trf!("在 git 仓库 {} 里", "In git repo {}", name);
        if g.remote.is_empty() {
            s.push_str(crate::tr!("，这个仓库没有远端，只有本机这一份", "; the repo has no remote, so this machine holds the only copy"));
        } else if g.dirty || g.unpushed > 0 {
            s.push_str(&crate::trf!(
                "，远端 {}，但有{}没推上去",
                "; remote {}, but {} not pushed yet",
                signals::clean_remote(&g.remote),
                if g.dirty && g.unpushed > 0 {
                    crate::tr!("没提交的改动和没推送的提交", "uncommitted changes and unpushed commits").to_string()
                } else if g.dirty {
                    crate::tr!("没提交的改动", "uncommitted changes").to_string()
                } else {
                    crate::trf!(" {} 个提交", "{} commit(s)", g.unpushed)
                }
            ));
        } else {
            s.push_str(&crate::trf!("，代码已全部推到 {}", "; everything is pushed to {}", signals::clean_remote(&g.remote)));
        }
        it.git = Some(s);
    }
}

fn dups_path(s: &Server) -> String {
    format!("{}/dups.json", s.data_dir)
}

fn load_dups(s: &Server, scanned_at: i64) -> Option<Vec<DupGroup>> {
    let txt = std::fs::read_to_string(dups_path(s)).ok()?;
    let v: Value = serde_json::from_str(&txt).ok()?;
    if v["scanned_at"].as_i64()? != scanned_at {
        return None;
    }
    let app = s.app.read().unwrap();
    let tree = &app.as_ref()?.tree;
    let mut out = Vec::new();
    for g in v["groups"].as_array()? {
        let paths: Vec<String> = g["paths"].as_array()?.iter().filter_map(|p| p.as_str().map(String::from)).collect();
        let nodes: Vec<u32> = paths.iter().filter_map(|p| tree.find(p)).collect();
        if nodes.len() != paths.len() {
            continue;
        }
        out.push(DupGroup { size: g["size"].as_u64()?, nodes, paths, verified: g["verified"].as_bool()? });
    }
    Some(out)
}

/// 后台慢慢补：重复文件、git 状态。补完一项就刷新一次结论。
pub fn enrich(s: Arc<Server>) {
    std::thread::spawn(move || {
        let Some(tree) = s.app.read().unwrap().as_ref().map(|a| a.tree.clone()) else { return };
        let scanned_at = tree.meta.scanned_at;
        // 1. 重复文件
        let dups = match load_dups(&s, scanned_at) {
            Some(d) => d,
            None => {
                set_stage(&s, crate::tr!("正在找内容相同的大文件…", "Looking for large files with identical content…"));
                let d = signals::find_dups(&tree, 50 << 20, 40 << 30, &s.dup_prog);
                let v = json!({
                    "scanned_at": scanned_at,
                    "groups": d.iter().map(|g| json!({"size": g.size, "paths": g.paths, "verified": g.verified})).collect::<Vec<_>>()
                });
                let _ = std::fs::write(dups_path(&s), serde_json::to_string(&v).unwrap_or_default());
                d
            }
        };
        if s.app.read().unwrap().as_ref().map(|a| a.tree.meta.scanned_at) != Some(scanned_at) {
            return; // 期间又扫了一遍，这份结果作废
        }
        rebuild(&s, tree.clone(), Arc::new(dups));
        // 2. git：只看说不准的条目所在的仓库，最大的前 150 个
        set_stage(&s, crate::tr!("正在看各个 git 仓库推没推上去…", "Checking which git repos are pushed…"));
        let mut projs: Vec<(String, String, u64)> = Vec::new();
        {
            let app = s.app.read().unwrap();
            if let Some(a) = app.as_ref() {
                let mut seen: HashMap<String, u64> = HashMap::new();
                for it in a.items.iter() {
                    if let Some(p) = &it.project {
                        *seen.entry(p.clone()).or_default() += it.size;
                    }
                }
                let known = s.git.lock().unwrap();
                for (p, sz) in seen {
                    if !known.contains_key(&p) {
                        let real = if a.tree.meta.root == crate::DATA_ROOT { format!("{}{}", crate::DATA_ROOT, p) } else { p.clone() };
                        projs.push((p, real, sz));
                    }
                }
            }
        }
        projs.sort_by_key(|p| std::cmp::Reverse(p.2));
        projs.truncate(150);
        let results: Mutex<Vec<(String, Option<GitInfo>)>> = Mutex::new(Vec::new());
        let next = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|sc| {
            for _ in 0..6 {
                sc.spawn(|| loop {
                    let i = next.fetch_add(1, Relaxed);
                    if i >= projs.len() {
                        break;
                    }
                    let info = if std::path::Path::new(&format!("{}/.git", projs[i].1)).exists() {
                        signals::git_info(&projs[i].1)
                    } else {
                        None
                    };
                    results.lock().unwrap().push((projs[i].0.clone(), info));
                });
            }
        });
        {
            let mut g = s.git.lock().unwrap();
            for (p, info) in results.into_inner().unwrap() {
                g.insert(p, info);
            }
        }
        if s.app.read().unwrap().as_ref().map(|a| a.tree.meta.scanned_at) != Some(scanned_at) {
            return;
        }
        let dups = s.app.read().unwrap().as_ref().map(|a| a.dups.clone()).unwrap_or_default();
        rebuild(&s, tree, dups);
        set_stage(&s, "");
    });
}

pub fn start_scan(s: Arc<Server>) {
    if s.scanning.swap(true, SeqCst) {
        return;
    }
    std::thread::spawn(move || {
        let prog = Arc::new(scan::Progress::default());
        *s.scan_prog.lock().unwrap() = Some(prog.clone());
        signals::clear_spotlight_cache();
        set_stage(&s, crate::tr!("正在扫描…", "Scanning…"));
        let s2 = s.clone();
        let res = crate::run_scan(&s.root, s.threads, prog.clone(), &mut |partial| {
            // 快的部分读完了，先出一版结果，慢区读完再换
            rebuild(&s2, Arc::new(partial), Arc::new(Vec::new()));
            set_stage(&s2, crate::tr!("大部分已读完；受系统保护的应用数据还在读（第一次比较慢，以后会快）", "Most is read; protected app data is still being read (slow the first time, faster later)"));
        });
        match res {
            Ok(tree) => {
                if let Err(e) = tree.save(&format!("{}/scan.bin", s.data_dir)) {
                    eprintln!("{}", crate::trf!("写缓存失败：{}", "Could not write the cache: {}", e));
                }
                rebuild(&s, Arc::new(tree), Arc::new(Vec::new()));
                set_stage(&s, "");
                s.scanning.store(false, SeqCst);
                enrich(s.clone());
            }
            Err(e) => {
                set_stage(&s, &crate::trf!("扫描失败：{}", "Scan failed: {}", e));
                s.scanning.store(false, SeqCst);
            }
        }
    });
}

// ---------------- 接口 ----------------

fn item_json(it: &Item) -> Value {
    json!({
        "id": it.id, "node": it.node, "path": it.path, "name": it.name, "dir": it.is_dir, "rest": it.rest,
        "size": it.size, "free": it.free, "tied": it.tied, "files": it.files, "mtime": it.mtime, "added": it.added,
        "used": it.last_used, "cat": it.v.cat, "rule": it.v.rule, "what": it.v.what, "how": it.v.how,
        "conf": ((it.conf as f64) * 100.0).round() / 100.0, "bucket": it.bucket, "why": it.reasons,
        "protected": it.protected, "local": it.local, "project": it.project,
        "from": it.from.iter().map(|u| signals::host_of(u)).collect::<Vec<_>>(), "agent": it.agent,
        "dup": it.dup, "ai_wanted": it.ai_wanted, "ai_used": it.ai_used, "pend": it.pend, "sys": it.v.sys(),
        "cat_name": crate::rules::cat_name(it.v.cat),
        "gone": it.gone, "lock": it.lock,
        "ai": it.ai.as_ref().map(|a| json!({"what": a.what, "regen": a.regen, "risk": a.risk, "conf": a.conf, "reason": a.reason, "model": a.model})),
    })
}

fn summary(s: &Server, a: &App) -> Value {
    let m = &a.tree.meta;
    let mut b_size = [0u64; 7];
    let mut b_count = [0u64; 7];
    // 已经清理走的不再算进各组：[在废纸篓里, 已彻底删除] 的条数和账面
    let mut gone_n = [0u64; 2];
    let mut gone_book = [0u64; 2];
    // 每组整组删掉能腾出多少（组内条目之间互相共用的部分也算上）
    let b_free: Vec<u64> = (0..7).map(|b| reclaim::together(&a.items, &a.cross, |i| i.gone == 0 && i.bucket as usize == b)).collect();
    let free01 = reclaim::together(&a.items, &a.cross, |i| i.gone == 0 && i.bucket <= classify::B_LIKELY);
    let free012 = reclaim::together(&a.items, &a.cross, |i| i.gone == 0 && i.bucket <= classify::B_REVIEW);
    let trash_free = reclaim::together(&a.items, &a.cross, |i| i.gone == 1);
    let del_free = reclaim::together(&a.items, &a.cross, |i| i.gone == 2);
    let mut cats: HashMap<&str, [u64; 7]> = HashMap::new();
    let mut ai_n = 0u64;
    let mut ai_sz = 0u64;
    for it in a.items.iter() {
        if it.gone > 0 {
            gone_n[it.gone as usize - 1] += 1;
            gone_book[it.gone as usize - 1] += it.size;
            continue;
        }
        let b = it.bucket as usize;
        b_size[b] += it.size;
        b_count[b] += 1;
        cats.entry(it.v.cat).or_default()[b] += it.size;
        if it.ai_wanted {
            ai_n += 1;
            ai_sz += it.size;
        }
    }
    let mut cat_list: Vec<Value> = cats
        .iter()
        .map(|(k, v)| json!({"cat": k, "by_bucket": v, "total": v.iter().sum::<u64>()}))
        .collect();
    cat_list.sort_by_key(|c| std::cmp::Reverse(c["total"].as_u64().unwrap_or(0)));
    let dup_save: u64 = a.dups.iter().map(|g| dup_saving(g, &a.tree).0).sum();
    let (total, free, used) = vol_stats(s, &m.root);
    let covered: u64 = a.items.iter().filter(|i| i.gone < 2).map(|i| i.size).sum();
    let root = &a.tree.nodes[0];
    json!({
        "gen": s.gen.load(SeqCst), "demo": s.demo.is_some(), "lang": util::lang(),
        "config_dir": match s.config_dir.strip_prefix(&util::home()) {
            _ if s.demo.is_some() => "~/.diskwise/config".to_string(),
            Some(rest) if rest.starts_with('/') => format!("~{}", rest),
            _ => s.config_dir.clone(),
        },
        "in_trash": {"count": gone_n[0], "size": gone_book[0], "free": trash_free},
        "deleted": {"count": gone_n[1], "size": gone_book[1], "free": del_free},
        "root": m.root, "home": util::home(), "scanned_at": m.scanned_at, "duration_ms": m.duration_ms, "fast_ms": m.fast_ms,
        "files": m.files, "dirs": m.dirs, "errors": m.errors, "partial": m.partial,
        "slow_dirs": m.slow_dirs, "cache_hits": m.cache_hits,
        "vol": {"total": total, "free": free, "used": used},
        "scanned": root.alloc.saturating_sub(gone_book[1]), "shared": root.shared, "covered": covered,
        "real": root.free().saturating_sub(del_free), "lost": m.lost_shared,
        "buckets": (0..7).map(|i| json!({"id": i, "name": classify::bucket_name(i), "size": b_size[i], "free": b_free[i], "count": b_count[i]})).collect::<Vec<_>>(),
        "free01": free01, "free012": free012,
        "cats": cat_list,
        "ai": {"count": ai_n, "size": ai_sz},
        "dups": {"groups": a.dups.len(), "save": dup_save},
        "min_item": classify::ITEM_MIN,
    })
}

fn tree_json(a: &App, id: u32, depth: u32, min_abs: u64, top: bool) -> Value {
    let t = &a.tree;
    let n = &t.nodes[id as usize];
    // 已经清理走的部分不画，大小里也减掉
    let gone = a.gone_under[id as usize];
    let size = n.alloc.saturating_sub(gone);
    let mut kids: Vec<Value> = Vec::new();
    let mut shown = 0u64;
    // 往下展开的条件：是目录、里面有不同结论的东西、而且够大（太小的画出来也看不清）
    let mixed = n.is_dir && depth > 0 && a.node_bucket[id as usize] == -1 && size >= min_abs.saturating_mul(3);
    if mixed || (top && n.is_dir) {
        let floor = if top { min_abs / 4 } else { min_abs };
        for (k, &c) in n.children.iter().enumerate() {
            let cn = &t.nodes[c as usize];
            if cn.alloc < floor || k >= 120 {
                break;
            }
            let left = cn.alloc.saturating_sub(a.gone_under[c as usize]);
            if left < floor.max(1) {
                continue;
            }
            shown += left;
            kids.push(tree_json(a, c, depth.saturating_sub(1), min_abs, false));
        }
    }
    let mut flags: Vec<&str> = Vec::new();
    if n.flags & F_STUCK != 0 {
        flags.push("stuck");
    } else if n.flags & F_ERR != 0 {
        flags.push("err");
    }
    if n.flags & F_MOUNT != 0 {
        flags.push("mount");
    }
    if n.flags & F_DATALESS != 0 {
        flags.push("cloud");
    }
    if n.flags & F_SLOWZONE != 0 {
        flags.push("slow");
    }
    json!({
        "id": id, "n": if id == 0 { Classifier::disp(&n.name) } else { n.name.clone() },
        "s": size, "fr": n.free().saturating_sub(gone).min(size), "d": n.is_dir, "b": a.node_bucket[id as usize],
        "it": a.node_item.get(&id), "k": kids,
        "o": if kids_len_nonzero(shown) { size.saturating_sub(shown) } else { 0 },
        "mx": if a.node_bucket[id as usize] == -1 { Some(a.node_mix[id as usize]) } else { None },
        "nk": n.children.len(), "p": n.pend > 0, "e": n.errs, "f": flags, "m": n.mtime, "fc": n.files,
    })
}

fn kids_len_nonzero(shown: u64) -> bool {
    shown > 0
}

fn node_disp_path(t: &Tree, id: u32) -> String {
    Classifier::disp(&t.path(id))
}

fn detail(a: &App, id: usize) -> Value {
    let Some(it) = a.items.get(id) else { return json!({"error": crate::tr!("没有这一条", "No such item")}) };
    let t = &a.tree;
    let n = &t.nodes[it.node as usize];
    let kids: Vec<Value> = n
        .children
        .iter()
        .take(30)
        .map(|&c| {
            let cn = &t.nodes[c as usize];
            json!({"n": cn.name, "s": cn.alloc, "d": cn.is_dir, "m": cn.mtime, "b": a.node_bucket[c as usize]})
        })
        .collect();
    let listed: u64 = n.children.iter().map(|&c| t.nodes[c as usize].alloc).sum();
    let up = if n.is_dir || n.parent == u32::MAX { it.node } else { n.parent };
    // 和它共用磁盘块的别的条目：那些也删了，这部分才腾得出来
    let with: Vec<Value> = it
        .with
        .iter()
        .filter_map(|&(o, bytes)| a.items.get(o).map(|x| json!({"id": x.id, "path": x.path, "rest": x.rest, "bucket": x.bucket, "bytes": bytes})))
        .collect();
    json!({
        "item": item_json(it), "kids": kids, "small": n.alloc.saturating_sub(listed), "real": it.real, "up": up,
        "shared": it.shared, "regain": it.regain, "with": with,
    })
}

fn query(q: &str, key: &str) -> Option<String> {
    for kv in q.split('&') {
        let mut p = kv.splitn(2, '=');
        if p.next() == Some(key) {
            return Some(pct_decode(p.next().unwrap_or("")));
        }
    }
    None
}

fn pct_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let hex = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
            if let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2])) {
                out.push(h * 16 + l);
                i += 3;
                continue;
            }
        }
        out.push(if b[i] == b'+' { b' ' } else { b[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn respond(mut st: TcpStream, code: u16, ctype: &str, body: &[u8]) {
    let status = match code {
        200 => "200 OK",
        400 => "400 Bad Request",
        403 => "403 Forbidden",
        404 => "404 Not Found",
        _ => "500 Internal Server Error",
    };
    let head = format!(
        "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
        status,
        ctype,
        body.len()
    );
    let _ = st.write_all(head.as_bytes());
    let _ = st.write_all(body);
}

fn respond_json(st: TcpStream, v: Value) {
    respond(st, 200, "application/json; charset=utf-8", v.to_string().as_bytes());
}

fn handle(s: Arc<Server>, mut st: TcpStream) {
    // 浏览器会预先开几条空连接备用，过一阵才真的发请求。等不到完整的请求头就直接关掉，
    // 不能回任何东西：回了的话，浏览器随后在这条连接上发的请求会把它当成答复。
    let _ = st.set_read_timeout(Some(std::time::Duration::from_secs(30)));
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
        if buf.len() >= 65536 {
            return;
        }
        match st.read(&mut tmp) {
            Ok(0) | Err(_) => return,
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
        }
    }
    let head = String::from_utf8_lossy(&buf);
    let mut lines = head.split("\r\n");
    let mut first = lines.next().unwrap_or("").split(' ');
    let method = first.next().unwrap_or("");
    let target = first.next().unwrap_or("/");
    let mut host_ok = false;
    let mut ours = false;
    for l in lines {
        let ll = l.to_ascii_lowercase();
        if let Some(h) = ll.strip_prefix("host:") {
            let h = h.trim();
            host_ok = h.starts_with("127.0.0.1") || h.starts_with("localhost");
        }
        if ll.starts_with("x-diskwise:") {
            ours = true;
        }
    }
    // 只认本机的请求；会改状态的请求必须带自定义头（别的网页发不出来）
    if !host_ok {
        return respond(st, 403, "text/plain; charset=utf-8", crate::tr!("只接受本机访问", "Local access only").as_bytes());
    }
    let (path, q) = match target.find('?') {
        Some(i) => (&target[..i], &target[i + 1..]),
        None => (target, ""),
    };
    if method == "POST" && !ours {
        return respond(st, 403, "text/plain; charset=utf-8", crate::tr!("缺少请求头", "Missing request header").as_bytes());
    }
    if path == "/" || path == "/index.html" {
        let html = s
            .web_dir
            .as_ref()
            .and_then(|d| std::fs::read_to_string(format!("{}/index.html", d)).ok())
            .unwrap_or_else(|| INDEX_HTML.to_string());
        return respond(st, 200, "text/html; charset=utf-8", html.as_bytes());
    }
    if path == "/api/status" {
        let p = s.scan_prog.lock().unwrap().clone();
        let scanning = s.scanning.load(SeqCst);
        let sp = p.map(|p| {
            json!({
                "files": p.files.load(Relaxed), "dirs": p.dirs.load(Relaxed), "bytes": p.bytes.load(Relaxed),
                "fast_ms": p.fast_ms.load(Relaxed), "slow_left": p.slow_left.load(Relaxed),
                "slow_done": p.slow_done.load(Relaxed), "cache_hits": p.cache_hits.load(Relaxed),
            })
        });
        let d = &s.dup_prog;
        let ai = s.ai_run.lock().unwrap().to_json();
        return respond_json(
            st,
            json!({
                "version": s.version.load(SeqCst), "stage": *s.stage.lock().unwrap(), "scanning": scanning, "scan": sp,
                "ready": s.app.read().unwrap().is_some(), "gen": s.gen.load(SeqCst), "lang": util::lang(),
                "cleaning": s.cleaning.load(SeqCst), "demo": s.demo.is_some(),
                "dup": {"stage": d.stage.load(Relaxed), "done": d.done_bytes.load(Relaxed), "total": d.total_bytes.load(Relaxed)},
                "ai": ai,
            }),
        );
    }
    // 演示模式不碰磁盘、不联网：扫描、在访达里显示、问模型都不做
    if s.demo.is_some() && matches!(path, "/api/rescan" | "/api/reveal" | "/api/ai/run" | "/api/ai/quote" | "/api/ai/preview") {
        return respond_json(st, json!({"ok": false, "error": crate::tr!("演示模式下不做这一步", "Not available in demo mode")}));
    }
    if path == "/api/rescan" && method == "POST" {
        start_scan(s.clone());
        return respond_json(st, json!({"ok": true}));
    }
    if path == "/api/rejudge" && method == "POST" {
        let cur = s.app.read().unwrap().as_ref().map(|a| (a.tree.clone(), a.dups.clone()));
        if let Some((t, d)) = cur {
            rebuild(&s, t, d);
        }
        return respond_json(st, json!({"ok": true}));
    }
    if path == "/api/lang" && method == "POST" {
        util::set_lang(&query(q, "l").unwrap_or_default());
        util::save_lang(&s.config_dir);
        // 结论里的文字是出结论时写好的，换了语言要重新出一遍
        let cur = s.app.read().unwrap().as_ref().map(|a| (a.tree.clone(), a.dups.clone()));
        if let Some((t, d)) = cur {
            rebuild(&s, t, d);
        }
        return respond_json(st, json!({"ok": true, "lang": util::lang()}));
    }
    // 清理：都按条目编号来，不接受页面传来的路径
    let ids = || -> Vec<usize> { query(q, "ids").unwrap_or_default().split(',').filter_map(|x| x.parse().ok()).collect() };
    let gen = || -> u64 { query(q, "gen").and_then(|v| v.parse().ok()).unwrap_or(u64::MAX) };
    if path == "/api/clean/plan" {
        return respond_json(st, clean::plan(&s, &ids(), gen()));
    }
    if path == "/api/clean/history" {
        return respond_json(st, clean::history(&s));
    }
    if path == "/api/clean" && method == "POST" {
        return respond_json(st, clean::run(&s, &ids(), gen()));
    }
    if path == "/api/clean/undo" && method == "POST" {
        let only = query(q, "entry").and_then(|v| v.parse::<usize>().ok());
        return respond_json(st, clean::undo(&s, &query(q, "batch").unwrap_or_default(), only));
    }
    if path == "/api/clean/purge" && method == "POST" {
        return respond_json(st, clean::purge(&s, &query(q, "batch").unwrap_or_default()));
    }
    if path == "/api/ai/quote" {
        let app = s.app.read().unwrap();
        let Some(a) = app.as_ref() else { return respond_json(st, json!({"error": crate::tr!("还没有扫描结果", "No scan results yet")})) };
        return respond_json(st, ai::quote(&s.config_dir, a));
    }
    if path == "/api/ai/preview" {
        let app = s.app.read().unwrap();
        let Some(a) = app.as_ref() else { return respond_json(st, json!({"error": crate::tr!("还没有扫描结果", "No scan results yet")})) };
        return respond_json(st, ai::preview(&s.config_dir, a));
    }
    if path == "/api/ai/run" && method == "POST" {
        let msg = ai::start(s.clone());
        return respond_json(st, json!({"ok": msg.is_none(), "error": msg}));
    }
    let app = s.app.read().unwrap();
    let Some(a) = app.as_ref() else {
        return respond_json(st, json!({"error": crate::tr!("还没有扫描结果", "No scan results yet"), "stage": *s.stage.lock().unwrap()}));
    };
    match path {
        "/api/summary" => respond_json(st, summary(&s, a)),
        "/api/items" => respond_json(st, json!({"items": a.items.iter().map(item_json).collect::<Vec<_>>()})),
        "/api/item" => {
            let id = query(q, "id").and_then(|v| v.parse().ok()).unwrap_or(usize::MAX);
            respond_json(st, detail(a, id))
        }
        "/api/tree" => {
            let id: u32 = query(q, "id").and_then(|v| v.parse().ok()).unwrap_or(0);
            if id as usize >= a.tree.nodes.len() {
                return respond(st, 404, "text/plain; charset=utf-8", crate::tr!("没有这个节点", "No such node").as_bytes());
            }
            // 这个目录（或它的上级）已经被清理走了：让页面退回根目录
            let mut up = id;
            while up != u32::MAX {
                if a.node_item.get(&up).map_or(false, |&i| a.items[i].gone > 0 && !a.items[i].rest) {
                    return respond(st, 404, "text/plain; charset=utf-8", crate::tr!("没有这个节点", "No such node").as_bytes());
                }
                up = a.tree.nodes[up as usize].parent;
            }
            let n = &a.tree.nodes[id as usize];
            let min_abs = (n.alloc.saturating_sub(a.gone_under[id as usize]) / 600).max(1 << 20);
            let mut crumbs: Vec<Value> = Vec::new();
            let mut p = id;
            while p != u32::MAX {
                let pn = &a.tree.nodes[p as usize];
                crumbs.push(json!({"id": p, "n": if p == 0 { Classifier::disp(&pn.name) } else { pn.name.clone() }}));
                p = pn.parent;
            }
            crumbs.reverse();
            respond_json(st, json!({"node": tree_json(a, id, 8, min_abs, true), "crumbs": crumbs, "path": node_disp_path(&a.tree, id)}))
        }
        "/api/dups" => {
            let mut gs: Vec<Value> = a
                .dups
                .iter()
                .map(|g| {
                    let (save, clones) = dup_saving(g, &a.tree);
                    json!({"size": g.size, "verified": g.verified, "clones": clones,
                        "paths": g.paths.iter().map(|p| Classifier::disp(p)).collect::<Vec<_>>(),
                        "save": save})
                })
                .collect();
            gs.sort_by_key(|g| std::cmp::Reverse(g["save"].as_u64().unwrap_or(0)));
            gs.truncate(300);
            respond_json(st, json!({"groups": gs}))
        }
        "/api/reveal" if method == "POST" => {
            // 在访达里显示。只接受扫描结果里有的条目，按编号取路径，不直接用请求里的字符串
            let id = query(q, "id").and_then(|v| v.parse::<usize>().ok());
            let node = query(q, "node").and_then(|v| v.parse::<usize>().ok());
            let real = match (id, node) {
                (Some(i), _) if i < a.items.len() => Some(a.items[i].real.clone()),
                (_, Some(n)) if n < a.tree.nodes.len() => Some(a.tree.path(n as u32)),
                _ => None,
            };
            match real {
                Some(p) => {
                    let _ = std::process::Command::new("/usr/bin/open").arg("-R").arg("--").arg(&p).spawn();
                    respond_json(st, json!({"ok": true}))
                }
                None => respond(st, 404, "text/plain; charset=utf-8", crate::tr!("没有这一条", "No such item").as_bytes()),
            }
        }
        _ => respond(st, 404, "text/plain; charset=utf-8", crate::tr!("没有这个地址", "Not found").as_bytes()),
    }
}

pub fn serve(s: Arc<Server>, port: u16, open: bool) {
    let mut listener = None;
    let mut used = port;
    for p in port..port + 20 {
        if let Ok(l) = TcpListener::bind(("127.0.0.1", p)) {
            listener = Some(l);
            used = p;
            break;
        }
    }
    let Some(listener) = listener else {
        eprintln!("{}", crate::trf!("端口 {} 到 {} 都被占用了", "Ports {} to {} are all in use", port, port + 19));
        return;
    };
    let url = format!("http://127.0.0.1:{}/", used);
    println!("{}", crate::trf!("diskwise 已启动：{}", "diskwise is running at {}", url));
    println!("{}", crate::tr!("（只在本机能打开；按 Ctrl+C 退出）", "(local only; press Ctrl+C to quit)"));
    if open {
        let _ = std::process::Command::new("/usr/bin/open").arg(&url).spawn();
    }
    for st in listener.incoming().flatten() {
        let s = s.clone();
        std::thread::spawn(move || handle(s, st));
    }
}
