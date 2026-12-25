//! 第三层：让模型猜用途。只看规则说不准的大块；先报价，用户点了才发。
//!
//! 发出去的只有元信息：相对个人目录的路径、大小、日期、下载来源的域名、
//! 文件类型，以及（仅限日志、表格这类纯文本）开头几百个字符或压缩包里的文件名。
//! 标了“只走本地”的条目（微信、邮件、照片、保护名单、local-only.txt 里的目录）不会进这个名单。
//! 例外：接口地址是本机（127.0.0.1 / localhost）时，数据不出本机，这些条目也一起判断。

use crate::classify::{AiVerdict, Item};
use crate::rules::ext_of;
use crate::scan::F_DATALESS;
use crate::server::{rebuild, App, Server};
use crate::signals;
use crate::util;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Default)]
pub struct RunState {
    pub running: bool,
    pub done: usize,
    pub total: usize,
    pub error: String,
    pub finished_at: i64,
}

impl RunState {
    pub fn to_json(&self) -> Value {
        json!({"running": self.running, "done": self.done, "total": self.total, "error": self.error, "finished_at": self.finished_at})
    }
}

pub struct AiCfg {
    pub base_url: String,
    pub model: String,
    pub key_env: String,
    /// 美元 / 百万 token
    pub price_in: f64,
    pub price_out: f64,
    pub usd_cny: f64,
    pub max_items: usize,
    pub batch: usize,
}

fn default_cfg() -> &'static str {
    crate::tr!(
        r#"{
  "说明": "模型接口，兼容 OpenAI 的 /chat/completions 都能用。想完全不出本机，把 base_url 改成本机服务的地址（比如 LM Studio 的 http://127.0.0.1:1234/v1），那样连标了“只走本地”的条目也会一起判断。",
  "base_url": "https://api.deepseek.com",
  "model": "deepseek-v4-flash",
  "key_env": "DEEPSEEK_API_KEY",
  "价格说明": "美元 / 百万 token。DeepSeek 官方价目表 2026 年有过调整，这里按查到的较贵一档（高峰价）填，报价是上限；以官网 api-docs.deepseek.com/quick_start/pricing 为准。",
  "price_in": 0.44,
  "price_out": 1.32,
  "usd_cny": 7.2,
  "max_items": 300,
  "batch": 8
}
"#,
        r#"{
  "note": "Any endpoint compatible with OpenAI /chat/completions works. To keep everything on this machine, point base_url at a local server (for example LM Studio at http://127.0.0.1:1234/v1); items marked local-only are then judged too.",
  "base_url": "https://api.deepseek.com",
  "model": "deepseek-v4-flash",
  "key_env": "DEEPSEEK_API_KEY",
  "price_note": "USD per million tokens. DeepSeek changed its price list in 2026; the more expensive (peak) tier is used here, so quotes are an upper bound. See api-docs.deepseek.com/quick_start/pricing for current prices.",
  "price_in": 0.44,
  "price_out": 1.32,
  "usd_cny": 7.2,
  "max_items": 300,
  "batch": 8
}
"#
    )
}

pub fn load_cfg(config_dir: &str) -> AiCfg {
    let p = format!("{}/ai.json", config_dir);
    if !std::path::Path::new(&p).exists() {
        let _ = std::fs::create_dir_all(config_dir);
        let _ = std::fs::write(&p, default_cfg());
    }
    let txt = std::fs::read_to_string(&p).unwrap_or_else(|_| default_cfg().to_string());
    let v: Value = serde_json::from_str(&txt).unwrap_or_else(|_| serde_json::from_str(default_cfg()).unwrap());
    AiCfg {
        base_url: v["base_url"].as_str().unwrap_or("https://api.deepseek.com").trim_end_matches('/').to_string(),
        model: v["model"].as_str().unwrap_or("deepseek-v4-flash").to_string(),
        key_env: v["key_env"].as_str().unwrap_or("DEEPSEEK_API_KEY").to_string(),
        price_in: v["price_in"].as_f64().unwrap_or(0.44),
        price_out: v["price_out"].as_f64().unwrap_or(1.32),
        usd_cny: v["usd_cny"].as_f64().unwrap_or(7.2),
        max_items: v["max_items"].as_u64().unwrap_or(300) as usize,
        batch: (v["batch"].as_u64().unwrap_or(8) as usize).clamp(1, 20),
    }
}

