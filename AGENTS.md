# usbscan 开发约定

## 版本号修改清单

升级应用版本号时，直接修改以下位置，不要再全局搜索 `0.1.x`：

1. `Cargo.toml`
   - `[workspace.package]` 下的 `version`
2. `Cargo.lock`
   - 不要手工编辑；修改 `Cargo.toml` 后运行 `cargo check --workspace`
     让 Cargo 自动同步所有 workspace 包版本。
3. `assets/macos/Info.plist`
   - `CFBundleShortVersionString`
   - `CFBundleVersion`
4. `installer/usbscan.iss`
   - 文件头注释里的 `iscc /DMyAppVersion=<版本>` 示例
5. `README.md`
   - Release tag 示例（如 `v0.1.10`）
   - 以“`<版本> 起`”描述功能变更的说明
6. `build.sh`
   - 注释中“`<版本> 起`”一类版本说明

说明：

- 测试代码里的版本字符串（例如 `crates/usbscan-app/src/update.rs` 中的
  `is_newer("0.2.0", "0.1.9")`）只是测试数据，不必随发布版本修改。
- `docs/index.html` 使用 `releases/latest` 链接，不写死版本号。
- `dist/` 是构建产物且已被 `.gitignore` 忽略，不提交。

## 版本升级后的验证

```powershell
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Windows 发布产物：

```powershell
powershell -ExecutionPolicy Bypass -File .\build.ps1
iscc /DMyAppVersion=<版本> installer\usbscan.iss
```

## 提交约定

- 每次修改后执行 `cargo fmt --all`。
- 使用 `git commit -s` 提交。
- 未经确认不要 push 或创建 tag。
