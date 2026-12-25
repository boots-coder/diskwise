// 录 README 里的演示动图。
//
// 做法：起一个演示模式的 diskwise（一块编出来的盘，不读也不动真实磁盘），用无头 Chrome 把场景点一遍，
// 逐帧截图，再交给 ffmpeg 拼成 GIF。界面改了以后重录一遍就行。
//
// 用法：node tools/demo-gif/record.mjs [场景|all] [zh|en|both] [输出目录] [--keep]
//   先 cargo build --release。要装 Chrome 和 ffmpeg；Chrome 不在默认位置时用环境变量 CHROME 指过去。
import { spawn, execFileSync } from "node:child_process";
import { writeFileSync, rmSync, mkdirSync, mkdtempSync, statSync, existsSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { open, sleep } from "./cdp.mjs";
import { scenes } from "./scenes.mjs";

const here = import.meta.dirname;
const BIN = resolve(here, "../../target/release/diskwise");
const CHROME = process.env.CHROME || "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome";
const CPORT = 9377, SPORT = 7440;
// 视口（含顶上的字幕条）和放大倍数：出来的图是 1400 × 900
const W = 1120, H = 720, CAP = 48, SCALE = 1.25;

const args = process.argv.slice(2).filter((a) => !a.startsWith("--"));
const keep = process.argv.includes("--keep");
const which = !args[0] || args[0] === "all" ? Object.keys(scenes) : [args[0]];
const langs = !args[1] || args[1] === "both" ? ["en", "zh"] : [args[1]];
const out = resolve(args[2] || join(here, "../../docs/demo"));
if (which.some((n) => !scenes[n]) || langs.some((l) => !["zh", "en"].includes(l))) {
  console.error(`用法：node record.mjs [${Object.keys(scenes).join("|")}|all] [zh|en|both] [输出目录] [--keep]`);
  process.exit(2);
}
for (const [what, path] of [["diskwise（先 cargo build --release）", BIN], ["Chrome（或设环境变量 CHROME）", CHROME]]) {
  if (!existsSync(path)) { console.error(`找不到 ${what}：${path}`); process.exit(1); }
}
mkdirSync(out, { recursive: true });

const work = mkdtempSync(join(tmpdir(), "diskwise-gif-"));
const kids = [];
const cleanup = () => {
  for (const k of kids) { try { k.kill("SIGTERM"); } catch (e) { /* 已经退了 */ } }
  // Chrome 退出时还会往自己的目录里写几下，删不干净就算了，反正在系统的临时目录里
  if (!keep) { try { rmSync(work, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 }); } catch (e) { /* 留给系统清 */ } }
};
process.on("exit", cleanup);
const waitFor = async (url) => { for (let i = 0; i < 80; i++) { try { await fetch(url); return; } catch (e) { await sleep(100); } } throw new Error("等不到 " + url); };

const chrome = spawn(CHROME, ["--headless=new", `--remote-debugging-port=${CPORT}`, `--user-data-dir=${join(work, "chrome")}`, "--no-first-run", "--no-default-browser-check",
  "--disable-extensions", "--hide-scrollbars", "--force-color-profile=srgb", `--window-size=${W},${H}`, "about:blank"], { stdio: "ignore" });
kids.push(chrome);
await waitFor(`http://127.0.0.1:${CPORT}/json/version`);