fn is_local_endpoint(url: &str) -> bool {
    let rest = url.split("://").nth(1).unwrap_or(url);
    let host = rest.split(|c| c == '/' || c == ':').next().unwrap_or("");
    host == "127.0.0.1" || host == "localhost" || host == "::1" || host == "[::1]"
}

fn api_key(cfg: &AiCfg, config_dir: &str) -> Option<String> {
    if let Ok(k) = std::env::var(&cfg.key_env) {
        if !k.trim().is_empty() {
            return Some(k.trim().to_string());
        }
    }
    std::fs::read_to_string(format!("{}/ai.key", config_dir)).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

/// 这次要问模型的条目（按大小从大到小，最多 max_items 条）
fn candidates(a: &App, cfg: &AiCfg) -> Vec<usize> {
    let local_ok = is_local_endpoint(&cfg.base_url);
    let mut ids: Vec<usize> = a
        .items
        .iter()
        .filter(|it| {
            it.ai_wanted || (local_ok && it.local && !it.protected && !it.rest && it.ai.is_none() && it.v.ai())
        })
        .map(|it| it.id)
        .collect();
    // 条数有上限，先问删掉能腾出最多的；账面大但腾不出空间的，问了也没用
    ids.sort_by_key(|i| std::cmp::Reverse((a.items[*i].free, a.items[*i].size)));
    ids.truncate(cfg.max_items);
    ids
}

fn tilde(path: &str) -> String {
    let home = util::home();
    match path.strip_prefix(&home) {
        Some(rest) => format!("~{}", rest),
        None => path.to_string(),
    }
}

fn magic(head: &[u8]) -> &'static str {
    let h = head;
    let at = |off: usize, sig: &[u8]| h.len() >= off + sig.len() && &h[off..off + sig.len()] == sig;
    if at(0, b"PK\x03\x04") {
        crate::tr!("zip 压缩包（也可能是 docx / apk / PyTorch 权重这类基于 zip 的格式）", "zip archive (or a zip-based format such as docx, apk or PyTorch weights)")
    } else if at(0, b"\x1f\x8b") {
        crate::tr!("gzip 压缩", "gzip-compressed")
    } else if at(0, b"\x28\xb5\x2f\xfd") {
        crate::tr!("zstd 压缩", "zstd-compressed")
    } else if at(0, b"7z\xbc\xaf\x27\x1c") {
        crate::tr!("7z 压缩包", "7z archive")
    } else if at(0, b"Rar!") {
        crate::tr!("rar 压缩包", "rar archive")
    } else if at(0, b"\xfd7zXZ") {
        crate::tr!("xz 压缩", "xz-compressed")
    } else if at(0, b"BZh") {
        crate::tr!("bzip2 压缩", "bzip2-compressed")
    } else if at(257, b"ustar") {
        crate::tr!("tar 归档", "tar archive")
    } else if at(0, b"%PDF") {
        "PDF"
    } else if at(0, b"SQLite format 3") {
        crate::tr!("SQLite 数据库", "SQLite database")
    } else if at(0, b"PAR1") {
        crate::tr!("Parquet 数据", "Parquet data")
    } else if at(0, b"\x89HDF") {
        crate::tr!("HDF5 数据", "HDF5 data")
    } else if at(0, b"GGUF") {
        crate::tr!("GGUF 模型权重", "GGUF model weights")
    } else if at(0, b"\x93NUMPY") {
        crate::tr!("NumPy 数组", "NumPy array")
    } else if at(4, b"ftyp") {
        crate::tr!("MP4 / MOV 视频", "MP4 / MOV video")
    } else if at(0, b"\x1aE\xdf\xa3") {
        crate::tr!("MKV / WebM 视频", "MKV / WebM video")
    } else if at(0, b"RIFF") {
        crate::tr!("RIFF（WAV / AVI）", "RIFF (WAV / AVI)")
    } else if at(0, b"\xcf\xfa\xed\xfe") || at(0, b"\xca\xfe\xba\xbe") {
        crate::tr!("Mach-O 可执行文件", "Mach-O executable")
    } else if at(0, b"\x7fELF") {
        crate::tr!("ELF 可执行文件", "ELF executable")
    } else if at(0, b"koly") || at(0, b"xar!") {
        crate::tr!("安装包", "installer package")
    } else if at(0, b"QFI\xfb") {
        crate::tr!("QCOW2 虚拟磁盘", "QCOW2 virtual disk")
    } else if at(0, b"\x80\x02") || at(0, b"\x80\x04") || at(0, b"\x80\x05") {
        "Python pickle"
    } else if h.len() >= 9 && h[8] == b'{' {
        crate::tr!("safetensors 模型权重（或类似的带 JSON 头的格式）", "safetensors model weights (or a similar format with a JSON header)")
    } else {
        ""
    }
}

