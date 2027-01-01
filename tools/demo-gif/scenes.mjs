import { execFileSync } from "node:child_process";
// 每个场景一段演示。字幕两种语言各写一份；页面本身的文字跟着 --lang 走。
const PURGE = "#cleanbody .batch .row button:nth-child(2)", UNDO = "#cleanbody .batch .row button:nth-child(1)";
const row = (id) => `#it-${id}`;

// 一、主流程：勾选 → 移到废纸篓 → 彻底删除 → 预计和实测
async function clean(r) {
  await r.cap("这块盘只剩 <b>31.2 GB</b>。diskwise 算出来：能腾出 <b>134 GB</b>", "Only <b>31.2 GB</b> left. diskwise finds <b>134 GB</b> you can get back");
  await r.hold(2400);
  await r.click("#quick button");
  await r.settle(350);
  await r.cap("一键勾选 23 条“可放心删”：一起删能腾出 <b>72.4 GB</b>", "One click ticks 23 “safe to delete” items: <b>72.4 GB</b> together");
  await r.hold(2800);
  await r.cap("移到废纸篓：不直接删，随时能放回原处", "Move to Trash: nothing is erased, everything can be put back");
  await r.click("#cb-go");
  await r.settle(1100);
  await r.cap("22 条进了废纸篓。Chrome 还开着，它的缓存<b>自动跳过</b>", "22 moved. Chrome is running, so its cache was <b>skipped</b>");
  await r.hold(3200);
  await r.cap("废纸篓里的东西照样占地方。确认没问题，再彻底删除", "Items in the Trash still take space. Sure? Then delete for good");
  await r.click(PURGE);
  await r.settle(250);
  await r.hold(1300);
  await r.click(PURGE, { move: 200 });
  await r.settle(900);
  await r.cap("预计腾出 67.7 GB，<b>实测 67.2 GB</b>：这个数是量出来的", "Predicted 67.7 GB, <b>measured 67.2 GB</b>: the number is real");
  await r.hold(3000);
  await r.scrollTo(0, 600);
  await r.cap("可用空间：31.2 GB → <b>98.4 GB</b>", "Free space: 31.2 GB → <b>98.4 GB</b>");
  await r.hold(3400);
}

// 二、说真话：账面大小和能腾出的空间不是一回事
async function honest(r) {
  const uv = await r.idOf("/.cache/uv");
  await r.cap("账面大小 ≠ 能腾出的空间。看这个 uv 缓存", "Listed size ≠ space you get back. Take this uv cache");
  await r.reveal("#listcard", { at: "start", ms: 700 });
  await r.hold(900);
  await r.click("#q");
  await r.type("uv");
  await r.settle(200);
  await r.cap("占用 <b>12.6 GB</b>，只删它却只能腾出 <b>2.7 GB</b>", "It takes <b>12.6 GB</b>, but deleting it frees only <b>2.7 GB</b>");
  await r.hold(3000);
  await r.click(row(uv) + " .nm");
  await r.settle(500);
  await r.cap("另外 9.9 GB 和两个 .venv <b>共用磁盘块</b>（APFS 克隆）", "The other 9.9 GB <b>shares disk blocks</b> with two .venv folders (APFS clones)");
  await r.hold(3800);
  await r.click(row(uv) + " td.ck input");
  await r.settle(450);
  await r.cap("勾上它：底部如实写着 <b>2.7 GB</b>，不是 12.6 GB", "Tick it: the bar says <b>2.7 GB</b>, not 12.6 GB");
  await r.hold(3000);
  await r.click("#q");
  await r.ev('document.getElementById("q").select()');
  await r.type("venv");
  await r.settle(200);
  await r.click("#selall");
  await r.settle(450);
  await r.cap("连两个 .venv 一起勾：<b>14.6 GB</b>，共用的那部分这才腾得出", "Tick both .venv folders too: <b>14.6 GB</b>, now the shared part is freed");
  await r.hold(3800);
}

// 三、撤销：移走的东西能原样放回
async function undo(r) {
  const a = await r.idOf("/.ollama/models"), b = await r.idOf("/api-server/target");
  await r.cap("删错了也不怕。先随便勾两条", "Not afraid of mistakes. Tick any two items");
  await r.reveal("#listcard", { at: "start", ms: 700 });
  await r.hold(700);
  await r.click(row(a) + " td.ck input");
  await r.click(row(b) + " td.ck input", { move: 300 });
  await r.settle(400);
  await r.hold(1500);
  await r.click("#cb-go");
  await r.settle(1100);
  await r.cap("两条都进了废纸篓，每一条都记在<b>撤销清单</b>里", "Both are in the Trash, and each one is in the <b>undo journal</b>");
  await r.click("#cleanbody .batch details:last-of-type summary");
  await r.settle(250);
  await r.hold(2800);
  await r.cap("后悔了？点撤销", "Changed your mind? Click undo");
  await r.click(UNDO);
  await r.settle(700);
  await r.cap("<b>原样放回原处</b>：位置、内容都没变", "<b>Put back exactly where they were</b>");
  await r.hold(2600);
  await r.reveal("#listcard", { at: "start", ms: 700 });
  await r.cap("它们回到了列表里，就像没动过", "They are back in the list, as if nothing happened");
  await r.hold(3000);
}