// 字幕条、假鼠标、点击时的圈：只在录的时候塞进页面
const OVERLAY = `(() => {
  const st = document.createElement("style");
  st.textContent = \`
    html { margin-top: ${CAP}px; scroll-behavior: auto !important; }
    main { padding-bottom: 640px !important; }
    #__cap { position: fixed; left: 0; top: 0; right: 0; height: ${CAP}px; z-index: 9998; background: #0f172a; color: #fff; display: flex; align-items: center; justify-content: center;
      font: 600 17px/1.2 -apple-system, "PingFang SC", "Helvetica Neue", sans-serif; letter-spacing: .01em; padding: 0 20px; white-space: nowrap; }
    #__cap b { color: #7dd3fc; font-weight: 700; }
    #__cur { position: fixed; left: 0; top: 0; z-index: 9999; pointer-events: none; width: 22px; height: 30px; filter: drop-shadow(0 1px 2px rgba(0,0,0,.35)); }
    #__rip { position: fixed; left: 0; top: 0; z-index: 9997; pointer-events: none; border-radius: 50%; border: 2.5px solid #2563eb; background: rgba(37,99,235,.18); display: none; }
  \`;
  document.head.append(st);
  const cap = document.createElement("div"); cap.id = "__cap";
  const cur = document.createElement("div"); cur.id = "__cur";
  cur.innerHTML = '<svg viewBox="0 0 22 30" width="22" height="30"><path d="M2 2 L2 23 L7.4 18.2 L11 26.6 L14.6 25 L11 16.8 L18.4 16.8 Z" fill="#111" stroke="#fff" stroke-width="1.6" stroke-linejoin="round"/></svg>';
  const rip = document.createElement("div"); rip.id = "__rip";
  document.body.append(cap, rip, cur);
  window.__setCur = (x, y) => { cur.style.transform = "translate(" + (x - 2) + "px," + (y - 2) + "px)"; };
  window.__setRip = (x, y, r, o) => { if (!r) { rip.style.display = "none"; return; } rip.style.display = "block"; rip.style.width = rip.style.height = 2 * r + "px"; rip.style.transform = "translate(" + (x - r) + "px," + (y - r) + "px)"; rip.style.opacity = o; };
  window.__setCap = (html) => { cap.innerHTML = "<span>" + html + "</span>"; };
})()`;

const ease = (t) => (t < 0.5 ? 2 * t * t : 1 - Math.pow(-2 * t + 2, 2) / 2);

