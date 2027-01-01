mod ai;
mod classify;
mod clean;
mod demo;
mod reclaim;
mod rules;
mod scan;
mod server;
mod signals;
mod tree;
mod util;

use std::sync::atomic::Ordering::*;
use std::sync::{Arc, Mutex, RwLock};

pub const DATA_ROOT: &str = "/System/Volumes/Data";
pub const MIN_FILE: u64 = 1 << 20; // 1 MB 以上的文件单独记
pub const PRUNE_MIN: u64 = 1 << 20; // 1 MB 以下的目录并进父目录

fn arg(args: &[String], key: &str) -> Option<String> {
    args.iter().position(|a| a == key).and_then(|i| args.get(i + 1).cloned())
}

/// 项目目录：二进制在 <项目>/target/release/ 下时就是 <项目>
fn project_dir() -> Option<std::path::PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let p = exe.parent()?.parent()?.parent()?;
    if p.join("Cargo.toml").exists() {
        Some(p.to_path_buf())
    } else {
        None
    }
}

fn sub_dir(env: &str, name: &str) -> String {
    let d = std::env::var(env).unwrap_or_else(|_| match project_dir() {
        Some(p) => p.join(name).to_string_lossy().into_owned(),
        None => format!("{}/.diskwise/{}", util::home(), name),
    });
    let _ = std::fs::create_dir_all(&d);
    d
}

pub fn data_dir() -> String {
    sub_dir("DISKWISE_DATA", "data")
}

pub fn config_dir() -> String {
    sub_dir("DISKWISE_CONFIG", "config")
}

/// 扫描并汇总成树。会阻塞到全部读完；快的部分先读完时，用 `on_partial` 交出一份临时结果。
pub fn run_scan(
    root: &str,
    threads: usize,
    prog: Arc<scan::Progress>,
    on_partial: &mut dyn FnMut(tree::Tree),
) -> Result<tree::Tree, String> {
    scan::never_materialize_cloud_files();
    let cache_path = format!("{}/dircache.bin", data_dir());
    let cache = scan::load_cache(&cache_path);
    let t0 = std::time::Instant::now();
    let mk_meta = |prog: &scan::Progress, partial: bool| {
        let (total, free, used) = util::volume_stats(root);
        tree::Meta {
            root: root.to_string(),
            scanned_at: util::now(),
            duration_ms: t0.elapsed().as_millis() as u64,
            threads: threads as u32,
            vol_total: total,
            vol_free: free,
            vol_used: used,
            dirs: prog.dirs.load(Relaxed),
            errors: 0,
            files: 0,
            partial,
            fast_ms: prog.fast_ms.load(Relaxed),
            slow_dirs: prog.slow_done.load(Relaxed),
            cache_hits: prog.cache_hits.load(Relaxed),
            lost_shared: 0,
        }
    };
    let p2 = prog.clone();
    let mut partial_cb = |res: scan::ScanResult| {
        let t = tree::build(res, PRUNE_MIN, mk_meta(&p2, true));
        on_partial(t);
    };
    let mut res = scan::scan(root, threads, MIN_FILE, cache, prog.clone(), &mut partial_cb)?;
    let entries = std::mem::take(&mut res.cache);
    if let Err(e) = scan::save_cache(&cache_path, &entries) {
        eprintln!("{}", trf!("写慢区缓存失败：{}", "Could not write the slow-zone cache: {}", e));
    }
    Ok(tree::build(res, PRUNE_MIN, mk_meta(&prog, false)))
}

