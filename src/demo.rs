//! 演示数据：一块编出来的 Mac 磁盘（开发者的机器，快满了）。
//! 不读真实磁盘；清理也只是改内存里的状态。用来截图、录演示，或者没扫描之前先看看长什么样。
//! 里面的路径、大小、日期全是编的，不来自任何真实机器。

use crate::classify::Item;
use crate::scan::*;
use crate::server::DemoVol;
use crate::signals::{DupGroup, GitInfo};
use crate::tree::{Link, Meta, Node, Tree};
use std::collections::HashMap;
use std::sync::atomic::AtomicU64;

pub const HOME: &str = "/Users/alex";
const GB: f64 = 1e9;
const DAY: i64 = 86400;

struct B {
    nodes: Vec<Node>,
    index: HashMap<String, u32>,
    now: i64,
    links: Vec<Link>,
    regain: Vec<(u32, u64)>,
}

impl B {
    fn new(now: i64) -> B {
        let root = Node {
            parent: u32::MAX,
            name: crate::DATA_ROOT.to_string(),
            is_dir: true,
            alloc: 0,
            logical: 0,
            files: 0,
            mtime: 0,
            atime: 0,
            added: 0,
            flags: 0,
            markers: 0,
            shared: 0,
            regain: 0,
            errs: 0,
            pend: 0,
            children: Vec::new(),
        };
        let mut index = HashMap::new();
        index.insert(String::new(), 0);
        B { nodes: vec![root], index, now, links: Vec::new(), regain: Vec::new() }
    }

    /// 路径上的目录都建出来，返回最后一级的编号。上级的编号一定比下级小。
    fn dir(&mut self, path: &str) -> u32 {
        let path = path.trim_matches('/');
        if let Some(&i) = self.index.get(path) {
            return i;
        }
        let (parent, name) = match path.rfind('/') {
            Some(i) => (self.dir(&path[..i]), &path[i + 1..]),
            None => (0, path),
        };
        let id = self.nodes.len() as u32;
        self.nodes.push(Node {
            parent,
            name: name.to_string(),
            is_dir: true,
            alloc: 0,
            logical: 0,
            files: 0,
            mtime: 0,
            atime: 0,
            added: 0,
            flags: 0,
            markers: 0,
            shared: 0,
            regain: 0,
            errs: 0,
            pend: 0,
            children: Vec::new(),
        });
        self.index.insert(path.to_string(), id);
        id
    }

    /// 一块有大小的东西：`gb` 是它自己直接装着的量，`files` 个文件，最后改动在 `days` 天前
    fn put(&mut self, path: &str, gb: f64, files: u64, days: i64, is_dir: bool) -> u32 {
        let id = self.dir(path);
        let t = self.now - days * DAY;
        let n = &mut self.nodes[id as usize];
        n.is_dir = is_dir;
        n.alloc = (gb * GB).round() as u64;
        n.logical = n.alloc;
        n.files = files;
        n.mtime = t;
        n.atime = t;
        n.added = t;
        id
    }
    fn d(&mut self, path: &str, gb: f64, files: u64, days: i64) -> u32 {
        self.put(path, gb, files, days, true)
    }
    fn f(&mut self, path: &str, gb: f64, days: i64) -> u32 {
        self.put(path, gb, 1, days, false)
    }
    fn mark(&mut self, path: &str, m: u32) {
        let id = self.dir(path);
        self.nodes[id as usize].markers |= m;
    }

    /// 这几处互相克隆，共用 `gb` 的磁盘块：各处账面都算了这么多，实际只占一份
    fn clone(&mut self, paths: &[&str], gb: f64) {
        let bytes = (gb * GB).round() as u64;
        let mut ids: Vec<u32> = paths.iter().map(|p| self.dir(p)).collect();
        assert!(ids.len() >= 2);
        for &i in &ids {
            self.nodes[i as usize].shared += bytes;
            self.nodes[i as usize].flags |= F_SHARED;
        }
        // 最近的共同上级：整棵子树一起删，这一份才腾得出
        let chain = |nodes: &Vec<Node>, mut i: u32| {
            let mut v = vec![i];
            while nodes[i as usize].parent != u32::MAX {
                i = nodes[i as usize].parent;
                v.push(i);
            }
            v
        };
        let mut common = chain(&self.nodes, ids[0]);
        for &i in &ids[1..] {
            let c = chain(&self.nodes, i);
            common.retain(|x| c.contains(x));
        }
        // 和真实扫描记的一样：这几处全删掉，腾出来的是一份
        self.regain.push((common[0], bytes));
        ids.sort_unstable();
        self.links.push(Link { nodes: ids, bytes });
    }

