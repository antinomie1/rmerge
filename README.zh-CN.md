# rmerge

[English](README.md)

基于 Rust 2024 与 BSD 2-Clause 协议实现的轻量、高性能、兼容 Portage 的 Gentoo 包管理器。

## 核心特性

- **内存安全**：全工作区强制 `#![forbid(unsafe_code)]`。
- **极致性能**：`rayon` 并行扫描 `md5-cache`、`rkyv` 二进制索引缓存、基于 `astral-pubgrub` 的密集 `u32` 索引空间求解、Unix Socket 低开销 ebuild IPC、并行 MD5/ELF 后处理。
- **Portage 无缝互通**：原生兼容 `/etc/portage`、`/var/db/pkg`（VDB）、`/var/lib/portage/world`、`CONFIG_PROTECT`（`._cfgNNNN_`）、`NEEDED.ELF.2`/`PROVIDES`/`REQUIRES` 以及 GLEP 78 GPKG / 传统 XPAK 二进制包，可与 `emerge` 自由互切。
- **净室 BSD-2-Clause**：严格依据 PMS（EAPI 0–9）与 Gentoo GLEP 规范独立实现；通过进程边界调用宿主 `/bin/bash`，不链接 GPL 组件。
- **双语终端交互**：内置简体中文与英语（自动识别 `LC_ALL`/`LANG`，支持 `--lang zh|en`）。

## 工作区模块

| Crate | 职责 |
| :--- | :--- |
| `rmerge-pms` | 零 I/O PMS EAPI 0–9 模型与解析器（`Version`、`Cpv`、`Atom`、`Slot`、`DepNode`、`Md5Cache`、`Manifest`） |
| `rmerge-config` | `/etc/portage/*`、Profile 继承、`make.conf`（`EMERGE_DEFAULT_OPTS`、`INSTALL_MASK`、`ACCEPT_LICENSE`、`GENTOO_MIRRORS`）、`USE_EXPAND:` 与包级有效 USE/mask/keyword 解析 |
| `rmerge-repo` | 并行仓库索引与 `rkyv` 缓存、VDB 读取、GPKG/XPAK 二进制包、单遍多算法摘要、`flock` 锁 |
| `rmerge-solver` | `astral-pubgrub` 依赖求解、多槽位共存、`REQUIRED_USE` 校验、可读冲突诊断与 USE 修复建议、`--depclean` 可达性分析 |
| `rmerge-ebuild` | 净室 PMS Shell 辅助库、`/bin/bash` 阶段调度、Unix Socket IPC、Landlock + Namespace 沙箱 |
| `rmerge-merge` | `${D}` 到 `${ROOT}` 原子合并与卸载、`collision-protect`、`CONFIG_PROTECT`、`goblin` ELF 扫描、VDB 原子落盘 |
| `rmerge-fetch` | 并行多镜像 distfile 下载（`GENTOO_MIRRORS` GLEP 75 + `thirdpartymirrors`、实时 URL 与进度条）、Manifest 校验、`git`/`rsync` 仓库同步 |
| `rmerge` | 门面 CLI（兼容 `emerge` 参数与现代子命令）、i18n、终端输出、构建执行引擎 |

## 构建与检查

```sh
cargo build --release --bin rmerge
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

## 常用命令

```sh
# 查看系统与 Portage 配置概览
rmerge --info

# 搜索软件包（按包名 / 含描述）
rmerge -s ripgrep
rmerge -S "search"

# 模拟完整 @world 更新并展示 USE 变化
rmerge -pvuDN @world

# 仅下载源码包或二进制包（支持 GLEP 75 镜像与 Manifest 校验）
rmerge -fv sys-apps/ripgrep

# 仅从二进制包安装（`-G` 远端 binhost，`-K` 本地 PKGDIR）或同步 binhost 索引
rmerge -Gv sys-apps/ripgrep
rmerge --sync-binhosts

# 交互确认安装（并发构建、多线程分段下载并生成 GLEP 78 GPKG 二进制包）
rmerge -avb -j4 -l8 --fetch-jobs 4 --download-threads 4 sys-apps/ripgrep

# 预览或清理孤立依赖
rmerge -pc
rmerge -ac

# 卸载软件包
rmerge -C app-misc/example

# 并行同步仓库并重建元数据缓存
rmerge --sync --fetch-jobs 4 --sync-timeout 300
rmerge cache

# 指定语言或目标根目录
rmerge --lang zh -pv sys-apps/ripgrep
rmerge --lang en --root /mnt/gentoo --config-root /mnt/gentoo -pv @world
```

## 文档

- [架构与兼容性说明](docs/ARCHITECTURE.md)

## 许可证

BSD 2-Clause，详见 `LICENSE`。