/// 命令行里用：边扫边在终端打印进度
fn scan_with_progress(root: &str, threads: usize) -> Result<tree::Tree, String> {
    let prog = Arc::new(scan::Progress::default());
    let p2 = prog.clone();
    let printer = std::thread::spawn(move || {
        while p2.done.load(SeqCst) == 0 {
            std::thread::sleep(std::time::Duration::from_millis(200));
            let fast = p2.fast_ms.load(Relaxed);
            let tail = if fast > 0 {
                trf!(
                    "｜大部分 {:.0} 秒读完，受系统保护的应用数据还剩 {} 个目录",
                    " | most read in {:.0} s, {} protected app-data folders left",
                    fast as f64 / 1000.0,
                    p2.slow_left.load(Relaxed)
                )
            } else {
                String::new()
            };
            eprint!(
                "\r{} {}    ",
                trf!(
                    "扫描中：{} 个文件，{} 个目录，{}",
                    "Scanning: {} files, {} folders, {}",
                    p2.files.load(Relaxed),
                    p2.dirs.load(Relaxed),
                    util::human(p2.bytes.load(Relaxed))
                ),
                tail
            );
        }
        eprintln!();
    });
    let res = run_scan(root, threads, prog.clone(), &mut |_t| {});
    prog.done.store(1, SeqCst);
    let _ = printer.join();
    for s in prog.stuck.lock().unwrap().iter() {
        eprintln!("{}{}", if s.starts_with('[') { "" } else { tr!("卡住跳过：", "Hung, skipped: ") }, s);
    }
    if std::env::var("DISKWISE_DEBUG").is_ok() {
        eprintln!(
            "[自查] 单独问独占大小 {} 次，共 {:.1} 秒",
            prog.priv_calls.load(Relaxed),
            prog.priv_us.load(Relaxed) as f64 / 1e6
        );
    }
    let t = res?;
    eprintln!(
        "{}",
        trf!(
            "共 {:.1} 秒；{} 个文件，{} 个目录，{} 个目录读不了；受保护的应用数据：重读 {} 个目录，直接用缓存 {} 个",
            "{:.1} s in total; {} files, {} folders, {} folders unreadable; protected app data: {} folders re-read, {} reused from cache",
            t.meta.duration_ms as f64 / 1000.0,
            t.meta.files,
            t.meta.dirs,
            t.meta.errors,
            t.meta.slow_dirs,
            t.meta.cache_hits
        )
    );
    Ok(t)
}

/// 出结论（和网页用的是同一套），返回条目和“要一起删才腾得出”的分组
fn judge(t: &tree::Tree) -> (Vec<classify::Item>, Vec<reclaim::Cross>) {
    let cfg = classify::Config::load(&config_dir(), &util::home());
    let mut items = classify::Classifier::new(t, &cfg).run();
    let cross = reclaim::apply(&mut items, t);
    let now = util::now();
    classify::finalize(&mut items, now);
    ai::apply_saved(&data_dir(), &mut items);
    for it in items.iter_mut() {
        classify::score(it, now);
    }
    // 哪些不能在这里清理（和网页同一套判断）
    let ctx = clean::Ctx::new(&cfg, &data_dir(), &config_dir());
    for it in items.iter_mut() {
        it.lock = clean::lock_reason(it, t.nodes[it.node as usize].flags, &ctx);
        if it.lock.is_some() {
            it.ai_wanted = false;
        }
    }
    (items, cross)
}

/// 按“可删把握 × 能腾出”排好的候选（或者按大小排的全部）
fn ranked(items: &[classify::Item], by_size: bool) -> Vec<usize> {
    let mut order: Vec<usize> = (0..items.len()).filter(|i| by_size || items[*i].bucket <= classify::B_REVIEW).collect();
    order.sort_by(|a, b| {
        let k = |i: usize| if by_size { items[i].size as f64 } else { items[i].conf as f64 * items[i].free as f64 };
        k(*b).partial_cmp(&k(*a)).unwrap()
    });
    order
}

