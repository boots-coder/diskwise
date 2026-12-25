//! 第一层：规则。认得出来的东西（缓存、依赖、构建产物、安装包……）直接给结论，不用问模型。
//!
//! 两种规则：
//!   Unit —— 这个路径整体是一件东西，给出结论，不再往里拆；
//!   Zone —— 这个路径是一片区域，往里拆，里面认不出来的东西沿用这片区域的说法。

use crate::scan::*;
use crate::tree::Node;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Kind {
    Unit,
    Zone,
}
use Kind::*;

/// 一段给人看的文字的两种语言：(中文, English)
#[derive(Clone, Copy, Debug)]
pub struct T(pub &'static str, pub &'static str);
impl T {
    pub fn get(&self) -> &'static str {
        crate::tr!(self.0, self.1)
    }
}

/// 只走本地规则，路径和内容都不发给云端模型
pub const L: u8 = 1;
/// 规则说不准，值得让模型看一眼
pub const A: u8 = 2;
/// 用户自己的项目区：node_modules、.venv 之类的规则只在这里生效
pub const P: u8 = 4;
/// 系统或别的用户的区域，只展示，不建议动
pub const S: u8 = 8;

#[derive(Clone, Debug)]
pub struct V {
    /// 命中的规则，空串 = 没有规则
    pub rule: String,
    pub cat: &'static str,
    /// 删了没损失的把握，0 到 1
    pub conf: f32,
    pub what: String,
    pub how: String,
    pub flags: u8,
}

impl V {
    pub fn local(&self) -> bool {
        self.flags & L != 0
    }
    pub fn ai(&self) -> bool {
        self.flags & A != 0
    }
    pub fn proj(&self) -> bool {
        self.flags & P != 0
    }
    pub fn sys(&self) -> bool {
        self.flags & S != 0
    }
}

/// 一条路径规则：(路径模式, Unit / Zone, 类别, 把握, 是什么, 怎么处理, 标记)。
/// 类别是代码里的键，只写中文；“是什么”“怎么处理”两种语言都写，用的时候再按当前语言取。
type R = (&'static str, Kind, &'static str, f32, T, T, u8);

const REBUILD: T = T("应用会自己重建，最多下次打开慢一点", "The app rebuilds it; at most the next launch is a bit slower");
const IN_APP: T = T("在应用自己的设置里清理；应用已经卸载的话可以整个删", "Clean it up in the app's own settings; if the app is already uninstalled, it can be deleted entirely");

