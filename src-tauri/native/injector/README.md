# native/injector — macOS 输入注入辅助进程（p2ps-injector）

Vendor 自 p2p-screen 仓库 `native/injector/`，提交
`fecfcddbe948f0df4b9a264308f57700ff1dbeb3`（2026-12-26），源码逐字节未改。

- 协议：stdin/stdout 各一行一个 JSON（`{"id":N,"op":"move",…}` ↔
  `{"id":N,"ok":true,…}`），见仓库根 docs/remote-desktop.md 与 p2p-screen
  PROTOCOL.md 的注入部分；Rust 侧桥在 `src/remote/injector.rs`。
- `--dry-run` 只构造事件不投递（DEV_SAFE=1 时宿主以此模式启动）。
- 构建：`scripts/build-injector.sh`（swiftc -O → `binaries/p2ps-injector-<triple>`），
  由 tauri.conf.json 的 beforeDevCommand/beforeBuildCommand 调用；
  externalBin 把产物放进 .app 的 Contents/MacOS，运行时与主程序同目录解析。