/// diskwise report --json：给脚本和别的工具用
fn print_json(t: &tree::Tree, items: &[classify::Item], cross: &[reclaim::Cross], vol: (u64, u64, u64), top: usize, by_size: bool) {
    let m = &t.meta;
    let (total, free, used) = vol;
    let root = &t.nodes[0];
    let buckets: Vec<serde_json::Value> = (0..7)
        .map(|b| {
            serde_json::json!({
                "id": b, "name": classify::bucket_name(b),
                "frees": reclaim::together(&items, &cross, |i| i.bucket as usize == b),
                "size": items.iter().filter(|i| i.bucket as usize == b).map(|i| i.size).sum::<u64>(),
                "count": items.iter().filter(|i| i.bucket as usize == b).count(),
            })
        })
        .collect();
    let list: Vec<serde_json::Value> = ranked(&items, by_size)
        .into_iter()
        .take(top)
        .map(|i| {
            let it = &items[i];
            serde_json::json!({
                "path": it.path, "frees": it.free, "size": it.size, "confidence": ((it.conf as f64) * 100.0).round() / 100.0,
                "bucket": it.bucket, "verdict": classify::bucket_name(it.bucket as usize), "category": rules::cat_name(it.v.cat),
                "what": it.v.what, "how": it.v.how, "why": it.reasons, "remainder": it.rest, "tied": it.tied, "locked": it.lock,
            })
        })
        .collect();
    let out = serde_json::json!({
        "volume": {"total": total, "used": used, "free": free},
        "scan": {"at": m.scanned_at, "seconds": m.duration_ms as f64 / 1000.0, "files": m.files, "folders": m.dirs, "unreadable_folders": m.errors},
        "listed_size": root.alloc, "real_size": root.free(), "untraceable_shared": m.lost_shared,
        "frees_safe_and_likely": reclaim::together(&items, &cross, |i| i.bucket <= classify::B_LIKELY),
        "buckets": buckets, "items": list,
    });
    println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
}