/// “~” 开头是相对个人目录，“/” 开头是绝对路径；“*” 匹配一级目录名；“{name}” 换成最后一级的名字。
/// 同时命中多条时，写得最具体（非通配的级数最多）的那条生效。
/// 两种语言里的 “{name}”“{up2}”“{up3}” 要写得一样。
pub const RULES: &[R] = &[
    // ---- 废纸篓 ----
    ("~/.Trash", Unit, "废纸篓", 0.97, T("废纸篓里的东西", "Items in the Trash"), T("清空废纸篓就行", "Just empty the Trash"), 0),
    // ---- 缓存、日志 ----
    ("~/Library/Caches", Zone, "缓存", 0.93, T("各个应用的缓存", "App caches"), REBUILD, 0),
    ("~/Library/Caches/*", Unit, "缓存", 0.93, T("{name} 的缓存", "{name} cache"), REBUILD, 0),
    ("~/Library/Logs", Zone, "日志", 0.92, T("各个应用的日志", "App logs"), T("删了不影响使用", "Can be deleted without affecting normal use"), 0),
    ("~/Library/Logs/*", Unit, "日志", 0.92, T("{name} 的日志", "{name} logs"), T("删了不影响使用", "Can be deleted without affecting normal use"), 0),
    ("~/.cache", Zone, "缓存", 0.85, T("命令行工具的缓存", "Caches of command-line tools"), T("工具会自己重建", "Rebuilt automatically by the tool"), 0),
    ("~/.cache/*", Unit, "缓存", 0.85, T("{name} 的缓存", "{name} cache"), T("工具会自己重建", "Rebuilt automatically by the tool"), 0),
    ("~/.cache/pip", Unit, "缓存", 0.97, T("pip 的下载缓存", "pip's download cache"), T("pip cache purge；下次安装自动重新下载", "Run pip cache purge; packages are downloaded again on the next install"), 0),
    ("~/.cache/uv", Unit, "缓存", 0.85, T("uv 的包缓存", "uv's package cache"), T("uv cache clean；注意各项目的 .venv 可能和它共用磁盘块，实际能腾出的空间看两边一起", "Run uv cache clean; note that each project's .venv may share disk blocks with it, so how much space this frees depends on both together"), 0),
    ("~/.cache/huggingface", Zone, "模型缓存", 0.75, T("Hugging Face 的缓存", "Hugging Face cache"), T("用到时会自动重新下载，要流量和时间", "Downloaded again automatically when needed, which takes bandwidth and time"), 0),
    ("~/.cache/huggingface/*", Unit, "模型缓存", 0.75, T("Hugging Face 的 {name} 缓存", "Hugging Face {name} cache"), T("用到时会自动重新下载，要流量和时间", "Downloaded again automatically when needed, which takes bandwidth and time"), 0),
    ("~/.cache/huggingface/hub", Zone, "模型缓存", 0.72, T("Hugging Face 下载的模型和数据集", "Models and datasets downloaded by Hugging Face"), T("用到时会自动重新下载，要流量和时间", "Downloaded again automatically when needed, which takes bandwidth and time"), 0),
    ("~/.cache/huggingface/hub/*", Unit, "模型缓存", 0.72, T("Hugging Face 缓存：{name}", "Hugging Face cache: {name}"), T("用到时会自动重新下载，要流量和时间；huggingface-cli delete-cache 可以挑着删", "Downloaded again automatically when needed, which takes bandwidth and time; huggingface-cli delete-cache lets you pick what to delete"), 0),
    ("~/.cache/huggingface/datasets", Zone, "模型缓存", 0.72, T("Hugging Face 数据集缓存", "Hugging Face datasets cache"), T("用到时会重新下载、重新处理", "Downloaded and processed again when needed"), 0),
    ("~/.cache/huggingface/datasets/*", Unit, "模型缓存", 0.72, T("Hugging Face 数据集缓存：{name}", "Hugging Face datasets cache: {name}"), T("用到时会重新下载、重新处理", "Downloaded and processed again when needed"), 0),
    ("~/.cache/modelscope", Zone, "模型缓存", 0.72, T("ModelScope 的缓存", "ModelScope cache"), T("用到时会自动重新下载", "Downloaded again automatically when needed"), 0),
    ("~/.cache/modelscope/*", Unit, "模型缓存", 0.72, T("ModelScope 的 {name} 缓存", "ModelScope {name} cache"), T("用到时会自动重新下载", "Downloaded again automatically when needed"), 0),
    ("~/.cache/modelscope/hub", Zone, "模型缓存", 0.72, T("ModelScope 下载的模型", "Models downloaded by ModelScope"), T("用到时会自动重新下载", "Downloaded again automatically when needed"), 0),
    ("~/.cache/modelscope/hub/*", Zone, "模型缓存", 0.72, T("ModelScope 下载的模型", "Models downloaded by ModelScope"), T("用到时会自动重新下载", "Downloaded again automatically when needed"), 0),
    ("~/.cache/modelscope/hub/*/*", Unit, "模型缓存", 0.72, T("ModelScope 缓存：{name}", "ModelScope cache: {name}"), T("用到时会自动重新下载", "Downloaded again automatically when needed"), 0),
    ("~/.cache/torch", Zone, "模型缓存", 0.8, T("PyTorch 下载的预训练权重", "Pretrained weights downloaded by PyTorch"), T("用到时会自动重新下载", "Downloaded again automatically when needed"), 0),
    ("~/.cache/torch/*", Unit, "模型缓存", 0.8, T("PyTorch 的 {name} 缓存", "PyTorch {name} cache"), T("用到时会自动重新下载", "Downloaded again automatically when needed"), 0),
    ("~/.torch", Unit, "模型缓存", 0.8, T("旧版 PyTorch 下载的预训练权重", "Pretrained weights downloaded by older PyTorch versions"), T("用到时会自动重新下载", "Downloaded again automatically when needed"), 0),
    ("~/.keras", Unit, "模型缓存", 0.8, T("Keras 下载的数据集和权重", "Datasets and weights downloaded by Keras"), T("用到时会自动重新下载", "Downloaded again automatically when needed"), 0),
    ("~/.dgl", Unit, "模型缓存", 0.8, T("DGL 下载的图数据集", "Graph datasets downloaded by DGL"), T("用到时会自动重新下载", "Downloaded again automatically when needed"), 0),
    ("~/.astropy", Unit, "缓存", 0.8, T("astropy 的下载缓存", "astropy's download cache"), T("用到时会自动重新下载", "Downloaded again automatically when needed"), 0),
    ("~/.wdm", Unit, "缓存", 0.9, T("webdriver-manager 下载的浏览器驱动", "Browser drivers downloaded by webdriver-manager"), T("用到时会自动重新下载", "Downloaded again automatically when needed"), 0),
    ("~/nltk_data", Unit, "模型缓存", 0.8, T("NLTK 下载的语料", "Corpora downloaded by NLTK"), T("nltk.download 可以重新下载", "Download again with nltk.download"), 0),
    ("~/.ollama/models", Unit, "模型缓存", 0.6, T("Ollama 下载的模型", "Models downloaded by Ollama"), T("ollama list 看有哪些，ollama rm 挑着删；需要时 ollama pull 重新下载", "Run ollama list to see what is there and ollama rm to delete the ones you pick; ollama pull downloads them again when needed"), 0),
    ("~/.lmstudio", Zone, "模型缓存", 0.5, T("LM Studio 的数据", "LM Studio data"), T("在 LM Studio 的 My Models 里删", "Delete in LM Studio under My Models"), 0),
    ("~/.lmstudio/models", Zone, "模型缓存", 0.6, T("LM Studio 下载的模型", "Models downloaded by LM Studio"), T("在 LM Studio 的 My Models 里删；需要时重新下载", "Delete in LM Studio under My Models; download again when needed"), 0),
    ("~/.lmstudio/models/*", Zone, "模型缓存", 0.6, T("LM Studio 下载的模型", "Models downloaded by LM Studio"), T("在 LM Studio 的 My Models 里删；需要时重新下载", "Delete in LM Studio under My Models; download again when needed"), 0),
    ("~/.lmstudio/models/*/*", Unit, "模型缓存", 0.6, T("LM Studio 下载的模型：{name}", "Model downloaded by LM Studio: {name}"), T("在 LM Studio 的 My Models 里删；需要时重新下载", "Delete in LM Studio under My Models; download again when needed"), 0),
    // ---- 语言工具链和包管理器 ----
    ("~/.npm", Zone, "缓存", 0.85, T("npm 的缓存和日志", "npm's cache and logs"), T("npm cache clean --force", "Run npm cache clean --force"), 0),
    ("~/.npm/_cacache", Unit, "缓存", 0.97, T("npm 的下载缓存", "npm's download cache"), T("npm cache clean --force；下次安装自动重新下载", "Run npm cache clean --force; packages are downloaded again on the next install"), 0),
    ("~/.npm/_npx", Unit, "缓存", 0.9, T("npx 临时装的包", "Packages npx installed temporarily"), T("下次 npx 会重新下载", "npx downloads them again next time"), 0),
    ("~/.bun/install/cache", Unit, "缓存", 0.95, T("bun 的下载缓存", "bun's download cache"), T("bun pm cache rm", "Run bun pm cache rm"), 0),
    ("~/.yarn/berry/cache", Unit, "缓存", 0.95, T("yarn 的下载缓存", "yarn's download cache"), T("yarn cache clean", "Run yarn cache clean"), 0),
    ("~/Library/pnpm/store", Unit, "缓存", 0.8, T("pnpm 的全局包仓库", "pnpm's global package store"), T("pnpm store prune；各项目的 node_modules 是从这里硬链接出去的", "Run pnpm store prune; each project's node_modules is hard-linked from here"), 0),
    ("~/.cargo", Zone, "开发工具", 0.1, T("Rust 的 cargo 目录", "Rust's cargo folder"), T("", ""), 0),
    ("~/.cargo/registry", Unit, "缓存", 0.93, T("cargo 下载的依赖源码", "Dependency sources downloaded by cargo"), T("下次编译自动重新下载", "Downloaded again automatically on the next build"), 0),
    ("~/.cargo/git", Unit, "缓存", 0.9, T("cargo 拉下来的 git 依赖", "Git dependencies fetched by cargo"), T("下次编译自动重新拉", "Fetched again automatically on the next build"), 0),
    ("~/.rustup", Zone, "开发工具", 0.1, T("Rust 工具链管理器", "Rust toolchain manager"), T("", ""), 0),
    ("~/.rustup/toolchains", Zone, "开发工具", 0.3, T("Rust 工具链", "Rust toolchains"), T("rustup toolchain list 看有哪些", "Run rustup toolchain list to see what is installed"), 0),
    ("~/.rustup/toolchains/*", Unit, "开发工具", 0.3, T("Rust 工具链 {name}", "Rust toolchain {name}"), T("rustup toolchain uninstall {name}；要用再 install", "Run rustup toolchain uninstall {name}; install it again when needed"), 0),
    ("~/go/pkg/mod", Unit, "缓存", 0.9, T("Go 模块缓存", "Go module cache"), T("go clean -modcache；下次编译自动重新下载", "Run go clean -modcache; modules are downloaded again on the next build"), 0),
    ("~/.gradle", Zone, "缓存", 0.6, T("Gradle 的数据", "Gradle data"), T("", ""), 0),
    ("~/.gradle/caches", Unit, "缓存", 0.9, T("Gradle 的依赖和构建缓存", "Gradle's dependency and build caches"), T("下次构建自动重新下载", "Downloaded again automatically on the next build"), 0),
    ("~/.gradle/wrapper", Unit, "缓存", 0.85, T("Gradle 各版本的发行包", "Gradle distributions, one per version"), T("下次构建自动重新下载", "Downloaded again automatically on the next build"), 0),
    ("~/.gradle/daemon", Unit, "日志", 0.9, T("Gradle 守护进程的日志", "Gradle daemon logs"), T("删了不影响使用", "Can be deleted without affecting normal use"), 0),
    ("~/.m2/repository", Unit, "缓存", 0.88, T("Maven 本地仓库", "Maven local repository"), T("下次构建自动重新下载（自己 install 进去的私有包除外）", "Downloaded again automatically on the next build (except private packages you installed into it yourself)"), 0),
    ("~/.nvm", Zone, "开发工具", 0.1, T("nvm 管理的 Node.js", "Node.js managed by nvm"), T("", ""), 0),
    ("~/.nvm/.cache", Unit, "缓存", 0.95, T("nvm 的下载缓存", "nvm's download cache"), T("nvm cache clear", "Run nvm cache clear"), 0),
    ("~/.nvm/versions", Zone, "开发工具", 0.25, T("nvm 装的 Node.js 版本", "Node.js versions installed by nvm"), T("nvm ls 看有哪些", "Run nvm ls to see what is installed"), 0),
    ("~/.nvm/versions/node", Zone, "开发工具", 0.25, T("nvm 装的 Node.js 版本", "Node.js versions installed by nvm"), T("nvm ls 看有哪些", "Run nvm ls to see what is installed"), 0),
    ("~/.nvm/versions/node/*", Unit, "开发工具", 0.25, T("Node.js {name}", "Node.js {name}"), T("nvm uninstall {name}；全局装在这个版本下的包会一起没", "Run nvm uninstall {name}; packages installed globally under this version go with it"), 0),
    ("~/.pyenv/versions/*", Unit, "开发工具", 0.25, T("pyenv 装的 Python {name}", "Python {name} installed by pyenv"), T("pyenv uninstall {name}", "Run pyenv uninstall {name}"), 0),
    ("~/.conda/pkgs", Unit, "缓存", 0.9, T("conda 的包缓存", "conda's package cache"), T("conda clean --all", "Run conda clean --all"), 0),
    ("~/.conda/envs", Zone, "依赖环境", 0.4, T("conda 环境", "conda environments"), T("conda env list 看有哪些", "Run conda env list to see what is there"), 0),
    ("~/.conda/envs/*", Unit, "依赖环境", 0.4, T("conda 环境 {name}", "conda environment {name}"), T("conda env remove -n {name}；重建要重新装包", "Run conda env remove -n {name}; rebuilding it means installing the packages again"), 0),
    ("~/.hvigor", Unit, "缓存", 0.8, T("鸿蒙构建工具 hvigor 的缓存", "Cache of hvigor, the HarmonyOS build tool"), T("下次构建自动重建", "Rebuilt automatically on the next build"), 0),
    ("~/.ohpm", Unit, "缓存", 0.8, T("鸿蒙包管理器 ohpm 的缓存", "Cache of ohpm, the HarmonyOS package manager"), T("下次安装自动重新下载", "Downloaded again automatically on the next install"), 0),
    ("~/.texlive2024", Unit, "缓存", 0.8, T("TeX Live 的字体和格式缓存", "TeX Live's font and format caches"), T("编译时自动重建", "Rebuilt automatically when you compile"), 0),
    ("~/.swiftpm", Unit, "缓存", 0.8, T("Swift 包管理器的缓存", "Swift Package Manager cache"), T("下次构建自动重新下载", "Downloaded again automatically on the next build"), 0),
    // ---- Xcode、模拟器、Android ----
    ("~/Library/Developer", Zone, "开发工具", 0.2, T("Xcode 等开发工具的数据", "Data of Xcode and other dev tools"), T("", ""), A),
    ("~/Library/Developer/Xcode/DerivedData", Zone, "构建产物", 0.95, T("Xcode 的编译中间产物", "Xcode's intermediate build files"), T("下次编译自动重建", "Rebuilt automatically on the next build"), 0),
    ("~/Library/Developer/Xcode/DerivedData/*", Unit, "构建产物", 0.95, T("Xcode 编译 {name} 的中间产物", "Xcode's intermediate build files for {name}"), T("下次编译自动重建", "Rebuilt automatically on the next build"), 0),
    ("~/Library/Developer/Xcode/iOS DeviceSupport", Zone, "开发工具", 0.9, T("真机调试用的系统符号", "System symbols for debugging on physical devices"), T("再连同一系统版本的设备时 Xcode 会重新生成", "Xcode generates them again when a device with the same OS version is connected"), 0),
    ("~/Library/Developer/Xcode/iOS DeviceSupport/*", Unit, "开发工具", 0.9, T("真机调试符号：{name}", "Device debug symbols: {name}"), T("再连同一系统版本的设备时 Xcode 会重新生成", "Xcode generates them again when a device with the same OS version is connected"), 0),
    ("~/Library/Developer/Xcode/Archives", Zone, "构建产物", 0.45, T("Xcode 的打包归档", "Xcode archives"), T("发布过的版本建议留着，解析崩溃日志要用里面的符号", "Keep the archives of released versions; their symbols are needed to symbolicate crash logs"), 0),
    ("~/Library/Developer/Xcode/Archives/*", Unit, "构建产物", 0.45, T("Xcode 打包归档：{name}", "Xcode archive: {name}"), T("发布过的版本建议留着，解析崩溃日志要用里面的符号", "Keep the archives of released versions; their symbols are needed to symbolicate crash logs"), 0),
    ("~/Library/Developer/Xcode/UserData/Previews", Unit, "缓存", 0.9, T("SwiftUI 预览用的模拟器数据", "Simulator data used by SwiftUI previews"), T("自动重建", "Rebuilt automatically"), 0),
    ("~/Library/Developer/CoreSimulator/Caches", Unit, "缓存", 0.95, T("模拟器缓存", "Simulator caches"), T("自动重建", "Rebuilt automatically"), 0),
    ("~/Library/Developer/CoreSimulator/Devices", Zone, "开发工具", 0.55, T("iOS 模拟器", "iOS simulators"), T("xcrun simctl delete unavailable 可以清掉已经用不了的", "Run xcrun simctl delete unavailable to remove the ones that no longer work"), 0),
    ("~/Library/Developer/CoreSimulator/Devices/*", Unit, "开发工具", 0.55, T("一台 iOS 模拟器", "One iOS simulator"), T("xcrun simctl delete unavailable 清掉已经用不了的；模拟器可以重建，但里面装的 App 和数据会丢", "Run xcrun simctl delete unavailable to remove the ones that no longer work; a simulator can be recreated, but the apps and data inside it are lost"), 0),
    ("/Library/Developer", Zone, "开发工具", 0.15, T("Xcode 等开发工具的系统级数据", "System-wide data of Xcode and other dev tools"), T("", ""), 0),
    ("/Library/Developer/CoreSimulator", Zone, "开发工具", 0.5, T("模拟器运行时", "Simulator runtimes"), T("Xcode → Settings → Platforms 里删掉不用的系统版本", "In Xcode → Settings → Platforms, delete the OS versions you do not use"), 0),
    ("/Library/Developer/CoreSimulator/*", Unit, "开发工具", 0.5, T("模拟器运行时（{name}）", "Simulator runtimes ({name})"), T("Xcode → Settings → Platforms 里删掉不用的系统版本；需要时再下载", "In Xcode → Settings → Platforms, delete the OS versions you do not use; download them again when needed"), 0),
    ("/Library/Developer/CommandLineTools", Unit, "开发工具", 0.03, T("Xcode 命令行工具", "Xcode Command Line Tools"), T("git、clang 都靠它，别删", "git and clang depend on it; do not delete"), 0),
    ("~/Library/Android/sdk", Zone, "开发工具", 0.35, T("Android SDK", "Android SDK"), T("Android Studio 的 SDK Manager 里管理", "Manage it in Android Studio's SDK Manager"), 0),
    ("~/Library/Android/sdk/*", Unit, "开发工具", 0.35, T("Android SDK 的 {name}", "Android SDK {name}"), T("Android Studio 的 SDK Manager 里可以卸载、重新下载", "Can be uninstalled and downloaded again in Android Studio's SDK Manager"), 0),
    ("~/.android/avd", Zone, "开发工具", 0.5, T("Android 模拟器", "Android emulators"), T("Android Studio 的 Device Manager 里管理", "Manage them in Android Studio's Device Manager"), 0),
    ("~/.android/avd/*", Unit, "开发工具", 0.5, T("Android 模拟器 {name}", "Android emulator {name}"), T("Android Studio 的 Device Manager 里删；里面的数据会丢", "Delete it in Android Studio's Device Manager; the data inside is lost"), 0),
    ("~/.Huawei", Zone, "开发工具", 0.3, T("华为 DevEco 的 SDK 和模拟器", "Huawei DevEco SDKs and emulators"), T("在 DevEco Studio 里管理", "Manage it in DevEco Studio"), A),
    // ---- 容器、虚拟机 ----
    ("~/Library/Containers/com.docker.docker", Unit, "容器与虚拟机", 0.25, T("Docker Desktop 的全部数据（镜像、容器、卷都在一个虚拟磁盘里）", "All Docker Desktop data (images, containers and volumes all live in one virtual disk)"), T("别直接删。docker system prune -a --volumes 清不用的，或在 Docker Desktop 的 Troubleshoot 里 Clean / Purge data", "Do not delete it directly. Run docker system prune -a --volumes to remove what is unused, or use Clean / Purge data under Troubleshoot in Docker Desktop"), 0),
    ("~/Library/Group Containers/group.com.docker", Unit, "容器与虚拟机", 0.25, T("Docker Desktop 的配置和数据", "Docker Desktop's config and data"), T("别直接删，在 Docker Desktop 里清", "Do not delete it directly; clean up inside Docker Desktop"), 0),
    ("~/.orbstack", Unit, "容器与虚拟机", 0.25, T("OrbStack 的数据（容器和虚拟机）", "OrbStack data (containers and VMs)"), T("别直接删，在 OrbStack 里清", "Do not delete it directly; clean up inside OrbStack"), 0),
    ("~/Library/Group Containers/HUAQ24HBR6.dev.orbstack", Unit, "容器与虚拟机", 0.25, T("OrbStack 的数据（容器和虚拟机）", "OrbStack data (containers and VMs)"), T("别直接删，在 OrbStack 里清", "Do not delete it directly; clean up inside OrbStack"), 0),
    ("~/.colima", Unit, "容器与虚拟机", 0.25, T("Colima 的虚拟机", "Colima VMs"), T("colima delete", "Run colima delete"), 0),
    ("~/.lima", Unit, "容器与虚拟机", 0.25, T("Lima 的虚拟机", "Lima VMs"), T("limactl delete", "Run limactl delete"), 0),
    // ---- 备份 ----
    ("~/Library/Application Support/MobileSync/Backup", Zone, "备份", 0.4, T("iPhone / iPad 的本机备份", "Local iPhone / iPad backups"), T("访达里连上设备 → 管理备份，在那里删", "In Finder, select the connected device → Manage Backups, and delete there"), L),
    ("~/Library/Application Support/MobileSync/Backup/*", Unit, "备份", 0.4, T("一份 iPhone / iPad 的本机备份", "One local iPhone / iPad backup"), T("访达里连上设备 → 管理备份，在那里删；删了这份备份就没了", "In Finder, select the connected device → Manage Backups, and delete there; once deleted, this backup is gone"), L),
    // ---- 聊天、邮件、照片、浏览器：只走本地规则，绝不发给云端 ----
    ("~/Library/Containers/com.tencent.xinWeChat", Unit, "聊天软件数据", 0.2, T("微信的聊天记录、图片、视频和文件", "WeChat's chat history, pictures, videos and files"), T("别在这里删。微信 → 设置 → 通用 → 存储空间，按聊天挑着清", "Do not delete it here. Use WeChat → Settings → General → Storage and clear it chat by chat"), L),
    ("~/Library/Containers/com.tencent.qq", Unit, "聊天软件数据", 0.2, T("QQ 的聊天记录和文件", "QQ's chat history and files"), T("别在这里删，在 QQ 的设置里清理", "Do not delete it here; clean it up in QQ's settings"), L),
    ("~/Library/Containers/com.tencent.WeWorkMac", Unit, "聊天软件数据", 0.2, T("企业微信的聊天记录和文件", "WeCom's chat history and files"), T("别在这里删，在企业微信的设置里清理", "Do not delete it here; clean it up in WeCom's settings"), L),
    ("~/Library/Group Containers/*.ru.keepcoder.Telegram", Unit, "聊天软件数据", 0.2, T("Telegram 的聊天缓存", "Telegram's chat cache"), T("在 Telegram 的设置 → 数据与存储里清", "Clear it in Telegram under Settings → Data and Storage"), L),
    ("~/Library/Application Support/LarkShell*", Zone, "聊天软件数据", 0.2, T("飞书的聊天记录、文件和缓存", "Lark (Feishu) chat history, files and cache"), T("在飞书的 设置 → 通用 → 存储空间 里清理", "Clean it up in Lark (Feishu) under Settings → General → Storage"), L),
    ("~/Library/Application Support/DingTalkMac", Zone, "聊天软件数据", 0.2, T("钉钉的聊天记录、文件和缓存", "DingTalk's chat history, files and cache"), T("在钉钉的设置里清理缓存", "Clear the cache in DingTalk's settings"), L),
    ("~/Library/Messages", Unit, "聊天软件数据", 0.05, T("“信息”的聊天记录和附件", "Chat history and attachments of the Messages app"), T("在“信息”应用里删对话或附件", "Delete conversations or attachments in the Messages app"), L),
    ("~/Library/Mail", Unit, "邮件", 0.05, T("“邮件”下载到本机的邮件和附件", "Mail and attachments downloaded to this Mac by the Mail app"), T("在“邮件”应用里管理", "Manage it in the Mail app"), L),
    ("~/Pictures/Photos Library.photoslibrary", Unit, "照片", 0.02, T("照片图库", "Photos library"), T("在“照片”应用里删；想省空间可以开 iCloud 照片的“优化 Mac 储存空间”", "Delete in the Photos app; to save space, turn on “Optimize Mac Storage” for iCloud Photos"), L),
    ("~/Library/Safari", Unit, "应用数据", 0.05, T("Safari 的浏览数据", "Safari's browsing data"), T("在 Safari 里清除历史记录和网站数据", "Clear history and website data in Safari"), L),
    ("~/Library/Application Support/Google/Chrome/OptGuideOnDeviceModel", Unit, "模型缓存", 0.8, T("Chrome 自带的本地 AI 模型（Gemini Nano）", "Chrome's built-in on-device AI model (Gemini Nano)"), T("删了 Chrome 需要时会重新下载；想彻底不要，在 chrome://flags 里关掉 Optimization Guide On Device Model", "If deleted, Chrome downloads it again when needed; to get rid of it for good, turn off Optimization Guide On Device Model in chrome://flags"), L),
    ("~/Library/Application Support/Google/Chrome", Zone, "应用数据", 0.1, T("Chrome 的浏览数据（历史、登录状态、扩展）", "Chrome's browsing data (history, logins, extensions)"), T("在 Chrome 的设置 → 清除浏览数据里清", "Clear it in Chrome under Settings → Clear browsing data"), L),
    ("~/Library/Application Support/Firefox", Zone, "应用数据", 0.1, T("Firefox 的浏览数据", "Firefox's browsing data"), T("在 Firefox 的设置里清", "Clear it in Firefox's settings"), L),
    ("~/Library/Application Support/Microsoft Edge", Zone, "应用数据", 0.1, T("Edge 的浏览数据", "Edge's browsing data"), T("在 Edge 的设置里清", "Clear it in Edge's settings"), L),
    ("~/Library/Keychains", Unit, "系统", 0.0, T("钥匙串（保存的密码）", "Keychains (saved passwords)"), T("别动", "Do not touch"), L | S),
    // ---- 云盘 ----
    ("~/Library/Mobile Documents", Zone, "云盘", 0.1, T("iCloud 云盘在本机的副本", "Local copy of iCloud Drive"), T("别直接删（云端也会删）。右键 → 移除下载，可以只留云端那份", "Do not delete it directly (the cloud copy would be deleted too). Right-click → Remove Download keeps only the cloud copy"), A),
    ("~/Library/CloudStorage", Zone, "云盘", 0.1, T("第三方云盘在本机的副本", "Local copies of third-party cloud drives"), T("别直接删（云端也会删），在云盘应用里设成只留云端", "Do not delete it directly (the cloud copy would be deleted too); set it to online-only in the cloud drive's app"), A),
    // ---- 应用 ----
    ("/Applications", Zone, "应用", 0.15, T("安装的应用", "Installed apps"), T("", ""), 0),
    ("/Applications/*", Unit, "应用", 0.15, T("应用：{name}", "App: {name}"), T("不用了可以卸载，需要时从 App Store 或官网重装", "Uninstall it if you no longer use it; reinstall from the App Store or the vendor's website when needed"), 0),
    ("~/Applications/*", Unit, "应用", 0.15, T("应用：{name}", "App: {name}"), T("不用了可以卸载，需要时重装", "Uninstall it if you no longer use it; reinstall when needed"), 0),
    // ---- 个人目录里的应用数据（兜底）----
    ("~/Library", Zone, "应用数据", 0.1, T("系统和应用存在个人目录下的数据", "Data the system and apps keep in your home folder"), T("", ""), 0),
    ("~/Library/*", Zone, "应用数据", 0.1, T("系统和应用的 {name} 数据", "System and app data: {name}"), T("", ""), 0),
    ("~/Library/Application Support", Zone, "应用数据", 0.12, T("各个应用的数据", "App data"), IN_APP, A),
    ("~/Library/Application Support/*", Zone, "应用数据", 0.12, T("{name} 的应用数据", "{name} app data"), IN_APP, A),
    ("~/Library/Containers", Zone, "应用数据", 0.12, T("各个沙盒应用的数据", "Data of sandboxed apps"), IN_APP, A),
    ("~/Library/Containers/*", Zone, "应用数据", 0.12, T("{name} 的应用数据", "{name} app data"), IN_APP, A),
    ("~/Library/Containers/*/Data/Library/Caches", Unit, "缓存", 0.92, T("{up3} 的缓存", "{up3} cache"), REBUILD, 0),
    ("~/Library/Containers/*/Data/tmp", Unit, "缓存", 0.8, T("{up2} 的临时文件", "{up2} temp files"), T("应用用完本该自己清的，删了一般没影响", "The app should have cleaned these up itself; deleting them is usually harmless"), 0),
    ("~/Library/Group Containers", Zone, "应用数据", 0.12, T("应用之间共享的数据", "Data shared between apps"), IN_APP, A),
    ("~/Library/Group Containers/*", Zone, "应用数据", 0.12, T("{name} 的共享数据", "{name} shared data"), IN_APP, A),
    ("~/Library/Group Containers/*/Library/Caches", Unit, "缓存", 0.92, T("{up2} 的缓存", "{up2} cache"), REBUILD, 0),
    // ---- 个人目录里的用户内容 ----
    ("~", Zone, "个人文件", 0.2, T("个人目录下的文件", "Files in your home folder"), T("", ""), A | P),
    ("~/Downloads", Zone, "下载", 0.35, T("下载目录里的东西", "Items in Downloads"), T("", ""), A | P),
    ("~/Desktop", Zone, "桌面", 0.2, T("桌面上的东西", "Items on the Desktop"), T("", ""), A | P),
    ("~/Documents", Zone, "文档", 0.15, T("文档目录里的东西", "Items in Documents"), T("", ""), A | P),
    ("~/Movies", Zone, "视频", 0.15, T("影片目录里的东西", "Items in Movies"), T("", ""), A),
    ("~/Music", Zone, "音乐", 0.1, T("音乐目录里的东西", "Items in Music"), T("", ""), A),
    ("~/Pictures", Zone, "图片", 0.1, T("图片目录里的东西", "Items in Pictures"), T("", ""), A),
    // ---- 系统区域：只展示 ----
    ("/Users", Zone, "其他用户", 0.0, T("各个用户的个人目录", "Home folders of all users"), T("", ""), S),
    ("/Users/*", Zone, "其他用户", 0.0, T("别的用户（{name}）的文件", "Files of another user ({name})"), T("", ""), S),
    ("/Users/Shared", Zone, "应用数据", 0.1, T("所有用户共享的文件", "Files shared by all users"), T("", ""), A),
    ("/Library", Zone, "系统", 0.05, T("系统级的应用支持文件", "System-wide app support files"), T("多数需要管理员权限，别随便动", "Most of it needs administrator rights; leave it alone unless you are sure"), S),
    ("/Library/Caches", Zone, "缓存", 0.8, T("系统级缓存", "System-wide caches"), T("需要管理员权限；会自动重建", "Needs administrator rights; rebuilt automatically"), 0),
    ("/Library/Caches/*", Unit, "缓存", 0.8, T("系统级缓存：{name}", "System-wide cache: {name}"), T("需要管理员权限；会自动重建", "Needs administrator rights; rebuilt automatically"), 0),
    ("/Library/Application Support", Zone, "应用数据", 0.08, T("系统级的应用数据", "System-wide app data"), T("", ""), S),
    ("/Library/Application Support/*", Zone, "应用数据", 0.08, T("{name} 的系统级数据", "{name} system-wide data"), T("", ""), S),
    ("/System", Zone, "系统", 0.0, T("系统文件", "System files"), T("别动", "Do not touch"), S),
    ("/System/Library/AssetsV2/*SimulatorRuntime", Unit, "开发工具", 0.5, T("模拟器运行时（iOS / watchOS 等的系统镜像）", "Simulator runtimes (system images for iOS, watchOS and so on)"), T("Xcode → Settings → Platforms 里删掉不用的系统版本；或 xcrun simctl runtime list 看、runtime delete 删。需要时再下载", "In Xcode → Settings → Platforms, delete the OS versions you do not use; or list them with xcrun simctl runtime list and remove them with runtime delete. Download them again when needed"), 0),
    ("/usr", Zone, "系统", 0.0, T("系统文件", "System files"), T("别动", "Do not touch"), S),
    ("/usr/local", Zone, "开发工具", 0.1, T("手动安装到 /usr/local 的软件", "Software installed manually into /usr/local"), T("", ""), 0),
    ("/usr/local/*", Zone, "开发工具", 0.1, T("/usr/local 下的 {name}", "{name} under /usr/local"), T("", ""), 0),
    ("/private", Zone, "系统", 0.0, T("系统的运行数据", "System runtime data"), T("别动", "Do not touch"), S),
    ("/private/var/vm", Unit, "系统", 0.0, T("休眠镜像和交换文件", "Sleep image and swap files"), T("系统自己管，别动", "Managed by the system; do not touch"), S),
    ("/private/var/folders", Zone, "临时文件", 0.3, T("系统给每个用户分的临时目录和缓存目录", "Per-user temp and cache folders assigned by the system"), T("重启后系统会自己清掉一部分", "The system clears part of it after a restart"), 0),
    ("/private/var/folders/*", Zone, "临时文件", 0.3, T("系统给每个用户分的临时目录和缓存目录", "Per-user temp and cache folders assigned by the system"), T("重启后系统会自己清掉一部分", "The system clears part of it after a restart"), 0),
    ("/private/var/folders/*/*", Zone, "临时文件", 0.3, T("系统给每个用户分的临时目录和缓存目录", "Per-user temp and cache folders assigned by the system"), T("重启后系统会自己清掉一部分", "The system clears part of it after a restart"), 0),
    ("/private/var/folders/*/*/T", Zone, "临时文件", 0.5, T("临时文件目录（$TMPDIR）", "Temp files folder ($TMPDIR)"), T("程序用完本该自己删；重启后系统也会清", "Programs should delete these when they are done; the system also clears them after a restart"), 0),
    ("/private/var/folders/*/*/T/*", Unit, "临时文件", 0.5, T("临时文件：{name}", "Temp files: {name}"), T("程序用完本该自己删。确认相关程序没在跑就能删；重启后系统也会清", "Programs should delete these when they are done. Can be deleted once the related program is not running; the system also clears them after a restart"), 0),
    ("/private/var/folders/*/*/T/pytest-of-*", Unit, "临时文件", 0.85, T("pytest 留下的临时目录（默认保留最近 3 次运行的）", "Temp folders left by pytest (by default it keeps the last 3 runs)"), T("没有 pytest 在跑就能删，下次运行会重建", "Can be deleted when pytest is not running; recreated on the next run"), 0),
    ("/private/var/folders/*/*/X/com.google.Chrome.code_sign_clone", Unit, "缓存", 0.85, T("Chrome 更新时给自己做的克隆副本", "Clones Chrome makes of itself when updating"), T("退出 Chrome 后可以删。它们和 Chrome 本体共用磁盘块，账面很大，实际腾出的空间会少得多", "Can be deleted after quitting Chrome. They share disk blocks with Chrome itself, so the listed size is large but deleting them frees far less"), 0),
    ("/private/var/folders/*/*/C", Zone, "缓存", 0.8, T("系统替各个程序保管的缓存", "Caches the system keeps on behalf of programs"), T("会自动重建", "Rebuilt automatically"), 0),
    ("/private/var/folders/*/*/C/*", Unit, "缓存", 0.8, T("{name} 的缓存（系统缓存目录）", "{name} cache (system cache folder)"), T("会自动重建", "Rebuilt automatically"), 0),
    ("/private/var/folders/*/*/X", Zone, "缓存", 0.6, T("系统替各个程序保管的缓存", "Caches the system keeps on behalf of programs"), T("会自动重建", "Rebuilt automatically"), 0),
    ("/private/var/folders/*/*/X/*", Unit, "缓存", 0.6, T("{name} 的缓存（系统缓存目录）", "{name} cache (system cache folder)"), T("会自动重建", "Rebuilt automatically"), 0),
    ("/private/var/db", Zone, "系统", 0.0, T("系统数据库", "System databases"), T("别动", "Do not touch"), S),
    ("/private/var/log", Unit, "日志", 0.5, T("系统日志", "System logs"), T("系统会自己轮替清理", "The system rotates and clears them on its own"), S),
    ("/private/tmp", Zone, "临时文件", 0.5, T("临时目录 /tmp", "Temp folder /tmp"), T("重启会清空；正在跑的程序可能在用", "Emptied on restart; running programs may be using it"), 0),
    ("/private/tmp/*", Unit, "临时文件", 0.5, T("临时文件：{name}", "Temp files: {name}"), T("程序用完本该自己删。确认相关程序没在跑就能删；重启会清空", "Programs should delete these when they are done. Can be deleted once the related program is not running; emptied on restart"), 0),
    ("/opt", Zone, "开发工具", 0.1, T("装在 /opt 下的软件", "Software installed under /opt"), T("", ""), 0),
    ("/opt/*", Zone, "开发工具", 0.1, T("装在 /opt 下的 {name}", "{name} installed under /opt"), T("", ""), 0),
    ("/opt/homebrew", Zone, "开发工具", 0.1, T("Homebrew 装的软件", "Software installed by Homebrew"), T("brew cleanup -s 清旧版本和下载缓存，brew autoremove 清没人用的依赖", "Run brew cleanup -s to remove old versions and the download cache, and brew autoremove to remove dependencies nothing uses"), 0),
    ("/opt/homebrew/Cellar", Zone, "开发工具", 0.15, T("Homebrew 装的软件", "Software installed by Homebrew"), T("brew cleanup -s 清旧版本和下载缓存，brew autoremove 清没人用的依赖", "Run brew cleanup -s to remove old versions and the download cache, and brew autoremove to remove dependencies nothing uses"), 0),
    ("/opt/homebrew/Cellar/*", Unit, "开发工具", 0.15, T("Homebrew 装的 {name}", "{name} installed by Homebrew"), T("brew uninstall {name}；brew cleanup 只清它的旧版本", "Run brew uninstall {name}; brew cleanup only removes its old versions"), 0),
    ("/opt/homebrew/Caskroom", Zone, "开发工具", 0.15, T("Homebrew Cask 装的应用", "Apps installed by Homebrew Cask"), T("brew uninstall --cask", "Run brew uninstall --cask"), 0),
    ("/opt/homebrew/Caskroom/*", Unit, "开发工具", 0.15, T("Homebrew Cask 装的 {name}", "{name} installed by Homebrew Cask"), T("brew uninstall --cask {name}", "Run brew uninstall --cask {name}"), 0),
    ("/cores", Zone, "缓存", 0.95, T("程序崩溃时留下的内存转储", "Core dumps left by crashed programs"), T("排查完崩溃就没用了", "No longer needed once the crash has been investigated"), 0),
    ("/cores/*", Unit, "缓存", 0.95, T("程序崩溃时留下的内存转储", "Core dumps left by crashed programs"), T("排查完崩溃就没用了", "No longer needed once the crash has been investigated"), 0),
];

