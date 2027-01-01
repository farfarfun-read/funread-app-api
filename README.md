# funread-app-engine

趣读离线应用的嵌入式 Rust 业务库。负责书架、书源、导入导出、阅读进度、SQLite 事务和局域网授权，通过 C ABI 向 Flutter 提供能力。

## 使用

从 [funread-dev](https://github.com/farfarfun-read/funread-dev) 获取同级目录 `apps/funread-app-engine` 和 [`apps/funread-app-core`](https://github.com/farfarfun-read/funread-app-core)。单独克隆本仓时，在仓库根目录运行 `bash scripts/checkout-core.sh`，按 `core.rev` 下载同级 Core，需要 Git 2.49 或更新版本。库名为 `funread_app_engine`。Android 由 [Flutter 应用](https://github.com/farfarfun-read/funread-app-flutter) 的构建钩子嵌入，同时提供各架构所需的归档解码库。

`funread_json` 接收操作号与以 NUL 结尾的 UTF-8 JSON。非空结果由调用方复制后用 `funread_free` 释放一次。数据库操作通过 API 管理，调用方不得直接打开应用数据库。局域网服务只在用户主动开启后运行，配对设备能读写应用数据，仅限可信网络。

[GitHub Actions](https://github.com/farfarfun-read/funread-app-engine/actions/workflows/verify.yml) 使用固定的 Rust 工具链和 Cargo.lock，执行格式、Clippy 和测试检查。手动勾选 `refresh_lock` 可单独生成锁文件供审阅。

源码从 [FunRead Flutter 的 Rust 模块](https://github.com/farfarfun-read/funread-app-flutter/tree/c1ca35e11901c02d786d7fd8aeb8e3ca71b3bcda/rust) 拆出，沿用 [GPL-3.0](LICENSE) 许可。

## 关于 farfarfun-read

https://github.com/farfarfun-read