    fn finish(mut self, meta: Meta) -> Tree {
        for (i, b) in std::mem::take(&mut self.regain) {
            self.nodes[i as usize].regain += b;
        }
        for i in (1..self.nodes.len()).rev() {
            let p = self.nodes[i].parent as usize;
            let (a, l, f, s, r, m) = {
                let n = &self.nodes[i];
                (n.alloc, n.logical, n.files, n.shared, n.regain, n.mtime)
            };
            let pn = &mut self.nodes[p];
            pn.alloc += a;
            pn.logical += l;
            pn.files += f;
            pn.shared += s;
            pn.regain += r;
            if m > pn.mtime {
                pn.mtime = m;
                pn.atime = m;
            }
        }
        let mut t = Tree { nodes: self.nodes, links: self.links, meta };
        t.link();
        t
    }
}

pub fn tree(now: i64) -> Tree {
    let mut b = B::new(now);
    let h = |p: &str| format!("Users/alex/{}", p);

    // ---- 各种缓存 ----
    b.d(&h("Library/Caches/Google"), 4.7, 48210, 0);
    b.d(&h("Library/Caches/com.spotify.client"), 3.6, 9120, 1);
    b.d(&h("Library/Caches/Homebrew"), 3.9, 312, 34);
    b.d(&h("Library/Caches/JetBrains"), 3.2, 20114, 12);
    b.d(&h("Library/Caches/com.apple.dt.Xcode"), 2.7, 3310, 3);
    b.d(&h("Library/Caches/pip"), 2.3, 6408, 51);
    b.d(&h("Library/Caches"), 0.55, 30120, 0);
    b.d(&h("Library/Logs/CoreSimulator"), 0.82, 912, 20);
    b.d(&h("Library/Logs/DiagnosticReports"), 0.31, 460, 2);
    b.d(&h(".npm/_cacache"), 4.3, 61230, 9);
    b.d(&h(".cargo/registry"), 3.8, 88410, 15);
    b.d(&h(".gradle/caches"), 5.2, 40218, 130);
    b.d(&h("go/pkg/mod"), 3.4, 51200, 96);
    b.d(&h(".cache/uv"), 12.6, 210400, 6);
    b.d(&h(".cache/torch/hub"), 1.6, 38, 210);

    // ---- Xcode ----
    b.d(&h("Library/Developer/Xcode/DerivedData/ShopApp-bxkqnthzwyfdqe"), 8.6, 30412, 4);
    b.d(&h("Library/Developer/Xcode/DerivedData/Podcasts-fhzmvaqkduyrbc"), 6.2, 21980, 64);
    b.d(&h("Library/Developer/Xcode/DerivedData/Playground-akweidmcnzpqrs"), 4.6, 11030, 301);
    b.d(&h("Library/Developer/Xcode/DerivedData/ModuleCache.noindex"), 3.4, 5120, 4);
    b.d(&h("Library/Developer/Xcode/iOS DeviceSupport/17.5 (21F90) arm64e"), 4.8, 14200, 380);
    b.d(&h("Library/Developer/Xcode/iOS DeviceSupport/18.1 (22B83) arm64e"), 5.1, 14950, 45);
    b.d(&h("Library/Developer/Xcode/Archives/2025-11-02"), 2.6, 1820, 53);
    b.d(&h("Library/Developer/CoreSimulator/Caches"), 3.3, 2210, 8);
    b.d(&h("Library/Developer/CoreSimulator/Devices/6F1A2B3C-4D5E-4F60-8A9B-0C1D2E3F4A5B"), 4.6, 40120, 7);
    b.d(&h("Library/Developer/CoreSimulator/Devices/9B8C7D6E-5F4A-4B3C-9D2E-1F0A9B8C7D6E"), 4.1, 38200, 150);
    b.d(&h("Library/Developer/CoreSimulator/Devices/0A1B2C3D-4E5F-4A6B-8C7D-9E0F1A2B3C4D"), 3.6, 36010, 420);
    b.d(&h("Library/Developer/CoreSimulator/Devices/C3D4E5F6-A7B8-4C9D-8E0F-1A2B3C4D5E6F"), 3.1, 31870, 512);

    // ---- 模型 ----
    b.d(&h(".cache/huggingface/hub/models--stabilityai--stable-diffusion-xl-base-1.0"), 6.9, 34, 560);
    b.d(&h(".cache/huggingface/hub/models--meta-llama--Llama-3.2-3B-Instruct"), 5.9, 18, 5);
    b.d(&h(".cache/huggingface/hub/models--openai--whisper-large-v3"), 3.1, 14, 402);
    b.d(&h(".cache/huggingface/hub/models--BAAI--bge-m3"), 2.3, 21, 88);
    b.d(&h(".ollama/models"), 12.4, 46, 212);
    b.d(&h(".rustup/toolchains/stable-aarch64-apple-darwin"), 1.4, 18210, 21);
    b.d(&h(".rustup/toolchains/nightly-2025-06-01-aarch64-apple-darwin"), 1.5, 18840, 540);

    // ---- 项目 ----
    for (p, m) in [("shop-web", M_GIT | M_PKGJSON), ("old-blog", M_GIT | M_PKGJSON), ("api-server", M_GIT | M_CARGO), ("ml-playground", M_GIT | M_PYPROJ), ("rag-demo", M_GIT | M_PYPROJ)] {
        b.mark(&h(&format!("projects/{}", p)), m);
    }
    b.d(&h("projects/shop-web"), 0.21, 1840, 2);
    b.d(&h("projects/shop-web/node_modules"), 2.6, 71200, 2);
    b.d(&h("projects/shop-web/.next"), 1.1, 6210, 2);
    b.d(&h("projects/old-blog"), 0.12, 640, 431);
    b.d(&h("projects/old-blog/node_modules"), 1.9, 52310, 431);
    b.d(&h("projects/api-server"), 0.16, 410, 248);
    b.d(&h("projects/api-server/target"), 7.3, 28100, 248);
    b.d(&h("projects/ml-playground"), 0.18, 320, 76);
    b.d(&h("projects/ml-playground/.venv"), 6.2, 48200, 76);
    b.mark(&h("projects/ml-playground/.venv"), M_PYVENV);
    b.f(&h("projects/ml-playground/checkpoints/run-0412.pt"), 5.6, 240);
    b.f(&h("projects/ml-playground/data/train.parquet"), 7.2, 255);
    b.d(&h("projects/rag-demo"), 0.09, 210, 302);
    b.d(&h("projects/rag-demo/.venv"), 5.7, 44100, 302);
    b.mark(&h("projects/rag-demo/.venv"), M_PYVENV);
    // uv 装包是克隆出来的：缓存和各个虚拟环境共用同一批磁盘块
    b.clone(&[&h(".cache/uv"), &h("projects/ml-playground/.venv")], 5.1);
    b.clone(&[&h(".cache/uv"), &h("projects/rag-demo/.venv")], 4.8);

    // ---- 应用数据 ----
    b.d(&h("Library/Containers/com.docker.docker"), 21.0, 212, 1);
    b.d(&h("Library/Containers/com.tencent.xinWeChat"), 10.9, 182300, 0);
    b.d(&h("Library/Application Support/MobileSync/Backup/00008110-001A2B3C4D5E6F78"), 16.8, 96400, 395);
    b.d(&h("Library/Application Support/Slack"), 2.2, 9100, 0);
    b.d(&h("Library/Application Support/Slack/Cache"), 1.3, 7200, 0);
    b.d(&h("Library/Application Support/Code"), 2.6, 31200, 0);
    b.d(&h("Library/Application Support/Google/Chrome"), 4.8, 52100, 0);
    b.mark(&h("Library/Application Support/Google/Chrome"), M_CHROMIUM);
    b.d(&h("Library/Messages"), 4.1, 41200, 0);
    b.d(&h("Library/Mobile Documents/com~apple~CloudDocs"), 7.6, 18400, 3);
    b.d(&h("Library/Group Containers/UBF8T346G9.Office"), 3.9, 6200, 17);

    // ---- 自己的文件 ----
    b.f(&h("Downloads/Xcode_16.2.xip"), 3.3, 410);
    b.f(&h("Downloads/ubuntu-24.04.2-live-server-arm64.iso"), 2.9, 498);
    b.f(&h("Downloads/Docker.dmg"), 0.62, 302);
    b.f(&h("Downloads/dataset-export.zip"), 4.8, 190);
    b.f(&h("Downloads/meeting-2025-03-14.mp4"), 2.2, 286);
    b.d(&h("Downloads"), 3.9, 2140, 1);
    b.f(&h("Documents/archive/dataset-export.zip"), 4.8, 190);
    b.d(&h("Documents/thesis"), 3.4, 3120, 12);
    b.d(&h("Documents/Scans"), 2.1, 640, 330);
    b.d(&h("Documents"), 4.6, 9800, 1);
    b.d(&h("Desktop"), 3.2, 410, 0);
    b.f(&h("Movies/Wedding-4K.mov"), 11.6, 612);
    b.d(&h("Movies/Screen Recordings"), 7.8, 96, 40);
    b.d(&h("Pictures/Photos Library.photoslibrary"), 38.5, 88200, 1);
    b.d(&h("Music/Music/Media.localized"), 5.8, 2140, 120);
    b.d(&h("Parallels/Windows 11.pvm"), 26.0, 61, 9);

    // ---- 应用 ----
    b.d("Applications/Xcode.app", 12.3, 142000, 30);
    b.d("Applications/Docker.app", 2.2, 9100, 14);
    b.d("Applications/Microsoft Word.app", 2.3, 21000, 25);
    b.d("Applications/Microsoft Excel.app", 2.1, 19800, 25);
    b.d("Applications/iMovie.app", 3.7, 8200, 700);
    b.d("Applications/GarageBand.app", 1.2, 6100, 700);
    b.d("Applications/Adobe Photoshop 2024", 4.3, 12100, 520);
    b.d("Applications/Google Chrome.app", 1.2, 900, 6);
    b.d("Applications/Visual Studio Code.app", 0.61, 4100, 9);
    b.d("Applications/Slack.app", 0.48, 2100, 11);
    // Office 的几个应用共用同一套框架
    b.clone(&["Applications/Microsoft Word.app", "Applications/Microsoft Excel.app"], 1.7);

    // ---- 系统和工具 ----
    b.d("Library/Developer/CommandLineTools", 2.9, 62100, 60);
    b.d("Library/Application Support/Apple", 3.6, 8200, 40);
    b.d("private/var/vm", 4.0, 6, 0);
    b.d("private/var/db", 6.1, 21400, 0);
    b.d("private/var/folders/zz/6h2k1x9d5q7gk2v0m4c8n3jr0000gn/C/com.apple.DeveloperTools", 2.6, 9100, 3);
    b.d("private/var/folders/zz/6h2k1x9d5q7gk2v0m4c8n3jr0000gn/T/pytest-of-alex", 0.92, 5200, 37);
    b.d("opt/homebrew/Cellar/llvm", 1.9, 9100, 80);
    b.d("opt/homebrew/Cellar/qt", 1.4, 22100, 200);
    b.d("opt/homebrew/Cellar/ffmpeg", 0.38, 310, 61);
    b.d("opt/homebrew/Cellar", 4.1, 81200, 12);
    b.d("System/Library", 9.8, 240100, 30);
    b.d("usr", 1.1, 18200, 30);

    let files: u64 = b.nodes.iter().map(|n| n.files).sum();
    let meta = Meta {
        root: crate::DATA_ROOT.to_string(),
        scanned_at: now - 95,
        duration_ms: 38_400,
        files,
        dirs: 318_420,
        errors: 0,
        threads: 10,
        vol_total: 0,
        vol_free: 0,
        vol_used: 0,
        partial: false,
        fast_ms: 21_300,
        slow_dirs: 214,
        cache_hits: 9_862,
        lost_shared: (0.42 * GB).round() as u64,
    };
    b.finish(meta)
}

