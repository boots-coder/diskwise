//! 把扫描结果汇总成一棵精简的树：小于阈值的目录和文件并进父目录的“零散小文件”里，
//! 这样几百万个文件最后只留几十万个节点，能整棵放进内存，也能很快存盘、读回。

use crate::scan::{RawDir, ScanResult, F_ERR, F_PENDING, F_STUCK, SK_CLONE, SK_EXTRA};
use std::collections::HashMap;
use std::io::{BufReader, BufWriter, Read, Write};

pub struct Node {
    pub parent: u32,
    pub name: String,
    pub is_dir: bool,
    /// 实际占用的磁盘空间
    pub alloc: u64,
    /// 文件内容的长度（稀疏文件、压缩文件会和占用不同）
    pub logical: u64,
    pub files: u64,
    /// 目录：子树里最新的文件修改时间；文件：自己的修改时间
    pub mtime: i64,
    pub atime: i64,
    pub added: i64,
    pub flags: u16,
    pub markers: u32,
    /// 其中单独删掉也腾不出来的部分：磁盘块和克隆共用，或者还有别的硬链接指着
    pub shared: u64,
    /// 共用的各方全都在这棵子树里的那部分：整棵子树一起删，这些能腾出来
    pub regain: u64,
    /// 子树里读不了的目录数
    pub errs: u32,
    /// 子树里还没读到的目录数（慢区没读完时的临时结果才会有）
    pub pend: u32,
    pub children: Vec<u32>,
}

#[derive(Default, Clone)]
pub struct Meta {
    pub root: String,
    pub scanned_at: i64,
    pub duration_ms: u64,
    pub files: u64,
    pub dirs: u64,
    pub errors: u64,
    pub threads: u32,
    pub vol_total: u64,
    pub vol_free: u64,
    pub vol_used: u64,
    /// 慢区还没读完
    pub partial: bool,
    /// 快的部分用时、慢区目录数、其中直接用缓存的目录数
    pub fast_ms: u64,
    pub slow_dirs: u64,
    pub cache_hits: u64,
    /// 共用磁盘块、但没找齐各方的那些文件占多少（多半是克隆之后又改过的文件）
    pub lost_shared: u64,
}

/// 一批互相共用磁盘块的文件（克隆或硬链接），而且各方都找到了。
/// `nodes` 是它们所在的节点（去重、从小到大），`bytes` 是这些地方全都删掉时才腾得出来的大小。
pub struct Link {
    pub nodes: Vec<u32>,
    pub bytes: u64,
}

pub struct Tree {
    pub nodes: Vec<Node>,
    pub links: Vec<Link>,
    pub meta: Meta,
}

impl Node {
    /// 只删这一个节点（整棵子树）能腾出多少
    pub fn free(&self) -> u64 {
        (self.alloc + self.regain).saturating_sub(self.shared)
    }
}

