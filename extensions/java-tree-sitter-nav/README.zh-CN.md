# Java Tree-sitter Navigation

Zedeti 的可选 Java 源码导航扩展。官方 Java 扩展继续负责 Tree-sitter 高亮与 Outline（包括 Diff 两侧）。本扩展只注册 F12 定义跳转，使用单个原生 Rust 可执行文件，不启动 Maven、Gradle、JVM，不提供补全或诊断，也不回退 JLS。没有修改 Zedeti 宿主。

基线是远端 `Etsuya233/zed:dev/ety` 的 `1f2fdb1ff8e256aae0ea5381a56885eb4ab89882`。实验代码只在 `feat/java-tree-sitter-nav`。

## 安装

1. 先在 Zedeti 安装官方 Java 扩展（Cloud 验证使用 v6.8.30），保留它的 grammar、highlights 和 outline。下载 [Windows x64 ZIP](dist/java-tree-sitter-nav-windows-x64.zip) 或 [Linux x64 ZIP](dist/java-tree-sitter-nav-linux-x64.zip)，解压到一个长期可用的目录。
2. 完全退出 Zedeti，把包内的整个 `extension/java-tree-sitter-nav` 目录复制到已安装扩展目录。Windows 默认是 `%LOCALAPPDATA%\Zedeti\extensions\installed\`。Linux 默认是 `${XDG_DATA_HOME:-$HOME/.local/share}/zed/extensions/installed/`。如果使用了 `--user-data-dir`，则以该目录下的 `extensions/installed/` 为准。复制后 `java-tree-sitter-nav` 目录里应直接有 manifest 和 `extension.wasm`。预编译包不需要 **Install Dev Extension**；该入口仅适合从源码构建。
3. 启动后，把包内 `settings.example.json` 的 Java 设置合并到用户设置。不要同时启用 JDT LS 或旧 `java-light-nav`。如果需要保留 Gradle 原有语言服务，可不合并示例里的两项 Gradle 设置。
4. 推荐显式指定原生程序的绝对路径。下面是 Windows 例子（Linux 改成解压后的路径并确认文件可执行）。设置直接启动 `.exe`，不经过批处理文件或命令行引号。也可把包内 `bin` 放入 Zedeti 可见的 PATH。

```json
{
  "lsp": {
    "java-tree-sitter-nav": {
      "binary": {
        "path": "C:/Tools/java-tree-sitter-nav/bin/java-tree-sitter-nav.exe"
      }
    }
  }
}
```

5. 打开可信的 Java 工作区，先试文件内 F12。首次后台扫描期间，跨文件 F12 可能返回空；日志出现 `Java Tree-sitter index ready` 后重试。Diff 不查询历史版本的定义。

## 范围与边界

- Tree-sitter 解析当前打开文件。磁盘索引按源文件保存顶层类型、方法名及声明位置，不缓存 AST。F12 支持局部作用域、形参、字段、显式 import、同包类型，以及能从声明推断接收者的常见直接方法调用，例如 `service.run()` 和 `this.service.run()`。跨模块只要模块在同一个扫描根内就可搜索，不读取构建文件，也不模拟真实模块可见性。
- 不是 Java 编译器。拒绝重复全限定名、同一参数个数的重载、无法确定的接收者和可变参数歧义。对有显式父类型的接收者不做方法决议，避免用子类同名方法误判继承重载。没有链式调用/返回类型推断、泛型语义、静态或通配 import、继承成员导航、类型层级或依赖 JAR 导航。复杂的模式变量与流敏感作用域保守返回空，并非覆盖全部 Java 语义。
- 未保存文本仅应用到当前请求文件。跨文件目标始终来自磁盘，不索引其他缓冲区的未保存内容。接受 UTF-16 位置及全量 LSP 文本变更。文件使用标准 `file:` URI、操作系统路径转换和规范化，不手拼盘符或 URI。
- 文件监听、保存和约 30 秒的兜底检查刷新磁盘结果。事件按路径合并，扫描只对元数据变更或事件触及的文件重做 Tree-sitter 摘要；删除和改名替换快照。刷新期间跨文件定义可能暂时返回空。每次返回前核对候选文件的元数据。监听不可用时，新文件/新冲突在下次检查后才可见。缓存按根和格式版本隔离、损坏时重建，默认写系统用户缓存目录的 `java-tree-sitter-nav/`，不写仓库。它不是内容哈希索引，如果文件系统保留全部验证元数据且丢失监听事件，不能保证识别这种更改。
- 最多 16 个根，根之间不共享索引；同一 LSP 进程里的嵌套根互相排除。每根限制 20 万个遍历条目、2.5 万份 Java 文件、20 万符号、8,192 个目录监听、40 层目录。单文件上限 512 KiB，不追踪目录符号链接，排除常见生成目录与 `.git`。缓存超过 48 MiB 不加载或保留。缓冲 overlay 最多 64 份。达到上限会遗漏导航，不适合没有边界的扫描。
- Windows x64 产物在 Linux 用 Rust GNU 目标和 MinGW 交叉编译，检查了 PE 架构及导入 DLL（无须随包带 MinGW DLL）。未执行 Windows 原生 Zedeti，也没有访问私有 Windows 项目。

## 复现

```sh
cargo build --locked --release --target wasm32-wasip2
cargo build --locked --release --manifest-path sidecar/Cargo.toml
cargo test --locked --manifest-path sidecar/Cargo.toml
python3 tests/smoke.py sidecar/target/release/java-tree-sitter-nav

tests/fetch-projects.sh /tmp/public-java-projects
python3 tests/bench.py sidecar/target/release/java-tree-sitter-nav /tmp/public-java-projects /tmp/nav-cold /tmp/nav-cache
python3 tests/bench.py sidecar/target/release/java-tree-sitter-nav /tmp/public-java-projects /tmp/nav-warm /tmp/nav-cache
```

冷轮使用未创建的缓存目录，暖轮重启进程后保留同一目录。Windows 构建可在已有 Rust MSVC 或 GNU 工具链的机器执行，例如 `cargo build --locked --release --target x86_64-pc-windows-gnu --manifest-path sidecar/Cargo.toml`。

包由 `python3 package.py PLATFORM SIDE_CAR WASM OUTPUT.zip` 生成。ZIP 校验值见 [SHA256SUMS](dist/SHA256SUMS.txt)。报告见 [公开项目测试结果](RESULTS.zh-CN.md)。