fn print_report(t: &tree::Tree, items: &[classify::Item], cross: &[reclaim::Cross], vol: (u64, u64, u64), top: usize) {
    let now = util::now();
    let m = &t.meta;
    let (total, free, used) = vol;
    println!("{}", trf!("磁盘：共 {}，已用 {}，可用 {}", "Disk: {} total, {} used, {} free", util::human(total), util::human(used), util::human(free)));
    println!(
        "{}",
        trf!(
            "扫描：{}（{}），{} 个文件，读到 {}",
            "Scan: {} ({}), {} files, {} read",
            util::date(m.scanned_at),
            util::ago(m.scanned_at, now),
            m.files,
            util::human(t.nodes[0].alloc)
        )
    );
    println!();
    let root = &t.nodes[0];
    if root.shared > 0 {
        println!(
            "{}{}",
            trf!(
                "共用：各目录账面合计 {}，去掉重复计的克隆和硬链接后约 {}",
                "Shared blocks: folder sizes add up to {}; counting clones and hard links once gives about {}",
                util::human(root.alloc),
                util::human(root.free())
            ),
            if m.lost_shared > 0 {
                trf!("（另有 {} 找不齐和谁共用，按腾不出算）", " (another {} could not be traced to its sharing partners and is counted as not freeable)", util::human(m.lost_shared))
            } else {
                String::new()
            }
        );
    }
    if std::env::var("DISKWISE_DEBUG").is_ok() {
        // 自查：按条目算的“全删能腾出”应该等于按目录树算的；条目账面加起来应该等于读到的总量
        let all = reclaim::together(&items, &cross, |_| true);
        let sizes: u64 = items.iter().map(|i| i.size).sum();
        let shared: u64 = items.iter().map(|i| i.shared).sum();
        eprintln!(
            "[自查] 树：账面 {} 共用 {} 找平 {} 能腾出 {}｜条目：账面 {} 共用 {} 全删能腾出 {}｜共用组 {} 个，跨条目 {} 组 {}，没找齐 {}",
            root.alloc, root.shared, root.regain, root.free(), sizes, shared, all,
            t.links.len(), cross.len(), cross.iter().map(|c| c.bytes).sum::<u64>(), m.lost_shared
        );
    }
    println!();
    let mut bs = [0u64; 7];
    let mut bc = [0usize; 7];
    for it in items {
        bs[it.bucket as usize] += it.size;
        bc[it.bucket as usize] += 1;
    }
    // 中文一个字占两格，按显示宽度补空格
    let pad = |s: &str, w: usize| {
        let width: usize = s.chars().map(|c| if c.is_ascii() { 1 } else { 2 }).sum();
        format!("{}{}", s, " ".repeat(w.saturating_sub(width)))
    };
    println!("  {} {:>10} {:>10}", pad(tr!("分组", "Verdict"), 18), tr!("能腾出", "Frees"), tr!("账面", "Size"));
    for b in 0..7 {
        let free = reclaim::together(&items, &cross, |i| i.bucket as usize == b);
        println!("  {} {:>10} {:>10}  {}", pad(classify::bucket_name(b), 18), util::human(free), util::human(bs[b]), if bc[b] == 1 { tr!("1 条", "1 item").to_string() } else { trf!("{} 条", "{} items", bc[b]) });
    }
    let ai_n = items.iter().filter(|i| i.ai_wanted).count();
    let ai_s: u64 = items.iter().filter(|i| i.ai_wanted).map(|i| i.size).sum();
    if ai_n == 1 {
        println!("  {}", trf!("其中规则说不准、等模型判断的：1 条，{}", "Of these, 1 item ({}) is unclear to the rules and waiting for a model", util::human(ai_s)));
    } else {
        println!("  {}", trf!("其中规则说不准、等模型判断的：{} 条，{}", "Of these, {} items ({}) are unclear to the rules and waiting for a model", ai_n, util::human(ai_s)));
    }
    println!();
    let by_size = std::env::args().any(|a| a == "--by-size");
    if by_size {
        println!("{}", trf!("按大小排的前 {} 条（能腾出 / 账面 / 把握）：", "Top {} by size (frees / size / confidence):", top));
    } else {
        println!("{}", trf!("按“可删把握 × 能腾出”排的前 {} 条（能腾出 / 账面 / 把握）：", "Top {} by “confidence × space freed” (frees / size / confidence):", top));
    }
    let home = util::home();
    for &i in ranked(&items, by_size).iter().take(top) {
        let it = &items[i];
        // 个人目录写成 ~，一行能短不少
        let path = match it.path.strip_prefix(&home) {
            Some(rest) if rest.starts_with('/') => format!("~{}", rest),
            _ => it.path.clone(),
        };
        println!(
            "  {:>9} {:>9}  {:>3.0}%  {} {} {}{}",
            util::human(it.free),
            util::human(it.size),
            it.conf * 100.0,
            pad(classify::bucket_name(it.bucket as usize), 18),
            pad(rules::cat_name(it.v.cat), 16),
            path,
            if it.rest { tr!("（其余内容）", " (remainder)") } else { "" }
        );
    }
    println!();
    println!("{}", tr!("要清理：运行 diskwise 打开网页，勾选后移到废纸篓（随时可以撤销）。", "To clean: run diskwise to open the page, tick items and move them to the Trash (you can undo at any time)."));
}

fn new_server(root: &str, threads: usize, demo: Option<server::DemoVol>) -> Arc<server::Server> {
    Arc::new(server::Server {
        app: RwLock::new(None),
        version: Default::default(),
        stage: Mutex::new(String::new()),
        scan_prog: Mutex::new(None),
        scanning: Default::default(),
        dup_prog: Arc::new(Default::default()),
        git: Mutex::new(if demo.is_some() { demo::git() } else { Default::default() }),
        root: root.to_string(),
        threads,
        data_dir: data_dir(),
        config_dir: config_dir(),
        web_dir: project_dir().map(|p| p.join("web").to_string_lossy().into_owned()),
        ai_run: Mutex::new(Default::default()),
        gen: Default::default(),
        cleaning: Default::default(),
        batches: Mutex::new(if demo.is_some() { Vec::new() } else { clean::load_all(&data_dir()) }),
        demo,
    })
}

