//! 把整棵树拆成一条条“可以单独做决定的东西”（条目），并给每条一个结论。
//!
//! 拆法：从上往下走。命中规则的整体算一条；认不出来的目录继续往里拆，
//! 直到剩下的部分里没有哪一块够大——那部分作为“其余内容”单独一条。
//! 这样所有条目加起来正好覆盖整个盘，不重不漏。

use crate::rules::{self, Compiled, Kind, V, A, L, S};
use crate::scan::*;
use crate::signals;
use crate::tree::{Node, Tree};
use crate::util;
use std::collections::HashMap;
use std::rc::Rc;

/// 比这小的东西不再往里看
pub const WALK_MIN: u64 = 16 << 20;
/// 认不出来的东西至少这么大才单独列一条
pub const ITEM_MIN: u64 = 100_000_000;

pub const B_SAFE: u8 = 0; // 可放心删
pub const B_LIKELY: u8 = 1; // 大概率没用
pub const B_REVIEW: u8 = 2; // 需要你看
pub const B_KEEP: u8 = 3; // 建议保留
pub const B_PROTECTED: u8 = 4; // 保护名单
pub const B_SYSTEM: u8 = 5; // 系统区域
pub const B_SCATTER: u8 = 6; // 零散小文件，没法逐个判断
pub fn bucket_name(b: usize) -> &'static str {
    const ZH: [&str; 7] = ["可放心删", "大概率没用", "需要你看", "建议保留", "受保护", "系统", "零散"];
    const EN: [&str; 7] = ["Safe to delete", "Probably unused", "Needs your review", "Keep", "Protected", "System", "Scattered"];
    if util::zh() {
        ZH[b.min(6)]
    } else {
        EN[b.min(6)]
    }
}

#[derive(Clone, Debug, Default)]
pub struct AiVerdict {
    pub what: String,
    pub regen: String,
    pub risk: String,
    pub conf: f32,
    pub reason: String,
    pub model: String,
}

#[derive(Clone)]
pub struct Item {
    pub id: usize,
    pub node: u32,
    /// 给人看的路径（去掉了 /System/Volumes/Data 前缀）
    pub path: String,
    /// 磁盘上的真实路径，读文件属性用
    pub real: String,
    pub name: String,
    pub is_dir: bool,
    /// 这条是“某目录里除了已单列部分之外的其余内容”
    pub rest: bool,
    /// 账面占用
    pub size: u64,
    /// 其中单独删掉腾不出来的部分（磁盘块和别处共用）
    pub shared: u64,
    /// 共用的各方都在这一条里、删掉这条就能腾出来的部分
    pub regain: u64,
    /// 只删这一条，实际能腾出多少
    pub free: u64,
    /// 和别的条目共用、要一起删才腾得出来的部分，以及是哪几条（条目编号、字节数）
    pub tied: u64,
    pub with: Vec<(usize, u64)>,
    pub files: u64,
    pub mtime: i64,
    pub added: i64,
    pub last_used: i64,
    pub v: V,
    pub conf: f32,
    pub bucket: u8,
    pub reasons: Vec<String>,
    pub protected: bool,
    pub local: bool,
    pub project: Option<String>,
    /// 所在项目里最新一个文件的改动时间（没有项目是 0）
    pub proj_mtime: i64,
    pub from: Vec<String>,
    pub agent: String,
    pub dup: Option<String>,
    /// 重复的另一份在受保护目录或应用自己管的数据里：内容有备份，但那份不好找，只当线索
    pub dup_weak: bool,
    pub ai: Option<AiVerdict>,
    /// 结论用的是模型的判断（规则说不准的时候才用）
    pub ai_used: bool,
    /// 规则说不准、等模型判断
    pub ai_wanted: bool,
    pub slow: bool,
    pub pend: bool,
    pub git: Option<String>,
    /// 清理之后的去向：0 还在原处，1 移到了废纸篓（还占着空间），2 已经彻底删了
    pub gone: u8,
    /// 不能清理的原因（保护名单、系统区域、云盘同步目录……）；None 表示可以
    pub lock: Option<String>,
}