fn run_capture(cmd: &str, args: &[&str], timeout: Duration, max_lines: usize) -> Vec<String> {
    let Ok(mut child) = Command::new(cmd).args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn() else {
        return vec![];
    };
    let Some(mut out) = child.stdout.take() else { return vec![] };
    let h = std::thread::spawn(move || {
        let mut buf = vec![0u8; 16384];
        let mut got = 0;
        while got < buf.len() {
            match out.read(&mut buf[got..]) {
                Ok(0) | Err(_) => break,
                Ok(n) => got += n,
            }
        }
        buf.truncate(got);
        buf
    });
    let t0 = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if t0.elapsed() > timeout => {
                let _ = child.kill();
                let _ = child.wait();
                break;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(_) => break,
        }
    }
    let buf = h.join().unwrap_or_default();
    String::from_utf8_lossy(&buf).lines().take(max_lines).map(|s| s.chars().take(120).collect()).collect()
}

const TEXT_EXTS: &[&str] = &["log", "out", "err", "csv", "tsv", "jsonl", "json", "txt", "md", "yaml", "yml", "xml", "sql", "trace"];

/// 一条的元信息，就是发给模型的全部内容
pub fn describe(a: &App, it: &Item) -> Value {
    let t = &a.tree;
    let n = &t.nodes[it.node as usize];
    let mut o = json!({
        "id": it.id,
        "path": tilde(&it.path),
        "kind": if it.is_dir { crate::tr!("目录", "folder") } else { crate::tr!("文件", "file") },
        "size": util::human(it.size),
        "modified": util::date(it.mtime),
        "zone": crate::rules::cat_name(it.v.cat),
    });
    let m = o.as_object_mut().unwrap();
    if it.last_used > 0 {
        m.insert("last_opened".into(), json!(util::date(it.last_used)));
    }
    if it.added > 0 {
        m.insert("added".into(), json!(util::date(it.added)));
    }
    if !it.from.is_empty() {
        m.insert("downloaded_from".into(), json!(it.from.iter().map(|u| signals::host_of(u)).collect::<Vec<_>>()));
    }
    if !it.agent.is_empty() {
        m.insert("received_via".into(), json!(it.agent));
    }
    if let Some(p) = &it.project {
        m.insert("project".into(), json!(tilde(p)));
    }
    if let Some(g) = &it.git {
        m.insert("git".into(), json!(g));
    }
    if let Some(d) = &it.dup {
        m.insert("same_content_as".into(), json!(tilde(d)));
    }
    if it.is_dir {
        m.insert("file_count".into(), json!(n.files));
        let kids: Vec<String> = n
            .children
            .iter()
            .take(14)
            .map(|&c| {
                let cn = &t.nodes[c as usize];
                format!("{}{}  {}", cn.name, if cn.is_dir { "/" } else { "" }, util::human(cn.alloc))
            })
            .collect();
        // 全是小文件的目录在树里没有子项，直接读目录取前十几个名字，让模型知道里面大概是什么
        if kids.len() < 6 {
            if let Ok(rd) = std::fs::read_dir(&it.real) {
                let mut names: Vec<String> = rd
                    .flatten()
                    .take(400)
                    .map(|e| e.file_name().to_string_lossy().chars().take(60).collect::<String>())
                    .filter(|x| x != ".DS_Store")
                    .collect();
                names.sort();
                names.truncate(12);
                if !names.is_empty() {
                    m.insert("sample_names".into(), json!(names));
                }
            }
        }
        m.insert("largest_children".into(), json!(kids));
        // 子树里大文件的扩展名分布
        let mut exts: HashMap<String, (u64, u64)> = HashMap::new();
        let mut stack = vec![it.node];
        let mut seen = 0;
        while let Some(i) = stack.pop() {
            seen += 1;
            if seen > 20000 {
                break;
            }
            let x = &t.nodes[i as usize];
            if x.is_dir {
                stack.extend(x.children.iter().copied());
            } else {
                let e = exts.entry(ext_of(&x.name)).or_default();
                e.0 += 1;
                e.1 += x.alloc;
            }
        }
        let mut ev: Vec<(String, (u64, u64))> = exts.into_iter().collect();
        ev.sort_by_key(|e| std::cmp::Reverse(e.1 .1));
        let ev: Vec<String> = ev
            .into_iter()
            .take(6)
            .map(|(e, (c, b))| format!(".{} × {} ({})", if e.is_empty() { crate::tr!("无扩展名", "no extension").into() } else { e }, c, util::human(b)))
            .collect();
        if !ev.is_empty() {
            m.insert("big_file_types".into(), json!(ev));
        }
        for readme in ["README.md", "README", "readme.md", "README.txt"] {
            if let Ok(s) = std::fs::read_to_string(format!("{}/{}", it.real, readme)) {
                let s: String = s.chars().filter(|c| !c.is_control() || *c == '\n').take(240).collect();
                m.insert("readme_start".into(), json!(s));
                break;
            }
        }
    } else if n.flags & F_DATALESS == 0 {
        let ext = ext_of(&it.name);
        let mut head = vec![0u8; 4096];
        let got = std::fs::File::open(&it.real).and_then(|mut f| f.read(&mut head)).unwrap_or(0);
        head.truncate(got);
        let mg = magic(&head);
        if !mg.is_empty() {
            m.insert("content_type".into(), json!(mg));
        }
        if TEXT_EXTS.contains(&ext.as_str()) {
            let s = String::from_utf8_lossy(&head[..head.len().min(600)]);
            let printable = s.chars().filter(|c| !c.is_control() || c.is_whitespace()).count();
            if printable * 10 >= s.chars().count() * 9 {
                m.insert("text_start".into(), json!(s.chars().take(300).collect::<String>()));
            }
        }
        if mg.starts_with("zip") || ext == "zip" {
            let l = run_capture("/usr/bin/unzip", &["-Z1", &it.real], Duration::from_secs(3), 20);
            if !l.is_empty() {
                m.insert("archive_listing".into(), json!(l));
            }
        } else if ["tar", "tgz", "tar.gz", "tar.bz2", "tar.xz"].contains(&ext.as_str()) {
            let l = run_capture("/usr/bin/tar", &["-tf", &it.real], Duration::from_secs(3), 20);
            if !l.is_empty() {
                m.insert("archive_listing".into(), json!(l));
            }
        }
        // 同目录下的其它大文件，帮模型看上下文
        if n.parent != u32::MAX {
            let sib: Vec<String> = t.nodes[n.parent as usize]
                .children
                .iter()
                .filter(|&&c| c != it.node)
                .take(6)
                .map(|&c| t.nodes[c as usize].name.clone())
                .collect();
            if !sib.is_empty() {
                m.insert("siblings".into(), json!(sib));
            }
        }
    }
    o
}