fn usage_text() -> String {
    let mut out = format!("{}\n\n", tr!("diskwise —— 看清磁盘被什么占了、删掉到底能腾出多少，删错了能放回", "diskwise: see what fills your disk, what deleting really frees, and undo if you were wrong"));
    for (cmd, zh, en) in [
        ("diskwise", "打开本地网页（没有扫描结果就先扫一遍）", "open the local page (scans first if there is no result yet)"),
        ("diskwise serve [--port N] [--no-open] [--rescan]", "同上，可以指定端口", "same, with options"),
        ("diskwise scan", "重新扫描，并在终端打印摘要", "rescan and print a summary in the terminal"),
        ("diskwise report [--top N] [--by-size] [--json]", "用上次的扫描结果打印摘要", "print a summary from the last scan"),
        ("diskwise history", "清理记录（撤销清单）", "cleanup history (the undo journal)"),
        ("diskwise undo <id|last>", "把一批还在废纸篓里的东西放回原处", "put a batch that is still in the Trash back"),
        ("diskwise demo [--port N] [--report [--json]]", "用一块编出来的盘看看长什么样，不读也不动你的磁盘", "try it on a made-up disk; nothing on your disk is read or touched"),
        ("diskwise --help | --version", "打印这段说明 / 版本号", "print this text / the version"),
    ] {
        out.push_str(&format!("  {}\n      {}\n", cmd, tr!(zh, en)));
    }
    out.push_str(&format!("\n{}\n", tr!("通用参数：--root 路径（默认整个数据卷）  --threads N  --lang zh|en", "Common options: --root PATH (default: the whole data volume)  --threads N  --lang zh|en")));
    out
}