#[derive(Clone)]
struct Inh {
    zone: Rc<V>,
    project: Option<Rc<str>>,
    proj_mtime: i64,
    chromium: bool,
    local: bool,
}

pub struct Config {
    pub protect: Vec<String>,
    pub local_only: Vec<String>,
}

fn expand(line: &str, home: &str) -> Option<String> {
    let l = line.trim();
    if l.is_empty() || l.starts_with('#') {
        return None;
    }
    let p = if l == "~" {
        home.to_string()
    } else if let Some(rest) = l.strip_prefix("~/") {
        format!("{}/{}", home, rest)
    } else {
        l.to_string()
    };
    Some(p.trim_end_matches('/').to_string())
}

/// 第一次运行时写出的名单。只放人人都有的东西；自己的目录由用户自己加。
fn default_protect() -> &'static str {
    crate::tr!(
        "# 保护名单：这些目录永远不会被列为可删，也不会被拆开分析。\n# 一行一个路径，~ 代表个人目录，# 开头是注释。改完点页面上的“重新判断”或重启即可生效。\n# 把你最要紧的目录加在下面，比如 ~/Documents/毕业论文\n~/.ssh\n~/.gnupg\n~/.config\n",
        "# Protect list: these folders are never suggested for deletion and never broken down.\n# One path per line, ~ is your home folder, lines starting with # are comments.\n# Click \"Re-judge\" on the page (or restart) after editing.\n# Add the folders you care about most below, e.g. ~/Documents/thesis\n~/.ssh\n~/.gnupg\n~/.config\n"
    )
}
fn default_local() -> &'static str {
    crate::tr!(
        "# 只走本地规则的目录：这些路径下的文件名和内容绝不会发给云端模型。\n# 微信、QQ、信息、邮件、照片图库、浏览器数据、iPhone 备份已经内置在规则里，不用再写。\n# 保护名单里的目录本来就不参与分析，也不用重复写。\n# 例：~/Documents/体检报告\n",
        "# Local-only folders: file names and contents under these paths are never sent to a cloud model.\n# Chat apps, Messages, Mail, Photos, browser data and iPhone backups are already built in.\n# Folders on the protect list are never analysed, so they need not be repeated here.\n# Example: ~/Documents/medical\n"
    )
}

impl Config {
    pub fn load(dir: &str, home: &str) -> Config {
        let _ = std::fs::create_dir_all(dir);
        let read = |name: &str, default: &str| -> Vec<String> {
            let p = format!("{}/{}", dir, name);
            if !std::path::Path::new(&p).exists() {
                let _ = std::fs::write(&p, default);
            }
            std::fs::read_to_string(&p)
                .unwrap_or_else(|_| default.to_string())
                .lines()
                .filter_map(|l| expand(l, home))
                .collect()
        };
        Config { protect: read("protect.txt", default_protect()), local_only: read("local-only.txt", default_local()) }
    }
}

pub fn under(path: &str, base: &str) -> bool {
    path == base || (path.starts_with(base) && path.as_bytes().get(base.len()) == Some(&b'/'))
}