pub struct Compiled {
    pub comps: Vec<&'static str>,
    pub literal: usize,
    pub r: &'static R,
}

pub fn compile(home: &str) -> Vec<Compiled> {
    let _ = home;
    RULES
        .iter()
        .map(|r| {
            let comps: Vec<&'static str> = r.0.split('/').filter(|c| !c.is_empty()).collect();
            let literal = comps.iter().filter(|c| !c.contains('*')).count();
            Compiled { comps, literal, r }
        })
        .collect()
}

fn comp_match(pat: &str, s: &str) -> bool {
    if pat == "*" {
        return true;
    }
    if let Some(suffix) = pat.strip_prefix('*') {
        return s.ends_with(suffix);
    }
    if let Some(prefix) = pat.strip_suffix('*') {
        return s.starts_with(prefix);
    }
    pat == s
}

fn fill(tpl: &str, comps: &[&str]) -> String {
    let n = comps.len();
    let pick = |up: usize| comps.get(n.wrapping_sub(1 + up)).copied().unwrap_or("");
    let name = pick(0);
    let name = name.strip_suffix(".app").unwrap_or(name);
    tpl.replace("{name}", name).replace("{up2}", pick(2)).replace("{up3}", pick(3))
}

/// 路径规则。`comps` 是路径拆出来的各级：个人目录下的以 “~” 开头，其它以真实的第一级开头。
pub fn path_rule(rules: &[Compiled], comps: &[&str]) -> Option<(Kind, V)> {
    let mut best: Option<&Compiled> = None;
    for c in rules {
        if c.comps.len() != comps.len() {
            continue;
        }
        if !c.comps.iter().zip(comps.iter()).all(|(p, s)| comp_match(p, s)) {
            continue;
        }
        if best.map_or(true, |b| c.literal > b.literal) {
            best = Some(c);
        }
    }
    let c = best?;
    let r = c.r;
    // 文字在这里才按当前语言取：语言可以在运行中切换，编译好的规则表里留的是两种语言
    Some((
        r.1,
        V { rule: r.0.to_string(), cat: r.2, conf: r.3, what: fill(r.4.get(), comps), how: fill(r.5.get(), comps), flags: r.6 },
    ))
}

