# 会话交接文档（2026-11-28 更新）

> 新会话或接手开发的模型请先阅读本文件、[AGENTS.md](AGENTS.md) 与 [ROADMAP.md](ROADMAP.md)。如需直接推进问题修复，请直接执行 [docs/fix-tasks.md](docs/fix-tasks.md)。

---

## 一、项目概况与当前版本

- **项目**：AI 伴读（桌面 & iOS 学习应用：导入书 → AI 领读 → 做题 → SM-2 间隔复习）
- **当前版本**：`v0.2.0-rc.2`（`package.json` / `tauri.conf.json` / `src-tauri/Cargo.toml`）
- **当前分支**：`main`（已与 `origin/main` 同步，基线提交 `56fe13e`）
- **技术栈**：Tauri v2（Rust 后端 + SQLite）+ Vue 3 + TypeScript + Vite + Pinia + Naive UI，**用 pnpm**
- **本机环境**：macOS 27（Apple Silicon arm64）、Node 22（nvm）、pnpm 11.7、Rust 1.99 + **llvm-tools 组件已装**（iOS 必需）、Xcode 27.1（含 iPhoneOS 27.1 SDK）、`xcodegen`（`~/.local/bin/xcodegen`）

---

## 二、当前进度总览（对照 [ROADMAP.md](ROADMAP.md)）

- **MVP（v0.1）**：✅ 已完成
- **迭代 1 —— 日常可用性**：✅ **13/13 全部完成**（早期 PR #1/#2/#3/#4 及材质系统 v5、全局 5 档主题、书架真封面等均已合入 `main`）
- **随时可做的小事**：✅ **15/15 全部完成**（含重切分、书内搜索、多模型按用途配置、学习目标、领读语气/深度偏好、情境化问答题、习题剥离、思考模式与剥离等）
- **迭代 2 前置（当前阶段）**：✅ **`FIX-01` ~ `FIX-28` 代码与自动回归验收已完成**，详见[docs/fix-report.md](docs/fix-report.md)；手机/桌面交互与真实 WebDAV 账号仍按计划实机复核
  - 全仓审查报告：[docs/code-audit.md](docs/code-audit.md)
  - 可执行修复任务清单（Batch 1–6，共 28 项 `FIX-01` ~ `FIX-28`）：[docs/fix-tasks.md](docs/fix-tasks.md)
- **迭代 2 —— 学习深度**：🟡 进行中（✅ 测验去向建议、🟡 划词前置已落地；其余待迭代 2 前置收口后按序推进）
- **迭代 3 —— 数据与扩展**：🟡 WebDAV 快照式备份/同步已提前落地（跨厂商兼容与分层自动同步缺陷归入 `docs/fix-tasks.md` Batch 2 修补）；其余远期项待推进

---

## 三、开发与验证速查

```bash
pnpm build                      # vue-tsc 严格检查 + 打 dist（提交前必须绿）
cd src-tauri && cargo test      # 后端全量：194 单元 + 3 集成，无需外网与 Tauri 运行时
cd src-tauri && cargo clippy --all-targets  # 静态检查（目标零告警）
```

- **核心硬约束（详见 [AGENTS.md](AGENTS.md)）**：
  - **禁止未经确认变更数据库结构（SCHEMA）**；`docs/fix-tasks.md` 全部 28 项均无需改表。
  - **前后端契约**：`src/api.ts` 为唯一契约源；`QuizQuestion` / `WrongQuestion` 绝不暴露答案与解析。
  - **凭据安全**：`config.json`（含 LLM `api_key`）、`webdav.json`（含应用专用密码）、`src-tauri/tauri.ios.conf.json`（含 iOS Bundle ID 与 Team ID）及任何个人 token **均不入库、不进备份包、不写进文档**。
  - **桌面数据目录**：`~/Library/Application Support/com.example.aiteacher/`（`ai_teacher.db`、`books/`、`config.json`、`webdav.json`）。

---

## 四、Git 仓库关系

| remote | 地址 | 说明 |
|---|---|---|
| `origin` | `pwxwmm/ai-teacher`（fork） | 有写权限，日常 push / PR 走它 |
| `upstream` | `tobykyzy001/ai-teacher` | 只读，同步上游用 `git pull upstream main` |

---

## 五、本机 iOS 构建与关键踩坑备忘

> 完整细节见 [AGENTS.md](AGENTS.md) 已知坑 7、8、9；以下保留最易复发的关键要点。

1. **Xcode 27 swift-rs 符号局部化**：需 `rustup component add llvm-tools`；重编前不能只 `cargo clean -p tauri`，需按目录删除 `src-tauri/target/<triple>/<profile>/build/{tauri,tauri-plugin-*}-*/out/swift-rs` 再重建。验证：`nm -gU <libTauri.a> | grep _run_plugin_command` 应为大写 `T`。
2. **macOS 27 上 brew 不可用**：首次生成 `src-tauri/gen/apple` 需把仓库内 stub 插到 PATH 前：`PATH="$PWD/scripts/ios-init-stubs:$PATH" pnpm tauri ios init --ci`；`gen/` 目录 gitignored 不入库。
3. **iOS 真机签名与构建**：
   - 签名与 iOS 专用 identifier 写在 gitignored 的 `src-tauri/tauri.ios.conf.json`（模板见 `src-tauri/tauri.ios.conf.example.json`），切勿手改 `pbxproj`（`tauri ios dev` 会回写）。
   - 日常真机安装走 `pnpm tauri ios build` 出 `gen/apple/build/arm64/ai-teacher.ipa`，经 `xcrun devicectl device install app` 安装（内嵌 dist 离线可用；免费证书 7 天有效）。
   - 模拟器：iOS 27.1 runtime 仅建得动 `iPhone Duo`（截图加 `--display 1`），普通 iPhone 模拟器改用本机 `iOS-27-0` runtime。
4. **视觉与材质决策记录**：已彻底放弃原生 `NSGlassEffectView` 方案，当前采用基于 CSS 令牌的「材质系统 v5 + 严格 Apple HIG」，视觉验证台见 `scripts/glass-harness/`（截图必须带 `--force-prefers-reduced-motion`）。
5. **环境细节**：pnpm 11 依赖脚本白名单键名是 `allowBuilds`（配在 `pnpm-workspace.yaml`）；shell 缺 cargo 时补 `export PATH="$HOME/.cargo/bin:$PATH"`。