fn system_prompt() -> &'static str {
    crate::tr!(
        "你是磁盘清理助手。下面每一项是用户 Mac 上一个占空间较大的文件或目录的元信息（路径、大小、日期、下载来源、内容抽样）。\
判断每一项：这是什么、删了以后能不能重新得到、删除的风险。只根据给出的信息判断，信息不够就把 conf 给低，不要编。\
只输出 JSON，格式：{\"results\":[{\"id\":数字,\"what\":\"一句话说这是什么\",\"regen\":\"能 / 部分能 / 不能，以及怎么重新得到\",\"risk\":\"低 / 中 / 高\",\"conf\":0 到 1 的小数,\"reason\":\"一两句依据\"}]}。\
conf 表示“删掉也没有损失”的把握：0.9 以上 = 明确是缓存、安装包、能重新下载的公开模型或公开数据集；\
0.6 到 0.85 = 大概率用不着（旧的中间产物、过期的备份、能重新下载但要花时间）；\
0.3 到 0.6 = 说不准，需要用户自己看；0.3 以下 = 多半是用户自己的成果、唯一的一份数据，或者还在用的东西。\
用户自己拍的视频、写的文档、训练出来的模型、采集的数据，一律给低分。",
        "You are a disk cleanup assistant. Each item below is metadata about a large file or folder on the user's Mac (path, size, dates, download source, content samples). \
For each item decide what it is, whether it can be obtained again after deletion, and how risky deleting it is. Judge only from the information given; if it is not enough, give a low conf instead of guessing. \
Output JSON only, in this format: {\"results\":[{\"id\":number,\"what\":\"one sentence saying what this is\",\"regen\":\"yes / partly / no, and how to get it back\",\"risk\":\"low / medium / high\",\"conf\":a decimal between 0 and 1,\"reason\":\"one or two sentences of evidence\"}]}. \
conf is the confidence that deleting it loses nothing: above 0.9 = clearly a cache, an installer, or a public model or dataset that can be downloaded again; \
0.6 to 0.85 = probably not needed (old intermediate output, stale backups, re-downloadable but slow); \
0.3 to 0.6 = unclear, the user should look; below 0.3 = most likely the user's own work, the only copy of some data, or something still in use. \
Videos the user shot, documents they wrote, models they trained and data they collected always get a low score. Write what, regen, risk and reason in English."
    )
}

