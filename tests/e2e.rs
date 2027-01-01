//! 端到端测试：造一棵假的个人目录，让编出来的二进制去扫描、清理、放回、彻底删除。
//!
//! 每个测试都在自己的临时目录里跑：个人目录、数据目录、配置目录、废纸篓全部指到沙盒里，
//! 不读也不动真实的个人目录和废纸篓。

use serde_json::Value;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant, SystemTime};

const MIB: u64 = 1 << 20;
const BIN: &str = env!("CARGO_BIN_EXE_diskwise");

// ---------------- 沙盒 ----------------

struct Sandbox {
    dir: PathBuf,
    root: PathBuf,
    home: PathBuf,
    data: PathBuf,
    config: PathBuf,
    trash: PathBuf,
}

impl Sandbox {
    fn new(tag: &str) -> Sandbox {
        let nanos = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_nanos();
        // 路径里不能有符号链接（/var -> /private/var），先展开
        let base = std::env::temp_dir().canonicalize().unwrap();
        let dir = base.join(format!("diskwise-e2e-{}-{}-{}", tag, std::process::id(), nanos));
        let root = dir.join("root");
        let home = root.join("Users/alex");
        let s = Sandbox { data: dir.join("data"), config: dir.join("config"), trash: home.join(".Trash"), dir, root, home };
        for d in [&s.data, &s.config, &s.trash] {
            std::fs::create_dir_all(d).unwrap();
        }
        s
    }

    /// 带上全部沙盒环境变量的 diskwise。任何一次调用都必须从这里出，才不会碰到真实的数据。
    fn cmd(&self) -> Command {
        let mut c = Command::new(BIN);
        c.env("HOME", &self.home)
            .env("DISKWISE_DATA", &self.data)
            .env("DISKWISE_CONFIG", &self.config)
            .env("DISKWISE_TRASH", &self.trash)
            .env("DISKWISE_LANG", "en")
            .stdin(Stdio::null());
        c
    }

    fn run(&self, args: &[&str]) -> Output {
        self.cmd().args(args).output().unwrap()
    }

