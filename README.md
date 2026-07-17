# Codex Bridge

小体积的跨平台 Codex 辅助工具，用于读取、切换并记忆 API Key、供应商名称和 Base URL，同时迁移规则、技能、自动化和记忆。

## 支持平台

- macOS
- Windows
- Linux

应用使用 Tauri 2 和系统 WebView，不捆绑 Chromium。历史 API Key 保存在系统凭据库中，不写入历史 JSON。

## 开发

需要 Node.js、Rust 和当前平台的 Tauri 2 系统依赖。

```bash
npm install
npm run tauri dev
```

## 构建

```bash
npm run tauri build
```

安装包输出到 `src-tauri/target/release/bundle/`。

GitHub Actions 同时生成：

- `Codex-Bridge-macOS-universal.dmg`：支持 Apple Silicon 和 Intel Mac。
- `Codex-Bridge-Windows-x64-portable.zip`：解压后直接运行，不写入安装目录。Windows 需要系统 WebView2 运行时。

可以在 Actions 页面手动运行 `Build desktop packages`，也会在推送到 `main` 或 `feature/**` 分支时自动构建。

## 迁移规则

`.codexbridge` 是轻量迁移包，包含规则、技能、自动化、记忆和非供应商设置。导出会排除：

- API Key、登录凭据和供应商配置
- 任务、归档任务、附件和任务索引
- `auth.json`、日志、缓存和临时文件
- 插件、浏览器会话、设备标识和远程注册数据

同一台电脑切换供应商不需要导出，现有任务仍保留在当前 Codex 数据目录中。

导入前必须关闭 Codex。合并导入保留当前数据；替换导入会先创建自动备份，再替换轻量包中的数据。当前任务、Key 和供应商配置始终保留。
