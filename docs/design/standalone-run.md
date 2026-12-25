# 第 1 步：独立运行

状态：草案，尚未动工。日期：2026-12-24。

做完这一步，用户只装本项目，就能在 Mac 上运行 OCI 镜像里的命令并拿到结果：

```sh
ghvf run --rm --network none alpine:3.23 echo hello
```

整个过程不需要 AgentBox 或 GuardedHVF 的代码、镜像或跑分。

## 1. 背景和范围

ghvf 的目标是完整替代 Apple `container`，分三步：

1. **独立运行**（本文）：自带 guest，拉取镜像，`run` 执行命令，跑分脚本和数据都在本仓库。
2. **日常可用**：网络、端口发布、卷、可变 CPU 和内存，以及 `exec`、`logs`、`ps`、`stop`。
3. **镜像闭环**：`build`、`push`、私有仓库登录。

第 3 步完成后才对外说“替代 Apple container”。在那之前只发预览版，只讲启动速度。

**这一步不做：** 联网、挂载 Mac 目录、命名卷、后台容器、自定义规格、amd64 镜像、快照。

### 和 GuardedHVF 的关系

[GuardedHVF](https://github.com/aeilot/GuardedHVF) 是一个只负责启动 VM 的后端，继续为 AgentBox 服务，本项目不改动它。

ghvf 从它的 `3ff5779` 版本复制启动器源码作为起点，保留 MIT 版权声明，之后各自演进。复制而不是引用，是为了让本仓库能单独构建，也不受 GuardedHVF 兼容性要求的限制。代价是安全修复要在两边各做一次。

### 已确定的决定

| 决定 | 状态 |
| --- | --- |
| 独立的新仓库，与 GuardedHVF 分开 | 已确认 |
| 命令行与 Apple `container` 兼容，不做常驻服务 | 已确认 |
| 命令叫 `ghvf` | 已确认 |
| 镜像在拉取时完整校验，启动时只查文件属性 | 已确认 |
| `run` 最终默认联网；这一步必须写 `--network none` | 已确认 |
| 随项目发布精简版 QEMU，通过自建 Homebrew 源安装 | 已确认 |
| 只有 amd64 版本的镜像直接报错 | 已确认 |
| AgentBox 和 GuardedHVF 不改动 | 已确认 |
| 用 Rust 和 QEMU，每个容器一台 VM，只支持 Apple Silicon | 默认，可讨论 |
| 默认 4 核、1 GiB，与 Apple 一致 | 默认，可讨论 |
| 未实现的参数报错退出，不忽略 | 默认，可讨论 |

假设的第一批用户：在 Mac 上用 Apple `container` 跑开发任务或 AI agent 任务的开发者。常用命令换过来跑不通，或者比 Apple 慢，就算失败。

## 2. 总体结构

```mermaid
flowchart LR
  U["ghvf 命令行"] -->|"拉取并校验"| B["本地镜像库"]
  U -->|"launch"| L["ghvf-launch 启动器"]
  L -->|"exec"| Q["QEMU，已进沙箱"]
  B -->|"APFS 克隆"| Q
  Q --> I["Linux 内核 + ghvf-init"]
  U <-->|"guest 协议"| I
```

| 部件 | 职责 | 信任边界 |
| --- | --- | --- |
| `ghvf` | 解析参数、访问镜像仓库、管理镜像库、控制 VM、转发输入输出 | 以用户身份运行；把 guest 发来的内容都当作不可信输入 |
| `ghvf-launch` | 校验文件、套沙箱、变成 QEMU | 保持小而独立，不加入任何网络代码 |
| `ghvf-init` | VM 内的 1 号进程：挂载、启动容器进程、转发输入输出 | 不可信镜像的内容只在 VM 内解析 |

启动器和命令行必须是两个程序。镜像仓库、TLS 和 HTTP 的依赖不能进入启动器。

### 仓库布局

```text
crates/launch/    ghvf-launch 启动器和沙箱策略
crates/cli/       ghvf 命令行
guest/init/       ghvf-init，独立 Cargo.lock，目标 aarch64-unknown-linux-musl
guest/kernel/     内核配置、版本锁定、构建脚本
qemu/             精简 QEMU 的构建脚本和版本锁定
bench/            跑分脚本、原始数据、校验和
tests/            真机测试
```

## 3. 必须避开的坑

这些是读 GuardedHVF 和 AgentBox 代码时确认的。原样复制就会出错：

1. **数据端口名写死为 `agentbox`。** 启动器和 init 两边都有，要一起改成 `ghvf`。
2. **1 GiB 文件上限。** `seatbelt::prepare` 把 `RLIMIT_FSIZE` 设为 1 GiB，容器写到磁盘 1 GiB 以后的位置就会失败。新启动器的上限要等于磁盘的虚拟大小。
3. **现有 init 不能只改名。** 它把用户写死为 65534，工作目录限制在 `/workspace`，单文件限制 64 MiB，进程数限制 128，还过滤 `HOME`、`LANG`、`PYTHON*` 等环境变量，并设置了 `no_new_privs`，会让 `sudo` 这类程序失效。普通镜像会因此跑不起来。
4. **现有内核不支持可写根文件系统。** 配置里关闭了 ext4，构建检查还会拒绝它。
5. **`runtime_sha256` 包含安装路径。** 它不能在发布时预先算好，只能在用户机器上得出。
6. **Unix socket 路径长度有限。** `vmm` 目录路径必须短于 92 字节，所以运行目录要放在很短的位置。

## 4. 命令行

| 命令 | 行为 |
| --- | --- |
| `ghvf run --rm --network none [选项] IMAGE [ARGS…]` | 本地没有镜像时先拉取，再运行 |
| `ghvf image pull IMAGE` | 拉取并导入 |
| `ghvf image list` / `inspect` / `delete` | 管理本地镜像 |
| `ghvf check` | 重新检查本机环境并显示结果 |

`run` 这一步支持的选项：`--rm`、`--network none`、`-i`、`-t`、`-e`、`--env-file`、`-w`、`-u`、`--entrypoint`、`--read-only`、`--platform linux/arm64`、`--arch arm64`。

- `--rm` 和 `--network none` 必须写。缺少时报错，并给出可以直接复制的完整命令。
- `ARGS` 覆盖镜像的 `Cmd`，`--entrypoint` 覆盖 `Entrypoint`。
- 环境变量的优先级从低到高：镜像 `Env`、`--env-file`、`-e`。
- 镜像名按惯例补全：`alpine` 等于 `docker.io/library/alpine:latest`。支持 `@sha256:` 摘要。
- 进度和错误写到 stderr，stdout 只有容器的输出。

退出码：容器正常退出时原样返回；被信号终止时返回 128 加信号编号；命令不存在返回 127；不可执行返回 126；`ghvf` 自身出错返回 125。

## 5. 镜像库

默认位置是 `~/.ghvf`，可以用 `GHVF_HOME` 修改。目录权限 `0700`。

```text
~/.ghvf/
  blobs/sha256/<摘要>          下载的 manifest、config 和压缩层
  images/<manifest 摘要>/
    rootfs.ext4                解包好的根文件系统，权限 0400
    image.json                 镜像配置，以及 rootfs 的大小、inode、mtime、ctime
  refs.json                    镜像名到 manifest 摘要的对应关系
  run/<8 位十六进制>/vmm/       每个容器的临时目录
  host.json                    本机检查结果
```

### 拉取

1. 取 manifest；如果是多平台索引，选择 `linux/arm64`。没有这个平台就报错，并列出镜像实际支持的平台。
2. 下载 config 和各层，逐个核对大小和 SHA-256。先写临时文件，通过后再改名。
3. 支持不压缩、gzip 和 zstd 三种层。其他类型报错。

只支持匿名拉取公开镜像。登录属于第 3 步。

### 导入

解包在一台内部 VM 里完成，Mac 上不解析 tar，也不需要管理员权限：

1. 克隆一份预先格式化好的空 ext4 磁盘，虚拟大小 64 GiB。
2. 把所有压缩层按顺序拼成一个只读文件，开头写清每层的偏移、长度、压缩类型和 diffID。只用一个设备，层数再多也不会占满 PCI 插槽。
3. `ghvf-init` 以导入模式启动，按顺序解包，处理 whiteout、硬链接、扩展属性和文件归属，并核对每层解压后的 diffID。
4. 卸载文件系统，确认数据写完后关机。
5. Mac 侧把结果设为只读，记录文件属性，再整体改名到 `images/`。

任何一步失败都删除临时文件，不留下半成品。同一镜像同时被拉取两次时用文件锁排队。

在 Apple M4 上实测：64 GiB 空 ext4 模板只占约 5.7 MB，克隆一次约 1.6 ms（含 `cp` 进程开销）。

### 启动时的检查

核对 `rootfs.ext4` 的属主、权限、链接数、大小、inode、mtime 和 ctime，与 `image.json` 一致才克隆。这能发现误改和损坏的替换，**不能防住已经能以同一用户身份运行程序的人**。README 和 `SECURITY.md` 要写明这一点。

## 6. 启动器

`ghvf-launch` 提供两个命令：`check` 检查本机环境，`launch` 启动一台 VM。它们只供 `ghvf` 调用，在 1.0 之前不承诺对外兼容。

`launch` 沿用 GuardedHVF 的私有目录、文件锁、stdin 传锁、单行回执和 `exec`。请求字段：

| 字段 | 说明 |
| --- | --- |
| `purpose` | `run` 或 `import` |
| `qemu`、`kernel`、`initrd` | 规范化的绝对路径 |
| `policy_sha256`、`qemu_sha256`、`runtime_sha256`、`kernel_sha256`、`initrd_sha256` | 每次启动都核对 |
| `rootfs_bytes` | 磁盘虚拟大小，同时作为 `RLIMIT_FSIZE` |
| `rootfs_read_only` | 对应 `--read-only` |
| `vcpus`、`memory_mib` | 这一步命令行固定传 4 和 1024；启动器限制在主机核数和内存以内 |

未知字段一律拒绝。和 GuardedHVF 相比，QEMU 参数只有这些变化：

- 核数和内存改为取自请求；不再有只读的 `runtime.sqfs` 和快照磁盘。
- `rootfs.img` 作为 virtio 磁盘，默认可写，固定在 `vmm/` 目录内。
- 导入时多一个只读磁盘 `bundle.img`。
- 数据端口改名为 `ghvf`。
- 临时容器的磁盘忽略刷盘请求，因为退出后就删除。导入时不忽略。

沙箱策略去掉快照和 `runtime.sqfs` 的授权，改为只授权这两个文件。策略标识用 `ghvf-seatbelt-v1`，与 GuardedHVF 的摘要区分开。QEMU 仍然不能联网，也不能读取镜像库。

### 谁来核准摘要

- QEMU、内核和 init 的 SHA-256 在发布构建时写入 `ghvf`，不一致就拒绝启动。
- `policy_sha256` 和 `runtime_sha256` 与本机有关。首次运行时由 `check` 得出并实测沙箱，存入 `host.json`。
- macOS 版本、启动器或 QEMU 变化后自动重新检查。检查失败就停止，没有降级模式。
- GuardedHVF 的同类检查实测约 90 ms，所以不能每次启动都执行。

这属于“首次使用时信任”，比 AgentBox 的运维核准弱。需要严格核准摘要的部署应使用 GuardedHVF。

## 7. guest

### 内核

从 AgentBox 的 Linux 6.18.70 配置迁入，保留全部加固选项和构建后检查。改动：

- 打开 `BLOCK`、`VIRTIO_BLK`、`EXT4_FS`，以及 ext4 的 ACL 和安全扩展属性；关闭 SquashFS。
- `NR_CPUS` 从 4 提高到 32，为第 2 步的可变规格留余地。
- 去掉 VZ 专用补丁和 `agentbox` 版本后缀。
- 只加入 virtio 网卡驱动，不含其他网卡驱动。原型实测它对启动的影响小于 1 ms，因此断网和联网共用一个内核。

### ghvf-init

从 AgentBox 的 Rust init 迁入，保留 MIT 版权声明。可以沿用的是分帧、终端、输入输出转发和进程树清理；挂载和执行环境需要重写。

启动镜像里只放这一个静态程序。AgentBox 的启动镜像为 19 MB，包含 Python；去掉后，校验和解压都应该更快。

运行一个容器：

1. 挂载 `/dev/vda`，写入 `/etc/hosts`、`/etc/hostname` 和 `/etc/resolv.conf`，启用 `lo`。
2. 混入主机提供的 64 字节随机种子，并要求硬件随机数设备存在。
3. 新建挂载、PID、UTS 和 IPC 命名空间，切换到容器根目录。
4. 挂载 `/proc`、只读 `/sys`、最小的 `/dev`、`/dev/pts` 和 64 MiB 的 `/dev/shm`。
5. 按镜像或 `-u` 设置用户、附加组、工作目录和环境变量。用户名在容器自己的 `/etc/passwd` 中查找，未指定 `HOME` 时也从那里取。
6. 使用 Docker 的默认能力集，但去掉 `CAP_MKNOD`。内核关闭了 BPF，无法用设备 cgroup 限制设备访问。
7. 主进程退出后清理整个进程树，发送退出状态，等待主机关机。

### guest 协议

每行一个 JSON，单帧上限 256 KiB，二进制数据用 base64。

| 方向 | 消息 |
| --- | --- |
| guest → 主机 | `ready`、`started`、`stdout`、`stderr`、`consumed`、`exited`、`failed` |
| 主机 → guest | `start`（含 nonce、随机种子和进程配置）、`stdin`、`eof`、`signal`、`resize` |

`started` 必须带回同一个 nonce。每台 VM 只接受一次 `start`。`consumed` 归还 stdin 额度，主机最多提前发送 512 KiB。`failed` 带退出码（125、126 或 127）和错误说明。主机遇到未知消息、超长帧或乱序消息时，立即终止 VM。

## 8. 一次 `run` 的过程

1. 清理残留：扫描 `run/`，删除锁已释放的目录。没有常驻服务，由每次启动顺带完成。
2. 解析镜像，本地没有就拉取。
3. 检查 `rootfs.ext4` 属性，克隆到新的运行目录。
4. 启动 `ghvf-launch launch`，核对回执、两个 socket 的进程号和 QEMU 的磁盘清单。
5. 放行 VM，等待 `ready`，发送 `start`。
6. 转发输入输出和窗口大小。`SIGINT`、`SIGTERM`、`SIGHUP` 转给容器；连续三次 `Ctrl-C` 强制结束。
7. 收到 `exited` 后让 QEMU 退出，确认锁已释放，删除运行目录，返回退出码。

`ghvf` 被强制杀掉时，数据端口断开，init 退出，内核随即崩溃，QEMU 因 `-no-reboot` 结束。这条路径必须有测试。

## 9. 精简 QEMU

- 版本固定为 11.1.3，只编译 `aarch64-softmmu`，关闭默认功能，只打开 HVF 和用到的 virtio 设备。
- 非系统依赖全部静态链接，目标是**没有任何非系统动态库**。现在是 28 个，QEMU 和这些库共占校验量的 59 MB。
- 没有外部库，Homebrew 安装时就不需要改写程序里的库路径，摘要因此有望保持不变。必须在真实安装后验证。
- 只带 `com.apple.security.hypervisor` 权限，使用本地签名。
- 发布时附上 QEMU 及静态依赖的完整源码、构建脚本和许可证文本，满足 GPLv2 和 LGPL 的要求。

原型由 `qemu/build.py` 构建，结果见第 12 节。发布前还要解决：

- 原型链接的是 Homebrew 已编好的 glib、gettext、pcre2 和 libfdt 静态库，因此只能在 macOS 27 及以上运行。发布版要从锁定的源码编译这些库，并指定最低系统版本。
- 程序里还留有 Homebrew 的 glib 路径，以及 `/usr/local` 下的 QEMU 默认配置路径。改用自编静态库和固定前缀后去掉。
- 还没有验证在另一个目录或另一台机器上重新构建能否得到相同摘要。

## 10. 性能目标和跑分

参考起点是 98.6 ms：在一台 Apple M4 上用 GuardedHVF 和 AgentBox 的 guest 测得，断网，1 核，512 MiB，从启动进程到完全退出，12 次中位数。这不是 ghvf 的成绩。

| 指标 | 目标 |
| --- | --- |
| 从 `ghvf` 启动到容器进程开始执行，镜像已在本地 | 中位数不超过 130 ms |
| 加上第 2 步的网络之后 | 中位数不超过 150 ms |
| `ghvf run … true` 整条命令 | 每一对都快于同条件的 Apple `container` |

这些目标都还没有验证。Apple `container` 的基线也还没有测。

跑分规则：

- 对比命令是 `container run --rm --network none`，使用相同摘要的镜像、相同的核数和内存。
- 测 `alpine` 和 `python:3.12-slim`，每组预热 1 对，记录 24 对，交替先后顺序。
- 使用独立的数据目录，不碰用户已有的容器。
- 保存原始 JSON、机型、系统版本、双方版本和校验和。对外发布时用当时最新的 Apple 版本。
- AgentBox 仓库里的旧数据测的是“AgentBox + GuardedHVF”，不作为 ghvf 的成绩引用。

## 11. 测试

| 范围 | 要证明的事 |
| --- | --- |
| 单元测试 | 镜像名解析、平台选择、参数和环境变量合并、分帧、whiteout 处理 |
| 拒绝测试 | 层摘要错误、diffID 错误、路径穿越、超长帧、未知字段、属性变化的 rootfs |
| 沙箱探测 | QEMU 不能联网、不能读镜像库、不能写授权之外的文件 |
| 真机运行 | 退出码、信号、终端、管道输入、大量输出、非 root 用户、只读根目录、写入超过 1 GiB |
| 清理 | 强制杀掉 `ghvf` 或 QEMU 后，没有残留进程，下次运行会清掉目录 |

单元测试、静态检查和 guest 编译放进 GitHub Actions。托管的 Mac 机器不能运行 HVF，真机测试在本地执行，并在发布说明里记录结果。

## 12. 实施顺序

先做最可能推翻设计的部分：

1. **guest 原型**：新内核加新 init，从 ext4 启动 Alpine 并执行一条命令。在 4 核、1 GiB 下测量。如果明显超过 130 ms，先停下来优化。
2. **精简 QEMU 原型**：确认能做到没有非系统动态库，并测量启动变化。
3. **启动器**：复制并改造 `check`、`launch` 和沙箱策略。
4. **镜像库**：拉取、导入 VM、启动前检查。
5. **命令行**：`run` 和 `image` 命令、信号、终端、清理。
6. **跑分和文档**：测 Apple 基线，写 README 首屏和 `SECURITY.md`，加 CI。
7. **预览版**：Homebrew 源和 GitHub release。公开发布前单独确认。

第 1、2 项互不依赖。

### 第 1 项的结果

原型在 Apple M4、macOS 27.2、Homebrew 的 QEMU 11.1.3 上运行。时间从克隆磁盘开始，到容器进程开始执行为止。**不包括启动器的摘要校验和沙箱，也不包括命令行程序。**

| 配置 | 中位数 |
| --- | --- |
| 1 核、512 MiB，断网 | 63 ms |
| 4 核、1 GiB，断网 | 69 ms |
| 4 核、1 GiB，QEMU 内置用户态网络 | 70 ms |
| 4 核、1 GiB，独立网络进程（gvproxy） | 77 ms |

前三行各 20 次，用 `bench/boot.py` 复现；最后一行 15 次，是一次性试验，先等网络进程就绪再启动 QEMU。地址由主机直接指定，没有 DHCP 等待。

从宿主机本地下载时，QEMU 内置网络约 10.5 Gbit/s，gvproxy 约 3.2 Gbit/s。第 2 步选择网络实现时要一并比较吞吐。

### 第 2 项的结果

**可行。** 精简 QEMU 是单个 5.9 MB 的文件，没有任何非系统动态库，全部虚拟机测试通过。

| | Homebrew | 精简版 |
| --- | --- | --- |
| 需要校验的文件 | 29 个，59.1 MB | 1 个，5.9 MB |
| 4 核、1 GiB，断网 | 67 ms | 53 ms |
| 4 核、1 GiB，内置用户态网络 | 69 ms | 54 ms |
| GuardedHVF 启动器加沙箱，1 核、512 MiB | 105～108 ms | 80～81 ms |

- 中间两行的计时范围与第 1 项相同，各 20 次交错运行，精简版每次都更快。
- 最后一行用 GuardedHVF 现有的启动器和 AgentBox 的 guest，从启动器开始到虚拟机退出为止，两轮各 12 次。它说明精简版能在现有沙箱里运行，**不是 ghvf 自己的成绩**。
- 默认构建不含内置用户态网络；加上它（`--slirp`）只增加约 0.1 MB。

### 完成标准

- 在一台没有 AgentBox 和 GuardedHVF 的 Mac 上，从安装到运行 `alpine`、`python:3.12-slim` 和 `node:22-slim` 全部成功。
- 第 11 节的测试全部通过。
- 性能达到第 10 节的目标，并且原始数据在本仓库中。
- 除版权声明和来源说明外，构建、测试和文档不依赖 AgentBox 或 GuardedHVF。

## 13. 风险

| 风险 | 应对 |
| --- | --- |
| 启动器和命令行加入后超过 130 ms | 换用精简 QEMU 后原型为 53 ms；第 3 项完成后重新测量 |
| 启动器与 GuardedHVF 分叉后漏掉安全修复 | 在 `SECURITY.md` 记录来源版本，修复时两边都检查 |
| 静态依赖改为自行编译后，构建变复杂 | 只需要 glib、gettext、pcre2 和 libfdt，全部锁定版本和摘要 |
| Alpine 会下架旧版本软件包，内核构建将无法复现 | 把锁定的构建输入随 release 保存一份 |
| macOS 更新改变私有沙箱接口 | 自动重新检查，失败就停止，并给出明确说明 |
| 64 GiB 虚拟磁盘让用户误以为占用很大 | `image list` 显示实际占用 |