fn request_body(cfg: &AiCfg, batch: &[Value]) -> Value {
    json!({
        "model": cfg.model,
        "temperature": 0,
        "response_format": {"type": "json_object"},
        "messages": [
            {"role": "system", "content": system_prompt()},
            {"role": "user", "content": serde_json::to_string(batch).unwrap_or_default()},
        ],
    })
}

/// 粗估 token 数：中英混排按 3 个字节一个 token 算，偏保守
fn est_tokens(s: &str) -> u64 {
    (s.len() as u64 + 2) / 3
}

pub fn quote(config_dir: &str, a: &App) -> Value {
    let cfg = load_cfg(config_dir);
    let ids = candidates(a, &cfg);
    let local_ep = is_local_endpoint(&cfg.base_url);
    let mut in_tok = 0u64;
    let mut size = 0u64;
    for chunk in ids.chunks(cfg.batch) {
        let batch: Vec<Value> = chunk.iter().map(|i| describe(a, &a.items[*i])).collect();
        in_tok += est_tokens(system_prompt()) + est_tokens(&serde_json::to_string(&batch).unwrap_or_default());
        size += chunk.iter().map(|i| a.items[*i].size).sum::<u64>();
    }
    let out_tok = ids.len() as u64 * 130;
    let usd = in_tok as f64 / 1e6 * cfg.price_in + out_tok as f64 / 1e6 * cfg.price_out;
    let all_wanted = a.items.iter().filter(|i| i.ai_wanted).count();
    let held: Vec<&Item> = a.items.iter().filter(|i| i.local && !i.protected && !i.rest && i.v.ai()).collect();
    json!({
        "count": ids.len(), "size": size, "wanted_total": all_wanted, "max_items": cfg.max_items,
        "in_tokens": in_tok, "out_tokens": out_tok,
        "usd": (usd * 1000.0).round() / 1000.0, "cny": (usd * cfg.usd_cny * 100.0).round() / 100.0,
        "model": cfg.model, "base_url": cfg.base_url, "local_endpoint": local_ep,
        "key_env": cfg.key_env, "key_set": local_ep || api_key(&cfg, config_dir).is_some(),
        "price_in": cfg.price_in, "price_out": cfg.price_out,
        "held_back": {"count": held.len(), "size": held.iter().map(|i| i.size).sum::<u64>()},
    })
}

/// 发出去的东西长什么样：前几条的原样内容
pub fn preview(config_dir: &str, a: &App) -> Value {
    let cfg = load_cfg(config_dir);
    let ids = candidates(a, &cfg);
    let sample: Vec<Value> = ids.iter().take(5).map(|i| describe(a, &a.items[*i])).collect();
    json!({"system": system_prompt(), "sample": sample, "total": ids.len()})
}