/// 没写进表里的隐藏目录（~/.xxx）：多半是某个工具的配置和数据
pub fn home_dotdir(name: &str) -> V {
    V {
        rule: String::new(),
        cat: "工具数据",
        conf: 0.15,
        what: crate::trf!("{} 的配置和数据", "{} config and data", name.trim_start_matches('.')),
        how: String::new(),
        flags: A,
    }
}

/// 表里没有的系统级目录
pub fn system_default() -> V {
    V {
        rule: String::new(),
        cat: "系统",
        conf: 0.0,
        what: crate::tr!("系统区域", "System area").into(),
        how: crate::tr!("别动", "Do not touch").into(),
        flags: S,
    }
}

const CHROMIUM_CACHES: &[&str] = &[
    "Cache",
    "Code Cache",
    "GPUCache",
    "DawnCache",
    "DawnGraphiteCache",
    "DawnWebGPUCache",
    "GrShaderCache",
    "GraphiteDawnCache",
    "ShaderCache",
    "CacheStorage",
    "ScriptCache",
    "CachedData",
    "CachedExtensionVSIXs",
    "CachedProfilesData",
    "Crashpad",
    "component_crx_cache",
    "extensions_crx_cache",
    "Application Cache",
];

const SMALL_CACHES: &[&str] = &[
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    ".tox",
    ".nox",
    ".ipynb_checkpoints",
    ".parcel-cache",
    ".turbo",
    ".angular",
    ".dart_tool",
    ".sass-cache",
    ".nyc_output",
];