fn lossy(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

pub fn build(res: ScanResult, prune_min: u64, mut meta: Meta) -> Tree {
    let n = res.n_ids as usize;
    let mut by_id: Vec<Option<RawDir>> = (0..n).map(|_| None).collect();
    for d in res.dirs {
        let id = d.id as usize;
        by_id[id] = Some(d);
    }
    let mut alloc = vec![0u64; n];
    let mut logical = vec![0u64; n];
    let mut files = vec![0u64; n];
    let mut mtime = vec![0i64; n];
    let mut atime = vec![0i64; n];
    let mut shared = vec![0u64; n];
    let mut errs = vec![0u32; n];
    let mut pend = vec![0u32; n];
    let mut parent = vec![u32::MAX; n];
    for (i, d) in by_id.iter().enumerate() {
        if let Some(d) = d {
            alloc[i] = d.small_alloc;
            logical[i] = d.small_logical;
            files[i] = d.small_files as u64;
            mtime[i] = d.mtime_max;
            atime[i] = d.atime_max;
            shared[i] = d.small_shared;
            errs[i] = (d.flags & F_ERR != 0) as u32;
            pend[i] = (d.flags & F_PENDING != 0) as u32;
            parent[i] = d.parent;
        }
    }
    for f in &res.files {
        let i = f.dir as usize;
        alloc[i] += f.alloc;
        logical[i] += f.logical;
        shared[i] += f.shared;
        files[i] += 1;
    }
    // 子目录的编号一定比父目录大，倒着加一遍就把子树汇总完了
    for i in (1..n).rev() {
        let p = parent[i] as usize;
        if p >= n {
            continue;
        }
        alloc[p] += alloc[i];
        logical[p] += logical[i];
        files[p] += files[i];
        shared[p] += shared[i];
        errs[p] += errs[i];
        pend[p] += pend[i];
        if mtime[i] > mtime[p] {
            mtime[p] = mtime[i];
        }
        if atime[i] > atime[p] {
            atime[p] = atime[i];
        }
    }
    meta.files = files.first().copied().unwrap_or(0);
    meta.errors = errs.first().copied().unwrap_or(0) as u64;

    let mut map = vec![u32::MAX; n];
    let mut nodes: Vec<Node> = Vec::new();
    for i in 0..n {
        let Some(d) = by_id[i].take() else { continue };
        let keep = i == 0 || alloc[i] >= prune_min || pend[i] > 0 || d.flags & F_STUCK != 0;
        if !keep {
            continue;
        }
        let p = if i == 0 { u32::MAX } else { map[d.parent as usize] };
        if i != 0 && p == u32::MAX {
            continue;
        }
        map[i] = nodes.len() as u32;
        nodes.push(Node {
            parent: p,
            name: lossy(&d.name),
            is_dir: true,
            alloc: alloc[i],
            logical: logical[i],
            files: files[i],
            mtime: mtime[i],
            atime: atime[i],
            added: 0,
            flags: d.flags,
            markers: d.markers,
            shared: shared[i],
            regain: 0,
            errs: errs[i],
            pend: pend[i],
            children: Vec::new(),
        });
    }
    // 被并掉的小目录算在最近一个留下来的上级目录头上
    let mut map_up = map.clone();
    for i in 1..n {
        if map_up[i] == u32::MAX && (parent[i] as usize) < n {
            map_up[i] = map_up[parent[i] as usize];
        }
    }
    // 共用组的成员：（种类, 组号, 原始目录号, 节点号, 字节数, 组里该有几个成员, 是不是同一文件的又一个名字）
    let mut mems: Vec<Mem> = Vec::with_capacity(res.shares.len());
    for r in &res.shares {
        mems.push(Mem {
            key: r.key,
            bytes: r.bytes,
            raw: r.dir,
            node: map_up[r.dir as usize],
            refs: r.refs,
            clone: r.kind & SK_CLONE != 0,
            extra: r.kind & SK_EXTRA != 0,
        });
    }
    drop(res.shares);
    for f in res.files {
        let p = map[f.dir as usize];
        if f.skind != 0 {
            mems.push(Mem {
                key: f.skey,
                bytes: f.shared,
                raw: f.dir,
                node: if p == u32::MAX { map_up[f.dir as usize] } else { nodes.len() as u32 },
                refs: f.srefs,
                clone: f.skind & SK_CLONE != 0,
                extra: f.skind & SK_EXTRA != 0,
            });
        }
        if p == u32::MAX {
            continue;
        }
        nodes.push(Node {
            parent: p,
            name: lossy(&f.name),
            is_dir: false,
            alloc: f.alloc,
            logical: f.logical,
            files: 1,
            mtime: f.mtime,
            atime: f.atime,
            added: f.added,
            flags: f.flags,
            markers: 0,
            shared: f.shared.min(f.alloc),
            regain: 0,
            errs: 0,
            pend: 0,
            children: Vec::new(),
        });
    }
    let (links, regain_raw, lost) = resolve_shares(mems, &parent);
    // 各方都在同一棵子树里的共用组：记在它们最近的共同上级目录上，再往上汇总
    let mut regain = regain_raw;
    for i in (1..n).rev() {
        let p = parent[i] as usize;
        if p < n {
            regain[p] += regain[i];
        }
    }
    for i in 0..n {
        if map[i] != u32::MAX {
            nodes[map[i] as usize].regain = regain[i];
        }
    }
    meta.lost_shared = lost;
    let mut t = Tree { nodes, links, meta };
    t.link();
    t
}

struct Mem {
    key: u64,
    bytes: u64,
    raw: u32,
    node: u32,
    refs: u32,
    clone: bool,
    extra: bool,
}

/// 把共用记录按组归拢。一个组的成员全都读到了（数目对得上系统报的成员数），
/// 才能说“这些地方一起删，就腾出这么多”；对不上的（另一头在读不了的目录里，
/// 或者是克隆之后又改过、组号已经变了的文件）一律按腾不出算。
/// 返回：(找齐了的组, 每个原始目录上记的可腾出字节, 没找齐的字节数)
fn resolve_shares(mut mems: Vec<Mem>, parent: &[u32]) -> (Vec<Link>, Vec<u64>, u64) {
    let n = parent.len();
    let mut regain = vec![0u64; n];
    let mut lost = 0u64;
    let mut single: HashMap<u32, u64> = HashMap::new();
    let mut multi: HashMap<Vec<u32>, u64> = HashMap::new();
    mems.sort_unstable_by_key(|m| (m.clone, m.key));
    let lca = |mut a: u32, mut b: u32| -> u32 {
        // 上级目录的编号一定比下级小，谁大谁往上走一步
        while a != b {
            let hi = if a > b { &mut a } else { &mut b };
            let p = parent.get(*hi as usize).copied().unwrap_or(u32::MAX);
            if p == u32::MAX {
                return 0;
            }
            *hi = p;
        }
        a
    };
    let mut set: Vec<u32> = Vec::new();
    let mut i = 0;
    while i < mems.len() {
        let mut j = i + 1;
        while j < mems.len() && mems[j].clone == mems[i].clone && mems[j].key == mems[i].key {
            j += 1;
        }
        let g = &mems[i..j];
        i = j;
        let need = g.iter().map(|m| m.refs).max().unwrap_or(0) as usize;
        // 克隆组数的是文件个数（同一文件的多个名字只算一个），硬链接数的是名字个数
        let found = if g[0].clone { g.iter().filter(|m| !m.extra).count() } else { g.len() };
        let gain = g.iter().map(|m| m.bytes).max().unwrap_or(0);
        if gain == 0 {
            continue;
        }
        if need < 2 || found < need || g.iter().any(|m| m.node == u32::MAX) {
            lost += g.iter().map(|m| m.bytes).sum::<u64>();
            continue;
        }
        let mut top = g[0].raw;
        for m in &g[1..] {
            top = lca(top, m.raw);
        }
        regain[top as usize] += gain;
        set.clear();
        set.extend(g.iter().map(|m| m.node));
        set.sort_unstable();
        set.dedup();
        if set.len() == 1 {
            *single.entry(set[0]).or_default() += gain;
        } else if let Some(v) = multi.get_mut(&set) {
            *v += gain;
        } else {
            multi.insert(set.clone(), gain);
        }
    }
    let mut links: Vec<Link> = single.into_iter().map(|(k, bytes)| Link { nodes: vec![k], bytes }).collect();
    links.extend(multi.into_iter().map(|(nodes, bytes)| Link { nodes, bytes }));
    links.sort_unstable_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.nodes.cmp(&b.nodes)));
    (links, regain, lost)
}