/// 不认识的参数。写错的参数要当场指出来：要是当成“没带参数”，就会去扫整块盘、打开浏览器。
fn unknown_flag(rest: &[String]) -> Option<&String> {
    const TAKES_VALUE: &[&str] = &["--port", "--root", "--threads", "--lang", "--top"];
    const SWITCHES: &[&str] = &["--no-open", "--rescan", "--by-size", "--json", "--report"];
    let mut i = 0;
    while i < rest.len() {
        let a = rest[i].as_str();
        if TAKES_VALUE.contains(&a) {
            i += 2; // 后面跟着的是它的值
            continue;
        }
        if a.starts_with('-') && a.len() > 1 && !SWITCHES.contains(&a) {
            return Some(&rest[i]);
        }
        i += 1;
    }
    None
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    util::init_lang(&config_dir());
    if let Some(l) = arg(&args, "--lang") {
        util::set_lang(&l);
    }
    let rest = args.get(1..).unwrap_or(&[]);
    let first = rest.first().map(|s| s.as_str());
    if first == Some("help") || rest.iter().any(|a| a == "--help" || a == "-h") {
        print!("{}", usage_text());
        return;
    }
    if first == Some("version") || rest.iter().any(|a| a == "--version" || a == "-V") {
        println!("diskwise {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    if let Some(bad) = unknown_flag(rest) {
        eprintln!("{}\n", trf!("不认识的参数：{}", "Unknown option: {}", bad));
        eprint!("{}", usage_text());
        std::process::exit(2);
    }
    let cmd = first.filter(|c| !c.starts_with('-')).unwrap_or("serve");
    let threads = arg(&args, "--threads")
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| std::thread::available_parallelism().map(|n| n.get()).unwrap_or(8));
    let root = arg(&args, "--root").unwrap_or_else(|| DATA_ROOT.to_string());
    let cache = format!("{}/scan.bin", data_dir());
    let port = arg(&args, "--port").and_then(|s| s.parse().ok()).unwrap_or(7321);
    let open = !args.iter().any(|a| a == "--no-open");
    match cmd {
        "scan" => {
            let t = match scan_with_progress(&root, threads) {
                Ok(t) => t,
                Err(e) => {
                    eprintln!("{}", e);
                    std::process::exit(1);
                }
            };
            if let Err(e) = t.save(&cache) {
                eprintln!("{}", trf!("写缓存失败：{}", "Could not write the cache: {}", e));
            }
            println!();
            let (items, cross) = judge(&t);
            print_report(&t, &items, &cross, util::volume_stats(&t.meta.root), 20);
        }
        "report" => match tree::Tree::load(&cache) {
            Ok(t) => {
                let top = arg(&args, "--top").and_then(|s| s.parse().ok()).unwrap_or(40);
                let (items, cross) = judge(&t);
                let vol = util::volume_stats(&t.meta.root);
                if args.iter().any(|a| a == "--json") {
                    print_json(&t, &items, &cross, vol, top, args.iter().any(|a| a == "--by-size"));
                } else {
                    print_report(&t, &items, &cross, vol, top);
                }
            }
            Err(e) => {
                eprintln!("{}", trf!("读不到扫描结果（{}）。先运行：diskwise scan", "No scan result found ({}). Run: diskwise scan", e));
                std::process::exit(1);
            }
        },
        "history" => clean::cli_history(&data_dir()),
        "undo" => {
            let which = args.get(2).cloned().unwrap_or_else(|| "last".into());
            if !clean::cli_undo(&data_dir(), &which) {
                std::process::exit(1);
            }
        }
        "demo" => {
            // 一块编出来的盘：假的个人目录，清单和配置放在临时目录里，不读也不动真实磁盘
            util::set_home(demo::HOME);
            let tmp = std::env::temp_dir().join("diskwise-demo");
            let (dd, cd) = (tmp.join("data"), tmp.join("config"));
            let _ = std::fs::create_dir_all(&dd);
            let _ = std::fs::create_dir_all(&cd);
            let _ = std::fs::write(cd.join("protect.txt"), tr!(demo::PROTECT_ZH, demo::PROTECT_EN));
            std::env::set_var("DISKWISE_DATA", &dd);
            std::env::set_var("DISKWISE_CONFIG", &cd);
            let t = demo::tree(util::now());
            let dups = demo::dups(&t);
            let s = new_server(DATA_ROOT, threads, Some(demo::vol(&t)));
            server::rebuild(&s, Arc::new(t), Arc::new(dups));
            if args.iter().any(|a| a == "--report") {
                // 终端版：和网页用同一份结论
                let a = s.app.read().unwrap().clone().unwrap();
                let top = arg(&args, "--top").and_then(|s| s.parse().ok()).unwrap_or(14);
                let vol = server::vol_stats(&s, DATA_ROOT);
                if args.iter().any(|a| a == "--json") {
                    print_json(&a.tree, &a.items, &a.cross, vol, top, args.iter().any(|a| a == "--by-size"));
                } else {
                    print_report(&a.tree, &a.items, &a.cross, vol, top);
                }
                return;
            }
            println!("{}", tr!("演示模式：下面看到的磁盘是编出来的，清理也只是演示，不会动任何文件。", "Demo mode: the disk shown is made up and cleaning is simulated; no file is touched."));
            server::serve(s, port, open);
        }
        "serve" => {
            let s = new_server(&root, threads, None);
            // 读上次的结果要一两秒，放到后台，页面先能打开
            let rescan = args.iter().any(|a| a == "--rescan");
            let (s2, root2, cache2) = (s.clone(), root.clone(), cache.clone());
            std::thread::spawn(move || match tree::Tree::load(&cache2) {
                Ok(t) if t.meta.root == root2 && !rescan => {
                    server::rebuild(&s2, Arc::new(t), Arc::new(Vec::new()));
                    server::enrich(s2.clone());
                }
                _ => server::start_scan(s2.clone()),
            });
            server::serve(s, port, open);
        }
        other => {
            eprintln!("{}\n", trf!("不认识的命令：{}", "Unknown command: {}", other));
            eprint!("{}", usage_text());
            std::process::exit(2);
        }
    }
}