const BUILD_DIRS: &[&str] = &["build", "dist", "out", ".build", "cmake-build-debug", "cmake-build-release", "DerivedData", "bazel-out", "bazel-bin"];
const JS_BUILD: &[&str] = &[".next", ".nuxt", ".svelte-kit", ".output", ".vercel", ".docusaurus", ".vite", ".expo"];
const EXPERIMENT: &[&str] = &["wandb", "runs", "lightning_logs", "mlruns", "outputs", "output", "checkpoints", "checkpoint", "ckpt", "ckpts", "logs", "tb_logs", "tensorboard", "results", "saved_models", "exp", "experiments"];

fn v(rule: &str, cat: &'static str, conf: f32, what: &str, how: &str, flags: u8) -> V {
    V { rule: rule.to_string(), cat, conf, what: what.to_string(), how: how.to_string(), flags }
}

/// 按目录名和“标志文件”认东西。
/// `in_proj_zone`：这一带是用户自己的项目区；`in_project`：上层有 git 仓库或工程文件；
/// `chromium`：上层是 Chromium 内核应用的数据目录。
pub fn name_rule(n: &Node, parent: Option<&Node>, in_proj_zone: bool, in_project: bool, chromium: bool, app_data: bool) -> Option<V> {
    let name = n.name.as_str();
    let pm = parent.map(|p| p.markers).unwrap_or(0);
    if chromium || app_data {
        if CHROMIUM_CACHES.contains(&name) {
            return Some(v(crate::tr!("名字:浏览器内核缓存", "name: browser engine cache"), "缓存", 0.9, crate::tr!("浏览器内核的缓存", "Browser engine cache"), REBUILD.get(), 0));
        }
        if name == "logs" && app_data {
            return Some(v(crate::tr!("名字:应用日志", "name: app logs"), "日志", 0.85, crate::tr!("应用日志", "App logs"), crate::tr!("删了不影响使用", "Can be deleted without affecting normal use"), 0));
        }
    }
    // 虚拟环境要排在“缓存标记”前面：uv 建的环境里也带 CACHEDIR.TAG，但它不是纯缓存，
    // 删了要重装，而且可能正被某个项目或命令行工具用着
    if n.markers & M_PYVENV != 0 {
        if in_proj_zone && in_project {
            return Some(v(crate::tr!("标志:pyvenv.cfg", "marker: pyvenv.cfg"), "依赖环境", 0.8, crate::tr!("项目的 Python 虚拟环境", "A project's Python virtual environment"), crate::tr!("按项目的 requirements / pyproject 重建：uv sync，或 python -m venv 再 pip install", "Rebuild it from the project's requirements / pyproject: uv sync, or python -m venv and then pip install"), 0));
        }
        if in_proj_zone {
            return Some(v(crate::tr!("标志:pyvenv.cfg", "marker: pyvenv.cfg"), "依赖环境", 0.7, crate::tr!("Python 虚拟环境（不在哪个项目里）", "Python virtual environment (not inside any project)"), crate::tr!("确认没有脚本还指着它再删；重建要重新装包", "Make sure no script still points to it before deleting; rebuilding it means installing the packages again"), 0));
        }
        return Some(v(crate::tr!("标志:pyvenv.cfg", "marker: pyvenv.cfg"), "依赖环境", 0.3, crate::tr!("某个命令行工具自带的 Python 环境", "Python environment bundled with a command-line tool"), crate::tr!("删了这个工具就跑不起来，要重新安装它", "If deleted, that tool stops working and has to be reinstalled"), 0));
    }
    if n.markers & M_CACHETAG != 0 && name != "target" {
        return Some(v(crate::tr!("标志:CACHEDIR.TAG", "marker: CACHEDIR.TAG"), "缓存", 0.9, crate::tr!("带缓存标记的目录（里面有 CACHEDIR.TAG）", "Folder tagged as a cache (it contains CACHEDIR.TAG)"), crate::tr!("工具会自己重建", "Rebuilt automatically by the tool"), 0));
    }
    // conda：装在哪都认（/opt/anaconda3、~/miniconda3……）
    if n.markers & M_CONDA != 0 {
        if pm & M_CONDA != 0 || parent.map_or(false, |p| p.name == "envs") {
            return Some(v(
                crate::tr!("标志:conda-meta", "marker: conda-meta"),
                "依赖环境",
                0.4,
                &crate::trf!("conda 环境 {}", "conda environment {}", name),
                &crate::trf!("conda env remove -n {}；重建要重新装包", "Run conda env remove -n {}; rebuilding it means installing the packages again", name),
                0,
            ));
        }
        return None; // conda 的安装根目录：往里拆（pkgs、envs 各自有规则）
    }
    if pm & M_CONDA != 0 && name == "pkgs" {
        return Some(v(crate::tr!("名字:conda pkgs", "name: conda pkgs"), "缓存", 0.9, crate::tr!("conda 的包缓存", "conda's package cache"), crate::tr!("conda clean --all", "Run conda clean --all"), 0));
    }
    if !in_proj_zone {
        return None;
    }
    if name == "node_modules" {
        let conf = if pm & M_PKGJSON != 0 { 0.92 } else { 0.8 };
        return Some(v(crate::tr!("名字:node_modules", "name: node_modules"), "依赖包", conf, crate::tr!("前端 / Node 项目的依赖包", "Dependencies of a frontend / Node project"), crate::tr!("在项目里 npm install（或 pnpm / yarn）重装", "Run npm install (or pnpm / yarn) in the project to reinstall"), 0));
    }
    if SMALL_CACHES.contains(&name) {
        return Some(v(crate::tr!("名字:工具缓存", "name: tool cache"), "缓存", 0.95, crate::tr!("开发工具的缓存", "Dev tool cache"), crate::tr!("工具会自己重建", "Rebuilt automatically by the tool"), 0));
    }
    if name == "target" && (n.markers & M_CACHETAG != 0 || pm & M_CARGO != 0) {
        return Some(v(crate::tr!("名字:cargo target", "name: cargo target"), "构建产物", 0.93, crate::tr!("Rust 的编译产物", "Rust build output"), crate::tr!("cargo build 重新编译", "Run cargo build to compile it again"), 0));
    }
    if name == "Pods" && pm & M_PODFILE != 0 {
        return Some(v(crate::tr!("名字:Pods", "name: Pods"), "依赖包", 0.88, crate::tr!("CocoaPods 的依赖", "CocoaPods dependencies"), crate::tr!("pod install 重装", "Run pod install to reinstall"), 0));
    }
    if name == "oh_modules" {
        return Some(v(crate::tr!("名字:oh_modules", "name: oh_modules"), "依赖包", 0.9, crate::tr!("鸿蒙项目的依赖包", "Dependencies of a HarmonyOS project"), crate::tr!("ohpm install 重装", "Run ohpm install to reinstall"), 0));
    }
    if name == ".gradle" && pm & M_GRADLE != 0 {
        return Some(v(crate::tr!("名字:.gradle", "name: .gradle"), "缓存", 0.9, crate::tr!("Gradle 项目的构建缓存", "Build cache of a Gradle project"), crate::tr!("下次构建自动重建", "Rebuilt automatically on the next build"), 0));
    }
    if JS_BUILD.contains(&name) && pm & M_PKGJSON != 0 {
        return Some(v(crate::tr!("名字:前端构建", "name: frontend build"), "构建产物", 0.9, crate::tr!("前端项目的构建输出和缓存", "Build output and cache of a frontend project"), crate::tr!("重新 build / dev 自动生成", "Generated again automatically by the next build / dev run"), 0));
    }
    if BUILD_DIRS.contains(&name) && pm & M_PROJECT != 0 {
        return Some(v(crate::tr!("名字:构建目录", "name: build folder"), "构建产物", 0.7, crate::tr!("看起来是项目的构建输出目录", "Looks like a project's build output folder"), crate::tr!("重新构建可得；删之前确认里面没有手动放进去的东西", "Can be rebuilt; before deleting, make sure nothing was put in there by hand"), 0));
    }
    if in_project && EXPERIMENT.contains(&name) {
        return Some(v(crate::tr!("名字:实验产物", "name: experiment output"), "实验产物", 0.35, crate::tr!("训练或实验的输出（日志、checkpoint、结果）", "Output of training or experiments (logs, checkpoints, results)"), crate::tr!("不能重新下载，只能重跑；确认结论已经记下来再删", "Cannot be downloaded again, only re-run; make sure the conclusions are written down before deleting"), A));
    }
    None
}