/// 名字的“形状”：数字、长串十六进制都抹掉，用来看一个目录里的东西是不是同一类
fn shape(name: &str) -> String {
    let mut out = String::new();
    let mut run = String::new();
    let flush = |run: &mut String, out: &mut String| {
        if run.is_empty() {
            return;
        }
        let all_digit = run.chars().all(|c| c.is_ascii_digit());
        let hexish = run.len() >= 6 && run.chars().all(|c| c.is_ascii_hexdigit()) && run.chars().any(|c| c.is_ascii_digit());
        if all_digit || hexish {
            out.push('#');
        } else {
            out.push_str(&run.to_lowercase());
        }
        run.clear();
    };
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            run.push(c);
        } else {
            flush(&mut run, &mut out);
            out.push(c);
        }
    }
    flush(&mut run, &mut out);
    // 连续的 # 和分隔符压成一个，“a-#-#” 和 “a-#” 算一类
    let mut s = String::new();
    let mut prev_hash = false;
    for c in out.chars() {
        if c == '#' {
            if !prev_hash {
                s.push('#');
            }
            prev_hash = true;
        } else if prev_hash && (c == '-' || c == '_' || c == '.' || c == ' ') {
            s.push(c);
            prev_hash = false;
        } else {
            s.push(c);
            prev_hash = false;
        }
    }
    s
}

pub struct Classifier<'a> {
    t: &'a Tree,
    home: String,
    rules: Vec<Compiled>,
    cfg: &'a Config,
    now: i64,
    pub items: Vec<Item>,
}

impl<'a> Classifier<'a> {
    pub fn new(t: &'a Tree, cfg: &'a Config) -> Self {
        let home = util::home();
        Classifier { t, rules: rules::compile(&home), home, cfg, now: util::now(), items: Vec::new() }
    }

    /// 真实路径 → 给人看的路径
    pub fn disp(real: &str) -> String {
        match real.strip_prefix(crate::DATA_ROOT) {
            Some("") => "/".to_string(),
            Some(rest) if rest.starts_with('/') => rest.to_string(),
            _ => real.to_string(),
        }
    }

