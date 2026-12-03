# Java Tree-sitter Navigation 测试报告

使用同一 Zedeti Cloud 实例，Linux x64，4 核、16 GiB 配额，Rust 1.98.1。公开快照为 Spring Boot Guide `38a8f98982d8055279709e1db1278d48be562412` 的 `complete/`、Hibernate ORM `85a15264de7a435663ca0ee62682ddd76da45103`、Commons Lang `29ccc7665f3bc5d84155a3092ab2209a053324e6`。没有访问私有项目。

## LSP 资源

三根同一时间各启动一个服务器，打开源文件，等待三个定义都精确命中声明。每根随后重复九次，等待 20 秒后采样 10 秒空闲期。用 Linux `/proc` 每约 25 ms 采样三个进程，CPU 包含截至采样时已回收的子进程 CPU。Rust 服务器没有构建子进程。资源只包括语言服务器，不包括 Zedeti 或测试控制器。每种状态仅一次，不是独占或多轮统计。

| 轮次 | 三根首个正确跳转全就绪 | 峰值 RSS | 空闲 RSS | 累计 CPU |
|---|---:|---:|---:|---:|
| Tree-sitter 冷缓存 | 3.767 s | 52.73 MiB | 52.73 MiB | 4.22 s |
| Tree-sitter 暖缓存 | 0.314 s | 44.71 MiB | 44.47 MiB | 0.30 s |
| 此前三根 JLS 暖轮 | 7.890 s | 592.7 MiB | 592.7 MiB | 34.03 s |
| 此前三根 JDT LS 暖轮 | 87.436 s | 4,062.1 MiB | 4,045.3 MiB | 425.48 s |

暖轮三个进程均记录缓存命中。索引文件数分别为 4、14,468、500。暖轮三根各自九次复跳的中位数为 0.200、0.183 和 0.333 ms。JLS、JDT LS 是同一组三个公开工作区的历史数据，不是本轮同批重测。它们实现的语义功能不同，采样间隔也不同，不能把差值解释为普遍性能比例。 [此前 JLS/JDT LS 报告](https://github.com/Etsuya233/zed/blob/5484b76625/extensions/java-light-nav/README.zh-CN.md) · [本轮冷缓存](results/lsp-cold.json) · [本轮暖缓存](results/lsp-warm.json)

## 正确性

- 合成集成用例以真实 stdio LSP 驱动进程，核对 URI 和起止行列。覆盖带空格路径、带非 BMP 字符的 UTF-16 列计数、变量遮蔽、同名类型与同参数个数重载不猜、未知接收者、跨目录调用、`this.field` 调用、缓冲 overlay、保存、实际文件增删改名、git 切换、嵌套根隔离、缓存冷暖及损坏恢复。不是对所有 Java 语义的正确性证明。
- 公开快照断言：Spring `Application.java:15 → :12`；Hibernate `ConstraintViolationException.java:20 → JDBCException.java:19`；Commons `DefaultExceptionContext.java:42 → ExceptionContext.java:36`。另外单独验证 Commons `NumberUtils.java:167 StringUtils.isBlank → StringUtils.java:3623`，未计入上表。
- 真实 Zedeti Linux GUI：使用现有基线构建、单独的临时用户数据目录、预编译扩展和官方 Java v6.8.30。三根同窗热态 F12 都命中与 LSP 一样的精确声明。第一次打开 Hibernate 和 Commons 时，索引未就绪时的 F12 曾返回空，后台准备好后可重试。正式热态观察为约 278/298/264 ms，包含 Xvfb 软件渲染、屏幕采样和 OCR 确认延迟，不能与 stdio 耗时等比。这组 GUI 数据测的是同一功能的先期 sidecar 构建，最终原生包另通过了 stdio 冒烟。 [GUI 观察数据](results/gui-f12.json)
- 真实 Zedeti Diff：`zed --diff OLD/Example.java NEW/Example.java` 打开的合成 Java 并排 Diff，两侧均显示语法高亮及增删颜色。在 Restricted Mode 下验证，证明高亮不依赖语言服务器。没有做历史 F12。
- Windows 只交叉编译并检查 PE/导入，没有运行 Windows 编辑器，也未验证 Windows 文件监听和路径端到端。源代码使用平台原生路径和标准 URI 转换。独立的公开样例与当前 Linux GUI 结果不代表 Windows 私有项目的表现。

### 文件刷新补测

未更改宿主和 sidecar。使用已打包的 Linux 原生服务器补测真实 stdio LSP：未打开目标文件在服务器运行期间由外部改写（无编辑器通知），跳转更新到新行；接着验证文件改名、删除、恢复、运行中切分支。另在服务器完全退出后切分支并重命名未打开的目标文件，带旧缓存重启，日志确认缓存命中，跳转命中新路径与新行。此项是端到端 LSP 测试，不是逐项 GUI 验证。宿主已有动态 watched-files 订阅支持，但本扩展继续使用自身监听与启动补核，不依赖 Zed 的初始 Loaded 通知。