pub fn ext_of(name: &str) -> String {
    let lower = name.to_lowercase();
    for multi in [".tar.gz", ".tar.bz2", ".tar.xz", ".tar.zst"] {
        if lower.ends_with(multi) {
            return multi[1..].to_string();
        }
    }
    match lower.rfind('.') {
        Some(i) if i > 0 && lower.len() - i <= 20 && !lower[i + 1..].contains(' ') => lower[i + 1..].to_string(),
        _ => String::new(),
    }
}

/// 整体当成一件东西的“包”目录
pub fn bundle(name: &str) -> Option<V> {
    let ext = ext_of(name);
    let (cat, conf, what): (&'static str, f32, &str) = match ext.as_str() {
        "app" => ("应用", 0.15, crate::tr!("应用", "App")),
        "photoslibrary" => ("照片", 0.02, crate::tr!("照片图库", "Photos library")),
        "xcarchive" => ("构建产物", 0.45, crate::tr!("Xcode 打包归档", "Xcode archive")),
        "sparsebundle" | "sparseimage" => ("容器与虚拟机", 0.3, crate::tr!("磁盘映像", "Disk image")),
        "utm" | "vmwarevm" | "pvm" | "parallels" | "vbox" => ("容器与虚拟机", 0.3, crate::tr!("虚拟机", "Virtual machine")),
        "imovielibrary" | "fcpbundle" | "tvlibrary" | "theater" => ("视频", 0.15, crate::tr!("视频剪辑资料库", "Video editing library")),
        "musiclibrary" | "logicx" | "band" => ("音乐", 0.1, crate::tr!("音乐资料库或工程", "Music library or project")),
        "mlpackage" | "mlmodelc" => ("模型权重", 0.4, crate::tr!("Core ML 模型", "Core ML model")),
        "framework" | "bundle" | "plugin" | "kext" | "appex" | "xcframework" => ("应用数据", 0.1, crate::tr!("程序组件", "Program component")),
        "lrdata" | "lrcat" => ("图片", 0.1, crate::tr!("Lightroom 目录", "Lightroom catalog")),
        _ => return None,
    };
    Some(V { rule: crate::trf!("包:.{}", "bundle: .{}", ext), cat, conf, what: what.to_string(), how: String::new(), flags: A })
}