// 四、删不坏：有些东西永远勾不上
async function guard(r) {
  const find = async (text, tail, zh, en, ms = 3000) => {
    await r.click("#q", { move: 380 });
    await r.ev('document.getElementById("q").select()');
    await r.type(text, 70);
    await r.settle(200);
    const id = await r.idOf(tail);
    await r.click(row(id) + " td.ck input");
    await r.snap(350);
    await r.click(row(id) + " .nm", { move: 300 });
    await r.settle(450);
    await r.reveal(row(id) + " + tr.detail", { at: "end", pad: 18, ms: 300 });
    await r.cap(zh, en);
    await r.hold(ms);
  };
  await r.cap("有些东西，diskwise 不会让你在这里删", "Some things diskwise will not let you delete here");
  await r.reveal("#listcard", { at: "start", ms: 700 });
  await r.click("#tabs button:last-child");
  await r.settle(250);
  await r.hold(900);
  await find("thesis", "/Documents/thesis", "<b>保护名单</b>里的目录：勾选框是灰的，点了也没用", "Folders on your <b>protect list</b>: the checkbox is disabled");
  await find("Photos Library", ".photoslibrary", "<b>照片图库</b>：直接挪走会弄坏，只能在“照片”里删", "<b>Photos library</b>: moving it would break it; delete inside Photos");
  await find("CloudDocs", "com~apple~CloudDocs", "<b>iCloud 云盘</b>：这里删了，云端和别的设备也跟着没", "<b>iCloud Drive</b>: deleting here deletes it in the cloud and on other devices", 3400);
  await r.cap("密钥、邮件和信息、AI 工具的历史记录也在内置的不可删名单里", "Keys, Mail and Messages, and AI tool history are on the built-in never-delete list too");
  await r.hold(3200);
}

// 五、面积图
async function map(r) {
  const pt = (tail, leaf) => r.ev(`(() => { const q = S.rects.find((q) => q.leaf === ${leaf} && q.path.join("/").endsWith(${JSON.stringify(tail)})); if (!q) return null;
    const m = document.getElementById("map").getBoundingClientRect(); return { x: m.x + q.x + Math.min(q.w / 2, ${leaf ? 9999 : 60}), y: m.y + q.y + ${leaf ? "q.h * 0.62" : 9} }; })()`);
  const hover = async (tail, ms, leaf = true) => { const q = await pt(tail, leaf); if (!q) { r.p.problems.push("面积图里找不到 " + tail); return; } await r.moveTo(q.x, q.y, 560); await r.settle(160); await r.hold(ms); };
  await r.cap("空间都在哪：方块越大占得越多，<b>紫色越深越有把握能删</b>", "Where the space is: bigger box, more space; <b>darker violet, safer to delete</b>");
  await r.reveal("#crumbs", { at: "start", pad: 10, ms: 700 });
  await r.hold(2600);
  await r.cap("停在一块上：它是什么、能不能删、能腾出多少", "Hover a box: what it is, whether it can go, how much it frees");
  await hover("api-server/target", 2200);
  await hover("Photos Library.photoslibrary", 2000);
  await r.cap("点目录名，钻进去看", "Click a folder name to go inside");
  const d = await pt("Library/Developer", false);
  await r.clickAt(d.x, d.y);
  await r.settle(500);
  await r.hold(1800);
  await hover("ShopApp-bxkqnthzwyfdqe", 2000);
  await r.cap("点一块，直接跳到列表里对应的那一条", "Click a box to jump to its row in the list");
  const f = await pt("17.5 (21F90) arm64e", true);
  await r.clickAt(f.x, f.y);
  await r.settle(1100);
  await r.hold(3200);
}

// 六、终端：不开网页也能看
async function term(r) {
  const run = (args) => execFileSync(r.bin, ["demo", "--report", "--lang", r.lang, ...args], { encoding: "utf8" }).trimEnd();
  const out1 = run(["--top", "8"]);
  // 和 jq 打出来的一样：两格缩进，键的顺序不变
  const out2 = JSON.stringify(JSON.parse(run(["--json", "--top", "1"])).buckets[0], null, 2);
  const show = (blocks, typing) => r.ev(`__term(${JSON.stringify(blocks)}, ${typing})`);
  const typeCmd = async (cmd) => { for (let i = 1; i <= cmd.length; i++) { await show([{ cmd: cmd.slice(0, i) }], true); await r.snap(cmd[i - 1] === " " ? 110 : 62); } await r.snap(380); };
  await r.ev("document.getElementById('__cur').style.display = 'none'");
  await r.cap("不想开网页？终端里一行命令", "Prefer the terminal? One command");
  await show([{ cmd: "" }], true);
  await r.hold(1100);
  await typeCmd("diskwise report --top 8");
  await show([{ cmd: "diskwise report --top 8", out: out1 }, { cmd: "" }], true);
  await r.cap("每一组两个数：<b>能腾出</b>的，和账面的", "Two numbers per verdict: what it <b>frees</b>, and its listed size");
  await r.hold(5600);
  await r.cap("加上 --json，给脚本和 AI agent 用", "Add --json for scripts and AI agents");
  await show([{ cmd: "" }], true);
  await r.hold(700);
  const c2 = "diskwise report --json | jq '.buckets[0]'";
  await typeCmd(c2);
  await show([{ cmd: c2, out: out2 }, { cmd: "" }], true);
  await r.hold(4200);
}
term.page = "term.html";

export const scenes = { clean, "honest-numbers": honest, undo, guardrails: guard, treemap: map, terminal: term };