impl Tree {
    pub(crate) fn link(&mut self) {
        for i in 1..self.nodes.len() {
            let p = self.nodes[i].parent as usize;
            if p < self.nodes.len() {
                self.nodes[p].children.push(i as u32);
            }
        }
        for i in 0..self.nodes.len() {
            let mut ch = std::mem::take(&mut self.nodes[i].children);
            ch.sort_by(|a, b| self.nodes[*b as usize].alloc.cmp(&self.nodes[*a as usize].alloc));
            self.nodes[i].children = ch;
        }
    }

    /// 节点的真实路径（扫描时用的路径）
    pub fn path(&self, mut i: u32) -> String {
        let mut parts: Vec<&str> = Vec::new();
        while i != u32::MAX {
            let n = &self.nodes[i as usize];
            parts.push(&n.name);
            i = n.parent;
        }
        parts.reverse();
        let mut s = String::new();
        for (k, p) in parts.iter().enumerate() {
            if k > 0 && !s.ends_with('/') {
                s.push('/');
            }
            s.push_str(p);
        }
        s
    }

    /// 按真实路径找节点；路径被并进“零散小文件”时返回 None
    pub fn find(&self, path: &str) -> Option<u32> {
        let root = &self.nodes[0].name;
        if path == root {
            return Some(0);
        }
        let rest = path.strip_prefix(root.as_str())?;
        let rest = rest.strip_prefix('/').or(if root == "/" { Some(rest) } else { None })?;
        let mut cur = 0u32;
        for comp in rest.split('/').filter(|c| !c.is_empty()) {
            let mut next = None;
            for &c in &self.nodes[cur as usize].children {
                if self.nodes[c as usize].name == comp {
                    next = Some(c);
                    break;
                }
            }
            cur = next?;
        }
        Some(cur)
    }