/// 那块假想的盘：512 GB 的机器，数据卷之外还有系统卷和交换文件
pub fn vol(t: &Tree) -> DemoVol {
    let total = (494.38 * GB).round() as u64;
    let used = t.nodes[0].free() + (3.6 * GB).round() as u64;
    let other = (22.4 * GB).round() as u64;
    DemoVol { total, free: AtomicU64::new(total.saturating_sub(used + other)), used: AtomicU64::new(used) }
}

/// 真机上这些信号是从文件的扩展属性和 Spotlight 读来的；演示数据没有真文件，在这里补上
pub fn decorate(items: &mut [Item], now: i64) {
    let ago = |d: i64| now - d * DAY;
    for it in items.iter_mut() {
        let p = it.path.as_str();
        let used = match p {
            "/Applications/Xcode.app" => 1,
            "/Applications/Docker.app" => 1,
            "/Applications/Microsoft Word.app" => 6,
            "/Applications/Microsoft Excel.app" => 48,
            "/Applications/iMovie.app" => 905,
            "/Applications/GarageBand.app" => 760,
            "/Applications/Adobe Photoshop 2024" => 410,
            "/Applications/Google Chrome.app" => 0,
            "/Applications/Visual Studio Code.app" => 0,
            "/Applications/Slack.app" => 0,
            _ => -1,
        };
        if used >= 0 {
            it.last_used = ago(used);
        }
        let from = match it.name.as_str() {
            "Xcode_16.2.xip" => "https://download.developer.apple.com/Developer_Tools/Xcode_16.2/Xcode_16.2.xip",
            "ubuntu-24.04.2-live-server-arm64.iso" => "https://cdimage.ubuntu.com/releases/24.04.2/release/ubuntu-24.04.2-live-server-arm64.iso",
            "Docker.dmg" => "https://desktop.docker.com/mac/main/arm64/Docker.dmg",
            _ => "",
        };
        if !from.is_empty() && p.contains("/Downloads/") {
            it.from = vec![from.to_string()];
            it.agent = "Safari".to_string();
        }
    }
}

