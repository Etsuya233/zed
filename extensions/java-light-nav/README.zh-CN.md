# Java 轻量导航（实验版）

目标是在不改 Zedeti 宿主的情况下保留 Tree-sitter 高亮和 Java 语义定义跳转。当前后端是 [JLS v0.12.0](https://github.com/idelice/jls/releases/tag/v0.12.0)（`7bdcea61f4331d272029a5aa629517ec08c6259a`）加仓库内补丁。原版 JLS 的打开/编辑/保存会驱动诊断和补全索引。补丁不注册这些功能，不做自动诊断或补全索引预热，仍维护打开文档和磁盘变更，并按需启动 javac 分析。显式子类查询先筛选可能包含直接子类的源码，再用 javac 核对直接父类型，不建立持久补全索引。仍需扫描源码，首次请求可能启动 Maven 或 Gradle，且多模块与生成代码解析继承 JLS 的限制。768 MiB 是单 JVM 的堆上限，不是整个工作区的内存上限。

## 五个活跃候选与一个实验后端

Stars 是 2026-12-02 前期查阅的约数，不代表导航正确性。表中只有 JDT LS 与 JLS 能直接接 LSP。

| 候选 | Stars | 性质、适配成本与活动证据 |
|---|---:|---|
| Universal Ctags | 7.3k | 标签索引接入容易，不能可靠处理 Java 重载和语义实现关系。[12-01 提交](https://github.com/universal-ctags/ctags/commit/fa4483f0dbcec3a1041a76ac82c646df80bdd294) |
| JavaParser | 6.2k | AST 和符号解析库，需自建 LSP、项目类路径和增量更新。[12-02 提交](https://github.com/javaparser/javaparser/commit/3dd1babd1dc81fe46c7d517fdc64920df4259451) |
| OpenGrok | 5.0k | 源码搜索和交叉引用，不能直接作为语义跳转服务器，还需索引服务。[11-25 发布提交](https://github.com/oracle/opengrok/commit/195c8b0e7e2eda2d0205ad77c8850ceff3422376) |
| Eclipse JDT LS | 2.5k | 真正的 LSP，Zed 已有扩展。项目导入、索引、诊断较完整，选作对照，不假设它必然更耗资源。[12-02 提交](https://github.com/eclipse-jdtls/eclipse.jdt.ls/commit/de10084be86dfbca05a82ac13da16076c12e8160) |
| Spoon | 2.0k | 源码分析库，需要自建编辑器协议和项目模型。[12-01 提交](https://github.com/INRIA/spoon/commit/b769bbbf333926e4c010063545d512e0d1b825f4) |
| idelice/jls | 146 | 真正的 LSP，已具备 javac 定义、实现和类型层级。导航专用化改动小，但 Maven/Gradle 多模块尚非完备。[11-24 提交](https://github.com/idelice/jls/commit/d7171efff599d9d5ffdef47c6fbcea0b6b258e33) |

## 在 Zedeti 使用

Linux 上需要 JDK 25、Maven、Git 和 Rust `wasm32-wasip2`。以下命令在本目录执行。

```sh
export JAVA_HOME=/absolute/path/to/jdk-25
./build-backend.sh /absolute/path/to/new-jls-checkout
export PATH="/absolute/path/to/new-jls-checkout/bin:$JAVA_HOME/bin:$PATH"
cargo build --locked --target wasm32-wasip2
```

1. 从这个终端用 Zedeti CLI 启动编辑器并打开项目，使扩展能找到 `jls-nav`。如果应用已运行，重启后再验证 PATH。
2. 安装并保留官方 Java 扩展，借用其 Java 语言定义和 Tree-sitter 高亮。打开 Extensions → **Install Dev Extension**，选择本目录。
3. 将 `settings.example.json` 的 Java 设定合并到用户设置或三个项目各自的项目设置中。只选择 `java-light-nav`，不要把 `jdtls` 或隐式追加的 `...` 加入列表。原设置中如有其他 Gradle 需求，可不采用样例中的 Gradle 设置。
4. 将 Spring 的 `complete/`、Hibernate 根目录和 Commons Lang 根目录添加到同一窗口。每根各打开一份 Java 文件。默认 Linux 键位用 F12 查定义，Shift+F12 查实现。检查 LSP 日志中的服务器名，避免把官方 JDT LS 的结果记到新扩展。

## 复现 LSP 对照

```sh
here=$(pwd)
./fetch-projects.sh /absolute/path/to/projects
./bench.py jls /absolute/path/to/projects /absolute/path/to/jls-cold /absolute/path/to/new-jls-checkout/bin/jls-nav
./bench.py --synthetic jls /absolute/path/to/projects /absolute/path/to/jls-synthetic /absolute/path/to/new-jls-checkout/bin/jls-nav
```

JDT LS 对照解压 [1.63.0-202610191322 Linux 可用分发包](https://download.eclipse.org/jdtls/milestones/1.63.0/jdt-language-server-1.63.0-202610191322.tar.gz)，设置 `JDTLS_HOME`，同样使用 JDK 25。每根使用独立状态目录。

```sh
./bench.py jdtls /absolute/path/to/projects /absolute/path/to/jdtls-cold "$here/bench-jdtls.sh" '/absolute/path/to/jdtls-state/{name}'
```

冷、暖各至少运行一次。冷轮使用新服务器状态和依赖缓存，暖轮保留同一缓存与状态、重启进程并更换日志目录。没有清理系统页缓存时不要称作系统冷启动。两边保持一样的 CPU 配额，不在编译宿主时采集正式对照数据。

harness 同时启动三个独立的 LSP 进程组，打开测试文档。在同一开始时间下计时，以三根均返回正确的目标 URI 和声明区间为就绪，初始阶段上限约 180 秒，单次请求最多 30 秒。实现与子类测试另记。三根定义全部通过后等待 20 秒，再采样 10 秒空闲 RSS。RSS 每 100 ms 对各进程组求和，包含组内子进程但可能漏掉极短峰值，且 RSS 会重复计共享页。CPU 用 Linux `wait4`，计入由服务端等待回收的子孙进程，不保证覆盖脱离进程组或未回收的子孙。严格资源比较应用独占 cgroup（`memory.peak`、`cpu.stat`）复核。LSP 结果不代表编辑器或高亮的实测结果。

## 本轮测量

基于 `dev/ety` 的 `1f2fdb1ff8e256aae0ea5381a56885eb4ab89882`。扩展的 `wasm32-wasip2` 编译和补丁版 JLS 的 Maven 打包已通过。两边的 LSP 进程均使用 OpenJDK 25.0.2+10-69、SerialGC、每根 32 MiB 初始堆和 768 MiB 最大堆。Cloud cgroup CPU 配额为 4 核。结果是各一次观测，机器在部分轮次同时执行宿主或扩展验证，并非独占的统计基准。

| LSP harness 轮次 | 三根定义全部就绪 | 观测峰值 RSS | 空闲 RSS | 累计 CPU |
|---|---:|---:|---:|---:|
| JLS，新依赖缓存 | 25.674 s | 621.2 MiB | 605.2 MiB | 71.017 s |
| JLS，保留依赖缓存 | 7.168 s | 574.3 MiB | 569.0 MiB | 33.008 s |
| JDT LS，新工作区状态 | 未达成 | 1,589.1 MiB（失败轮） | 不记 | 115.476 s（失败轮） |
| JDT LS，保留工作区状态 | 未达成 | 782.1 MiB（失败轮） | 不记 | 45.661 s（失败轮） |

JLS 两轮均通过 Spring、Hibernate、Commons 定义断言。冷、暖轮的 Hibernate 直接子类查询分别为 2.079 s 与 1.263 s，Commons 实现分别为 1.896 s 与 1.971 s。暖轮九次重复定义为 16.3–72.2 ms。两轮没有自动诊断通知，也未声明补全能力。独立的同名类与重载反例命中正确包、文件与声明范围。

正常配置 Cloud CA 与可写用户目录后，JDT LS 两轮均通过 Commons 的定义和实现，但 Spring 与 Hibernate 的定义请求超时，不能用失败轮的 RSS 判断胜负。初次配置不完整的对照轮出现 CA 信任链错误和只读 Maven 用户目录，没有作为正式对照。JLS 的数字说明它在这些断言中可用，不能证明它普遍比完整导入的 JDT LS 更轻。逐项数据见 [results.lsp.json](results.lsp.json)。

JDT LS 另外用同一暖状态重试到 180 秒截止，Commons 定义正确，Spring 未返回预期声明，Hibernate 发出六次请求均超时。仍不满足三根就绪条件。

## 真实 Zedeti 冒烟测试

在 Cloud Linux 上从本仓库基线构建 `zed` 与 CLI，以 Xvfb 和 llvmpipe 启动同一个窗口，共打开三个根。分别用实际的 **Install Dev Extension** 动作加载官方 Java v6.8.30 和本扩展。启用样例配置后，进程树中三个 Java 服务均为 `org.javacs.Main`，未运行 JDT LS。

| 工作区 | 手动操作 | 界面实际结果 |
|---|---|---|
| Spring Boot Guide `complete/` | 在 `Application.java:15:27` 按 F12 | 选中同文件第 12 行的 `Application` 声明 |
| Hibernate ORM | 在 `ConstraintViolationException.java:20:51` 按 F12 | 打开 `JDBCException.java` 并选中第 19 行声明 |
| Commons Lang | 在 `DefaultExceptionContext.java:42:58` 按 F12 | 打开 `ExceptionContext.java` 并选中第 36 行接口声明 |
| Commons Lang | 在接口声明按 Shift+F12 | 结果包含 `DefaultExceptionContext.java:42` |

三根的 Java 高亮肉眼可见。类型层级通过 LSP 断言验证，本轮未验证 Zedeti 的类型层级界面。全部操作后取约 10 秒、100 个进程树 RSS 样本，编辑器平均 658.0 MiB，三个子进程合计 591.3 MiB，合计约 1,249.3 MiB（不含 Xvfb，未扣除共享页）。没有采集可对比的 GUI 冷暖耗时、峰值或累计 CPU，不应把上面的 LSP 数字当作 GUI 数据。

## 补测：Zedeti 三根热跳转与资源

复用上节已经配置、验证且打开三个根的 Zedeti，不重新编译或启动宿主。Xvfb 为 1440×900、默认 Linux 键位与 100% 界面缩放。测试驱动通过 XTest 发送文件查找和 F12，先确认引用位置，再用 X11 窗口标题、截图 OCR 中的目标行列和选中字符数确认声明。没有用 LSP 响应替代界面判定。文件查找、定位和 OCR 会影响资源及观测延迟，尤其是 llvmpipe 下的 UI 绘制，这些数不是语言服务器内部耗时。

| 根 | 从按 F12 到首次检测到正确选区，三次 |
|---|---:|
| Spring Boot Guide | 613、434、665 ms |
| Hibernate ORM | 843、682、712 ms |
| Commons Lang | 605、630、737 ms |

三轮共九次均通过。33.73 秒的整个自动化操作窗口内，Zedeti 与其三个 Java 子进程的采样峰值 RSS 为 **1,241.23 MiB**，累计消耗约 **35.46 CPU 秒**。这包括文件选择、导航和绘制，不包括 Xvfb、截图或 OCR 进程，也不是应用冷启动用量。每约 100 ms 采样，不能保证捕捉短于采样间隔的瞬时峰值或已脱离进程树的后代。GUI 启动到三根就绪仍未测量。

复现时始终使用专用 X11 测试桌面，确认三个固定根同窗、三根都已跑过一次正确 F12、编辑器处于前台且没有弹窗。安装 X11/XTest 客户端库、ImageMagick、Tesseract，并用 `xwininfo -root -tree` 找到该窗口 ID。由启动记录或 `ps -C zed` 找到对应编辑器 PID。默认三轮，外层限制 130 秒。

```sh
DISPLAY=:1 timeout 130s ./bench-gui.py EDITOR_PID WINDOW_ID /absolute/path/to/gui-hot.json
```

已记录每次正确落点的观测延迟、采样轨迹及错误状态。较早的脚本尝试有一次在切换缓冲区时未打开行号对话框，不纳入数据。最终脚本用文件查找器的 `:行:列` 后缀避免该问题，并先验证引用光标仍在目标符号内。 [GUI 原始数据](results.gui-hot.json)

## 补测：修复项目导入条件后的 JDT LS

上轮三个 JDT LS JVM 均已初始化，并非语言服务器无法运行。旧 Eclipse 日志与 Spring Gradle 9.3.1 daemon 日志明确报缺 Java 17 编译工具链。Hibernate 旧日志停在 Gradle 8.8 项目同步，没有完成证据，不能据此断言 Hibernate 也缺同一工具链。三个导航坐标随后在同一份固定源码的 Zedeti 和 JLS 中已验证。

补测继续使用固定版 JDT LS、OpenJDK 25.0.2+10-69、每根 32–768 MiB 堆、SerialGC 和同一 4 核配额、16 GiB 上限的 Cloud 实例。给构建侧另提供 Temurin 17.0.21.1+2，保留 Maven 依赖缓存，Spring 使用仓库已有的 Maven 构建而不尝试 Gradle，Commons 仍用 Maven，Hibernate 仍用仓库固定的 Gradle 8.8。三个项目的提交与已跟踪文件未改。Hibernate 导入产生了未跟踪的 Eclipse `.factorypath`，仅保留在测试检出中。第一次使用新的 JDT 工作区状态和独立 Gradle home，复用已下载的 Gradle wrapper 分发包。暖轮保留该工作区及依赖缓存，重启 JDT LS。两个后端不同时运行测试。

复现时按机器路径设置 `JAVA_HOME`（JDK 25）、`JDTLS_HOME`、`GRADLE_USER_HOME`（本实验专用），在 Gradle home 的 `gradle.properties` 设置 `org.gradle.java.installations.paths=/path/to/jdk17,/path/to/jdk25`。需将代理和可信 CA 正常配置给 Maven/Gradle，此次没有关闭 TLS 验证。为 Eclipse 指定可写用户目录，并按本机路径创建以下客户端设置文件。

```json
{
  "spring": {"java": {"import": {"gradle": {"enabled": false}, "maven": {"enabled": true}}}},
  "hibernate": {"java": {"import": {"gradle": {"user": {"home": "/path/to/dedicated-gradle-home"}}}}}
}
```

```sh
timeout -k 10s 410s ./bench.py --startup-limit 300 --root-settings root-settings.json \
  --gradle-home "$GRADLE_USER_HOME" --trace jdtls-trace.json \
  jdtls /path/to/projects /path/to/jdtls-logs "$PWD/bench-jdtls.sh" '/path/to/jdtls-state/{name}'
timeout -k 10s 410s ./bench.py --startup-limit 300 --trace jls-trace.json \
  jls /path/to/projects /path/to/jls-logs /path/to/jls/bin/jls-nav
```

每次定义请求限 30 秒，JDT LS 在 300 秒就绪窗口内对超时请求发取消后重试。脚本继承项目及依赖缓存，冷暖不得混算。采样覆盖进程组以及其可见后代，对独立 Gradle home 还纳入 daemon 日志对应 PID。轨迹每约一秒落一条记录，峰值来自更密的约 100 ms 采样。CPU 主要用轨迹中的进程统计高水位，包含可见的已回收子进程和专用 Gradle daemon。未保留进程组、父子关系或 daemon PID 的后台进程可能漏计。JSON 里的 `wait4` 累计 CPU 单列，不能代替含独立 daemon 的轨迹口径。

| 补测 LSP 轮次 | 三根定义全部就绪 | 采样峰值 RSS | 空闲 RSS | CPU 至就绪¹ | 全测量窗口 CPU¹ |
|---|---:|---:|---:|---:|---:|
| JLS 保留依赖缓存、重启 | 7.890 s | 592.7 MiB | 592.7 MiB | 29.98 s | 34.03 s |
| JDT LS 新项目导入 | 209.301 s | 4,359.8 MiB | 4,335.4 MiB | 321.57 s | 440.14 s |
| JDT LS 保留工作区状态、重启 | 87.436 s | 4,062.1 MiB | 4,045.3 MiB | 313.08 s | 425.48 s |

¹ 就绪 CPU 取三根完成后首个约一秒间隔采样点，整轮 CPU 取采样高水位。整轮还包含重复定义、进阶断言、空闲观察和退出前采样，因此墙钟窗口不等长（约 39、270、147 秒）。JDT 暖轮前停止专用 Gradle daemon，保留构建缓存和 JDT 状态，计入随后启动的 daemon，避免把前轮 CPU 混入本轮。暖轮 Gradle 仍判定 Hibernate 项目需重新同步，不代表始终已打开且不需同步的工作区。

补齐环境后，JDT LS 两轮均通过三根定义和九次重复定义，Commons 实现也通过。Hibernate 是两轮最后就绪的一根，分别有六次和两次定义请求超时后才正确返回。两轮 Hibernate `typeHierarchy/subtypes` 仍各超时 30 秒，不算通过。Hibernate 新导入时观察到 Gradle 在等 HTTPS 依赖元数据，随后构建成功，未观察到 cgroup OOM。Maven 两根的 Eclipse 日志仍报系统 JRE 21 缺 `ct.sym`，但未阻止本次定义和 Commons 实现断言。JLS 暖轮同时通过 Hibernate 直接子类、Commons 实现且没有自动诊断通知。

**针对这组三根的导航任务，选择 JLS。** 暖轮中它的峰值、空闲内存和达到相同定义就绪条件前的 CPU 都更低。JDT LS 完成导入后也能快速跳转，部分重复请求比 JLS 更快。这里测的是导航专用 JLS 与带项目同步、诊断的 JDT LS 实际工作量，没有把 JDT LS 裁剪为同等功能。每种状态只运行一次，这不是不同机器、项目或后端配置的通用资源比例，也不是 GUI 对照。 [逐根断言](results.lsp.json) · [JLS 暖轮轨迹](results.jls-warm-trace.json) · [JDT LS 新导入轨迹](results.jdtls-import-trace.json) · [JDT LS 暖轮轨迹](results.jdtls-warm-trace.json)