/// 按文件扩展名给一个初步的类别。返回（规则结论，是否够明确——够明确的小一点也单独列出来）
pub fn file_rule(name: &str, zone: &V) -> (V, bool) {
    let ext = ext_of(name);
    let e = ext.as_str();
    let in_dl = zone.cat == "下载" || zone.cat == "桌面";
    let mk = |rule: &str, cat: &'static str, conf: f32, what: &str, how: &str, flags: u8| V {
        rule: rule.to_string(),
        cat,
        conf,
        what: what.to_string(),
        how: how.to_string(),
        flags: flags | (zone.flags & (L | S)),
    };
    match e {
        "ipsw" => (
            mk(crate::tr!("文件:固件", "file: firmware"), "安装包", 0.95, crate::tr!("iPhone / iPad 的系统固件", "iPhone / iPad system firmware"), crate::tr!("升级或恢复完就没用了，需要时系统会重新下载", "No longer needed once the update or restore is done; the system downloads it again when needed"), 0),
            true,
        ),
        "dmg" | "pkg" | "iso" | "msi" | "exe" | "apk" | "ipa" | "xip" | "appimage" | "deb" | "rpm" | "mpkg" => (
            mk(crate::tr!("文件:安装包", "file: installer"), "安装包", if in_dl { 0.8 } else { 0.6 }, crate::tr!("安装包或磁盘镜像", "Installer or disk image"), crate::tr!("装完一般就用不着了，需要时重新下载", "Usually not needed after installing; download again when needed"), A),
            true,
        ),
        "crdownload" | "download" | "part" | "aria2" | "partial" | "opdownload" => {
            (mk(crate::tr!("文件:没下完", "file: unfinished download"), "下载", 0.9, crate::tr!("没下完的下载", "Unfinished download"), crate::tr!("下载中断留下的半截文件", "Partial file left by an interrupted download"), 0), true)
        }
        "zip" | "rar" | "7z" | "tar" | "gz" | "tgz" | "bz2" | "xz" | "zst" | "tar.gz" | "tar.bz2" | "tar.xz" | "tar.zst" => (
            mk(crate::tr!("文件:压缩包", "file: archive"), "压缩包", if in_dl { 0.5 } else { 0.35 }, crate::tr!("压缩包", "Archive"), crate::tr!("如果已经解压过，留着压缩包多半是重复占地方", "If it has already been extracted, keeping the archive mostly just uses the space twice"), A),
            false,
        ),
        "log" | "out" | "err" | "trace" => {
            (mk(crate::tr!("文件:日志", "file: log"), "日志", 0.7, crate::tr!("日志文件", "Log file"), crate::tr!("排查完问题就没用了", "No longer needed once the problem has been investigated"), A), false)
        }
        "vmdk" | "qcow2" | "vdi" | "vhd" | "vhdx" | "hdd" | "raw" | "img" => (
            mk(crate::tr!("文件:虚拟磁盘", "file: virtual disk"), "容器与虚拟机", 0.3, crate::tr!("虚拟机或容器的磁盘", "Disk of a VM or container"), crate::tr!("删了里面的系统和数据都没了", "If deleted, the system and data inside are gone"), A),
            false,
        ),
        "safetensors" | "gguf" | "ggml" | "ckpt" | "pt" | "pth" | "onnx" | "mlmodel" | "tflite" | "pb" | "bin" | "engine" | "trt" => (
            mk(crate::tr!("文件:模型权重", "file: model weights"), "模型权重", 0.4, crate::tr!("模型权重文件", "Model weights file"), crate::tr!("网上下的可以重新下；自己训练出来的删了就没了", "Downloaded ones can be downloaded again; ones you trained yourself are gone once deleted"), A),
            false,
        ),
        "parquet" | "arrow" | "feather" | "csv" | "tsv" | "jsonl" | "json" | "npy" | "npz" | "hdf5" | "h5" | "tfrecord" | "lmdb" | "mdb" | "sqlite" | "sqlite3" | "db" | "pkl" | "pickle" | "bag" | "mcap" | "pcd" | "las" => (
            mk(crate::tr!("文件:数据", "file: data"), "数据", 0.3, crate::tr!("数据文件", "Data file"), crate::tr!("公开数据集可以重新下，自己采集或处理出来的删了就没了", "Public datasets can be downloaded again; data you collected or processed yourself is gone once deleted"), A),
            false,
        ),
        "mp4" | "mov" | "mkv" | "avi" | "flv" | "wmv" | "webm" | "m4v" | "ts" | "mts" | "rmvb" => {
            (mk(crate::tr!("文件:视频", "file: video"), "视频", 0.25, crate::tr!("视频文件", "Video file"), "", A), false)
        }
        "wav" | "flac" | "mp3" | "m4a" | "aac" | "aiff" | "ogg" => (mk(crate::tr!("文件:音频", "file: audio"), "音频", 0.2, crate::tr!("音频文件", "Audio file"), "", A), false),
        "psd" | "psb" | "tif" | "tiff" | "raw2" | "dng" | "cr2" | "nef" | "arw" | "heic" | "png" | "jpg" | "jpeg" => {
            (mk(crate::tr!("文件:图片", "file: image"), "图片", 0.15, crate::tr!("图片文件", "Image file"), "", A), false)
        }
        "pdf" | "ppt" | "pptx" | "doc" | "docx" | "xls" | "xlsx" | "key" | "pages" | "numbers" => {
            (mk(crate::tr!("文件:文档", "file: document"), "文档", 0.1, crate::tr!("文档", "Document"), "", A), false)
        }
        _ => (
            V {
                rule: String::new(),
                cat: zone.cat,
                conf: zone.conf,
                what: zone.what.clone(),
                how: zone.how.clone(),
                flags: zone.flags,
            },
            false,
        ),
    }
}