    /// 应该答完就退出的调用（--help、写错的参数）。万一它没退出、反而启动了服务，
    /// 也只会扫沙盒、不开浏览器，10 秒后被杀掉，测试失败。
    fn run_quick(&self, args: &[&str]) -> Output {
        let mut child = self
            .cmd()
            .args(args)
            .args(["--no-open", "--root"])
            .arg(&self.root)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let t0 = Instant::now();
        loop {
            if child.try_wait().unwrap().is_some() {
                return child.wait_with_output().unwrap();
            }
            if t0.elapsed() > Duration::from_secs(10) {
                let _ = child.kill();
                let _ = child.wait();
                panic!("`diskwise {}` did not exit", args.join(" "));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn p(&self, rel: &str) -> PathBuf {
        self.home.join(rel)
    }

    /// 写一个 `mib` MiB 的文件，内容是伪随机的（每个文件不一样，不会被当成重复文件）
    fn file(&self, rel: &str, mib: u64) {
        let path = self.p(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        for b in rel.bytes() {
            x = (x ^ b as u64).wrapping_mul(0x0100_0000_01B3);
        }
        let mut buf = vec![0u8; MIB as usize];
        let mut f = std::fs::File::create(&path).unwrap();
        for _ in 0..mib {
            for chunk in buf.chunks_exact_mut(8) {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                chunk.copy_from_slice(&x.to_le_bytes());
            }
            f.write_all(&buf).unwrap();
        }
        f.sync_all().unwrap();
    }

    fn text(&self, rel: &str, content: &str) {
        let path = self.p(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    /// APFS 克隆：两个文件共用同一批磁盘块
    fn clone_file(&self, from: &str, to: &str) {
        let (a, b) = (self.p(from), self.p(to));
        std::fs::create_dir_all(b.parent().unwrap()).unwrap();
        let ca = std::ffi::CString::new(a.to_str().unwrap()).unwrap();
        let cb = std::ffi::CString::new(b.to_str().unwrap()).unwrap();
        let rc = unsafe { libc::clonefile(ca.as_ptr(), cb.as_ptr(), 0) };
        assert_eq!(rc, 0, "clonefile failed: {}", std::io::Error::last_os_error());
    }

    fn hard_link(&self, from: &str, to: &str) {
        let b = self.p(to);
        std::fs::create_dir_all(b.parent().unwrap()).unwrap();
        std::fs::hard_link(self.p(from), b).unwrap();
    }

    /// 把整棵树的修改时间拨到 40 天前：像放了一阵的旧东西，也不会被当成“扫描之后改过”
    fn backdate(&self) {
        fn walk(p: &Path, t: SystemTime) {
            if p.is_dir() {
                for e in std::fs::read_dir(p).unwrap().flatten() {
                    walk(&e.path(), t);
                }
            }
            std::fs::File::open(p).unwrap().set_modified(t).unwrap();
        }
        walk(&self.root, SystemTime::now() - Duration::from_secs(40 * 86400));
    }

    fn exists(&self, rel: &str) -> bool {
        std::fs::symlink_metadata(self.p(rel)).is_ok()
    }

    fn ino(&self, rel: &str) -> u64 {
        std::fs::symlink_metadata(self.p(rel)).unwrap().ino()
    }

    fn trash_names(&self) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(&self.trash).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        v.sort();
        v
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

/// 按路径结尾找条目（“其余内容”那种合计行不算）
fn find<'a>(items: &'a [Value], suffix: &str) -> &'a Value {
    items
        .iter()
        .find(|i| i["path"].as_str().map_or(false, |p| p.ends_with(suffix)) && i["rest"] != true && i["remainder"] != true)
        .unwrap_or_else(|| panic!("no item ends with {suffix}; have: {:?}", items.iter().map(|i| i["path"].clone()).collect::<Vec<_>>()))
}

fn has(items: &[Value], part: &str) -> bool {
    items.iter().any(|i| i["path"].as_str().map_or(false, |p| p.contains(part)))
}

// ---------------- 本地网页服务 ----------------

struct Srv {
    child: Child,
    port: u16,
}

impl Drop for Srv {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Srv {
    fn start(sb: &Sandbox) -> Srv {
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let child = sb
            .cmd()
            .args(["serve", "--no-open", "--port", &port.to_string(), "--root", sb.root.to_str().unwrap()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let s = Srv { child, port };
        s.wait_settled();
        s
    }

    /// 发一个请求，返回（状态码，正文）。连不上返回 None。
    fn request(&self, method: &str, path: &str, host: &str, ours: bool) -> Option<(u16, String)> {
        let mut st = TcpStream::connect(("127.0.0.1", self.port)).ok()?;
        st.set_read_timeout(Some(Duration::from_secs(120))).ok()?;
        let extra = if ours { "X-Diskwise: 1\r\n" } else { "" };
        write!(st, "{method} {path} HTTP/1.1\r\nHost: {host}\r\n{extra}Connection: close\r\n\r\n").ok()?;
        let mut raw = Vec::new();
        st.read_to_end(&mut raw).ok()?;
        let text = String::from_utf8_lossy(&raw).into_owned();
        let code = text.split(' ').nth(1)?.parse().ok()?;
        let body = text.split_once("\r\n\r\n").map(|x| x.1.to_string()).unwrap_or_default();
        Some((code, body))
    }

    fn get(&self, path: &str) -> Value {
        let (code, body) = self.request("GET", path, "127.0.0.1", false).expect("server not reachable");
        assert_eq!(code, 200, "GET {path}: {body}");
        serde_json::from_str(&body).unwrap_or_else(|e| panic!("GET {path}: not JSON ({e}): {body}"))
    }

    fn post(&self, path: &str) -> Value {
        let (code, body) = self.request("POST", path, "127.0.0.1", true).expect("server not reachable");
        assert_eq!(code, 200, "POST {path}: {body}");
        serde_json::from_str(&body).unwrap_or_else(|e| panic!("POST {path}: not JSON ({e}): {body}"))
    }

    /// 等扫描和后台的补充信息都做完（做完时结果会整个换一遍）
    fn wait_settled(&self) {
        let t0 = Instant::now();
        let mut calm = 0;
        while t0.elapsed() < Duration::from_secs(120) {
            let st = self.request("GET", "/api/status", "127.0.0.1", false).and_then(|(_, b)| serde_json::from_str::<Value>(&b).ok());
            let ok = st.map_or(false, |s| s["ready"] == true && s["scanning"] == false && s["stage"] == "");
            calm = if ok { calm + 1 } else { 0 };
            if calm >= 4 {
                return;
            }
            std::thread::sleep(Duration::from_millis(150));
        }
        panic!("server did not become ready in time");
    }

    fn items(&self) -> Vec<Value> {
        self.get("/api/items")["items"].as_array().unwrap().clone()
    }

    /// 按路径结尾挑条目，带上当前的结果版本号去调清理接口。
    /// 版本号先取、条目后取：中间结果换过的话版本号就旧了，服务端会拒绝，这里重来。
    fn with_ids(&self, suffixes: &[&str], call: impl Fn(&str, u64) -> Value) -> Value {
        let mut last = Value::Null;
        for _ in 0..60 {
            let gen = self.get("/api/status")["gen"].as_u64().unwrap();
            let items = self.items();
            let ids: Vec<String> = suffixes.iter().map(|s| find(&items, s)["id"].to_string()).collect();
            last = call(&ids.join(","), gen);
            if last["ok"] == true {
                return last;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        panic!("request kept failing: {last}");
    }

    fn plan(&self, suffixes: &[&str]) -> Value {
        self.with_ids(suffixes, |ids, gen| self.get(&format!("/api/clean/plan?ids={ids}&gen={gen}")))
    }

    fn clean(&self, suffixes: &[&str]) -> Value {
        self.with_ids(suffixes, |ids, gen| self.post(&format!("/api/clean?ids={ids}&gen={gen}")))
    }
}

// ---------------- 测试 ----------------

/// 克隆和硬链接：账面大小重复计了共用的磁盘块，“能腾出”不能重复计
#[test]
fn scan_counts_shared_blocks_once() {
    let sb = Sandbox::new("scan");
    // 普通缓存：没有共用，账面多大就能腾出多大
    for i in 1..=3 {
        sb.file(&format!("Library/Caches/com.example.browser/Cache_Data/f{i}.bin"), 8);
    }
    // 包管理器的缓存，被一个虚拟环境克隆走了：两处账面各 24 MiB，磁盘上只有一份
    sb.file(".cache/uv/archive-v0/torch/libtorch.dylib", 24);
    sb.text("projects/ml/.venv/pyvenv.cfg", "home = /usr/bin\n");
    sb.text("projects/ml/train.py", "import torch\n");
    sb.clone_file(".cache/uv/archive-v0/torch/libtorch.dylib", "projects/ml/.venv/lib/libtorch.dylib");
    sb.file("projects/ml/.venv/lib/other.so", 6);
    // 同一个目录里的两个硬链接：一份内容两个名字，整个目录删掉就能腾出来
    sb.file("Library/Developer/Xcode/DerivedData/App-abcdef/Build/big.o", 20);
    sb.hard_link("Library/Developer/Xcode/DerivedData/App-abcdef/Build/big.o", "Library/Developer/Xcode/DerivedData/App-abcdef/Index/big.o");
    sb.backdate();

    let root = sb.root.to_str().unwrap();
    let scan = sb.run(&["scan", "--root", root]);
    assert!(scan.status.success(), "scan failed: {}", stderr(&scan));
    assert!(stdout(&scan).contains("Shared blocks"), "the summary should mention shared blocks:\n{}", stdout(&scan));

    let out = sb.run(&["report", "--json", "--by-size", "--top", "100"]);
    assert!(out.status.success(), "report failed: {}", stderr(&out));
    let d: Value = serde_json::from_str(&stdout(&out)).expect("report --json should print JSON");
    let items = d["items"].as_array().unwrap();

    let cache = find(items, "/Library/Caches/com.example.browser");
    assert_eq!(cache["size"], 24 * MIB);
    assert_eq!(cache["frees"], 24 * MIB);
    assert_eq!(cache["tied"], 0);

    // 只删缓存：磁盘块还被虚拟环境占着，一个字节也腾不出来
    let uv = find(items, "/.cache/uv");
    assert_eq!(uv["size"], 24 * MIB);
    assert_eq!(uv["frees"], 0);
    assert_eq!(uv["tied"], 24 * MIB);

    // 只删虚拟环境：腾出的只有它自己独占的那 6 MiB
    let venv = find(items, "/projects/ml/.venv");
    assert_eq!(venv["size"].as_u64().unwrap() / MIB, 30);
    assert_eq!(venv["frees"].as_u64().unwrap() / MIB, 6);
    assert_eq!(venv["tied"], 24 * MIB);

    // 硬链接只记一次账，而且两个名字都在这个目录里，所以全都能腾出来
    let derived = find(items, "/DerivedData/App-abcdef");
    assert_eq!(derived["size"], 20 * MIB);
    assert_eq!(derived["frees"], 20 * MIB);

    // 整棵树：账面比实际多出来的，正好是被克隆重复计的那 24 MiB
    let (listed, real) = (d["listed_size"].as_u64().unwrap(), d["real_size"].as_u64().unwrap());
    assert_eq!(listed - real, 24 * MIB);
    assert_eq!(d["untraceable_shared"], 0);
    for b in d["buckets"].as_array().unwrap() {
        assert!(b["frees"].as_u64() <= b["size"].as_u64(), "a group cannot free more than it holds: {b}");
    }

    // 第一次运行会写出默认的保护名单，里面只有人人都有的目录
    let protect = std::fs::read_to_string(sb.config.join("protect.txt")).unwrap();
    assert!(protect.contains("~/.ssh") && protect.contains("~/.gnupg"), "{protect}");

    // 没有 --root 的命令用的是上次的扫描结果；文字版也要能出
    let text = sb.run(&["report", "--top", "5"]);
    assert!(text.status.success());
    assert!(stdout(&text).contains("Safe to delete"));
}

/// 清理一整圈：移到废纸篓、写撤销清单、放回、彻底删除；不该动的一样都不动
#[test]
fn clean_undo_and_purge_round_trip() {
    let sb = Sandbox::new("clean");
    for i in 1..=3 {
        sb.file(&format!("Library/Caches/com.example.browser/Cache_Data/f{i}.bin"), 8);
    }
    sb.file("Downloads/installer.dmg", 97);
    sb.file(".cache/uv/archive-v0/torch/libtorch.dylib", 24);
    sb.text("projects/ml/.venv/pyvenv.cfg", "home = /usr/bin\n");
    sb.clone_file(".cache/uv/archive-v0/torch/libtorch.dylib", "projects/ml/.venv/lib/libtorch.dylib");
    sb.file("projects/ml/.venv/lib/other.so", 6);
    // 不该动的三样：云盘同步目录、保护名单里的目录、密钥
    sb.file("Library/Mobile Documents/com~apple~CloudDocs/big.bin", 97);
    sb.file("keep/thesis.bin", 97);
    sb.text(".ssh/id_ed25519", "not a real key\n");
    std::fs::write(sb.config.join("protect.txt"), "# test\n~/keep\n~/.ssh\n").unwrap();
    // 废纸篓里本来就有用户自己的东西
    std::fs::write(sb.trash.join("users-own.txt"), "mine").unwrap();
    sb.backdate();

    let cache_ino = sb.ino("Library/Caches/com.example.browser");
    let dmg_ino = sb.ino("Downloads/installer.dmg");
    let srv = Srv::start(&sb);

    // --- 页面能打开；别的网站发来的请求、没带自定义头的修改请求一律拒绝 ---
    let (code, body) = srv.request("GET", "/", "127.0.0.1", false).unwrap();
    assert_eq!(code, 200);
    assert!(body.to_lowercase().contains("<!doctype html"));
    assert_eq!(srv.request("GET", "/api/summary", "evil.example", false).unwrap().0, 403);
    assert_eq!(srv.request("POST", "/api/clean?ids=0&gen=0", "127.0.0.1", false).unwrap().0, 403);

    // --- 条目和锁 ---
    let items = srv.items();
    assert!(find(&items, "/Library/Caches/com.example.browser")["lock"].is_null());
    assert!(find(&items, "/Downloads/installer.dmg")["lock"].is_null());
    assert!(find(&items, "/com~apple~CloudDocs/big.bin")["lock"].is_string(), "cloud-synced files must be locked");
    let keep = find(&items, "/keep");
    assert_eq!(keep["bucket"], 4);
    assert!(keep["lock"].is_string(), "protected folders must be locked");
    assert!(!has(&items, "/.ssh"), "keys are never listed");

    // --- 预计能腾出多少：共用磁盘块的要一起删才算数 ---
    let alone = srv.plan(&["/.cache/uv"]);
    assert_eq!(alone["free"], 0);
    assert_eq!(alone["tied_out"], 24 * MIB);
    assert_eq!(alone["partners"], 1);
    let both = srv.plan(&["/.cache/uv", "/projects/ml/.venv"]);
    assert_eq!(both["free"].as_u64().unwrap() / MIB, 30);
    assert_eq!(both["book"].as_u64().unwrap() / MIB, 54);
    assert_eq!(both["tied_out"], 0);
    let locked = srv.plan(&["/com~apple~CloudDocs/big.bin", "/keep"]);
    assert_eq!(locked["count"], 0);
    assert_eq!(locked["locked"], 2);

    // --- 清理：两条能动的移进废纸篓，两条锁着的原样留下并说明原因 ---
    let r = srv.clean(&["/Library/Caches/com.example.browser", "/Downloads/installer.dmg", "/com~apple~CloudDocs/big.bin", "/keep"]);
    assert_eq!(r["moved"], 2, "{r}");
    let batch = &r["batch"];
    let id = batch["id"].as_str().unwrap().to_string();
    let entries = batch["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 2);
    for e in entries {
        assert_eq!(e["status"], "trashed");
        let trash = PathBuf::from(e["trash"].as_str().unwrap());
        assert_eq!(trash.parent().unwrap(), sb.trash, "items go straight into the Trash");
        assert!(std::fs::symlink_metadata(e["original"].as_str().unwrap()).is_err(), "the original is gone");
        // 是挪过去的，不是拷过去再删：还是同一个 inode
        assert_eq!(std::fs::symlink_metadata(&trash).unwrap().ino(), e["ino"].as_u64().unwrap());
    }
    let skipped = batch["skipped"].as_array().unwrap();
    assert_eq!(skipped.len(), 2);
    assert!(skipped.iter().all(|s| !s["reason"].as_str().unwrap().is_empty()));
    assert!(sb.exists("Library/Mobile Documents/com~apple~CloudDocs/big.bin"));
    assert!(sb.exists("keep/thesis.bin"));
    assert!(sb.exists(".ssh/id_ed25519"));
    assert!(sb.data.join("cleanups").join(format!("{id}.json")).exists(), "the undo journal is on disk");
    let items = srv.items();
    assert_eq!(find(&items, "/Library/Caches/com.example.browser")["gone"], 1);
    assert_eq!(find(&items, "/Downloads/installer.dmg")["gone"], 1);

    // --- 命令行能看到这一批 ---
    let hist = stdout(&sb.run(&["history"]));
    assert!(hist.contains(&id) && hist.contains("installer.dmg") && hist.contains("2 moved"), "{hist}");

    // --- 单条放回（网页）---
    let k = entries.iter().position(|e| e["display"].as_str().unwrap().ends_with("installer.dmg")).unwrap();
    let u = srv.post(&format!("/api/clean/undo?batch={id}&entry={k}"));
    assert_eq!(u["restored"], 1, "{u}");
    assert_eq!(u["problems"].as_array().unwrap().len(), 0);
    assert_eq!(sb.ino("Downloads/installer.dmg"), dmg_ino, "the very same file is back");
    assert!(!sb.exists("Library/Caches/com.example.browser"), "the other entry stays in the Trash");

    // --- 整批放回（命令行，网页服务还开着）---
    let undo = sb.run(&["undo", "last"]);
    assert!(undo.status.success(), "{}", stdout(&undo));
    assert_eq!(sb.ino("Library/Caches/com.example.browser"), cache_ino);
    for i in 1..=3 {
        assert!(sb.exists(&format!("Library/Caches/com.example.browser/Cache_Data/f{i}.bin")));
    }
    assert_eq!(sb.trash_names(), ["users-own.txt"], "only the user's own item is left in the Trash");
    assert!(!sb.run(&["undo", "last"]).status.success(), "nothing is left to put back");
    assert!(!sb.run(&["undo", "no-such-batch"]).status.success());
    // 网页那边要跟上命令行做的事
    let h = srv.get("/api/clean/history");
    assert_eq!(h["batches"][0]["n_restored"], 2);
    assert_eq!(h["batches"][0]["n_trashed"], 0);
    let items = srv.items();
    assert_eq!(find(&items, "/Library/Caches/com.example.browser")["gone"], 0);
    assert_eq!(find(&items, "/Downloads/installer.dmg")["gone"], 0);

    // --- 再清理一次，然后彻底删除：只删 diskwise 自己移进去的那一个 ---
    let r2 = srv.clean(&["/Downloads/installer.dmg"]);
    assert_eq!(r2["moved"], 1, "{r2}");
    let id2 = r2["batch"]["id"].as_str().unwrap().to_string();
    assert_ne!(id, id2);
    assert_eq!(sb.trash_names(), ["installer.dmg", "users-own.txt"]);
    let p = srv.post(&format!("/api/clean/purge?batch={id2}"));
    assert_eq!(p["purged"], 1, "{p}");
    assert_eq!(p["problems"].as_array().unwrap().len(), 0);
    assert_eq!(p["batch"]["n_purged"], 1);
    assert_eq!(p["batch"]["expected"], 97 * MIB);
    assert!(p["batch"]["freed"].is_i64(), "the freed space is measured, not assumed");
    assert!(!sb.exists("Downloads/installer.dmg"));
    assert_eq!(sb.trash_names(), ["users-own.txt"], "the user's own item in the Trash is never deleted");
    assert_eq!(std::fs::read_to_string(sb.trash.join("users-own.txt")).unwrap(), "mine");
    // 彻底删掉的放不回来，也不会假装放回
    let u2 = srv.post(&format!("/api/clean/undo?batch={id2}"));
    assert_eq!(u2["restored"], 0);
    assert_eq!(find(&srv.items(), "/Downloads/installer.dmg")["gone"], 2);
}

/// 演示数据是固定的：结论和“能腾出”的数算错了，这里会变
#[test]
fn demo_report_is_stable() {
    let sb = Sandbox::new("demo");
    let out = sb.run(&["demo", "--report", "--json", "--by-size", "--top", "500"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let d: Value = serde_json::from_str(&stdout(&out)).expect("demo --report --json should print JSON");
    const GB: u64 = 1_000_000_000;
    assert_eq!(d["volume"]["total"], 494_380_000_000u64);
    assert_eq!(d["listed_size"].as_u64().unwrap() - d["real_size"].as_u64().unwrap(), 11_600_000_000);

    let buckets = d["buckets"].as_array().unwrap();
    let names: Vec<&str> = buckets.iter().map(|b| b["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["Safe to delete", "Probably unused", "Needs your review", "Keep", "Protected", "System", "Scattered"]);
    // 可放心删：账面 82.27 GB，真能腾出的只有 72.37 GB
    assert_eq!(buckets[0]["size"], 82_270_000_000u64);
    assert_eq!(buckets[0]["frees"], 72_370_000_000u64);
    assert_eq!(buckets[0]["count"], 23);
    assert_eq!(d["frees_safe_and_likely"], 133_870_000_000u64);
    // 各组的账面加起来不会超过读到的总量；没进任何一条的只有各目录里不到 100 MB 的零头
    let sum: u64 = buckets.iter().map(|b| b["size"].as_u64().unwrap()).sum();
    let listed = d["listed_size"].as_u64().unwrap();
    assert!(sum <= listed && listed - sum < listed / 1000, "items should cover the scan: {sum} of {listed}");

    let items = d["items"].as_array().unwrap();
    let uv = find(items, "/.cache/uv");
    assert_eq!(uv["size"], 126 * GB / 10);
    assert_eq!(uv["frees"], 27 * GB / 10);
    assert_eq!(uv["tied"], 99 * GB / 10);
    assert!(uv["locked"].is_null());
    // 不该动的都锁着，并且写明原因
    for suffix in ["/Documents/thesis", "/Photos Library.photoslibrary", "/com~apple~CloudDocs", "/Library/Messages", "/System/Library"] {
        let it = find(items, suffix);
        assert!(it["locked"].as_str().map_or(false, |r| !r.is_empty()), "{suffix} should be locked");
    }
    for it in items {
        assert!(it["frees"].as_u64() <= it["size"].as_u64(), "an item cannot free more than it holds: {it}");
    }

    // 文字版：中英文都能出
    let en = stdout(&sb.run(&["demo", "--report", "--top", "5"]));
    assert!(en.contains("Safe to delete") && en.contains("72.4 GB") && en.contains("82.3 GB"), "{en}");
    let zh = stdout(&sb.run(&["demo", "--report", "--top", "5", "--lang", "zh"]));
    assert!(zh.contains("可放心删") && zh.contains("72.4 GB"), "{zh}");
}

/// 还没扫描、没有清理记录时，命令行要说清楚该怎么办，而不是崩掉
#[test]
fn commands_explain_themselves_on_an_empty_start() {
    let sb = Sandbox::new("empty");
    let report = sb.run(&["report"]);
    assert!(!report.status.success());
    assert!(stderr(&report).contains("diskwise scan"), "{}", stderr(&report));

    let hist = sb.run(&["history"]);
    assert!(hist.status.success());
    assert!(stdout(&hist).contains("No cleanups yet"));

    assert!(!sb.run(&["undo", "last"]).status.success());

    let help = sb.run_quick(&["help"]);
    assert!(help.status.success());
    let usage = stdout(&help);
    for cmd in ["diskwise scan", "diskwise report", "diskwise history", "diskwise undo", "diskwise demo", "--help"] {
        assert!(usage.contains(cmd), "usage should mention {cmd}:\n{usage}");
    }
    assert!(sb.trash_names().is_empty());
}

/// `diskwise --help` 是装完以后第一个会敲的命令：它必须答完就退出。
/// 写错的参数也一样，不能被当成“没带参数”而去扫整块盘、打开浏览器。
#[test]
fn help_version_and_typos_never_start_a_scan() {
    let sb = Sandbox::new("flags");
    let usage = stdout(&sb.run_quick(&["help"]));
    for flag in ["--help", "-h"] {
        let o = sb.run_quick(&[flag]);
        assert!(o.status.success(), "{flag}");
        assert_eq!(stdout(&o), usage, "{flag}");
    }
    // 跟在别的命令后面也一样
    assert_eq!(stdout(&sb.run_quick(&["scan", "--help"])), usage);

    for flag in ["--version", "-V", "version"] {
        let o = sb.run_quick(&[flag]);
        assert!(o.status.success(), "{flag}");
        assert_eq!(stdout(&o).trim(), format!("diskwise {}", env!("CARGO_PKG_VERSION")), "{flag}");
    }

    let typo = sb.run_quick(&["--hlep"]);
    assert_eq!(typo.status.code(), Some(2));
    assert!(stderr(&typo).contains("Unknown option: --hlep"), "{}", stderr(&typo));
    assert!(stderr(&typo).contains("diskwise scan"), "the usage text should follow");
    assert!(stdout(&typo).is_empty());

    let typo = sb.run_quick(&["report", "--jsno"]);
    assert_eq!(typo.status.code(), Some(2));
    assert!(stderr(&typo).contains("Unknown option: --jsno"));

    let typo = sb.run_quick(&["sacn"]);
    assert_eq!(typo.status.code(), Some(2));
    assert!(stderr(&typo).contains("Unknown command: sacn"), "{}", stderr(&typo));

    // 一个参数的值长得像命令也没关系
    let o = sb.run_quick(&["history", "--lang", "zh"]);
    assert!(o.status.success());

    // 什么都没扫、没存
    assert!(!sb.data.join("scan.bin").exists());
    assert!(sb.trash_names().is_empty());
}
