# diskwise

**看清 Mac 的磁盘被什么占了、删掉它到底能腾出多少；删错了，原样放回。**

[English](README.md) · [![CI](https://github.com/boots-coder/diskwise/actions/workflows/ci.yml/badge.svg)](https://github.com/boots-coder/diskwise/actions/workflows/ci.yml)

![勾选可放心删的条目，移到废纸篓，彻底删除，对比预计和实测](docs/demo/clean-zh.gif)

多数磁盘清理工具把目录的大小当成“删掉能腾出的空间”。在 APFS 上这个数经常不对：克隆文件和硬链接共用磁盘块，一个账面 12.6 GB 的缓存，单独删掉可能只腾出 2.7 GB。其中不少工具还是直接删除，删了就没了。

diskwise 有两点不一样：

- **说真话。** 每一条都有两个数：账面占用，和删掉它实际能腾出的空间。勾选几条，给出的是“一起删”能腾出多少。真正删除之后再量一次可用空间，把预计和实测并排给你看。
- **删不坏。** 清理不会直接删除任何东西。条目只移到废纸篓，每一步先记进撤销清单，一键放回原处。

本页所有动图都是在 `diskwise demo` 里录的：那是工具自带的一块编出来的盘。

## 安装

需要 macOS（APFS），Apple 芯片和 Intel 都可以。

用 Homebrew：

```sh
brew tap boots-coder/diskwise https://github.com/boots-coder/diskwise
brew install boots-coder/diskwise/diskwise
```

第二行要写全名：新版 Homebrew 只在你写出全名（或者先 `brew trust`）时，才肯加载第三方 tap 里的配方。

或者用 Rust 工具链从源码编译：

```sh
git clone https://github.com/boots-coder/diskwise.git && cd diskwise
cargo build --release    # 编出来的程序在 target/release/diskwise
```

然后：

```sh
diskwise demo    # 一块编出来的盘：不读也不动你的磁盘
diskwise         # 扫描你的磁盘，打开本地网页
```

网页只在 `127.0.0.1` 上能打开。想扫全，请给终端打开“完全磁盘访问权限”（系统设置 → 隐私与安全性）；没开的话 macOS 会藏起一部分目录，diskwise 会告诉你有多少个读不了。

## 账面大小不等于能腾出的空间

![账面 12.6 GB 的 uv 缓存单独删只能腾出 2.7 GB，因为它和两个虚拟环境共用磁盘块](docs/demo/honest-numbers-zh.gif)

`uv`、`pnpm`、`cp -c` 和访达的“复制”都会产生 APFS 克隆或硬链接：几个文件，同一批磁盘块。只删其中一个，磁盘块还被别的占着。

diskwise 扫描时读出每个文件的克隆和链接信息，给每一条算出：

- **能腾出**：只删这一条，磁盘上实际多出来的空间。
- **占用**：账面大小，共用的磁盘块也算在里面。
- **和谁共用**：还要连哪几条一起删，共用的那部分才腾得出。

底部的操作条显示的，永远是你勾选的这些“一起删”的数。

## 不会误删

![两条移到废纸篓，再放回原处](docs/demo/undo-zh.gif)

- **只移到废纸篓。** 清理用一次原子的重命名把条目挪进废纸篓，绝不覆盖里面已有的东西。
- **撤销清单。** 每一步动手之前先记账。可以整批撤销，也可以只放回一条；在网页上点，或者运行 `diskwise undo last`。
- **动手前再看一眼。** 挪之前逐条重新检查：还在不在、还是不是原来那种东西、扫描之后有没有被改过、里面有没有程序在运行、所属的应用是不是开着。不过关的跳过，并写明原因。
- **彻底删除是单独的一步。** 废纸篓里的东西照样占地方。确认没问题之后，“彻底删除”要连点两次，只删 diskwise 自己移进去的那些，删完实测到底腾出了多少。

![保护名单里的目录、照片图库、iCloud 云盘都勾不上](docs/demo/guardrails-zh.gif)

有些东西在 diskwise 里根本清理不了：

- 保护名单（`protect.txt`）里的目录；
- 密钥和凭据：`~/.ssh`、`~/.gnupg`、`~/.aws`、`~/.kube`、`~/.config`、钥匙串；
- 云盘同步目录（iCloud 云盘、`~/Library/CloudStorage`）：本地一删，云端那份也跟着删；
- 只该由所属应用来改的资料库：照片、邮件、信息、日历、通讯录；
- AI 编程工具的历史记录：`~/.claude`、`~/.codex`；
- 系统区域、其他用户的文件，以及 `~/Documents` 这样的整个顶层目录。

## 空间都在哪

![在面积图上悬停、点击](docs/demo/treemap-zh.gif)

方块越大占得越多；紫色越深，越有把握能删，灰色的不是候选。点目录名钻进去，点一块跳到列表里对应的那一条。

每一条都写明它是什么、怎么删才对（比如 `ollama rm`，或者“在‘照片’应用里删”），以及为什么这么判断：命中了哪条规则、上次什么时候用过、所在的 git 仓库有没有推到远端。

## 终端里用

![终端里运行 diskwise report，再用 JSON 输出同一份数据](docs/demo/terminal-zh.gif)

| 命令 | 作用 |
| --- | --- |
| `diskwise` | 打开本地网页；还没有扫描结果就先扫一遍 |
| `diskwise scan` | 重新扫描，并打印摘要 |
| `diskwise report [--top N] [--by-size] [--json]` | 用上次的扫描结果打印摘要 |
| `diskwise history` | 查看清理记录（撤销清单） |
| `diskwise undo <id\|last>` | 把一批还在废纸篓里的东西放回原处 |
| `diskwise demo [--report]` | 在一块编出来的盘上试所有功能 |

通用参数：`--root 路径`、`--port N`、`--no-open`、`--lang en|zh`。

## 猜不认识的文件是什么（可选，试验性）

规则能认出缓存、构建产物、依赖包、下载的模型、安装包等等。规则认不出来的大块，可以把它的元信息（路径、名字、大小、时间、文件类型）交给语言模型，问它多半是什么。

- 开跑前按实际条数报价，点了才发。
- 兼容 OpenAI 接口的服务都能用，包括本机的；用本机服务时，什么都不出这台 Mac。
- `local-only.txt` 里的目录，以及聊天、邮件、照片、浏览器数据，永远不会发出去。

这部分还没有在真实接口上跑过，请当作试验功能。

## 数据放在哪

扫描结果、撤销清单和设置都在 `~/.diskwise/` 下（从源码目录运行时，在源码旁边的 `data/` 和 `config/`）。diskwise 永远不会清理它自己的目录。

## 开发

```sh
cargo test
```

端到端测试会在临时目录里造一个假的个人目录，让真正的程序对着它跑一遍：扫描、清理、放回、彻底删除。它不读也不动你自己的文件和废纸篓。每次推送，CI 都会跑一遍。

推一个 `v0.1.0` 这样的标签，就会编出通用二进制、发布成一个版本，并把 Homebrew 配方指向它。

## 现状

还在早期，先在一台 Mac 上打磨。接下来要做：能分享的摘要图、把内容相同的文件变成 APFS 克隆（而不是删掉）。

## 许可证

[MIT](LICENSE)