/// 类别的显示名。类别本身（中文）是代码里的键，不能改；这里只管给人看的名字。
pub fn cat_name(cat: &str) -> &str {
    if crate::util::zh() {
        return cat;
    }
    match cat {
        "废纸篓" => "Trash",
        "缓存" => "Cache",
        "日志" => "Logs",
        "临时文件" => "Temp files",
        "下载" => "Downloads",
        "桌面" => "Desktop",
        "文档" => "Documents",
        "图片" => "Pictures",
        "照片" => "Photos",
        "视频" => "Videos",
        "音乐" => "Music",
        "音频" => "Audio",
        "邮件" => "Mail",
        "备份" => "Backups",
        "云盘" => "Cloud drive",
        "数据" => "Data",
        "压缩包" => "Archives",
        "安装包" => "Installers",
        "个人文件" => "Personal files",
        "其他用户" => "Other users",
        "系统" => "System",
        "开发工具" => "Dev tools",
        "依赖包" => "Dependencies",
        "依赖环境" => "Environments",
        "构建产物" => "Build output",
        "实验产物" => "Experiment output",
        "模型缓存" => "Model cache",
        "模型权重" => "Model weights",
        "容器与虚拟机" => "Containers & VMs",
        "工具数据" => "Tool data",
        "应用" => "Apps",
        "应用数据" => "App data",
        "聊天软件数据" => "Chat app data",
        "受保护" => "Protected",
        _ => cat,
    }
}