    fn comps<'b>(&self, disp: &'b str) -> Vec<&'b str> {
        if disp == self.home {
            return vec!["~"];
        }
        if under(disp, &self.home) {
            let mut v = vec!["~"];
            v.extend(disp[self.home.len() + 1..].split('/'));
            return v;
        }
        disp.split('/').filter(|c| !c.is_empty()).collect()
    }

    pub fn run(mut self) -> Vec<Item> {
        let root_real = self.t.nodes[0].name.clone();
        let root_disp = Self::disp(&root_real);
        // 根所在的区域：从根往上找到第一条能套上的 Zone 规则
        let mut zone = rules::system_default();
        let comps = self.comps(&root_disp);
        for k in 1..=comps.len() {
            if let Some((_, v)) = rules::path_rule(&self.rules, &comps[..k]) {
                zone = v;
            }
        }
        let inh = Inh { zone: Rc::new(zone), project: None, proj_mtime: 0, chromium: false, local: false };
        self.walk(0, &root_real, &root_disp, None, &inh, true);
        let mut items = std::mem::take(&mut self.items);
        for (i, it) in items.iter_mut().enumerate() {
            it.id = i;
        }
        items
    }

    fn emit(&mut self, id: u32, real: &str, disp: &str, v: V, inh: &Inh, size: u64, rest: bool, protected: bool) {
        let n = &self.t.nodes[id as usize];
        let local = inh.local || v.local() || self.cfg.local_only.iter().any(|p| under(disp, p));
        // 没有 git 也没有工程文件的目录里的虚拟环境、依赖包：拿它所在的目录当“项目”看活跃度
        let proj_mtime = if inh.proj_mtime > 0 {
            inh.proj_mtime
        } else if matches!(v.cat, "依赖环境" | "依赖包" | "构建产物") && n.parent != u32::MAX {
            self.t.nodes[n.parent as usize].mtime
        } else {
            0
        };
        self.items.push(Item {
            id: 0,
            node: id,
            path: disp.to_string(),
            real: real.to_string(),
            name: n.name.rsplit('/').next().unwrap_or(&n.name).to_string(),
            is_dir: n.is_dir,
            rest,
            size,
            shared: 0,
            regain: 0,
            free: size,
            tied: 0,
            with: Vec::new(),
            files: n.files,
            mtime: n.mtime,
            added: n.added,
            last_used: 0,
            v,
            conf: 0.0,
            bucket: B_KEEP,
            reasons: Vec::new(),
            protected,
            local,
            project: inh.project.as_ref().map(|p| p.to_string()),
            proj_mtime,
            from: Vec::new(),
            agent: String::new(),
            dup: None,
            dup_weak: false,
            ai: None,
            ai_used: false,
            ai_wanted: false,
            slow: n.flags & F_SLOWZONE != 0,
            pend: n.pend > 0,
            git: None,
            gone: 0,
            lock: None,
        });
    }

    /// 目录里的大块是不是同一类东西（同样的命名方式），是的话整个目录算一条，不拆
    fn homogeneous(&self, n: &Node) -> bool {
        let big: Vec<&Node> = n
            .children
            .iter()
            .map(|c| &self.t.nodes[*c as usize])
            .take_while(|c| c.alloc >= WALK_MIN)
            .collect();
        if big.len() < 6 {
            return false;
        }
        let mut counts: HashMap<String, (usize, u64)> = HashMap::new();
        for c in &big {
            let e = counts.entry(shape(&c.name)).or_default();
            e.0 += 1;
            e.1 += c.alloc;
        }
        let total: u64 = big.iter().map(|c| c.alloc).sum();
        counts.values().any(|(k, bytes)| *k * 5 >= big.len() * 4 && *bytes * 5 >= total * 4)
    }

    /// 返回这棵子树里已经被条目覆盖的字节数
    fn walk(&mut self, id: u32, real: &str, disp: &str, parent: Option<u32>, inh: &Inh, is_root: bool) -> u64 {
        let t = self.t;
        let n = &t.nodes[id as usize];
        let size = n.alloc;
        let name = if is_root { disp.rsplit('/').next().unwrap_or("") } else { n.name.as_str() };
        if self.cfg.protect.iter().any(|p| p == disp) {
            let v = V {
                rule: crate::tr!("保护名单", "protect list").into(),
                cat: "受保护",
                conf: 0.0,
                what: crate::tr!("在保护名单里", "On your protect list").into(),
                how: crate::tr!("永远不会被列为可删；要改名单，编辑 protect.txt", "Never suggested for deletion; edit protect.txt to change the list").into(),
                flags: L,
            };
            self.emit(id, real, disp, v, inh, size, false, true);
            return size;
        }
        let comps = self.comps(disp);
        let hit = if comps.is_empty() { None } else { rules::path_rule(&self.rules, &comps) };
        if let Some((Kind::Unit, v)) = &hit {
            self.emit(id, real, disp, v.clone(), inh, size, false, false);
            return size;
        }
        let zone: Rc<V> = match &hit {
            Some((Kind::Zone, v)) => Rc::new(v.clone()),
            _ => {
                // 个人目录下没写进表的隐藏目录
                if comps.len() == 2 && comps[0] == "~" && comps[1].starts_with('.') && n.is_dir {
                    Rc::new(rules::home_dotdir(comps[1]))
                } else if comps.len() == 1 && comps[0] != "~" && !is_root {
                    Rc::new(rules::system_default())
                } else {
                    inh.zone.clone()
                }
            }
        };
        let pnode = parent.map(|p| &t.nodes[p as usize]);
        if n.is_dir && !is_root && hit.is_none() {
            let app_data = zone.cat == "应用数据" || zone.cat == "聊天软件数据";
            if let Some(v) = rules::name_rule(n, pnode, zone.proj(), inh.project.is_some(), inh.chromium, app_data) {
                if size >= WALK_MIN {
                    self.emit(id, real, disp, v, inh, size, false, false);
                    return size;
                }
                return 0;
            }
        }
        if !n.is_dir {
            let (v, strong) = rules::file_rule(name, &zone);
            if size >= ITEM_MIN || (strong && size >= WALK_MIN) {
                self.emit(id, real, disp, v, inh, size, false, false);
                return size;
            }
            return 0;
        }
        if name == ".git" {
            return 0; // 版本历史算在项目的“其余内容”里
        }
        let mut inh2 = inh.clone();
        inh2.zone = zone.clone();
        inh2.local = inh.local || zone.local() || self.cfg.local_only.iter().any(|p| under(disp, p));
        if n.markers & M_CHROMIUM != 0 {
            inh2.chromium = true;
        }
        // 个人目录本身、“文稿”“桌面”这些大目录即使放了 package.json 也不算一个项目，
        // 不然它下面所有叫 build、dist 的目录都会被当成构建产物
        let too_broad = comps.len() <= 1
            || (comps.len() == 2
                && comps[0] == "~"
                && matches!(comps[1], "Documents" | "Desktop" | "Downloads" | "Movies" | "Music" | "Pictures" | "Library" | "Public"));
        if zone.proj() && n.markers & (M_GIT | M_PROJECT) != 0 && inh.project.is_none() && !too_broad {
            inh2.project = Some(Rc::from(disp));
            inh2.proj_mtime = n.mtime;
        }
        let unknown = |zone: &V| V {
            rule: String::new(),
            cat: zone.cat,
            conf: zone.conf,
            what: zone.what.clone(),
            how: zone.how.clone(),
            flags: zone.flags,
        };
        if !is_root && size >= WALK_MIN {
            if let Some(mut v) = rules::bundle(name) {
                v.flags |= zone.flags & (L | S);
                self.emit(id, real, disp, v, &inh2, size, false, false);
                return size;
            }
            if size >= ITEM_MIN && !zone.sys() && self.homogeneous(n) {
                let mut v = unknown(&zone);
                v.rule = crate::tr!("同类打包", "same-kind group").into();
                v.flags |= A;
                self.emit(id, real, disp, v, &inh2, size, false, false);
                return size;
            }
        }
        let mut covered = 0u64;
        let children: Vec<u32> = n.children.clone();
        for c in children {
            let cn = &t.nodes[c as usize];
            if cn.alloc < WALK_MIN && cn.pend == 0 {
                break; // 子项按大小排过序，后面的更小
            }
            if cn.alloc < WALK_MIN {
                continue;
            }
            let creal = if real.ends_with('/') { format!("{}{}", real, cn.name) } else { format!("{}/{}", real, cn.name) };
            let cdisp = if disp == "/" { format!("/{}", cn.name) } else { format!("{}/{}", disp, cn.name) };
            covered += self.walk(c, &creal, &cdisp, Some(id), &inh2, false);
        }
        let rest = size.saturating_sub(covered);
        if rest >= ITEM_MIN {
            let v = unknown(&zone);
            self.emit(id, real, disp, v, &inh2, rest, covered > 0, false);
            return size;
        }
        covered
    }
}