    pub fn save(&self, path: &str) -> std::io::Result<()> {
        let tmp = format!("{}.tmp", path);
        {
            let mut w = BufWriter::with_capacity(1 << 20, std::fs::File::create(&tmp)?);
            w.write_all(b"DSKW0004")?;
            let m = &self.meta;
            ws(&mut w, &m.root)?;
            for v in [
                m.scanned_at as u64,
                m.duration_ms,
                m.files,
                m.dirs,
                m.errors,
                m.threads as u64,
                m.vol_total,
                m.vol_free,
                m.vol_used,
                m.partial as u64,
                m.fast_ms,
                m.slow_dirs,
                m.cache_hits,
                m.lost_shared,
                self.nodes.len() as u64,
            ] {
                w.write_all(&v.to_le_bytes())?;
            }
            for n in &self.nodes {
                w.write_all(&n.parent.to_le_bytes())?;
                ws(&mut w, &n.name)?;
                w.write_all(&[n.is_dir as u8])?;
                for v in [n.alloc, n.logical, n.files, n.mtime as u64, n.atime as u64, n.added as u64, n.shared, n.regain]
                {
                    w.write_all(&v.to_le_bytes())?;
                }
                w.write_all(&n.flags.to_le_bytes())?;
                w.write_all(&n.markers.to_le_bytes())?;
                w.write_all(&n.errs.to_le_bytes())?;
                w.write_all(&n.pend.to_le_bytes())?;
            }
            w.write_all(&(self.links.len() as u64).to_le_bytes())?;
            for l in &self.links {
                w.write_all(&l.bytes.to_le_bytes())?;
                w.write_all(&(l.nodes.len() as u32).to_le_bytes())?;
                for k in &l.nodes {
                    w.write_all(&k.to_le_bytes())?;
                }
            }
            w.flush()?;
        }
        std::fs::rename(&tmp, path)
    }

    pub fn load(path: &str) -> std::io::Result<Tree> {
        let mut r = BufReader::with_capacity(1 << 20, std::fs::File::open(path)?);
        let mut magic = [0u8; 8];
        r.read_exact(&mut magic)?;
        if &magic != b"DSKW0004" {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "缓存格式不对，需要重新扫描"));
        }
        let root = rs(&mut r)?;
        let mut h = [0u64; 15];
        for v in h.iter_mut() {
            *v = r64(&mut r)?;
        }
        let meta = Meta {
            root,
            scanned_at: h[0] as i64,
            duration_ms: h[1],
            files: h[2],
            dirs: h[3],
            errors: h[4],
            threads: h[5] as u32,
            vol_total: h[6],
            vol_free: h[7],
            vol_used: h[8],
            partial: h[9] != 0,
            fast_ms: h[10],
            slow_dirs: h[11],
            cache_hits: h[12],
            lost_shared: h[13],
        };
        let n = h[14] as usize;
        let mut nodes = Vec::with_capacity(n);
        for _ in 0..n {
            let parent = r32(&mut r)?;
            let name = rs(&mut r)?;
            let mut b = [0u8; 1];
            r.read_exact(&mut b)?;
            let alloc = r64(&mut r)?;
            let logical = r64(&mut r)?;
            let files = r64(&mut r)?;
            let mtime = r64(&mut r)? as i64;
            let atime = r64(&mut r)? as i64;
            let added = r64(&mut r)? as i64;
            let shared = r64(&mut r)?;
            let regain = r64(&mut r)?;
            let mut f = [0u8; 2];
            r.read_exact(&mut f)?;
            let markers = r32(&mut r)?;
            let errs = r32(&mut r)?;
            let pend = r32(&mut r)?;
            nodes.push(Node {
                parent,
                name,
                is_dir: b[0] != 0,
                alloc,
                logical,
                files,
                mtime,
                atime,
                added,
                flags: u16::from_le_bytes(f),
                markers,
                shared,
                regain,
                errs,
                pend,
                children: Vec::new(),
            });
        }
        let n_links = r64(&mut r)? as usize;
        let mut links = Vec::with_capacity(n_links.min(1 << 20));
        for _ in 0..n_links {
            let bytes = r64(&mut r)?;
            let k = r32(&mut r)? as usize;
            let mut ids = Vec::with_capacity(k.min(1 << 16));
            for _ in 0..k {
                let id = r32(&mut r)?;
                if id as usize >= nodes.len() {
                    return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "缓存损坏，需要重新扫描"));
                }
                ids.push(id);
            }
            links.push(Link { nodes: ids, bytes });
        }
        let mut t = Tree { nodes, links, meta };
        t.link();
        Ok(t)
    }
}

fn ws<W: Write>(w: &mut W, s: &str) -> std::io::Result<()> {
    w.write_all(&(s.len() as u32).to_le_bytes())?;
    w.write_all(s.as_bytes())
}
fn rs<R: Read>(r: &mut R) -> std::io::Result<String> {
    let n = r32(r)? as usize;
    let mut b = vec![0u8; n];
    r.read_exact(&mut b)?;
    Ok(String::from_utf8_lossy(&b).into_owned())
}
fn r32<R: Read>(r: &mut R) -> std::io::Result<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}
fn r64<R: Read>(r: &mut R) -> std::io::Result<u64> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b)?;
    Ok(u64::from_le_bytes(b))
}