fn call(cfg: &AiCfg, key: Option<&str>, body: &Value, tmp: &str) -> Result<Value, String> {
    std::fs::write(tmp, body.to_string()).map_err(|e| e.to_string())?;
    // 密钥走标准输入里的 curl 配置，不出现在命令行参数里（别的进程看不到）
    let mut conf = format!(
        "url = \"{}/chat/completions\"\nheader = \"Content-Type: application/json\"\ndata-binary = \"@{}\"\n",
        cfg.base_url.replace('"', ""),
        tmp.replace('"', "")
    );
    if let Some(k) = key {
        conf.push_str(&format!("header = \"Authorization: Bearer {}\"\n", k.replace('"', "")));
    }
    let mut child = Command::new("/usr/bin/curl")
        .args(["-sS", "--max-time", "180", "-K", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    child.stdin.take().unwrap().write_all(conf.as_bytes()).map_err(|e| e.to_string())?;
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    let _ = std::fs::remove_file(tmp);
    if !out.status.success() {
        return Err(crate::trf!("请求失败：{}", "Request failed: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    let v: Value = serde_json::from_slice(&out.stdout)
        .map_err(|_| crate::trf!("接口返回的不是 JSON：{}", "The endpoint did not return JSON: {}", String::from_utf8_lossy(&out.stdout).chars().take(200).collect::<String>()))?;
    if let Some(e) = v.get("error") {
        return Err(crate::trf!("接口报错：{}", "The endpoint returned an error: {}", e));
    }
    let content = v["choices"][0]["message"]["content"].as_str().ok_or(crate::tr!("接口返回里没有内容", "The response has no content"))?;
    let content = content.trim().trim_start_matches("```json").trim_start_matches("```").trim_end_matches("```").trim();
    serde_json::from_str(content).map_err(|_| crate::tr!("模型没按 JSON 格式回答", "The model did not answer in JSON").to_string())
}

fn saved_path(data_dir: &str) -> String {
    format!("{}/ai.json", data_dir)
}

fn key_of(it: &Item) -> String {
    format!("{}|{}", it.path, it.mtime)
}

fn load_saved(data_dir: &str) -> serde_json::Map<String, Value> {
    std::fs::read_to_string(saved_path(data_dir))
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

/// 把以前问过的结果贴回条目上
pub fn apply_saved(data_dir: &str, items: &mut [Item]) {
    let saved = load_saved(data_dir);
    if saved.is_empty() {
        return;
    }
    for it in items.iter_mut() {
        if let Some(v) = saved.get(&key_of(it)) {
            it.ai = Some(AiVerdict {
                what: v["what"].as_str().unwrap_or("").to_string(),
                regen: v["regen"].as_str().unwrap_or("").to_string(),
                risk: v["risk"].as_str().unwrap_or("").to_string(),
                conf: v["conf"].as_f64().unwrap_or(0.3) as f32,
                reason: v["reason"].as_str().unwrap_or("").to_string(),
                model: v["model"].as_str().unwrap_or("").to_string(),
            });
        }
    }
}

/// 开跑。返回 None 表示已经启动；Some(原因) 表示没法跑
pub fn start(s: Arc<Server>) -> Option<String> {
    let cfg = load_cfg(&s.config_dir);
    let local_ep = is_local_endpoint(&cfg.base_url);
    let key = api_key(&cfg, &s.config_dir);
    if key.is_none() && !local_ep {
        return Some(crate::trf!("没找到接口密钥。先在启动 diskwise 的终端里 export {}=你的密钥，再重新启动", "No API key found. Run export {}=your-key in the terminal before starting diskwise, then restart", cfg.key_env));
    }
    {
        let mut st = s.ai_run.lock().unwrap();
        if st.running {
            return Some(crate::tr!("已经在跑了", "Already running").into());
        }
        *st = RunState { running: true, ..Default::default() };
    }
    std::thread::spawn(move || {
        let (batches, keys): (Vec<Vec<Value>>, HashMap<usize, String>) = {
            let app = s.app.read().unwrap();
            let Some(a) = app.as_ref() else { return };
            let ids = candidates(a, &cfg);
            s.ai_run.lock().unwrap().total = ids.len();
            let keys = ids.iter().map(|i| (*i, key_of(&a.items[*i]))).collect();
            (ids.chunks(cfg.batch).map(|c| c.iter().map(|i| describe(a, &a.items[*i])).collect()).collect(), keys)
        };
        let mut saved = load_saved(&s.data_dir);
        let tmp = format!("{}/ai-request.tmp", s.data_dir);
        let mut err = String::new();
        for batch in batches {
            let body = request_body(&cfg, &batch);
            match call(&cfg, key.as_deref(), &body, &tmp) {
                Ok(v) => {
                    for r in v["results"].as_array().cloned().unwrap_or_default() {
                        let Some(id) = r["id"].as_u64() else { continue };
                        let Some(k) = keys.get(&(id as usize)) else { continue };
                        let mut r = r.clone();
                        r["model"] = json!(cfg.model);
                        r["at"] = json!(util::now());
                        saved.insert(k.clone(), r);
                    }
                    let _ = std::fs::write(saved_path(&s.data_dir), serde_json::to_string_pretty(&Value::Object(saved.clone())).unwrap_or_default());
                }
                Err(e) => {
                    err = e;
                    break;
                }
            }
            s.ai_run.lock().unwrap().done += batch.len();
        }
        let cur = s.app.read().unwrap().as_ref().map(|a| (a.tree.clone(), a.dups.clone()));
        if let Some((t, d)) = cur {
            rebuild(&s, t, d);
        }
        let mut st = s.ai_run.lock().unwrap();
        st.running = false;
        st.error = err;
        st.finished_at = util::now();
    });
    None
}