/// 读文件系统上已有的信号，算出每条的把握和分组
pub fn finalize(items: &mut [Item], now: i64) {
    let mut apps: Vec<usize> = Vec::new();
    for (i, it) in items.iter_mut().enumerate() {
        if it.protected || it.rest {
            continue;
        }
        // 这些扩展属性读起来不触发权限检查，很快
        it.last_used = signals::last_used(&it.real);
        if it.last_used == 0 && it.v.cat == "应用" {
            // 应用的上次打开时间只记在 Spotlight 里，下面一起问
            apps.push(i);
        }
        if !it.local {
            it.from = signals::where_from(&it.real);
            it.agent = signals::quarantine_agent(&it.real);
        }
    }
    let paths: Vec<String> = apps.iter().map(|&i| items[i].real.clone()).collect();
    for (k, v) in signals::spotlight_last_used_many(&paths).into_iter().enumerate() {
        items[apps[k]].last_used = v;
    }
    for it in items.iter_mut() {
        score(it, now);
    }
}

pub fn score(it: &mut Item, now: i64) {
    let v = it.v.clone();
    let mut conf = v.conf;
    let mut why: Vec<String> = Vec::new();
    it.ai_wanted = false;
    it.ai_used = false;
    if it.protected {
        it.conf = 0.0;
        it.bucket = B_PROTECTED;
        it.reasons = vec![crate::tr!("在保护名单里", "On your protect list").into()];
        return;
    }
    if v.sys() {
        it.conf = 0.0;
        it.bucket = B_SYSTEM;
        it.reasons = vec![crate::tr!("系统或其他用户的区域，只展示", "System or another user's area; shown for information only").into()];
        return;
    }
    let last = it.last_used.max(it.mtime);
    let days = if last > 0 { (now - last) / 86400 } else { -1 };
    let strong = !v.rule.is_empty() && !v.ai();
    let mut ai_used = false;
    if let Some(ai) = &it.ai {
        if !strong {
            conf = ai.conf;
            ai_used = true;
            why.push(crate::trf!("模型判断：{}", "Model: {}", ai.reason));
        }
    }
    match v.cat {
        "应用" => {
            if it.last_used > 0 {
                let d = (now - it.last_used) / 86400;
                if d > 730 {
                    conf = 0.7;
                    why.push(crate::tr!("两年多没打开过", "Not opened for over two years").into());
                } else if d > 365 {
                    conf = 0.6;
                    why.push(crate::tr!("一年多没打开过", "Not opened for over a year").into());
                } else if d > 180 {
                    conf = 0.4;
                    why.push(crate::tr!("半年多没打开过", "Not opened for over six months").into());
                } else {
                    conf = 0.08;
                    why.push(crate::trf!("{}还打开过", "Opened {}", util::ago(it.last_used, now)));
                }
            } else {
                why.push(crate::tr!("系统没记下它上次打开的时间", "The system has no record of when it was last opened").into());
            }
        }
        "临时文件" if !v.rule.is_empty() => {
            if days > 7 {
                conf = conf.max(0.9);
                why.push(crate::tr!("一周以上没动过的临时文件", "Temp files untouched for over a week").into());
            } else if days > 2 {
                conf = conf.max(0.75);
                why.push(crate::tr!("两天以上没动过的临时文件", "Temp files untouched for over two days").into());
            } else if conf >= 0.8 {
                why.push(crate::tr!("最近两天还有写入，删之前确认相关程序没在跑", "Written to in the last two days; make sure the program is not running before deleting").into());
            } else {
                conf = 0.3;
                why.push(crate::tr!("最近两天还在写，可能有程序正在用", "Still being written in the last two days; a program may be using it").into());
            }
        }
        "依赖包" | "依赖环境" | "构建产物" if it.proj_mtime > 0 && (0..30).contains(&((now - it.proj_mtime) / 86400)) => {
            // 目录本身的改动时间只说明上次装包是什么时候；项目最近还在改，说明它多半还在用
            conf = conf.min(0.45);
            why.push(crate::tr!("所在的项目（目录）最近一个月还在改，多半还在用，删了马上又要重装", "Its project folder was modified in the last month, so it is probably in use; deleting means reinstalling right away").into());
        }
        "依赖包" | "依赖环境" | "构建产物" | "模型缓存" | "开发工具" => {
            if days > 365 {
                conf += 0.08;
                why.push(crate::tr!("一年多没动过", "Untouched for over a year").into());
            } else if days > 180 {
                conf += 0.04;
                why.push(crate::tr!("半年多没动过", "Untouched for over six months").into());
            } else if (0..14).contains(&days) {
                conf -= 0.2;
                why.push(crate::tr!("两周内还在用，删了很快又要重新生成", "Used within the last two weeks; it would be regenerated soon after deleting").into());
            }
        }
        _ if strong => {}
        _ => {
            let k = if ai_used { 0.5 } else { 1.0 };
            if days > 730 {
                conf += 0.2 * k;
                why.push(crate::tr!("两年多没动过", "Untouched for over two years").into());
            } else if days > 365 {
                conf += 0.12 * k;
                why.push(crate::tr!("一年多没动过", "Untouched for over a year").into());
            } else if days > 180 {
                conf += 0.05 * k;
                why.push(crate::tr!("半年多没动过", "Untouched for over six months").into());
            } else if (0..30).contains(&days) {
                conf -= 0.1 * k;
                why.push(crate::tr!("最近一个月还动过", "Touched within the last month").into());
            }
            if let Some(u) = it.from.first() {
                conf += 0.1 * k;
                why.push(crate::trf!("下载自 {}，应该能重新下载", "Downloaded from {}; it can probably be downloaded again", signals::host_of(u)));
            }
        }
    }
    if let Some(g) = &it.git {
        why.push(g.clone());
    }
    if let Some(d) = &it.dup {
        if it.dup_weak {
            conf += 0.1;
            why.push(crate::trf!("内容和 {} 相同，但那一份在受保护或应用自己管的目录里，不好找；这份删不删你定", "Same content as {}, but that copy sits in a protected or app-managed folder and is hard to get at; whether to delete this one is your call", d));
        } else {
            conf = conf.max(0.82);
            why.push(crate::trf!("和 {} 内容相同", "Same content as {}", d));
        }
    }
    if it.size > 0 && it.size - it.free > it.size / 10 {
        why.push(crate::trf!(
            "占用 {}，但只删这一条只能腾出 {}：其余的磁盘块和别处共用（克隆或硬链接）{}",
            "Takes {}, but deleting only this row frees {}: the other blocks are shared with other files (clones or hard links){}",
            util::human(it.size),
            util::human(it.free),
            if it.tied > 0 { crate::tr!("，要连同共用的那几处一起删才腾得出", "; they are freed only if the items sharing them are deleted too") } else { "" }
        ));
    }
    if it.pend {
        why.push(crate::tr!("这个目录还没读完，大小会变", "This folder is still being read; its size will change").into());
    }
    conf = conf.clamp(0.0, 0.98);
    it.conf = conf;
    it.ai_used = ai_used;
    it.bucket = if conf >= 0.85 {
        B_SAFE
    } else if conf >= 0.6 {
        B_LIKELY
    } else if conf >= 0.3 {
        B_REVIEW
    } else {
        B_KEEP
    };
    if it.rest && !strong {
        it.bucket = B_SCATTER;
        why.insert(0, crate::tr!("这是目录里零散的小文件和小目录加在一起，没法逐个判断", "This is the sum of small loose files and folders in the directory; they cannot be judged one by one").into());
    }
    // 规则说不准、又允许发出去的，标成“等模型看”
    it.ai_wanted = v.ai() && !it.local && !it.rest && it.ai.is_none() && it.size >= ITEM_MIN;
    it.reasons = why;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn under_matches_whole_path_components_only() {
        assert!(under("/a/b", "/a"));
        assert!(under("/a", "/a"));
        assert!(under("/a/b/c", "/a/b"));
        // 名字只是开头相同的不算在里面
        assert!(!under("/ab", "/a"));
        assert!(!under("/a", "/a/b"));
        assert!(!under("/Users/alex/Documents-old", "/Users/alex/Documents"));
    }

    #[test]
    fn protect_list_lines_expand_home_and_skip_comments() {
        let home = "/Users/alex";
        assert_eq!(expand("~/Documents/thesis", home).as_deref(), Some("/Users/alex/Documents/thesis"));
        assert_eq!(expand("  ~/keep/  ", home).as_deref(), Some("/Users/alex/keep"));
        assert_eq!(expand("~", home).as_deref(), Some("/Users/alex"));
        assert_eq!(expand("/Volumes/Work/", home).as_deref(), Some("/Volumes/Work"));
        assert_eq!(expand("# a comment", home), None);
        assert_eq!(expand("   ", home), None);
    }

    #[test]
    fn bucket_names_cover_every_bucket() {
        for b in 0..7 {
            assert!(!bucket_name(b).is_empty());
        }
    }
}