/// 演示里假装 Chrome 开着：真机上清理前会查条目所属的应用是不是正在运行
pub fn running(path: &str) -> Option<&'static str> {
    if path.strip_prefix(HOME) == Some("/Library/Caches/Google") {
        Some("Google Chrome")
    } else {
        None
    }
}

/// 内容相同的大文件：下载目录里的一份导出，在“文稿”里还有一份
pub fn dups(t: &Tree) -> Vec<DupGroup> {
    let paths = [format!("{}{}/Documents/archive/dataset-export.zip", crate::DATA_ROOT, HOME), format!("{}{}/Downloads/dataset-export.zip", crate::DATA_ROOT, HOME)];
    let nodes: Vec<u32> = paths.iter().filter_map(|p| t.find(p)).collect();
    if nodes.len() != 2 {
        return Vec::new();
    }
    vec![DupGroup { size: t.nodes[nodes[0] as usize].alloc, nodes, paths: paths.to_vec(), verified: true }]
}

/// 各个项目的 git 状态
pub fn git() -> HashMap<String, Option<GitInfo>> {
    let p = |name: &str| format!("{}/projects/{}", HOME, name);
    let g = |remote: &str, dirty: bool, unpushed: u32| Some(GitInfo { remote: remote.to_string(), dirty, unpushed });
    let mut m = HashMap::new();
    m.insert(p("shop-web"), g("git@git.example.com:alex/shop-web.git", true, 2));
    m.insert(p("old-blog"), g("git@git.example.com:alex/old-blog.git", false, 0));
    m.insert(p("api-server"), g("git@git.example.com:alex/api-server.git", false, 0));
    m.insert(p("ml-playground"), g("", false, 0));
    m.insert(p("rag-demo"), g("git@git.example.com:alex/rag-demo.git", false, 0));
    m
}

/// 演示用的保护名单
pub const PROTECT_ZH: &str = "# 演示用的保护名单：这些目录永远不会被列为可删。\n~/Documents/thesis\n~/.ssh\n~/.gnupg\n~/.config\n";
pub const PROTECT_EN: &str = "# Demo protect list: these folders are never suggested for deletion.\n~/Documents/thesis\n~/.ssh\n~/.gnupg\n~/.config\n";