async function record(name, lang, k) {
  const scene = scenes[name], port = SPORT + k;
  const dir = join(work, `${name}-${lang}`);
  mkdirSync(dir, { recursive: true });
  // 每个场景一份全新的演示数据
  const srv = spawn(BIN, ["demo", "--no-open", "--port", String(port), "--lang", lang], { stdio: "ignore" });
  kids.push(srv);
  await waitFor(`http://127.0.0.1:${port}/api/status`);
  const p = await open(CPORT, scene.page ? `file://${join(here, scene.page)}` : `http://127.0.0.1:${port}/`, { width: W, height: H, scale: SCALE });
  await sleep(1800);
  await p.ev(OVERLAY);

  const frames = [];
  let n = 0, cur = { x: W * 0.62, y: CAP + (H - CAP) * 0.45 };
  const r = {
    p, lang, bin: BIN,
    ev: (x) => p.ev(x),
    // 截一帧，记下它要停多久
    async snap(ms) { const f = join(dir, `f${String(++n).padStart(4, "0")}.png`); await p.shot(f); frames.push([f, ms]); },
    async hold(ms) { await sleep(60); await r.snap(ms); },
    // 页面自己有动画（平滑滚动、过渡）时，连着截一会儿
    async settle(ms = 500) { const t0 = Date.now(); while (Date.now() - t0 < ms) { await r.snap(70); await sleep(25); } },
    async cap(zh, en) { await p.ev(`__setCap(${JSON.stringify(lang === "zh" ? zh : en)})`); },
    rect: (sel) => p.ev(`(() => { const e = document.querySelector(${JSON.stringify(sel)}); if (!e) return null; const q = e.getBoundingClientRect(); return { x: q.x, y: q.y, w: q.width, h: q.height, cx: q.x + q.width / 2, cy: q.y + q.height / 2 }; })()`),
    async moveTo(x, y, ms = 520) {
      const steps = Math.max(5, Math.round(ms / 45)), x0 = cur.x, y0 = cur.y;
      for (let i = 1; i <= steps; i++) { const e = ease(i / steps), cx = x0 + (x - x0) * e, cy = y0 + (y - y0) * e; await p.move(cx, cy); await p.ev(`__setCur(${cx},${cy})`); await r.snap(45); }
      cur = { x, y };
    },
    // 把页面滚到让某个元素落在想要的位置（带动画）
    async reveal(sel, { at = "center", pad = 14, ms = 520 } = {}) {
      const y = await p.ev(`(() => { const e = document.querySelector(${JSON.stringify(sel)}); if (!e) return null; const q = e.getBoundingClientRect(); const vis = innerHeight - ${CAP};
        let t = ${JSON.stringify(at)} === "start" ? q.top - ${CAP} - ${pad} : ${JSON.stringify(at)} === "end" ? q.bottom - innerHeight + ${pad} : q.top + q.height / 2 - ${CAP} - vis / 2;
        return Math.max(0, Math.min(document.documentElement.scrollHeight - innerHeight, scrollY + t)); })()`);
      if (y == null) { p.problems.push("reveal 找不到 " + sel); return; }
      await r.scrollTo(y, ms);
    },
    async scrollTo(y, ms = 520) {
      const y0 = await p.ev("scrollY"); if (Math.abs(y - y0) < 2) return;
      const steps = Math.max(4, Math.round(ms / 75));
      for (let i = 1; i <= steps; i++) { await p.ev(`scrollTo(0, ${y0 + (y - y0) * ease(i / steps)})`); await r.snap(75); }
    },
    async clickAt(x, y, { move = 520 } = {}) {
      await r.moveTo(x, y, move);
      await r.snap(140);
      for (const [rad, op] of [[7, 0.95], [13, 0.7]]) { await p.ev(`__setRip(${x},${y},${rad},${op})`); await r.snap(45); }
      await p.click(x, y);
      await p.ev(`__setRip(${x},${y},19,0.4)`); await r.snap(45);
      await p.ev("__setRip(0,0,0,0)");
    },
    async click(sel, { dx = 0, dy = 0, move = 520 } = {}) {
      const q = await r.rect(sel);
      if (!q) { p.problems.push("click 找不到 " + sel); return; }
      await r.clickAt(q.cx + dx, q.cy + dy, { move });
    },
    async type(text, per = 95) { for (const ch of text) { await p.send("Input.insertText", { text: ch }); await sleep(30); await r.snap(per); } },
    idOf: (tail) => p.ev(`(S.items.find((i) => i.path.endsWith(${JSON.stringify(tail)}) && !i.rest) || {}).id`),
  };
  await p.ev(`__setCur(${cur.x},${cur.y})`); await p.move(cur.x, cur.y);
  await scene(r);
  const problems = [...p.problems];
  await p.close(); srv.kill("SIGTERM");

  // 拼 GIF：每帧各有各的停留时间
  let list = "";
  for (const [f, ms] of frames) list += `file '${f}'\nduration ${(ms / 1000).toFixed(3)}\n`;
  list += `file '${frames[frames.length - 1][0]}'\n`;
  writeFileSync(join(dir, "list.txt"), list);
  const gif = join(out, `${name}-${lang}.gif`);
  execFileSync("ffmpeg", ["-y", "-loglevel", "error", "-nostdin", "-f", "concat", "-safe", "0", "-i", join(dir, "list.txt"),
    "-vf", "split[a][b];[a]palettegen=max_colors=128:stats_mode=diff[p];[b][p]paletteuse=dither=none:diff_mode=rectangle",
    "-fps_mode", "passthrough", "-final_delay", "40", "-loop", "0", gif], { stdio: ["ignore", "inherit", "inherit"] });
  const secs = frames.reduce((a, b) => a + b[1], 0) / 1000;
  console.log(`${gif}  ${frames.length} 帧  ${secs.toFixed(1)} 秒  ${(statSync(gif).size / 1e6).toFixed(2)} MB`);
  if (problems.length) console.log("  页面报错：\n  " + problems.join("\n  "));
  return problems.length;
}

let bad = 0, k = 0;
for (const name of which) for (const lang of langs) bad += await record(name, lang, k++);
if (keep) console.log("每一帧留在 " + work);
// 等 Chrome 真的退了再收拾临时目录
chrome.kill("SIGTERM");
await Promise.race([new Promise((r) => chrome.once("exit", r)), sleep(3000)]);
process.exit(bad ? 1 : 0);
