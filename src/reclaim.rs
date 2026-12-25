//! 每一条“删掉到底能腾出多少”。
//!
//! 账面大小不等于能腾出的空间：APFS 的克隆文件互相共用磁盘块，硬链接是一份内容的几个名字，
//! 只删其中一处，磁盘块还被别处占着，一个字节也不会回来。这里把扫描时找齐的共用组
//! （见 tree::Link）落到条目上：
//!   - 共用的各方都在同一条里：这条删掉就全腾出来，算进它的“能腾出”；
//!   - 分在几条里：记成“这几条要一起删才腾得出”，分别挂在各条上；
//!   - 没找齐各方的：一律按腾不出算。

use crate::classify::Item;
use crate::tree::Tree;
use std::collections::HashMap;

/// 这几条全都删掉，才会多腾出 `bytes`
pub struct Cross {
    pub items: Vec<u32>,
    pub bytes: u64,
}

/// 每个节点归哪一条管：往上找到的第一个条目。没有条目管的是 u32::MAX。
pub fn cover(t: &Tree, items: &[Item]) -> Vec<u32> {
    let mut cov = vec![u32::MAX; t.nodes.len()];
    for it in items {
        cov[it.node as usize] = it.id as u32;
    }
    // 上级节点的编号一定比下级小，顺着走一遍就传下去了
    for i in 1..t.nodes.len() {
        if cov[i] == u32::MAX {
            let p = t.nodes[i].parent;
            if p != u32::MAX {
                cov[i] = cov[p as usize];
            }
        }
    }
    cov
}

/// 给每一条填上：共用了多少、自己内部能找平多少、删掉能腾出多少、和哪几条绑在一起。
pub fn apply(items: &mut [Item], t: &Tree) -> Vec<Cross> {
    let cov = cover(t, items);
    let n_items = items.len();
    // 每条自己管的那部分里有多少是共用的。节点上的数是整棵子树的，
    // 减掉各子节点的，剩下的才是这个节点自己直接装着的。
    let mut shared = vec![0u64; n_items];
    for (i, n) in t.nodes.iter().enumerate() {
        let c = cov[i];
        if c == u32::MAX || n.shared == 0 {
            continue;
        }
        let below: u64 = n.children.iter().map(|&k| t.nodes[k as usize].shared).sum();
        shared[c as usize] += n.shared.saturating_sub(below);
    }
    let mut regain = vec![0u64; n_items];
    let mut cross: HashMap<Vec<u32>, u64> = HashMap::new();
    let mut set: Vec<u32> = Vec::new();
    for l in &t.links {
        set.clear();
        set.extend(l.nodes.iter().map(|&k| cov[k as usize]));
        if set.contains(&u32::MAX) {
            continue; // 有一方不归任何条目管，算不到谁头上
        }
        set.sort_unstable();
        set.dedup();
        if set.len() == 1 {
            regain[set[0] as usize] += l.bytes;
        } else if let Some(v) = cross.get_mut(&set) {
            *v += l.bytes;
        } else {
            cross.insert(set.clone(), l.bytes);
        }
    }
    let mut tied = vec![0u64; n_items];
    let mut with: Vec<HashMap<u32, u64>> = vec![HashMap::new(); n_items];
    for (ids, bytes) in &cross {
        for &a in ids {
            tied[a as usize] += bytes;
            for &b in ids {
                if a != b {
                    *with[a as usize].entry(b).or_default() += bytes;
                }
            }
        }
    }
    for it in items.iter_mut() {
        let i = it.id;
        it.shared = shared[i].min(it.size);
        it.regain = regain[i].min(it.shared);
        it.free = it.size - it.shared + it.regain;
        // 和别的条目绑在一起的不会超过自己共用的那部分
        it.tied = tied[i].min(it.shared - it.regain);
        let mut w: Vec<(usize, u64)> = with[i].iter().map(|(k, v)| (*k as usize, (*v).min(it.tied))).collect();
        w.sort_unstable_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        w.truncate(8);
        it.with = w;
    }
    let mut out: Vec<Cross> = cross.into_iter().map(|(items, bytes)| Cross { items, bytes }).collect();
    out.sort_unstable_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.items.cmp(&b.items)));
    out
}

/// 一批条目一起删能腾出多少：各条自己的，加上共用各方全在这批里的那些。
pub fn together(items: &[Item], cross: &[Cross], pick: impl Fn(&Item) -> bool) -> u64 {
    let own: u64 = items.iter().filter(|i| pick(i)).map(|i| i.free).sum();
    let extra: u64 = cross
        .iter()
        .filter(|c| c.items.iter().all(|&i| pick(&items[i as usize])))
        .map(|c| c.bytes)
        .sum();
    own + extra
}
